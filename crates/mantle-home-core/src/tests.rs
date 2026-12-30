use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use crate::DoctorCheckStatus;
use crate::doctor::DoctorObservation;
use crate::doctor::DoctorStatus;
use crate::doctor::EXPECTED_BLOB_MODE;
use crate::doctor::EXPECTED_LEDGER_MODE;
use crate::doctor::EXPECTED_STATE_DIR_MODE;
use crate::doctor::HOME_DOCTOR_SCHEMA;
use crate::doctor::LedgerHealth;
use crate::doctor::PermissionViolation;
use crate::doctor::evaluate_doctor;
use crate::error::HomeError;
use crate::import_hm::HmEntryDisposition;
use crate::import_hm::HmImportedFile;
use crate::import_hm::HmSkipReason;
use crate::import_hm::NIRI_RELOAD_HOOK;
use crate::import_hm::ONIX_THEME_SEED_HOOK;
use crate::import_hm::build_imported_manifest;
use crate::import_hm::classify_hm_entry;
use crate::import_hm::default_reload_hook_argv;
use crate::ledger::BackupEntry;
use crate::ledger::GenerationExpectation;
use crate::ledger::HOME_LEDGER_SCHEMA;
use crate::ledger::HOME_LEDGER_VERSION;
use crate::ledger::HomeGeneration;
use crate::ledger::HomeLedger;
use crate::ledger::ManagedFileRecord;
use crate::ledger::ManagedUnitRecord;
use crate::ledger::MaterializationKind;
use crate::ledger::check_expected_generation;
use crate::ledger::parse_generation_expectation;
use crate::ledger::summarize_generations;
use crate::nickel_render::render_manifest_nickel;
use crate::planner::ConflictPolicy;
use crate::planner::ConflictReason;
use crate::planner::DriftKind;
use crate::planner::PlanAction;
use crate::planner::plan_home_apply;
use crate::planner::plan_home_diff;
use crate::planner::plan_home_rollback;
use crate::planner::plan_home_status;
use crate::schema::CredentialProvider;
use crate::schema::CredentialSpec;
use crate::schema::DEFAULT_IMMUTABLE_MODE;
use crate::schema::DEFAULT_REACTIVE_MODE;
use crate::schema::DEFAULT_UNIT_MODE;
use crate::schema::FileOwnershipMode;
use crate::schema::FilePermissions;
use crate::schema::HOME_MANIFEST_SCHEMA;
use crate::schema::HOME_MANIFEST_VERSION;
use crate::schema::HomeFileSpec;
use crate::schema::HomeManifest;
use crate::schema::NamedPackage;
use crate::schema::PackageSpec;
use crate::schema::content_blake3;
use crate::schema::unit_relative_path;
use crate::schema::validate_reload_hook_argv;
use crate::snapshot::FsEntryState;
use crate::snapshot::FsSnapshot;
use crate::snapshot::SourceFileInfo;

fn sample_manifest() -> HomeManifest {
    let mut files = BTreeMap::new();
    files.insert(String::from(".config/onix/manifest.json"), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: None,
        content: Some(String::from("{\"ok\":true}\n")),
        permissions: None,
        reload_hook: None,
        blake3: Some(content_blake3(b"{\"ok\":true}\n")),
    });
    files.insert(String::from(".config/niri/bindings.kdl"), HomeFileSpec {
        mode: FileOwnershipMode::Reactive,
        source_path: None,
        content: Some(String::from("binds { Mod+Return { spawn \"foot\"; } }\n")),
        permissions: Some(FilePermissions::parse_octal("0640").expect("valid mode")),
        reload_hook: Some(String::from("niri-reload")),
        blake3: None,
    });
    files.insert(String::from(".config/onix/local-overrides.kdl"), HomeFileSpec {
        mode: FileOwnershipMode::Seeded,
        source_path: None,
        content: Some(String::from("// user-owned overrides\n")),
        permissions: None,
        reload_hook: None,
        blake3: None,
    });

    let mut user_units = BTreeMap::new();
    user_units.insert(
        String::from("onix-sync.service"),
        String::from("[Unit]\nDescription=Onix Sync\n[Service]\nExecStart=/usr/bin/true\n"),
    );

    let mut credentials = BTreeMap::new();
    credentials.insert(String::from("swarm_key"), CredentialSpec {
        provider: CredentialProvider::AspenVaultIroh,
        unit: String::from("onix-sync.service"),
        scope: String::from("machine:aspen3"),
        artifact: String::from("swarm-news"),
        file: String::from("swarm.key"),
        runtime_rel_path: Some(String::from("onix/swarm.key")),
    });

    let mut reload_hooks = BTreeMap::new();
    reload_hooks.insert(String::from("niri-reload"), vec![
        String::from("niri"),
        String::from("msg"),
        String::from("action"),
        String::from("load-config-file"),
    ]);

    HomeManifest {
        schema: HOME_MANIFEST_SCHEMA.to_string(),
        version: HOME_MANIFEST_VERSION,
        user: String::from("brittonr"),
        home_dir: None,
        packages: vec![
            PackageSpec::Named(NamedPackage {
                name: String::from("ripgrep"),
                store_path: String::from("/mantle/store/abc123-ripgrep"),
            }),
            PackageSpec::StorePath(String::from("/nix/store/def456-fd")),
        ],
        files,
        user_units,
        enabled_user_units: BTreeMap::new(),
        credentials,
        preflight_workflow: Some(String::from("workflows/home-verify.ncl")),
        reload_hooks,
    }
}

fn ledger_from_manifest(manifest: &HomeManifest, generation: u64, parent: Option<u64>) -> HomeLedger {
    let mut files = BTreeMap::new();
    for (path, spec) in &manifest.files {
        let content = spec.content.as_deref().expect("inline content for helper");
        let digest = content_blake3(content.as_bytes());
        files.insert(path.clone(), ManagedFileRecord {
            path: path.clone(),
            mode: spec.mode,
            materialization: MaterializationKind::RegularFile,
            blake3: digest.clone(),
            permissions: Some(spec.effective_permissions()),
            symlink_target: None,
            blob_blake3: Some(digest),
            reload_hook: spec.reload_hook.clone(),
        });
    }
    let mut user_units = BTreeMap::new();
    for (name, text) in &manifest.user_units {
        let digest = content_blake3(text.as_bytes());
        user_units.insert(name.clone(), ManagedUnitRecord {
            unit_name: name.clone(),
            path: unit_relative_path(name),
            blake3: digest.clone(),
            blob_blake3: digest,
            permissions: DEFAULT_UNIT_MODE,
        });
    }
    let profile_dir = (!manifest.packages.is_empty()).then(|| alloc::format!("/state/profiles/gen-{generation}"));
    let record = HomeGeneration {
        generation,
        parent_generation: parent,
        user: manifest.user.clone(),
        manifest_blake3: manifest.canonical_blake3(),
        packages: manifest.packages.clone(),
        profile_bins: BTreeMap::new(),
        profile_dir,
        files,
        user_units,
        enabled_user_units: manifest.enabled_user_units.clone(),
        credentials: manifest.credentials.clone(),
        reload_hooks: manifest.reload_hooks.clone(),
        backup_blobs: BTreeMap::new(),
        pending_hooks: Vec::new(),
        pending_credentials: Vec::new(),
        pending_units: Vec::new(),
    };
    let mut generations = BTreeMap::new();
    generations.insert(generation, record);
    HomeLedger {
        schema: HOME_LEDGER_SCHEMA.to_string(),
        version: HOME_LEDGER_VERSION,
        active_generation: Some(generation),
        next_generation: generation + 1,
        generations,
    }
}

fn snapshot_matching_manifest(manifest: &HomeManifest) -> FsSnapshot {
    let mut snap = FsSnapshot::empty();
    for (path, spec) in &manifest.files {
        let content = spec.content.as_deref().expect("inline content");
        snap.entries.insert(path.clone(), FsEntryState::RegularFile {
            blake3: content_blake3(content.as_bytes()),
            mode: spec.effective_permissions(),
        });
    }
    for (name, text) in &manifest.user_units {
        snap.entries.insert(unit_relative_path(name), FsEntryState::RegularFile {
            blake3: content_blake3(text.as_bytes()),
            mode: DEFAULT_UNIT_MODE,
        });
    }
    for (unit_name, targets) in &manifest.enabled_user_units {
        let link_target = alloc::format!("../{unit_name}");
        for target in targets {
            snap.entries.insert(crate::unit_wants_relative_path(target, unit_name), FsEntryState::Symlink {
                target: link_target.clone(),
                target_blake3: None,
            });
        }
    }
    if !manifest.packages.is_empty() {
        snap.entries.insert(String::from(crate::HOME_PROFILE_REL_PATH), FsEntryState::Symlink {
            target: String::from("/state/profiles/gen-1"),
            target_blake3: None,
        });
    }
    snap
}

#[test]
fn valid_manifest_roundtrips_json_and_canonical_digest_is_deterministic() {
    let manifest = sample_manifest();
    manifest.validate().expect("sample manifest must validate");
    let json = serde_json::to_string_pretty(&manifest).expect("serialize");
    let parsed: HomeManifest = serde_json::from_str(&json).expect("deserialize");
    parsed.validate().expect("roundtripped manifest must validate");
    assert_eq!(parsed, manifest);
    assert_eq!(parsed.canonical_blake3(), manifest.canonical_blake3());
    assert_eq!(parsed.canonical_blake3().len(), 64);
}

#[test]
fn permissions_accept_octal_string_and_integer_and_reject_invalid() {
    let json = r#"{
      "schema": "mantle.home-manifest.v1",
      "version": 1,
      "user": "brittonr",
      "files": {
        "a.conf": { "mode": "reactive", "content": "a\n", "permissions": "0600" },
        "b.conf": { "mode": "reactive", "content": "b\n", "permissions": 420 }
      }
    }"#;
    let parsed: HomeManifest = serde_json::from_str(json).expect("valid permissions");
    parsed.validate().expect("validate");
    assert_eq!(parsed.files["a.conf"].permissions.expect("a perms").mode(), 0o600);
    assert_eq!(parsed.files["b.conf"].permissions.expect("b perms").mode(), 0o644);

    for bad in [r#""0999""#, r#""0000""#, r#""4755""#, r#""rwx""#, "0", "2541", "-1"] {
        let bad_json = format!(
            r#"{{ "schema": "mantle.home-manifest.v1", "version": 1, "user": "brittonr", "files": {{ "a": {{ "mode": "immutable", "content": "x", "permissions": {bad} }} }} }}"#
        );
        assert!(serde_json::from_str::<HomeManifest>(&bad_json).is_err(), "must reject {bad}");
    }
}

#[test]
fn rejects_unknown_fields_and_invalid_schema_or_version() {
    let unknown = r#"{ "schema": "mantle.home-manifest.v1", "version": 1, "user": "brittonr", "extra": 1 }"#;
    assert!(serde_json::from_str::<HomeManifest>(unknown).is_err());

    let mut m = sample_manifest();
    m.schema = String::from("wrong.schema.v1");
    assert!(matches!(m.validate(), Err(HomeError::InvalidSchema { .. })));

    let mut m2 = sample_manifest();
    m2.version = 2;
    assert!(matches!(m2.validate(), Err(HomeError::UnsupportedVersion { .. })));
}

#[test]
fn rejects_path_traversal_nul_and_escaping_paths() {
    let bad_paths = [
        "",
        "/etc/passwd",
        "../escape",
        ".config/../../etc/shadow",
        "./relative",
        ".config/foo/",
        ".config//foo",
        ".config/foo\0bar",
        ".config/foo\nbar",
        ".config\\foo",
    ];
    for bad in bad_paths {
        let mut m = sample_manifest();
        m.files.insert(bad.to_string(), HomeFileSpec {
            mode: FileOwnershipMode::Immutable,
            source_path: None,
            content: Some(String::from("x")),
            permissions: None,
            reload_hook: None,
            blake3: None,
        });
        assert!(matches!(m.validate(), Err(HomeError::InvalidRelativePath { .. })), "path '{bad}' must be rejected");
    }
}

