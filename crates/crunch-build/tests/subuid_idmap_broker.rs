use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::Mutex;
use std::thread;

use crunch_build::idmap_store::IDMAP_STORE_AUDIT_SCHEMA_V1;
use crunch_build::idmap_store::IDMAP_SUPPORT_REPORT_SCHEMA_V1;
use crunch_build::idmap_store::IDMAP_SYSCALL_SEQUENCE_SCHEMA_V1;
use crunch_build::idmap_store::IdmapMappingPlan;
use crunch_build::idmap_store::IdmapStoreError;
use crunch_build::idmap_store::IdmapStoreState;
use crunch_build::idmap_store::MOUNT_ATTR_IDMAP;
use crunch_build::idmap_store::MOUNT_ATTR_NODEV;
use crunch_build::idmap_store::MOUNT_ATTR_NOSUID;
use crunch_build::idmap_store::MOUNT_ATTR_RDONLY;
use crunch_build::idmap_store::STORE_IDMAP_MOUNT_ATTRS;
use crunch_build::idmap_store::StoreOwnershipModel;
use crunch_build::idmap_store::StoreViewMode;
use crunch_build::idmap_store::apply_idmap_mount_if_capable;
use crunch_build::idmap_store::apply_or_fallback_idmap_mount;
use crunch_build::idmap_store::plan_idmap_mount_syscalls;
use crunch_build::idmap_store::probe_idmap_mount_support;
use crunch_build::idmap_store::resolve_store_state;
use crunch_build::subuid_broker::SPAWN_ANCHOR_SCHEMA_V1;
use crunch_build::subuid_broker::SUBUID_BROKER_SCHEMA_V1;
use crunch_build::subuid_broker::SubidRange;
use crunch_build::subuid_broker::SubuidBroker;
use crunch_build::subuid_broker::SubuidError;
use crunch_build::subuid_broker::SubuidPoolConfig;
use crunch_build::subuid_broker::parse_subid_table;

#[test]
fn parse_subid_table_valid_multi_range_comments_and_numeric_ids() {
    let content = "\
# /etc/subuid for mantle build workers
\r\n
_mantle-store:100000:65536
otheruser:200000:65536
  # second non-contiguous range for same owner
_mantle-store:300000:65536
1555:500000:131072
";
    let parsed = parse_subid_table(content).expect("valid multi-range table must parse");
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0].owner, "_mantle-store");
    assert_eq!(parsed[0].start, 100_000);
    assert_eq!(parsed[0].count, 65_536);
    assert_eq!(parsed[2].start, 300_000);
    assert_eq!(parsed[3].owner, "1555");
    assert_eq!(parsed[3].end_exclusive().unwrap(), 631_072);
    assert_eq!(parsed[3].end_inclusive().unwrap(), 631_071);
}

#[test]
fn parse_subid_table_rejects_malformed_overflow_and_zero_entries() {
    let bad_cases = [
        ("missing field", "mantle:100000"),
        ("extra field", "mantle:100000:65536:extra"),
        ("empty owner", ":100000:65536"),
        ("whitespace in owner", "mantle user:100000:65536"),
        ("zero count", "mantle:100000:0"),
        ("u32 overflow sum", "mantle:4294967290:10"),
        ("u32 max plus one", "mantle:4294967295:1"),
        ("negative start", "mantle:-1:100"),
        ("plus sign start", "mantle:+100000:100"),
        ("non-numeric count", "mantle:100000:sixteen"),
        ("start exceeds u32", "mantle:999999999999:10"),
    ];

    for (label, input) in bad_cases {
        let err = parse_subid_table(input).unwrap_err();
        assert!(
            matches!(err, SubuidError::MalformedSubidEntry { line: 1, .. }),
            "case '{label}' expected MalformedSubidEntry, got {err:?}"
        );
    }
}

#[test]
fn multi_range_broker_never_bridges_disjoint_gaps() {
    let subuid = parse_subid_table(
        "\
mantle:100000:3
mantle:200000:3
",
    )
    .unwrap();
    let subgid = parse_subid_table(
        "\
mantle:300000:3
mantle:400000:3
",
    )
    .unwrap();

    // With slot_width = 2, each 3-ID range yields floor(3/2) = 1 slot (2 total), NOT 3!
    let broker = SubuidBroker::new(SubuidPoolConfig {
        owner_user: "mantle".to_string(),
        store_owner_uid: Some(1555),
        store_owner_gid: Some(998),
        subuid_ranges: subuid,
        subgid_ranges: subgid,
        slot_width: 2,
        max_concurrent_slots: 2,
        require_disjoint_from_owner: true,
    })
    .expect("two disjoint ranges yield 2 slots of width 2");

    let s0 = broker.acquire().unwrap();
    let s1 = broker.acquire().unwrap();
    assert_eq!((s0.uid_base(), s0.gid_base(), s0.width()), (100_000, 300_000, 2));
    assert_eq!((s1.uid_base(), s1.gid_base(), s1.width()), (200_000, 400_000, 2));
    assert!(matches!(broker.acquire().unwrap_err(), SubuidError::PoolExhausted {
        max_concurrent_slots: 2,
        active_slots: 2,
    }));
}