#[test]
fn rejects_overlapping_parent_child_and_cross_section_duplicate_paths() {
    // Non-adjacent in lexicographical order because '-' < '/'.
    let mut m = sample_manifest();
    m.files.clear();
    m.user_units.clear();
    m.credentials.clear();
    for p in ["a/b", "a/b-extra", "a/b/c"] {
        m.files.insert(p.to_string(), HomeFileSpec {
            mode: FileOwnershipMode::Immutable,
            source_path: None,
            content: Some(String::from("x")),
            permissions: None,
            reload_hook: None,
            blake3: None,
        });
    }
    assert_eq!(
        m.validate(),
        Err(HomeError::OverlappingPaths {
            parent: String::from("a/b"),
            child: String::from("a/b/c"),
        })
    );

    // Cross-section collision between files and user_units.
    let mut m2 = sample_manifest();
    m2.files.insert(String::from(".config/systemd/user/onix-sync.service"), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: None,
        content: Some(String::from("collision")),
        permissions: None,
        reload_hook: None,
        blake3: None,
    });
    assert_eq!(
        m2.validate(),
        Err(HomeError::DuplicateTargetPath {
            path: String::from(".config/systemd/user/onix-sync.service"),
        })
    );
}

#[test]
fn rejects_unknown_reload_hooks_and_shell_wrapper_argvs() {
    let mut m = sample_manifest();
    m.files.get_mut(".config/niri/bindings.kdl").expect("entry").reload_hook = Some(String::from("does-not-exist"));
    assert_eq!(
        m.validate(),
        Err(HomeError::UnknownReloadHook {
            path: String::from(".config/niri/bindings.kdl"),
            hook: String::from("does-not-exist"),
        })
    );

    let forbidden: &[&[&str]] = &[
        &[],
        &[""],
        &["niri", ""],
        &["niri", "msg\0bad"],
        &["niri", "msg\nbad"],
        &["sh", "-c", "echo hi"],
        &["/bin/sh", "-c", "echo hi"],
        &["/usr/bin/bash", "-lc", "echo hi"],
        &["bash", "--command", "echo hi"],
        &["/usr/bin/env", "sh", "-c", "echo hi"],
        &["env", "FOO=1", "/bin/bash", "-ec", "echo hi"],
        &["env", "-S", "sh -c id"],
    ];
    for case in forbidden {
        let argv: Vec<String> = case.iter().map(|s| s.to_string()).collect();
        assert!(
            matches!(validate_reload_hook_argv("test", &argv), Err(HomeError::InvalidReloadHookArgv { .. })),
            "must reject hook argv {case:?}"
        );
    }

    // Valid direct argv passes cleanly.
    validate_reload_hook_argv("ok", &[
        String::from("systemctl"),
        String::from("--user"),
        String::from("reload"),
        String::from("foo.service"),
    ])
    .expect("direct argv must pass");
}

#[test]
fn rejects_invalid_unit_names_and_file_source_or_digest_errors() {
    for good in [
        "yubikey-agent.socket",
        "tray.target",
        "onix-sync@1.service",
        "watch_cfg.path",
        "gc.timer",
    ] {
        let mut m = sample_manifest();
        m.user_units.insert(good.to_string(), String::from("[Unit]\nDescription=ok\n"));
        m.validate().unwrap_or_else(|err| panic!("good unit '{good}' must pass: {err}"));
    }

    let overlong = format!("{}.socket", "a".repeat(122));
    for bad in [
        "",
        ".service",
        ".socket",
        ".target",
        "bad.mount",
        "../a.service",
        "dir/a.service",
        "user:a.socket",
        "-a.timer",
        "a b.path",
        "a\nb.target",
        overlong.as_str(),
    ] {
        let mut m = sample_manifest();
        m.user_units.insert(bad.to_string(), String::from("[Unit]\n"));
        assert!(
            matches!(m.validate(), Err(HomeError::InvalidUnitName { .. } | HomeError::BoundExceeded { .. })),
            "bad unit '{bad}' must fail"
        );
    }

    let mut m = sample_manifest();
    m.files.get_mut(".config/onix/manifest.json").expect("entry").blake3 = Some("0".repeat(64));
    assert!(matches!(m.validate(), Err(HomeError::ContentDigestMismatch { .. })));

    let mut m_both = sample_manifest();
    let entry = m_both.files.get_mut(".config/onix/manifest.json").expect("entry");
    entry.source_path = Some(String::from("/mantle/store/abc-file"));
    assert!(matches!(m_both.validate(), Err(HomeError::AmbiguousFileSource { .. })));

    let mut m_none = sample_manifest();
    let entry2 = m_none.files.get_mut(".config/onix/manifest.json").expect("entry");
    entry2.content = None;
    assert!(matches!(m_none.validate(), Err(HomeError::MissingFileSource { .. })));
}

#[test]
fn plan_apply_initial_idempotent_and_early_cutoff_reactive_hooks() {
    let manifest = sample_manifest();
    // 1. Fresh home -> Create everything, trigger reactive hook once.
    let plan1 =
        plan_home_apply(&manifest, None, &FsSnapshot::empty(), ConflictPolicy::FailClosed).expect("initial plan");
    assert!(plan1.conflicts.is_empty());
    assert!(plan1.has_changes);
    assert_eq!(plan1.next_generation, 1);
    assert!(plan1.files.iter().all(|f| f.action == PlanAction::Create));
    assert_eq!(plan1.reload_hooks_to_run.len(), 1);
    assert_eq!(plan1.reload_hooks_to_run[0].name, "niri-reload");
    assert_eq!(plan1.reload_hooks_to_run[0].trigger_paths, vec![".config/niri/bindings.kdl"]);

    // 2. Re-apply unchanged manifest -> Keep immutable/reactive/unit, SeedSkip seeded, ZERO hooks!
    let ledger1 = ledger_from_manifest(&manifest, 1, None);
    let mut snap1 = snapshot_matching_manifest(&manifest);
    // Simulate user editing the seeded file! Must still SeedSkip cleanly with zero conflicts!
    snap1.entries.insert(String::from(".config/onix/local-overrides.kdl"), FsEntryState::RegularFile {
        blake3: content_blake3(b"// my personal edits!\n"),
        mode: 0o644,
    });
    let plan2 =
        plan_home_apply(&manifest, Some(&ledger1), &snap1, ConflictPolicy::FailClosed).expect("idempotent plan");
    assert!(plan2.conflicts.is_empty());
    assert!(!plan2.has_changes);
    assert!(plan2.reload_hooks_to_run.is_empty(), "unchanged reactive file must NOT run hook");
    let seeded_plan = plan2.files.iter().find(|f| f.path == ".config/onix/local-overrides.kdl").expect("seeded");
    assert_eq!(seeded_plan.action, PlanAction::SeedSkip);

    // 3. Modify ONLY the immutable file -> reactive hook STILL does NOT run!
    let mut manifest_imm = manifest.clone();
    let imm = manifest_imm.files.get_mut(".config/onix/manifest.json").expect("imm");
    imm.content = Some(String::from("{\"ok\":true,\"v\":2}\n"));
    imm.blake3 = Some(content_blake3(b"{\"ok\":true,\"v\":2}\n"));
    let plan3 = plan_home_apply(&manifest_imm, Some(&ledger1), &snap1, ConflictPolicy::FailClosed)
        .expect("immutable-only update");
    assert!(plan3.conflicts.is_empty());
    assert!(plan3.has_changes);
    assert!(plan3.reload_hooks_to_run.is_empty(), "immutable change must NOT trigger reactive hook");

    // 4. Modify reactive file content -> reactive hook DOES run!
    let mut manifest_react = manifest.clone();
    manifest_react.files.get_mut(".config/niri/bindings.kdl").expect("reactive").content =
        Some(String::from("binds { Mod+T { spawn \"foot\"; } }\n"));
    let plan4 =
        plan_home_apply(&manifest_react, Some(&ledger1), &snap1, ConflictPolicy::FailClosed).expect("reactive update");
    assert!(plan4.conflicts.is_empty());
    assert_eq!(plan4.reload_hooks_to_run.len(), 1);
    assert_eq!(plan4.reload_hooks_to_run[0].name, "niri-reload");
}

#[test]
fn plan_apply_fail_closed_conflicts_and_adopt_policy() {
    let manifest = sample_manifest();
    let mut snap = FsSnapshot::empty();
    snap.entries.insert(String::from(".config/onix/manifest.json"), FsEntryState::RegularFile {
        blake3: content_blake3(b"unmanaged"),
        mode: 0o644,
    });
    snap.entries.insert(String::from(".config/niri/bindings.kdl"), FsEntryState::Symlink {
        target: String::from("/home/brittonr/old-dotfiles/niri.kdl"),
        target_blake3: Some(content_blake3(b"old")),
    });

    let fail_plan = plan_home_apply(&manifest, None, &snap, ConflictPolicy::FailClosed).expect("plan");
    assert_eq!(fail_plan.conflicts.len(), 2);
    assert!(matches!(fail_plan.conflicts[0].reason, ConflictReason::UnmanagedSymlink { .. }));
    assert!(matches!(fail_plan.conflicts[1].reason, ConflictReason::UnmanagedRegularFile));

    let adopt_plan = plan_home_apply(&manifest, None, &snap, ConflictPolicy::Adopt).expect("adopt plan");
    assert!(adopt_plan.conflicts.is_empty());
    assert!(
        adopt_plan
            .files
            .iter()
            .filter(|f| f.mode != FileOwnershipMode::Seeded)
            .all(|f| f.action == PlanAction::Update && f.adopted)
    );

    // TargetIsDirectory MUST remain fail-closed even under Adopt!
    snap.entries.insert(String::from(".config/onix/manifest.json"), FsEntryState::Directory);
    let dir_plan = plan_home_apply(&manifest, None, &snap, ConflictPolicy::Adopt).expect("dir conflict");
    assert_eq!(dir_plan.conflicts.len(), 1);
    assert_eq!(dir_plan.conflicts[0].reason, ConflictReason::TargetIsDirectory);
}

#[test]
fn plan_apply_source_path_symlink_and_digest_verification() {
    let mut manifest = sample_manifest();
    manifest.files.clear();
    manifest.user_units.clear();
    manifest.credentials.clear();
    let expected = content_blake3(b"store payload\n");
    manifest.files.insert(String::from(".config/app/linked.conf"), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: Some(String::from("/mantle/store/xyz-app/linked.conf")),
        content: None,
        permissions: None,
        reload_hook: None,
        blake3: Some(expected.clone()),
    });

    // Missing source digest -> error
    assert!(matches!(
        plan_home_apply(&manifest, None, &FsSnapshot::empty(), ConflictPolicy::FailClosed),
        Err(HomeError::MissingSourceContent { .. })
    ));

    // Wrong source digest -> error
    let mut bad_snap = FsSnapshot::empty();
    bad_snap.source_digests.insert(String::from("/mantle/store/xyz-app/linked.conf"), SourceFileInfo {
        blake3: content_blake3(b"tampered"),
        size_bytes: 8,
    });
    assert!(matches!(
        plan_home_apply(&manifest, None, &bad_snap, ConflictPolicy::FailClosed),
        Err(HomeError::ContentDigestMismatch { .. })
    ));

    // Matching source digest -> Symlink materialization
    let mut good_snap = FsSnapshot::empty();
    good_snap.source_digests.insert(String::from("/mantle/store/xyz-app/linked.conf"), SourceFileInfo {
        blake3: expected,
        size_bytes: 14,
    });
    let plan = plan_home_apply(&manifest, None, &good_snap, ConflictPolicy::FailClosed).expect("ok");
    assert_eq!(plan.files[0].materialization, MaterializationKind::Symlink);
    assert_eq!(plan.files[0].desired_symlink_target.as_deref(), Some("/mantle/store/xyz-app/linked.conf"));
}

#[test]
fn plan_rollback_restores_previous_generation_and_preserves_seeded() {
    let m1 = sample_manifest();
    let mut m2 = m1.clone();
    m2.files.get_mut(".config/niri/bindings.kdl").expect("reactive").content =
        Some(String::from("binds { Mod+X { quit; } }\n"));
    m2.files.insert(String::from(".config/new-only-in-gen2.conf"), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: None,
        content: Some(String::from("gen2-only\n")),
        permissions: None,
        reload_hook: None,
        blake3: None,
    });

    let mut ledger = ledger_from_manifest(&m1, 1, None);
    let l2 = ledger_from_manifest(&m2, 2, Some(1));
    let mut gen2 = l2.generations.get(&2).expect("gen2").clone();
    gen2.backup_blobs.insert(String::from(".config/new-only-in-gen2.conf"), BackupEntry::Absent);
    ledger.generations.insert(2, gen2);
    ledger.active_generation = Some(2);
    ledger.next_generation = 3;

    let snap2 = snapshot_matching_manifest(&m2);
    let rb = plan_home_rollback(&ledger, None, &snap2, ConflictPolicy::FailClosed).expect("rollback plan");
    assert_eq!(rb.from_generation, 2);
    assert_eq!(rb.target_generation, 1);
    assert!(!rb.is_noop);
    assert!(rb.conflicts.is_empty());

    let reactive_step = rb.files.iter().find(|f| f.path == ".config/niri/bindings.kdl").expect("reactive");
    assert_eq!(reactive_step.action, PlanAction::Update);
    assert!(reactive_step.digest_changed);

    let removed_step = rb.files.iter().find(|f| f.path == ".config/new-only-in-gen2.conf").expect("removed");
    assert_eq!(removed_step.action, PlanAction::Remove);

    let seeded_step = rb.files.iter().find(|f| f.path == ".config/onix/local-overrides.kdl").expect("seeded");
    assert_eq!(seeded_step.action, PlanAction::SeedSkip);

    assert_eq!(rb.reload_hooks_to_run.len(), 1);
    assert_eq!(rb.reload_hooks_to_run[0].name, "niri-reload");

    // Summaries and CAS fences
    let summaries = summarize_generations(&ledger).expect("summaries");
    assert_eq!(summaries.len(), 2);
    assert!(!summaries[0].active);
    assert!(summaries[1].active);
    assert_eq!(summaries[1].immutable_count, 2);
    assert_eq!(summaries[1].reactive_count, 1);
    assert_eq!(summaries[1].seeded_count, 1);

    assert_eq!(parse_generation_expectation("empty").expect("empty"), GenerationExpectation::Empty);
    assert_eq!(parse_generation_expectation("2").expect("gen 2"), GenerationExpectation::Generation {
        generation: 2
    });
    assert!(parse_generation_expectation("0").is_err());
    assert!(check_expected_generation(GenerationExpectation::Generation { generation: 2 }, Some(2)).is_ok());
    assert!(matches!(
        check_expected_generation(GenerationExpectation::Empty, Some(2)),
        Err(HomeError::GenerationMismatch {
            expected: None,
            actual: Some(2)
        })
    ));
}

#[test]
fn diff_and_status_detect_live_drift_and_ignore_seeded_user_edits() {
    let manifest = sample_manifest();
    let ledger = ledger_from_manifest(&manifest, 1, None);
    let mut snap = snapshot_matching_manifest(&manifest);

    // User edits seeded file -> status stays clean!
    snap.entries.insert(String::from(".config/onix/local-overrides.kdl"), FsEntryState::RegularFile {
        blake3: content_blake3(b"custom user edits"),
        mode: DEFAULT_REACTIVE_MODE,
    });
    let status_clean = plan_home_status(Some(&ledger), &snap).expect("status");
    assert!(status_clean.clean);
    assert_eq!(status_clean.tiers.immutable, 1);
    assert_eq!(status_clean.tiers.reactive, 1);
    assert_eq!(status_clean.tiers.seeded, 1);
    assert_eq!(status_clean.tiers.user_units, 1);

    // Tamper immutable file -> status detects drift AND diff flags UnmanagedConflict!
    snap.entries.insert(String::from(".config/onix/manifest.json"), FsEntryState::RegularFile {
        blake3: content_blake3(b"tampered"),
        mode: DEFAULT_IMMUTABLE_MODE,
    });
    let status_drifted = plan_home_status(Some(&ledger), &snap).expect("status drifted");
    assert!(!status_drifted.clean);
    assert_eq!(status_drifted.drifted.len(), 1);
    assert_eq!(status_drifted.drifted[0].drift, DriftKind::ContentChanged);

    let diff = plan_home_diff(&manifest, Some(&ledger), &snap).expect("diff");
    assert!(!diff.in_sync);
    assert_eq!(diff.conflict_count, 1);
}

#[test]
fn rejects_chained_env_unknown_env_flags_multicall_shells_and_alnum_flags() {
    let bypasses: &[&[&str]] = &[
        &["env", "env", "sh", "-c", "id"],
        &["/usr/bin/env", "--", "/usr/bin/env", "bash", "-c", "id"],
        &["env", "FOO=1", "env", "BAR=2", "dash", "-ec", "id"],
        &["env", "-a", "safe", "sh", "-c", "id"],
        &["env", "-P", "/bin", "sh", "-c", "id"],
        &["env", "--argv0=safe", "sh", "-c", "id"],
        &["env", "-iS", "sh -c id"],
        &["env", "-u"],
        &["busybox", "sh", "-c", "id"],
        &["/bin/busybox", "ash", "-c", "id"],
        &["toybox", "sh", "-c", "id"],
        &["busybox", "env", "sh", "-c", "id"],
        &["env", "busybox", "sh", "-c", "id"],
        &["zsh", "-1c", "id"],
        &["bash", "--command=id"],
        &["mksh", "-c", "id"],
    ];
    for case in bypasses {
        let argv: Vec<String> = case.iter().map(|s| s.to_string()).collect();
        assert!(
            matches!(validate_reload_hook_argv("bypass", &argv), Err(HomeError::InvalidReloadHookArgv { .. })),
            "must reject shell bypass {case:?}"
        );
    }

    // Safe env wrappers with explicit allowed flags and direct target argv still pass.
    validate_reload_hook_argv("safe-env", &[
        String::from("/usr/bin/env"),
        String::from("-i"),
        String::from("FOO=1"),
        String::from("-u"),
        String::from("BAR"),
        String::from("niri"),
        String::from("msg"),
        String::from("action"),
        String::from("load-config-file"),
    ])
    .expect("safe env wrapper must pass");
}

#[test]
fn rejects_reload_hook_on_non_reactive_files_and_invalid_credential_unit() {
    let mut m_imm = sample_manifest();
    m_imm.files.get_mut(".config/onix/manifest.json").expect("imm").reload_hook = Some(String::from("niri-reload"));
    assert_eq!(
        m_imm.validate(),
        Err(HomeError::ReloadHookRequiresReactive {
            path: String::from(".config/onix/manifest.json"),
            hook: String::from("niri-reload"),
        })
    );

    let mut m_seed = sample_manifest();
    m_seed.files.get_mut(".config/onix/local-overrides.kdl").expect("seed").reload_hook =
        Some(String::from("niri-reload"));
    assert_eq!(
        m_seed.validate(),
        Err(HomeError::ReloadHookRequiresReactive {
            path: String::from(".config/onix/local-overrides.kdl"),
            hook: String::from("niri-reload"),
        })
    );

    let mut m_cred = sample_manifest();
    m_cred.credentials.get_mut("swarm_key").expect("cred").unit = String::from("../not-a-unit");
    assert!(matches!(
        m_cred.validate(),
        Err(HomeError::InvalidIdentifier { field, .. }) if field == "credentials.unit"
    ));
}

#[test]
fn ledger_validate_rejects_tampered_unit_path_backups_and_reload_hooks() {
    let manifest = sample_manifest();

    // 1. Tampered user_units[*].path escaping .config/systemd/user/
    let mut bad_unit_path = ledger_from_manifest(&manifest, 1, None);
    bad_unit_path
        .generations
        .get_mut(&1)
        .expect("g1")
        .user_units
        .get_mut("onix-sync.service")
        .expect("unit")
        .path = String::from(".bashrc");
    assert!(matches!(bad_unit_path.validate(), Err(HomeError::InvalidLedger { .. })));

    // 2. Traversal path in backup_blobs key
    let mut bad_backup_key = ledger_from_manifest(&manifest, 1, None);
    bad_backup_key
        .generations
        .get_mut(&1)
        .expect("g1")
        .backup_blobs
        .insert(String::from("../outside.conf"), BackupEntry::Absent);
    assert!(matches!(bad_backup_key.validate(), Err(HomeError::InvalidRelativePath { .. })));

    // 3. Invalid digest in backup_blobs
    let mut bad_backup_digest = ledger_from_manifest(&manifest, 1, None);
    bad_backup_digest.generations.get_mut(&1).expect("g1").backup_blobs.insert(
        String::from(".config/a.conf"),
        BackupEntry::RegularFile {
            blob_blake3: String::from("not-hex"),
            permissions: 0o644,
        },
    );
    assert!(matches!(bad_backup_digest.validate(), Err(HomeError::InvalidBlake3Hex { .. })));

    // 4. Invalid permissions in backup_blobs
    let mut bad_backup_perms = ledger_from_manifest(&manifest, 1, None);
    bad_backup_perms.generations.get_mut(&1).expect("g1").backup_blobs.insert(
        String::from(".config/a.conf"),
        BackupEntry::RegularFile {
            blob_blake3: content_blake3(b"ok"),
            permissions: 0o4755,
        },
    );
    assert!(matches!(bad_backup_perms.validate(), Err(HomeError::InvalidPermissions { .. })));

    // 5. Shell-eval reload_hook smuggled in ledger
    let mut bad_hook = ledger_from_manifest(&manifest, 1, None);
    bad_hook.generations.get_mut(&1).expect("g1").reload_hooks.insert(String::from("evil"), vec![
        String::from("sh"),
        String::from("-c"),
        String::from("id"),
    ]);
    assert!(matches!(bad_hook.validate(), Err(HomeError::InvalidReloadHookArgv { .. })));
}

#[test]
fn rollback_preserves_multi_gen_adopt_backups_seeded_backups_and_detects_live_drift() {
    let m1 = sample_manifest();

    // Gen 2: adopts pre-existing unmanaged `.config/adopted.conf` AND converts seeded file to
    // immutable.
    let mut m2 = m1.clone();
    m2.files.insert(String::from(".config/adopted.conf"), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: None,
        content: Some(String::from("managed-v2\n")),
        permissions: None,
        reload_hook: None,
        blake3: None,
    });
    m2.files.get_mut(".config/onix/local-overrides.kdl").expect("seeded").mode = FileOwnershipMode::Immutable;
    m2.files.get_mut(".config/onix/local-overrides.kdl").expect("seeded").content =
        Some(String::from("// locked-v2\n"));

    // Gen 3: updates another file; `.config/adopted.conf` and `local-overrides.kdl` are unchanged so
    // Gen 3 has NO backup_blobs for them.
    let mut m3 = m2.clone();
    let imm3 = m3.files.get_mut(".config/onix/manifest.json").expect("imm");
    imm3.content = Some(String::from("{\"ok\":true,\"v\":3}\n"));
    imm3.blake3 = Some(content_blake3(b"{\"ok\":true,\"v\":3}\n"));

    let mut ledger = ledger_from_manifest(&m1, 1, None);
    let mut gen2 = ledger_from_manifest(&m2, 2, Some(1)).generations.remove(&2).expect("g2");
    let adopted_backup = BackupEntry::RegularFile {
        blob_blake3: content_blake3(b"original-unmanaged\n"),
        permissions: 0o600,
    };
    let seeded_backup = BackupEntry::RegularFile {
        blob_blake3: content_blake3(b"// user-custom-seed\n"),
        permissions: 0o644,
    };
    gen2.backup_blobs.insert(String::from(".config/adopted.conf"), adopted_backup.clone());
    gen2.backup_blobs.insert(String::from(".config/onix/local-overrides.kdl"), seeded_backup.clone());
    let gen3 = ledger_from_manifest(&m3, 3, Some(2)).generations.remove(&3).expect("g3");
    ledger.generations.insert(2, gen2);
    ledger.generations.insert(3, gen3);
    ledger.active_generation = Some(3);
    ledger.next_generation = 4;

    // Clean live snapshot matching Gen 3 -> rollback --to 1 restores BOTH Gen 2 backups!
    let snap3 = snapshot_matching_manifest(&m3);
    let rb = plan_home_rollback(&ledger, Some(1), &snap3, ConflictPolicy::FailClosed).expect("rb");
    assert!(rb.conflicts.is_empty());
    let adopted_step = rb.files.iter().find(|f| f.path == ".config/adopted.conf").expect("adopted");
    assert_eq!(adopted_step.action, PlanAction::Update);
    assert_eq!(adopted_step.restore_backup, Some(adopted_backup));
    let seeded_step = rb.files.iter().find(|f| f.path == ".config/onix/local-overrides.kdl").expect("seeded");
    assert_eq!(seeded_step.action, PlanAction::Update);
    assert_eq!(seeded_step.restore_backup, Some(seeded_backup));

    // Locally modified active file -> fails closed unless ConflictPolicy::Adopt!
    let mut drifted_snap = snap3.clone();
    drifted_snap.entries.insert(String::from(".config/onix/manifest.json"), FsEntryState::RegularFile {
        blake3: content_blake3(b"local-user-edit\n"),
        mode: DEFAULT_IMMUTABLE_MODE,
    });
    let fail_rb = plan_home_rollback(&ledger, Some(1), &drifted_snap, ConflictPolicy::FailClosed).expect("fail rb");
    assert_eq!(fail_rb.conflicts.len(), 1);
    assert!(matches!(fail_rb.conflicts[0].reason, ConflictReason::LocallyModifiedManagedFile { .. }));

    let adopt_rb = plan_home_rollback(&ledger, Some(1), &drifted_snap, ConflictPolicy::Adopt).expect("adopt rb");
    assert!(adopt_rb.conflicts.is_empty());
}