#[test]
fn concurrent_broker_allocations_have_zero_duplicate_uids_and_recover_from_panic() {
    const SLOTS: usize = 16;
    const ROUNDS: usize = 8;

    let subuid = parse_subid_table("mantle:100000:1048576").unwrap();
    let subgid = parse_subid_table("mantle:2000000:1048576").unwrap();

    let broker = Arc::new(
        SubuidBroker::new(SubuidPoolConfig {
            owner_user: "mantle".to_string(),
            store_owner_uid: Some(1555),
            store_owner_gid: Some(998),
            subuid_ranges: subuid,
            subgid_ranges: subgid,
            slot_width: 65_536,
            max_concurrent_slots: SLOTS,
            require_disjoint_from_owner: true,
        })
        .expect("16 nested-userns slots of width 65536"),
    );

    for _round in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(SLOTS));
        let active_uids = Arc::new(Mutex::new(BTreeSet::<u32>::new()));
        let active_gids = Arc::new(Mutex::new(BTreeSet::<u32>::new()));

        let handles: Vec<_> = (0..SLOTS)
            .map(|_| {
                let broker = Arc::clone(&broker);
                let barrier = Arc::clone(&barrier);
                let active_uids = Arc::clone(&active_uids);
                let active_gids = Arc::clone(&active_gids);
                thread::spawn(move || {
                    let lease = broker.acquire().expect("slot available for each concurrent thread");
                    {
                        let mut uids = active_uids.lock().unwrap();
                        assert!(
                            uids.insert(lease.uid_base()),
                            "duplicate active uid_base {} detected!",
                            lease.uid_base()
                        );
                    }
                    {
                        let mut gids = active_gids.lock().unwrap();
                        assert!(
                            gids.insert(lease.gid_base()),
                            "duplicate active gid_base {} detected!",
                            lease.gid_base()
                        );
                    }
                    // Hold all SLOTS simultaneously to prove zero overlap and pool exhaustion.
                    barrier.wait();
                    assert!(matches!(broker.acquire().unwrap_err(), SubuidError::PoolExhausted {
                        max_concurrent_slots: SLOTS,
                        active_slots: SLOTS,
                    }));
                    barrier.wait();
                    drop(lease);
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("worker thread must succeed");
        }

        assert_eq!(active_uids.lock().unwrap().len(), SLOTS);
        assert_eq!(active_gids.lock().unwrap().len(), SLOTS);
        assert_eq!(broker.available_slots(), SLOTS);
        assert_eq!(broker.active_slots(), 0);
    }

    // Verify RAII slot release on panic unwind!
    let panicked_uid = Arc::new(Mutex::new(None::<u32>));
    let broker_for_panic = Arc::clone(&broker);
    let panicked_uid_ref = Arc::clone(&panicked_uid);
    let unwind = std::panic::catch_unwind(AssertUnwindSafe(move || {
        let lease = broker_for_panic.acquire().unwrap();
        *panicked_uid_ref.lock().unwrap() = Some(lease.uid_base());
        assert_eq!(broker_for_panic.active_slots(), 1);
        panic!("simulated build runner panic while holding SubuidLease");
    }));
    assert!(unwind.is_err(), "panic must have unwound");
    assert_eq!(broker.active_slots(), 0, "RAII Drop must release slot on panic");
    assert_eq!(broker.available_slots(), SLOTS);

    // Re-acquiring deterministically returns slot 0 (the exact slot released on panic).
    let recovered = broker.acquire().unwrap();
    assert_eq!(Some(recovered.uid_base()), *panicked_uid.lock().unwrap());
    assert_eq!(recovered.slot_index(), 0);
}

#[test]
fn rejects_root_and_store_owner_overlap_and_mismatched_spans() {
    // 1. Host UID 0 overlap rejected even when require_disjoint_from_owner == false!
    let err_root = SubuidBroker::new(SubuidPoolConfig {
        owner_user: "mantle".to_string(),
        store_owner_uid: Some(1555),
        store_owner_gid: Some(998),
        subuid_ranges: vec![SubidRange::new("mantle", 0, 65_536).unwrap()],
        subgid_ranges: vec![SubidRange::new("mantle", 100_000, 65_536).unwrap()],
        slot_width: 1,
        max_concurrent_slots: 4,
        require_disjoint_from_owner: false,
    })
    .unwrap_err();
    assert!(matches!(err_root, SubuidError::OverlapWithRootOrOwner { id: 0, kind: "uid", .. }));

    // 2. Store-owner UID overlap rejected when require_disjoint_from_owner == true.
    let err_owner_uid = SubuidBroker::new(SubuidPoolConfig {
        owner_user: "mantle".to_string(),
        store_owner_uid: Some(100_500),
        store_owner_gid: Some(998),
        subuid_ranges: vec![SubidRange::new("mantle", 100_000, 1_000).unwrap()],
        subgid_ranges: vec![SubidRange::new("mantle", 200_000, 1_000).unwrap()],
        slot_width: 1,
        max_concurrent_slots: 4,
        require_disjoint_from_owner: true,
    })
    .unwrap_err();
    assert!(matches!(err_owner_uid, SubuidError::OverlapWithRootOrOwner {
        id: 100_500,
        kind: "uid",
        ..
    }));

    // 3. Store-owner GID overlap rejected when require_disjoint_from_owner == true.
    let err_owner_gid = SubuidBroker::new(SubuidPoolConfig {
        owner_user: "mantle".to_string(),
        store_owner_uid: Some(1555),
        store_owner_gid: Some(200_042),
        subuid_ranges: vec![SubidRange::new("mantle", 100_000, 1_000).unwrap()],
        subgid_ranges: vec![SubidRange::new("mantle", 200_000, 1_000).unwrap()],
        slot_width: 1,
        max_concurrent_slots: 4,
        require_disjoint_from_owner: true,
    })
    .unwrap_err();
    assert!(matches!(err_owner_gid, SubuidError::OverlapWithRootOrOwner {
        id: 200_042,
        kind: "gid",
        ..
    }));

    // 4. Mismatched subuid / subgid slot span rejected.
    let err_mismatch = SubuidBroker::new(SubuidPoolConfig {
        owner_user: "mantle".to_string(),
        store_owner_uid: Some(1555),
        store_owner_gid: Some(998),
        subuid_ranges: vec![SubidRange::new("mantle", 100_000, 8).unwrap()],
        subgid_ranges: vec![SubidRange::new("mantle", 200_000, 4).unwrap()],
        slot_width: 2,
        max_concurrent_slots: 2,
        require_disjoint_from_owner: true,
    })
    .unwrap_err();
    assert!(matches!(err_mismatch, SubuidError::MismatchedUidGidSpan {
        uid_slots: 4,
        gid_slots: 2,
        slot_width: 2,
    }));

    // 5. Insufficient subordinate IDs rejected.
    let err_insuff = SubuidBroker::new(SubuidPoolConfig {
        owner_user: "mantle".to_string(),
        store_owner_uid: Some(1555),
        store_owner_gid: Some(998),
        subuid_ranges: vec![SubidRange::new("mantle", 100_000, 4).unwrap()],
        subgid_ranges: vec![SubidRange::new("mantle", 200_000, 4).unwrap()],
        slot_width: 2,
        max_concurrent_slots: 4,
        require_disjoint_from_owner: true,
    })
    .unwrap_err();
    assert!(matches!(err_insuff, SubuidError::InsufficientSubids {
        required_ids: 8,
        available_ids: 4,
        ..
    }));
}

#[test]
fn render_idmap_spec_and_spawn_anchor_spec() {
    let broker = SubuidBroker::new(SubuidPoolConfig {
        owner_user: "mantle".to_string(),
        store_owner_uid: Some(1555),
        store_owner_gid: Some(998),
        subuid_ranges: vec![SubidRange::new("mantle", 100_000, 131_072).unwrap()],
        subgid_ranges: vec![SubidRange::new("mantle", 200_000, 131_072).unwrap()],
        slot_width: 65_536,
        max_concurrent_slots: 2,
        require_disjoint_from_owner: true,
    })
    .unwrap();

    let lease = broker.acquire().unwrap();
    let spec = lease.render_idmap_spec(1555, 998).expect("valid idmap spec");
    assert_eq!(spec.schema, SUBUID_BROKER_SCHEMA_V1);
    assert_eq!(spec.newuidmap_argv(4242), vec!["newuidmap", "4242", "0", "1555", "1", "1", "100000", "65536"]);
    assert_eq!(spec.newgidmap_argv(4242), vec!["newgidmap", "4242", "0", "998", "1", "1", "200000", "65536"]);
    assert_eq!(spec.render_proc_uid_map(), "0 1555 1\n1 100000 65536\n");
    assert_eq!(spec.render_proc_gid_map(), "0 998 1\n1 200000 65536\n");

    // Reject root store owner or overlap at render time as defense-in-depth.
    assert!(matches!(lease.render_idmap_spec(0, 998).unwrap_err(), SubuidError::OverlapWithRootOrOwner {
        id: 0,
        kind: "uid",
        ..
    }));
    assert!(matches!(lease.render_idmap_spec(100_005, 998).unwrap_err(), SubuidError::OverlapWithRootOrOwner {
        id: 100_005,
        kind: "uid",
        ..
    }));

    let anchor = lease
        .build_spawn_anchor_spec(
            1555,
            998,
            PathBuf::from("/var/lib/mantle/build-anchors/slot-0"),
            PathBuf::from("/mantle/store"),
            3,
        )
        .expect("valid anchor spec");
    assert_eq!(anchor.schema, SPAWN_ANCHOR_SCHEMA_V1);
    assert!(anchor.reuse_persistent_userns);
    assert_eq!(anchor.inherited_anchor_fd, 3);
    assert!(anchor.anchor_open_flags.iter().any(|f| f == "O_PATH"));

    // Reject stdio fd clobbering (fd < 3) and relative anchor paths.
    assert!(matches!(
        lease
            .build_spawn_anchor_spec(
                1555,
                998,
                PathBuf::from("/var/lib/mantle/build-anchors/slot-0"),
                PathBuf::from("/mantle/store"),
                2,
            )
            .unwrap_err(),
        SubuidError::InvalidConfig { .. }
    ));
}

#[test]
fn idmap_mapping_plan_validation_audit_json_and_syscall_sequence() {
    let model = StoreOwnershipModel::UnprivilegedOwner {
        store_uid: 1555,
        store_gid: 998,
        view_mode: StoreViewMode::IdmappedRootReadOnly {
            mount_point: PathBuf::from("/mantle/store"),
            backing_store: PathBuf::from("/var/lib/mantle/backing-store"),
            allow_fallback_direct: false,
        },
    };
    let plan = IdmapMappingPlan::from_ownership_model(&model).expect("valid idmap plan");
    assert_eq!(plan.uid_map_line, "0 1555 1");
    assert_eq!(plan.gid_map_line, "0 998 1");
    assert_eq!(plan.mount_attr_flags, MOUNT_ATTR_RDONLY | MOUNT_ATTR_IDMAP | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV);
    assert_eq!(plan.mount_attr_flags, STORE_IDMAP_MOUNT_ATTRS);

    let audit_json = plan.audit_report_json().expect("audit json serializes");
    let parsed_json: serde_json::Value = serde_json::from_str(&audit_json).unwrap();
    assert_eq!(parsed_json["schema"], IDMAP_STORE_AUDIT_SCHEMA_V1);
    assert_eq!(parsed_json["store_uid"], 1555);
    assert_eq!(parsed_json["store_gid"], 998);
    assert_eq!(parsed_json["uid_map_projection"], "0 1555 1");
    assert_eq!(parsed_json["gid_map_projection"], "0 998 1");
    assert_eq!(parsed_json["read_only_enforced"], true);

    let syscalls = plan_idmap_mount_syscalls(&plan).expect("syscall sequence");
    assert_eq!(syscalls.schema, IDMAP_SYSCALL_SEQUENCE_SCHEMA_V1);
    assert_eq!(syscalls.steps.len(), 3);
    assert_eq!(syscalls.steps[0].name, "open_tree");
    assert_eq!(syscalls.steps[1].name, "mount_setattr");
    assert_eq!(syscalls.steps[1].attr_struct_size, Some(32));
    assert_eq!(syscalls.steps[2].name, "move_mount");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(syscalls.steps[0].syscall_nr, libc::SYS_open_tree);
        assert_eq!(syscalls.steps[1].syscall_nr, libc::SYS_mount_setattr);
        assert_eq!(syscalls.steps[2].syscall_nr, libc::SYS_move_mount);
    }

    // Reject root UID/GID in unprivileged model.
    let bad_root = StoreOwnershipModel::UnprivilegedOwner {
        store_uid: 0,
        store_gid: 998,
        view_mode: StoreViewMode::DirectUnprivileged {
            store_dir: PathBuf::from("/var/lib/mantle/store"),
        },
    };
    assert!(matches!(
        IdmapMappingPlan::from_ownership_model(&bad_root).unwrap_err(),
        IdmapStoreError::RootOwnerDisallowed { kind: "uid" }
    ));

    // Reject overlapping mount_point and backing_store (identical or nested).
    let bad_same = StoreOwnershipModel::UnprivilegedOwner {
        store_uid: 1555,
        store_gid: 998,
        view_mode: StoreViewMode::IdmappedRootReadOnly {
            mount_point: PathBuf::from("/mantle/store"),
            backing_store: PathBuf::from("/mantle/store"),
            allow_fallback_direct: false,
        },
    };
    assert!(matches!(
        IdmapMappingPlan::from_ownership_model(&bad_same).unwrap_err(),
        IdmapStoreError::OverlappingPaths { .. }
    ));

    let bad_nested = StoreOwnershipModel::UnprivilegedOwner {
        store_uid: 1555,
        store_gid: 998,
        view_mode: StoreViewMode::IdmappedRootReadOnly {
            mount_point: PathBuf::from("/mantle/store/view"),
            backing_store: PathBuf::from("/mantle/store"),
            allow_fallback_direct: false,
        },
    };
    assert!(matches!(
        IdmapMappingPlan::from_ownership_model(&bad_nested).unwrap_err(),
        IdmapStoreError::OverlappingPaths { .. }
    ));

    // Reject traversal '..' and relative paths.
    let bad_traversal = StoreOwnershipModel::UnprivilegedOwner {
        store_uid: 1555,
        store_gid: 998,
        view_mode: StoreViewMode::DirectUnprivileged {
            store_dir: PathBuf::from("/var/lib/../mantle/store"),
        },
    };
    assert!(matches!(
        IdmapMappingPlan::from_ownership_model(&bad_traversal).unwrap_err(),
        IdmapStoreError::InvalidPath { .. }
    ));
}

#[test]
fn probe_idmap_support_and_fail_closed_apply_under_unprivileged_execution() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backing = tmp.path().join("backing-store");
    let mount_pt = tmp.path().join("store-view");
    std::fs::create_dir_all(&backing).unwrap();
    std::fs::create_dir_all(&mount_pt).unwrap();

    let report = probe_idmap_mount_support(&backing);
    assert_eq!(report.schema, IDMAP_SUPPORT_REPORT_SCHEMA_V1);

    #[cfg(target_os = "linux")]
    {
        assert!(report.os_release.is_some(), "Linux /proc/sys/kernel/osrelease must be read");
        assert!(report.kernel_version.is_some(), "kernel version must parse");
        assert!(report.filesystem_magic.is_some(), "statfs magic must be read on existing dir");
    }

    let strict_plan = IdmapMappingPlan::from_ownership_model(&StoreOwnershipModel::UnprivilegedOwner {
        store_uid: 1555,
        store_gid: 998,
        view_mode: StoreViewMode::IdmappedRootReadOnly {
            mount_point: mount_pt.clone(),
            backing_store: backing.clone(),
            allow_fallback_direct: false,
        },
    })
    .unwrap();

    // Under unprivileged test execution (no CAP_SYS_ADMIN), apply_idmap_mount_if_capable MUST
    // fail closed cleanly with PermissionDenied / UnsupportedFilesystem / KernelTooOld.
    if !report.has_cap_sys_admin {
        let err = apply_idmap_mount_if_capable(&strict_plan).unwrap_err();
        assert!(
            matches!(
                err,
                IdmapStoreError::PermissionDenied { .. }
                    | IdmapStoreError::UnsupportedFilesystem { .. }
                    | IdmapStoreError::KernelTooOld { .. }
            ),
            "expected fail-closed capability/fs/kernel error, got {err:?}"
        );

        let state = resolve_store_state(&strict_plan, &report).unwrap();
        assert!(matches!(state, IdmapStoreState::FailedClosed { .. }));

        // With allow_fallback_direct = true, apply_or_fallback transitions cleanly to direct mode.
        let fallback_plan = IdmapMappingPlan::from_ownership_model(&StoreOwnershipModel::UnprivilegedOwner {
            store_uid: 1555,
            store_gid: 998,
            view_mode: StoreViewMode::IdmappedRootReadOnly {
                mount_point: mount_pt,
                backing_store: backing.clone(),
                allow_fallback_direct: true,
            },
        })
        .unwrap();
        let fallback_state = apply_or_fallback_idmap_mount(&fallback_plan).unwrap();
        assert!(matches!(
            fallback_state,
            IdmapStoreState::FallbackDirectUnprivileged { store_dir, .. } if store_dir == backing
        ));
    }
}