#[test]
fn ledger_prune_oldest_non_active_respects_max_generations_and_keeps_active() {
    let m = sample_manifest();
    let base = ledger_from_manifest(&m, 1, None);
    let template = base.generations.get(&1).expect("g1").clone();
    let mut ledger = HomeLedger::empty();
    let max_gens = u64::from(crate::ledger::MAX_GENERATIONS);
    for id in 1..=max_gens {
        let mut rec = template.clone();
        rec.generation = id;
        rec.parent_generation = if id > 1 { Some(id - 1) } else { None };
        ledger.generations.insert(id, rec);
    }
    // Pin active_generation to generation 1 (the oldest!) to prove active is NEVER evicted.
    ledger.active_generation = Some(1);
    ledger.next_generation = max_gens + 1;
    ledger.validate().expect("full ledger valid");

    let pruned = ledger.prune_oldest_non_active(crate::ledger::MAX_GENERATIONS - 1);
    assert_eq!(pruned, vec![2]);
    assert!(ledger.generations.contains_key(&1), "active generation must not be evicted");
    assert!(!ledger.generations.contains_key(&2), "oldest non-active generation must be evicted");

    let mut next_rec = template;
    next_rec.generation = max_gens + 1;
    next_rec.parent_generation = Some(1);
    ledger.generations.insert(max_gens + 1, next_rec);
    ledger.active_generation = Some(max_gens + 1);
    ledger.next_generation = max_gens + 2;
    ledger.validate().expect("pruned + inserted ledger must stay valid");
}

#[test]
fn rollback_backup_follows_parent_lineage_and_never_resurrects_forward() {
    let m1 = sample_manifest();
    let mut m_with_foo = m1.clone();
    m_with_foo.files.insert(String::from(".config/foo.conf"), HomeFileSpec {
        mode: FileOwnershipMode::Reactive,
        source_path: None,
        content: Some(String::from("managed-foo\n")),
        permissions: None,
        reload_hook: None,
        blake3: None,
    });

    let adopted_backup = BackupEntry::RegularFile {
        blob_blake3: content_blake3(b"handwritten-precious-user-config\n"),
        permissions: 0o600,
    };

    // Case 1: Branched rollback (Gen 1 -> Gen 2 creates foo [Absent], rolled back to 1,
    // user writes foo, Gen 3 adopts foo [parent=1, RegularFile]). Rollback 3 -> 1 MUST restore Gen 3's
    // RegularFile!
    let mut branched = ledger_from_manifest(&m1, 1, None);
    let mut g2 = ledger_from_manifest(&m_with_foo, 2, Some(1)).generations.remove(&2).expect("g2");
    g2.backup_blobs.insert(String::from(".config/foo.conf"), BackupEntry::Absent);
    let mut g3 = ledger_from_manifest(&m_with_foo, 3, Some(1)).generations.remove(&3).expect("g3");
    g3.backup_blobs.insert(String::from(".config/foo.conf"), adopted_backup.clone());
    branched.generations.insert(2, g2);
    branched.generations.insert(3, g3);
    branched.active_generation = Some(3);
    branched.next_generation = 4;

    let snap_foo = snapshot_matching_manifest(&m_with_foo);
    let rb_branched =
        plan_home_rollback(&branched, Some(1), &snap_foo, ConflictPolicy::FailClosed).expect("rb branched");
    assert!(rb_branched.conflicts.is_empty());
    let foo_step = rb_branched.files.iter().find(|f| f.path == ".config/foo.conf").expect("foo");
    assert_eq!(foo_step.action, PlanAction::Update);
    assert_eq!(foo_step.restore_backup, Some(adopted_backup.clone()));

    // Case 2: Linear create (Gen 2, Absent) -> remove (Gen 3) -> re-adopt (Gen 4, RegularFile).
    // Rollback 4 -> 1 MUST stop at unmanaged Gen 3 and restore Gen 4's RegularFile (not Gen 2's
    // Absent)!
    let mut linear = ledger_from_manifest(&m1, 1, None);
    let mut lg2 = ledger_from_manifest(&m_with_foo, 2, Some(1)).generations.remove(&2).expect("lg2");
    lg2.backup_blobs.insert(String::from(".config/foo.conf"), BackupEntry::Absent);
    let lg3 = ledger_from_manifest(&m1, 3, Some(2)).generations.remove(&3).expect("lg3");
    let mut lg4 = ledger_from_manifest(&m_with_foo, 4, Some(3)).generations.remove(&4).expect("lg4");
    lg4.backup_blobs.insert(String::from(".config/foo.conf"), adopted_backup.clone());
    linear.generations.insert(2, lg2);
    linear.generations.insert(3, lg3);
    linear.generations.insert(4, lg4);
    linear.active_generation = Some(4);
    linear.next_generation = 5;

    let rb_linear = plan_home_rollback(&linear, Some(1), &snap_foo, ConflictPolicy::FailClosed).expect("rb linear");
    assert!(rb_linear.conflicts.is_empty());
    let foo_linear = rb_linear.files.iter().find(|f| f.path == ".config/foo.conf").expect("foo linear");
    assert_eq!(foo_linear.action, PlanAction::Update);
    assert_eq!(foo_linear.restore_backup, Some(adopted_backup.clone()));

    // Case 3: Forward rollback (Gen 1 adopted foo, Gen 2 removed foo; active=1 -> rollback --to 2)
    // MUST remove foo to match Gen 2, NOT resurrect Gen 1's pre-Gen-1 backup!
    let mut forward = ledger_from_manifest(&m_with_foo, 1, None);
    forward
        .generations
        .get_mut(&1)
        .expect("fg1")
        .backup_blobs
        .insert(String::from(".config/foo.conf"), adopted_backup);
    let fg2 = ledger_from_manifest(&m1, 2, Some(1)).generations.remove(&2).expect("fg2");
    forward.generations.insert(2, fg2);
    forward.active_generation = Some(1);
    forward.next_generation = 3;

    let rb_fwd = plan_home_rollback(&forward, Some(2), &snap_foo, ConflictPolicy::FailClosed).expect("rb fwd");
    assert!(rb_fwd.conflicts.is_empty());
    let foo_fwd = rb_fwd.files.iter().find(|f| f.path == ".config/foo.conf").expect("foo fwd");
    assert_eq!(foo_fwd.action, PlanAction::Remove);
    assert_eq!(foo_fwd.restore_backup, None);
}

#[test]
fn classify_hm_entry_three_tiers_user_units_and_skips() {
    // Seeded paths (0644, no reload hook)
    for seeded in [
        ".config/noctalia/settings.json",
        ".config/rio/config.toml",
        ".config/wezterm/wezterm.lua",
        ".config/onix-theme/preferences.json",
        ".config/onix/local-overrides.kdl",
        ".config/vesktop/settings.json",
        ".claude/settings.json",
        ".gemini/settings.json",
        ".omp/config.toml",
    ] {
        assert_eq!(
            classify_hm_entry(seeded),
            HmEntryDisposition::File {
                mode: FileOwnershipMode::Seeded,
                permissions: FilePermissions::WRITABLE_DEFAULT,
                reload_hook: None,
            },
            "expected seeded for {seeded}"
        );
    }

    // Reactive paths (0644 + typed reload_hook)
    assert_eq!(classify_hm_entry(".config/niri/config.kdl"), HmEntryDisposition::File {
        mode: FileOwnershipMode::Reactive,
        permissions: FilePermissions::WRITABLE_DEFAULT,
        reload_hook: Some(String::from(NIRI_RELOAD_HOOK)),
    });
    for themed in [
        ".config/fuzzel/fuzzel.ini",
        ".config/helix/config.toml",
        ".config/btop/btop.conf",
    ] {
        assert_eq!(
            classify_hm_entry(themed),
            HmEntryDisposition::File {
                mode: FileOwnershipMode::Reactive,
                permissions: FilePermissions::WRITABLE_DEFAULT,
                reload_hook: Some(String::from(ONIX_THEME_SEED_HOOK)),
            },
            "expected reactive onix-theme-seed for {themed}"
        );
    }

    // Immutable paths (0444, no reload hook)
    for immutable in [
        ".config/fish/config.fish",
        ".config/starship.toml",
        ".config/git/config",
        ".config/onix/banner.txt",
    ] {
        assert_eq!(
            classify_hm_entry(immutable),
            HmEntryDisposition::File {
                mode: FileOwnershipMode::Immutable,
                permissions: FilePermissions::IMMUTABLE_DEFAULT,
                reload_hook: None,
            },
            "expected immutable for {immutable}"
        );
    }

    // Valid systemd user units
    assert_eq!(
        classify_hm_entry(".config/systemd/user/onix-sync.service"),
        HmEntryDisposition::UserUnit(String::from("onix-sync.service"))
    );
    assert_eq!(
        classify_hm_entry(".config/systemd/user/onix-sync.timer"),
        HmEntryDisposition::UserUnit(String::from("onix-sync.timer"))
    );
    assert_eq!(
        classify_hm_entry(".config/systemd/user/watch-cfg.path"),
        HmEntryDisposition::UserUnit(String::from("watch-cfg.path"))
    );
    assert_eq!(
        classify_hm_entry(".config/systemd/user/yubikey-agent.socket"),
        HmEntryDisposition::UserUnit(String::from("yubikey-agent.socket"))
    );
    assert_eq!(
        classify_hm_entry(".config/systemd/user/tray.target"),
        HmEntryDisposition::UserUnit(String::from("tray.target"))
    );

    // Systemd .wants entries map to UserUnitWants; .requires and invalid units still skip.
    assert_eq!(
        classify_hm_entry(".config/systemd/user/default.target.wants/onix-sync.service"),
        HmEntryDisposition::UserUnitWants {
            target: String::from("default.target"),
            unit: String::from("onix-sync.service"),
        }
    );
    assert_eq!(
        classify_hm_entry(".config/systemd/user/graphical-session.target.requires/foo.service"),
        HmEntryDisposition::Skip(HmSkipReason::SystemdSymlinkDir)
    );
    assert_eq!(
        classify_hm_entry(".config/systemd/user/custom.mount"),
        HmEntryDisposition::Skip(HmSkipReason::InvalidUserUnit)
    );
    assert_eq!(
        classify_hm_entry(".config/systemd/user/-bad.service"),
        HmEntryDisposition::Skip(HmSkipReason::InvalidUserUnit)
    );
    assert_eq!(
        classify_hm_entry(".config/fish/config.fish.hm-bak"),
        HmEntryDisposition::Skip(HmSkipReason::HmBackup)
    );
    assert_eq!(classify_hm_entry(".hm-bak"), HmEntryDisposition::Skip(HmSkipReason::HmBackup));
    assert_eq!(classify_hm_entry("/etc/passwd"), HmEntryDisposition::Skip(HmSkipReason::InvalidPath));
    assert_eq!(classify_hm_entry("../escape"), HmEntryDisposition::Skip(HmSkipReason::InvalidPath));
    assert_eq!(classify_hm_entry(".config/bad\x07file"), HmEntryDisposition::Skip(HmSkipReason::InvalidPath));
}

#[test]
fn classify_hm_entry_blocks_all_plaintext_secret_patterns() {
    for secret_path in [
        ".ssh/id_ed25519",
        ".ssh/id_rsa",
        ".ssh/work/id_ed25519",
        ".config/ssh/id_rsa",
        ".ssh/github",
        ".ssh/deploy",
        ".ssh/identity",
        ".gnupg/secring.gpg",
        ".gnupg/private-keys-v1.d/abc.key",
        ".config/sops/age/keys.txt",
        ".config/age/key.agekey",
        ".config/vault/backup.age",
        ".config/gpg/key.asc",
        ".config/tls/client.p12",
        ".config/tls/client.pfx",
        ".config/keepass/db.kdbx",
        ".config/tls/client.pem",
        ".config/tls/server.KEY",
        ".local/share/onix/credentials/kiln-client.token",
        ".config/gh/api_token",
        ".config/gh/oauth_token.json",
        ".config/gh/api-token",
        ".config/gh/oauth-token.json",
        ".config/app/token",
        ".config/app/token.json",
        ".config/app/tokens.json",
        ".claude/.credentials.json",
        ".gemini/oauth_creds.json",
        ".config/gcloud/application_default_credentials.json",
        ".aws/credentials",
        ".cargo/credentials.toml",
        ".git-credentials",
        ".config/app/auth.json",
        ".npmrc",
        ".pypirc",
        ".netrc",
        ".docker/config.json",
        ".kube/config",
        ".config/gh/hosts.yml",
        ".env",
        ".config/app/.env.local",
        ".config/sops/secrets.yaml",
        ".config/app/my-SECRET-env",
        ".config/systemd/user/secret-agent.service",
    ] {
        let disp = classify_hm_entry(secret_path);
        assert_eq!(
            disp,
            HmEntryDisposition::Skip(HmSkipReason::PlaintextSecret),
            "expected secret skip for {secret_path}"
        );
        if let HmEntryDisposition::Skip(reason) = disp {
            assert!(reason.is_secret());
        }
    }

    // Explicit SSH public/config allowlist MUST remain allowed!
    for allowed_ssh in [
        ".ssh/config",
        ".ssh/config.d/work.conf",
        ".ssh/id_ed25519.pub",
        ".ssh/known_hosts",
        ".ssh/known_hosts.old",
        ".ssh/authorized_keys",
        ".ssh/environment",
    ] {
        assert_eq!(
            classify_hm_entry(allowed_ssh),
            HmEntryDisposition::File {
                mode: FileOwnershipMode::Immutable,
                permissions: FilePermissions::IMMUTABLE_DEFAULT,
                reload_hook: None,
            },
            "expected allowed SSH config/public key for {allowed_ssh}"
        );
    }

    // Default onix-theme-seed hook includes --quiet for OnixOS parity.
    assert_eq!(
        default_reload_hook_argv(ONIX_THEME_SEED_HOOK),
        Some(vec![
            String::from("onix-theme"),
            String::from("seed"),
            String::from("--quiet"),
        ])
    );
}

#[test]
fn build_imported_manifest_populates_only_referenced_hooks_and_summary() {
    let entries = vec![
        HmImportedFile {
            rel_path: String::from(".config/fish/config.fish"),
            content: Some(String::from("set -gx EDITOR hx\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".local/bin/hello"),
            content: Some(String::from("#!/usr/bin/env nu\nprint 'hi'\n")),
            is_executable: true,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/niri/config.kdl"),
            content: Some(String::from("binds { Mod+Return { spawn \"rio\"; } }\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/onix/local-overrides.kdl"),
            content: Some(String::from("// user overrides\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/onix-sync.service"),
            content: Some(String::from("[Unit]\nDescription=Sync\n[Service]\nExecStart=/usr/bin/true\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".ssh/id_ed25519"),
            content: Some(String::from("PRIVATE KEY")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/fish/config.fish.hm-bak"),
            content: Some(String::from("old")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/bin.dat"),
            content: Some(String::from("has\0nul")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
    ];

    let build = build_imported_manifest("brittonr", &entries, &BTreeMap::new()).expect("build imported manifest");
    assert_eq!(build.summary.immutable_count, 2);
    assert_eq!(build.summary.reactive_count, 1);
    assert_eq!(build.summary.seeded_count, 1);
    assert_eq!(build.summary.user_units_count, 1);
    assert_eq!(build.summary.skipped_count, 3);
    assert_eq!(build.summary.skipped_secrets_count, 1);

    // Only niri-reload should be populated (onix-theme-seed was not referenced).
    assert_eq!(build.manifest.reload_hooks.len(), 1);
    assert!(build.manifest.reload_hooks.contains_key(NIRI_RELOAD_HOOK));
    assert!(!build.manifest.reload_hooks.contains_key(ONIX_THEME_SEED_HOOK));

    // Executable immutable file gets 0555 while regular immutable file gets 0444.
    assert_eq!(build.manifest.files[".local/bin/hello"].permissions, Some(FilePermissions::IMMUTABLE_EXEC));
    assert_eq!(
        build.manifest.files[".config/fish/config.fish"].permissions,
        Some(FilePermissions::IMMUTABLE_DEFAULT)
    );

    // JSON round-trip via HomeManifest::parse_json.
    let json = serde_json::to_string_pretty(&build.manifest).expect("serialize");
    let parsed = HomeManifest::parse_json(&json).expect("parse_json");
    assert_eq!(parsed, build.manifest);
    assert_eq!(parsed.canonical_blake3(), build.manifest.canonical_blake3());
}

#[test]
fn render_manifest_nickel_escapes_special_chars_and_is_deterministic() {
    let mut manifest = sample_manifest();
    manifest.files.insert(String::from(".config/starship.toml"), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: None,
        content: Some(String::from(
            "format = \"%{not_interp} \\%{also_lit} \\\"quoted\\\" \\\\ \t\r\n\x1b[32mgreen\x1b[0m\"\n",
        )),
        permissions: Some(FilePermissions::IMMUTABLE_DEFAULT),
        reload_hook: None,
        blake3: None,
    });
    manifest.validate().expect("valid manifest");

    let ncl_a = render_manifest_nickel(&manifest);
    let ncl_b = render_manifest_nickel(&manifest);
    assert_eq!(ncl_a, ncl_b, "Nickel output must be deterministic");
    assert!(ncl_a.contains("schema = \"mantle.home-manifest.v1\","));
    assert!(ncl_a.contains("\\%{not_interp}"), "must escape Nickel interpolation %{{");
    assert!(ncl_a.contains("\\\\\\%{also_lit}"), "must preserve escaped backslash before %{{");
    assert!(ncl_a.contains("\\x1b[32m"), "must escape ASCII control characters");
}

#[test]
fn evaluate_doctor_covers_healthy_degraded_and_unhealthy_states() {
    let base_healthy = DoctorObservation {
        has_state_dir: true,
        state_dir_mode: Some(EXPECTED_STATE_DIR_MODE),
        has_blobs_dir: true,
        blobs_dir_mode: Some(EXPECTED_STATE_DIR_MODE),
        has_ledger_file: true,
        ledger_file_mode: Some(EXPECTED_LEDGER_MODE),
        ledger: LedgerHealth::Valid {
            active_generation: Some(3),
            generation_count: 3,
        },
        blob_permission_violations: Vec::new(),
        unexpected_blob_entries: Vec::new(),
        missing_blobs: Vec::new(),
        corrupted_blobs: Vec::new(),
        managed_file_permission_violations: Vec::new(),
        broken_managed_symlinks: Vec::new(),
        drifted_paths: Vec::new(),
        hm_bak_paths: Vec::new(),
        has_vault_socket: false,
        has_vault_client_key: false,
        requires_vault_credentials: false,
        vault_detail: None,
    };

    let healthy = evaluate_doctor(&base_healthy);
    assert_eq!(healthy.schema, HOME_DOCTOR_SCHEMA);
    assert_eq!(healthy.status, DoctorStatus::Healthy);
    assert_eq!(healthy.active_generation, Some(3));
    assert_eq!(healthy.summary.total_checks, 8);
    assert_eq!(healthy.summary.pass_count, 8);
    assert_eq!(healthy.summary.warn_count, 0);
    assert_eq!(healthy.summary.fail_count, 0);

    // Reachable vault + credentials declared + enrolled key present -> Healthy!
    let mut enrolled_vault_obs = base_healthy.clone();
    enrolled_vault_obs.has_vault_socket = true;
    enrolled_vault_obs.has_vault_client_key = true;
    enrolled_vault_obs.requires_vault_credentials = true;
    let enrolled_vault = evaluate_doctor(&enrolled_vault_obs);
    assert_eq!(enrolled_vault.status, DoctorStatus::Healthy);

    // MEDIUM-B: Reachable vault + credentials declared + NO client Ed25519 key -> Unhealthy (Fail)!
    let mut missing_key_obs = base_healthy.clone();
    missing_key_obs.has_vault_socket = true;
    missing_key_obs.has_vault_client_key = false;
    missing_key_obs.requires_vault_credentials = true;
    let missing_key = evaluate_doctor(&missing_key_obs);
    assert_eq!(missing_key.status, DoctorStatus::Unhealthy);
    assert_eq!(missing_key.summary.fail_count, 1);
    let vault_chk = missing_key.checks.iter().find(|c| c.name == "vault_socket").expect("vault_socket check");
    assert_eq!(vault_chk.status, DoctorCheckStatus::Fail);
    assert!(vault_chk.detail.contains("no client Ed25519 key found"), "detail={}", vault_chk.detail);

    // Degraded: drift + .hm-bak clutter + missing vault socket when credentials required.
    let mut degraded_obs = base_healthy.clone();
    degraded_obs.drifted_paths.push(String::from(".config/niri/config.kdl"));
    degraded_obs.hm_bak_paths.push(String::from(".config/fish/config.fish.hm-bak"));
    degraded_obs.requires_vault_credentials = true;
    let degraded = evaluate_doctor(&degraded_obs);
    assert_eq!(degraded.status, DoctorStatus::Degraded);
    assert_eq!(degraded.summary.fail_count, 0);
    assert_eq!(degraded.summary.warn_count, 3);
    assert_eq!(degraded.summary.drift_count, 1);
    assert_eq!(degraded.summary.hm_bak_count, 1);

    // Unhealthy: corrupt ledger + bad state/ledger perms + bad/corrupt/unexpected blobs + broken
    // symlink.
    let mut unhealthy_obs = base_healthy;
    unhealthy_obs.ledger = LedgerHealth::Corrupt {
        error: String::from("truncated JSON"),
    };
    unhealthy_obs.state_dir_mode = Some(0o1700);
    unhealthy_obs.ledger_file_mode = Some(0o0644);
    unhealthy_obs.blob_permission_violations.push(PermissionViolation {
        path: String::from("blobs/abcd"),
        expected_mode: EXPECTED_BLOB_MODE,
        actual_mode: 0o0644,
    });
    unhealthy_obs.unexpected_blob_entries.push(String::from("blobs/rogue-link"));
    unhealthy_obs.corrupted_blobs.push(String::from("deadbeef"));
    unhealthy_obs.broken_managed_symlinks.push(String::from(".config/onix/linked.txt"));
    let unhealthy = evaluate_doctor(&unhealthy_obs);
    assert_eq!(unhealthy.status, DoctorStatus::Unhealthy);
    assert_eq!(unhealthy.active_generation, None);
    assert_eq!(unhealthy.summary.fail_count, 4);
    assert_eq!(unhealthy.summary.permission_violation_count, 3);
    assert_eq!(unhealthy.summary.broken_symlink_count, 1);
}

#[test]
fn large_immutable_store_files_emit_source_path_and_blake3_while_small_and_mutable_stay_inline() {
    use crate::INLINE_STORE_FILE_THRESHOLD_BYTES;

    let large_nix_body = "x".repeat(INLINE_STORE_FILE_THRESHOLD_BYTES + 1);
    let large_mantle_body = "y".repeat(INLINE_STORE_FILE_THRESHOLD_BYTES + 512);
    let exact_boundary_body = "z".repeat(INLINE_STORE_FILE_THRESHOLD_BYTES);
    let large_reactive_body = "r".repeat(INLINE_STORE_FILE_THRESHOLD_BYTES + 128);
    let large_seeded_body = "s".repeat(INLINE_STORE_FILE_THRESHOLD_BYTES + 128);
    let large_local_body = "l".repeat(INLINE_STORE_FILE_THRESHOLD_BYTES + 128);

    let nix_store_path = String::from("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-large-theme.tmTheme");
    let mantle_store_path = String::from("/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-large-dict.txt");

    let entries = vec![
        HmImportedFile {
            rel_path: String::from(".config/bat/themes/large.tmTheme"),
            content: Some(large_nix_body.clone()),
            is_executable: false,
            source_path: Some(nix_store_path.clone()),
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/spell/large.dict"),
            content: Some(large_mantle_body.clone()),
            is_executable: true,
            source_path: Some(mantle_store_path.clone()),
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/app/exact-4k.conf"),
            content: Some(exact_boundary_body.clone()),
            is_executable: false,
            source_path: Some(String::from("/nix/store/cccccccccccccccccccccccccccccccc-exact-4k.conf")),
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/niri/large.kdl"),
            content: Some(large_reactive_body.clone()),
            is_executable: false,
            source_path: Some(String::from("/nix/store/dddddddddddddddddddddddddddddddd-niri.kdl")),
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/wezterm/large.lua"),
            content: Some(large_seeded_body.clone()),
            is_executable: false,
            source_path: Some(String::from("/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-wezterm.lua")),
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/app/local-large.conf"),
            content: Some(large_local_body.clone()),
            is_executable: false,
            source_path: Some(String::from("/tmp/not-a-store/local-large.conf")),
            blake3: None,
        },
    ];

    let build = build_imported_manifest("brittonr", &entries, &BTreeMap::new()).expect("build imported manifest");
    assert_eq!(build.summary.immutable_count, 4);
    assert_eq!(build.summary.reactive_count, 1);
    assert_eq!(build.summary.seeded_count, 1);

    // > 4 KiB immutable /nix/store/ file -> store-backed source_path + blake3, no inline content.
    let nix_spec = &build.manifest.files[".config/bat/themes/large.tmTheme"];
    assert_eq!(nix_spec.mode, FileOwnershipMode::Immutable);
    assert_eq!(nix_spec.source_path.as_deref(), Some(nix_store_path.as_str()));
    assert_eq!(nix_spec.content, None);
    assert_eq!(nix_spec.blake3, Some(content_blake3(large_nix_body.as_bytes())));

    // > 4 KiB immutable /mantle/store/ file -> store-backed source_path + blake3, exec perms kept.
    let mantle_spec = &build.manifest.files[".config/spell/large.dict"];
    assert_eq!(mantle_spec.mode, FileOwnershipMode::Immutable);
    assert_eq!(mantle_spec.source_path.as_deref(), Some(mantle_store_path.as_str()));
    assert_eq!(mantle_spec.content, None);
    assert_eq!(mantle_spec.permissions, Some(FilePermissions::IMMUTABLE_EXEC));
    assert_eq!(mantle_spec.blake3, Some(content_blake3(large_mantle_body.as_bytes())));

    // == 4 KiB immutable store file -> stays inline.
    let boundary_spec = &build.manifest.files[".config/app/exact-4k.conf"];
    assert_eq!(boundary_spec.source_path, None);
    assert_eq!(boundary_spec.content.as_deref(), Some(exact_boundary_body.as_str()));

    // Reactive and Seeded store files > 4 KiB -> stay inline!
    let reactive_spec = &build.manifest.files[".config/niri/large.kdl"];
    assert_eq!(reactive_spec.mode, FileOwnershipMode::Reactive);
    assert_eq!(reactive_spec.source_path, None);
    assert_eq!(reactive_spec.content.as_deref(), Some(large_reactive_body.as_str()));

    let seeded_spec = &build.manifest.files[".config/wezterm/large.lua"];
    assert_eq!(seeded_spec.mode, FileOwnershipMode::Seeded);
    assert_eq!(seeded_spec.source_path, None);
    assert_eq!(seeded_spec.content.as_deref(), Some(large_seeded_body.as_str()));

    // Non-store immutable > 4 KiB -> stays inline.
    let local_spec = &build.manifest.files[".config/app/local-large.conf"];
    assert_eq!(local_spec.source_path, None);
    assert_eq!(local_spec.content.as_deref(), Some(large_local_body.as_str()));

    // Nickel renderer emits source_path + blake3 cleanly without inlining the >4 KiB store payload.
    let ncl = render_manifest_nickel(&build.manifest);
    assert!(ncl.contains(&format!("source_path = \"{nix_store_path}\"")));
    assert!(ncl.contains(&format!("source_path = \"{mantle_store_path}\"")));
    assert!(!ncl.contains(&large_nix_body));
    assert!(!ncl.contains(&large_mantle_body));
}

#[test]
fn iroh_credentials_validate_secret_id_runtime_rel_path_and_reject_legacy_provider() {
    let manifest = sample_manifest();
    assert!(manifest.validate().is_ok());
    let cred = &manifest.credentials["swarm_key"];
    assert_eq!(cred.secret_id(), "machine:aspen3/swarm-news/swarm.key");
    assert_eq!(cred.effective_runtime_rel_path(), "onix/swarm.key");

    let mut default_rel = cred.clone();
    default_rel.runtime_rel_path = None;
    assert_eq!(default_rel.effective_runtime_rel_path(), "swarm-news/swarm.key");

    let mut shared_manifest = sample_manifest();
    shared_manifest.credentials.get_mut("swarm_key").expect("cred").scope = String::from("shared");
    assert!(shared_manifest.validate().is_ok());
    assert_eq!(shared_manifest.credentials["swarm_key"].secret_id(), "shared/swarm-news/swarm.key");

    // Legacy "aspen-vault-socket" JSON is rejected.
    let legacy_json = r#"{
      "schema":"mantle.home-manifest.v1","version":1,"user":"brittonr",
      "credentials":{"k":{"provider":"aspen-vault-socket","scope":"shared","artifact":"a","file":"f","unit":"u"}}
    }"#;
    assert!(matches!(HomeManifest::parse_json(legacy_json), Err(HomeError::InvalidManifestJson { .. })));

    // Invalid scope ("user") rejected.
    let mut bad_scope = sample_manifest();
    bad_scope.credentials.get_mut("swarm_key").expect("cred").scope = String::from("user");
    assert!(
        matches!(bad_scope.validate(), Err(HomeError::InvalidIdentifier { field, .. }) if field == "credentials.scope")
    );

    // Multi-segment vault file rejected.
    let mut bad_file = sample_manifest();
    bad_file.credentials.get_mut("swarm_key").expect("cred").file = String::from("dir/swarm.key");
    assert!(
        matches!(bad_file.validate(), Err(HomeError::InvalidIdentifier { field, .. }) if field == "credentials.file")
    );

    // Traversal in runtime_rel_path rejected.
    let mut bad_rel = sample_manifest();
    bad_rel.credentials.get_mut("swarm_key").expect("cred").runtime_rel_path = Some(String::from("../escape.key"));
    assert!(
        matches!(bad_rel.validate(), Err(HomeError::InvalidRelativePath { field, .. }) if field == "credentials.runtime_rel_path")
    );

    // MEDIUM-A: Colon in credential unit rejected (matches molten-vault-core::validate_unit_name).
    let mut colon_unit = sample_manifest();
    colon_unit.credentials.get_mut("swarm_key").expect("cred").unit = String::from("user:onix-sync.service");
    assert!(
        matches!(colon_unit.validate(), Err(HomeError::InvalidIdentifier { field, .. }) if field == "credentials.unit")
    );
}

#[test]
fn plan_home_apply_merges_pending_hooks_from_active_generation() {
    let manifest = sample_manifest();
    let mut ledger = ledger_from_manifest(&manifest, 1, None);
    let snap = snapshot_matching_manifest(&manifest);

    // Without pending hooks and in sync -> 0 hooks, has_changes == false.
    let clean_plan = plan_home_apply(&manifest, Some(&ledger), &snap, ConflictPolicy::FailClosed).expect("clean plan");
    assert!(clean_plan.reload_hooks_to_run.is_empty());
    assert!(!clean_plan.has_changes);

    // With pending_hooks recorded on active generation -> merged into reload_hooks_to_run and
    // has_changes == true!
    ledger.generations.get_mut(&1).expect("gen 1").pending_hooks.push(String::from("niri-reload"));
    let flush_plan = plan_home_apply(&manifest, Some(&ledger), &snap, ConflictPolicy::FailClosed).expect("flush plan");
    assert_eq!(flush_plan.reload_hooks_to_run.len(), 1);
    assert_eq!(flush_plan.reload_hooks_to_run[0].name, "niri-reload");
    assert!(flush_plan.has_changes);
}

#[test]
fn enabled_user_units_validation_fails_closed_on_invalid_units_and_targets() {
    let mut valid = sample_manifest();
    valid.enabled_user_units.insert(String::from("onix-sync.service"), vec![
        String::from("default.target"),
        String::from("graphical-session.target"),
    ]);
    valid.validate().expect("valid enabled_user_units");

    // Undeclared unit rejected.
    let mut unknown = sample_manifest();
    unknown
        .enabled_user_units
        .insert(String::from("missing.service"), vec![String::from("default.target")]);
    assert!(matches!(unknown.validate(), Err(HomeError::UnknownEnabledUnit { unit }) if unit == "missing.service"));

    // Empty target list rejected.
    let mut empty_targets = sample_manifest();
    empty_targets.enabled_user_units.insert(String::from("onix-sync.service"), Vec::new());
    assert!(matches!(empty_targets.validate(), Err(HomeError::InvalidSystemdTarget { .. })));

    // Duplicate target rejected.
    let mut dup_target = sample_manifest();
    dup_target.enabled_user_units.insert(String::from("onix-sync.service"), vec![
        String::from("default.target"),
        String::from("default.target"),
    ]);
    assert!(matches!(dup_target.validate(), Err(HomeError::DuplicateEnabledTarget { .. })));

    // Too many targets (> 8) rejected.
    let mut too_many = sample_manifest();
    too_many
        .enabled_user_units
        .insert(String::from("onix-sync.service"), (0..9).map(|idx| alloc::format!("t{idx}.target")).collect());
    assert!(matches!(too_many.validate(), Err(HomeError::BoundExceeded { .. })));

    // Traversal, slash, colon, non-.target, leading dash/dot rejected.
    for bad in [
        "../evil.target",
        "sub/default.target",
        "foo:bar.target",
        "default.service",
        "-bad.target",
        ".hidden.target",
        "a..b.target",
        "foo..target",
    ] {
        let mut m = sample_manifest();
        m.enabled_user_units.insert(String::from("onix-sync.service"), vec![String::from(bad)]);
        assert!(
            matches!(m.validate(), Err(HomeError::InvalidSystemdTarget { .. })),
            "target '{bad}' must be rejected"
        );
    }
}

#[test]
fn plan_home_apply_computes_changed_removed_and_flushes_pending_units() {
    let mut manifest = sample_manifest();
    manifest.user_units.insert(
        String::from("onix-other.service"),
        String::from("[Unit]\nDescription=Other\n[Service]\nExecStart=/usr/bin/true\n"),
    );
    let mut ledger = ledger_from_manifest(&manifest, 1, None);
    let snap = snapshot_matching_manifest(&manifest);

    // In sync with no pending_units -> both lists empty.
    let clean = plan_home_apply(&manifest, Some(&ledger), &snap, ConflictPolicy::FailClosed).expect("clean");
    assert!(clean.changed_units.is_empty());
    assert!(clean.removed_units.is_empty());
    assert!(!clean.has_changes);

    // Pending unit recorded from prior --skip-hooks -> merged into changed_units.
    ledger.generations.get_mut(&1).expect("gen 1").pending_units.push(String::from("onix-sync.service"));
    let flushed = plan_home_apply(&manifest, Some(&ledger), &snap, ConflictPolicy::FailClosed).expect("flushed");
    assert_eq!(flushed.changed_units, vec![String::from("onix-sync.service")]);
    assert!(flushed.removed_units.is_empty());
    assert!(flushed.has_changes);

    // Updating one unit + removing another reports exact early-cutoff changed/removed sets.
    ledger.generations.get_mut(&1).expect("gen 1").pending_units.clear();
    let mut updated = manifest.clone();
    updated.user_units.insert(
        String::from("onix-sync.service"),
        String::from("[Unit]\nDescription=Updated\n[Service]\nExecStart=/usr/bin/true\n"),
    );
    updated.user_units.remove("onix-other.service");
    let delta = plan_home_apply(&updated, Some(&ledger), &snap, ConflictPolicy::FailClosed).expect("delta");
    assert_eq!(delta.changed_units, vec![String::from("onix-sync.service")]);
    assert_eq!(delta.removed_units, vec![String::from("onix-other.service")]);
    assert!(delta.has_changes);
}

#[test]
fn ledger_round_trips_profile_bins_profile_dir_enabled_and_pending_units() {
    let mut manifest = sample_manifest();
    manifest
        .enabled_user_units
        .insert(String::from("onix-sync.service"), vec![String::from("default.target")]);
    let mut ledger = ledger_from_manifest(&manifest, 1, None);
    let gen1 = ledger.generations.get_mut(&1).expect("gen 1");
    gen1.profile_bins.insert(String::from("rg"), String::from("/mantle/store/abc123-ripgrep/bin/rg"));
    gen1.profile_dir = Some(String::from("/home/brittonr/.local/state/mantle-home/profiles/gen-1"));
    gen1.pending_units.push(String::from("onix-sync.service"));

    ledger.validate().expect("valid ledger");
    let json = serde_json::to_string(&ledger).expect("serialize");
    let parsed: HomeLedger = serde_json::from_str(&json).expect("deserialize");
    parsed.validate().expect("re-validate");
    assert_eq!(parsed, ledger);
}

#[test]
fn import_hm_binary_and_large_streamed_store_assets_emit_source_path_and_blake3() {
    let png_digest = content_blake3(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff]);
    let font_digest = content_blake3(&[0x00, 0x01, 0x00, 0x00, 0xde, 0xad, 0xbe, 0xef]);
    let nix_icon = String::from("/nix/store/11111111111111111111111111111111-icon.png");
    let mantle_font = String::from("/mantle/store/22222222222222222222222222222222-font.ttf");

    let entries = vec![
        HmImportedFile {
            rel_path: String::from(".local/share/icons/app.png"),
            content: None,
            is_executable: false,
            source_path: Some(nix_icon.clone()),
            blake3: Some(png_digest.clone()),
        },
        HmImportedFile {
            rel_path: String::from(".local/share/fonts/onix.ttf"),
            content: None,
            is_executable: false,
            source_path: Some(mantle_font.clone()),
            blake3: Some(font_digest.clone()),
        },
        // Non-store binary asset (missing store prefix) -> MUST skip as BinaryContent.
        HmImportedFile {
            rel_path: String::from(".config/app/local.bin"),
            content: None,
            is_executable: false,
            source_path: Some(String::from("/tmp/not-a-store/local.bin")),
            blake3: Some(png_digest.clone()),
        },
        // Reactive binary asset -> MUST skip as BinaryContent (reactive must be writable text).
        HmImportedFile {
            rel_path: String::from(".config/niri/binary.kdl"),
            content: None,
            is_executable: false,
            source_path: Some(String::from("/nix/store/33333333333333333333333333333333-niri.bin")),
            blake3: Some(png_digest.clone()),
        },
        // Invalid digest on store asset -> MUST skip as BinaryContent.
        HmImportedFile {
            rel_path: String::from(".config/app/bad-digest.bin"),
            content: None,
            is_executable: false,
            source_path: Some(String::from("/nix/store/44444444444444444444444444444444-bad.bin")),
            blake3: Some(String::from("not-valid-hex")),
        },
    ];

    let build = build_imported_manifest("brittonr", &entries, &BTreeMap::new()).expect("build manifest");
    assert_eq!(build.summary.immutable_count, 2);
    assert_eq!(build.summary.skipped_count, 3);
    assert!(build.skipped.iter().all(|s| s.reason == HmSkipReason::BinaryContent));

    let icon_spec = &build.manifest.files[".local/share/icons/app.png"];
    assert_eq!(icon_spec.mode, FileOwnershipMode::Immutable);
    assert_eq!(icon_spec.source_path.as_deref(), Some(nix_icon.as_str()));
    assert_eq!(icon_spec.content, None);
    assert_eq!(icon_spec.permissions, None);
    assert_eq!(icon_spec.blake3.as_deref(), Some(png_digest.as_str()));

    let font_spec = &build.manifest.files[".local/share/fonts/onix.ttf"];
    assert_eq!(font_spec.mode, FileOwnershipMode::Immutable);
    assert_eq!(font_spec.source_path.as_deref(), Some(mantle_font.as_str()));
    assert_eq!(font_spec.content, None);
    assert_eq!(font_spec.permissions, None);
    assert_eq!(font_spec.blake3.as_deref(), Some(font_digest.as_str()));

    // Planner materializes streamed store assets as Symlink after verifying BLAKE3.
    let mut snap = FsSnapshot::empty();
    snap.source_digests.insert(nix_icon.clone(), SourceFileInfo {
        blake3: png_digest,
        size_bytes: 10,
    });
    snap.source_digests.insert(mantle_font.clone(), SourceFileInfo {
        blake3: font_digest,
        size_bytes: 8,
    });
    let plan = plan_home_apply(&build.manifest, None, &snap, ConflictPolicy::FailClosed).expect("plan");
    assert!(plan.conflicts.is_empty());
    assert!(plan.files.iter().all(|f| f.materialization == MaterializationKind::Symlink));
}

#[test]
fn import_hm_accepts_socket_and_target_units_and_populates_enabled_user_units_from_wants() {
    let entries = vec![
        // Wants entries placed BEFORE unit definitions to prove order-independence!
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/sockets.target.wants/yubikey-agent.socket"),
            content: None,
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        // Duplicate target must be deduped cleanly.
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/sockets.target.wants/yubikey-agent.socket"),
            content: None,
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/default.target.wants/yubikey-agent.socket"),
            content: None,
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/graphical-session.target.wants/tray.target"),
            content: None,
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        // Wants for an undeclared unit must be skipped as SystemdSymlinkDir (not fail validation!).
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/default.target.wants/undeclared.service"),
            content: None,
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        // Actual unit definitions (.socket and .target).
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/yubikey-agent.socket"),
            content: Some(String::from(
                "[Unit]\nDescription=Yubikey Agent Socket\n[Socket]\nListenStream=%t/yubikey-agent/yubikey-agent.sock\n",
            )),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/tray.target"),
            content: Some(String::from("[Unit]\nDescription=Home Manager System Tray\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
    ];

    let build = build_imported_manifest("brittonr", &entries, &BTreeMap::new()).expect("build manifest");
    assert_eq!(build.summary.user_units_count, 2);
    assert_eq!(build.summary.skipped_count, 1);
    assert_eq!(build.skipped[0].rel_path, ".config/systemd/user/default.target.wants/undeclared.service");
    assert_eq!(build.skipped[0].reason, HmSkipReason::SystemdSymlinkDir);

    assert!(build.manifest.user_units.contains_key("yubikey-agent.socket"));
    assert!(build.manifest.user_units.contains_key("tray.target"));
    assert_eq!(
        build.manifest.enabled_user_units.get("yubikey-agent.socket"),
        Some(&vec![String::from("default.target"), String::from("sockets.target")])
    );
    assert_eq!(
        build.manifest.enabled_user_units.get("tray.target"),
        Some(&vec![String::from("graphical-session.target")])
    );

    // Target cap (> 8 targets) overflows to SystemdSymlinkDir skip instead of failing validation.
    let mut cap_entries = vec![HmImportedFile {
        rel_path: String::from(".config/systemd/user/many.service"),
        content: Some(String::from("[Unit]\nDescription=Many\n")),
        is_executable: false,
        source_path: None,
        blake3: None,
    }];
    for idx in 0..10 {
        cap_entries.push(HmImportedFile {
            rel_path: format!(".config/systemd/user/t{idx}.target.wants/many.service"),
            content: None,
            is_executable: false,
            source_path: None,
            blake3: None,
        });
    }
    let cap_build = build_imported_manifest("brittonr", &cap_entries, &BTreeMap::new()).expect("capped manifest");
    assert_eq!(cap_build.manifest.enabled_user_units["many.service"].len(), 8);
    assert_eq!(cap_build.summary.skipped_count, 2);
}

#[test]
fn import_hm_allows_onix_design_tokens_while_blocking_real_secrets_and_content_markers() {
    for allowed_design_token in [
        ".local/share/onix-themes/tokens.json",
        ".local/share/onix-themes/catppuccin/tokens.json",
        ".local/share/onix-themes/design-tokens.json",
        ".local/share/onix-themes/design-tokens-dark.json",
        ".config/onix/tokens.json",
        ".config/onix/palette/tokens.json",
        ".config/onix/design-tokens.json",
        ".config/onix/design-tokens-light.json",
    ] {
        assert_eq!(
            classify_hm_entry(allowed_design_token),
            HmEntryDisposition::File {
                mode: FileOwnershipMode::Immutable,
                permissions: FilePermissions::IMMUTABLE_DEFAULT,
                reload_hook: None,
            },
            "Onix design token palette '{allowed_design_token}' must NOT be flagged as plaintext secret"
        );
    }

    // Even inside .config/onix/ or .local/share/onix-themes/, real secret paths MUST still be blocked.
    for blocked in [
        ".config/onix/secrets/tokens.json",
        ".config/onix/credentials/tokens.json",
        ".config/onix/auth.json",
        ".config/onix/api.token",
        ".config/onix/token",
        ".config/onix/token.json",
        ".config/onix/key.pem",
        ".config/onix/tls.key",
        ".local/share/onix-themes/gh/hosts.yml",
        ".config/app/tokens.json",
    ] {
        assert_eq!(
            classify_hm_entry(blocked),
            HmEntryDisposition::Skip(HmSkipReason::PlaintextSecret),
            "secret path '{blocked}' must remain blocked"
        );
    }

    // Content-marker scanning MUST reject real secrets even inside an allowed design-token path or
    // normal config / systemd unit!
    let entries = vec![
        HmImportedFile {
            rel_path: String::from(".local/share/onix-themes/tokens.json"),
            content: Some(String::from("{\"surface\":\"#1e1e2e\",\"accent\":\"#89b4fa\"}\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/onix/design-tokens-dark.json"),
            content: Some(String::from("{\"fg\":\"#cdd6f4\"}\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/onix/tokens.json"),
            content: Some(String::from("{\"oops\":\"ghp_0123456789abcdef0123456789abcdef\"}\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/app/pem.txt"),
            content: Some(String::from("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/app/stripe.txt"),
            content: Some(String::from("key = \"sk-live-supersecret\"\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/app/gh.txt"),
            content: Some(String::from("token = \"github_pat_11ABCDEF\"\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/app/aws.txt"),
            content: Some(String::from("aws_access_key_id = AKIAIOSFODNN7EXAMPLE\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/leaked.service"),
            content: Some(String::from("[Service]\nEnvironment=GH_TOKEN=ghp_leaked\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
    ];

    let build = build_imported_manifest("brittonr", &entries, &BTreeMap::new()).expect("build manifest");
    assert_eq!(build.summary.immutable_count, 2);
    assert_eq!(build.summary.user_units_count, 0);
    assert_eq!(build.summary.skipped_count, 6);
    assert_eq!(build.summary.skipped_secrets_count, 6);
    assert!(build.manifest.files.contains_key(".local/share/onix-themes/tokens.json"));
    assert!(build.manifest.files.contains_key(".config/onix/design-tokens-dark.json"));
    assert!(!build.manifest.files.contains_key(".config/onix/tokens.json"));
}

#[test]
fn secret_content_marker_bytes_allows_public_certs_and_catches_binary_embedded_secrets() {
    use crate::MAX_SECRET_MARKER_LEN;
    use crate::contains_plaintext_secret_marker;
    use crate::contains_plaintext_secret_marker_bytes;

    assert!(MAX_SECRET_MARKER_LEN >= 26);

    // Public PEM certificates and public keys must NOT trigger false-positive secret skips.
    assert!(!contains_plaintext_secret_marker(
        "-----BEGIN CERTIFICATE-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END CERTIFICATE-----\n"
    ));
    assert!(!contains_plaintext_secret_marker(
        "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA\n-----END PUBLIC KEY-----\n"
    ));

    // Real private PEM blocks and credential markers MUST match even inside non-UTF-8 raw bytes.
    for secret in [
        &b"-----BEGIN OPENSSH PRIVATE KEY-----\nabc"[..],
        &b"-----BEGIN RSA PRIVATE KEY-----\nabc"[..],
        &b"-----BEGIN PRIVATE KEY-----\nabc"[..],
        &b"-----BEGIN PGP PRIVATE KEY BLOCK-----\nabc"[..],
        &b"-----BEGIN AGE ENCRYPTED FILE-----\nabc"[..],
        &b"\x00\xff\xfePREFIXsk-live-secret123\x00\xab"[..],
        &b"\x89PNG\r\n\x1a\nghp_0123456789abcdef\x00"[..],
        &b"\xff\xfeAKIAIOSFODNN7EXAMPLE\xff"[..],
    ] {
        assert!(contains_plaintext_secret_marker_bytes(secret), "expected secret marker match for {:?}", secret);
    }
}

#[test]
fn systemd_user_drop_in_files_classify_as_immutable_and_reject_invalid_drop_ins() {
    use crate::is_systemd_drop_in_dir;
    use crate::is_valid_systemd_user_drop_in_path;

    let valid_drop_ins = [
        ".config/systemd/user/graphical-session.target.d/50-ssh-clipboard.conf",
        ".config/systemd/user/ssh-clipboard.service.d/50-onix-session.conf",
        ".config/systemd/user/yubikey-agent.socket.d/10_override.v2.conf",
    ];
    for path in valid_drop_ins {
        assert!(is_valid_systemd_user_drop_in_path(path), "expected valid drop-in: {path}");
        assert_eq!(
            classify_hm_entry(path),
            HmEntryDisposition::File {
                mode: FileOwnershipMode::Immutable,
                permissions: FilePermissions::IMMUTABLE_DEFAULT,
                reload_hook: None,
            },
            "valid drop-in must classify as Immutable file: {path}"
        );
    }

    assert!(is_systemd_drop_in_dir(".config/systemd/user/graphical-session.target.d"));
    assert!(is_systemd_drop_in_dir(".config/systemd/user/ssh-clipboard.service.d"));
    assert!(!is_systemd_drop_in_dir(".config/systemd/user/custom.mount.d"));
    assert!(!is_systemd_drop_in_dir(".config/systemd/user/-bad.service.d"));

    let invalid_drop_ins = [
        ".config/systemd/user/custom.mount.d/50-bad.conf",
        ".config/systemd/user/-bad.service.d/50-bad.conf",
        ".config/systemd/user/ssh-clipboard.service.d/nested/50-bad.conf",
        ".config/systemd/user/ssh-clipboard.service.d/50-bad.txt",
        ".config/systemd/user/ssh-clipboard.service.d/.hidden.conf",
        ".config/systemd/user/ssh-clipboard.service.d/-leading-dash.conf",
        ".config/systemd/user/ssh-clipboard.service.d/_leading-underscore.conf",
        ".config/systemd/user/_bad.service.d/50-bad.conf",
        ".config/systemd/user/ssh-clipboard.service.d/bad..name.conf",
        ".config/systemd/user/ssh-clipboard.service.d/bad space.conf",
    ];
    for path in invalid_drop_ins {
        assert!(!is_valid_systemd_user_drop_in_path(path), "expected invalid drop-in: {path}");
        assert_eq!(
            classify_hm_entry(path),
            HmEntryDisposition::Skip(HmSkipReason::InvalidUserUnit),
            "invalid drop-in must skip as InvalidUserUnit: {path}"
        );
    }
    assert!(crate::validate_unit_name("_bad.service").is_err(), "leading underscore unit name must fail closed");

    // Manifest schema `validate_files` must also reject invalid drop-ins directly in JSON/Nickel
    // manifests.
    for bad_manifest_path in [
        ".config/systemd/user/bad.mount.d/50.conf",
        ".config/systemd/user/ssh-clipboard.service.d/nested/50.conf",
        ".config/systemd/user/ssh-clipboard.service.d/_override.conf",
        ".config/systemd/user/ssh-clipboard.service.d/50.txt",
        ".config/systemd/user/ssh-clipboard.service.d",
    ] {
        let mut bad_files = BTreeMap::new();
        bad_files.insert(String::from(bad_manifest_path), HomeFileSpec {
            mode: FileOwnershipMode::Immutable,
            source_path: None,
            content: Some(String::from("[Service]\n")),
            permissions: Some(FilePermissions::IMMUTABLE_DEFAULT),
            reload_hook: None,
            blake3: None,
        });
        let bad_manifest = HomeManifest {
            schema: String::from(HOME_MANIFEST_SCHEMA),
            version: HOME_MANIFEST_VERSION,
            user: String::from("brittonr"),
            home_dir: None,
            packages: Vec::new(),
            files: bad_files,
            user_units: BTreeMap::new(),
            enabled_user_units: BTreeMap::new(),
            credentials: BTreeMap::new(),
            preflight_workflow: None,
            reload_hooks: BTreeMap::new(),
        };
        assert!(
            bad_manifest.validate().is_err(),
            "manifest.validate() must reject invalid systemd drop-in path: {bad_manifest_path}"
        );
    }

    let entries = vec![
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/graphical-session.target.d/50-ssh-clipboard.conf"),
            content: Some(String::from("[Unit]\nWants=ssh-clipboard.service\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/systemd/user/ssh-clipboard.service.d/50-onix-session.conf"),
            content: Some(String::from("[Service]\nEnvironment=WAYLAND_DISPLAY=wayland-1\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
    ];
    let build = build_imported_manifest("brittonr", &entries, &BTreeMap::new()).expect("build manifest");
    assert_eq!(build.summary.immutable_count, 2);
    assert_eq!(build.summary.skipped_count, 0);
    assert!(
        build
            .manifest
            .files
            .contains_key(".config/systemd/user/graphical-session.target.d/50-ssh-clipboard.conf")
    );
    assert!(
        build
            .manifest
            .files
            .contains_key(".config/systemd/user/ssh-clipboard.service.d/50-onix-session.conf")
    );
}

#[test]
fn completion_and_man_paths_exempt_from_filename_secret_heuristic_but_still_content_scanned() {
    let entries = vec![
        HmImportedFile {
            rel_path: String::from(".local/share/fish/home-manager/generated_completions/secret-tool.fish"),
            content: Some(String::from("complete -c secret-tool -d 'Store and retrieve passwords'\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/fish/completions/secret-tool.fish"),
            content: Some(String::from("complete -c secret-tool -l label\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".local/share/man/man1/secret-tool.1"),
            content: Some(String::from(".TH SECRET-TOOL 1\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        // Real secret embedded inside an exempted completion path MUST STILL be rejected!
        HmImportedFile {
            rel_path: String::from(".local/share/fish/home-manager/generated_completions/secret-leaked.fish"),
            content: Some(String::from("# -----BEGIN OPENSSH PRIVATE KEY-----\nabc\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        // Secret extensions or .ssh/.gnupg paths MUST STILL be rejected even under completions/man!
        HmImportedFile {
            rel_path: String::from(".local/share/man/man1/leaked.pem"),
            content: Some(String::from("not-a-secret\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".ssh/completions/id_ed25519"),
            content: Some(String::from("not-a-secret\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        // Secret basenames inside completions/ or man/ MUST STILL fail closed as PlaintextSecret!
        HmImportedFile {
            rel_path: String::from(".config/fish/completions/.env"),
            content: Some(String::from("PLAIN=1\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".local/share/man/.netrc"),
            content: Some(String::from("machine example.com\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".config/fish/completions/oauth_creds.json"),
            content: Some(String::from("{}\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
        HmImportedFile {
            rel_path: String::from(".local/share/man/man1/api_token"),
            content: Some(String::from("plain\n")),
            is_executable: false,
            source_path: None,
            blake3: None,
        },
    ];

    let build = build_imported_manifest("brittonr", &entries, &BTreeMap::new()).expect("build manifest");
    assert_eq!(build.summary.immutable_count, 3);
    assert_eq!(build.summary.skipped_count, 7);
    assert_eq!(build.summary.skipped_secrets_count, 7);
    assert!(
        build
            .manifest
            .files
            .contains_key(".local/share/fish/home-manager/generated_completions/secret-tool.fish")
    );
    assert!(build.manifest.files.contains_key(".config/fish/completions/secret-tool.fish"));
    assert!(build.manifest.files.contains_key(".local/share/man/man1/secret-tool.1"));
    assert!(
        !build
            .manifest
            .files
            .contains_key(".local/share/fish/home-manager/generated_completions/secret-leaked.fish")
    );
}

#[test]
fn large_immutable_store_asset_cap_is_512_mib_while_regular_file_stays_4_mib() {
    use crate::HM_IMPORT_MAX_STORE_ASSET_BYTES;
    use crate::MAX_CONTENT_BYTES;
    use crate::MAX_SOURCE_ASSET_BYTES;

    assert_eq!(MAX_SOURCE_ASSET_BYTES, 512 * 1024 * 1024);
    assert_eq!(HM_IMPORT_MAX_STORE_ASSET_BYTES, 512 * 1024 * 1024);
    assert_eq!(MAX_CONTENT_BYTES, 4 * 1024 * 1024);

    let asset_path = String::from("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-wallpapers/swampcat.mp4");
    let digest = content_blake3(b"fake-video-header");

    // 100 MiB immutable symlink (permissions: None) plans cleanly!
    let mut files = BTreeMap::new();
    files.insert(String::from("Pictures/Wallpapers/swampcat.mp4"), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: Some(asset_path.clone()),
        content: None,
        permissions: None,
        reload_hook: None,
        blake3: Some(digest.clone()),
    });
    let manifest = HomeManifest {
        schema: String::from(HOME_MANIFEST_SCHEMA),
        version: HOME_MANIFEST_VERSION,
        user: String::from("brittonr"),
        home_dir: None,
        packages: Vec::new(),
        files,
        user_units: BTreeMap::new(),
        enabled_user_units: BTreeMap::new(),
        credentials: BTreeMap::new(),
        preflight_workflow: None,
        reload_hooks: BTreeMap::new(),
    };
    let mut snap = FsSnapshot::empty();
    snap.source_digests.insert(asset_path.clone(), SourceFileInfo {
        blake3: digest.clone(),
        size_bytes: 100 * 1024 * 1024,
    });
    let plan = plan_home_apply(&manifest, None, &snap, ConflictPolicy::FailClosed).expect("100 MiB symlink plans");
    assert_eq!(plan.files.len(), 1);
    assert_eq!(plan.files[0].materialization, MaterializationKind::Symlink);

    // 5 MiB RegularFile (Immutable with explicit permissions OR Reactive) MUST fail closed at plan
    // time!
    let mut reg_manifest = manifest.clone();
    reg_manifest.files.get_mut("Pictures/Wallpapers/swampcat.mp4").expect("entry").permissions =
        Some(FilePermissions::IMMUTABLE_DEFAULT);
    let mut small_over_snap = FsSnapshot::empty();
    small_over_snap.source_digests.insert(asset_path, SourceFileInfo {
        blake3: digest,
        size_bytes: 5 * 1024 * 1024,
    });
    let err = plan_home_apply(&reg_manifest, None, &small_over_snap, ConflictPolicy::FailClosed)
        .expect_err("RegularFile > 4 MiB must fail closed in planner");
    assert!(matches!(err, HomeError::BoundExceeded { limit, .. } if limit == MAX_CONTENT_BYTES));
}
