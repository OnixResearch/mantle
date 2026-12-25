#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use nix_compat::derivation::Derivation;
use nix_compat::derivation::Output;

use super::*;
use crate::goal::GoalState;

#[test]
fn failed_build_log_retention_is_bounded() {
    let retained = bounded_failed_build_log(Some("bounded"));
    let oversized = "x".repeat(MAX_FAILED_BUILD_LOG_BYTES.saturating_add(1));

    assert_eq!(retained.as_deref(), Some("bounded"));
    assert!(bounded_failed_build_log(Some(&oversized)).is_none());
    assert!(bounded_failed_build_log(None).is_none());
}

#[test]
// r[verify mantle.dynamic_plan_output_inputs.provenance]
fn observed_binding_claim_preserves_other_claims_and_rejects_collision() {
    let mut claims = Some(crunch_attestation::Claims {
        supplier: Some("Independent Supplier".to_owned()),
        extra: BTreeMap::from([("operator.note".to_owned(), "keep".to_owned())]),
        ..Default::default()
    });
    attach_observed_binding_claim(&mut claims, "consumer.drv", "observed".to_owned()).unwrap();
    attach_observed_binding_claim(&mut claims, "consumer.drv", "observed".to_owned()).unwrap();
    let retained = claims.clone();
    assert_eq!(claims.as_ref().unwrap().supplier.as_deref(), Some("Independent Supplier"));
    assert_eq!(claims.as_ref().unwrap().extra["operator.note"], "keep");
    let error = attach_observed_binding_claim(&mut claims, "consumer.drv", "forged".to_owned()).unwrap_err();
    assert!(error.to_string().contains("plan-output-identity-conflict"));
    assert_eq!(claims, retained, "a conflicting claim must not overwrite prior provenance");
}
fn make_drv() -> Derivation {
    let mut outputs = BTreeMap::new();
    outputs.insert("out".to_string(), Output {
        path: None,
        ca_hash: None,
    });
    Derivation {
        arguments: vec![],
        builder: "/bin/sh".to_string(),
        environment: BTreeMap::new(),
        input_derivations: BTreeMap::new(),
        input_sources: BTreeSet::new(),
        outputs,
        system: "x86_64-linux".to_string(),
    }
}

fn make_drv_with_deps(deps: &[StorePath<String>]) -> Derivation {
    let mut drv = make_drv();
    for dep in deps {
        drv.input_derivations.insert(dep.clone(), BTreeSet::from(["out".into()]));
    }
    drv
}

fn fake_sp(name: &str) -> StorePath<String> {
    let mut digest = [0u8; 20];
    for (i, b) in name.bytes().enumerate() {
        digest[i % 20] ^= b;
    }
    StorePath::from_name_and_digest_fixed(name, digest).unwrap()
}

fn register_drv(kp: &mut DerivationRegistry, name: &str, drv: &Derivation) -> StorePath<String> {
    let sp = fake_sp(name);
    let aterm = drv.to_aterm_bytes();
    let aterm_hash = {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(&aterm);
        let result = hasher.finalize();
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&result);
        hash
    };
    let hdm = aterm_hash; // Use same for simplicity in tests.
    kp.insert(sp.clone(), hdm, drv.clone(), false, None);
    sp
}

#[test]
fn watch_retraction_keeps_completed_shared_dependency_and_releases_stale_ready_goals() {
    let mut paths = DerivationRegistry::default();
    let shared = register_drv(&mut paths, "watch-shared.drv", &make_drv());
    let old = register_drv(&mut paths, "watch-old.drv", &make_drv_with_deps(std::slice::from_ref(&shared)));
    let retained = register_drv(&mut paths, "watch-retained.drv", &make_drv_with_deps(std::slice::from_ref(&shared)));
    let mut worker = Worker::new(1);
    worker.want(&old, &paths, true).unwrap();
    worker.want(&retained, &paths, true).unwrap();
    let shared_key = shared.to_absolute_path();
    worker.ready_goals.remove(&shared_key);
    worker
        .complete_goal(
            &shared_key,
            BuildOutcome {
                drv_path: shared.clone(),
                outputs: BTreeMap::new(),
                substitutions: BTreeMap::new(),
                cached: true,
                log: None,
                sandbox_timing: None,
            },
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
    worker.build_cancellations = Some(HashMap::new());
    worker.is_watch_active = true;
    let wait = worker
        .watch_begin_update(
            WatchWorkerUpdate {
                generation: 2,
                roots: vec![EvalMessage {
                    label: "retained".into(),
                    drv_path: retained.clone(),
                    new_entries: vec![],
                }],
            },
            &mut paths,
        )
        .unwrap();
    assert_eq!(wait.stale, vec![old.to_absolute_path()]);
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    let mut native_dynamic_plans = Vec::new();
    let mut state = WorkerLoopState {
        sem: Arc::new(Semaphore::new(1)),
        join_set: JoinSet::new(),
        pending_meta: HashMap::new(),
        outcomes: &mut outcomes,
        all_outcomes: &mut all_outcomes,
        failed: &mut failed,
        native_dynamic_plans: &mut native_dynamic_plans,
        completed_count: 0,
    };
    let mut builder = make_test_builder(MemoryBlobService::default());
    worker.watch_finish_retraction(&wait.stale, &mut builder, &mut paths, &mut state).unwrap();
    assert!(!worker.registry.contains(&old.to_absolute_path()));
    assert!(!worker.ready_goals.contains_key(&old.to_absolute_path()));
    assert!(worker.registry.contains(&shared_key));
    assert_eq!(worker.registry.get(&shared_key).unwrap().state, GoalState::Done);
    assert_eq!(worker.registry.get(&retained.to_absolute_path()).unwrap().state, GoalState::Ready);
}

#[test]
fn watch_rollback_reinserts_pruned_derivation_without_erasing_retained_ca_resolution() {
    let mut paths = DerivationRegistry::default();
    let ca = fake_sp("watch-rollback-ca.drv");
    let ca_drv = make_drv();
    let hdm = [7; 32];
    paths.insert_with_dynamic_plan_outputs(ca.clone(), hdm, ca_drv.clone(), true, vec![], None);
    let other = register_drv(&mut paths, "watch-rollback-other.drv", &make_drv());
    let mut worker = Worker::new(1);
    worker.build_cancellations = Some(HashMap::new());
    worker.is_watch_active = true;
    worker.want(&ca, &paths, true).unwrap();
    let full_ca = EvalMessage {
        label: "ca".into(),
        drv_path: ca.clone(),
        new_entries: vec![(ca.clone(), hdm, ca_drv.clone(), true, vec![], None)],
    };
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    let mut plans = Vec::new();
    let mut state = WorkerLoopState {
        sem: Arc::new(Semaphore::new(1)),
        join_set: JoinSet::new(),
        pending_meta: HashMap::new(),
        outcomes: &mut outcomes,
        all_outcomes: &mut all_outcomes,
        failed: &mut failed,
        native_dynamic_plans: &mut plans,
        completed_count: 0,
    };
    let mut builder = make_test_builder(MemoryBlobService::default());
    let replacement = worker
        .watch_begin_update(
            WatchWorkerUpdate {
                generation: 2,
                roots: vec![EvalMessage {
                    label: "other".into(),
                    drv_path: other.clone(),
                    new_entries: vec![],
                }],
            },
            &mut paths,
        )
        .unwrap();
    worker.watch_finish_retraction(&replacement.stale, &mut builder, &mut paths, &mut state).unwrap();
    assert!(paths.get_by_drv_path(&ca.to_absolute_path()).is_none());
    let rollback = worker
        .watch_begin_update(
            WatchWorkerUpdate {
                generation: 3,
                roots: vec![full_ca.clone()],
            },
            &mut paths,
        )
        .unwrap();
    worker.watch_finish_retraction(&rollback.stale, &mut builder, &mut paths, &mut state).unwrap();
    assert!(paths.get_by_drv_path(&other.to_absolute_path()).is_none());
    assert_eq!(paths.get_hdm_by_drv_path(&ca.to_absolute_path()), Some(hdm));
    let resolved = fake_sp("watch-rollback-rebuilt-output");
    paths.resolve_output(&ca.to_absolute_path(), "out", resolved.clone()).unwrap();
    paths.record_resolved_derivation(&ca.to_absolute_path(), Arc::new(ca_drv), ca.clone()).unwrap();
    worker
        .watch_begin_update(
            WatchWorkerUpdate {
                generation: 4,
                roots: vec![full_ca],
            },
            &mut paths,
        )
        .unwrap();
    assert_eq!(paths.get_output_path(&ca.to_absolute_path(), "out"), Some(resolved));
    assert!(paths.get_by_drv_path(&ca.to_absolute_path()).unwrap().resolved_derivation.is_some());
}

#[test]
fn watch_sequential_replacements_beyond_total_goal_limit_remain_bounded() {
    let mut paths = DerivationRegistry::default();
    let mut worker = Worker::new(1);
    worker.build_cancellations = Some(HashMap::new());
    worker.is_watch_active = true;
    let mut builder = make_test_builder(MemoryBlobService::default());
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    let mut plans = Vec::new();
    let mut state = WorkerLoopState {
        sem: Arc::new(Semaphore::new(1)),
        join_set: JoinSet::new(),
        pending_meta: HashMap::new(),
        outcomes: &mut outcomes,
        all_outcomes: &mut all_outcomes,
        failed: &mut failed,
        native_dynamic_plans: &mut plans,
        completed_count: 0,
    };
    for generation in 0..=MAX_GOALS {
        let path = register_drv(&mut paths, &format!("watch-edit-{generation}.drv"), &make_drv());
        let wait = worker
            .watch_begin_update(
                WatchWorkerUpdate {
                    generation: u64::from(generation),
                    roots: vec![EvalMessage {
                        label: "edit".into(),
                        drv_path: path.clone(),
                        new_entries: vec![],
                    }],
                },
                &mut paths,
            )
            .unwrap();
        worker.watch_finish_retraction(&wait.stale, &mut builder, &mut paths, &mut state).unwrap();
        assert_eq!(worker.registry.len(), 1);
        assert_eq!(paths.len(), 1);
        assert!(worker.registry.contains(&path.to_absolute_path()));
    }
}

#[test]
fn watch_preflight_policy_failure_preserves_running_root_and_cancellation() {
    let mut paths = DerivationRegistry::default();
    let running = register_drv(&mut paths, "watch-policy-running.drv", &make_drv());
    let mut worker = Worker::new(1);
    worker.want(&running, &paths, true).unwrap();
    let key = running.to_absolute_path();
    worker.ready_goals.remove(&key);
    worker.registry.get_mut(&key).unwrap().mark_building().unwrap();
    let (sender, receiver) = watch::channel(false);
    worker.build_cancellations = Some(HashMap::from([(key.clone(), sender)]));
    let candidate = fake_sp("watch-policy-invalid.drv");
    let mut invalid = make_drv();
    invalid.environment.insert(PLAN_OUTPUT_BINDINGS_ENV_KEY.into(), "not valid bindings".into());
    let update = WatchWorkerUpdate {
        generation: 2,
        roots: vec![EvalMessage {
            label: "invalid".into(),
            drv_path: candidate.clone(),
            new_entries: vec![(candidate.clone(), [8; 32], invalid, false, vec![], None)],
        }],
    };
    assert!(worker.watch_preflight_update(&update, &paths).is_err());
    assert!(worker.registry.get(&key).unwrap().is_root);
    assert_eq!(worker.registry.get(&key).unwrap().state, GoalState::Building);
    assert!(!*receiver.borrow());
    assert!(!receiver.has_changed().unwrap(), "policy rejection requested cancellation");
    assert!(!worker.registry.contains(&candidate.to_absolute_path()));
    assert!(paths.get_by_drv_path(&candidate.to_absolute_path()).is_none());
}

#[test]
fn watch_preflight_transitive_goal_limit_keeps_the_admitted_root() {
    let mut initial_paths = DerivationRegistry::default();
    let admitted = register_drv(&mut initial_paths, "watch-bound-admitted.drv", &make_drv());
    let mut worker = Worker::new(1);
    worker.want(&admitted, &initial_paths, true).unwrap();
    let mut paths = DerivationRegistry::default();
    let dependencies = (0..MAX_GOALS.saturating_sub(1))
        .map(|index| register_drv(&mut paths, &format!("watch-bound-{index:05}.drv"), &make_drv()))
        .collect::<Vec<_>>();
    let candidate = fake_sp("watch-bound-candidate.drv");
    let update = WatchWorkerUpdate {
        generation: 2,
        roots: vec![EvalMessage {
            label: "oversized-closure".into(),
            drv_path: candidate.clone(),
            new_entries: vec![(candidate.clone(), [9; 32], make_drv_with_deps(&dependencies), false, vec![], None)],
        }],
    };
    let error = worker.watch_preflight_update(&update, &paths).unwrap_err();
    assert!(error.to_string().contains("live goal capacity exceeded"));
    assert!(worker.registry.get(&admitted.to_absolute_path()).unwrap().is_root);
    assert_eq!(worker.registry.len(), 1);
    assert!(!worker.registry.contains(&candidate.to_absolute_path()));
    assert!(paths.get_by_drv_path(&candidate.to_absolute_path()).is_none());
}

// ── want() tests ────────────────────────────────────────────

#[test]
fn worker_rejects_zero_and_over_limit_job_budgets() {
    let over_limit = MAX_IN_FLIGHT.checked_add(1).unwrap();

    assert!(Worker::with_scheduling_policy(0, SchedulingPolicy::default()).is_err());
    assert!(Worker::with_scheduling_policy(over_limit, SchedulingPolicy::default()).is_err());
}

#[test]
fn unknown_scheduling_preference_rejects_without_raw_identity_or_mutation() {
    let raw_goal = "/private/token=worker-secret/root.drv";
    let mut worker = Worker::new(1);

    let error = worker
        .set_goal_scheduling_preference(raw_goal, OperatorPolicyClass::Ordinary, EligiblePreferenceFacts::default())
        .unwrap_err();
    let diagnostic = error.to_string();

    assert!(!diagnostic.contains(raw_goal));
    assert!(!diagnostic.contains("worker-secret"));
    assert!(diagnostic.contains("blake3:"));
    assert!(worker.goal_preferences.is_empty());
}

#[test]
fn satisfied_derivation_does_not_expand_its_inputs_into_goals() {
    let mut kp = DerivationRegistry::default();
    let leaf = register_drv(&mut kp, "leaf.drv", &make_drv());
    let middle = register_drv(&mut kp, "middle.drv", &make_drv_with_deps(std::slice::from_ref(&leaf)));
    let root = register_drv(&mut kp, "root.drv", &make_drv_with_deps(std::slice::from_ref(&middle)));

    let mut worker = Worker::new(1);
    worker.set_satisfied_drvs(BTreeSet::from([middle.to_absolute_path_with_prefix(kp.store_dir())]));
    worker.want(&root, &kp, true).unwrap();

    assert!(worker.registry.contains(&root.to_absolute_path_with_prefix(kp.store_dir())));
    assert!(worker.registry.contains(&middle.to_absolute_path_with_prefix(kp.store_dir())));
    assert!(!worker.registry.contains(&leaf.to_absolute_path_with_prefix(kp.store_dir())));
    assert!(leaf.digest() != middle.digest());
}

#[test]
fn want_single_leaf() {
    let mut kp = DerivationRegistry::default();
    let drv = make_drv();
    let sp = register_drv(&mut kp, "leaf.drv", &drv);

    let mut w = Worker::new(1);
    w.want(&sp, &kp, true).unwrap();

    assert_eq!(w.registry.len(), 1);
    let goal = w.registry.get(&sp.to_absolute_path()).unwrap();
    assert_eq!(goal.state, GoalState::Ready);
    assert!(goal.is_root);
    assert_eq!(w.ready_goals.len(), 1);
}

#[test]
fn want_chain_creates_all_goals() {
    let mut kp = DerivationRegistry::default();

    let leaf_drv = make_drv();
    let leaf_sp = register_drv(&mut kp, "leaf.drv", &leaf_drv);

    let mid_drv = make_drv_with_deps(std::slice::from_ref(&leaf_sp));
    let mid_sp = register_drv(&mut kp, "mid.drv", &mid_drv);

    let top_drv = make_drv_with_deps(std::slice::from_ref(&mid_sp));
    let top_sp = register_drv(&mut kp, "top.drv", &top_drv);

    let mut w = Worker::new(1);
    w.want(&top_sp, &kp, true).unwrap();

    assert_eq!(w.registry.len(), 3);

    // Leaf is Ready (no deps).
    let leaf = w.registry.get(&leaf_sp.to_absolute_path()).unwrap();
    assert_eq!(leaf.state, GoalState::Ready);

    // Mid is Waiting (dep on leaf).
    let mid = w.registry.get(&mid_sp.to_absolute_path()).unwrap();
    assert_eq!(mid.state, GoalState::Waiting { remaining_deps: 1 });

    // Top is Waiting (dep on mid).
    let top = w.registry.get(&top_sp.to_absolute_path()).unwrap();
    assert_eq!(top.state, GoalState::Waiting { remaining_deps: 1 });
    assert!(top.is_root);

    // Only leaf is in the ready set.
    assert_eq!(w.ready_goals.len(), 1);
}

#[test]
fn want_diamond_deduplicates() {
    let mut kp = DerivationRegistry::default();

    let shared_drv = make_drv();
    let shared_sp = register_drv(&mut kp, "shared.drv", &shared_drv);

    let left_drv = make_drv_with_deps(std::slice::from_ref(&shared_sp));
    let left_sp = register_drv(&mut kp, "left.drv", &left_drv);

    let right_drv = make_drv_with_deps(std::slice::from_ref(&shared_sp));
    let right_sp = register_drv(&mut kp, "right.drv", &right_drv);

    let top_drv = make_drv_with_deps(&[left_sp.clone(), right_sp.clone()]);
    let top_sp = register_drv(&mut kp, "top.drv", &top_drv);

    let mut w = Worker::new(2);
    w.want(&top_sp, &kp, true).unwrap();

    // 4 goals, not 5 — shared is deduped.
    assert_eq!(w.registry.len(), 4);

    // Shared has two waiters: left and right.
    let shared = w.registry.get(&shared_sp.to_absolute_path()).unwrap();
    assert_eq!(shared.waiters.len(), 2);
    assert_eq!(shared.state, GoalState::Ready);
}

#[test]
fn want_duplicate_is_noop() {
    let mut kp = DerivationRegistry::default();
    let drv = make_drv();
    let sp = register_drv(&mut kp, "leaf.drv", &drv);

    let mut w = Worker::new(1);
    w.want(&sp, &kp, false).unwrap();
    w.want(&sp, &kp, false).unwrap();

    assert_eq!(w.registry.len(), 1);
}

#[test]
fn duplicate_ready_admission_preserves_oldest_epoch() {
    let mut kp = DerivationRegistry::default();
    let drv = make_drv();
    let sp = register_drv(&mut kp, "dedup-ready.drv", &drv);
    let key = sp.to_absolute_path();
    let mut worker = Worker::new(1);
    worker.want(&sp, &kp, true).unwrap();
    let original_epoch = worker.ready_goals[&key].ready_since_epoch;
    worker.scheduling_epoch = crate::scheduling::DEFAULT_AGED_AFTER_EPOCHS;

    worker.enqueue_ready_goal(&key).unwrap();

    assert_eq!(worker.ready_goals.len(), 1);
    assert_eq!(worker.ready_goals[&key].ready_since_epoch, original_epoch);
    assert!(original_epoch < worker.scheduling_epoch);
}

#[test]
fn want_upgrades_to_root() {
    let mut kp = DerivationRegistry::default();
    let drv = make_drv();
    let sp = register_drv(&mut kp, "leaf.drv", &drv);

    let mut w = Worker::new(1);
    w.want(&sp, &kp, false).unwrap();

    let g = w.registry.get(&sp.to_absolute_path()).unwrap();
    assert!(!g.is_root);

    w.want(&sp, &kp, true).unwrap();

    let g = w.registry.get(&sp.to_absolute_path()).unwrap();
    assert!(g.is_root);
}

#[test]
fn want_unknown_drv_errors() {
    let kp = DerivationRegistry::default();
    let sp = fake_sp("unknown.drv");

    let mut w = Worker::new(1);
    assert!(w.want(&sp, &kp, true).is_err());
}

#[test]
fn want_disjoint_trees() {
    let mut kp = DerivationRegistry::default();

    let a_drv = make_drv();
    let a_sp = register_drv(&mut kp, "a.drv", &a_drv);

    let b_drv = make_drv();
    let b_sp = register_drv(&mut kp, "b.drv", &b_drv);

    let mut w = Worker::new(2);
    w.want(&a_sp, &kp, true).unwrap();
    w.want(&b_sp, &kp, true).unwrap();

    assert_eq!(w.registry.len(), 2);
    assert_eq!(w.ready_goals.len(), 2);
    assert_eq!(w.registry.root_count(), 2);
}

// ── complete_goal / waiter notification ────────────────────

#[test]
fn complete_goal_notifies_waiters() {
    let mut kp = DerivationRegistry::default();

    let leaf_drv = make_drv();
    let leaf_sp = register_drv(&mut kp, "leaf.drv", &leaf_drv);

    let top_drv = make_drv_with_deps(std::slice::from_ref(&leaf_sp));
    let top_sp = register_drv(&mut kp, "top.drv", &top_drv);

    let mut w = Worker::new(1);
    w.want(&top_sp, &kp, true).unwrap();

    // Leaf is Ready, top is Waiting.
    let leaf_key = leaf_sp.to_absolute_path();
    let top_key = top_sp.to_absolute_path();
    assert_eq!(w.registry.get(&leaf_key).unwrap().state, GoalState::Ready);
    assert!(matches!(w.registry.get(&top_key).unwrap().state, GoalState::Waiting { remaining_deps: 1 }));

    // Simulate completing the leaf.
    let outcome = crate::orchestrate::BuildOutcome {
        drv_path: leaf_sp.clone(),
        outputs: std::collections::BTreeMap::new(),
        substitutions: std::collections::BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    w.complete_goal(&leaf_key, outcome, &mut outcomes, &mut all_outcomes, &mut failed).unwrap();

    // Leaf should be Done.
    assert_eq!(w.registry.get(&leaf_key).unwrap().state, GoalState::Done);
    assert!(w.registry.get(&leaf_key).unwrap().waiters.is_empty());
    // Top should now be Ready (its sole dep completed).
    assert_eq!(w.registry.get(&top_key).unwrap().state, GoalState::Ready);
    // Top should be in the ready set.
    assert!(w.ready_goals.contains_key(&top_key));
    // Leaf is not a root, so root outcomes stay empty.
    assert!(outcomes.is_empty());
    assert_eq!(all_outcomes.len(), 1);
}

#[test]
fn complete_goal_collects_root_outcome() {
    let mut kp = DerivationRegistry::default();
    let drv = make_drv();
    let sp = register_drv(&mut kp, "root.drv", &drv);

    let mut w = Worker::new(1);
    w.want(&sp, &kp, true).unwrap();

    let key = sp.to_absolute_path();
    let outcome = crate::orchestrate::BuildOutcome {
        drv_path: sp.clone(),
        outputs: std::collections::BTreeMap::new(),
        substitutions: std::collections::BTreeMap::new(),
        cached: true,
        log: None,
        sandbox_timing: None,
    };
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    w.complete_goal(&key, outcome, &mut outcomes, &mut all_outcomes, &mut failed).unwrap();

    assert_eq!(outcomes.len(), 1);
    assert_eq!(all_outcomes.len(), 1);
    assert_eq!(all_outcomes[0].drv_path, outcomes[0].drv_path);
    assert!(outcomes[0].cached);
}

#[test]
fn ready_goal_inputs_reuses_shared_derivation_arc() {
    let mut kp = DerivationRegistry::default();
    let drv = make_drv();
    let sp = register_drv(&mut kp, "root.drv", &drv);

    let mut w = Worker::new(1);
    w.want(&sp, &kp, true).unwrap();

    let key = sp.to_absolute_path();
    let registry_arc = kp.get_by_drv_path(&key).unwrap().derivation.clone();
    let goal_arc = w.registry.get(&key).unwrap().derivation.as_ref().unwrap().clone();
    let (_, _, ready_arc) = w.ready_goal_inputs(&key).unwrap();

    assert!(std::sync::Arc::ptr_eq(&registry_arc, &goal_arc));
    assert!(std::sync::Arc::ptr_eq(&goal_arc, &ready_arc));
}

#[test]
fn complete_diamond_shared_dep_unblocks_both() {
    let mut kp = DerivationRegistry::default();

    let shared_drv = make_drv();
    let shared_sp = register_drv(&mut kp, "shared.drv", &shared_drv);

    let left_drv = make_drv_with_deps(std::slice::from_ref(&shared_sp));
    let left_sp = register_drv(&mut kp, "left.drv", &left_drv);

    let right_drv = make_drv_with_deps(std::slice::from_ref(&shared_sp));
    let right_sp = register_drv(&mut kp, "right.drv", &right_drv);

    let top_drv = make_drv_with_deps(&[left_sp.clone(), right_sp.clone()]);
    let top_sp = register_drv(&mut kp, "top.drv", &top_drv);

    let mut w = Worker::new(2);
    w.want(&top_sp, &kp, true).unwrap();

    // Complete shared dep.
    let shared_key = shared_sp.to_absolute_path();
    let outcome = crate::orchestrate::BuildOutcome {
        drv_path: shared_sp.clone(),
        outputs: std::collections::BTreeMap::new(),
        substitutions: std::collections::BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    w.complete_goal(&shared_key, outcome, &mut outcomes, &mut all_outcomes, &mut failed).unwrap();

    assert_eq!(all_outcomes.len(), 1);
    // Both left and right should now be Ready.
    let left_key = left_sp.to_absolute_path();
    let right_key = right_sp.to_absolute_path();
    assert_eq!(w.registry.get(&left_key).unwrap().state, GoalState::Ready);
    assert_eq!(w.registry.get(&right_key).unwrap().state, GoalState::Ready);
    // Top still Waiting (needs left + right).
    let top_key = top_sp.to_absolute_path();
    assert!(matches!(w.registry.get(&top_key).unwrap().state, GoalState::Waiting { remaining_deps: 2 }));
}

// ── fail_goal / propagate_failure ─────────────────────────

#[test]
fn fail_goal_propagates_to_waiters() {
    const BUILD_LOG: &str = "bounded-build-log";
    let mut kp = DerivationRegistry::default();

    let leaf_drv = make_drv();
    let leaf_sp = register_drv(&mut kp, "leaf.drv", &leaf_drv);

    let mid_drv = make_drv_with_deps(std::slice::from_ref(&leaf_sp));
    let mid_sp = register_drv(&mut kp, "mid.drv", &mid_drv);

    let top_drv = make_drv_with_deps(std::slice::from_ref(&mid_sp));
    let top_sp = register_drv(&mut kp, "top.drv", &top_drv);

    let mut w = Worker::new(1);
    w.want(&top_sp, &kp, true).unwrap();

    // Leaf is Ready — simulate it being dispatched and starting.
    let leaf_key = leaf_sp.to_absolute_path();
    w.ready_goals.remove(&leaf_key); // remove leaf from ready set
    w.registry.get_mut(&leaf_key).unwrap().mark_building().unwrap();

    // Fail the leaf with typed FOD mismatch facts.
    let mut failed = Vec::new();
    let leaf_error = Error::FodHashMismatch {
        name: "leaf".to_string(),
        expected_sri: "sha256-expected".to_string(),
        actual_sri: "sha256-actual".to_string(),
    };
    w.fail_goal(&leaf_key, "leaf build error", leaf_error.failure_facts(), Some(BUILD_LOG), &mut failed)
        .unwrap();

    // Leaf should be Failed.
    assert_eq!(w.registry.get(&leaf_key).unwrap().state, GoalState::Failed);
    assert!(w.registry.get(&leaf_key).unwrap().waiters.is_empty());
    // Mid should be Failed (dep failed).
    let mid_key = mid_sp.to_absolute_path();
    assert_eq!(w.registry.get(&mid_key).unwrap().state, GoalState::Failed);
    assert!(w.registry.get(&mid_key).unwrap().waiters.is_empty());
    // Top should be Failed (transitive dep failed).
    let top_key = top_sp.to_absolute_path();
    assert_eq!(w.registry.get(&top_key).unwrap().state, GoalState::Failed);
    // Top is a root, so it should be in the failed list with preserved typed origin facts.
    let root_failure = failed.iter().find(|failure| failure.drv_key == top_key).unwrap();
    assert_eq!(root_failure.origin_drv_key, leaf_key);
    assert_eq!(root_failure.phase, BuildFailurePhase::Build);
    assert_eq!(root_failure.error_class, BuildFailureClass::FixedOutputHashMismatch);
    assert_eq!(
        root_failure.fod_mismatch,
        Some(TypedFodMismatch {
            name: "leaf".to_string(),
            expected_sri: "sha256-expected".to_string(),
            actual_sri: "sha256-actual".to_string(),
        })
    );
    assert_eq!(root_failure.error, "dependency mid.drv failed");
    assert_eq!(root_failure.origin_error, "leaf build error");
    assert_eq!(root_failure.build_log.as_deref(), Some(BUILD_LOG));
}

#[test]
fn fail_goal_only_propagates_to_waiting() {
    let mut kp = DerivationRegistry::default();

    let shared_drv = make_drv();
    let shared_sp = register_drv(&mut kp, "shared.drv", &shared_drv);

    let good_drv = make_drv_with_deps(std::slice::from_ref(&shared_sp));
    let good_sp = register_drv(&mut kp, "good.drv", &good_drv);

    let bad_drv = make_drv();
    let bad_sp = register_drv(&mut kp, "bad.drv", &bad_drv);

    let mut w = Worker::new(2);
    w.want(&good_sp, &kp, true).unwrap();
    w.want(&bad_sp, &kp, true).unwrap();

    // bad is Ready, shared is Ready, good is Waiting.
    let bad_key = bad_sp.to_absolute_path();
    w.ready_goals.remove(&bad_key); // remove bad from ready set
    w.registry.get_mut(&bad_key).unwrap().mark_building().unwrap();

    // Fail bad. It has no waiters, so good (waiting on shared) should be unaffected.
    let mut failed = Vec::new();
    w.fail_goal(&bad_key, "bad build error", BuildFailureFacts::builder(), None, &mut failed).unwrap();

    assert_eq!(w.registry.get(&bad_key).unwrap().state, GoalState::Failed);
    // good is still Waiting on shared, not failed.
    let good_key = good_sp.to_absolute_path();
    assert!(matches!(w.registry.get(&good_key).unwrap().state, GoalState::Waiting { .. }));
    // bad is a root, so it should be in failed list.
    assert!(failed.iter().any(|f| f.drv_key == bad_key));
}

// ── run() integration tests ───────────────────────────────

use std::path::PathBuf;

use snix_castore::B3Digest;
use snix_castore::Directory;
use snix_castore::Node;
use snix_castore::PathComponent;
use snix_castore::blobservice::BlobService;
use snix_castore::blobservice::MemoryBlobService;
use snix_castore::directoryservice::DirectoryService;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;
use snix_store::pathinfoservice::RedbPathInfoService;
use snix_store::pathinfoservice::RedbPathInfoServiceConfig;
use tokio::io::AsyncWriteExt;

use crate::dynamic_plan::MAX_DYNAMIC_PLAN_BYTES;
use crate::orchestrate::Builder;
use crate::test_support::MockBuildService;
use crate::test_support::build_and_register;
use crate::test_support::build_and_register_multi;
use crate::test_support::test_keypair;
use crate::test_support::test_pis;
use crate::test_support::test_trusted_keys;
use crate::test_support::tmp_ds;

const TEST_NATIVE_PLAN_STORE_PATH: &str = "/nix/store/00000000000000000000000000000000-dynplan";
const TEST_CHAIN_GOAL_COUNT: usize = 3;
const TEST_CHAIN_LEAF_PATH_NODES: u32 = 3;
const TEST_CHAIN_MID_PATH_NODES: u32 = 2;
const TEST_SHARED_BLOCKED_ROOTS: u32 = 2;
const TEST_PRIORITY_ROOT_OUTCOME_COUNT: usize = 3;
const TEST_MAX_JOB_BUDGET: u32 = 2;
const TEST_MAX_JOB_READY_ROOTS: usize = 3;
const TEST_READY_ROOTS_AFTER_DISPATCH: usize = 1;
const TEST_RUNNING_OVER_BUDGET: u32 = TEST_MAX_JOB_BUDGET + 1;

fn make_test_builder(bs: MemoryBlobService) -> Builder<MockBuildService> {
    let ds = tmp_ds();
    let (mock, _) = MockBuildService::new(bs.clone());
    Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    )
}

struct CancellableWatchMock {
    mock: MockBuildService,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl BuildService for CancellableWatchMock {
    async fn do_build(
        &self,
        request: snix_build::buildservice::BuildRequest,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        self.mock.do_build(request).await
    }

    async fn do_build_cancellable(
        &self,
        request: snix_build::buildservice::BuildRequest,
        cancellation: watch::Receiver<bool>,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if *cancellation.borrow() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "watch test cancelled"));
        }
        self.mock.do_build(request).await
    }
}

fn watch_mock_builder(
    blobs: &MemoryBlobService,
) -> (Builder<CancellableWatchMock>, Arc<dyn PathInfoService>, Arc<std::sync::atomic::AtomicUsize>) {
    let pis: Arc<dyn PathInfoService> = Arc::new(
        RedbPathInfoService::new_temporary("watch-candidate-pis".to_string(), RedbPathInfoServiceConfig::default())
            .unwrap(),
    );
    let (mock, _) = MockBuildService::new(blobs.clone());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let builder = Builder::with_state_dir(
        Arc::new(blobs.clone()),
        Arc::new(tmp_ds()),
        CancellableWatchMock {
            mock,
            calls: calls.clone(),
        },
        pis.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    (builder, pis, calls)
}

struct TeardownGatedBuildService {
    mock: MockBuildService,
    started: mpsc::UnboundedSender<()>,
    cancellation_observed: mpsc::UnboundedSender<()>,
    release_teardown: watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl BuildService for TeardownGatedBuildService {
    async fn do_build(
        &self,
        _request: snix_build::buildservice::BuildRequest,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        Err(std::io::Error::other("owned execution bypassed cancellable build service"))
    }

    async fn do_build_cancellable(
        &self,
        request: snix_build::buildservice::BuildRequest,
        mut cancellation: watch::Receiver<bool>,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        self.started.send(()).map_err(std::io::Error::other)?;
        while !*cancellation.borrow_and_update() {
            cancellation.changed().await.map_err(std::io::Error::other)?;
        }
        self.cancellation_observed.send(()).map_err(std::io::Error::other)?;
        let mut release = self.release_teardown.clone();
        while !*release.borrow_and_update() {
            release.changed().await.map_err(std::io::Error::other)?;
        }
        // A service can race cancellation and return a successful output.
        // The ordinary worker must not finish/sign/admit that stale result.
        self.mock.do_build(request).await
    }
}

struct PanicBuildService;

#[async_trait::async_trait]
impl BuildService for PanicBuildService {
    async fn do_build(
        &self,
        _request: snix_build::buildservice::BuildRequest,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        panic!("injected non-cancellable build service panic")
    }

    async fn do_build_cancellable(
        &self,
        _request: snix_build::buildservice::BuildRequest,
        _cancellation: watch::Receiver<bool>,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        panic!("injected cancellable build service panic before spawn")
    }
}

#[tokio::test]
async fn cancellable_build_service_panic_completes_without_parking_the_worker() {
    let blobs = MemoryBlobService::default();
    let pis: Arc<dyn PathInfoService> = Arc::new(
        RedbPathInfoService::new_temporary("panic-shutdown-pis".into(), RedbPathInfoServiceConfig::default()).unwrap(),
    );
    let mut builder = Builder::with_state_dir(
        Arc::new(blobs),
        Arc::new(tmp_ds()),
        PanicBuildService,
        pis.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut paths = DerivationRegistry::default();
    let (root, _) = build_and_register("panic-before-spawn", &[], &mut paths);
    let output = paths.get_output_path(&root.to_absolute_path(), "out").unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    tx.send(EvalMessage {
        label: root.name().to_string(),
        drv_path: root,
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let mut worker = Worker::new(1);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        worker.run_streaming_cancellable(&mut builder, &mut paths, &mut rx, None, cancel_rx),
    )
    .await
    .expect("a build-service panic must not park the worker")
    .expect("the worker reports the failed goal");

    assert!(result.outcomes.is_empty(), "panicked build published an outcome");
    assert!(result.all_outcomes.is_empty(), "panicked build published a supporting outcome");
    assert_eq!(result.failed.len(), 1, "the panicked root must be classified as failed");
    assert!(pis.get(*output.digest()).await.unwrap().is_none(), "panicked build published PathInfo");
}

#[tokio::test]
async fn streaming_cancellation_waits_for_owned_teardown_and_rejects_late_success() {
    let blobs = MemoryBlobService::default();
    let (mock, _) = MockBuildService::new(blobs.clone());
    let (started, mut started_rx) = mpsc::unbounded_channel();
    let (cancellation_observed, mut cancelled_rx) = mpsc::unbounded_channel();
    let (release_tx, release_teardown) = watch::channel(false);
    let pis: Arc<dyn PathInfoService> = Arc::new(
        RedbPathInfoService::new_temporary("owned-cancellation-pis".into(), RedbPathInfoServiceConfig::default())
            .unwrap(),
    );
    let mut builder = Builder::with_state_dir(
        Arc::new(blobs),
        Arc::new(tmp_ds()),
        TeardownGatedBuildService {
            mock,
            started,
            cancellation_observed,
            release_teardown,
        },
        pis.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut paths = DerivationRegistry::default();
    let (first, _) = build_and_register("cancel-first", &[], &mut paths);
    let (second, _) = build_and_register("cancel-second", &[(first.clone(), "out")], &mut paths);
    let outputs = [&first, &second].map(|path| paths.get_output_path(&path.to_absolute_path(), "out").unwrap());
    let (tx, mut rx) = mpsc::channel(2);
    for path in [first, second] {
        tx.send(EvalMessage {
            label: path.name().to_string(),
            drv_path: path,
            new_entries: vec![],
        })
        .await
        .unwrap();
    }
    drop(tx);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut worker = Worker::new(1);
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let run = worker.run_streaming_cancellable(&mut builder, &mut paths, &mut rx, None, cancel_rx);
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("worker finished before actual build start: {result:?}"),
            started = started_rx.recv() => assert_eq!(started, Some(())),
        }
        cancel_tx.send(true).unwrap();
        tokio::select! {
            result = &mut run => panic!("worker returned before service acknowledged cancellation: {result:?}"),
            observed = cancelled_rx.recv() => assert_eq!(observed, Some(())),
        }
        assert!(futures::poll!(run.as_mut()).is_pending(), "worker released ownership before teardown returned");
        release_tx.send(true).unwrap();
        run.await.unwrap()
    })
    .await
    .expect("owned cancellation regression exceeded its cleanup guard");
    assert!(result.outcomes.is_empty(), "late successful test output escaped cancellation");
    assert!(result.all_outcomes.is_empty(), "stale dependency result escaped cancellation");
    assert_eq!(result.failed.len(), 2, "both active and undispatched roots must remain nonpass");
    assert!(started_rx.try_recv().is_err(), "a new build dispatched after cancellation");
    for output in outputs {
        assert!(pis.get(*output.digest()).await.unwrap().is_none(), "cancelled success published signed PathInfo");
    }
}

#[tokio::test]
async fn watch_deletion_waits_for_teardown_and_never_signs_late_success() {
    let blobs = MemoryBlobService::default();
    let (mock, _) = MockBuildService::new(blobs.clone());
    let (started, mut started_rx) = mpsc::unbounded_channel();
    let (cancellation_observed, mut cancelled_rx) = mpsc::unbounded_channel();
    let (release_tx, release_teardown) = watch::channel(false);
    let pis: Arc<dyn PathInfoService> = Arc::new(
        RedbPathInfoService::new_temporary("watch-deletion-pis".into(), RedbPathInfoServiceConfig::default()).unwrap(),
    );
    let mut builder = Builder::with_state_dir(
        Arc::new(blobs),
        Arc::new(tmp_ds()),
        TeardownGatedBuildService {
            mock,
            started,
            cancellation_observed,
            release_teardown,
        },
        pis.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut paths = DerivationRegistry::default();
    let (running, _) = build_and_register("watch-delete-running", &[], &mut paths);
    let (queued, _) = build_and_register("watch-delete-queued", &[(running.clone(), "out")], &mut paths);
    let outputs = [&running, &queued].map(|path| paths.get_output_path(&path.to_absolute_path(), "out").unwrap());
    let (tx, mut updates) = mpsc::channel(2);
    let (events_tx, mut events) = mpsc::channel(4);
    let mut worker = Worker::new(1);
    let controller = async {
        tx.send(WatchWorkerUpdate {
            generation: 1,
            roots: [running.clone(), queued]
                .into_iter()
                .map(|drv_path| EvalMessage {
                    label: drv_path.name().to_string(),
                    drv_path,
                    new_entries: vec![],
                })
                .collect(),
        })
        .await
        .unwrap();
        match events.recv().await {
            Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => commit.send(()).unwrap(),
            event => panic!("unexpected initial candidate: {event:?}"),
        }
        assert_eq!(started_rx.recv().await, Some(()));
        tx.send(WatchWorkerUpdate {
            generation: 2,
            roots: vec![],
        })
        .await
        .unwrap();
        assert_eq!(cancelled_rx.recv().await, Some(()));
        match events.recv().await {
            Some(WatchWorkerEvent::PendingCancellation { generation: 2, stale }) => {
                assert_eq!(stale, vec![running.to_absolute_path()], "queued goals are not pending sandbox teardown");
            }
            event => panic!("retraction committed before teardown: {event:?}"),
        }
        assert!(events.try_recv().is_err(), "pending teardown published another terminal event");
        assert!(pis.get(*outputs[0].digest()).await.unwrap().is_none());
        release_tx.send(true).unwrap();
        match events.recv().await {
            Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit.send(()).unwrap(),
            event => panic!("unexpected post-teardown candidate: {event:?}"),
        }
        assert!(matches!(events.recv().await,
            Some(WatchWorkerEvent::Settled { generation: 2, outcomes, failed, .. })
                if outcomes.is_empty() && failed.is_empty()));
        assert!(started_rx.try_recv().is_err(), "deleted queued root dispatched");
        drop(tx);
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(worker.run_watch(&mut builder, &mut paths, &mut updates, &events_tx), controller)
    })
    .await
    .expect("watch deletion regression exceeded cleanup guard");
    let result = result.unwrap();
    assert!(result.outcomes.is_empty());
    assert!(result.all_outcomes.is_empty());
    for output in outputs {
        assert!(pis.get(*output.digest()).await.unwrap().is_none(), "deleted goal published signed PathInfo");
    }
}

#[tokio::test]
async fn stale_success_is_not_finished_or_admitted() {
    let mut paths = DerivationRegistry::default();
    let (path, derivation) = build_and_register("watch-stale-result", &[], &mut paths);
    let key = path.to_absolute_path();
    let output = paths.get_output_path(&key, "out").unwrap();
    let blobs = MemoryBlobService::default();
    let (mut builder, _, pis, _) = source_slice_test_builder(&blobs);
    let (prepared, request) =
        match builder.prepare_build(&path, Arc::new(derivation), &mut paths, true, &[]).await.unwrap() {
            PrepareResult::NeedsBuild {
                prepared,
                build_request,
            } => (prepared, build_request),
            PrepareResult::Done(_) => panic!("fresh output unexpectedly cached"),
        };
    let node = put_test_blob(&blobs, b"late stale output").await;
    let result = snix_build::buildservice::BuildResult {
        outputs: request
            .outputs
            .iter()
            .map(|_| snix_build::buildservice::BuildOutput {
                node: node.clone(),
                output_needles: BTreeSet::new(),
            })
            .collect(),
        log: None,
        timing: None,
    };
    let mut worker = Worker::new(1);
    worker.want(&path, &paths, true).unwrap();
    worker.ready_goals.remove(&key);
    worker.registry.get_mut(&key).unwrap().mark_building().unwrap();
    let (sender, _) = watch::channel(false);
    worker.build_cancellations = Some(HashMap::from([(key.clone(), sender)]));
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    let mut native_dynamic_plans = Vec::new();
    let mut state = WorkerLoopState {
        sem: Arc::new(Semaphore::new(1)),
        join_set: JoinSet::new(),
        pending_meta: HashMap::from([(key.clone(), prepared)]),
        outcomes: &mut outcomes,
        all_outcomes: &mut all_outcomes,
        failed: &mut failed,
        native_dynamic_plans: &mut native_dynamic_plans,
        completed_count: 0,
    };
    worker
        .watch_join(Ok((key.clone(), Ok(result))), std::slice::from_ref(&key), &mut builder, &mut paths, &mut state)
        .await
        .unwrap();
    assert_eq!(worker.registry.get(&key).unwrap().state, GoalState::Building);
    assert!(state.outcomes.is_empty());
    assert!(state.all_outcomes.is_empty());
    assert!(state.pending_meta.is_empty());
    assert!(pis.get(*output.digest()).await.unwrap().is_none(), "stale success published PathInfo");
    assert!(!worker.build_cancellations.as_ref().unwrap().contains_key(&key));
}

async fn put_test_blob(bs: &MemoryBlobService, content: &[u8]) -> Node {
    let mut writer = BlobService::open_write(bs).await;
    writer.write_all(content).await.unwrap();
    let digest = writer.close().await.unwrap();
    Node::File {
        digest,
        size: content.len() as u64,
        executable: false,
    }
}

type SourceSliceTestBuilder = (
    Builder<MockBuildService>,
    Arc<dyn DirectoryService>,
    Arc<dyn PathInfoService>,
    Arc<std::sync::Mutex<Vec<Vec<String>>>>,
);

fn source_slice_test_builder(bs: &MemoryBlobService) -> SourceSliceTestBuilder {
    source_slice_test_builder_with_store_dir(bs, nix_compat::store_path::STORE_DIR)
}

fn source_slice_test_builder_with_store_dir(bs: &MemoryBlobService, store_dir: &str) -> SourceSliceTestBuilder {
    let ds: Arc<dyn DirectoryService> = Arc::new(tmp_ds());
    let pis: Arc<dyn PathInfoService> = Arc::new(
        RedbPathInfoService::new_temporary("dynamic-source-slices".to_string(), RedbPathInfoServiceConfig::default())
            .unwrap(),
    );
    let (mock, calls) = MockBuildService::new(bs.clone());
    let builder = Builder::with_state_dir(
        Arc::new(bs.clone()),
        ds.clone(),
        mock,
        pis.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        store_dir,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    (builder, ds, pis, calls)
}

struct RejectingSourceBatchPathInfo {
    inner: Arc<dyn PathInfoService>,
    attempted_batches: Arc<AtomicUsize>,
    observed_batches: mpsc::UnboundedSender<Vec<[u8; 20]>>,
}

#[async_trait::async_trait]
impl PathInfoService for RejectingSourceBatchPathInfo {
    async fn get(&self, digest: [u8; 20]) -> Result<Option<PathInfo>, snix_store::pathinfoservice::Error> {
        self.inner.get(digest).await
    }

    async fn put(&self, path_info: PathInfo) -> Result<PathInfo, snix_store::pathinfoservice::Error> {
        self.inner.put(path_info).await
    }

    async fn put_batch_atomic(
        &self,
        path_infos: Vec<PathInfo>,
    ) -> Result<Vec<PathInfo>, snix_store::pathinfoservice::Error> {
        self.attempted_batches.fetch_add(1, Ordering::SeqCst);
        self.observed_batches
            .send(path_infos.iter().map(|info| *info.store_path.digest()).collect())
            .expect("batch observer must remain available");
        Err(std::io::Error::other("injected atomic PathInfo batch rejection").into())
    }

    fn list(&self) -> futures::stream::BoxStream<'static, Result<PathInfo, snix_store::pathinfoservice::Error>> {
        self.inner.list()
    }
}
async fn stored_test_directory(
    ds: &Arc<dyn DirectoryService>,
    children: impl IntoIterator<Item = (PathComponent, Node)>,
) -> Node {
    let directory = Directory::try_from_iter(children).unwrap();
    let size = directory.size();
    let digest = ds.put(directory).await.unwrap();
    Node::Directory { digest, size }
}

async fn source_slice_tree(bs: &MemoryBlobService, ds: &Arc<dyn DirectoryService>, outside: &[u8]) -> Node {
    let leaf = put_test_blob(bs, b"slice content stays the same").await;
    let package = stored_test_directory(ds, [("file.txt".try_into().unwrap(), leaf)]).await;
    let packages = stored_test_directory(ds, [
        ("a".try_into().unwrap(), package.clone()),
        ("b".try_into().unwrap(), package),
        ("link".try_into().unwrap(), Node::Symlink {
            target: snix_castore::SymlinkTarget::try_from("a").unwrap(),
        }),
    ])
    .await;
    let changed = put_test_blob(bs, outside).await;
    stored_test_directory(ds, [
        ("packages".try_into().unwrap(), packages),
        ("outside.txt".try_into().unwrap(), changed),
    ])
    .await
}

fn v2_plan_for_source_slices(expected_digest: &str, second_subpath: &str, second_digest: &str) -> Vec<u8> {
    let mut plan: serde_json::Value = serde_json::from_slice(&native_plan_with_placeholders_bytes()).unwrap();
    plan["schema"] = serde_json::json!("mantle-plan-v2");
    plan["sources"] = serde_json::json!([
        {
            "id": "src.main",
            "producer_output": "sources",
            "subpath": "packages/a",
            "store_name": "unchanged-package",
            "nar_blake3": expected_digest,
        },
        {
            "id": "src.other",
            "producer_output": "sources",
            "subpath": second_subpath,
            "store_name": "unchanged-package",
            "nar_blake3": second_digest,
        },
    ]);
    serde_json::to_vec(&plan).unwrap()
}

async fn source_slice_plan_outcome(
    bs: &MemoryBlobService,
    plan_bytes: &[u8],
    source_root: Node,
    producer_name: &str,
    known_paths: &mut DerivationRegistry,
) -> (StorePath<String>, BuildOutcome) {
    let (producer, _) = build_and_register_multi(producer_name, &["out", "plan", "sources"], &[], known_paths);
    declare_native_plan_output(known_paths, &producer, "plan");
    let plan_node = put_test_blob(bs, plan_bytes).await;
    let outcome = BuildOutcome {
        drv_path: producer.clone(),
        outputs: BTreeMap::from([
            ("plan".to_string(), test_path_info("source-slice-plan", plan_node)),
            ("sources".to_string(), test_path_info("source-slice-root", source_root)),
        ]),
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };
    (producer, outcome)
}

fn test_path_info(name: &str, node: Node) -> PathInfo {
    PathInfo {
        store_path: fake_sp(name),
        node,
        references: vec![],
        nar_size: 0,
        nar_sha256: [0u8; 32],
        signatures: vec![],
        deriver: None,
        ca: None,
    }
}

fn valid_native_plan_bytes() -> Vec<u8> {
    format!(
        r#"{{
  "schema": "mantle-plan-v1",
  "producer": {{ "logical_name": "producer", "goal_hint": null }},
  "sources": [],
  "units": [{{
"id": "unit.main",
"derivation": {{
  "name": "unit-main",
  "builder": "{TEST_NATIVE_PLAN_STORE_PATH}/bin/builder",
  "system": "x86_64-linux",
  "args": ["--build"],
  "outputs": ["out"],
  "env": {{}},
  "inputs": [],
  "fixed_output": null,
  "addressing_mode": "content-addressed",
  "sandbox": "native",
  "dynamic_plan_outputs": []
}},
"requested_outputs": ["out"],
"policy": {{
  "sandbox": "inherit",
  "substitutions": "inherit",
  "store_prefix": "inherit",
  "host_paths": "none"
}}
  }}],
  "roots": ["unit.main"],
  "provenance": {{}}
}}"#,
    )
    .into_bytes()
}

fn native_plan_with_dep_and_unused_bytes() -> Vec<u8> {
    format!(
        r#"{{
  "schema": "mantle-plan-v1",
  "producer": {{ "logical_name": "producer", "goal_hint": null }},
  "sources": [],
  "units": [
{{
  "id": "unit.dep",
  "derivation": {{
    "name": "unit-dep",
    "builder": "{TEST_NATIVE_PLAN_STORE_PATH}/bin/builder",
    "system": "x86_64-linux",
    "args": ["--dep"],
    "outputs": ["out"],
    "env": {{}},
    "inputs": [],
    "fixed_output": null,
    "addressing_mode": "content-addressed",
    "sandbox": "native",
    "dynamic_plan_outputs": []
  }},
  "requested_outputs": ["out"],
  "policy": {{ "sandbox": "inherit", "substitutions": "inherit", "store_prefix": "inherit", "host_paths": "none" }}
}},
{{
  "id": "unit.root",
  "derivation": {{
    "name": "unit-root",
    "builder": "{TEST_NATIVE_PLAN_STORE_PATH}/bin/builder",
    "system": "x86_64-linux",
    "args": ["--root"],
    "outputs": ["out"],
    "env": {{}},
    "inputs": [{{ "kind": "unit_output", "unit": "unit.dep", "output": "out" }}],
    "fixed_output": null,
    "addressing_mode": "content-addressed",
    "sandbox": "native",
    "dynamic_plan_outputs": []
  }},
  "requested_outputs": ["out"],
  "policy": {{ "sandbox": "inherit", "substitutions": "inherit", "store_prefix": "inherit", "host_paths": "none" }}
}},
{{
  "id": "unit.unused",
  "derivation": {{
    "name": "unit-unused",
    "builder": "{TEST_NATIVE_PLAN_STORE_PATH}/bin/builder",
    "system": "x86_64-linux",
    "args": ["--unused"],
    "outputs": ["out"],
    "env": {{}},
    "inputs": [],
    "fixed_output": null,
    "addressing_mode": "content-addressed",
    "sandbox": "native",
    "dynamic_plan_outputs": []
  }},
  "requested_outputs": ["out"],
  "policy": {{ "sandbox": "inherit", "substitutions": "inherit", "store_prefix": "inherit", "host_paths": "none" }}
}}
  ],
  "roots": ["unit.root"],
  "provenance": {{}}
}}"#,
    )
    .into_bytes()
}

fn native_plan_with_placeholders_bytes() -> Vec<u8> {
    format!(
        r#"{{
  "schema": "mantle-plan-v1",
  "producer": {{ "logical_name": "producer", "goal_hint": null }},
  "sources": [{{ "id": "src.main", "path": "{TEST_NATIVE_PLAN_STORE_PATH}", "nar_blake3": null }}],
  "units": [
{{
  "id": "unit.dep",
  "derivation": {{
    "name": "unit-dep",
    "builder": "{TEST_NATIVE_PLAN_STORE_PATH}/bin/builder",
    "system": "x86_64-linux",
    "args": ["--source={{{{mantle-source:src.main}}}}"],
    "outputs": ["out"],
    "env": {{ "SOURCE": "{{{{mantle-source:src.main}}}}" }},
    "inputs": [{{ "kind": "source", "source": "src.main" }}],
    "fixed_output": null,
    "addressing_mode": "input-addressed",
    "sandbox": "native",
    "dynamic_plan_outputs": []
  }},
  "requested_outputs": ["out"],
  "policy": {{ "sandbox": "inherit", "substitutions": "inherit", "store_prefix": "inherit", "host_paths": "none" }}
}},
{{
  "id": "unit.root",
  "derivation": {{
    "name": "unit-root",
    "builder": "{TEST_NATIVE_PLAN_STORE_PATH}/bin/builder",
    "system": "x86_64-linux",
    "args": ["--dependency={{{{mantle-unit-output:unit.dep:out}}}}"],
    "outputs": ["out"],
    "env": {{ "DEPENDENCY": "{{{{mantle-unit-output:unit.dep:out}}}}" }},
    "inputs": [{{ "kind": "unit_output", "unit": "unit.dep", "output": "out" }}],
    "fixed_output": null,
    "addressing_mode": "input-addressed",
    "sandbox": "native",
    "dynamic_plan_outputs": []
  }},
  "requested_outputs": ["out"],
  "policy": {{ "sandbox": "inherit", "substitutions": "inherit", "store_prefix": "inherit", "host_paths": "none" }}
}}
  ],
  "roots": ["unit.root"],
  "provenance": {{}}
}}"#,
    )
    .into_bytes()
}

fn declare_native_plan_output(kp: &mut DerivationRegistry, sp: &StorePath<String>, output_name: &str) {
    let abs = sp.to_absolute_path_with_prefix(kp.store_dir());
    let entry = kp.get_by_drv_path_mut(&abs).unwrap();
    entry.dynamic_plan_outputs = vec![output_name.to_string()];
}
fn register_bound_consumer(kp: &mut DerivationRegistry, producer: &StorePath<String>) -> (StorePath<String>, String) {
    let (_, mut drv) = build_and_register_multi("native-static-base", &["out"], &[(producer.clone(), "plan")], kp);
    // The helper returns an already-finalized IA derivation. Recalculate
    // this distinct consumer from an unpopulated output and environment.
    drv.outputs.get_mut("out").unwrap().path = None;
    drv.environment.insert("out".to_owned(), BString::from(""));
    let name = "app";
    let placeholder = nix_compat::store_path::hash_placeholder(&format!("mantle-plan-output:{name}"));
    let records = serde_json::json!([{
        "name": name,
        "producer_drv_path": producer.to_absolute_path(),
        "plan_output": "plan",
        "root": "unit.main",
        "unit_output": "out",
        "placeholder": placeholder.clone(),
    }]);
    drv.environment
        .insert(PLAN_OUTPUT_BINDINGS_ENV_KEY.to_owned(), BString::from(serde_json::to_vec(&records).unwrap()));
    drv.arguments.push(format!("--bound={placeholder}"));
    drv.environment.insert("name".to_owned(), BString::from("native-static-consumer"));
    let hdm = drv.hash_derivation_modulo(|parent| kp.get_hdm_by_drv_path(&parent.to_absolute_path()).unwrap());
    drv.calculate_output_paths("native-static-consumer", &hdm).unwrap();
    let path = drv.calculate_derivation_path("native-static-consumer").unwrap();
    kp.insert(path.clone(), hdm, drv, false, None);
    (path, placeholder)
}
#[test]
fn bound_consumer_waits_on_registered_root_and_reports_root_failure() {
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("binding-producer", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let root = register_drv(&mut kp, "binding-root.drv", &make_drv());
    let mut worker = Worker::new(1);
    worker.want(&consumer, &kp, true).unwrap();
    worker.want(&root, &kp, true).unwrap();
    let consumer_key = consumer.to_absolute_path();
    let producer_key = producer.to_absolute_path();
    let root_key = root.to_absolute_path();
    worker.native_plan_binding_facts.insert(
        (producer_key.clone(), "plan".to_owned()),
        NativePlanBindingFact::Accepted(Box::new(AcceptedNativePlanBinding {
            plan: CanonicalNativePlan::V1(
                decode_validated_plan_v1(&valid_native_plan_bytes(), kp.store_dir()).unwrap(),
            ),
            registered_units: BTreeMap::from([(UnitId::new("unit.main").unwrap(), root.clone())]),
        })),
    );
    worker.resolve_binding_states(&consumer_key, &kp).unwrap();
    worker.attach_binding_roots(&consumer_key).unwrap();
    assert_eq!(worker.registry.get(&consumer_key).unwrap().state, GoalState::Waiting { remaining_deps: 2 });
    assert!(worker.registry.get(&consumer_key).unwrap().waitees.contains(&root_key));
    assert!(worker.pressure_dirty_goals.contains(&root_key));
    worker.ready_goals.remove(&producer_key);
    worker.registry.get_mut(&producer_key).unwrap().mark_building().unwrap();
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    worker
        .complete_goal(
            &producer_key,
            BuildOutcome {
                drv_path: producer,
                outputs: BTreeMap::new(),
                substitutions: BTreeMap::new(),
                cached: false,
                log: None,
                sandbox_timing: None,
            },
            &mut outcomes,
            &mut all_outcomes,
            &mut failed,
        )
        .unwrap();
    assert_eq!(worker.registry.get(&consumer_key).unwrap().state, GoalState::Waiting { remaining_deps: 1 });
    assert!(!worker.ready_goals.contains_key(&consumer_key));
    worker.ready_goals.remove(&root_key);
    worker.registry.get_mut(&root_key).unwrap().mark_building().unwrap();
    worker
        .fail_goal(&root_key, "root build denied", BuildFailureFacts::builder(), None, &mut failed)
        .unwrap();
    assert_eq!(worker.registry.get(&consumer_key).unwrap().state, GoalState::Failed);
    let row = &worker.binding_reports()[0];
    assert_eq!(row.failure_reason.as_deref(), Some("plan-output-root-failed"));
    assert_eq!(row.status, "rejected");
}

#[test]

fn failed_producer_marks_static_binding_before_consumer_dispatch() {
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("binding-failed-producer", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let mut worker = Worker::new(1);
    worker.want(&consumer, &kp, true).unwrap();
    let producer_key = producer.to_absolute_path();
    worker.ready_goals.remove(&producer_key);
    worker.registry.get_mut(&producer_key).unwrap().mark_building().unwrap();
    let mut failed = Vec::new();
    worker
        .fail_goal(&producer_key, "producer failed", BuildFailureFacts::builder(), None, &mut failed)
        .unwrap();
    assert_eq!(worker.registry.get(&consumer.to_absolute_path()).unwrap().state, GoalState::Failed);
    assert_eq!(worker.binding_reports()[0].failure_reason.as_deref(), Some("plan-output-producer-failed"));
}

#[test]
fn consumer_arriving_after_failed_producer_is_ready_to_reject_not_stuck_waiting() {
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("binding-earlier-failure", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let mut worker = Worker::new(1);
    worker.want(&producer, &kp, true).unwrap();
    let producer_key = producer.to_absolute_path();
    worker.ready_goals.remove(&producer_key);
    worker.registry.get_mut(&producer_key).unwrap().mark_building().unwrap();
    worker
        .fail_goal(&producer_key, "producer failed", BuildFailureFacts::builder(), None, &mut Vec::new())
        .unwrap();
    worker.want(&consumer, &kp, true).unwrap();
    let consumer_key = consumer.to_absolute_path();
    assert_eq!(worker.registry.get(&consumer_key).unwrap().state, GoalState::Ready);
    assert!(worker.ready_goals.contains_key(&consumer_key));
    assert_eq!(worker.binding_reports()[0].failure_reason.as_deref(), Some("plan-output-producer-failed"));
}

#[test]
fn native_binding_distinguishes_missing_root_from_missing_unit_output() {
    for (root_name, output_name, expected) in [
        ("unit.absent", "absent", "plan-output-root-missing"),
        ("unit.main", "absent", "plan-output-output-missing"),
    ] {
        let mut kp = DerivationRegistry::default();
        let (producer, _) = build_and_register_multi("binding-missing", &["out", "plan"], &[], &mut kp);
        declare_native_plan_output(&mut kp, &producer, "plan");
        let (consumer, _) = register_bound_consumer(&mut kp, &producer);
        let mut worker = Worker::new(1);
        worker.want(&consumer, &kp, true).unwrap();
        let consumer_key = consumer.to_absolute_path();
        let binding = &mut worker.plan_output_bindings.get_mut(&consumer_key).unwrap()[0];
        binding.record.root = UnitId::new(root_name).unwrap();
        binding.record.unit_output = OutputName::new(output_name).unwrap();
        worker.native_plan_binding_facts.insert(
            (producer.to_absolute_path(), "plan".to_owned()),
            NativePlanBindingFact::Accepted(Box::new(AcceptedNativePlanBinding {
                plan: CanonicalNativePlan::V1(
                    decode_validated_plan_v1(&valid_native_plan_bytes(), kp.store_dir()).unwrap(),
                ),
                registered_units: BTreeMap::new(),
            })),
        );
        worker.resolve_binding_states(&consumer_key, &kp).unwrap();
        let row = &worker.binding_reports()[0];
        assert_eq!(row.failure_reason.as_deref(), Some(expected));
        assert!(row.root_drv_path.is_none());
        assert!(row.output_path.is_none());
    }
}

#[test]
fn native_dynamic_registration_resolves_declared_placeholders_and_defers_ca_realization() {
    let canonical = decode_validated_plan_v1(&native_plan_with_placeholders_bytes(), "/nix/store").unwrap();
    let sources = dynamic_sources_by_id(&canonical.plan.sources, "/nix/store").unwrap();
    let dep = canonical.plan.units.iter().find(|unit| unit.id.as_str() == "unit.dep").unwrap();
    let root = canonical.plan.units.iter().find(|unit| unit.id.as_str() == "unit.root").unwrap();
    let mut registry = DerivationRegistry::default();
    let mut registered = BTreeMap::new();

    let dep_drv = register_native_dynamic_unit(dep, &sources, &registered, &mut registry, "/nix/store").unwrap();
    registered.insert(dep.id.clone(), dep_drv.clone());
    let dep_output = registry.get_output_path(&dep_drv.to_absolute_path(), "out").unwrap().to_absolute_path();
    let root_drv = register_native_dynamic_unit(root, &sources, &registered, &mut registry, "/nix/store").unwrap();
    let root_entry = registry.get_by_drv_path(&root_drv.to_absolute_path()).unwrap();
    let dep_entry = registry.get_by_drv_path(&dep_drv.to_absolute_path()).unwrap();

    assert_eq!(dep_entry.derivation.environment["SOURCE"].as_slice(), TEST_NATIVE_PLAN_STORE_PATH.as_bytes());
    assert_eq!(root_entry.derivation.environment["DEPENDENCY"].as_slice(), dep_output.as_bytes());
    assert_eq!(root_entry.derivation.arguments, vec![format!("--dependency={dep_output}")]);
    assert!(!root_entry.derivation.arguments[0].contains("{{mantle-"));
    let dep_hash = dep_entry.hash_derivation_modulo;
    let dep_derivation = dep_entry.derivation.clone();
    let dep_is_ca = dep_entry.content_addressed;
    let existing_count = registry.len();
    let duplicate = register_native_dynamic_unit(dep, &sources, &BTreeMap::new(), &mut registry, "/nix/store").unwrap();
    assert_eq!(duplicate, dep_drv);
    assert_eq!(registry.len(), existing_count);
    let mut colliding = DerivationRegistry::default();
    colliding.insert(dep_drv.clone(), dep_hash, dep_derivation, dep_is_ca, None);
    let error =
        register_native_dynamic_unit(dep, &sources, &BTreeMap::new(), &mut colliding, "/nix/store").unwrap_err();
    assert!(error.to_string().contains("already has a different admitted identity"));

    let mut ca_dep = dep.clone();
    ca_dep.derivation.addressing_mode = AddressingMode::ContentAddressed;
    let mut ca_registry = DerivationRegistry::default();
    let ca_drv =
        register_native_dynamic_unit(&ca_dep, &sources, &BTreeMap::new(), &mut ca_registry, "/nix/store").unwrap();
    let provisional = String::from_utf8(
        ca_registry.get_by_drv_path(&ca_drv.to_absolute_path()).unwrap().derivation.environment["out"].to_vec(),
    )
    .unwrap();
    assert!(ca_registry.get_output_path(&ca_drv.to_absolute_path(), "out").is_none());
    let ca_count = ca_registry.len();
    let ca_duplicate =
        register_native_dynamic_unit(&ca_dep, &sources, &BTreeMap::new(), &mut ca_registry, "/nix/store").unwrap();
    assert_eq!(ca_duplicate, ca_drv);
    assert_eq!(ca_registry.len(), ca_count);
    assert!(ca_registry.get_output_path(&ca_drv.to_absolute_path(), "out").is_none());
    assert_eq!(
        ca_registry.get_by_drv_path(&ca_drv.to_absolute_path()).unwrap().derivation.environment["out"].as_slice(),
        provisional.as_bytes(),
    );
    let ca_registered = BTreeMap::from([(ca_dep.id.clone(), ca_drv.clone())]);
    let ca_root = register_native_dynamic_unit(root, &sources, &ca_registered, &mut ca_registry, "/nix/store").unwrap();
    let ca_root_derivation = &ca_registry.get_by_drv_path(&ca_root.to_absolute_path()).unwrap().derivation;
    assert!(ca_root_derivation.input_derivations.contains_key(&ca_drv));
    assert_eq!(ca_root_derivation.arguments, vec![format!("--dependency={provisional}")]);
    assert_eq!(ca_root_derivation.environment["DEPENDENCY"].as_slice(), provisional.as_bytes());
}

#[tokio::test]
async fn dispatch_at_capacity_retains_undispatched_ready_goal() {
    let bs = MemoryBlobService::default();
    let mut builder = make_test_builder(bs);
    let mut known_paths = DerivationRegistry::default();
    let roots: Vec<StorePath<String>> = (0..TEST_MAX_JOB_READY_ROOTS)
        .map(|index| build_and_register(&format!("capacity-{index}"), &[], &mut known_paths).0)
        .collect();
    let mut worker = Worker::new(TEST_MAX_JOB_BUDGET);
    for root in &roots {
        worker.want(root, &known_paths, true).unwrap();
    }
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    let mut native_dynamic_plans = Vec::new();
    let mut state = WorkerLoopState {
        sem: Arc::new(Semaphore::new(usize::try_from(TEST_MAX_JOB_BUDGET).unwrap())),
        join_set: JoinSet::new(),
        pending_meta: HashMap::new(),
        outcomes: &mut outcomes,
        all_outcomes: &mut all_outcomes,
        failed: &mut failed,
        native_dynamic_plans: &mut native_dynamic_plans,
        completed_count: 0,
    };

    let mut dispatched_snapshots = Vec::new();
    let dispatched = {
        let mut observe = |registry: &GoalRegistry| {
            dispatched_snapshots.push(registry.iter().filter(|(_, goal)| goal.state == GoalState::Building).count());
        };
        worker
            .dispatch_ready(&mut builder, &mut known_paths, &mut state, &mut Some(&mut observe))
            .await
            .unwrap()
    };

    assert_eq!(dispatched, TEST_MAX_JOB_BUDGET);
    assert_eq!(dispatched_snapshots, [1, 2], "each real scheduler dispatch emits its own state change");
    assert_eq!(state.join_set.len(), usize::try_from(TEST_MAX_JOB_BUDGET).unwrap());
    assert_eq!(worker.ready_goals.len(), TEST_READY_ROOTS_AFTER_DISPATCH);
    state.join_set.abort_all();
    for _ in 0..TEST_MAX_JOB_BUDGET {
        let _ = state.join_set.join_next().await;
    }
    assert!(state.join_set.is_empty());
}

#[tokio::test]
async fn dispatch_rejects_running_count_over_budget_before_ready_mutation() {
    let bs = MemoryBlobService::default();
    let mut builder = make_test_builder(bs);
    let mut known_paths = DerivationRegistry::default();
    let (root, _) = build_and_register("over-capacity", &[], &mut known_paths);
    let mut worker = Worker::new(TEST_MAX_JOB_BUDGET);
    worker.want(&root, &known_paths, true).unwrap();
    let ready_before = worker.ready_goals.clone();
    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    let mut native_dynamic_plans = Vec::new();
    let mut state = WorkerLoopState {
        sem: Arc::new(Semaphore::new(usize::try_from(TEST_MAX_JOB_BUDGET).unwrap())),
        join_set: JoinSet::new(),
        pending_meta: HashMap::new(),
        outcomes: &mut outcomes,
        all_outcomes: &mut all_outcomes,
        failed: &mut failed,
        native_dynamic_plans: &mut native_dynamic_plans,
        completed_count: 0,
    };
    for _ in 0..TEST_RUNNING_OVER_BUDGET {
        state.join_set.spawn(async { std::future::pending().await });
    }

    let result = worker.dispatch_ready(&mut builder, &mut known_paths, &mut state, &mut None).await;

    assert!(result.unwrap_err().to_string().contains("exceeds configured max_jobs"));
    assert_eq!(worker.ready_goals, ready_before);
    assert!(worker.priority_decisions.is_empty());
    state.join_set.abort_all();
    while state.join_set.join_next().await.is_some() {}
    assert!(state.join_set.is_empty());
}

#[tokio::test]
async fn pool_dispatch_routes_the_goal_to_the_selected_endpoint() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (ordinary, ordinary_calls) = MockBuildService::new(bs.clone());
    let builder = Builder::new(
        bs.clone(),
        ds,
        ordinary,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let (endpoint_a, calls_a) = MockBuildService::new(bs.clone());
    let (endpoint_b, calls_b) = MockBuildService::new(bs.clone());

    struct SecondEndpointSelector;

    impl crate::distributed::PoolGoalSelector for SecondEndpointSelector {
        fn select(
            &self,
            goal: &crate::distributed::PreparedPoolGoal,
            endpoint_ids: &[String],
        ) -> Result<usize, crate::distributed::PoolSelectionError> {
            let parsed = serde_json::from_str::<nix_compat::derivation::Derivation>(&goal.derivation_json)
                .map_err(|_| crate::distributed::PoolSelectionError::NoFit)?;
            if goal.closure.is_empty()
                || goal.closure[0].drv_path != goal.drv_path
                || goal.closure[0].derivation_json != goal.derivation_json
            {
                return Err(crate::distributed::PoolSelectionError::NoFit);
            }
            if goal.system.is_empty() || goal.required_sandbox_mode != "practical" || parsed.system != goal.system {
                return Err(crate::distributed::PoolSelectionError::NoFit);
            }
            endpoint_ids
                .iter()
                .position(|id| id == "worker-b")
                .ok_or(crate::distributed::PoolSelectionError::NoFit)
        }
    }

    let dispatch = std::sync::Arc::new(
        crate::distributed::PoolDispatch::new(
            vec![
                crate::distributed::PoolEndpointService::new(
                    "worker-a",
                    std::sync::Arc::new(crate::distributed::BuildServiceExecutor::new(endpoint_a))
                        as std::sync::Arc<dyn crate::distributed::PoolGoalExecutor>,
                ),
                crate::distributed::PoolEndpointService::new(
                    "worker-b",
                    std::sync::Arc::new(crate::distributed::BuildServiceExecutor::new(endpoint_b))
                        as std::sync::Arc<dyn crate::distributed::PoolGoalExecutor>,
                ),
            ],
            std::sync::Arc::new(SecondEndpointSelector),
        )
        .expect("fixture pool dispatch"),
    );
    let mut builder = builder.with_pool_dispatch(dispatch);

    let mut kp = DerivationRegistry::default();
    let (sp, _) = build_and_register("pool-routed", &[], &mut kp);
    let mut w = Worker::new(1);
    w.want(&sp, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    assert_eq!(result.outcomes.len(), 1);
    assert!(result.failed.is_empty());
    assert_eq!(ordinary_calls.lock().unwrap().len(), 0, "ordinary service must not run");
    assert_eq!(calls_a.lock().unwrap().len(), 0, "unselected endpoint must not run");
    assert_eq!(calls_b.lock().unwrap().len(), 1, "selected endpoint runs the goal");
}

#[tokio::test]
async fn pool_dispatch_with_local_fallback_runs_local_service_and_classifies_tight_budget() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    struct NoFitSelector;
    impl crate::distributed::PoolGoalSelector for NoFitSelector {
        fn select(
            &self,
            _goal: &crate::distributed::PreparedPoolGoal,
            _endpoint_ids: &[String],
        ) -> Result<usize, crate::distributed::PoolSelectionError> {
            Err(crate::distributed::PoolSelectionError::NoFit)
        }
    }

    struct TightBudgetWatchService {
        calls: Arc<AtomicUsize>,
        cancellable_calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl BuildService for TightBudgetWatchService {
        async fn do_build(
            &self,
            _request: snix_build::buildservice::BuildRequest,
        ) -> std::io::Result<snix_build::buildservice::BuildResult> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(snix_build::buildservice::classified_io_error(
                std::io::ErrorKind::TimedOut,
                snix_build::buildservice::SandboxFailureClass::WallDeadlineExceeded,
                "one-shot tight budget fallback elapsed",
            ))
        }

        async fn do_build_cancellable(
            &self,
            _request: snix_build::buildservice::BuildRequest,
            _cancellation: watch::Receiver<bool>,
        ) -> std::io::Result<snix_build::buildservice::BuildResult> {
            self.cancellable_calls.fetch_add(1, Ordering::Relaxed);
            Err(snix_build::buildservice::classified_io_error(
                std::io::ErrorKind::TimedOut,
                snix_build::buildservice::SandboxFailureClass::WallDeadlineExceeded,
                "watch tight budget fallback elapsed",
            ))
        }
    }

    let make_dispatch = |fallback: bool, bs: MemoryBlobService| {
        let (endpoint, ep_calls) = MockBuildService::new(bs);
        let dispatch = std::sync::Arc::new(
            crate::distributed::PoolDispatch::new(
                vec![crate::distributed::PoolEndpointService::new(
                    "worker-a",
                    std::sync::Arc::new(crate::distributed::BuildServiceExecutor::new(endpoint))
                        as std::sync::Arc<dyn crate::distributed::PoolGoalExecutor>,
                )],
                std::sync::Arc::new(NoFitSelector),
            )
            .unwrap()
            .with_local_fallback(fallback),
        );
        (dispatch, ep_calls)
    };

    // 1. with_local_fallback(true) + NoFit -> runs local MockBuildService.
    let bs = MemoryBlobService::default();
    let (local_mock, local_calls) = MockBuildService::new(bs.clone());
    let (dispatch_ok, ep_calls_ok) = make_dispatch(true, bs.clone());
    let mut builder_ok = Builder::new(
        bs.clone(),
        tmp_ds(),
        local_mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    )
    .with_pool_dispatch(dispatch_ok);
    let mut kp = DerivationRegistry::default();
    let (sp1, _) = build_and_register("fallback-ok", &[], &mut kp);
    let mut w1 = Worker::new(1);
    w1.want(&sp1, &kp, true).unwrap();
    let res1 = w1.run(&mut builder_ok, &mut kp).await.unwrap();
    assert_eq!(res1.outcomes.len(), 1);
    assert!(res1.failed.is_empty());
    assert_eq!(ep_calls_ok.lock().unwrap().len(), 0);
    assert_eq!(local_calls.lock().unwrap().len(), 1);

    // 2. with_local_fallback(false) + NoFit -> fails with remote-pool, 0 local calls.
    let (local_no, local_no_calls) = MockBuildService::new(bs.clone());
    let (dispatch_no, _) = make_dispatch(false, bs.clone());
    let mut builder_no = Builder::new(
        bs.clone(),
        tmp_ds(),
        local_no,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    )
    .with_pool_dispatch(dispatch_no);
    let (sp2, _) = build_and_register("fallback-disallowed", &[], &mut kp);
    let mut w2 = Worker::new(1);
    w2.want(&sp2, &kp, true).unwrap();
    let res2 = w2.run(&mut builder_no, &mut kp).await.unwrap();
    assert_eq!(res2.failed.len(), 1);
    assert!(res2.failed[0].error.contains("remote-pool"));
    assert_eq!(local_no_calls.lock().unwrap().len(), 0);

    // 3. with_local_fallback(true) + WallDeadlineExceeded in both one-shot and watch modes ->
    //    WallTimeout.
    let oneshot_calls = Arc::new(AtomicUsize::new(0));
    let watch_calls = Arc::new(AtomicUsize::new(0));
    let (dispatch_tb, _) = make_dispatch(true, bs.clone());
    let mut builder_tb = Builder::new(
        bs,
        tmp_ds(),
        TightBudgetWatchService {
            calls: oneshot_calls.clone(),
            cancellable_calls: watch_calls.clone(),
        },
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    )
    .with_pool_dispatch(dispatch_tb);
    let (sp3, _) = build_and_register("fallback-oneshot-wall", &[], &mut kp);
    let mut w3 = Worker::new(1);
    w3.want(&sp3, &kp, true).unwrap();
    let res3 = w3.run(&mut builder_tb, &mut kp).await.unwrap();
    assert_eq!(res3.failed.len(), 1);
    assert_eq!(res3.failed[0].error_class, BuildFailureClass::WallTimeout);
    assert_eq!(oneshot_calls.load(Ordering::Relaxed), 1);

    let (sp4, _) = build_and_register("fallback-watch-wall", &[], &mut kp);
    let (tx, mut rx) = mpsc::channel(1);
    tx.send(EvalMessage {
        label: sp4.name().to_string(),
        drv_path: sp4,
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let mut w4 = Worker::new(1);
    let res4 = w4.run_streaming_cancellable(&mut builder_tb, &mut kp, &mut rx, None, cancel_rx).await.unwrap();
    assert_eq!(res4.failed.len(), 1);
    assert_eq!(res4.failed[0].error_class, BuildFailureClass::WallTimeout);
    assert_eq!(watch_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn pool_dispatch_local_fallback_enforces_real_bubblewrap_wall_deadline() {
    if !crate::test_support::real_bwrap_and_shell_available() {
        eprintln!("skipping: real bwrap and static sandbox shell unavailable");
        return;
    }
    struct NoFitSelector;
    impl crate::distributed::PoolGoalSelector for NoFitSelector {
        fn select(
            &self,
            _goal: &crate::distributed::PreparedPoolGoal,
            _endpoint_ids: &[String],
        ) -> Result<usize, crate::distributed::PoolSelectionError> {
            Err(crate::distributed::PoolSelectionError::NoFit)
        }
    }

    let workdir = tempfile::tempdir().unwrap();
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let mut policy = crate::LocalExecutionPolicy::standard();
    policy.wall_deadline = crate::LocalWallDeadlinePolicy::Bounded { wall_deadline_secs: 1 };
    let bwrap =
        snix_build::buildservice::BubblewrapBuildService::new(workdir.path().to_path_buf(), bs.clone(), ds.clone())
            .with_execution_policy(policy.to_snix_execution_policy().unwrap())
            .unwrap();

    let (endpoint, _) = MockBuildService::new(bs.clone());
    let dispatch = std::sync::Arc::new(
        crate::distributed::PoolDispatch::new(
            vec![crate::distributed::PoolEndpointService::new(
                "worker-a",
                std::sync::Arc::new(crate::distributed::BuildServiceExecutor::new(endpoint))
                    as std::sync::Arc<dyn crate::distributed::PoolGoalExecutor>,
            )],
            std::sync::Arc::new(NoFitSelector),
        )
        .unwrap()
        .with_local_fallback(true),
    );
    let mut builder = Builder::new(
        bs,
        ds,
        bwrap,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    )
    .with_pool_dispatch(dispatch);

    let mut outputs = std::collections::BTreeMap::new();
    outputs.insert("out".to_string(), nix_compat::derivation::Output {
        path: None,
        ca_hash: None,
    });
    let mut environment = std::collections::BTreeMap::new();
    environment.insert("name".to_string(), "real-bwrap-fallback-timeout".into());
    environment.insert("system".to_string(), "x86_64-linux".into());
    environment.insert("builder".to_string(), "/bin/sh".into());
    environment.insert("out".to_string(), "".into());
    let mut drv = nix_compat::derivation::Derivation {
        arguments: vec![
            "-c".into(),
            "/bin/busybox sleep 5; /bin/busybox echo late > $out".into(),
        ],
        builder: "/bin/sh".to_string(),
        environment,
        input_derivations: std::collections::BTreeMap::new(),
        input_sources: std::collections::BTreeSet::new(),
        outputs,
        system: "x86_64-linux".to_string(),
    };
    let mut kp = DerivationRegistry::default();
    let hdm = drv.hash_derivation_modulo(|_| panic!("leaf derivation"));
    drv.calculate_output_paths("real-bwrap-fallback-timeout", &hdm).unwrap();
    let sp = drv.calculate_derivation_path("real-bwrap-fallback-timeout").unwrap();
    kp.insert(sp.clone(), hdm, drv, false, None);

    let mut worker = Worker::new(1);
    worker.want(&sp, &kp, true).unwrap();
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].error_class, BuildFailureClass::WallTimeout);
}

#[tokio::test]
async fn run_single_leaf_builds_once() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (sp, _) = build_and_register("solo", &[], &mut kp);

    let mut w = Worker::new(1);
    w.want(&sp, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    assert_eq!(result.outcomes.len(), 1);
    assert!(result.failed.is_empty());
    assert!(!result.outcomes[0].cached);

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
}

#[tokio::test]
async fn run_chain_builds_in_order() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (dep_path, _) = build_and_register("dep", &[], &mut kp);
    let (mid_path, _) = build_and_register("mid", &[(dep_path.clone(), "out")], &mut kp);
    let (top_path, _) = build_and_register("top", &[(mid_path.clone(), "out")], &mut kp);

    let mut w = Worker::new(1);
    w.want(&top_path, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    assert_eq!(result.outcomes.len(), 1);
    assert!(result.outcomes[0].drv_path.name().contains("top"));
    assert_eq!(result.priority_decisions.len(), TEST_CHAIN_GOAL_COUNT);
    let path_nodes: Vec<u32> =
        result.priority_decisions.iter().map(|decision| decision.known_critical_path_nodes).collect();
    assert_eq!(path_nodes, vec![TEST_CHAIN_LEAF_PATH_NODES, TEST_CHAIN_MID_PATH_NODES, 1]);

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    // Verify ordering: dep before mid before top.
    let pos_dep = recorded.iter().position(|a| a.iter().any(|s| s.contains("dep"))).unwrap();
    let pos_mid = recorded.iter().position(|a| a.iter().any(|s| s.contains("mid"))).unwrap();
    let pos_top = recorded.iter().position(|a| a.iter().any(|s| s.contains("top"))).unwrap();
    assert!(pos_dep < pos_mid, "dep before mid");
    assert!(pos_mid < pos_top, "mid before top");
    drop(recorded);
    // dep wakes mid once, mid wakes top once.
    assert_eq!(result.waiter_notifications, 2, "one notification per dependent");
}

#[tokio::test]
async fn run_diamond_builds_shared_once() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (shared, _) = build_and_register("shared", &[], &mut kp);
    let (left, _) = build_and_register("left", &[(shared.clone(), "out")], &mut kp);
    let (right, _) = build_and_register("right", &[(shared.clone(), "out")], &mut kp);

    let mut w = Worker::new(2);
    w.want(&left, &kp, true).unwrap();
    w.want(&right, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    assert_eq!(result.outcomes.len(), 2);
    assert_eq!(result.priority_decisions.len(), TEST_CHAIN_GOAL_COUNT);
    assert_eq!(result.priority_decisions[0].blocked_root_count, TEST_SHARED_BLOCKED_ROOTS);
    assert_eq!(
        result.priority_decisions[0].selection_reason,
        crate::scheduling::PrioritySelectionReason::SoleCandidate
    );

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 3, "shared + left + right");
    let shared_builds = recorded.iter().filter(|a| a.iter().any(|s| s.contains("shared"))).count();
    assert_eq!(shared_builds, 1, "shared built exactly once");
    drop(recorded);
    // Shared wakes both branches once; the two roots have no waiters.
    assert_eq!(result.waiter_notifications, 2, "one notification per dependent");
}

// r[verify build_scheduling.lazy_known_critical_path]
#[tokio::test]
async fn worker_selects_shared_root_pressure_before_fifo_insertion() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());
    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (short, _) = build_and_register("fifo-first-short", &[], &mut kp);
    let (shared, _) = build_and_register("pressure-shared", &[], &mut kp);
    let (left, _) = build_and_register("pressure-left", &[(shared.clone(), "out")], &mut kp);
    let (right, _) = build_and_register("pressure-right", &[(shared.clone(), "out")], &mut kp);

    let mut worker = Worker::new(1);
    worker.want(&short, &kp, true).unwrap();
    worker.want(&left, &kp, true).unwrap();
    worker.want(&right, &kp, true).unwrap();
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    let recorded = calls.lock().unwrap();

    assert_eq!(result.outcomes.len(), TEST_PRIORITY_ROOT_OUTCOME_COUNT);
    assert!(recorded[0].iter().any(|argument| argument.contains("pressure-shared")));
    assert_eq!(result.priority_decisions[0].blocked_root_count, TEST_SHARED_BLOCKED_ROOTS);
    assert_eq!(
        result.priority_decisions[0].selection_reason,
        crate::scheduling::PrioritySelectionReason::KnownGraphPressure
    );
}

// r[verify build_scheduling.lazy_known_critical_path]
#[test]
fn later_graph_arrival_does_not_relabel_prior_priority_evidence() {
    let mut kp = DerivationRegistry::default();
    let (first, _) = build_and_register("first-root", &[], &mut kp);
    let (later_leaf, _) = build_and_register("later-leaf", &[], &mut kp);
    let (later_root, _) = build_and_register("later-root", &[(later_leaf, "out")], &mut kp);
    let mut worker = Worker::new(1);
    worker.want(&first, &kp, true).unwrap();
    let selected = worker.select_next_ready_goal().unwrap();
    let prior = worker.priority_decisions[0].clone();

    worker.want(&later_root, &kp, true).unwrap();

    assert_eq!(selected, Some(first.to_absolute_path()));
    assert_eq!(worker.priority_decisions[0], prior);
    assert_eq!(worker.priority_decisions[0].competing_goal_count, 1);
}

#[test]
fn worker_consumes_only_normalized_eligible_preference_facts() {
    let mut known_paths = DerivationRegistry::default();
    let (unknown, _) = build_and_register("unknown-route", &[], &mut known_paths);
    let (local, _) = build_and_register("local-route", &[], &mut known_paths);
    let local_key = local.to_absolute_path();
    let mut worker = Worker::new(1);
    worker.want(&unknown, &known_paths, true).unwrap();
    worker.want(&local, &known_paths, true).unwrap();
    let preference = crate::scheduling::normalize_eligible_preference(
        crate::scheduling::HardEligibilityFacts::ELIGIBLE,
        crate::scheduling::ResourceFitClass::Exact,
        crate::scheduling::ContentLocalityClass::FullyPresent,
        crate::scheduling::TransferCostClass::None,
    )
    .unwrap();
    worker
        .set_goal_scheduling_preference(&local_key, OperatorPolicyClass::Ordinary, preference)
        .unwrap();

    let selected = worker.select_next_ready_goal().unwrap();

    assert_eq!(selected, Some(local_key));
    assert_eq!(
        worker.priority_decisions[0].selection_reason,
        crate::scheduling::PrioritySelectionReason::ResourceFitClass
    );
}

#[test]
fn malformed_graph_rejects_before_ready_set_mutation() {
    let mut kp = DerivationRegistry::default();
    let (root, _) = build_and_register("malformed-root", &[], &mut kp);
    let root_key = root.to_absolute_path();
    let mut worker = Worker::new(1);
    worker.want(&root, &kp, true).unwrap();
    worker
        .registry
        .get_mut(&root_key)
        .unwrap()
        .waitees
        .push("/nix/store/missing-malformed.drv".to_string());
    let ready_before = worker.ready_goals.clone();

    let error = worker.select_next_ready_goal().unwrap_err();

    assert!(error.to_string().contains("unknown goal"));
    assert_eq!(worker.ready_goals, ready_before);
    assert_eq!(worker.scheduling_epoch, 0);
    assert!(worker.priority_decisions.is_empty());
}

#[tokio::test]
async fn run_disjoint_trees() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (a, _) = build_and_register("tree1-leaf", &[], &mut kp);
    let (b, _) = build_and_register("tree1-root", &[(a.clone(), "out")], &mut kp);
    let (c, _) = build_and_register("tree2-leaf", &[], &mut kp);
    let (d, _) = build_and_register("tree2-root", &[(c.clone(), "out")], &mut kp);

    let mut w = Worker::new(2);
    w.want(&b, &kp, true).unwrap();
    w.want(&d, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    assert_eq!(result.outcomes.len(), 2);

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 4);

    // Each leaf before its root.
    let pos_a = recorded.iter().position(|a| a.iter().any(|s| s.contains("tree1-leaf"))).unwrap();
    let pos_b = recorded.iter().position(|a| a.iter().any(|s| s.contains("tree1-root"))).unwrap();
    let pos_c = recorded.iter().position(|a| a.iter().any(|s| s.contains("tree2-leaf"))).unwrap();
    let pos_d = recorded.iter().position(|a| a.iter().any(|s| s.contains("tree2-root"))).unwrap();
    assert!(pos_a < pos_b, "tree1-leaf before tree1-root");
    assert!(pos_c < pos_d, "tree2-leaf before tree2-root");
}

#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(expected = "no root goals to build")]
async fn run_empty_worker_panics() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, _) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let mut w = Worker::new(1);

    // No roots — debug_assert catches this.
    let _ = w.run(&mut builder, &mut kp).await;
}

#[tokio::test]
async fn watch_empty_generation_commits_and_settles_before_shutdown() {
    let bs = MemoryBlobService::default();
    let (mock, _) = MockBuildService::new(bs.clone());
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut paths = DerivationRegistry::default();
    let (tx, mut updates) = mpsc::channel(2);
    let (events_tx, mut events) = mpsc::channel(4);
    tx.send(WatchWorkerUpdate {
        generation: 17,
        roots: vec![],
    })
    .await
    .unwrap();
    let mut worker = Worker::new(1);
    let controller = async move {
        match events.recv().await {
            Some(WatchWorkerEvent::CandidateReady { generation: 17, commit }) => commit.send(()).unwrap(),
            event => panic!("unexpected candidate event: {event:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(WatchWorkerEvent::Settled { generation: 17, outcomes, failed, source_generation_paths })
                if outcomes.is_empty() && failed.is_empty() && source_generation_paths.is_empty()
        ));
        drop(tx);
    };
    let (result, ()) = tokio::join!(worker.run_watch(&mut builder, &mut paths, &mut updates, &events_tx), controller,);
    let result = result.unwrap();
    assert!(result.outcomes.is_empty());
    assert!(result.failed.is_empty());
}

#[tokio::test]
async fn superseded_candidate_token_cannot_dispatch_or_publish_stale_output() {
    let blobs = MemoryBlobService::default();
    let (mut builder, pis, calls) = watch_mock_builder(&blobs);
    let mut paths = DerivationRegistry::default();
    let (old, _) = build_and_register("watch-old-uncommitted", &[], &mut paths);
    let output = paths.get_output_path(&old.to_absolute_path(), "out").unwrap();
    let (new, new_drv) = build_and_register("watch-new-uncommitted", &[], &mut paths);
    let new_hdm = paths.get_hdm_by_drv_path(&new.to_absolute_path()).unwrap();
    let (tx, mut updates) = mpsc::channel(4);
    let (events_tx, mut events) = mpsc::channel(8);
    tx.send(WatchWorkerUpdate {
        generation: 1,
        roots: vec![EvalMessage {
            label: "old".into(),
            drv_path: old,
            new_entries: vec![],
        }],
    })
    .await
    .unwrap();
    let mut worker = Worker::new(1);
    let controller = async move {
        let stale_commit = match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("first CandidateReady timed out")
        {
            Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => commit,
            event => panic!("unexpected first event: {event:?}"),
        };
        tx.send(WatchWorkerUpdate {
            generation: 2,
            roots: vec![EvalMessage {
                label: "new".into(),
                drv_path: new.clone(),
                new_entries: vec![(new, new_hdm, new_drv, false, vec![], None)],
            }],
        })
        .await
        .unwrap();
        let superseded_commit = match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("second CandidateReady timed out")
        {
            Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit,
            event => panic!("unexpected second event: {event:?}"),
        };
        assert!(stale_commit.send(()).is_err(), "superseded generation accepted stale commit");
        drop(superseded_commit);
        tx.send(WatchWorkerUpdate {
            generation: 3,
            roots: vec![],
        })
        .await
        .unwrap();
        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("rollback CandidateReady timed out")
        {
            Some(WatchWorkerEvent::CandidateReady { generation: 3, commit }) => commit.send(()).unwrap(),
            event => panic!("unexpected rollback event: {event:?}"),
        }
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await.expect("rollback Settled timed out"),
            Some(WatchWorkerEvent::Settled { generation: 3, outcomes, failed, .. })
                if outcomes.is_empty() && failed.is_empty()
        ));
        drop(tx);
    };
    let mut run = std::pin::pin!(worker.run_watch(&mut builder, &mut paths, &mut updates, &events_tx));
    let mut controller = std::pin::pin!(controller);
    tokio::select! {
        early = &mut run => panic!("watch worker stopped before candidate protocol: {early:?}"),
        () = &mut controller => {}
    }
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("watch worker shutdown drain timed out")
        .unwrap();
    assert!(result.all_outcomes.is_empty());
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0, "uncommitted candidate reached BuildService");
    assert!(pis.get(*output.digest()).await.unwrap().is_none(), "uncommitted output published PathInfo");
    let mock_digest = blake3::hash(b"mock output").into();
    assert!(!blobs.has(&mock_digest).await.unwrap(), "uncommitted build wrote CAS");
}

#[tokio::test]
async fn watch_edits_and_additions_retain_signed_outputs_without_redispatch() {
    let blobs = MemoryBlobService::default();
    let (mut builder, pis, calls) = watch_mock_builder(&blobs);
    let mut paths = DerivationRegistry::default();
    let mut roots = Vec::new();
    let mut outputs = Vec::new();
    for name in ["watch-first", "watch-retained", "watch-edited", "watch-added"] {
        let (path, derivation) = build_and_register(name, &[], &mut paths);
        outputs.push(paths.get_output_path(&path.to_absolute_path(), "out").unwrap());
        let hdm = paths.get_hdm_by_drv_path(&path.to_absolute_path()).unwrap();
        roots.push(EvalMessage {
            label: name.into(),
            drv_path: path.clone(),
            new_entries: vec![(path, hdm, derivation, false, vec![], None)],
        });
    }
    let (tx, mut updates) = mpsc::channel(2);
    let (events_tx, mut events) = mpsc::channel(4);
    let mut worker = Worker::new(2);
    let controller = async {
        for (generation, selection, expected_dispatches) in [
            (1, vec![roots[0].clone(), roots[1].clone()], 2),
            (2, vec![roots[2].clone(), roots[1].clone()], 3),
            (3, vec![roots[2].clone(), roots[1].clone(), roots[3].clone()], 4),
            // Duplicate requests collapse to the same admitted identities.
            (4, vec![roots[3].clone(), roots[1].clone(), roots[2].clone(), roots[1].clone()], 4),
        ] {
            let expected: BTreeSet<_> = selection.iter().map(|root| root.drv_path.clone()).collect();
            tx.send(WatchWorkerUpdate {
                generation,
                roots: selection,
            })
            .await
            .unwrap();
            match events.recv().await {
                Some(WatchWorkerEvent::CandidateReady {
                    generation: received,
                    commit,
                }) if received == generation => {
                    commit.send(()).unwrap();
                }
                event => panic!("unexpected candidate: {event:?}"),
            }
            match events.recv().await {
                Some(WatchWorkerEvent::Settled {
                    generation: received,
                    outcomes,
                    failed,
                    ..
                }) if received == generation => {
                    assert!(failed.is_empty());
                    assert_eq!(
                        outcomes.iter().map(|outcome| outcome.drv_path.clone()).collect::<BTreeSet<_>>(),
                        expected
                    );
                    for outcome in outcomes {
                        assert!(!outcome.outputs.is_empty());
                        for output in outcome.outputs.values() {
                            assert!(pis.get(*output.store_path.digest()).await.unwrap().is_some());
                        }
                    }
                }
                event => panic!("unexpected settlement: {event:?}"),
            }
            assert_eq!(calls.load(Ordering::Relaxed), expected_dispatches);
        }
        // A malformed scheduler candidate must not terminate the watch or
        // destroy the completed generation; the shell can restore it.
        tx.send(WatchWorkerUpdate {
            generation: 5,
            roots: vec![EvalMessage {
                label: "missing".into(),
                drv_path: fake_sp("watch-missing.drv"),
                new_entries: vec![],
            }],
        })
        .await
        .unwrap();
        assert!(matches!(events.recv().await, Some(WatchWorkerEvent::Rejected { generation: 5 })));
        tx.send(WatchWorkerUpdate {
            generation: 6,
            roots: roots[1..].to_vec(),
        })
        .await
        .unwrap();
        match events.recv().await {
            Some(WatchWorkerEvent::CandidateReady { generation: 6, commit }) => commit.send(()).unwrap(),
            event => panic!("unexpected restoration: {event:?}"),
        }
        assert!(matches!(events.recv().await,
            Some(WatchWorkerEvent::Settled { generation: 6, outcomes, failed, .. })
                if outcomes.len() == 3 && failed.is_empty()));
        assert_eq!(calls.load(Ordering::Relaxed), 4, "rejected candidate discarded completed work");
        drop(tx);
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(worker.run_watch(&mut builder, &mut paths, &mut updates, &events_tx), controller)
    })
    .await
    .expect("watch edit regression exceeded cleanup guard");
    result.unwrap();
    for output in outputs {
        assert!(pis.get(*output.digest()).await.unwrap().is_some(), "completed signed output was lost");
    }
    let digest = blake3::hash(b"mock output").into();
    assert!(blobs.has(&digest).await.unwrap());
}

// ── run_streaming() tests ───────────────────────────────

#[tokio::test]
async fn streaming_single_root() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (sp, _) = build_and_register("solo", &[], &mut kp);

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);
    tx.send(EvalMessage {
        label: "solo".into(),
        drv_path: sp.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx); // Close channel — eval done.

    let mut w = Worker::new(1);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    assert_eq!(result.outcomes.len(), 1);
    assert!(result.failed.is_empty());
    assert_eq!(result.priority_decisions.len(), 1);
    assert_eq!(result.priority_decisions[0].scheduling_epoch, 1);

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
}

#[tokio::test]
async fn streaming_multiple_roots_arrive_incrementally() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (a, _) = build_and_register("pkg-a", &[], &mut kp);
    let (b, _) = build_and_register("pkg-b", &[], &mut kp);

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);

    // Send first root.
    tx.send(EvalMessage {
        label: "pkg-a".into(),
        drv_path: a.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();
    // Send second root.
    tx.send(EvalMessage {
        label: "pkg-b".into(),
        drv_path: b.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx);

    let mut w = Worker::new(2);
    let mut transitions: Vec<(String, GoalState)> = Vec::new();
    let result = {
        let mut observe = |registry: &GoalRegistry| {
            for (key, goal) in registry.iter().filter(|(_, goal)| goal.is_root) {
                if transitions
                    .iter()
                    .rev()
                    .find(|(previous_key, _)| previous_key == key)
                    .is_none_or(|(_, previous_state)| previous_state != &goal.state)
                {
                    transitions.push((key.to_string(), goal.state.clone()));
                }
            }
        };
        w.run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut observe)).await.unwrap()
    };

    assert_eq!(result.outcomes.len(), 2, "failed={:?}; transitions={transitions:?}", result.failed);
    for drv_key in [&a, &b] {
        let key = drv_key.to_absolute_path();
        let states: Vec<_> =
            transitions.iter().filter(|(observed, _)| observed == &key).map(|(_, state)| state).collect();
        let ready = states.iter().position(|state| matches!(state, GoalState::Ready)).expect("root became ready");
        let dispatched =
            states.iter().position(|state| matches!(state, GoalState::Building)).expect("root was dispatched");
        let completed = states.iter().position(|state| matches!(state, GoalState::Done)).expect("root completed");
        assert!(ready < dispatched && dispatched < completed, "{key} transitions: {states:?}");
    }

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
}

/// Holds one named build until the test releases it, so a root request can
/// arrive while that build is still running.
struct LateRootGatedBuildService {
    mock: MockBuildService,
    gated_name: &'static str,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl BuildService for LateRootGatedBuildService {
    async fn do_build(
        &self,
        request: snix_build::buildservice::BuildRequest,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        if request.command_args.iter().any(|argument| argument.contains(self.gated_name)) {
            self.release.notified().await;
        }
        self.mock.do_build(request).await
    }
}

fn late_root_builder<S: BuildService + 'static>(
    blobs: MemoryBlobService,
    service: S,
    output_dir: &std::path::Path,
) -> Builder<S> {
    Builder::new(
        blobs,
        tmp_ds(),
        service,
        test_pis(),
        output_dir.to_path_buf(),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    )
}

fn late_root_message(label: &str, drv_path: &StorePath<String>) -> EvalMessage {
    EvalMessage {
        label: label.to_owned(),
        drv_path: drv_path.clone(),
        new_entries: vec![],
    }
}

fn assert_late_root_exported(result: &WorkerResult, late_root: &StorePath<String>, output_dir: &std::path::Path) {
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.outcomes.len(), 2, "each requested root is reported once");
    let outcome = result
        .outcomes
        .iter()
        .find(|outcome| outcome.drv_path == *late_root)
        .expect("late root is reported");
    for path_info in outcome.outputs.values() {
        assert!(output_dir.join(path_info.store_path.to_string()).is_file(), "late root output is exported");
    }
}

#[tokio::test]
async fn streaming_dependency_requested_as_root_after_completion_is_exported_and_reported() {
    let output_dir = tempfile::tempdir().unwrap();
    let blobs = MemoryBlobService::default();
    let (mock, _calls) = MockBuildService::new(blobs.clone());
    let mut builder = late_root_builder(blobs, mock, output_dir.path());
    let mut kp = DerivationRegistry::default();
    let (dependency, _) = build_and_register("late-root-finished-dependency", &[], &mut kp);
    let (consumer, _) = build_and_register("late-root-finished-consumer", &[(dependency.clone(), "out")], &mut kp);
    let (tx, mut rx) = mpsc::channel(2);
    tx.try_send(late_root_message("consumer", &consumer)).unwrap();
    let mut tx = Some(tx);
    let dependency_key = dependency.to_absolute_path();
    let mut request_late_root = |goals: &GoalRegistry| {
        if goals.get(&dependency_key).is_some_and(|goal| goal.state == GoalState::Done)
            && let Some(sender) = tx.take()
        {
            sender.try_send(late_root_message("dependency", &dependency)).unwrap();
        }
    };
    let mut worker = Worker::new(1);
    let result = worker
        .run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut request_late_root))
        .await
        .unwrap();
    assert!(tx.is_none(), "the dependency root was requested after the dependency finished");
    assert_late_root_exported(&result, &dependency, output_dir.path());
}

#[tokio::test]
async fn streaming_dependency_requested_as_root_while_building_is_exported() {
    let output_dir = tempfile::tempdir().unwrap();
    let blobs = MemoryBlobService::default();
    let (mock, _calls) = MockBuildService::new(blobs.clone());
    let release = Arc::new(tokio::sync::Notify::new());
    let service = LateRootGatedBuildService {
        mock,
        gated_name: "late-root-running-dependency",
        release: Arc::clone(&release),
    };
    let mut builder = late_root_builder(blobs, service, output_dir.path());
    let mut kp = DerivationRegistry::default();
    let (dependency, _) = build_and_register("late-root-running-dependency", &[], &mut kp);
    let (consumer, _) = build_and_register("late-root-running-consumer", &[(dependency.clone(), "out")], &mut kp);
    let (tx, mut rx) = mpsc::channel(2);
    tx.try_send(late_root_message("consumer", &consumer)).unwrap();
    let mut tx = Some(tx);
    let mut is_released = false;
    let dependency_key = dependency.to_absolute_path();
    let mut request_late_root = |goals: &GoalRegistry| {
        let Some(goal) = goals.get(&dependency_key) else {
            return;
        };
        if goal.state != GoalState::Building {
            return;
        }
        if !goal.is_root {
            if let Some(sender) = tx.take() {
                sender.try_send(late_root_message("dependency", &dependency)).unwrap();
            }
        } else if !is_released {
            // Release the build only after the root request was admitted.
            is_released = true;
            release.notify_one();
        }
    };
    let mut worker = Worker::new(1);
    let result = worker
        .run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut request_late_root))
        .await
        .unwrap();
    assert!(is_released, "the dependency root was admitted while its build ran");
    assert_late_root_exported(&result, &dependency, output_dir.path());
}

#[tokio::test]
async fn streaming_failed_dependency_requested_as_root_later_reports_its_own_failure() {
    let output_dir = tempfile::tempdir().unwrap();
    let blobs = MemoryBlobService::default();
    let (mock, _calls) = FailingMockBuildService::new(blobs.clone(), vec!["late-root-failed-dependency".to_string()]);
    let mut builder = late_root_builder(blobs, mock, output_dir.path());
    let mut kp = DerivationRegistry::default();
    let (dependency, _) = build_and_register("late-root-failed-dependency", &[], &mut kp);
    let (consumer, _) = build_and_register("late-root-failed-consumer", &[(dependency.clone(), "out")], &mut kp);
    let (tx, mut rx) = mpsc::channel(2);
    tx.try_send(late_root_message("consumer", &consumer)).unwrap();
    let mut tx = Some(tx);
    let dependency_key = dependency.to_absolute_path();
    let mut request_late_root = |goals: &GoalRegistry| {
        if goals.get(&dependency_key).is_some_and(|goal| goal.state == GoalState::Failed)
            && let Some(sender) = tx.take()
        {
            sender.try_send(late_root_message("dependency", &dependency)).unwrap();
        }
    };
    let mut worker = Worker::new(1);
    let result = worker
        .run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut request_late_root))
        .await
        .unwrap();
    assert!(tx.is_none(), "the dependency root was requested after the dependency failed");
    assert!(result.outcomes.is_empty());
    assert_eq!(result.failed.len(), 2, "each requested root is reported once: {:?}", result.failed);
    let own = result.failed.iter().find(|failure| failure.drv_key == dependency_key).expect("late root failure");
    assert_eq!(own.origin_drv_key, dependency_key);
    let consumer_key = consumer.to_absolute_path();
    let waiting = result.failed.iter().find(|failure| failure.drv_key == consumer_key).expect("consumer failure");
    assert_eq!(waiting.origin_drv_key, dependency_key);
}

#[tokio::test]
async fn streaming_chain_with_shared_deps() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (shared, _) = build_and_register("shared", &[], &mut kp);
    let (top_a, _) = build_and_register("top-a", &[(shared.clone(), "out")], &mut kp);
    let (top_b, _) = build_and_register("top-b", &[(shared.clone(), "out")], &mut kp);

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);
    tx.send(EvalMessage {
        label: "top-a".into(),
        drv_path: top_a.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();
    tx.send(EvalMessage {
        label: "top-b".into(),
        drv_path: top_b.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx);

    let mut w = Worker::new(2);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    assert_eq!(result.outcomes.len(), 2);

    let recorded = calls.lock().unwrap();
    // shared + top-a + top-b = 3 builds (shared built once).
    assert_eq!(recorded.len(), 3);
    let shared_builds = recorded.iter().filter(|a| a.iter().any(|s| s.contains("shared"))).count();
    assert_eq!(shared_builds, 1);
}

#[tokio::test]
async fn streaming_empty_channel_returns_empty() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, _) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (_tx, mut rx) = mpsc::channel::<EvalMessage>(16);
    drop(_tx); // Immediately close.

    let mut w = Worker::new(1);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    assert!(result.outcomes.is_empty());
    assert!(result.failed.is_empty());
}

#[tokio::test]
async fn streaming_builds_start_before_channel_closes() {
    // Verify that builds begin while eval is still sending.
    // We send one root, let it build, then send another.
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (a, _) = build_and_register("first", &[], &mut kp);
    let (b, _) = build_and_register("second", &[], &mut kp);

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);

    // Send first root only.
    tx.send(EvalMessage {
        label: "first".into(),
        drv_path: a.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();

    // Spawn a task that sends second root after a short delay
    // (simulating slow eval).
    let tx2 = tx.clone();
    let b2 = b.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tx2.send(EvalMessage {
            label: "second".into(),
            drv_path: b2,
            new_entries: vec![],
        })
        .await
        .unwrap();
        // Drop tx2 but tx is still alive — don't close channel yet.
    });

    // Drop the original sender after a bit more delay.
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(tx);
    });

    let mut w = Worker::new(2);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    assert_eq!(result.outcomes.len(), 2);

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
}

// ── Entries-in-message tests ─────────────────────────────
// These verify the eval/build streaming overlap: registry
// entries arrive WITH the EvalMessage and are inserted by
// accept_eval_message before want() is called.

#[tokio::test]
async fn streaming_entries_populate_registry_on_arrival() {
    // Registry starts EMPTY. Entries arrive via EvalMessage.
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    // Build the derivation entries outside the registry.
    let mut scratch_kp = DerivationRegistry::default();
    let (sp, drv) = build_and_register("via-msg", &[], &mut scratch_kp);
    let hdm = scratch_kp.get_hdm_by_drv_path(&sp.to_absolute_path()).unwrap();

    // Empty registry — the Worker has no knowledge of "via-msg" yet.
    let mut kp = DerivationRegistry::default();

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);
    tx.send(EvalMessage {
        label: "via-msg".into(),
        drv_path: sp.clone(),
        new_entries: vec![(sp.clone(), hdm, drv, false, vec![], None)],
    })
    .await
    .unwrap();
    drop(tx);

    let mut w = Worker::new(1);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    // Registry was populated by the message.
    assert!(!kp.is_empty(), "registry should have entries from message");
    assert_eq!(result.outcomes.len(), 1);
    assert!(result.failed.is_empty());

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
}

#[tokio::test]
async fn streaming_entries_with_deps_arrive_incrementally() {
    // Two roots with a shared dep. First message carries
    // [shared, root_a]; second carries [root_b] (shared already
    // in registry from first message).
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    // Build derivation entries in a scratch registry.
    let mut scratch = DerivationRegistry::default();
    let (shared_sp, shared_drv) = build_and_register("shared", &[], &mut scratch);
    let (a_sp, a_drv) = build_and_register("root-a", &[(shared_sp.clone(), "out")], &mut scratch);
    let (b_sp, b_drv) = build_and_register("root-b", &[(shared_sp.clone(), "out")], &mut scratch);

    let shared_hdm = scratch.get_hdm_by_drv_path(&shared_sp.to_absolute_path()).unwrap();
    let a_hdm = scratch.get_hdm_by_drv_path(&a_sp.to_absolute_path()).unwrap();
    let b_hdm = scratch.get_hdm_by_drv_path(&b_sp.to_absolute_path()).unwrap();

    let mut kp = DerivationRegistry::default();

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);
    // First root brings shared + root-a.
    tx.send(EvalMessage {
        label: "root-a".into(),
        drv_path: a_sp.clone(),
        new_entries: vec![
            (shared_sp.clone(), shared_hdm, shared_drv, false, vec![], None),
            (a_sp.clone(), a_hdm, a_drv, false, vec![], None),
        ],
    })
    .await
    .unwrap();
    // Second root only brings root-b (shared already known).
    tx.send(EvalMessage {
        label: "root-b".into(),
        drv_path: b_sp.clone(),
        new_entries: vec![(b_sp.clone(), b_hdm, b_drv, false, vec![], None)],
    })
    .await
    .unwrap();
    drop(tx);

    let mut w = Worker::new(2);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    assert_eq!(result.outcomes.len(), 2);
    assert!(result.failed.is_empty());

    // shared + root-a + root-b = 3 builds, shared only once.
    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    let shared_builds = recorded.iter().filter(|a| a.iter().any(|s| s.contains("shared"))).count();
    assert_eq!(shared_builds, 1);
}

// ── Native dynamic plan scanning tests ─────────────────

#[tokio::test]
async fn native_v2_custom_store_prefix_admits_declared_producer_output() {
    let store_dir = "/mantle/store";
    let bs = MemoryBlobService::default();
    let (mut builder, ds, _, _) = source_slice_test_builder_with_store_dir(&bs, store_dir);
    let source_root = source_slice_tree(&bs, &ds, b"outside").await;
    let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let digest = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
    let plan = String::from_utf8(v2_plan_for_source_slices(&digest, "packages/b", &digest))
        .unwrap()
        .replace("/nix/store/", "/mantle/store/");
    let mut known_paths = DerivationRegistry::new(store_dir);
    let (producer, outcome) =
        source_slice_plan_outcome(&bs, plan.as_bytes(), source_root, "prefixed-producer", &mut known_paths).await;
    let worker = Worker::new(1);
    let scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            store_dir,
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let mut accepted = scan.accepted.into_iter().next().expect("valid v2 plan");
    let mut prepared = None;
    let rejection = worker
        .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut prepared)
        .await
        .unwrap();
    assert!(rejection.is_none(), "{rejection:?}");
    assert!(
        accepted
            .source_slices
            .iter()
            .all(|slice| slice.disposition == "admitted" && slice.admitted_store_path.is_some())
    );
    assert!(prepared.is_some());
}

#[tokio::test]
async fn native_v2_slice_publication_survives_two_producer_reruns() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, _) = source_slice_test_builder(&bs);
    let mut previous: Option<(Node, StorePath<String>, StorePath<String>)> = None;
    for (run, outside) in [b"first outside".as_slice(), b"second outside".as_slice()].into_iter().enumerate() {
        let source_root = source_slice_tree(&bs, &ds, outside).await;
        let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
        let nar_blake3 = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
        let plan = v2_plan_for_source_slices(&nar_blake3, "packages/b", &nar_blake3);
        let mut known_paths = DerivationRegistry::default();
        let (producer, outcome) = source_slice_plan_outcome(
            &bs,
            &plan,
            source_root.clone(),
            &format!("source-producer-{run}"),
            &mut known_paths,
        )
        .await;
        let mut worker = Worker::new(1);
        let scan = worker
            .scan_native_dynamic_plans(
                &producer.to_absolute_path(),
                &outcome,
                &builder,
                known_paths.store_dir(),
                &BTreeSet::from(["plan".to_string()]),
            )
            .await
            .unwrap();
        let mut accepted = scan.accepted.into_iter().next().expect("valid v2 plan");
        let mut staged = None;
        assert!(
            worker
                .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut staged)
                .await
                .unwrap()
                .is_none()
        );
        let rows = &accepted.source_slices;
        assert_eq!(rows.iter().map(|row| row.source_id.as_str()).collect::<Vec<_>>(), ["src.main", "src.other"]);
        assert!(rows.iter().all(
            |row| row.disposition == "admitted" && row.observed_nar_blake3.as_deref() == Some(nar_blake3.as_str())
        ));
        let source_path = rows[0].admitted_store_path.clone().unwrap();
        assert_eq!(rows[1].admitted_store_path.as_ref(), Some(&source_path));
        let signed = pis.get(*source_path.digest()).await.unwrap().expect("signed source PathInfo committed");
        assert_eq!(signed.store_path, source_path);
        assert_eq!(signed.ca, Some(CAHash::Nar(NixHash::Sha256(observed.nar_sha256()))));
        assert!(
            crate::signing::verify_pathinfo_signatures_with_store_dir(&signed, &test_trusted_keys(), "/nix/store",)
                .is_trusted()
        );
        let dependency = staged.as_ref().expect("V2 registration was staged").registered.unit_drv_paths
            [&UnitId::new("unit.dep".to_string()).unwrap()]
            .clone();
        worker.register_accepted_native_dynamic_plan(accepted, staged, &mut known_paths).unwrap();
        let dependency_entry = known_paths.get_by_drv_path(&dependency.to_absolute_path()).unwrap();
        assert!(dependency_entry.derivation.input_sources.contains(&source_path));
        let source_absolute = source_path.to_absolute_path();
        assert!(dependency_entry.derivation.arguments.iter().any(|arg| arg.contains(&source_absolute)));
        if let Some((prior_root, prior_source, prior_unit)) = &previous {
            assert_ne!(source_root, *prior_root, "outside bytes must change producer output");
            assert_eq!(&source_path, prior_source, "slice path must not depend on producer output");
            assert_eq!(&dependency, prior_unit, "unit identity must depend only on its slice and unchanged inputs");
        }
        previous = Some((source_root, source_path, dependency));
        let result = worker.run(&mut builder, &mut known_paths).await.unwrap();
        assert!(result.failed.is_empty());
    }
}

#[tokio::test]
async fn native_v2_late_unit_failure_keeps_slices_unpublished() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, _) = source_slice_test_builder(&bs);
    let source_root = source_slice_tree(&bs, &ds, b"outside").await;
    let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let nar_blake3 = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
    let ca = CAHash::Nar(NixHash::Sha256(observed.nar_sha256()));
    let expected_path: StorePath<String> = nix_compat::store_path::build_ca_path_with_store_dir(
        "unchanged-package",
        &ca,
        Vec::<&str>::new(),
        false,
        "/nix/store",
    )
    .unwrap();
    let mut plan: serde_json::Value =
        serde_json::from_slice(&v2_plan_for_source_slices(&nar_blake3, "packages/b", &nar_blake3)).unwrap();
    plan["units"][1]["derivation"]["name"] = serde_json::json!("x".repeat(220));
    let plan = serde_json::to_vec(&plan).unwrap();
    let mut known_paths = DerivationRegistry::default();
    let (producer, outcome) =
        source_slice_plan_outcome(&bs, &plan, source_root, "late-unit-producer", &mut known_paths).await;
    let mut worker = Worker::new(1);
    worker.want(&producer, &known_paths, true).unwrap();
    let registry_before = known_paths.len();
    let goals_before = worker.registry.len();
    let ready_before = worker.ready_goals.clone();
    let epoch_before = worker.scheduling_epoch;

    let mut scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            known_paths.store_dir(),
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let accepted = std::mem::take(&mut scan.accepted);
    for mut plan in accepted {
        let mut staged = None;
        if let Some(rejection) = worker
            .admit_v2_source_slices(&mut plan, &outcome, &known_paths, &mut builder, &mut staged)
            .await
            .unwrap()
        {
            scan.rejected.push(rejection);
        } else {
            scan.accepted.push(plan);
        }
    }
    let reports = native_plan_reports_from_scan(&scan);
    assert!(scan.accepted.is_empty(), "late unit must reject before registration");
    assert!(
        pis.get(*expected_path.digest()).await.unwrap().is_none(),
        "late unit published signed slice PathInfo"
    );
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].scheduler_action, "rejected");
    assert!(reports[0].rejection_reason.as_deref().unwrap_or("").starts_with("invalid-plan:"));
    assert_eq!(reports[0].source_slices.len(), 2);
    assert!(reports[0].source_slices.iter().all(|row| row.admitted_store_path.is_none()));
    assert_eq!(known_paths.len(), registry_before, "no earlier dependency may be registered");
    assert_eq!(worker.registry.len(), goals_before);
    assert_eq!(worker.ready_goals, ready_before);
    assert_eq!(worker.scheduling_epoch, epoch_before);
    assert!(worker.priority_decisions.is_empty());
}

#[tokio::test]
async fn native_v2_goal_capacity_rejects_before_slice_publication() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, _) = source_slice_test_builder(&bs);
    let source_root = source_slice_tree(&bs, &ds, b"outside").await;
    let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let digest = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
    let expected_path: StorePath<String> = build_ca_path_with_store_dir(
        "unchanged-package",
        &CAHash::Nar(NixHash::Sha256(observed.nar_sha256())),
        Vec::<&str>::new(),
        false,
        "/nix/store",
    )
    .unwrap();
    let mut known_paths = DerivationRegistry::default();
    let (producer, outcome) = source_slice_plan_outcome(
        &bs,
        &v2_plan_for_source_slices(&digest, "packages/b", &digest),
        source_root,
        "v2-goal-capacity-producer",
        &mut known_paths,
    )
    .await;
    let mut worker = Worker::new(1);
    worker.want(&producer, &known_paths, true).unwrap();
    let existing_derivation = known_paths.get_by_drv_path(&producer.to_absolute_path()).unwrap().derivation.clone();
    for index in 0..(MAX_GOALS - worker.registry.len()) {
        let path = fake_sp(&format!("capacity-{index:05}.drv"));
        worker
            .registry
            .insert(path.to_absolute_path(), Goal::new(path, existing_derivation.clone()))
            .unwrap();
    }
    assert_eq!(worker.registry.len(), MAX_GOALS);
    let registry_before = known_paths.len();
    let ready_before = worker.ready_goals.clone();
    let epoch_before = worker.scheduling_epoch;
    let scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            known_paths.store_dir(),
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let mut accepted = scan.accepted.into_iter().next().expect("valid V2 plan before goal admission");
    let rejection = worker
        .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut None)
        .await
        .unwrap()
        .expect("new V2 root must reject when goal registry is full");
    let report = native_plan_report_from_rejection(&rejection);
    assert_eq!(rejection.kind, NativeDynamicPlanRejectionKind::InvalidPlan);
    assert!(rejection.detail.contains("goal registry at capacity"));
    assert!(
        pis.get(*expected_path.digest()).await.unwrap().is_none(),
        "full goal registry published signed slice PathInfo"
    );
    assert_eq!(report.scheduler_action, "rejected");
    assert!(report.rejection_reason.as_deref().unwrap().starts_with("invalid-plan:"));
    assert_eq!(report.source_slices.len(), 2);
    assert!(report.source_slices.iter().all(|row| row.admitted_store_path.is_none()));
    assert_eq!(known_paths.len(), registry_before, "V2 units must not register before goal admission");
    assert_eq!(worker.registry.len(), MAX_GOALS);
    assert_eq!(worker.registry.get(&producer.to_absolute_path()).unwrap().state, GoalState::Ready);
    assert_eq!(worker.ready_goals, ready_before);
    assert_eq!(worker.scheduling_epoch, epoch_before);
    assert!(worker.priority_decisions.is_empty());
}

#[tokio::test]
async fn native_v2_registry_collision_rejects_before_slice_publication() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, _) = source_slice_test_builder(&bs);
    let source_root = source_slice_tree(&bs, &ds, b"outside").await;
    let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let digest = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
    let expected_path = build_ca_path_with_store_dir(
        "unchanged-package",
        &CAHash::Nar(NixHash::Sha256(observed.nar_sha256())),
        Vec::<&str>::new(),
        false,
        "/nix/store",
    )
    .unwrap();
    let mut known_paths = DerivationRegistry::default();
    let (producer, outcome) = source_slice_plan_outcome(
        &bs,
        &v2_plan_for_source_slices(&digest, "packages/b", &digest),
        source_root,
        "v2-registry-collision-producer",
        &mut known_paths,
    )
    .await;
    let mut worker = Worker::new(1);
    worker.want(&producer, &known_paths, true).unwrap();
    let scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            known_paths.store_dir(),
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let mut accepted = scan.accepted.into_iter().next().expect("valid V2 plan before registry preflight");
    let projected = [("src.main", "packages/a"), ("src.other", "packages/b")]
        .into_iter()
        .map(|(id, subpath)| NativeDynamicSourceSliceReport {
            source_id: id.to_string(),
            producer_output: "sources".to_string(),
            subpath: subpath.to_string(),
            declared_nar_blake3: digest.clone(),
            observed_nar_blake3: Some(digest.clone()),
            admitted_store_path: Some(expected_path.clone()),
            disposition: "not-admitted".to_string(),
        })
        .collect::<Vec<_>>();
    let staged = prepare_v2_registration(&accepted, &projected, &known_paths, &worker).unwrap();
    let colliding_unit = staged.staged.values().next().expect("at least one prospective unit");
    let colliding_path = colliding_unit.ready.drv_path().to_absolute_path();
    let colliding_hdm = [0x5a; 32];
    assert_ne!(colliding_unit.ready.hash_derivation_modulo(), colliding_hdm);
    known_paths.insert_with_dynamic_plan_outputs(
        colliding_unit.ready.drv_path().clone(),
        colliding_hdm,
        colliding_unit.ready.derivation().clone(),
        colliding_unit.ready.content_addressed(),
        colliding_unit.dynamic_plan_outputs.clone(),
        None,
    );
    let registry_before = known_paths.len();
    let goals_before = worker.registry.len();
    let ready_before = worker.ready_goals.clone();
    let epoch_before = worker.scheduling_epoch;

    let rejection = worker
        .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut None)
        .await
        .unwrap()
        .expect("conflicting V2 derivation must reject before publication");
    let report = native_plan_report_from_rejection(&rejection);
    assert_eq!(rejection.kind, NativeDynamicPlanRejectionKind::InvalidPlan);
    assert!(pis.get(*expected_path.digest()).await.unwrap().is_none());
    assert_eq!(known_paths.len(), registry_before);
    assert_eq!(known_paths.get_hdm_by_drv_path(&colliding_path), Some(colliding_hdm));
    assert_eq!(worker.registry.len(), goals_before);
    assert_eq!(worker.ready_goals, ready_before);
    assert_eq!(worker.scheduling_epoch, epoch_before);
    assert!(worker.priority_decisions.is_empty());
    assert_eq!(report.scheduler_action, "rejected");
    assert_eq!(report.source_slices.len(), 2);
    assert!(report.source_slices.iter().all(|row| row.admitted_store_path.is_none()));
}

#[tokio::test]
async fn native_v2_registry_capacity_rejects_before_slice_publication() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, _) = source_slice_test_builder(&bs);
    let source_root = source_slice_tree(&bs, &ds, b"outside").await;
    let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let digest = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
    let expected_path: StorePath<String> = build_ca_path_with_store_dir(
        "unchanged-package",
        &CAHash::Nar(NixHash::Sha256(observed.nar_sha256())),
        Vec::<&str>::new(),
        false,
        "/nix/store",
    )
    .unwrap();
    let mut known_paths = DerivationRegistry::default();
    let (producer, outcome) = source_slice_plan_outcome(
        &bs,
        &v2_plan_for_source_slices(&digest, "packages/b", &digest),
        source_root,
        "v2-registry-capacity-producer",
        &mut known_paths,
    )
    .await;
    let mut worker = Worker::new(1);
    worker.want(&producer, &known_paths, true).unwrap();
    let template = known_paths.get_by_drv_path(&producer.to_absolute_path()).unwrap().derivation.clone();
    for index in 0..(MAX_ENTRIES as usize - 1 - known_paths.len() as usize) {
        known_paths.insert_with_dynamic_plan_outputs(
            fake_sp(&format!("registry-capacity-{index:05}.drv")),
            [index as u8; 32],
            template.clone(),
            false,
            Vec::new(),
            None,
        );
    }
    assert_eq!(known_paths.len(), MAX_ENTRIES - 1);
    let registry_before = known_paths.len();
    let goals_before = worker.registry.len();
    let ready_before = worker.ready_goals.clone();
    let epoch_before = worker.scheduling_epoch;
    let scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            known_paths.store_dir(),
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let mut accepted = scan.accepted.into_iter().next().expect("valid V2 plan before registry capacity");
    let rejection = worker
        .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut None)
        .await
        .unwrap()
        .expect("two new V2 units cannot fit one remaining registry slot");
    let report = native_plan_report_from_rejection(&rejection);
    assert_eq!(rejection.kind, NativeDynamicPlanRejectionKind::InvalidPlan);
    assert!(rejection.detail.contains("dynamic registry exceeds MAX_ENTRIES"));
    assert!(pis.get(*expected_path.digest()).await.unwrap().is_none());
    assert_eq!(known_paths.len(), registry_before);
    assert_eq!(worker.registry.len(), goals_before);
    assert_eq!(worker.registry.get(&producer.to_absolute_path()).unwrap().state, GoalState::Ready);
    assert_eq!(worker.ready_goals, ready_before);
    assert_eq!(worker.scheduling_epoch, epoch_before);
    assert!(worker.priority_decisions.is_empty());
    assert_eq!(report.scheduler_action, "rejected");
    assert_eq!(report.source_slices.len(), 2);
    assert!(report.source_slices.iter().all(|row| row.admitted_store_path.is_none()));
}

#[tokio::test]
async fn native_v2_atomic_pathinfo_batch_rejection_keeps_both_slices_unpublished() {
    let bs = MemoryBlobService::default();
    let ds: Arc<dyn DirectoryService> = Arc::new(tmp_ds());
    let persisted: Arc<dyn PathInfoService> = Arc::new(
        RedbPathInfoService::new_temporary(
            "dynamic-source-slices-injected-batch-failure".to_string(),
            RedbPathInfoServiceConfig::default(),
        )
        .unwrap(),
    );
    let attempted_batches = Arc::new(AtomicUsize::new(0));
    let (observed_batches_tx, mut observed_batches_rx) = mpsc::unbounded_channel();
    let injecting: Arc<dyn PathInfoService> = Arc::new(RejectingSourceBatchPathInfo {
        inner: persisted.clone(),
        attempted_batches: attempted_batches.clone(),
        observed_batches: observed_batches_tx,
    });
    let (mock, _) = MockBuildService::new(bs.clone());
    let mut builder = Builder::with_state_dir(
        Arc::new(bs.clone()),
        ds.clone(),
        mock,
        injecting,
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let first_leaf = put_test_blob(&bs, b"first distinct slice").await;
    let second_leaf = put_test_blob(&bs, b"second distinct slice").await;
    let first = stored_test_directory(&ds, [("file.txt".try_into().unwrap(), first_leaf)]).await;
    let second = stored_test_directory(&ds, [("file.txt".try_into().unwrap(), second_leaf)]).await;
    let packages =
        stored_test_directory(&ds, [("a".try_into().unwrap(), first), ("b".try_into().unwrap(), second)]).await;
    let source_root = stored_test_directory(&ds, [("packages".try_into().unwrap(), packages)]).await;
    let observed_first = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let observed_second = builder.observe_source_slice(&source_root, "packages/b").await.unwrap();
    let first_digest = data_encoding::HEXLOWER.encode(&observed_first.nar_blake3());
    let second_digest = data_encoding::HEXLOWER.encode(&observed_second.nar_blake3());
    assert_ne!(first_digest, second_digest);
    let expected_paths: [StorePath<String>; 2] = [
        ("unchanged-package", observed_first.nar_sha256()),
        ("other-package", observed_second.nar_sha256()),
    ]
    .map(|(name, nar_sha256)| {
        build_ca_path_with_store_dir(
            name,
            &CAHash::Nar(NixHash::Sha256(nar_sha256)),
            Vec::<&str>::new(),
            false,
            "/nix/store",
        )
        .unwrap()
    });
    assert_ne!(expected_paths[0], expected_paths[1]);
    let mut plan: serde_json::Value =
        serde_json::from_slice(&v2_plan_for_source_slices(&first_digest, "packages/b", &second_digest)).unwrap();
    plan["sources"][1]["store_name"] = serde_json::json!("other-package");
    let mut known_paths = DerivationRegistry::default();
    let (producer, outcome) = source_slice_plan_outcome(
        &bs,
        &serde_json::to_vec(&plan).unwrap(),
        source_root,
        "v2-batch-failure-producer",
        &mut known_paths,
    )
    .await;
    let mut worker = Worker::new(1);
    worker.want(&producer, &known_paths, true).unwrap();
    let registry_before = known_paths.len();
    let goals_before = worker.registry.len();
    let ready_before = worker.ready_goals.clone();
    let epoch_before = worker.scheduling_epoch;
    let scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            known_paths.store_dir(),
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let mut accepted = scan.accepted.into_iter().next().expect("valid V2 plan before batch publication");
    let rejection = worker
        .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut None)
        .await
        .unwrap()
        .expect("injected atomic PathInfo batch failure must reject the whole plan");
    let report = native_plan_report_from_rejection(&rejection);
    assert_eq!(attempted_batches.load(Ordering::SeqCst), 1, "failure must reach the batch boundary");
    assert_eq!(
        observed_batches_rx.try_recv().unwrap(),
        expected_paths.iter().map(|path| *path.digest()).collect::<Vec<_>>()
    );
    assert!(observed_batches_rx.try_recv().is_err(), "only one atomic batch may be attempted");
    assert_eq!(rejection.kind, NativeDynamicPlanRejectionKind::SlicePublication);
    assert!(rejection.detail.contains("verified-source-batch-publication-rejected"));
    for path in &expected_paths {
        assert!(persisted.get(*path.digest()).await.unwrap().is_none(), "{path} was partially published");
    }
    assert_eq!(known_paths.len(), registry_before);
    assert_eq!(worker.registry.len(), goals_before);
    assert_eq!(worker.registry.get(&producer.to_absolute_path()).unwrap().state, GoalState::Ready);
    assert_eq!(worker.ready_goals, ready_before);
    assert_eq!(worker.scheduling_epoch, epoch_before);
    assert!(worker.priority_decisions.is_empty());
    assert_eq!(report.scheduler_action, "rejected");
    assert_eq!(report.source_slices.len(), 2);
    assert!(report.source_slices.iter().all(|row| row.admitted_store_path.is_none()));
}

#[tokio::test]
async fn native_v2_slice_failure_leaves_store_registry_goals_scheduler_and_report_unadmitted() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, _) = source_slice_test_builder(&bs);
    let source_root = source_slice_tree(&bs, &ds, b"outside").await;
    let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let actual_digest = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
    let ca = CAHash::Nar(NixHash::Sha256(observed.nar_sha256()));
    let expected_path: StorePath<String> = nix_compat::store_path::build_ca_path_with_store_dir(
        "unchanged-package",
        &ca,
        Vec::<&str>::new(),
        false,
        "/nix/store",
    )
    .unwrap();
    for (second_subpath, second_digest, reason, producer_output) in [
        ("packages/b", "0".repeat(64), "slice-digest-mismatch", "sources"),
        ("packages/missing", actual_digest.clone(), "slice-absent", "sources"),
        ("packages/link", actual_digest.clone(), "slice-symlink-traversal", "sources"),
        ("packages/link/file.txt", actual_digest.clone(), "slice-symlink-traversal", "sources"),
        ("packages/a", actual_digest.clone(), "slice-output-undeclared", "plan"),
        ("packages/a", actual_digest.clone(), "slice-output-undeclared", "rogue"),
    ] {
        let mut plan: serde_json::Value =
            serde_json::from_slice(&v2_plan_for_source_slices(&actual_digest, second_subpath, &second_digest)).unwrap();
        plan["sources"][1]["producer_output"] = serde_json::json!(producer_output);
        let plan = serde_json::to_vec(&plan).unwrap();
        let mut known_paths = DerivationRegistry::default();
        let (producer, mut outcome) =
            source_slice_plan_outcome(&bs, &plan, source_root.clone(), "source-rejection-producer", &mut known_paths)
                .await;
        if producer_output == "rogue" {
            outcome
                .outputs
                .insert("rogue".to_string(), test_path_info("undeclared-rogue-sources", source_root.clone()));
        }
        let mut worker = Worker::new(1);
        worker.want(&producer, &known_paths, true).unwrap();
        let registry_before = known_paths.len();
        let goal_before = worker.registry.len();
        let ready_before = worker.ready_goals.clone();
        let epoch_before = worker.scheduling_epoch;
        let scan = worker
            .scan_native_dynamic_plans(
                &producer.to_absolute_path(),
                &outcome,
                &builder,
                known_paths.store_dir(),
                &BTreeSet::from(["plan".to_string()]),
            )
            .await
            .unwrap();
        let mut accepted = scan.accepted.into_iter().next().expect("valid v2 plan before content admission");
        let rejected = worker
            .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut None)
            .await
            .unwrap()
            .expect("source mismatch must reject the whole plan");
        let rows = native_plan_reports_from_scan(&NativeDynamicPlanScan {
            accepted: Vec::new(),
            rejected: vec![rejected],
        });
        assert_eq!(rows[0].scheduler_action, "rejected");
        assert!(rows[0].rejection_reason.as_deref().unwrap().starts_with(reason));
        assert_eq!(rows[0].source_slices.iter().map(|row| row.source_id.as_str()).collect::<Vec<_>>(), [
            "src.main",
            "src.other"
        ]);
        assert!(rows[0].source_slices.iter().all(|row| row.admitted_store_path.is_none()));
        assert_eq!(rows[0].source_slices[1].subpath, second_subpath);
        assert_eq!(rows[0].source_slices[1].disposition, reason);
        assert_eq!(rows[0].source_slices[1].producer_output, producer_output);
        assert!(
            pis.get(*expected_path.digest()).await.unwrap().is_none(),
            "failed batch must publish no first slice"
        );
        assert_eq!(known_paths.len(), registry_before);
        assert_eq!(worker.registry.len(), goal_before);
        assert_eq!(worker.ready_goals, ready_before);
        assert_eq!(worker.scheduling_epoch, epoch_before);
        assert!(worker.priority_decisions.is_empty());
    }
}

#[tokio::test]
async fn native_v2_slice_aggregate_byte_limit_preserves_scheduler_and_publication() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, _) = source_slice_test_builder(&bs);
    let payload = vec![b'x'; 4 * 1024 * 1024];
    let large_file = put_test_blob(&bs, &payload).await;
    let source_root = stored_test_directory(&ds, [("large".try_into().unwrap(), large_file)]).await;
    let observation = builder.observe_source_slice(&source_root, "large").await.unwrap();
    assert!(observation.nar_size() > payload.len() as u64, "NAR headers push 256 slices over 1 GiB");
    let digest = data_encoding::HEXLOWER.encode(&observation.nar_blake3());
    let mut plan: serde_json::Value = serde_json::from_slice(&valid_native_plan_bytes()).unwrap();
    plan["schema"] = serde_json::json!("mantle-plan-v2");
    plan["sources"] = (0..crate::dynamic_plan::MAX_PLAN_SLICES)
        .map(|index| {
            serde_json::json!({
                "id": format!("src.{index:03}"),
                "producer_output": "sources",
                "subpath": "large",
                "store_name": "large-package",
                "nar_blake3": digest,
            })
        })
        .collect::<Vec<_>>()
        .into();
    let mut known_paths = DerivationRegistry::default();
    let (producer, outcome) = source_slice_plan_outcome(
        &bs,
        &serde_json::to_vec(&plan).unwrap(),
        source_root,
        "source-limit-producer",
        &mut known_paths,
    )
    .await;
    let mut worker = Worker::new(1);
    worker.want(&producer, &known_paths, true).unwrap();
    let registry_before = known_paths.len();
    let ready_before = worker.ready_goals.clone();
    let scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            known_paths.store_dir(),
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let mut accepted = scan.accepted.into_iter().next().expect("bounded v2 plan");
    let rejected = worker
        .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut None)
        .await
        .unwrap()
        .expect("aggregate NAR byte limit must reject");
    assert_eq!(rejected.kind, NativeDynamicPlanRejectionKind::SliceLimit);
    let report = native_plan_report_from_rejection(&rejected);
    assert_eq!(report.source_slices.len(), crate::dynamic_plan::MAX_PLAN_SLICES as usize);
    assert!(report.source_slices.iter().all(|row| row.admitted_store_path.is_none()));
    assert_eq!(report.source_slices.last().unwrap().disposition, "slice-limit");
    let ca = CAHash::Nar(NixHash::Sha256(observation.nar_sha256()));
    let expected_path: StorePath<String> = nix_compat::store_path::build_ca_path_with_store_dir(
        "large-package",
        &ca,
        Vec::<&str>::new(),
        false,
        "/nix/store",
    )
    .unwrap();
    assert!(pis.get(*expected_path.digest()).await.unwrap().is_none());
    assert_eq!(known_paths.len(), registry_before);
    assert_eq!(worker.registry.len(), 1);
    assert_eq!(worker.ready_goals, ready_before);
    assert_eq!(worker.scheduling_epoch, 0);
    assert!(worker.priority_decisions.is_empty());
}

#[tokio::test]
async fn native_dynamic_plan_declared_output_is_accepted() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let plan_node = put_test_blob(&bs, &valid_native_plan_bytes()).await;

    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register_multi("native-producer", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer_sp, "plan");

    let mut outputs = BTreeMap::new();
    outputs.insert("plan".to_string(), test_path_info("native-plan", plan_node));
    let outcome = BuildOutcome {
        drv_path: producer_sp.clone(),
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };

    let worker = Worker::new(1);
    let declared = worker.declared_native_dynamic_outputs(&outcome, &kp);
    let scan = worker
        .scan_native_dynamic_plans(&producer_sp.to_absolute_path(), &outcome, &builder, kp.store_dir(), &declared)
        .await
        .unwrap();

    assert_eq!(declared, BTreeSet::from(["plan".to_string()]));
    assert_eq!(scan.accepted.len(), 1);
    assert!(scan.rejected.is_empty());
    assert_eq!(scan.accepted[0].output_name, "plan");
    assert_eq!(scan.accepted[0].accepted_unit_ids, vec!["unit.main".to_string()]);
    assert_eq!(scan.accepted[0].canonical_plan_digest.len(), crate::dynamic_plan::BLAKE3_HEX_BYTES);
}

#[tokio::test]

async fn native_v2_staged_ca_multioutput_uses_realized_dev_output() {
    let bs = MemoryBlobService::default();
    let (mut builder, ds, pis, calls) = source_slice_test_builder(&bs);
    let source_root = source_slice_tree(&bs, &ds, b"outside").await;
    let observed = builder.observe_source_slice(&source_root, "packages/a").await.unwrap();
    let digest = data_encoding::HEXLOWER.encode(&observed.nar_blake3());
    let mut plan: serde_json::Value =
        serde_json::from_slice(&v2_plan_for_source_slices(&digest, "packages/b", &digest)).unwrap();
    plan["units"][0]["derivation"]["outputs"] = serde_json::json!(["out", "dev"]);
    plan["units"][0]["requested_outputs"] = serde_json::json!(["out", "dev"]);
    plan["units"][0]["derivation"]["addressing_mode"] = serde_json::json!("content-addressed");
    plan["units"][1]["derivation"]["inputs"] =
        serde_json::json!([{ "kind": "unit_output", "unit": "unit.dep", "output": "dev" }]);
    plan["units"][1]["derivation"]["args"] = serde_json::json!(["--dependency={{mantle-unit-output:unit.dep:dev}}"]);
    plan["units"][1]["derivation"]["env"] = serde_json::json!({ "DEPENDENCY": "{{mantle-unit-output:unit.dep:dev}}" });
    let mut known_paths = DerivationRegistry::default();
    let (producer, outcome) = source_slice_plan_outcome(
        &bs,
        &serde_json::to_vec(&plan).unwrap(),
        source_root,
        "v2-ca-multioutput-producer",
        &mut known_paths,
    )
    .await;
    let mut worker = Worker::new(1);
    let scan = worker
        .scan_native_dynamic_plans(
            &producer.to_absolute_path(),
            &outcome,
            &builder,
            known_paths.store_dir(),
            &BTreeSet::from(["plan".to_string()]),
        )
        .await
        .unwrap();
    let mut accepted = scan.accepted.into_iter().next().expect("valid V2 CA multi-output plan");
    let mut staged = None;
    assert!(
        worker
            .admit_v2_source_slices(&mut accepted, &outcome, &known_paths, &mut builder, &mut staged)
            .await
            .unwrap()
            .is_none()
    );
    let slice_path = accepted.source_slices[0].admitted_store_path.clone().expect("slice published");
    let dependency = staged.as_ref().expect("V2 units staged").registered.unit_drv_paths
        [&UnitId::new("unit.dep".to_string()).unwrap()]
        .clone();
    worker.register_accepted_native_dynamic_plan(accepted, staged, &mut known_paths).unwrap();
    let result = worker.run(&mut builder, &mut known_paths).await.unwrap();
    assert!(result.failed.is_empty(), "CA multi-output dependent failed: {:?}", result.failed);
    assert_eq!(result.all_outcomes.len(), 2, "both staged units must actually build");
    let parent = result.all_outcomes.iter().find(|outcome| outcome.drv_path == dependency).unwrap();
    let dev = parent.outputs["dev"].store_path.to_absolute_path();
    let out = parent.outputs["out"].store_path.to_absolute_path();
    assert_ne!(dev, out, "different CA outputs must retain distinct realized store identities");
    assert!(pis.get(*slice_path.digest()).await.unwrap().is_some(), "accepted V2 slice must be signed");
    let wanted_arg = format!("--dependency={dev}");
    let wrong_arg = format!("--dependency={out}");
    let recorded = calls.lock().unwrap();
    assert!(
        recorded.iter().any(|args| args.contains(&wanted_arg)),
        "dependent must dispatch with its CA parent's realized dev output: {recorded:?}"
    );
    assert!(
        !recorded.iter().any(|args| args.contains(&wrong_arg)),
        "dependent must not substitute the wrong CA output: {recorded:?}"
    );
}

#[tokio::test]

async fn native_dynamic_plan_undeclared_output_is_ignored() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let plan_node = put_test_blob(&bs, &valid_native_plan_bytes()).await;

    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register_multi("native-ignored", &["out", "plan"], &[], &mut kp);

    let mut outputs = BTreeMap::new();
    outputs.insert("plan".to_string(), test_path_info("ignored-plan", plan_node));
    let outcome = BuildOutcome {
        drv_path: producer_sp.clone(),
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };

    let worker = Worker::new(1);
    let declared = worker.declared_native_dynamic_outputs(&outcome, &kp);
    let scan = worker
        .scan_native_dynamic_plans(&producer_sp.to_absolute_path(), &outcome, &builder, kp.store_dir(), &declared)
        .await
        .unwrap();

    assert!(declared.is_empty());
    assert!(scan.is_empty());
}

#[tokio::test]
async fn native_dynamic_plan_declared_output_rejections_are_structured() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let bad_node = put_test_blob(&bs, b"{not-json").await;
    let large_node = Node::File {
        digest: B3Digest::from(&[0u8; 32]),
        size: MAX_DYNAMIC_PLAN_BYTES + 1,
        executable: false,
    };
    let dir_node = Node::Directory {
        digest: B3Digest::from(&[1u8; 32]),
        size: 0,
    };

    let mut kp = DerivationRegistry::default();
    let output_names = &["out", "missing", "dir", "large", "bad"];
    let (producer_sp, _) = build_and_register_multi("native-reject", output_names, &[], &mut kp);
    let producer_abs = producer_sp.to_absolute_path();
    kp.get_by_drv_path_mut(&producer_abs).unwrap().dynamic_plan_outputs = vec![
        "missing".to_string(),
        "dir".to_string(),
        "large".to_string(),
        "bad".to_string(),
    ];

    let mut outputs = BTreeMap::new();
    outputs.insert("dir".to_string(), test_path_info("dir-plan", dir_node));
    outputs.insert("large".to_string(), test_path_info("large-plan", large_node));
    outputs.insert("bad".to_string(), test_path_info("bad-plan", bad_node));
    let outcome = BuildOutcome {
        drv_path: producer_sp.clone(),
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };

    let worker = Worker::new(1);
    let declared = worker.declared_native_dynamic_outputs(&outcome, &kp);
    let scan = worker
        .scan_native_dynamic_plans(&producer_abs, &outcome, &builder, kp.store_dir(), &declared)
        .await
        .unwrap();
    let by_output: BTreeMap<String, &NativeDynamicPlanRejection> =
        scan.rejected.iter().map(|rejection| (rejection.output_name.clone(), rejection)).collect();

    assert!(scan.accepted.is_empty());
    assert_eq!(by_output.len(), 4);
    assert_eq!(by_output["missing"].kind, NativeDynamicPlanRejectionKind::MissingOutput);
    assert_eq!(by_output["dir"].kind, NativeDynamicPlanRejectionKind::NonRegularOutput);
    assert_eq!(by_output["large"].kind, NativeDynamicPlanRejectionKind::PlanTooLarge);
    assert_eq!(by_output["bad"].kind, NativeDynamicPlanRejectionKind::InvalidPlan);
    assert!(by_output["bad"].raw_artifact_digest.is_some());
    assert!(by_output["large"].raw_artifact_digest.is_none());
    assert!(by_output.values().all(|rejection| rejection.producer_key == producer_abs));
}

fn native_report_row(producer_key: &str, output_name: &str) -> NativeDynamicPlanReport {
    NativeDynamicPlanReport {
        mode: "native".to_string(),
        producer_key: producer_key.to_string(),
        output_name: output_name.to_string(),
        plan_artifact_path: None,
        raw_artifact_digest: None,
        canonical_plan_digest: None,
        accepted_unit_ids: Vec::new(),
        source_slices: Vec::new(),
        rejection_reason: None,
        scheduler_action: "registered-roots".to_string(),
    }
}

#[test]
fn native_dynamic_plan_reports_are_deterministically_sorted() {
    let result = finish_worker_result(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![
            native_report_row("/store/z.drv", "plan-b"),
            native_report_row("/store/a.drv", "plan-a"),
        ],
        Vec::new(),
        Vec::new(),
        0,
    );

    assert_eq!(result.native_dynamic_plans[0].producer_key, "/store/a.drv");
    assert_eq!(result.native_dynamic_plans[0].output_name, "plan-a");
    assert_eq!(result.native_dynamic_plans[1].producer_key, "/store/z.drv");
    assert_eq!(result.native_dynamic_plans[1].output_name, "plan-b");
}

#[tokio::test]
async fn native_dynamic_plan_valid_output_schedules_root_unit_in_same_run() {
    let bs = MemoryBlobService::default();
    let mut drv_outputs = StdHashMap::new();
    drv_outputs.insert("native-scheduler".to_string(), valid_native_plan_bytes());
    let (mock, calls) = DrvProducingMockBuildService::new(bs.clone(), drv_outputs);
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register_multi("native-scheduler", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer_sp, "plan");

    let mut worker = Worker::new(1);
    worker.want(&producer_sp, &kp, true).unwrap();
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    let recorded = calls.lock().unwrap();

    assert!(result.failed.is_empty());
    assert_eq!(result.native_dynamic_plans.len(), 1);
    assert_eq!(result.native_dynamic_plans[0].mode, "native");
    assert_eq!(result.native_dynamic_plans[0].output_name, "plan");
    assert_eq!(result.native_dynamic_plans[0].scheduler_action, "registered-roots");
    assert_eq!(result.native_dynamic_plans[0].accepted_unit_ids, vec!["unit.main".to_string()]);
    assert!(result.native_dynamic_plans[0].canonical_plan_digest.is_some());
    assert!(result.native_dynamic_plans[0].rejection_reason.is_none());
    assert_eq!(recorded.len(), 2, "producer and one dynamic root should build: {recorded:?}");
    assert!(recorded.iter().any(|args| args.iter().any(|arg| arg.contains("native-scheduler"))));
    assert!(recorded.iter().any(|args| args.iter().any(|arg| arg == "--build")));
}

// r[verify mantle.ca_input_resolution.dynamic_plan_binding]
#[tokio::test]
async fn native_plan_ca_unit_placeholder_dispatches_realized_path() {
    let mut plan: serde_json::Value = serde_json::from_slice(&native_plan_with_dep_and_unused_bytes()).unwrap();
    plan["units"].as_array_mut().unwrap().pop();
    plan["units"][1]["derivation"]["addressing_mode"] = serde_json::json!("input-addressed");
    plan["units"][1]["derivation"]["args"] = serde_json::json!(["--dependency={{mantle-unit-output:unit.dep:out}}"]);
    plan["units"][1]["derivation"]["env"] = serde_json::json!({ "DEPENDENCY": "{{mantle-unit-output:unit.dep:out}}" });
    let bs = MemoryBlobService::default();
    let (mock, calls) = DrvProducingMockBuildService::new(
        bs.clone(),
        StdHashMap::from([("native-ca-placeholder".to_string(), serde_json::to_vec(&plan).unwrap())]),
    );
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut registry = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("native-ca-placeholder", &["out", "plan"], &[], &mut registry);
    declare_native_plan_output(&mut registry, &producer, "plan");

    let mut worker = Worker::new(1);
    worker.enable_causal_trace(registry.store_dir());
    worker.want(&producer, &registry, true).unwrap();
    let result = worker.run(&mut builder, &mut registry).await.unwrap();
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.native_dynamic_plans[0].scheduler_action, "registered-roots");
    assert_eq!(result.all_outcomes.len(), 3, "producer, CA unit, and dependent must build");
    let trace = worker.take_causal_trace().unwrap().unwrap();
    let unit_root = result
        .all_outcomes
        .iter()
        .find(|outcome| {
            registry
                .get_by_drv_path(&outcome.drv_path.to_absolute_path())
                .and_then(|entry| entry.derivation.environment.get("name"))
                .is_some_and(|name| name.as_slice() == b"unit-root")
        })
        .unwrap();
    let dependent_hash = blake3::hash(unit_root.drv_path.to_absolute_path().as_bytes()).to_hex().to_string();
    let parent = result
        .all_outcomes
        .iter()
        .find(|outcome| {
            registry
                .get_by_drv_path(&outcome.drv_path.to_absolute_path())
                .and_then(|entry| entry.derivation.environment.get("name"))
                .is_some_and(|name| name.as_slice() == b"unit-dep")
        })
        .unwrap();
    let realized = parent.outputs["out"].store_path.to_absolute_path();
    let dependency_hash = blake3::hash(parent.drv_path.to_absolute_path().as_bytes()).to_hex().to_string();
    assert!(
        trace
            .records
            .iter()
            .any(|record| record.kind == mantle_causal_trace_core::ActionKind::DependencyReady
                && record.goal_blake3.as_deref() == Some(dependency_hash.as_str())
                && trace.records[usize::try_from(record.caused_by.unwrap()).unwrap()].goal_blake3.as_deref()
                    == Some(dependent_hash.as_str())),
        "native CA unit must have an observed dependency edge from its actual dependent root"
    );
    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert!(
        recorded.iter().any(|args| args.iter().any(|arg| arg == &format!("--dependency={realized}"))),
        "dependent must dispatch with the CA unit's realized path: {recorded:?}"
    );
    assert!(
        builder
            .take_action_result_reports()
            .iter()
            .any(|report| report.phase == "publication" && report.resolved_identity.is_some())
    );
}

#[tokio::test]
async fn native_dynamic_plan_rejected_output_schedules_no_units() {
    let bs = MemoryBlobService::default();
    let mut drv_outputs = StdHashMap::new();
    drv_outputs.insert("native-rejected".to_string(), b"{not-json".to_vec());
    let (mock, calls) = DrvProducingMockBuildService::new(bs.clone(), drv_outputs);
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register_multi("native-rejected", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer_sp, "plan");

    let mut worker = Worker::new(1);
    worker.want(&producer_sp, &kp, true).unwrap();
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    let recorded = calls.lock().unwrap();

    assert!(result.failed.is_empty());
    assert_eq!(result.native_dynamic_plans.len(), 1);
    assert_eq!(result.native_dynamic_plans[0].mode, "native");
    assert_eq!(result.native_dynamic_plans[0].scheduler_action, "rejected");
    assert!(result.native_dynamic_plans[0].accepted_unit_ids.is_empty());
    assert!(result.native_dynamic_plans[0].rejection_reason.as_deref().unwrap_or("").contains("invalid-plan"));
    assert_eq!(recorded.len(), 1, "rejected native plan must not schedule units: {recorded:?}");
    assert!(recorded[0].iter().any(|arg| arg.contains("native-rejected")));
}
#[tokio::test]
// r[verify mantle.dynamic_plan_output_inputs.dispatch_binding]
async fn static_consumer_waits_for_native_ca_root_and_uses_realized_output() {
    let bs = MemoryBlobService::default();
    let (mock, calls) = DrvProducingMockBuildService::new(
        bs.clone(),
        StdHashMap::from([("native-bound-plan".to_owned(), valid_native_plan_bytes())]),
    );
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("native-bound-plan", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, placeholder) = register_bound_consumer(&mut kp, &producer);
    let mut worker = Worker::new(1);
    worker.enable_causal_trace(kp.store_dir());
    worker.want(&consumer, &kp, true).unwrap();
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    assert!(result.failed.is_empty());
    let row = &result.plan_output_bindings[0];
    assert_eq!(row.status, "bound");
    assert_eq!(row.consumer_drv_key, consumer.to_absolute_path());
    let root = row.root_drv_path.as_ref().unwrap();
    let trace = worker.take_causal_trace().unwrap().unwrap();
    let consumer_hash = blake3::hash(consumer.to_absolute_path().as_bytes()).to_hex().to_string();
    let root_hash = blake3::hash(root.to_absolute_path().as_bytes()).to_hex().to_string();
    assert!(
        trace
            .records
            .iter()
            .any(|record| record.kind == mantle_causal_trace_core::ActionKind::DependencyReady
                && record.goal_blake3.as_deref() == Some(root_hash.as_str())
                && trace.records[usize::try_from(record.caused_by.unwrap()).unwrap()].goal_blake3.as_deref()
                    == Some(consumer_hash.as_str())),
        "registered plan root must be a direct observed consumer dependency"
    );
    let actual = row.output_path.as_ref().unwrap();
    assert_eq!(
        kp.get_output_path(&root.to_absolute_path_with_prefix(kp.store_dir()), "out").as_ref(),
        Some(actual),
        "content-addressed root must resolve through the registry, not a predicted output"
    );
    let calls = calls.lock().expect("mock call log lock");
    assert_eq!(calls.len(), 3, "producer, root, then static consumer");
    assert!(calls[1].iter().any(|arg| arg == "--build"));
    assert!(calls[2].iter().any(|arg| arg == &format!("--bound={}", actual.to_absolute_path())));
    assert!(!calls[2].iter().any(|arg| arg.contains(&placeholder)));
}

#[tokio::test]
async fn rejected_native_plan_fails_static_consumer_without_dispatch() {
    let bs = MemoryBlobService::default();
    let (mock, calls) = DrvProducingMockBuildService::new(
        bs.clone(),
        StdHashMap::from([("native-invalid-plan".to_owned(), b"{bad-plan".to_vec())]),
    );
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("native-invalid-plan", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let mut worker = Worker::new(1);
    worker.enable_causal_trace(kp.store_dir());
    worker.want(&consumer, &kp, true).unwrap();
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].drv_key, consumer.to_absolute_path());
    assert_eq!(result.failed[0].error, "plan-output-plan-rejected");
    assert_eq!(result.plan_output_bindings[0].status, "rejected");
    assert_eq!(result.plan_output_bindings[0].failure_reason.as_deref(), Some("plan-output-plan-rejected"));
    let trace = worker.take_causal_trace().unwrap().unwrap();
    let consumer_hash = blake3::hash(consumer.to_absolute_path().as_bytes()).to_hex().to_string();
    assert!(trace.records.iter().any(|record| record.kind == mantle_causal_trace_core::ActionKind::Failed
        && record.goal_blake3.as_deref() == Some(consumer_hash.as_str())));
    assert!(
        !trace.records.iter().any(|record| record.kind == mantle_causal_trace_core::ActionKind::Dispatch
            && record.goal_blake3.as_deref() == Some(consumer_hash.as_str())),
        "rejected native plan must not fabricate a consumer dispatch"
    );
    assert_eq!(calls.lock().expect("mock call log lock").len(), 1, "static consumer must not run");
}

#[tokio::test]
async fn streaming_consumer_after_native_root_completed_binds_from_retained_plan() {
    let bs = MemoryBlobService::default();
    let (mock, calls) = DrvProducingMockBuildService::new(
        bs.clone(),
        StdHashMap::from([("native-late-plan".to_owned(), valid_native_plan_bytes())]),
    );
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("native-late-plan", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let (tx, mut rx) = mpsc::channel(2);
    tx.try_send(EvalMessage {
        label: "producer".to_owned(),
        drv_path: producer.clone(),
        new_entries: vec![],
    })
    .unwrap();
    let mut tx = Some(tx);
    let producer_key = producer.to_absolute_path();
    let mut on_progress = |goals: &GoalRegistry| {
        if goals
            .iter()
            .any(|(key, goal)| key != producer_key.as_str() && goal.is_root && goal.state == GoalState::Done)
            && let Some(sender) = tx.take()
        {
            sender
                .try_send(EvalMessage {
                    label: "late-consumer".to_owned(),
                    drv_path: consumer.clone(),
                    new_entries: vec![],
                })
                .unwrap();
        }
    };
    let mut worker = Worker::new(1);
    let result = worker.run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut on_progress)).await.unwrap();
    assert!(result.failed.is_empty());
    assert_eq!(result.plan_output_bindings[0].status, "bound");
    assert_eq!(calls.lock().expect("mock call log lock").len(), 3);
}

#[tokio::test]
async fn streaming_consumer_after_plan_rejection_fails_without_deadlock() {
    let bs = MemoryBlobService::default();
    let (mock, calls) = DrvProducingMockBuildService::new(
        bs.clone(),
        StdHashMap::from([("native-late-invalid".to_owned(), b"{invalid".to_vec())]),
    );
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("native-late-invalid", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let (tx, mut rx) = mpsc::channel(2);
    tx.try_send(EvalMessage {
        label: "producer".to_owned(),
        drv_path: producer.clone(),
        new_entries: vec![],
    })
    .unwrap();
    let mut tx = Some(tx);
    let producer_key = producer.to_absolute_path();
    let mut on_progress = |goals: &GoalRegistry| {
        if goals.get(&producer_key).is_some_and(|goal| goal.state == GoalState::Done)
            && let Some(sender) = tx.take()
        {
            sender
                .try_send(EvalMessage {
                    label: "late-rejected".to_owned(),
                    drv_path: consumer.clone(),
                    new_entries: vec![],
                })
                .unwrap();
        }
    };
    let mut worker = Worker::new(1);
    let result = worker.run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut on_progress)).await.unwrap();
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].error, "plan-output-plan-rejected");
    assert_eq!(result.plan_output_bindings[0].failure_reason.as_deref(), Some("plan-output-plan-rejected"));
    assert_eq!(calls.lock().expect("mock call log lock").len(), 1);
}

#[tokio::test]
async fn late_consumer_after_native_root_completed_binds_from_retained_plan() {
    let bs = MemoryBlobService::default();
    let (mock, calls) = DrvProducingMockBuildService::new(
        bs.clone(),
        StdHashMap::from([("native-late-plan".to_owned(), valid_native_plan_bytes())]),
    );
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("native-late-plan", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let mut worker = Worker::new(1);
    worker.want(&producer, &kp, true).unwrap();
    let first = worker.run(&mut builder, &mut kp).await.unwrap();
    assert!(first.failed.is_empty());
    // The consumer reaches the worker only after the producer run has
    // completed, so binding must come from the retained plan fact.
    worker.want(&consumer, &kp, true).unwrap();
    let consumer_key = consumer.to_absolute_path();
    assert_eq!(worker.registry.get(&consumer_key).unwrap().state, GoalState::Ready);
    let row = &worker.binding_reports()[0];
    assert_eq!(row.status, "bound");
    let root = row.root_drv_path.as_ref().unwrap();
    assert_eq!(
        kp.get_output_path(&root.to_absolute_path_with_prefix(kp.store_dir()), "out").as_ref(),
        row.output_path.as_ref(),
    );
    assert_eq!(calls.lock().expect("mock call log lock").len(), 2, "producer and root only");
}

#[tokio::test]
async fn late_consumer_after_plan_rejection_fails_without_deadlock() {
    let bs = MemoryBlobService::default();
    let (mock, calls) = DrvProducingMockBuildService::new(
        bs.clone(),
        StdHashMap::from([("native-late-invalid".to_owned(), b"{invalid".to_vec())]),
    );
    let mut builder = Builder::new(
        bs,
        tmp_ds(),
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("native-late-invalid", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, _) = register_bound_consumer(&mut kp, &producer);
    let mut worker = Worker::new(1);
    worker.want(&producer, &kp, true).unwrap();
    let first = worker.run(&mut builder, &mut kp).await.unwrap();
    assert!(first.failed.is_empty());
    // The consumer reaches the worker only after the producer run has
    // completed: it must be ready to reject, not wait on an unknown root.
    worker.want(&consumer, &kp, true).unwrap();
    let consumer_key = consumer.to_absolute_path();
    assert_eq!(worker.registry.get(&consumer_key).unwrap().state, GoalState::Ready);
    let row = &worker.binding_reports()[0];
    assert_eq!(row.status, "rejected");
    assert_eq!(row.failure_reason.as_deref(), Some("plan-output-plan-rejected"));
    assert_eq!(calls.lock().expect("mock call log lock").len(), 1, "only the producer ran");
}

#[tokio::test]
async fn native_dynamic_plan_registers_all_units_but_wants_only_roots() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let plan_node = put_test_blob(&bs, &native_plan_with_dep_and_unused_bytes()).await;

    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register_multi("native-registration", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer_sp, "plan");

    let mut outputs = BTreeMap::new();
    outputs.insert("plan".to_string(), test_path_info("native-registration-plan", plan_node));
    let outcome = BuildOutcome {
        drv_path: producer_sp.clone(),
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };
    let worker = Worker::new(1);
    let declared = worker.declared_native_dynamic_outputs(&outcome, &kp);
    let scan = worker
        .scan_native_dynamic_plans(&producer_sp.to_absolute_path(), &outcome, &builder, kp.store_dir(), &declared)
        .await
        .unwrap();
    let registered = register_v1_dynamic_plan_units(&scan.accepted[0], &mut kp).unwrap();

    let mut dynamic_worker = Worker::new(1);
    for root in &registered.root_drv_paths {
        dynamic_worker.want(root, &kp, true).unwrap();
    }
    let mut dynamic_builder = make_test_builder(bs);
    let result = dynamic_worker.run(&mut dynamic_builder, &mut kp).await.unwrap();

    let dep_id = UnitId::new("unit.dep").unwrap();
    let root_id = UnitId::new("unit.root").unwrap();
    let unused_id = UnitId::new("unit.unused").unwrap();
    assert!(registered.unit_drv_paths.contains_key(&dep_id));
    assert!(registered.unit_drv_paths.contains_key(&root_id));
    assert!(registered.unit_drv_paths.contains_key(&unused_id));
    assert_eq!(registered.root_drv_paths.len(), 1);
    assert!(result.failed.is_empty());
    assert_eq!(result.outcomes.len(), 1);
    assert!(dynamic_worker.registry().get(&registered.unit_drv_paths[&dep_id].to_absolute_path()).is_some());
    assert!(dynamic_worker.registry().get(&registered.unit_drv_paths[&root_id].to_absolute_path()).is_some());
    assert!(dynamic_worker.registry().get(&registered.unit_drv_paths[&unused_id].to_absolute_path()).is_none());
}

#[tokio::test]
async fn declared_native_dynamic_output_is_not_compat_drv_discovery() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let mut inner_kp = DerivationRegistry::default();
    let (_, inner_drv) = build_and_register("native-skip-inner", &[], &mut inner_kp);
    let drv_node = put_test_blob(&bs, &inner_drv.to_aterm_bytes()).await;

    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register_multi("native-skip-compat", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &producer_sp, "plan");

    let mut outputs = BTreeMap::new();
    outputs.insert("plan".to_string(), test_path_info("declared-plan.drv", drv_node));
    let outcome = BuildOutcome {
        drv_path: producer_sp.clone(),
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };

    let worker = Worker::new(1);
    let declared = worker.declared_native_dynamic_outputs(&outcome, &kp);
    let discovered = worker.scan_dynamic_derivations(&outcome, &builder, &mut kp, &declared).await.unwrap();

    assert_eq!(declared, BTreeSet::from(["plan".to_string()]));
    assert!(discovered.is_empty(), "declared native output must not fall through to .drv compatibility");
}

// ── Dynamic derivation integration tests ─────────────────

use std::collections::HashMap as StdHashMap;

use crate::test_support::DrvProducingMockBuildService;

#[tokio::test]
// r[verify dynamic_derivation_admission.registry_boundary]
async fn dynamic_missing_parent_leaves_registry_scheduler_and_reports_unchanged() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let mut scratch = DerivationRegistry::default();
    let (parent_path, _) = build_and_register("missing-parent", &[], &mut scratch);
    let (_, child) = build_and_register("dynamic-child", &[(parent_path, "out")], &mut scratch);
    let node = put_test_blob(&bs, &child.to_aterm_bytes()).await;

    let mut known_paths = DerivationRegistry::default();
    let (producer_path, _) = build_and_register("dynamic-producer", &[], &mut known_paths);
    let mut outputs = BTreeMap::new();
    outputs.insert("drv".to_string(), test_path_info("dynamic-child.drv", node));
    let outcome = BuildOutcome {
        drv_path: producer_path.clone(),
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };
    let mut worker = Worker::new(1);
    let before = (
        known_paths.len(),
        worker.registry.len(),
        worker.ready_goals.len(),
        worker.pressure_dirty_goals.len(),
        worker.priority_decisions.len(),
        worker.scheduling_epoch,
    );

    let error = worker
        .detect_dynamic_derivations(
            &producer_path.to_absolute_path(),
            &outcome,
            &builder,
            &mut known_paths,
            &BTreeSet::new(),
        )
        .await
        .unwrap_err();
    let after = (
        known_paths.len(),
        worker.registry.len(),
        worker.ready_goals.len(),
        worker.pressure_dirty_goals.len(),
        worker.priority_decisions.len(),
        worker.scheduling_epoch,
    );

    assert!(error.to_string().contains("dynamic-admission-missing-parent"));
    assert_eq!(after, before);
    assert_eq!(known_paths.len(), 1);
}

#[tokio::test]
async fn dynamic_exact_duplicate_batch_inserts_one_registry_entry() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let mut scratch = DerivationRegistry::default();
    let (_, dynamic) = build_and_register("duplicate-dynamic", &[], &mut scratch);
    let node = put_test_blob(&bs, &dynamic.to_aterm_bytes()).await;

    let mut known_paths = DerivationRegistry::default();
    let (producer_path, _) = build_and_register("duplicate-producer", &[], &mut known_paths);
    let path_info = test_path_info("duplicate-dynamic.drv", node);
    let mut outputs = BTreeMap::new();
    outputs.insert("first".to_string(), path_info.clone());
    outputs.insert("second".to_string(), path_info);
    let outcome = BuildOutcome {
        drv_path: producer_path,
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };
    let worker = Worker::new(1);
    let before_entries = known_paths.len();
    let discovered = worker
        .scan_dynamic_derivations(&outcome, &builder, &mut known_paths, &BTreeSet::new())
        .await
        .unwrap();

    assert_eq!(discovered.len(), 1);
    assert_eq!(known_paths.len(), before_entries + 1);
    assert_eq!(discovered[0].output_name, "first");
}

#[tokio::test]
async fn dynamic_registry_collision_changes_no_worker_or_registry_state() {
    let bs = MemoryBlobService::default();
    let builder = make_test_builder(bs.clone());
    let mut scratch = DerivationRegistry::default();
    let (_, dynamic) = build_and_register("colliding-dynamic", &[], &mut scratch);
    let bytes = dynamic.to_aterm_bytes();
    let node = put_test_blob(&bs, &bytes).await;
    let candidate = test_path_info("colliding-dynamic.drv", node);

    let parsed = parse_dynamic_candidate(
        &bytes,
        &candidate.store_path,
        nix_compat::store_path::STORE_DIR,
        DynamicAdmissionLimits::default(),
    )
    .unwrap()
    .unwrap();
    let validated =
        validate_dynamic_candidate(parsed, nix_compat::store_path::STORE_DIR, DynamicAdmissionLimits::default())
            .unwrap();
    let resolved = resolve_dynamic_identity(validated, &[]).unwrap();
    let ready = plan_dynamic_registration(resolved, None).unwrap();

    let mut known_paths = DerivationRegistry::default();
    known_paths.insert(
        ready.drv_path().clone(),
        ready.hash_derivation_modulo(),
        ready.derivation().clone(),
        ready.content_addressed(),
        None,
    );
    let (producer_path, _) = build_and_register("collision-producer", &[], &mut known_paths);
    let mut outputs = BTreeMap::new();
    outputs.insert("drv".to_string(), candidate);
    let outcome = BuildOutcome {
        drv_path: producer_path,
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    };
    let worker = Worker::new(1);
    let before = (known_paths.len(), worker.registry.len(), worker.ready_goals.len());
    let error = worker
        .scan_dynamic_derivations(&outcome, &builder, &mut known_paths, &BTreeSet::new())
        .await
        .unwrap_err();
    let after = (known_paths.len(), worker.registry.len(), worker.ready_goals.len());

    assert!(error.to_string().contains("dynamic-admission-path-collision"));
    assert_eq!(after, before);
    assert_eq!(known_paths.len(), 2);
}

/// Build a derivation that produces `.drv` ATerm output.
/// The Worker should detect it, parse the inner .drv, register
/// it, and build it automatically.
#[tokio::test]
async fn dynamic_drv_detected_and_built() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();

    // Create the "inner" derivation that will be discovered dynamically.
    let mut inner_kp = DerivationRegistry::default();
    let (_, inner_drv) = build_and_register("inner-hello", &[], &mut inner_kp);
    let inner_aterm = inner_drv.to_aterm_bytes();

    // The producer build will output this ATerm content.
    let mut drv_outputs = StdHashMap::new();
    // Match on the producer name substring.
    drv_outputs.insert("producer-gen.drv".to_string(), inner_aterm.clone());

    let (mock, calls) = DrvProducingMockBuildService::new(bs.clone(), drv_outputs);

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    // Register the producer derivation. Its output path name must
    // end in .drv for detection to work.
    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register("producer-gen.drv", &[], &mut kp);

    let mut w = Worker::new(1);
    w.want(&producer_sp, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    // The producer itself is a root, so at least 1 outcome.
    assert!(!result.outcomes.is_empty(), "should have at least the producer outcome");
    assert!(result.failed.is_empty(), "no failures expected");

    let recorded = calls.lock().unwrap();
    // Should have built the producer + the dynamically discovered inner drv.
    assert_eq!(
        recorded.len(),
        2,
        "expected 2 builds (producer + dynamic inner), got {}: {:?}",
        recorded.len(),
        *recorded
    );
}

/// Dynamic derivation via streaming: producer arrives over the
/// eval channel, its output is a .drv, which is then built.
#[tokio::test]
async fn dynamic_drv_streaming() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();

    let mut inner_kp = DerivationRegistry::default();
    let (_, inner_drv) = build_and_register("streamed-inner", &[], &mut inner_kp);
    let inner_aterm = inner_drv.to_aterm_bytes();

    let mut drv_outputs = StdHashMap::new();
    drv_outputs.insert("stream-producer.drv".to_string(), inner_aterm);

    let (mock, calls) = DrvProducingMockBuildService::new(bs.clone(), drv_outputs);

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (producer_sp, _) = build_and_register("stream-producer.drv", &[], &mut kp);

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);
    tx.send(EvalMessage {
        label: "stream-producer.drv".into(),
        drv_path: producer_sp.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx);

    let mut w = Worker::new(1);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    assert!(!result.outcomes.is_empty());
    assert!(result.failed.is_empty());

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2, "expected producer + dynamic inner: {:?}", *recorded);
}

/// Non-.drv output is NOT treated as a dynamic derivation.
#[tokio::test]
async fn non_drv_output_not_treated_as_dynamic() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let (mock, calls) = MockBuildService::new(bs.clone());

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    // Name does NOT end in .drv.
    let (sp, _) = build_and_register("normal-pkg", &[], &mut kp);

    let mut w = Worker::new(1);
    w.want(&sp, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    assert_eq!(result.outcomes.len(), 1);
    let recorded = calls.lock().unwrap();
    // Only 1 build — no dynamic discovery.
    assert_eq!(recorded.len(), 1);
}

// ── Partial failure integration tests ─────────────────────

use crate::test_support::FailingMockBuildService;

/// One root fails, the other succeeds. The Worker should continue
/// building the successful root and report both outcomes.
#[tokio::test]
async fn partial_failure_one_fails_one_succeeds() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();

    // "bad-pkg" will fail, "good-pkg" will succeed.
    let (mock, calls) = FailingMockBuildService::new(bs.clone(), vec!["bad-pkg".to_string()]);

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (good_sp, _) = build_and_register("good-pkg", &[], &mut kp);
    let (bad_sp, _) = build_and_register("bad-pkg", &[], &mut kp);

    let mut w = Worker::new(2);
    w.want(&good_sp, &kp, true).unwrap();
    w.want(&bad_sp, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    // good-pkg should succeed.
    assert_eq!(result.outcomes.len(), 1, "one root should succeed");
    assert!(result.outcomes[0].drv_path.name().contains("good-pkg"), "successful outcome should be good-pkg");

    // bad-pkg should be in the failed list.
    assert_eq!(result.failed.len(), 1, "one root should fail");
    assert!(result.failed[0].drv_key.contains("bad-pkg"), "failed goal should be bad-pkg");
    assert!(
        result.failed[0].error.contains("simulated build failure"),
        "error message should describe the failure: {}",
        result.failed[0].error
    );

    // Both builds were attempted.
    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2, "both builds should be attempted");
}

/// A dep fails, its dependent root should also fail (propagated).
/// An independent root should still succeed.
#[tokio::test]
async fn partial_failure_dep_fails_propagates() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();

    // "bad-dep" will fail.
    let (mock, _calls) = FailingMockBuildService::new(bs.clone(), vec!["bad-dep".to_string()]);

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (bad_dep, _) = build_and_register("bad-dep", &[], &mut kp);
    let (top_bad, _) = build_and_register("top-bad", &[(bad_dep.clone(), "out")], &mut kp);
    let (good_sp, _) = build_and_register("good-pkg", &[], &mut kp);

    let mut w = Worker::new(2);
    w.want(&top_bad, &kp, true).unwrap();
    w.want(&good_sp, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    // good-pkg should succeed.
    assert_eq!(result.outcomes.len(), 1, "one root should succeed");
    assert!(result.outcomes[0].drv_path.name().contains("good-pkg"), "successful outcome should be good-pkg");

    // top-bad should fail because its dep bad-dep failed.
    assert_eq!(result.failed.len(), 1, "one root should fail");
    assert!(
        result.failed[0].drv_key.contains("top-bad"),
        "failed goal should be top-bad, got: {}",
        result.failed[0].drv_key
    );
    assert!(
        result.failed[0].error.contains("dependency"),
        "error should mention dependency failure: {}",
        result.failed[0].error
    );
}

/// All roots fail — Worker should complete without panic.
#[tokio::test]
async fn partial_failure_all_fail() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();

    let (mock, _) = FailingMockBuildService::new(bs.clone(), vec!["fail-a".to_string(), "fail-b".to_string()]);

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (a, _) = build_and_register("fail-a", &[], &mut kp);
    let (b, _) = build_and_register("fail-b", &[], &mut kp);

    let mut w = Worker::new(2);
    w.want(&a, &kp, true).unwrap();
    w.want(&b, &kp, true).unwrap();
    let result = w.run(&mut builder, &mut kp).await.unwrap();

    assert!(result.outcomes.is_empty(), "no outcomes on total failure");
    assert_eq!(result.failed.len(), 2, "both roots should fail");
}

/// Streaming partial failure: one root fails, second arrives later
/// and succeeds.
#[tokio::test]
async fn partial_failure_streaming() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();

    let (mock, _) = FailingMockBuildService::new(bs.clone(), vec!["stream-bad".to_string()]);

    let mut builder = Builder::new(
        bs,
        ds,
        mock,
        test_pis(),
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        true,
        false,
    );

    let mut kp = DerivationRegistry::default();
    let (bad_sp, _) = build_and_register("stream-bad", &[], &mut kp);
    let (good_sp, _) = build_and_register("stream-good", &[], &mut kp);

    let (tx, mut rx) = mpsc::channel::<EvalMessage>(16);
    tx.send(EvalMessage {
        label: "bad".into(),
        drv_path: bad_sp,
        new_entries: vec![],
    })
    .await
    .unwrap();
    tx.send(EvalMessage {
        label: "good".into(),
        drv_path: good_sp,
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx);

    let mut w = Worker::new(2);
    let result = w.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();

    assert_eq!(result.outcomes.len(), 1, "one root should succeed");
    assert_eq!(result.failed.len(), 1, "one root should fail");
}

struct TypedErrorBuildService {
    make_error: fn() -> std::io::Error,
}

#[async_trait::async_trait]
impl snix_build::buildservice::BuildService for TypedErrorBuildService {
    async fn do_build(
        &self,
        _request: snix_build::buildservice::BuildRequest,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        Err((self.make_error)())
    }
}

#[tokio::test]
async fn classify_build_service_error_and_worker_preserve_typed_facts() {
    use snix_build::buildservice::SandboxFailureClass;
    use snix_build::buildservice::classified_io_error;

    struct TypedErrorCase {
        label: &'static str,
        make_error: fn() -> std::io::Error,
        expected_class: BuildFailureClass,
        expect_fod: bool,
    }

    let cases = [
        TypedErrorCase {
            label: "sandbox-startup",
            make_error: || {
                classified_io_error(
                    std::io::ErrorKind::NotFound,
                    SandboxFailureClass::SandboxStartup,
                    "rephrased launcher missing without legacy token",
                )
            },
            expected_class: BuildFailureClass::Sandbox,
            expect_fod: false,
        },
        TypedErrorCase {
            label: "missing-outputs",
            make_error: || {
                classified_io_error(
                    std::io::ErrorKind::Other,
                    SandboxFailureClass::MissingOutputs,
                    "rephrased absent artifact without legacy phrase",
                )
            },
            expected_class: BuildFailureClass::MissingOutput,
            expect_fod: false,
        },
        TypedErrorCase {
            label: "classified-builder-with-legacy-tokens",
            make_error: || {
                classified_io_error(
                    std::io::ErrorKind::Other,
                    SandboxFailureClass::Builder,
                    "bwrap fusermount trusted signature FOD hash mismatch opening store:",
                )
            },
            expected_class: BuildFailureClass::Builder,
            expect_fod: false,
        },
        TypedErrorCase {
            label: "wall-deadline-exceeded",
            make_error: || {
                classified_io_error(
                    std::io::ErrorKind::TimedOut,
                    SandboxFailureClass::WallDeadlineExceeded,
                    "wall deadline elapsed",
                )
            },
            expected_class: BuildFailureClass::WallTimeout,
            expect_fod: false,
        },
        TypedErrorCase {
            label: "silence-budget-exceeded",
            make_error: || {
                classified_io_error(
                    std::io::ErrorKind::TimedOut,
                    SandboxFailureClass::SilenceBudgetExceeded,
                    "silence budget elapsed",
                )
            },
            expected_class: BuildFailureClass::SilenceTimeout,
            expect_fod: false,
        },
        TypedErrorCase {
            label: "resource-budget-exceeded",
            make_error: || {
                classified_io_error(
                    std::io::ErrorKind::Other,
                    SandboxFailureClass::ResourceBudgetExceeded,
                    "cgroup oom kill",
                )
            },
            expected_class: BuildFailureClass::ResourceBudget,
            expect_fod: false,
        },
        TypedErrorCase {
            label: "resource-enforcement-unavailable",
            make_error: || {
                classified_io_error(
                    std::io::ErrorKind::Other,
                    SandboxFailureClass::ResourceEnforcementUnavailable,
                    "missing delegated cgroup",
                )
            },
            expected_class: BuildFailureClass::ResourceEnforcementUnavailable,
            expect_fod: false,
        },
        TypedErrorCase {
            label: "fetch-hash-mismatch",
            make_error: || {
                std::io::Error::other(crate::fetcher::FetchError::HashMismatch {
                    name: "src-archive".to_string(),
                    expected: "sha256-aaa".to_string(),
                    actual: "sha256-bbb".to_string(),
                })
            },
            expected_class: BuildFailureClass::FixedOutputHashMismatch,
            expect_fod: true,
        },
        TypedErrorCase {
            label: "untyped-io-with-legacy-tokens",
            make_error: || std::io::Error::other("bwrap trusted signature FOD hash mismatch"),
            expected_class: BuildFailureClass::Builder,
            expect_fod: false,
        },
    ];

    for case in &cases {
        let label = case.label;
        let facts = classify_build_service_error("build", (case.make_error)()).failure_facts();
        assert_eq!(facts.phase, BuildFailurePhase::Build, "{label}");
        assert_eq!(facts.error_class, case.expected_class, "{label}");
        assert_eq!(facts.fod_mismatch.is_some(), case.expect_fod, "{label}");

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let mut builder = Builder::new(
            bs,
            ds,
            TypedErrorBuildService {
                make_error: case.make_error,
            },
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut kp = DerivationRegistry::default();
        let (root, _) = build_and_register(&format!("typed-err-{label}"), &[], &mut kp);
        let mut w = Worker::new(1);
        w.want(&root, &kp, true).unwrap();
        let result = w.run(&mut builder, &mut kp).await.unwrap();
        assert_eq!(result.failed.len(), 1, "{label}");
        let failure = &result.failed[0];
        assert_eq!(failure.phase, BuildFailurePhase::Build, "{label}");
        assert_eq!(failure.error_class, case.expected_class, "{label}");
        assert_eq!(failure.fod_mismatch.is_some(), case.expect_fod, "{label}");
    }
}

#[derive(Clone, Copy)]
enum TraceFixtureMode {
    Disabled,
    Enabled,
    Capped,
}

async fn run_causal_trace_fixture(mode: TraceFixtureMode) -> (WorkerResult, usize, Result<Option<()>, String>) {
    let blobs = MemoryBlobService::default();
    let pis = test_pis();
    let mut kp = DerivationRegistry::default();
    let (cached_leaf, cached_drv) = build_and_register("trace-cached-leaf", &[], &mut kp);
    let cached_out = cached_drv.outputs["out"].path.clone().unwrap();
    let cached_node = put_test_blob(&blobs, b"trace cached leaf").await;
    let mut cached_info = PathInfo {
        store_path: cached_out,
        node: cached_node,
        references: vec![],
        nar_size: 17,
        nar_sha256: [15u8; 32],
        signatures: vec![],
        deriver: Some(cached_leaf.clone()),
        ca: None,
    };
    crate::signing::sign_pathinfo(&mut cached_info, &test_keypair().signing_key);
    pis.put(cached_info).await.unwrap();

    let (built_leaf, _) = build_and_register("trace-built-leaf", &[], &mut kp);
    let (root, _) = build_and_register("trace-root", &[(cached_leaf, "out"), (built_leaf, "out")], &mut kp);
    let (mock, calls) = MockBuildService::new(blobs.clone());
    let mut builder = Builder::new(
        blobs,
        tmp_ds(),
        mock,
        pis,
        PathBuf::from("/nix/store"),
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut worker = Worker::new(1);
    match mode {
        TraceFixtureMode::Disabled => {}
        TraceFixtureMode::Enabled => worker.enable_causal_trace(kp.store_dir()),
        TraceFixtureMode::Capped => {
            worker.enable_causal_trace(kp.store_dir());
            let trace = worker.causal_trace.as_mut().unwrap();
            let prefill_count = mantle_causal_trace_core::MAX_ACTIONS.saturating_sub(6);
            for idx in 0..prefill_count {
                trace.root_required(&format!("/nix/store/00000000000000000000000000000000-pad-{idx}.drv"));
            }
        }
    }
    worker.want(&root, &kp, true).unwrap();
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    let trace_status = worker.take_causal_trace().map(|opt| opt.map(|_| ())).map_err(|err| format!("{err:?}"));
    let call_count = calls.lock().unwrap().len();
    (result, call_count, trace_status)
}

#[tokio::test]
async fn causal_trace_enable_and_cap_never_alter_build_outcomes_or_reuse() {
    let (disabled, disabled_calls, disabled_trace) = run_causal_trace_fixture(TraceFixtureMode::Disabled).await;
    let (enabled, enabled_calls, enabled_trace) = run_causal_trace_fixture(TraceFixtureMode::Enabled).await;
    let (capped, capped_calls, capped_trace) = run_causal_trace_fixture(TraceFixtureMode::Capped).await;

    assert_eq!(disabled_trace, Ok(None));
    assert_eq!(enabled_trace, Ok(Some(())));
    assert!(capped_trace.is_err(), "saturated trace must fail without altering worker result: {capped_trace:?}");
    assert_eq!(disabled_calls, 2);
    assert_eq!(enabled_calls, disabled_calls);
    assert_eq!(capped_calls, disabled_calls);
    assert!(disabled.failed.is_empty());
    assert!(enabled.failed.is_empty());
    assert!(capped.failed.is_empty());
    let summarize = |res: &WorkerResult| {
        let mut summary: Vec<_> = res
            .all_outcomes
            .iter()
            .map(|o| (o.drv_path.to_absolute_path(), o.cached, o.outputs.clone()))
            .collect();
        summary.sort_by(|left, right| left.0.cmp(&right.0));
        summary
    };
    assert_eq!(summarize(&disabled), summarize(&enabled));
    assert_eq!(summarize(&disabled), summarize(&capped));
    assert_eq!(disabled.outcomes.len(), 1);
    assert_eq!(enabled.outcomes[0].outputs, disabled.outcomes[0].outputs);
    assert_eq!(capped.outcomes[0].outputs, disabled.outcomes[0].outputs);
}

#[tokio::test]
async fn cached_native_plan_producer_admits_plan_and_attaches_root_before_waking_consumer() {
    // Case A: Cached accepted native dynamic-plan producer must admit units and
    // attach generated root waits before waking a waiting static consumer.
    let blobs = MemoryBlobService::default();
    let ds = tmp_ds();
    let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let (mock_pre, calls_pre) = DrvProducingMockBuildService::new(
        blobs.clone(),
        StdHashMap::from([("cached-native-producer".to_owned(), valid_native_plan_bytes())]),
    );
    let mut builder_pre = Builder::with_state_dir(
        Arc::new(blobs.clone()),
        Arc::new(ds.clone()),
        mock_pre,
        pis.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut kp_pre = DerivationRegistry::default();
    let (producer_pre, _) = build_and_register_multi("cached-native-producer", &["out", "plan"], &[], &mut kp_pre);
    let producer_pre_outcome = builder_pre.build(&producer_pre, &mut kp_pre).await.unwrap();
    assert!(!producer_pre_outcome.cached);
    assert_eq!(calls_pre.lock().unwrap().len(), 1);

    let (mock, calls) = DrvProducingMockBuildService::new(blobs.clone(), StdHashMap::new());
    let mut builder = Builder::with_state_dir(
        Arc::new(blobs),
        Arc::new(ds),
        mock,
        pis,
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut kp = DerivationRegistry::default();
    let (producer, _) = build_and_register_multi("cached-native-producer", &["out", "plan"], &[], &mut kp);
    assert_eq!(producer, producer_pre);
    declare_native_plan_output(&mut kp, &producer, "plan");
    let (consumer, placeholder) = register_bound_consumer(&mut kp, &producer);
    let consumer_key = consumer.to_absolute_path();
    let producer_key = producer.to_absolute_path();

    let (tx, mut rx) = mpsc::channel(2);
    tx.send(EvalMessage {
        label: "consumer".to_owned(),
        drv_path: consumer.clone(),
        new_entries: vec![],
    })
    .await
    .unwrap();
    drop(tx);

    let mut observed_waiting_while_root_incomplete = false;
    let mut observer = |goals: &GoalRegistry| {
        let has_incomplete_dynamic_root = goals.iter().any(|(key, goal)| {
            key != producer_key.as_str()
                && key != consumer_key.as_str()
                && !matches!(goal.state, GoalState::Done | GoalState::Failed)
        });
        if has_incomplete_dynamic_root && let Some(consumer_goal) = goals.get(&consumer_key) {
            assert!(
                matches!(consumer_goal.state, GoalState::Waiting { .. }),
                "consumer must remain Waiting while dynamic root is incomplete, saw {:?}",
                consumer_goal.state
            );
            observed_waiting_while_root_incomplete = true;
        }
    };

    let mut worker = Worker::new(2);
    let result = worker.run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut observer)).await.unwrap();
    assert!(observed_waiting_while_root_incomplete);
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.plan_output_bindings.len(), 1);
    assert_eq!(result.plan_output_bindings[0].status, "bound");
    let producer_outcome = result.all_outcomes.iter().find(|outcome| outcome.drv_path == producer).unwrap();
    assert!(producer_outcome.cached, "producer must hit cache via PrepareResult::Done");
    let actual = result.plan_output_bindings[0].output_path.as_ref().unwrap();
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2, "only dynamic root and static consumer execute: {recorded:?}");
        assert!(recorded[1].iter().any(|arg| arg == &format!("--bound={}", actual.to_absolute_path())));
        assert!(!recorded[1].iter().any(|arg| arg.contains(&placeholder)));
    }

    // Case B: Cached invalid/rejected native dynamic-plan producer fails static consumer
    // without dispatching any build.
    let blobs_bad = MemoryBlobService::default();
    let ds_bad = tmp_ds();
    let pis_bad: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let (mock_bad_pre, _) = DrvProducingMockBuildService::new(
        blobs_bad.clone(),
        StdHashMap::from([("cached-native-bad".to_owned(), b"{bad-cached-plan".to_vec())]),
    );
    let mut builder_bad_pre = Builder::with_state_dir(
        Arc::new(blobs_bad.clone()),
        Arc::new(ds_bad.clone()),
        mock_bad_pre,
        pis_bad.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut kp_bad_pre = DerivationRegistry::default();
    let (bad_producer_pre, _) = build_and_register_multi("cached-native-bad", &["out", "plan"], &[], &mut kp_bad_pre);
    let _ = builder_bad_pre.build(&bad_producer_pre, &mut kp_bad_pre).await.unwrap();

    let (mock_bad, calls_bad) = DrvProducingMockBuildService::new(blobs_bad.clone(), StdHashMap::new());
    let mut builder_bad = Builder::with_state_dir(
        Arc::new(blobs_bad),
        Arc::new(ds_bad),
        mock_bad,
        pis_bad,
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut kp_bad = DerivationRegistry::default();
    let (bad_producer, _) = build_and_register_multi("cached-native-bad", &["out", "plan"], &[], &mut kp_bad);
    declare_native_plan_output(&mut kp_bad, &bad_producer, "plan");
    let (bad_consumer, _) = register_bound_consumer(&mut kp_bad, &bad_producer);

    let mut worker_bad = Worker::new(1);
    worker_bad.want(&bad_consumer, &kp_bad, true).unwrap();
    let bad_result = worker_bad.run(&mut builder_bad, &mut kp_bad).await.unwrap();
    assert_eq!(bad_result.failed.len(), 1);
    assert_eq!(bad_result.failed[0].drv_key, bad_consumer.to_absolute_path());
    assert_eq!(bad_result.failed[0].error, "plan-output-plan-rejected");
    assert!(calls_bad.lock().unwrap().is_empty(), "neither cached producer nor rejected consumer may run");
}

#[tokio::test]
async fn process_join_result_rejects_unowned_completion_without_admitting_output() {
    let mut paths = DerivationRegistry::default();
    let (drv_path, _) = build_and_register("unowned-join-completion", &[], &mut paths);
    let key = drv_path.to_absolute_path();
    let output = paths.get_output_path(&key, "out").unwrap();
    let blobs = MemoryBlobService::default();
    let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let (mock, _) = MockBuildService::new(blobs.clone());
    let mut builder = Builder::with_state_dir(
        Arc::new(blobs.clone()),
        Arc::new(tmp_ds()),
        mock,
        pis.clone(),
        PathBuf::from("/nix/store"),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let node = put_test_blob(&blobs, b"unowned output").await;
    let build_result = snix_build::buildservice::BuildResult {
        outputs: vec![snix_build::buildservice::BuildOutput {
            node,
            output_needles: BTreeSet::new(),
        }],
        log: None,
        timing: None,
    };

    let mut worker = Worker::new(1);
    worker.want(&drv_path, &paths, true).unwrap();
    worker.ready_goals.remove(&key);
    worker.registry.get_mut(&key).unwrap().mark_building().unwrap();

    let mut outcomes = Vec::new();
    let mut all_outcomes = Vec::new();
    let mut failed = Vec::new();
    let mut native_dynamic_plans = Vec::new();
    let mut state = WorkerLoopState {
        sem: Arc::new(Semaphore::new(1)),
        join_set: JoinSet::new(),
        pending_meta: HashMap::new(),
        outcomes: &mut outcomes,
        all_outcomes: &mut all_outcomes,
        failed: &mut failed,
        native_dynamic_plans: &mut native_dynamic_plans,
        completed_count: 0,
    };

    let ok_err = worker
        .process_join_result(Ok((key.clone(), Ok(build_result))), &mut builder, &mut paths, &mut state)
        .await
        .unwrap_err();
    assert!(ok_err.to_string().contains("no pending metadata"), "{ok_err}");
    assert_eq!(worker.registry.get(&key).unwrap().state, GoalState::Building);
    assert!(state.outcomes.is_empty());
    assert!(state.all_outcomes.is_empty());
    assert!(state.failed.is_empty());
    assert!(pis.get(*output.digest()).await.unwrap().is_none());

    let synthetic_fail = classify_build_service_error("build", std::io::Error::other("unowned error"));
    let err_err = worker
        .process_join_result(Ok((key.clone(), Err(synthetic_fail))), &mut builder, &mut paths, &mut state)
        .await
        .unwrap_err();
    assert!(err_err.to_string().contains("no pending metadata"), "{err_err}");
    assert_eq!(worker.registry.get(&key).unwrap().state, GoalState::Building);
    assert!(state.failed.is_empty());
}

struct WatchReplacementBuildService {
    mock: MockBuildService,
    gated_marker: String,
    started: mpsc::UnboundedSender<()>,
    cancellation_observed: mpsc::UnboundedSender<()>,
    release_teardown: watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl BuildService for WatchReplacementBuildService {
    async fn do_build(
        &self,
        _request: snix_build::buildservice::BuildRequest,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        Err(std::io::Error::other("watch replacement bypassed cancellable build service"))
    }

    async fn do_build_cancellable(
        &self,
        request: snix_build::buildservice::BuildRequest,
        mut cancellation: watch::Receiver<bool>,
    ) -> std::io::Result<snix_build::buildservice::BuildResult> {
        let is_gated = request.command_args.iter().any(|arg| arg.contains(&self.gated_marker));
        if is_gated {
            self.started.send(()).map_err(std::io::Error::other)?;
            while !*cancellation.borrow_and_update() {
                cancellation.changed().await.map_err(std::io::Error::other)?;
            }
            self.cancellation_observed.send(()).map_err(std::io::Error::other)?;
            let mut release = self.release_teardown.clone();
            while !*release.borrow_and_update() {
                release.changed().await.map_err(std::io::Error::other)?;
            }
        }
        self.mock.do_build(request).await
    }
}

#[tokio::test]
async fn watch_replacement_discards_late_success_from_retracted_root_and_completes_replacement() {
    let state_dir = tempfile::tempdir().unwrap();
    let output_dir = tempfile::tempdir().unwrap();
    let blobs = MemoryBlobService::default();
    let (mock, _) = MockBuildService::new(blobs.clone());
    let (started, mut started_rx) = mpsc::unbounded_channel();
    let (cancellation_observed, mut cancelled_rx) = mpsc::unbounded_channel();
    let (release_tx, release_teardown) = watch::channel(false);
    let pis: Arc<dyn PathInfoService> = Arc::new(
        RedbPathInfoService::new_temporary("watch-replace-pis".into(), RedbPathInfoServiceConfig::default()).unwrap(),
    );
    let mut builder = Builder::with_state_dir(
        Arc::new(blobs),
        Arc::new(tmp_ds()),
        WatchReplacementBuildService {
            mock,
            gated_marker: "watch-replace-old".to_owned(),
            started,
            cancellation_observed,
            release_teardown,
        },
        pis.clone(),
        output_dir.path().to_path_buf(),
        Some(state_dir.path().to_path_buf()),
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut paths = DerivationRegistry::default();
    let (old_root, _) = build_and_register("watch-replace-old", &[], &mut paths);
    let (new_root, new_drv) = build_and_register("watch-replace-new", &[], &mut paths);
    let new_hdm = paths.get_hdm_by_drv_path(&new_root.to_absolute_path()).unwrap();
    let old_out = paths.get_output_path(&old_root.to_absolute_path(), "out").unwrap();
    let new_out = paths.get_output_path(&new_root.to_absolute_path(), "out").unwrap();

    let (tx, mut updates) = mpsc::channel(4);
    let (events_tx, mut events) = mpsc::channel(8);
    let mut worker = Worker::new(1);
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tx.send(WatchWorkerUpdate {
            generation: 1,
            roots: vec![EvalMessage {
                label: "old".to_owned(),
                drv_path: old_root.clone(),
                new_entries: vec![],
            }],
        })
        .await
        .unwrap();
        let run = worker.run_watch(&mut builder, &mut paths, &mut updates, &events_tx);
        tokio::pin!(run);
        tokio::select! {
            res = &mut run => panic!("run_watch exited before gen-1 candidate: {res:?}"),
            ev = events.recv() => match ev {
                Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => commit.send(()).unwrap(),
                event => panic!("unexpected gen-1 candidate: {event:?}"),
            }
        }
        tokio::select! {
            res = &mut run => panic!("run_watch exited before gen-1 start: {res:?}"),
            started = started_rx.recv() => assert_eq!(started, Some(())),
        }

        // Replace gen-1 root with gen-2 root while gen-1 is running.
        tx.send(WatchWorkerUpdate {
            generation: 2,
            roots: vec![EvalMessage {
                label: "new".to_owned(),
                drv_path: new_root.clone(),
                new_entries: vec![(new_root.clone(), new_hdm, new_drv, false, vec![], None)],
            }],
        })
        .await
        .unwrap();
        tokio::select! {
            res = &mut run => panic!("run_watch exited before cancellation observed: {res:?}"),
            cancelled = cancelled_rx.recv() => assert_eq!(cancelled, Some(())),
            ev = events.recv() => panic!("unexpected watch event instead of cancellation: {ev:?}"),
        }
        tokio::select! {
            res = &mut run => panic!("run_watch exited before PendingCancellation: {res:?}"),
            ev = events.recv() => match ev {
                Some(WatchWorkerEvent::PendingCancellation { generation: 2, stale }) => {
                    assert_eq!(stale, vec![old_root.to_absolute_path()]);
                }
                event => panic!("expected PendingCancellation for gen-2, got {event:?}"),
            }
        }
        // Retracted gen-1 finishes with Ok(BuildResult) during teardown.
        release_tx.send(true).unwrap();
        tokio::select! {
            res = &mut run => panic!("run_watch exited before gen-2 CandidateReady: {res:?}"),
            ev = events.recv() => match ev {
                Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit.send(()).unwrap(),
                event => panic!("unexpected gen-2 candidate: {event:?}"),
            }
        }
        tokio::select! {
            res = &mut run => panic!("run_watch exited before gen-2 Settled: {res:?}"),
            ev = events.recv() => match ev {
                Some(WatchWorkerEvent::Settled {
                    generation: 2,
                    outcomes,
                    failed,
                    ..
                }) => {
                    assert!(failed.is_empty(), "{failed:?}");
                    assert_eq!(outcomes.len(), 1);
                    assert_eq!(outcomes[0].drv_path, new_root);
                }
                event => panic!("expected Settled for gen-2, got {event:?}"),
            }
        }
        drop(tx);
        run.await
    })
    .await
    .expect("watch replacement regression exceeded cleanup guard")
    .unwrap();
    assert!(result.outcomes.iter().all(|o| o.drv_path == new_root));
    assert!(result.all_outcomes.iter().all(|o| o.drv_path == new_root));
    assert!(pis.get(*old_out.digest()).await.unwrap().is_none(), "retracted gen-1 published PathInfo");
    assert!(pis.get(*new_out.digest()).await.unwrap().is_some(), "replacement gen-2 must publish PathInfo");
}

fn register_ca_leaf_for_worker_test(name: &str, kp: &mut DerivationRegistry) -> StorePath<String> {
    let mut drv = nix_compat::derivation::Derivation {
        arguments: vec!["-c".into(), format!("echo {name} > $out")],
        builder: "/bin/sh".to_owned(),
        environment: BTreeMap::from([
            ("name".to_owned(), name.into()),
            ("system".to_owned(), "x86_64-linux".into()),
            ("builder".to_owned(), "/bin/sh".into()),
            ("outputs".to_owned(), "out".into()),
            ("out".to_owned(), "".into()),
        ]),
        input_derivations: BTreeMap::new(),
        input_sources: BTreeSet::new(),
        outputs: BTreeMap::from([("out".to_owned(), nix_compat::derivation::Output {
            path: None,
            ca_hash: None,
        })]),
        system: "x86_64-linux".to_owned(),
    };
    let hdm = drv.hash_derivation_modulo(|_| panic!("CA leaf has no input derivations"));
    drv.calculate_output_paths(name, &hdm).unwrap();
    for output in drv.outputs.values_mut() {
        output.path = None;
    }
    let drv_path = drv.calculate_derivation_path(name).unwrap();
    kp.insert(drv_path.clone(), hdm, drv, true, None);
    drv_path
}

async fn run_policy_non_interference_fixture(
    policy: SchedulingPolicy,
    prefer_fast: bool,
) -> (WorkerResult, Vec<Vec<String>>) {
    let state_dir = tempfile::tempdir().unwrap();
    let output_dir = tempfile::tempdir().unwrap();
    let blobs = MemoryBlobService::default();
    let ds = tmp_ds();
    let pis = test_pis();
    let (mock, calls) = MockBuildService::new(blobs.clone());
    let mut kp = DerivationRegistry::default();

    // Untrusted cached leaf: signature belongs to a non-trusted key, so
    // check_cache must reject it and rebuild regardless of scheduling order.
    let (untrusted_leaf, untrusted_drv) = build_and_register("policy-untrusted-leaf", &[], &mut kp);
    let untrusted_out = untrusted_drv.outputs["out"].path.clone().unwrap();
    let untrusted_node = put_test_blob(&blobs, b"untrusted-leaf-stale").await;
    let wrong_secret = ed25519_dalek::SigningKey::from_bytes(&[55u8; 32]);
    let wrong_key = nix_compat::narinfo::SigningKey::new("rogue-signer".to_owned(), wrong_secret);
    let mut untrusted_info = PathInfo {
        store_path: untrusted_out,
        node: untrusted_node,
        references: vec![],
        nar_size: 20,
        nar_sha256: [17u8; 32],
        signatures: vec![],
        deriver: Some(untrusted_leaf.clone()),
        ca: None,
    };
    crate::signing::sign_pathinfo(&mut untrusted_info, &wrong_key);
    pis.put(untrusted_info).await.unwrap();

    let ca_leaf = register_ca_leaf_for_worker_test("policy-ca-leaf", &mut kp);
    let (fast_root, _) = build_and_register("policy-fast-root", &[], &mut kp);
    let (pressure_left, _) = build_and_register(
        "policy-pressure-left",
        &[(untrusted_leaf.clone(), "out"), (ca_leaf.clone(), "out")],
        &mut kp,
    );
    let (pressure_right, _) =
        build_and_register("policy-pressure-right", &[(untrusted_leaf, "out"), (ca_leaf, "out")], &mut kp);

    let mut builder = Builder::with_state_dir(
        Arc::new(blobs),
        Arc::new(ds),
        mock,
        Arc::new(pis),
        output_dir.path().to_path_buf(),
        Some(state_dir.path().to_path_buf()),
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut worker = Worker::with_scheduling_policy(1, policy).unwrap();
    worker.want(&fast_root, &kp, true).unwrap();
    worker.want(&pressure_left, &kp, true).unwrap();
    worker.want(&pressure_right, &kp, true).unwrap();
    if prefer_fast {
        let preference = crate::scheduling::normalize_eligible_preference(
            crate::scheduling::HardEligibilityFacts::ELIGIBLE,
            crate::scheduling::ResourceFitClass::Exact,
            crate::scheduling::ContentLocalityClass::FullyPresent,
            crate::scheduling::TransferCostClass::None,
        )
        .unwrap();
        worker
            .set_goal_scheduling_preference(&fast_root.to_absolute_path(), OperatorPolicyClass::Ordinary, preference)
            .unwrap();
    }
    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    let recorded = calls.lock().unwrap().clone();
    (result, recorded)
}

#[tokio::test]
async fn scheduling_policy_changes_dispatch_order_without_altering_outcomes_or_cache_admission() {
    let default_policy = SchedulingPolicy::default();
    let locality_first_policy = SchedulingPolicy {
        preference_order: vec![
            crate::scheduling::PreferenceField::LocalityTransfer,
            crate::scheduling::PreferenceField::ResourceFit,
            crate::scheduling::PreferenceField::KnownGraph,
        ],
        ..SchedulingPolicy::default()
    };

    let (res_a, calls_a) = run_policy_non_interference_fixture(default_policy, false).await;
    let (res_b, calls_b) = run_policy_non_interference_fixture(locality_first_policy, true).await;

    assert!(res_a.failed.is_empty(), "{:?}", res_a.failed);
    assert!(res_b.failed.is_empty(), "{:?}", res_b.failed);
    assert_ne!(
        res_a.priority_decisions[0].selected_goal_key_blake3, res_b.priority_decisions[0].selected_goal_key_blake3,
        "distinct scheduling policies must reorder initial dispatch"
    );
    assert_ne!(calls_a[0], calls_b[0]);
    assert_eq!(calls_a.len(), 5);
    assert_eq!(calls_b.len(), 5);

    let summarize = |res: &WorkerResult| {
        let mut summary: Vec<_> = res
            .all_outcomes
            .iter()
            .map(|outcome| (outcome.drv_path.to_absolute_path(), outcome.cached, outcome.outputs.clone()))
            .collect();
        summary.sort_by(|left, right| left.0.cmp(&right.0));
        summary
    };
    let summary_a = summarize(&res_a);
    let summary_b = summarize(&res_b);
    assert_eq!(summary_a, summary_b);
    assert!(
        summary_a.iter().all(|(_, cached, _)| !cached),
        "untrusted cached leaf must be rejected and rebuilt under every policy"
    );
}

async fn put_signed_worker_path_info(
    bs: &MemoryBlobService,
    pis: &dyn PathInfoService,
    store_path: StorePath<String>,
    drv_path: &StorePath<String>,
    references: Vec<StorePath<String>>,
) {
    let payload = format!("signed-worker-{}", store_path.name());
    let node = put_test_blob(bs, payload.as_bytes()).await;
    let mut info = snix_store::path_info::PathInfo {
        store_path,
        node,
        references,
        nar_size: payload.len() as u64,
        nar_sha256: [13u8; 32],
        signatures: vec![],
        deriver: Some(drv_path.clone()),
        ca: None,
    };
    crate::signing::sign_pathinfo_with_store_dir(
        &mut info,
        &test_keypair().signing_key,
        nix_compat::store_path::STORE_DIR,
    );
    pis.put(info).await.unwrap();
}

fn signed_worker_builder<S: BuildService + 'static>(
    blobs: MemoryBlobService,
    service: S,
    pis: Arc<dyn PathInfoService>,
    output_dir: &std::path::Path,
) -> Builder<S> {
    Builder::with_state_dir(
        Arc::new(blobs),
        Arc::new(tmp_ds()),
        service,
        pis,
        output_dir.to_path_buf(),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    )
}

#[tokio::test]
async fn selected_output_reuses_trusted_out_when_unused_dev_missing() {
    // Cold run: builds sdk + consumer (2 calls).
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut kp = DerivationRegistry::default();
        let (sdk, _) = crate::test_support::build_and_register_multi("sdk-cold", &["out", "dev"], &[], &mut kp);
        let (consumer, _) =
            crate::test_support::build_and_register_multi("consumer-cold", &["out"], &[(sdk, "out")], &mut kp);

        let mut worker = Worker::new(1);
        worker.want(&consumer, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(calls.lock().unwrap().len(), 2, "cold run executes sdk and consumer");
    }

    // Warm run: ONLY signed sdk:out cached (sdk:dev absent) -> 0 producer builds.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (sdk, sdk_drv) = crate::test_support::build_and_register_multi("sdk-warm", &["out", "dev"], &[], &mut kp);
        let (consumer, _) =
            crate::test_support::build_and_register_multi("consumer-warm", &["out"], &[(sdk.clone(), "out")], &mut kp);

        let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), sdk_out, &sdk, vec![]).await;

        let mut builder = signed_worker_builder(bs, mock, pis.clone(), temp.path());
        let mut worker = Worker::new(1);
        worker.want(&consumer, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        let sdk_outcome = result.all_outcomes.iter().find(|o| o.drv_path == sdk).unwrap();
        assert!(sdk_outcome.cached, "sdk:out should be reused with dev absent");
        assert!(sdk_outcome.outputs.contains_key("out"));
        assert!(!sdk_outcome.outputs.contains_key("dev"));
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "only consumer should execute: {recorded:?}");
        assert!(
            recorded[0].iter().any(|arg| arg.contains("consumer-warm")),
            "expected consumer-warm in args: {recorded:?}"
        );
    }

    // Contrast: unqualified root want(&sdk, ..., true) still requires ALL outputs and rebuilds when dev
    // absent.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (sdk, sdk_drv) = crate::test_support::build_and_register_multi("sdk-unqual", &["out", "dev"], &[], &mut kp);
        let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), sdk_out, &sdk, vec![]).await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&sdk, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert!(!result.outcomes[0].cached);
        assert_eq!(calls.lock().unwrap().len(), 1, "unqualified root must rebuild when dev is absent");
    }
}

#[tokio::test]
async fn concurrent_consumers_union_demand_for_out_and_dev() {
    let temp = tempfile::tempdir().unwrap();
    let bs = MemoryBlobService::default();
    let (mock, calls) = MockBuildService::new(bs.clone());
    let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let mut kp = DerivationRegistry::default();
    let (sdk, sdk_drv) = crate::test_support::build_and_register_multi("sdk-concurrent", &["out", "dev"], &[], &mut kp);
    let (consumer_out, _) =
        crate::test_support::build_and_register_multi("consumer-out", &["out"], &[(sdk.clone(), "out")], &mut kp);
    let (consumer_dev, _) =
        crate::test_support::build_and_register_multi("consumer-dev", &["out"], &[(sdk.clone(), "dev")], &mut kp);

    let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
    put_signed_worker_path_info(&bs, pis.as_ref(), sdk_out, &sdk, vec![]).await;

    let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
    let mut worker = Worker::new(2);
    worker.want(&consumer_out, &kp, true).unwrap();
    worker.want(&consumer_dev, &kp, true).unwrap();

    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    assert_eq!(
        worker.goal_demands.get(&sdk.to_absolute_path()),
        Some(&BTreeSet::from(["out".to_string(), "dev".to_string()]))
    );
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.outcomes.len(), 2);
    let sdk_outcome = result.all_outcomes.iter().find(|o| o.drv_path == sdk).unwrap();
    assert!(!sdk_outcome.cached, "combined out+dev demand must miss when dev is absent");
    assert!(sdk_outcome.outputs.contains_key("out"));
    assert!(sdk_outcome.outputs.contains_key("dev"));
    assert_eq!(calls.lock().unwrap().len(), 3, "sdk executes once, both consumers execute once");
}

#[tokio::test]
async fn sequential_want_before_run_widens_demand_to_dev() {
    let temp = tempfile::tempdir().unwrap();
    let bs = MemoryBlobService::default();
    let (mock, calls) = MockBuildService::new(bs.clone());
    let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let mut kp = DerivationRegistry::default();
    let (sdk, sdk_drv) = crate::test_support::build_and_register_multi("sdk-sequential", &["out", "dev"], &[], &mut kp);
    let (consumer_out, _) =
        crate::test_support::build_and_register_multi("seq-consumer-out", &["out"], &[(sdk.clone(), "out")], &mut kp);

    let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
    put_signed_worker_path_info(&bs, pis.as_ref(), sdk_out, &sdk, vec![]).await;

    let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
    let mut worker = Worker::new(1);
    worker.want(&consumer_out, &kp, true).unwrap();
    worker.want_outputs(&sdk, &kp, true, Some(BTreeSet::from(["dev".to_string()]))).unwrap();
    assert_eq!(worker.goal_demands.get(&sdk.to_absolute_path()), Some(&BTreeSet::from(["dev".to_string()])));

    let result = worker.run(&mut builder, &mut kp).await.unwrap();
    assert_eq!(
        worker.goal_demands.get(&sdk.to_absolute_path()),
        Some(&BTreeSet::from(["out".to_string(), "dev".to_string()]))
    );
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.outcomes.len(), 2);
    assert_eq!(calls.lock().unwrap().len(), 2, "sdk builds once + consumer_out builds once");
}

#[tokio::test]
async fn streaming_late_consumer_widens_done_goal_from_out_to_dev() {
    let temp = tempfile::tempdir().unwrap();
    let bs = MemoryBlobService::default();
    let (mock, calls) = MockBuildService::new(bs.clone());
    let release = Arc::new(tokio::sync::Notify::new());
    let gated_service = LateRootGatedBuildService {
        mock,
        gated_name: "stream-consumer-out",
        release: release.clone(),
    };
    let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let mut kp = DerivationRegistry::default();
    let (sdk, sdk_drv) = crate::test_support::build_and_register_multi("sdk-stream", &["out", "dev"], &[], &mut kp);
    let (consumer_out, consumer_out_drv) = crate::test_support::build_and_register_multi(
        "stream-consumer-out",
        &["out"],
        &[(sdk.clone(), "out")],
        &mut kp,
    );
    let (consumer_dev, consumer_dev_drv) = crate::test_support::build_and_register_multi(
        "stream-consumer-dev",
        &["out"],
        &[(sdk.clone(), "dev")],
        &mut kp,
    );

    let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
    put_signed_worker_path_info(&bs, pis.as_ref(), sdk_out, &sdk, vec![]).await;

    let mut builder = signed_worker_builder(bs, gated_service, pis, temp.path());
    let mut worker = Worker::new(2);
    let (tx, mut rx) = mpsc::channel(8);

    let sdk_hdm = kp.get_hdm_by_drv_path(&sdk.to_absolute_path()).unwrap();
    let out_hdm = kp.get_hdm_by_drv_path(&consumer_out.to_absolute_path()).unwrap();
    let dev_hdm = kp.get_hdm_by_drv_path(&consumer_dev.to_absolute_path()).unwrap();

    tx.send(EvalMessage {
        label: "consumer-out".into(),
        drv_path: consumer_out.clone(),
        new_entries: vec![
            (sdk.clone(), sdk_hdm, sdk_drv, false, vec![], None),
            (consumer_out.clone(), out_hdm, consumer_out_drv, false, vec![], None),
        ],
    })
    .await
    .unwrap();

    let mut pending_tx = Some(tx);
    let dev_msg = EvalMessage {
        label: "consumer-dev".into(),
        drv_path: consumer_dev.clone(),
        new_entries: vec![(consumer_dev.clone(), dev_hdm, consumer_dev_drv, false, vec![], None)],
    };
    let sdk_done_notified = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sdk_done_flag = sdk_done_notified.clone();
    let sdk_key = sdk.to_absolute_path();
    let mut observer = move |reg: &GoalRegistry| {
        if !sdk_done_flag.load(std::sync::atomic::Ordering::SeqCst)
            && reg.get(&sdk_key).is_some_and(|g| g.state == GoalState::Done)
        {
            sdk_done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(sender) = pending_tx.take() {
                sender.try_send(dev_msg.clone()).unwrap();
            }
            release.notify_one();
        }
    };

    let result = worker.run_streaming_observed(&mut builder, &mut kp, &mut rx, Some(&mut observer)).await.unwrap();
    assert!(sdk_done_notified.load(std::sync::atomic::Ordering::SeqCst));
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.outcomes.len(), 2);
    let sdk_outcomes: Vec<_> = result.all_outcomes.iter().filter(|o| o.drv_path == sdk).collect();
    assert_eq!(sdk_outcomes.len(), 1, "reopened sdk outcome must be upserted without duplicates");
    assert!(!sdk_outcomes[0].cached, "reopened sdk rebuilt to produce dev");
    assert!(sdk_outcomes[0].outputs.contains_key("out"));
    assert!(sdk_outcomes[0].outputs.contains_key("dev"));
    assert_eq!(calls.lock().unwrap().len(), 3, "consumer_out + reopened sdk + consumer_dev");
}

#[tokio::test]
async fn watch_late_generation_widens_retained_done_goal_to_dev() {
    let temp = tempfile::tempdir().unwrap();
    let blobs = MemoryBlobService::default();
    let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let (mock, _) = MockBuildService::new(blobs.clone());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut builder = Builder::with_state_dir(
        Arc::new(blobs.clone()),
        Arc::new(tmp_ds()),
        CancellableWatchMock {
            mock,
            calls: calls.clone(),
        },
        pis.clone(),
        temp.path().to_path_buf(),
        None,
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );

    let mut build_kp = DerivationRegistry::default();
    let (sdk, sdk_drv) =
        crate::test_support::build_and_register_multi("sdk-watch", &["out", "dev"], &[], &mut build_kp);
    let (consumer_out, consumer_out_drv) = crate::test_support::build_and_register_multi(
        "watch-consumer-out",
        &["out"],
        &[(sdk.clone(), "out")],
        &mut build_kp,
    );
    let (consumer_dev, consumer_dev_drv) = crate::test_support::build_and_register_multi(
        "watch-consumer-dev",
        &["out"],
        &[(sdk.clone(), "dev")],
        &mut build_kp,
    );
    let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
    let sdk_dev = sdk_drv.outputs["dev"].path.clone().unwrap();
    put_signed_worker_path_info(&blobs, pis.as_ref(), sdk_out, &sdk, vec![]).await;
    assert!(pis.get(*sdk_dev.digest()).await.unwrap().is_none(), "dev must initially be absent");

    let sdk_hdm = build_kp.get_hdm_by_drv_path(&sdk.to_absolute_path()).unwrap();
    let out_hdm = build_kp.get_hdm_by_drv_path(&consumer_out.to_absolute_path()).unwrap();
    let dev_hdm = build_kp.get_hdm_by_drv_path(&consumer_dev.to_absolute_path()).unwrap();

    let mut watch_paths = DerivationRegistry::default();
    let (tx, mut updates) = mpsc::channel(4);
    let (events_tx, mut events) = mpsc::channel(8);
    tx.send(WatchWorkerUpdate {
        generation: 1,
        roots: vec![EvalMessage {
            label: "watch-out".into(),
            drv_path: consumer_out.clone(),
            new_entries: vec![
                (sdk.clone(), sdk_hdm, sdk_drv, false, vec![], None),
                (consumer_out.clone(), out_hdm, consumer_out_drv, false, vec![], None),
            ],
        }],
    })
    .await
    .unwrap();

    let calls_observer = calls.clone();
    let consumer_out_gen2 = consumer_out.clone();
    let consumer_dev_gen2 = consumer_dev.clone();
    let mut worker = Worker::new(1);
    let controller = async move {
        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
            Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => commit.send(()).unwrap(),
            other => panic!("unexpected gen 1 event: {other:?}"),
        }
        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
            Some(WatchWorkerEvent::Settled {
                generation: 1,
                outcomes,
                failed,
                ..
            }) => {
                assert!(failed.is_empty(), "{failed:?}");
                assert_eq!(outcomes.len(), 1);
            }
            other => panic!("unexpected gen 1 settled: {other:?}"),
        }
        assert_eq!(calls_observer.load(std::sync::atomic::Ordering::Relaxed), 1, "gen 1 skips sdk build");

        tx.send(WatchWorkerUpdate {
            generation: 2,
            roots: vec![
                EvalMessage {
                    label: "watch-out".into(),
                    drv_path: consumer_out_gen2,
                    new_entries: vec![],
                },
                EvalMessage {
                    label: "watch-dev".into(),
                    drv_path: consumer_dev_gen2.clone(),
                    new_entries: vec![(consumer_dev_gen2, dev_hdm, consumer_dev_drv, false, vec![], None)],
                },
            ],
        })
        .await
        .unwrap();

        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
            Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit.send(()).unwrap(),
            other => panic!("unexpected gen 2 event: {other:?}"),
        }
        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
            Some(WatchWorkerEvent::Settled {
                generation: 2,
                outcomes,
                failed,
                ..
            }) => {
                assert!(failed.is_empty(), "{failed:?}");
                assert_eq!(outcomes.len(), 2);
            }
            other => panic!("unexpected gen 2 settled: {other:?}"),
        }
        drop(tx);
    };
    let (result, ()) =
        tokio::join!(worker.run_watch(&mut builder, &mut watch_paths, &mut updates, &events_tx), controller,);
    let result = result.unwrap();
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed),
        3,
        "gen1 consumer_out + gen2 reopened sdk + gen2 consumer_dev"
    );
    assert!(
        pis.get(*sdk_dev.digest()).await.unwrap().is_some(),
        "reopened sdk in gen 2 must produce and persist dev output"
    );
}

#[tokio::test]
async fn unknown_output_selection_rejected_at_worker_boundaries() {
    let mut kp = DerivationRegistry::default();
    let (sdk, sdk_drv) =
        crate::test_support::build_and_register_multi("sdk-invalid-sel", &["out", "dev"], &[], &mut kp);
    let (bad_consumer, bad_consumer_drv) =
        crate::test_support::build_and_register_multi("bad-consumer", &["out"], &[(sdk.clone(), "headers")], &mut kp);

    let mut worker = Worker::new(1);
    let err_direct = worker.want_outputs(&sdk, &kp, false, Some(BTreeSet::from(["headers".to_string()]))).unwrap_err();
    let msg_direct = err_direct.to_string();
    assert!(matches!(err_direct, Error::InvalidOutputSelection { .. }), "{err_direct:?}");
    assert!(msg_direct.contains("headers"), "{msg_direct}");
    assert!(msg_direct.contains("out"), "{msg_direct}");
    assert!(msg_direct.contains("dev"), "{msg_direct}");

    let err_empty = worker.want_outputs(&sdk, &kp, false, Some(BTreeSet::new())).unwrap_err();
    assert!(matches!(err_empty, Error::InvalidOutputSelection { .. }), "{err_empty:?}");

    let err_edge = worker.want(&bad_consumer, &kp, true).unwrap_err();
    let msg_edge = err_edge.to_string();
    assert!(matches!(err_edge, Error::InvalidOutputSelection { .. }), "{err_edge:?}");
    assert!(msg_edge.contains("headers"), "{msg_edge}");
    assert!(msg_edge.contains("out"), "{msg_edge}");
    assert!(msg_edge.contains("dev"), "{msg_edge}");

    // Watch preflight also rejects invalid output selections cleanly with WatchWorkerEvent::Rejected.
    let temp = tempfile::tempdir().unwrap();
    let bs = MemoryBlobService::default();
    let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
    let (mock, calls) = MockBuildService::new(bs.clone());
    let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
    let bad_demand = BTreeSet::from(["headers".to_string()]);
    let err_prepare = match builder
        .prepare_build_with_demand(
            crate::orchestrate::PrepareBuildInput {
                drv_path: &sdk,
                derivation: Arc::new(sdk_drv.clone()),
                is_root: true,
                bound_plan_outputs: &[],
                demanded_outputs: Some(&bad_demand),
            },
            &mut kp,
        )
        .await
    {
        Ok(_) => panic!("prepare_build_with_demand must reject unknown output"),
        Err(error) => error,
    };
    assert!(matches!(err_prepare, Error::InvalidOutputSelection { .. }), "{err_prepare:?}");

    let sdk_hdm = kp.get_hdm_by_drv_path(&sdk.to_absolute_path()).unwrap();
    let bad_hdm = kp.get_hdm_by_drv_path(&bad_consumer.to_absolute_path()).unwrap();
    let mut watch_paths = DerivationRegistry::default();
    let (tx, mut updates) = mpsc::channel(4);
    let (events_tx, mut events) = mpsc::channel(4);
    tx.send(WatchWorkerUpdate {
        generation: 9,
        roots: vec![EvalMessage {
            label: "bad-watch".into(),
            drv_path: bad_consumer.clone(),
            new_entries: vec![
                (sdk, sdk_hdm, sdk_drv, false, vec![], None),
                (bad_consumer, bad_hdm, bad_consumer_drv, false, vec![], None),
            ],
        }],
    })
    .await
    .unwrap();
    drop(tx);
    let mut watch_worker = Worker::new(1);
    let (watch_res, event) =
        tokio::join!(watch_worker.run_watch(&mut builder, &mut watch_paths, &mut updates, &events_tx), events.recv(),);
    watch_res.unwrap();
    assert!(matches!(event, Some(WatchWorkerEvent::Rejected { generation: 9 })), "{event:?}");
    assert_eq!(calls.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn multi_output_sdk_ncl_fixture_coverage() {
    // Mirrors examples/projects/multi-output-sdk/mantle-project.ncl:
    // sdk_package has ["out", "dev", "doc", "debug"];
    // runtime_consumer selects "out"; development_consumer selects "dev".
    let mut kp = DerivationRegistry::default();
    let (sdk, sdk_drv) =
        crate::test_support::build_and_register_multi("sdk-package", &["out", "dev", "doc", "debug"], &[], &mut kp);
    let (runtime_consumer, _) =
        crate::test_support::build_and_register_multi("runtime-consumer", &["out"], &[(sdk.clone(), "out")], &mut kp);
    let (development_consumer, _) = crate::test_support::build_and_register_multi(
        "development-consumer",
        &["out"],
        &[(sdk.clone(), "dev")],
        &mut kp,
    );

    // Cold run: builds sdk + runtime_consumer + development_consumer (3 executions).
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(2);
        worker.want(&runtime_consumer, &kp, true).unwrap();
        worker.want(&development_consumer, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(result.outcomes.len(), 2);
        assert_eq!(calls.lock().unwrap().len(), 3);
    }

    // Warm run 1: ONLY sdk:out cached (dev, doc, debug absent) -> runtime_consumer hits 0 producer
    // builds.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
        let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), sdk_out, &sdk, vec![]).await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&runtime_consumer, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(calls.lock().unwrap().len(), 1, "only runtime_consumer executes");
    }

    // Warm run 2: sdk:out + sdk:dev cached (doc, debug absent) -> both consumers reuse sdk with 0
    // producer builds.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
        let sdk_out = sdk_drv.outputs["out"].path.clone().unwrap();
        let sdk_dev = sdk_drv.outputs["dev"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), sdk_out, &sdk, vec![]).await;
        put_signed_worker_path_info(&bs, pis.as_ref(), sdk_dev, &sdk, vec![]).await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(2);
        worker.want(&runtime_consumer, &kp, true).unwrap();
        worker.want(&development_consumer, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        let sdk_outcome = result.all_outcomes.iter().find(|o| o.drv_path == sdk).unwrap();
        assert!(sdk_outcome.cached);
        assert_eq!(calls.lock().unwrap().len(), 2, "only runtime_consumer + development_consumer execute");
    }
}

async fn export_http_cache_fixture(
    bs: &MemoryBlobService,
    ds: &snix_castore::directoryservice::RedbDirectoryService,
    cache_dir: &std::path::Path,
    infos: &[snix_store::path_info::PathInfo],
) {
    let export_shell = crate::test_support::store_handle(bs.clone(), ds.clone());
    crunch_store::export_paths_to_cache_dir(&export_shell, infos, cache_dir, &crunch_store::PushOptions {
        trust_unsigned: false,
    })
    .await
    .unwrap();
}

async fn make_signed_nar_path_info(
    bs: &MemoryBlobService,
    store_path: StorePath<String>,
    drv_path: &StorePath<String>,
    references: Vec<StorePath<String>>,
    payload: &[u8],
) -> snix_store::path_info::PathInfo {
    let node = put_test_blob(bs, payload).await;
    let mut nar_buf = Vec::new();
    let nar_hash = {
        use sha2::Digest as _;
        let nar = nix_compat::nar::writer::open(&mut nar_buf).unwrap();
        nar.file(false, payload.len() as u64, &mut std::io::Cursor::new(payload)).unwrap();
        let mut hasher = sha2::Sha256::new();
        hasher.update(&nar_buf);
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    };
    let mut info = snix_store::path_info::PathInfo {
        store_path,
        node,
        references,
        nar_size: nar_buf.len() as u64,
        nar_sha256: nar_hash,
        signatures: vec![],
        deriver: Some(drv_path.clone()),
        ca: None,
    };
    crate::signing::sign_pathinfo_with_store_dir(
        &mut info,
        &test_keypair().signing_key,
        nix_compat::store_path::STORE_DIR,
    );
    info
}

async fn open_http_client_store(
    server_url: &str,
    consumer_state: &std::path::Path,
    consumer_output: &std::path::Path,
) -> crunch_store::StoreHandle {
    let trusted_keys = test_trusted_keys();
    let trusted_token =
        url::form_urlencoded::byte_serialize(trusted_keys[0].to_string().as_bytes()).collect::<String>();
    let mut store_config = crunch_store::StoreConfig::new(
        crunch_store::StoreBackend::Snix,
        consumer_state.to_path_buf(),
        consumer_output.to_path_buf(),
        nix_compat::store_path::STORE_DIR.to_string(),
    );
    store_config.remote_cache_urls = vec![format!("{server_url}?trusted_public_keys[0]={trusted_token}")];
    store_config.source_admission = Some(crate::test_support::test_source_admission());
    crunch_store::StoreHandle::open(store_config).await.unwrap()
}

// T1: Baseline vs after on fresh client (HTTP ActionResult + HTTP PathInfo-only)
#[tokio::test]
async fn worker_preflight_fresh_client_skips_build_only_deps_for_action_result_and_http_pathinfo() {
    use crunch_store::ActionResultStore as _;

    // Producer builds B_tool -> R_app and exports BOTH to cache_dir.
    let producer_state = tempfile::tempdir().unwrap();
    let producer_output = tempfile::tempdir().unwrap();
    let producer_bs = MemoryBlobService::default();
    let producer_ds = tmp_ds();
    let (producer_mock, _) = MockBuildService::new(producer_bs.clone());
    let mut producer = Builder::with_state_dir(
        Arc::new(producer_bs.clone()),
        Arc::new(producer_ds.clone()),
        producer_mock,
        Arc::new(test_pis()),
        producer_output.path().to_path_buf(),
        Some(producer_state.path().to_path_buf()),
        None,
        nix_compat::store_path::STORE_DIR,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );
    let mut producer_kp = DerivationRegistry::default();
    let (b_tool, b_drv) = crate::test_support::build_and_register("preflight-t1-tool", &[], &mut producer_kp);
    let (r_app, r_drv) =
        crate::test_support::build_and_register("preflight-t1-app", &[(b_tool.clone(), "out")], &mut producer_kp);
    let b_out = b_drv.outputs["out"].path.clone().unwrap();
    let r_out = r_drv.outputs["out"].path.clone().unwrap();

    let mut producer_worker = Worker::new(1);
    producer_worker.want(&r_app, &producer_kp, true).unwrap();
    let producer_res = producer_worker.run(&mut producer, &mut producer_kp).await.unwrap();
    assert!(producer_res.failed.is_empty());
    let all_infos: Vec<_> =
        producer_res.all_outcomes.iter().flat_map(|outcome| outcome.outputs.values().cloned()).collect();

    // Case A: HTTP PathInfo-only (no action-result sidecars) -> 0 builds, 0 HTTP fetches for B_tool.
    {
        let cache_dir = tempfile::tempdir().unwrap();
        export_http_cache_fixture(&producer_bs, &producer_ds, cache_dir.path(), &all_infos).await;
        let server = crate::test_support::StaticHttpServer::start(crate::test_support::collect_static_http_files(
            cache_dir.path(),
        ));

        let consumer_state = tempfile::tempdir().unwrap();
        let consumer_output = tempfile::tempdir().unwrap();
        let consumer_store =
            open_http_client_store(&server.base_url, consumer_state.path(), consumer_output.path()).await;
        let mut consumer_builder = Builder::from_store_parts(
            consumer_store.into_builder_store_parts(),
            crate::test_support::PanicBuildService,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut consumer_kp = DerivationRegistry::default();
        let (b2, _) = crate::test_support::build_and_register("preflight-t1-tool", &[], &mut consumer_kp);
        let (r2, _) = crate::test_support::build_and_register("preflight-t1-app", &[(b2, "out")], &mut consumer_kp);
        let mut worker = Worker::new(1);
        worker.want(&r2, &consumer_kp, true).unwrap();
        let result = worker.run(&mut consumer_builder, &mut consumer_kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(result.outcomes.len(), 1);
        assert!(result.outcomes[0].cached);
        assert!(result.outcomes[0].substitutions.contains_key("out"));
        assert!(consumer_builder.store.cached_node_for_path(&b_out).await.unwrap().is_none());
        let b_physical = PathBuf::from(b_out.to_absolute_path_with_prefix(consumer_output.path().to_str().unwrap()));
        let r_physical = PathBuf::from(r_out.to_absolute_path_with_prefix(consumer_output.path().to_str().unwrap()));
        assert!(!b_physical.exists(), "build-only dep must remain unmaterialized");
        assert!(r_physical.exists(), "cached root must be exported");

        let requests = server.requests.lock().unwrap().clone();
        let b_str = b_out.to_string();
        let b_hash_prefix = b_str.split('-').next().unwrap();
        assert!(
            !requests.iter().any(|req| req.contains(b_hash_prefix)),
            "build-only dep narinfo must never be fetched: {requests:?}"
        );
        let nar_fetch_count = requests.iter().filter(|req| req.starts_with("/nar/")).count();
        assert_eq!(nar_fetch_count, 1, "only root NAR should be fetched: {requests:?}");
    }

    // Case B: HTTP ActionResult sidecars present -> 0 builds, 0 HTTP fetches for B_tool,
    // ActionResultRuntimeReport disposition == reused.
    {
        let cache_dir = tempfile::tempdir().unwrap();
        export_http_cache_fixture(&producer_bs, &producer_ds, cache_dir.path(), &all_infos).await;
        let local_results = crunch_store::LocalActionResultStore::new(producer_state.path());
        let action_ref = crate::action_result::action_ref_for_derivation(&r_drv, nix_compat::store_path::STORE_DIR);
        let lookup = local_results.lookup(&action_ref).await.unwrap();
        let signed = lookup.records.first().unwrap();
        crate::test_support::write_http_action_result_sidecars(cache_dir.path(), &lookup.index, signed);
        let server = crate::test_support::StaticHttpServer::start(crate::test_support::collect_static_http_files(
            cache_dir.path(),
        ));

        let consumer_state = tempfile::tempdir().unwrap();
        let consumer_output = tempfile::tempdir().unwrap();
        let consumer_store =
            open_http_client_store(&server.base_url, consumer_state.path(), consumer_output.path()).await;
        let mut consumer_builder = Builder::from_store_parts(
            consumer_store.into_builder_store_parts(),
            crate::test_support::PanicBuildService,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut consumer_kp = DerivationRegistry::default();
        let (b2, _) = crate::test_support::build_and_register("preflight-t1-tool", &[], &mut consumer_kp);
        let (r2, _) = crate::test_support::build_and_register("preflight-t1-app", &[(b2, "out")], &mut consumer_kp);
        let mut worker = Worker::new(1);
        worker.want(&r2, &consumer_kp, true).unwrap();
        let result = worker.run(&mut consumer_builder, &mut consumer_kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert!(result.outcomes[0].cached);
        let reports = consumer_builder.take_action_result_reports();
        assert!(
            reports
                .iter()
                .any(|report| report.disposition == crate::action_result::ACTION_RESULT_DISPOSITION_REUSED),
            "expected reused action result report: {reports:?}"
        );
        assert!(consumer_builder.store.cached_node_for_path(&b_out).await.unwrap().is_none());
        let requests = server.requests.lock().unwrap().clone();
        let b_str = b_out.to_string();
        let b_hash_prefix = b_str.split('-').next().unwrap();
        assert!(!requests.iter().any(|req| req.contains(b_hash_prefix)), "{requests:?}");
    }

    // Case C: Baseline/contrast uncached root -> expands and fetches/builds B_tool.
    {
        let cache_dir = tempfile::tempdir().unwrap();
        let b_info_only: Vec<_> = all_infos.into_iter().filter(|pi| pi.store_path == b_out).collect();
        export_http_cache_fixture(&producer_bs, &producer_ds, cache_dir.path(), &b_info_only).await;
        let server = crate::test_support::StaticHttpServer::start(crate::test_support::collect_static_http_files(
            cache_dir.path(),
        ));
        let consumer_state = tempfile::tempdir().unwrap();
        let consumer_output = tempfile::tempdir().unwrap();
        let consumer_store =
            open_http_client_store(&server.base_url, consumer_state.path(), consumer_output.path()).await;
        let (consumer_mock, consumer_calls) = MockBuildService::new(MemoryBlobService::default());
        let mut consumer_builder = Builder::from_store_parts(
            consumer_store.into_builder_store_parts(),
            consumer_mock,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut consumer_kp = DerivationRegistry::default();
        let (b2, _) = crate::test_support::build_and_register("preflight-t1-tool", &[], &mut consumer_kp);
        let (r2, _) = crate::test_support::build_and_register("preflight-t1-app", &[(b2, "out")], &mut consumer_kp);
        let mut worker = Worker::new(1);
        worker.want(&r2, &consumer_kp, true).unwrap();
        let result = worker.run(&mut consumer_builder, &mut consumer_kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert_eq!(consumer_calls.lock().unwrap().len(), 1, "B_tool substituted, R_app built");
        let requests = server.requests.lock().unwrap().clone();
        let b_str = b_out.to_string();
        let b_hash_prefix = b_str.split('-').next().unwrap();
        assert!(requests.iter().any(|req| req.contains(b_hash_prefix)), "baseline must fetch B_tool: {requests:?}");
    }
}

// T2: Runtime-closure member materialization (transitive chain + sibling) without build-only deps
#[tokio::test]
async fn worker_preflight_materializes_runtime_closure_chain_and_sibling_without_build_deps() {
    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let mut kp = DerivationRegistry::default();
    let (b_tool, b_drv) = crate::test_support::build_and_register("preflight-t2-tool", &[], &mut kp);
    let (l2_drv_path, l2_drv) = crate::test_support::build_and_register("preflight-t2-l2", &[], &mut kp);
    let (l1_drv_path, l1_drv) = crate::test_support::build_and_register("preflight-t2-l1", &[], &mut kp);
    let (r_app, r_drv) = crate::test_support::build_and_register_multi(
        "preflight-t2-app",
        &["out", "lib"],
        &[(b_tool.clone(), "out")],
        &mut kp,
    );

    let b_out = b_drv.outputs["out"].path.clone().unwrap();
    let l2_out = l2_drv.outputs["out"].path.clone().unwrap();
    let l1_out = l1_drv.outputs["out"].path.clone().unwrap();
    let r_lib = r_drv.outputs["lib"].path.clone().unwrap();
    let r_out = r_drv.outputs["out"].path.clone().unwrap();

    let b_pi = make_signed_nar_path_info(&bs, b_out.clone(), &b_tool, vec![], b"build-only-tool").await;
    let l2_pi = make_signed_nar_path_info(&bs, l2_out.clone(), &l2_drv_path, vec![], b"runtime-l2").await;
    let l1_pi = make_signed_nar_path_info(&bs, l1_out.clone(), &l1_drv_path, vec![l2_out.clone()], b"runtime-l1").await;
    let r_lib_pi = make_signed_nar_path_info(&bs, r_lib.clone(), &r_app, vec![], b"root-sibling-lib").await;
    let r_out_pi =
        make_signed_nar_path_info(&bs, r_out.clone(), &r_app, vec![r_lib.clone(), l1_out.clone()], b"root-main-out")
            .await;

    let cache_dir = tempfile::tempdir().unwrap();
    export_http_cache_fixture(&bs, &ds, cache_dir.path(), &[b_pi, l2_pi, l1_pi, r_lib_pi, r_out_pi]).await;
    let server =
        crate::test_support::StaticHttpServer::start(crate::test_support::collect_static_http_files(cache_dir.path()));

    let consumer_state = tempfile::tempdir().unwrap();
    let consumer_output = tempfile::tempdir().unwrap();
    let consumer_store = open_http_client_store(&server.base_url, consumer_state.path(), consumer_output.path()).await;
    let mut consumer_builder = Builder::from_store_parts(
        consumer_store.into_builder_store_parts(),
        crate::test_support::PanicBuildService,
        test_keypair(),
        test_trusted_keys(),
        false,
        false,
    );

    let mut worker = Worker::new(1);
    worker.want_outputs(&r_app, &kp, true, Some(BTreeSet::from(["out".to_string()]))).unwrap();
    let result = worker.run(&mut consumer_builder, &mut kp).await.unwrap();
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert!(result.outcomes[0].cached);
    assert!(result.outcomes[0].outputs.contains_key("out"));
    assert!(result.outcomes[0].outputs.contains_key("lib"));
    assert!(consumer_builder.store.cached_node_for_path(&b_out).await.unwrap().is_none());
    assert!(consumer_builder.store.cached_node_for_path(&l1_out).await.unwrap().is_some());
    assert!(consumer_builder.store.cached_node_for_path(&l2_out).await.unwrap().is_some());
    assert!(consumer_builder.store.cached_node_for_path(&r_lib).await.unwrap().is_some());
    let out_dir = consumer_output.path().to_str().unwrap();
    assert!(!PathBuf::from(b_out.to_absolute_path_with_prefix(out_dir)).exists());
    assert!(PathBuf::from(r_out.to_absolute_path_with_prefix(out_dir)).exists());
    assert!(PathBuf::from(r_lib.to_absolute_path_with_prefix(out_dir)).exists());

    let requests = server.requests.lock().unwrap().clone();
    let b_str = b_out.to_string();
    let l1_str = l1_out.to_string();
    let l2_str = l2_out.to_string();
    assert!(!requests.iter().any(|req| req.contains(b_str.split('-').next().unwrap())));
    assert!(requests.iter().any(|req| req.contains(l1_str.split('-').next().unwrap())));
    assert!(requests.iter().any(|req| req.contains(l2_str.split('-').next().unwrap())));
}

// T3: Shared build-only dep also needed by an uncached second root (both arrival orders) +
// consumer depending directly on a deferred root
#[tokio::test]
async fn worker_preflight_shared_build_only_dep_with_second_uncached_root_both_orders() {
    for cached_first in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(crate::test_support::CountingPathInfoService::default());
        let mut kp = DerivationRegistry::default();
        let (b_shared, _) = crate::test_support::build_and_register("t3-shared-dep", &[], &mut kp);
        let (r_cached, r_cached_drv) =
            crate::test_support::build_and_register("t3-cached-root", &[(b_shared.clone(), "out")], &mut kp);
        let (r_uncached, _) =
            crate::test_support::build_and_register("t3-uncached-root", &[(b_shared.clone(), "out")], &mut kp);

        let r_cached_out = r_cached_drv.outputs["out"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), r_cached_out, &r_cached, vec![]).await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(2);
        if cached_first {
            worker.want(&r_cached, &kp, true).unwrap();
            worker.want(&r_uncached, &kp, true).unwrap();
        } else {
            worker.want(&r_uncached, &kp, true).unwrap();
            worker.want(&r_cached, &kp, true).unwrap();
        }
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(result.outcomes.len(), 2);
        assert_eq!(calls.lock().unwrap().len(), 2, "only b_shared and r_uncached build");
        let cached_outcome = result.outcomes.iter().find(|o| o.drv_path == r_cached).unwrap();
        let uncached_outcome = result.outcomes.iter().find(|o| o.drv_path == r_uncached).unwrap();
        assert!(cached_outcome.cached);
        assert!(!uncached_outcome.cached);
    }

    // Non-deferred consumer depending directly on a deferred Pending root before preflight runs.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (b_dep, _) = crate::test_support::build_and_register("t3-chain-b", &[], &mut kp);
        let (r_mid, r_mid_drv) = crate::test_support::build_and_register("t3-chain-mid", &[(b_dep, "out")], &mut kp);
        let (c_top, _) = crate::test_support::build_and_register("t3-chain-top", &[(r_mid.clone(), "out")], &mut kp);
        put_signed_worker_path_info(&bs, pis.as_ref(), r_mid_drv.outputs["out"].path.clone().unwrap(), &r_mid, vec![])
            .await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&r_mid, &kp, true).unwrap();
        worker.want(&c_top, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert_eq!(calls.lock().unwrap().len(), 1, "only c_top builds; b_dep skipped");
    }
}

// T4: Preflight miss, incomplete runtime closure fallback, failed shared dep propagation,
// and >16-dep deferred graph completion
#[tokio::test]
async fn worker_preflight_miss_and_incomplete_closure_fall_back_and_propagate_failed_dep() {
    // (a) Uncached root with cached dep -> preflight misses, expands dep, dep hits cache, root builds.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (b_dep, b_drv) = crate::test_support::build_and_register("t4a-dep", &[], &mut kp);
        let (root, _) = crate::test_support::build_and_register("t4a-root", &[(b_dep.clone(), "out")], &mut kp);
        put_signed_worker_path_info(&bs, pis.as_ref(), b_drv.outputs["out"].path.clone().unwrap(), &b_dep, vec![])
            .await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&root, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert_eq!(calls.lock().unwrap().len(), 1, "only root builds");
        assert!(!result.outcomes[0].cached);
    }

    // (b) Cached root with missing runtime closure member -> preflight misses, no premature export,
    // expands & builds dep + root.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (b_dep, _) = crate::test_support::build_and_register("t4b-dep", &[], &mut kp);
        let (root, root_drv) = crate::test_support::build_and_register("t4b-root", &[(b_dep, "out")], &mut kp);
        let root_out = root_drv.outputs["out"].path.clone().unwrap();
        let missing_runtime_ref = StorePath::from_name_and_digest_fixed("t4b-missing-rt", [81u8; 20]).unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), root_out, &root, vec![missing_runtime_ref]).await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&root, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert!(!result.outcomes[0].cached);
    }

    // (c) Already-failed shared dep must immediately fail deferred root when preflight misses.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (failing_mock, _) =
            crate::test_support::FailingMockBuildService::new(bs.clone(), vec!["t4c-bad-dep".to_string()]);
        let pis = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (bad_dep, _) = crate::test_support::build_and_register("t4c-bad-dep", &[], &mut kp);
        let (r_first, _) = crate::test_support::build_and_register("t4c-first", &[(bad_dep.clone(), "out")], &mut kp);
        let (r_second, _) = crate::test_support::build_and_register("t4c-second", &[(bad_dep, "out")], &mut kp);

        let mut builder = signed_worker_builder(bs, failing_mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&r_first, &kp, true).unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let r_second_entry = kp.get_by_drv_path(&r_second.to_absolute_path()).unwrap();
        let msg = EvalMessage {
            label: "t4c-second".into(),
            drv_path: r_second.clone(),
            new_entries: vec![(
                r_second.clone(),
                r_second_entry.hash_derivation_modulo,
                r_second_entry.derivation.as_ref().clone(),
                false,
                vec![],
                None,
            )],
        };
        let sender_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            tx.send(msg).await.unwrap();
        });
        let result = worker.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();
        sender_task.await.unwrap();
        assert_eq!(result.failed.len(), 2, "both roots must fail cleanly without deadlock: {:?}", result.failed);
    }

    // (d) >16 transitive deps under a deferred root missing preflight must not hit iteration limit.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let mut deps = Vec::new();
        for i in 0..20u32 {
            let (dep, _) = crate::test_support::build_and_register(&format!("t4d-dep-{i}"), &[], &mut kp);
            deps.push((dep, "out"));
        }
        let (root, _) = crate::test_support::build_and_register("t4d-wide-root", &deps, &mut kp);

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&root, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert_eq!(calls.lock().unwrap().len(), 21);
    }
}

// T5: Multi-output root: all-output default vs selected-output demand & reopen_for_demand
#[tokio::test]
async fn worker_preflight_multi_output_all_vs_selected_and_reopen_for_demand() {
    let mut kp = DerivationRegistry::default();
    let (b_dep, b_drv) = crate::test_support::build_and_register("t5-build-dep", &[], &mut kp);
    let (pkg, pkg_drv) =
        crate::test_support::build_and_register_multi("t5-pkg", &["out", "dev"], &[(b_dep.clone(), "out")], &mut kp);
    let b_out = b_drv.outputs["out"].path.clone().unwrap();
    let pkg_out = pkg_drv.outputs["out"].path.clone().unwrap();

    // (a) Unqualified root when only pkg:out cached -> preflight misses, expands B, rebuilds pkg.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        put_signed_worker_path_info(&bs, pis.as_ref(), pkg_out.clone(), &pkg, vec![]).await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&pkg, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert!(!result.outcomes[0].cached);
    }

    // (b) Selected want_outputs(Some({"out"})) when pkg:out cached -> preflight hits, 0 builds, 0 B
    // fetches.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let pis = Arc::new(crate::test_support::CountingPathInfoService::default());
        put_signed_worker_path_info(&bs, pis.as_ref(), pkg_out.clone(), &pkg, vec![]).await;

        let mut builder = signed_worker_builder(bs, crate::test_support::PanicBuildService, pis.clone(), temp.path());
        let mut worker = Worker::new(1);
        worker.want_outputs(&pkg, &kp, true, Some(BTreeSet::from(["out".to_string()]))).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty());
        assert!(result.outcomes[0].cached);
        assert_eq!(pis.get_count(&b_out), 0, "build-only dep must not be probed on preflight hit");
    }

    // (c) Reopen after preflight hit when late consumer widens demand from out to dev.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        put_signed_worker_path_info(&bs, pis.as_ref(), pkg_out, &pkg, vec![]).await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want_outputs(&pkg, &kp, true, Some(BTreeSet::from(["out".to_string()]))).unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let pkg_clone = pkg.clone();
        let tx_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            tx.send(EvalMessage {
                label: "widen-dev".into(),
                drv_path: pkg_clone,
                new_entries: vec![],
            })
            .await
            .unwrap();
        });
        // Note: EvalMessage calls want(..., true) which demands ALL outputs (out + dev).
        let result = worker.run_streaming(&mut builder, &mut kp, &mut rx).await.unwrap();
        tx_task.await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(result.outcomes.len(), 1, "upsert_build_outcome must yield 1 merged outcome");
        assert!(result.outcomes[0].outputs.contains_key("out"));
        assert!(result.outcomes[0].outputs.contains_key("dev"));
        assert_eq!(calls.lock().unwrap().len(), 2, "reopening expands b_dep and rebuilds pkg");
    }
}

// T6: Adversarial rejection (fail-closed Error::CacheVerification) vs untrusted/missing-blob miss
// fallback
#[tokio::test]
async fn worker_preflight_adversarial_rejection_fails_closed_and_untrusted_misses() {
    use crunch_store::ActionResultStore as _;

    let mut kp = DerivationRegistry::default();
    let (b_dep, _) = crate::test_support::build_and_register("t6-dep", &[], &mut kp);
    let (root, root_drv) = crate::test_support::build_and_register("t6-root", &[(b_dep, "out")], &mut kp);
    let root_out = root_drv.outputs["out"].path.clone().unwrap();

    // (a)-(d): Unsigned, untrusted signer, missing blob, corrupted signature -> miss & build fallback.
    for mode in ["unsigned", "untrusted-key", "missing-blob", "corrupted-sig"] {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        let node = if mode == "missing-blob" {
            snix_castore::Node::File {
                digest: blake3::hash(b"never-written-t6").as_bytes().into(),
                size: 16,
                executable: false,
            }
        } else {
            put_test_blob(&bs, b"t6-data").await
        };
        let mut info = snix_store::path_info::PathInfo {
            store_path: root_out.clone(),
            node,
            references: vec![],
            nar_size: 7,
            nar_sha256: [14u8; 32],
            signatures: vec![],
            deriver: Some(root.clone()),
            ca: None,
        };
        match mode {
            "unsigned" => {}
            "untrusted-key" => {
                let wrong_secret = ed25519_dalek::SigningKey::from_bytes(&[77u8; 32]);
                let wrong_key = nix_compat::narinfo::SigningKey::new("untrusted-t6".to_owned(), wrong_secret);
                crate::signing::sign_pathinfo_with_store_dir(&mut info, &wrong_key, nix_compat::store_path::STORE_DIR);
            }
            "missing-blob" => {
                crate::signing::sign_pathinfo_with_store_dir(
                    &mut info,
                    &test_keypair().signing_key,
                    nix_compat::store_path::STORE_DIR,
                );
            }
            "corrupted-sig" => {
                crate::signing::sign_pathinfo_with_store_dir(
                    &mut info,
                    &test_keypair().signing_key,
                    nix_compat::store_path::STORE_DIR,
                );
                crate::test_support::corrupt_signature_bytes(&mut info);
            }
            _ => unreachable!(),
        }
        pis.put(info).await.unwrap();

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&root, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "mode {mode} failed: {:?}", result.failed);
        assert!(!result.outcomes[0].cached, "mode {mode} must fall back to build");
        assert_eq!(calls.lock().unwrap().len(), 2, "mode {mode} must expand & build dep + root");
    }

    // (e): Conflicting signed IA ActionResultRecords -> fail closed with CacheVerification, 0 builds!
    {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let bs = MemoryBlobService::default();
        let seq_pis = Arc::new(crate::test_support::SequencePathInfoService::new());

        let node1 = put_test_blob(&bs, b"conflict-1").await;
        let mut info1 = snix_store::path_info::PathInfo {
            store_path: root_out.clone(),
            node: node1,
            references: vec![],
            nar_size: 10,
            nar_sha256: [21u8; 32],
            signatures: vec![],
            deriver: Some(root.clone()),
            ca: None,
        };
        crate::signing::sign_pathinfo_with_store_dir(
            &mut info1,
            &test_keypair().signing_key,
            nix_compat::store_path::STORE_DIR,
        );
        let node2 = put_test_blob(&bs, b"conflict-2").await;
        let mut info2 = snix_store::path_info::PathInfo {
            store_path: root_out.clone(),
            node: node2,
            references: vec![],
            nar_size: 10,
            nar_sha256: [22u8; 32],
            signatures: vec![],
            deriver: Some(root.clone()),
            ca: None,
        };
        crate::signing::sign_pathinfo_with_store_dir(
            &mut info2,
            &test_keypair().signing_key,
            nix_compat::store_path::STORE_DIR,
        );

        let rec1 = crate::action_result::signed_record_for_outputs(
            &root_drv,
            &BTreeMap::from([("out".to_owned(), info1.clone())]),
            nix_compat::store_path::STORE_DIR,
            crate::HermeticityMode::Practical,
            &test_keypair(),
        )
        .unwrap();
        let rec2 = crate::action_result::signed_record_for_outputs(
            &root_drv,
            &BTreeMap::from([("out".to_owned(), info2.clone())]),
            nix_compat::store_path::STORE_DIR,
            crate::HermeticityMode::Practical,
            &test_keypair(),
        )
        .unwrap();
        let local_ar = crunch_store::LocalActionResultStore::new(&state_dir);
        local_ar.publish(&rec1).await.unwrap();
        local_ar.publish(&rec2).await.unwrap();
        let action_ref = crate::action_result::action_ref_for_derivation(&root_drv, nix_compat::store_path::STORE_DIR);
        let lookup = local_ar.lookup(&action_ref).await.unwrap();
        assert_eq!(lookup.records.len(), 2);
        for rec in &lookup.records {
            if rec.record.result_ref == rec1.record.result_ref {
                seq_pis.push(info1.clone());
            } else {
                seq_pis.push(info2.clone());
            }
        }

        let mut builder = Builder::with_state_dir(
            Arc::new(bs),
            Arc::new(tmp_ds()),
            crate::test_support::PanicBuildService,
            seq_pis,
            temp.path().join("store"),
            Some(state_dir),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut worker = Worker::new(1);
        worker.want(&root, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.outcomes.is_empty());
        assert_eq!(result.failed.len(), 1);
        assert_eq!(result.failed[0].error_class, crate::BuildFailureClass::CacheVerification);
        assert_eq!(worker.registry.len(), 1, "build-only dep must never be expanded on fail-closed error");
    }
}

// T7: Ineligible lanes (CA, dynamic-plan, bound-plan, mutable workspace) expand deps up front
#[tokio::test]
async fn worker_preflight_ineligible_lanes_preserve_dependency_first_scheduling() {
    let mut kp = DerivationRegistry::default();
    let (b_dep, _) = crate::test_support::build_and_register("t7-dep", &[], &mut kp);

    // 1. Dynamic-plan producer root
    let (dyn_root, _) = crate::test_support::build_and_register("t7-dyn-root", &[(b_dep.clone(), "out")], &mut kp);
    kp.get_by_drv_path_mut(&dyn_root.to_absolute_path()).unwrap().dynamic_plan_outputs = vec!["out".to_string()];
    let mut w_dyn = Worker::new(1);
    w_dyn.want(&dyn_root, &kp, true).unwrap();
    assert!(w_dyn.deferred_root_keys.is_empty());
    assert!(w_dyn.registry.contains(&b_dep.to_absolute_path()));

    // 2. Mutable workspace root
    let mutable_policy = serde_json::to_string(&crate::WorkspacePolicy {
        mode: crate::WorkspaceMode::MutableSession,
        workspace_id: Some("t7-sess".to_string()),
        ..crate::WorkspacePolicy::default()
    })
    .unwrap();
    let mut mut_drv = Derivation {
        arguments: vec![],
        builder: "/bin/sh".into(),
        environment: BTreeMap::from([
            ("name".into(), "t7-mut-root".into()),
            ("out".into(), "".into()),
            (crate::WORKSPACE_POLICY_ENV.into(), mutable_policy.into()),
        ]),
        input_derivations: BTreeMap::from([(b_dep.clone(), BTreeSet::from(["out".to_string()]))]),
        input_sources: BTreeSet::new(),
        outputs: BTreeMap::from([("out".into(), nix_compat::derivation::Output {
            path: None,
            ca_hash: None,
        })]),
        system: "x86_64-linux".into(),
    };
    let mut_hdm = mut_drv.hash_derivation_modulo(|p| kp.get_hdm_by_drv_path(&p.to_absolute_path()).unwrap());
    mut_drv.calculate_output_paths("t7-mut-root", &mut_hdm).unwrap();
    let mut_root = mut_drv.calculate_derivation_path("t7-mut-root").unwrap();
    kp.insert(mut_root.clone(), mut_hdm, mut_drv, false, None);
    let mut w_mut = Worker::new(1);
    w_mut.want(&mut_root, &kp, true).unwrap();
    assert!(w_mut.deferred_root_keys.is_empty());
    assert!(w_mut.registry.contains(&b_dep.to_absolute_path()));

    // 3. CA dep -> IA consumer root
    let mut ca_dep_drv = Derivation {
        arguments: vec![],
        builder: "/bin/sh".into(),
        environment: BTreeMap::from([("name".into(), "t7-ca-dep".into()), ("out".into(), "".into())]),
        input_derivations: BTreeMap::new(),
        input_sources: BTreeSet::new(),
        outputs: BTreeMap::from([("out".into(), nix_compat::derivation::Output {
            path: None,
            ca_hash: None,
        })]),
        system: "x86_64-linux".into(),
    };
    let ca_hdm = ca_dep_drv.hash_derivation_modulo(|_| [0u8; 32]);
    ca_dep_drv.calculate_output_paths("t7-ca-dep", &ca_hdm).unwrap();
    for o in ca_dep_drv.outputs.values_mut() {
        o.path = None;
    }
    let ca_dep = ca_dep_drv.calculate_derivation_path("t7-ca-dep").unwrap();
    kp.insert(ca_dep.clone(), ca_hdm, ca_dep_drv, true, None);
    let (ca_consumer, _) =
        crate::test_support::build_and_register("t7-ca-consumer", &[(ca_dep.clone(), "out")], &mut kp);
    let mut w_ca = Worker::new(1);
    w_ca.want(&ca_consumer, &kp, true).unwrap();
    assert!(w_ca.deferred_root_keys.is_empty());
    assert!(w_ca.registry.contains(&ca_dep.to_absolute_path()));

    // 4. Bound-plan consumer root
    let (plan_prod, _) = crate::test_support::build_and_register_multi("t7-plan-prod", &["out", "plan"], &[], &mut kp);
    declare_native_plan_output(&mut kp, &plan_prod, "plan");
    let (bound_root, _) = register_bound_consumer(&mut kp, &plan_prod);
    let mut w_bound = Worker::new(1);
    w_bound.want(&bound_root, &kp, true).unwrap();
    assert!(w_bound.deferred_root_keys.is_empty());
    assert!(w_bound.registry.contains(&plan_prod.to_absolute_path()));
}

// T8: Watch retraction, cross-generation shared dep, and streaming cancellation during
// Pending/preflight
#[tokio::test]
async fn worker_preflight_watch_retraction_replacement_and_streaming_cancellation() {
    // (a) & (b): Watch gen 1 preflight-hits R1 (without expanding B1); gen 2 replaces R1 with
    // uncached R2 sharing B1 -> watch_retain_metadata preserves B1 and R2 builds B1 + R2 cleanly!
    // Also test pre-commit replacement of deferred R_uncommitted -> retracted cleanly.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, _) = MockBuildService::new(bs.clone());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pis = Arc::new(test_pis());
        let mut build_kp = DerivationRegistry::default();
        let (b1, b1_drv) = crate::test_support::build_and_register("t8-b1", &[], &mut build_kp);
        let (r1, r1_drv) = crate::test_support::build_and_register("t8-r1", &[(b1.clone(), "out")], &mut build_kp);
        let (r2, r2_drv) = crate::test_support::build_and_register("t8-r2", &[(b1.clone(), "out")], &mut build_kp);
        let (r_uncommitted, r_uncommitted_drv) =
            crate::test_support::build_and_register("t8-uncommitted", &[(b1.clone(), "out")], &mut build_kp);

        let r1_out = r1_drv.outputs["out"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), r1_out, &r1, vec![]).await;

        let b1_hdm = build_kp.get_hdm_by_drv_path(&b1.to_absolute_path()).unwrap();
        let r1_hdm = build_kp.get_hdm_by_drv_path(&r1.to_absolute_path()).unwrap();
        let r2_hdm = build_kp.get_hdm_by_drv_path(&r2.to_absolute_path()).unwrap();
        let r_uncommitted_hdm = build_kp.get_hdm_by_drv_path(&r_uncommitted.to_absolute_path()).unwrap();

        let mut builder = signed_worker_builder(
            bs,
            CancellableWatchMock {
                mock,
                calls: calls.clone(),
            },
            pis,
            temp.path(),
        );
        let mut watch_paths = DerivationRegistry::default();
        let (tx, mut updates) = mpsc::channel(8);
        let (events_tx, mut events) = mpsc::channel(8);

        // Gen 1: R1 (preflight hit, B1 unexpanded)
        tx.send(WatchWorkerUpdate {
            generation: 1,
            roots: vec![EvalMessage {
                label: "gen1".into(),
                drv_path: r1.clone(),
                new_entries: vec![
                    (b1.clone(), b1_hdm, b1_drv.clone(), false, vec![], None),
                    (r1.clone(), r1_hdm, r1_drv, false, vec![], None),
                ],
            }],
        })
        .await
        .unwrap();

        let mut worker = Worker::new(1);
        let controller = async move {
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => commit.send(()).unwrap(),
                other => panic!("unexpected gen 1 event: {other:?}"),
            }
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::Settled {
                    generation: 1,
                    outcomes,
                    failed,
                    ..
                }) => {
                    assert!(failed.is_empty());
                    assert_eq!(outcomes.len(), 1);
                    assert!(outcomes[0].cached);
                }
                other => panic!("unexpected gen 1 settled: {other:?}"),
            }

            // Gen 2: R_uncommitted (do NOT commit! Immediately supersede with Gen 3: R2 -> B1).
            tx.send(WatchWorkerUpdate {
                generation: 2,
                roots: vec![EvalMessage {
                    label: "gen2-uncommitted".into(),
                    drv_path: r_uncommitted.clone(),
                    new_entries: vec![(r_uncommitted, r_uncommitted_hdm, r_uncommitted_drv, false, vec![], None)],
                }],
            })
            .await
            .unwrap();
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => {
                    drop(commit); // Reject/supersede without dispatching preflight!
                }
                other => panic!("unexpected gen 2 event: {other:?}"),
            }

            // Gen 3: R2 (uncached, depends on B1)
            tx.send(WatchWorkerUpdate {
                generation: 3,
                roots: vec![EvalMessage {
                    label: "gen3".into(),
                    drv_path: r2.clone(),
                    new_entries: vec![(r2, r2_hdm, r2_drv, false, vec![], None)],
                }],
            })
            .await
            .unwrap();
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 3, commit }) => commit.send(()).unwrap(),
                other => panic!("unexpected gen 3 event: {other:?}"),
            }
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::Settled {
                    generation: 3,
                    outcomes,
                    failed,
                    ..
                }) => {
                    assert!(failed.is_empty(), "gen 3 failed: {failed:?}");
                    assert_eq!(outcomes.len(), 1);
                    assert!(!outcomes[0].cached);
                }
                other => panic!("unexpected gen 3 settled: {other:?}"),
            }
            drop(tx);
        };

        let (res, ()) =
            tokio::join!(worker.run_watch(&mut builder, &mut watch_paths, &mut updates, &events_tx), controller);
        res.unwrap();
        assert!(worker.deferred_root_keys.is_empty());
        assert!(worker.pending_preflight_roots.is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2, "only B1 and R2 built in gen 3");
    }

    // (c): run_streaming_cancellable cancelled while deferred root is Pending -> clean Failed
    // termination, 0 exports, 0 builds, no "unobserved scheduling state" error.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let pis = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (b_dep, _) = crate::test_support::build_and_register("t8c-dep", &[], &mut kp);
        let (root, root_drv) = crate::test_support::build_and_register("t8c-root", &[(b_dep, "out")], &mut kp);
        let root_out = root_drv.outputs["out"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), root_out.clone(), &root, vec![]).await;

        let mut builder = signed_worker_builder(bs, crate::test_support::PanicBuildService, pis, temp.path());
        let mut worker = Worker::new(1);
        worker.want(&root, &kp, true).unwrap();
        assert_eq!(worker.registry.get(&root.to_absolute_path()).unwrap().state, GoalState::Pending);

        let (cancel_tx, cancel_rx) = watch::channel(true);
        let (_eval_tx, mut eval_rx) = mpsc::channel(1);
        let result = worker
            .run_streaming_cancellable(&mut builder, &mut kp, &mut eval_rx, None, cancel_rx)
            .await
            .unwrap();
        drop(cancel_tx);
        assert!(result.outcomes.is_empty(), "cancelled preflight must accept 0 outcomes");
        assert_eq!(result.failed.len(), 1);
        let root_physical = PathBuf::from(root_out.to_absolute_path_with_prefix(temp.path().to_str().unwrap()));
        assert!(!root_physical.exists(), "cancelled preflight must not export root");
        assert!(worker.deferred_root_keys.is_empty());
        assert!(worker.pending_preflight_roots.is_empty());
    }
}

// T9: Already-satisfied root, diamond deferred expansion, and CausalTraceCollector validation
#[tokio::test]
async fn worker_preflight_satisfied_drvs_diamond_expansion_and_causal_trace() {
    // (a) Already-satisfied root skips preflight deferral.
    {
        let mut kp = DerivationRegistry::default();
        let (b_dep, _) = crate::test_support::build_and_register("t9a-dep", &[], &mut kp);
        let (root, _) = crate::test_support::build_and_register("t9a-root", &[(b_dep, "out")], &mut kp);
        let mut worker = Worker::new(1);
        worker.set_satisfied_drvs(BTreeSet::from([root.to_absolute_path()]));
        worker.want(&root, &kp, true).unwrap();
        assert!(worker.deferred_root_keys.is_empty());
    }

    // (b) & (c): Diamond deferred expansion + CausalTraceCollector on hit and miss.
    {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());
        let mut kp = DerivationRegistry::default();
        let (d_shared, _) = crate::test_support::build_and_register("t9-shared", &[], &mut kp);
        let (a_left, _) = crate::test_support::build_and_register("t9-left", &[(d_shared.clone(), "out")], &mut kp);
        let (c_right, _) = crate::test_support::build_and_register("t9-right", &[(d_shared, "out")], &mut kp);
        let (root_miss, _) =
            crate::test_support::build_and_register("t9-diamond-miss", &[(a_left, "out"), (c_right, "out")], &mut kp);
        let (hit_dep, _) = crate::test_support::build_and_register("t9-hit-dep", &[], &mut kp);
        let (root_hit, root_hit_drv) = crate::test_support::build_and_register("t9-hit", &[(hit_dep, "out")], &mut kp);
        put_signed_worker_path_info(
            &bs,
            pis.as_ref(),
            root_hit_drv.outputs["out"].path.clone().unwrap(),
            &root_hit,
            vec![],
        )
        .await;

        let mut builder = signed_worker_builder(bs, mock, pis, temp.path());
        let mut worker = Worker::new(2);
        worker.enable_causal_trace(nix_compat::store_path::STORE_DIR);
        worker.want(&root_hit, &kp, true).unwrap();
        worker.want(&root_miss, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();
        assert!(result.failed.is_empty(), "{:?}", result.failed);
        assert_eq!(result.outcomes.len(), 2);
        assert_eq!(calls.lock().unwrap().len(), 4, "d_shared + a_left + c_right + root_miss");
        let trace = worker.take_causal_trace().unwrap().unwrap();
        assert!(
            trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::CacheHit),
            "expected CacheHit in trace"
        );
        assert!(
            trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::CacheMiss),
            "expected CacheMiss in trace"
        );
    }
}

fn make_mutable_workspace_drv(
    name: &str,
    deps: &[(StorePath<String>, &str)],
    kp: &mut DerivationRegistry,
) -> (StorePath<String>, Derivation) {
    let mutable_policy = serde_json::to_string(&crate::WorkspacePolicy {
        mode: crate::WorkspaceMode::MutableSession,
        workspace_id: Some(format!("{name}-sess")),
        ..crate::WorkspacePolicy::default()
    })
    .unwrap();
    let mut input_derivations = BTreeMap::new();
    for (dp, on) in deps {
        input_derivations.entry(dp.clone()).or_insert_with(BTreeSet::new).insert((*on).to_string());
    }
    let mut drv = Derivation {
        arguments: vec![],
        builder: "/bin/sh".into(),
        environment: BTreeMap::from([
            ("name".into(), name.into()),
            ("out".into(), "".into()),
            (crate::WORKSPACE_POLICY_ENV.into(), mutable_policy.into()),
        ]),
        input_derivations,
        input_sources: BTreeSet::new(),
        outputs: BTreeMap::from([("out".into(), nix_compat::derivation::Output {
            path: None,
            ca_hash: None,
        })]),
        system: "x86_64-linux".into(),
    };
    let hdm = drv.hash_derivation_modulo(|p| kp.get_hdm_by_drv_path(&p.to_absolute_path()).unwrap());
    drv.calculate_output_paths(name, &hdm).unwrap();
    let drv_path = drv.calculate_derivation_path(name).unwrap();
    kp.insert(drv_path.clone(), hdm, drv.clone(), false, None);
    (drv_path, drv)
}

// T10a (probe_1): Uncommitted deferred root R1 demoted to non-root dependency of ineligible C
// settles cleanly in Gen 2 with b1 + r1 + c built and valid CausalTrace.
#[tokio::test]
async fn worker_preflight_watch_demoted_deferred_root_with_ineligible_waiter() {
    let temp = tempfile::tempdir().unwrap();
    let bs = MemoryBlobService::default();
    let (mock, _) = MockBuildService::new(bs.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let pis = Arc::new(test_pis());
    let mut build_kp = DerivationRegistry::default();
    let (b1, b1_drv) = crate::test_support::build_and_register("t10a-b1", &[], &mut build_kp);
    let (r1, r1_drv) = crate::test_support::build_and_register("t10a-r1", &[(b1.clone(), "out")], &mut build_kp);
    let (c, c_drv) = make_mutable_workspace_drv("t10a-c", &[(r1.clone(), "out")], &mut build_kp);
    assert!(crate::orchestrate::is_preflight_eligible_root(&r1, &build_kp));
    assert!(!crate::orchestrate::is_preflight_eligible_root(&c, &build_kp));

    let b1_hdm = build_kp.get_hdm_by_drv_path(&b1.to_absolute_path()).unwrap();
    let r1_hdm = build_kp.get_hdm_by_drv_path(&r1.to_absolute_path()).unwrap();
    let c_hdm = build_kp.get_hdm_by_drv_path(&c.to_absolute_path()).unwrap();

    let mut builder = signed_worker_builder(
        bs,
        CancellableWatchMock {
            mock,
            calls: calls.clone(),
        },
        pis,
        temp.path(),
    );
    let mut watch_paths = DerivationRegistry::default();
    let (tx, mut updates) = mpsc::channel(8);
    let (events_tx, mut events) = mpsc::channel(8);
    let mut worker = Worker::new(1);
    worker.enable_causal_trace(nix_compat::store_path::STORE_DIR);

    let b1_for_ctrl = b1.clone();
    let r1_for_ctrl = r1.clone();
    let c_for_ctrl = c.clone();
    let controller = async move {
        tx.send(WatchWorkerUpdate {
            generation: 1,
            roots: vec![
                EvalMessage {
                    label: "gen1-r1".into(),
                    drv_path: r1_for_ctrl.clone(),
                    new_entries: vec![
                        (b1_for_ctrl, b1_hdm, b1_drv, false, vec![], None),
                        (r1_for_ctrl, r1_hdm, r1_drv, false, vec![], None),
                    ],
                },
                EvalMessage {
                    label: "gen1-c".into(),
                    drv_path: c_for_ctrl.clone(),
                    new_entries: vec![(c_for_ctrl.clone(), c_hdm, c_drv, false, vec![], None)],
                },
            ],
        })
        .await
        .unwrap();

        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
            Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => drop(commit),
            other => panic!("unexpected gen 1 event: {other:?}"),
        }

        tx.send(WatchWorkerUpdate {
            generation: 2,
            roots: vec![EvalMessage {
                label: "gen2-c".into(),
                drv_path: c_for_ctrl.clone(),
                new_entries: vec![],
            }],
        })
        .await
        .unwrap();

        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
            Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit.send(()).unwrap(),
            other => panic!("unexpected gen 2 event: {other:?}"),
        }
        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
            Some(WatchWorkerEvent::Settled {
                generation: 2,
                outcomes,
                failed,
                ..
            }) => {
                assert!(failed.is_empty(), "gen 2 failed: {failed:?}");
                assert_eq!(outcomes.len(), 1);
                assert_eq!(outcomes[0].drv_path, c_for_ctrl);
                assert!(!outcomes[0].cached);
            }
            other => panic!("unexpected gen 2 settled: {other:?}"),
        }
        drop(tx);
    };

    let (res, ()) =
        tokio::join!(worker.run_watch(&mut builder, &mut watch_paths, &mut updates, &events_tx), controller);
    res.unwrap();
    assert!(worker.deferred_root_keys.is_empty());
    assert!(worker.pending_preflight_roots.is_empty());
    assert!(worker.registry.is_empty());
    assert_eq!(calls.load(Ordering::Relaxed), 3, "b1, r1, and c must all build");
    let trace = worker.take_causal_trace().unwrap().unwrap();
    for drv in [&b1, &r1, &c] {
        let hash = blake3::hash(drv.to_absolute_path().as_bytes()).to_hex().to_string();
        assert!(
            trace.records.iter().any(|r| {
                r.kind == mantle_causal_trace_core::ActionKind::Succeeded
                    && r.goal_blake3.as_deref() == Some(hash.as_str())
            }),
            "expected Succeeded trace record for {drv}"
        );
    }
    assert!(trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::DependencyReady));
}

// T10b (probe_1b): Uncommitted deferred root R1 demoted when BOTH R1 and C are
// preflight-eligible and C misses preflight in Gen 2 (both Gen 1 arrival orders).
#[tokio::test]
async fn worker_preflight_watch_demoted_deferred_root_both_eligible_misses() {
    for r1_first in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, _) = MockBuildService::new(bs.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let pis = Arc::new(test_pis());
        let mut build_kp = DerivationRegistry::default();
        let (b1, b1_drv) = crate::test_support::build_and_register("t10b-b1", &[], &mut build_kp);
        let (r1, r1_drv) = crate::test_support::build_and_register("t10b-r1", &[(b1.clone(), "out")], &mut build_kp);
        let (c, c_drv) = crate::test_support::build_and_register("t10b-c", &[(r1.clone(), "out")], &mut build_kp);
        assert!(crate::orchestrate::is_preflight_eligible_root(&r1, &build_kp));
        assert!(crate::orchestrate::is_preflight_eligible_root(&c, &build_kp));

        let b1_hdm = build_kp.get_hdm_by_drv_path(&b1.to_absolute_path()).unwrap();
        let r1_hdm = build_kp.get_hdm_by_drv_path(&r1.to_absolute_path()).unwrap();
        let c_hdm = build_kp.get_hdm_by_drv_path(&c.to_absolute_path()).unwrap();

        let mut builder = signed_worker_builder(
            bs,
            CancellableWatchMock {
                mock,
                calls: calls.clone(),
            },
            pis,
            temp.path(),
        );
        let mut watch_paths = DerivationRegistry::default();
        let (tx, mut updates) = mpsc::channel(8);
        let (events_tx, mut events) = mpsc::channel(8);
        let mut worker = Worker::new(1);
        worker.enable_causal_trace(nix_compat::store_path::STORE_DIR);

        let gen1_entries = vec![
            (b1.clone(), b1_hdm, b1_drv, false, vec![], None),
            (r1.clone(), r1_hdm, r1_drv, false, vec![], None),
            (c.clone(), c_hdm, c_drv, false, vec![], None),
        ];
        let mut gen1_roots = if r1_first {
            vec![
                EvalMessage {
                    label: "gen1-r1".into(),
                    drv_path: r1.clone(),
                    new_entries: vec![],
                },
                EvalMessage {
                    label: "gen1-c".into(),
                    drv_path: c.clone(),
                    new_entries: vec![],
                },
            ]
        } else {
            vec![
                EvalMessage {
                    label: "gen1-c".into(),
                    drv_path: c.clone(),
                    new_entries: vec![],
                },
                EvalMessage {
                    label: "gen1-r1".into(),
                    drv_path: r1.clone(),
                    new_entries: vec![],
                },
            ]
        };
        gen1_roots[0].new_entries = gen1_entries;
        let c_for_ctrl = c.clone();

        let controller = async move {
            tx.send(WatchWorkerUpdate {
                generation: 1,
                roots: gen1_roots,
            })
            .await
            .unwrap();
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => drop(commit),
                other => panic!("unexpected gen 1 event: {other:?}"),
            }

            tx.send(WatchWorkerUpdate {
                generation: 2,
                roots: vec![EvalMessage {
                    label: "gen2-c".into(),
                    drv_path: c_for_ctrl.clone(),
                    new_entries: vec![],
                }],
            })
            .await
            .unwrap();

            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit.send(()).unwrap(),
                other => panic!("unexpected gen 2 event: {other:?}"),
            }
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::Settled {
                    generation: 2,
                    outcomes,
                    failed,
                    ..
                }) => {
                    assert!(failed.is_empty(), "r1_first={r1_first} failed: {failed:?}");
                    assert_eq!(outcomes.len(), 1);
                    assert_eq!(outcomes[0].drv_path, c_for_ctrl);
                    assert!(!outcomes[0].cached);
                }
                other => panic!("unexpected gen 2 settled: {other:?}"),
            }
            drop(tx);
        };

        let (res, ()) =
            tokio::join!(worker.run_watch(&mut builder, &mut watch_paths, &mut updates, &events_tx), controller);
        res.unwrap();
        assert!(worker.deferred_root_keys.is_empty());
        assert!(worker.pending_preflight_roots.is_empty());
        assert!(worker.registry.is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 3, "b1, r1, and c must build (r1_first={r1_first})");
        let trace = worker.take_causal_trace().unwrap().unwrap();
        for drv in [&b1, &r1, &c] {
            let hash = blake3::hash(drv.to_absolute_path().as_bytes()).to_hex().to_string();
            assert!(
                trace.records.iter().any(|r| {
                    r.kind == mantle_causal_trace_core::ActionKind::Succeeded
                        && r.goal_blake3.as_deref() == Some(hash.as_str())
                }),
                "expected Succeeded trace record for {drv} (r1_first={r1_first})"
            );
        }
        assert!(trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::CacheMiss));
        assert!(trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::DependencyReady));
    }
}

// T10b (2-hop chain): Demoted chain C -> R2 -> R1 -> B1 settles cleanly across
// eligible ([r1, r2, c] / [c, r2, r1]) and ineligible C ([r1, r2, c]) cases.
#[tokio::test]
async fn worker_preflight_watch_demoted_deferred_root_two_hop_chain() {
    for (c_eligible, r1_first) in [(true, true), (true, false), (false, true)] {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, _) = MockBuildService::new(bs.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let pis = Arc::new(test_pis());
        let mut build_kp = DerivationRegistry::default();
        let (b1, b1_drv) = crate::test_support::build_and_register("t10b2-b1", &[], &mut build_kp);
        let (r1, r1_drv) = crate::test_support::build_and_register("t10b2-r1", &[(b1.clone(), "out")], &mut build_kp);
        let (r2, r2_drv) = crate::test_support::build_and_register("t10b2-r2", &[(r1.clone(), "out")], &mut build_kp);
        let (c, c_drv) = if c_eligible {
            crate::test_support::build_and_register("t10b2-c", &[(r2.clone(), "out")], &mut build_kp)
        } else {
            make_mutable_workspace_drv("t10b2-c", &[(r2.clone(), "out")], &mut build_kp)
        };
        assert!(crate::orchestrate::is_preflight_eligible_root(&r1, &build_kp));
        assert!(crate::orchestrate::is_preflight_eligible_root(&r2, &build_kp));
        assert_eq!(crate::orchestrate::is_preflight_eligible_root(&c, &build_kp), c_eligible);

        let b1_hdm = build_kp.get_hdm_by_drv_path(&b1.to_absolute_path()).unwrap();
        let r1_hdm = build_kp.get_hdm_by_drv_path(&r1.to_absolute_path()).unwrap();
        let r2_hdm = build_kp.get_hdm_by_drv_path(&r2.to_absolute_path()).unwrap();
        let c_hdm = build_kp.get_hdm_by_drv_path(&c.to_absolute_path()).unwrap();

        let mut builder = signed_worker_builder(
            bs,
            CancellableWatchMock {
                mock,
                calls: calls.clone(),
            },
            pis,
            temp.path(),
        );
        let mut watch_paths = DerivationRegistry::default();
        let (tx, mut updates) = mpsc::channel(8);
        let (events_tx, mut events) = mpsc::channel(8);
        let mut worker = Worker::new(1);
        worker.enable_causal_trace(nix_compat::store_path::STORE_DIR);

        let b1_r1_entries = vec![
            (b1.clone(), b1_hdm, b1_drv, false, vec![], None),
            (r1.clone(), r1_hdm, r1_drv, false, vec![], None),
            (r2.clone(), r2_hdm, r2_drv, false, vec![], None),
            (c.clone(), c_hdm, c_drv, false, vec![], None),
        ];
        let r1_msg = EvalMessage {
            label: "gen1-r1".into(),
            drv_path: r1.clone(),
            new_entries: vec![],
        };
        let r2_msg = EvalMessage {
            label: "gen1-r2".into(),
            drv_path: r2.clone(),
            new_entries: vec![],
        };
        let c_msg = EvalMessage {
            label: "gen1-c".into(),
            drv_path: c.clone(),
            new_entries: vec![],
        };
        let mut gen1_roots = if r1_first {
            vec![r1_msg, r2_msg, c_msg]
        } else {
            vec![c_msg, r2_msg, r1_msg]
        };
        gen1_roots[0].new_entries = b1_r1_entries;
        let c_for_ctrl = c.clone();

        let controller = async move {
            tx.send(WatchWorkerUpdate {
                generation: 1,
                roots: gen1_roots,
            })
            .await
            .unwrap();
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => drop(commit),
                other => panic!("unexpected gen 1 event: {other:?}"),
            }

            tx.send(WatchWorkerUpdate {
                generation: 2,
                roots: vec![EvalMessage {
                    label: "gen2-c".into(),
                    drv_path: c_for_ctrl.clone(),
                    new_entries: vec![],
                }],
            })
            .await
            .unwrap();

            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit.send(()).unwrap(),
                other => panic!("unexpected gen 2 event: {other:?}"),
            }
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::Settled {
                    generation: 2,
                    outcomes,
                    failed,
                    ..
                }) => {
                    assert!(failed.is_empty(), "c_eligible={c_eligible} r1_first={r1_first} failed: {failed:?}");
                    assert_eq!(outcomes.len(), 1);
                    assert_eq!(outcomes[0].drv_path, c_for_ctrl);
                    assert!(!outcomes[0].cached);
                }
                other => panic!("unexpected gen 2 settled: {other:?}"),
            }
            drop(tx);
        };

        let (res, ()) =
            tokio::join!(worker.run_watch(&mut builder, &mut watch_paths, &mut updates, &events_tx), controller);
        res.unwrap();
        assert!(worker.deferred_root_keys.is_empty());
        assert!(worker.pending_preflight_roots.is_empty());
        assert!(worker.registry.is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 4, "b1, r1, r2, and c must all build");
        let trace = worker.take_causal_trace().unwrap().unwrap();
        for drv in [&b1, &r1, &r2, &c] {
            let hash = blake3::hash(drv.to_absolute_path().as_bytes()).to_hex().to_string();
            assert!(
                trace.records.iter().any(|r| {
                    r.kind == mantle_causal_trace_core::ActionKind::Succeeded
                        && r.goal_blake3.as_deref() == Some(hash.as_str())
                }),
                "expected Succeeded trace record for {drv}"
            );
        }
        assert!(trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::DependencyReady));
    }
}

// T10c: Both R1 and C preflight-eligible (both [r1, c] and [c, r1] Gen 1 orders),
// C hits preflight in Gen 2 (0 BuildService calls, empty join_set on Settled),
// and Gen 3 re-adding [R1, C] builds b1 + r1 cleanly (2 calls) with valid CausalTrace.
#[tokio::test]
async fn worker_preflight_watch_demoted_root_skips_builds_on_consumer_hit_and_recovers_on_gen3_readd() {
    for r1_first in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, _) = MockBuildService::new(bs.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let pis = Arc::new(test_pis());
        let mut build_kp = DerivationRegistry::default();
        let (b1, b1_drv) = crate::test_support::build_and_register("t10c-b1", &[], &mut build_kp);
        let (r1, r1_drv) = crate::test_support::build_and_register("t10c-r1", &[(b1.clone(), "out")], &mut build_kp);
        let (c, c_drv) = crate::test_support::build_and_register("t10c-c", &[(r1.clone(), "out")], &mut build_kp);
        assert!(crate::orchestrate::is_preflight_eligible_root(&r1, &build_kp));
        assert!(crate::orchestrate::is_preflight_eligible_root(&c, &build_kp));

        let c_out = c_drv.outputs["out"].path.clone().unwrap();
        put_signed_worker_path_info(&bs, pis.as_ref(), c_out, &c, vec![]).await;

        let b1_hdm = build_kp.get_hdm_by_drv_path(&b1.to_absolute_path()).unwrap();
        let r1_hdm = build_kp.get_hdm_by_drv_path(&r1.to_absolute_path()).unwrap();
        let c_hdm = build_kp.get_hdm_by_drv_path(&c.to_absolute_path()).unwrap();

        let mut builder = signed_worker_builder(
            bs,
            CancellableWatchMock {
                mock,
                calls: calls.clone(),
            },
            pis,
            temp.path(),
        );
        let mut watch_paths = DerivationRegistry::default();
        let (tx, mut updates) = mpsc::channel(8);
        let (events_tx, mut events) = mpsc::channel(8);
        let mut worker = Worker::new(1);
        worker.enable_causal_trace(nix_compat::store_path::STORE_DIR);

        let gen1_entries = vec![
            (b1.clone(), b1_hdm, b1_drv, false, vec![], None),
            (r1.clone(), r1_hdm, r1_drv, false, vec![], None),
            (c.clone(), c_hdm, c_drv, false, vec![], None),
        ];
        let mut gen1_roots = if r1_first {
            vec![
                EvalMessage {
                    label: "gen1-r1".into(),
                    drv_path: r1.clone(),
                    new_entries: vec![],
                },
                EvalMessage {
                    label: "gen1-c".into(),
                    drv_path: c.clone(),
                    new_entries: vec![],
                },
            ]
        } else {
            vec![
                EvalMessage {
                    label: "gen1-c".into(),
                    drv_path: c.clone(),
                    new_entries: vec![],
                },
                EvalMessage {
                    label: "gen1-r1".into(),
                    drv_path: r1.clone(),
                    new_entries: vec![],
                },
            ]
        };
        gen1_roots[0].new_entries = gen1_entries;

        let calls_ctrl = calls.clone();
        let r1_for_ctrl = r1.clone();
        let c_for_ctrl = c.clone();
        let controller = async move {
            tx.send(WatchWorkerUpdate {
                generation: 1,
                roots: gen1_roots,
            })
            .await
            .unwrap();
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 1, commit }) => drop(commit),
                other => panic!("unexpected gen 1 event: {other:?}"),
            }

            tx.send(WatchWorkerUpdate {
                generation: 2,
                roots: vec![EvalMessage {
                    label: "gen2-c".into(),
                    drv_path: c_for_ctrl.clone(),
                    new_entries: vec![],
                }],
            })
            .await
            .unwrap();

            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 2, commit }) => commit.send(()).unwrap(),
                other => panic!("unexpected gen 2 event: {other:?}"),
            }
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::Settled {
                    generation: 2,
                    outcomes,
                    failed,
                    ..
                }) => {
                    assert!(failed.is_empty(), "r1_first={r1_first} gen 2 failed: {failed:?}");
                    assert_eq!(outcomes.len(), 1);
                    assert_eq!(outcomes[0].drv_path, c_for_ctrl);
                    assert!(outcomes[0].cached, "C must hit preflight in gen 2");
                    tokio::task::yield_now().await;
                    assert_eq!(
                        calls_ctrl.load(Ordering::Relaxed),
                        0,
                        "0 BuildService calls allowed when C hits preflight and R1 is demoted (r1_first={r1_first})"
                    );
                }
                other => panic!("unexpected gen 2 settled: {other:?}"),
            }

            tx.send(WatchWorkerUpdate {
                generation: 3,
                roots: vec![
                    EvalMessage {
                        label: "gen3-r1".into(),
                        drv_path: r1_for_ctrl.clone(),
                        new_entries: vec![],
                    },
                    EvalMessage {
                        label: "gen3-c".into(),
                        drv_path: c_for_ctrl.clone(),
                        new_entries: vec![],
                    },
                ],
            })
            .await
            .unwrap();

            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::CandidateReady { generation: 3, commit }) => commit.send(()).unwrap(),
                other => panic!("unexpected gen 3 event: {other:?}"),
            }
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.unwrap() {
                Some(WatchWorkerEvent::Settled {
                    generation: 3,
                    outcomes,
                    failed,
                    ..
                }) => {
                    assert!(failed.is_empty(), "r1_first={r1_first} gen 3 failed: {failed:?}");
                    assert_eq!(outcomes.len(), 2);
                    assert!(!outcomes.iter().find(|o| o.drv_path == r1_for_ctrl).unwrap().cached);
                    assert!(outcomes.iter().find(|o| o.drv_path == c_for_ctrl).unwrap().cached);
                }
                other => panic!("unexpected gen 3 settled: {other:?}"),
            }
            drop(tx);
        };

        let (res, ()) =
            tokio::join!(worker.run_watch(&mut builder, &mut watch_paths, &mut updates, &events_tx), controller);
        res.unwrap();
        assert!(worker.deferred_root_keys.is_empty());
        assert!(worker.pending_preflight_roots.is_empty());
        assert!(worker.registry.is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 2, "only b1 and r1 build in gen 3 (r1_first={r1_first})");
        let trace = worker.take_causal_trace().unwrap().unwrap();
        for drv in [&b1, &r1] {
            let hash = blake3::hash(drv.to_absolute_path().as_bytes()).to_hex().to_string();
            assert!(
                trace.records.iter().any(|r| {
                    r.kind == mantle_causal_trace_core::ActionKind::Succeeded
                        && r.goal_blake3.as_deref() == Some(hash.as_str())
                }),
                "expected Succeeded trace record for {drv} (r1_first={r1_first})"
            );
        }
        let c_hash = blake3::hash(c.to_absolute_path().as_bytes()).to_hex().to_string();
        assert!(trace.records.iter().any(|r| {
            r.kind == mantle_causal_trace_core::ActionKind::CacheHit
                && r.goal_blake3.as_deref() == Some(c_hash.as_str())
        }));
        assert!(trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::CacheMiss));
        assert!(trace.records.iter().any(|r| r.kind == mantle_causal_trace_core::ActionKind::DependencyReady));
    }
}

/// Test-only scheduler mutation helper for `#40` mutation check `(b)`:
/// drops the dependency wait edges on `root_drv_path` so it dispatches
/// without waiting for its upstream dependencies.
pub(crate) async fn run_with_dropped_wait_mutation<BServ>(
    root_drv_path: &StorePath<String>,
    builder: &mut Builder<BServ>,
    known_paths: &mut DerivationRegistry,
) -> Result<WorkerResult, Error>
where
    BServ: BuildService + 'static,
{
    let mut worker = Worker::new(1);
    worker.want(root_drv_path, known_paths, true)?;
    let root_key = root_drv_path.to_absolute_path();
    if let Some(goal) = worker.registry.get_mut(&root_key) {
        goal.waitees.clear();
        goal.state = GoalState::Pending;
        let _ = goal.inspect(Vec::new())?;
    }
    worker.enqueue_ready_goal(&root_key)?;
    worker.run(builder, known_paths).await
}

impl Worker {
    pub(crate) fn demanded_outputs_for(&self, drv_path: &StorePath<String>) -> Option<&BTreeSet<String>> {
        self.goal_demands.get(&drv_path.to_absolute_path())
    }
}

#[tokio::test]
async fn live_cpu_diagnostics_leave_derivation_identities_and_warm_cache_reuse_invariant() {
    use crate::action_result::action_ref_for_derivation;
    use crate::action_result::policy_refs_for_derivation;
    use crate::live_cpu::AllocatedCores;
    use crate::live_cpu::LiveCpuActivityClass;
    use crate::live_cpu::LiveCpuClassifierPolicy;
    use crate::rust_waits::request_identity;

    struct SampleEmittingService {
        calls: Arc<AtomicUsize>,
        blob_service: MemoryBlobService,
        tx: Arc<std::sync::Mutex<Option<mpsc::Sender<snix_build::buildservice::SandboxCpuSampleEvent>>>>,
    }

    #[async_trait::async_trait]
    impl BuildService for SampleEmittingService {
        async fn do_build(
            &self,
            request: snix_build::buildservice::BuildRequest,
        ) -> std::io::Result<snix_build::buildservice::BuildResult> {
            use snix_castore::blobservice::BlobService as _;
            use tokio::io::AsyncWriteExt as _;

            let count = self.calls.fetch_add(1, Ordering::Relaxed);
            let maybe_tx = self.tx.lock().unwrap().clone();
            if let Some(tx) = maybe_tx
                && let Some(ctx) = snix_build::buildservice::current_live_cpu_attempt_context()
            {
                let _ = tx.try_send(snix_build::buildservice::SandboxCpuSampleEvent {
                    attempt_id: u64::try_from(count).unwrap_or(0).saturating_add(1),
                    generation: ctx.generation,
                    attempt_label: ctx.attempt_label.clone(),
                    allocated_cores: 2,
                    observed_at_usec: 1_000_000,
                    kind: snix_build::buildservice::SandboxCpuSampleKind::Started {
                        scope: snix_build::buildservice::SandboxCpuScopeAvailability::OwnedAttemptCgroupV2 {
                            rel_path: "/user.slice/live-cpu-test".to_string(),
                        },
                    },
                });
                let _ = tx.try_send(snix_build::buildservice::SandboxCpuSampleEvent {
                    attempt_id: u64::try_from(count).unwrap_or(0).saturating_add(1),
                    generation: ctx.generation,
                    attempt_label: ctx.attempt_label.clone(),
                    allocated_cores: 2,
                    observed_at_usec: 1_000_000,
                    kind: snix_build::buildservice::SandboxCpuSampleKind::Sample {
                        cumulative_cpu_usec: 100_000,
                    },
                });
                let _ = tx.try_send(snix_build::buildservice::SandboxCpuSampleEvent {
                    attempt_id: u64::try_from(count).unwrap_or(0).saturating_add(1),
                    generation: ctx.generation,
                    attempt_label: ctx.attempt_label,
                    allocated_cores: 2,
                    observed_at_usec: 2_000_000,
                    kind: snix_build::buildservice::SandboxCpuSampleKind::Sample {
                        cumulative_cpu_usec: 1_800_000,
                    },
                });
            }
            let mut writer = self.blob_service.open_write().await;
            writer.write_all(b"live-cpu-output").await.unwrap();
            let digest = writer.close().await.unwrap();
            let outputs = request
                .outputs
                .iter()
                .map(|_| snix_build::buildservice::BuildOutput {
                    node: snix_castore::Node::File {
                        digest,
                        size: 15,
                        executable: false,
                    },
                    output_needles: BTreeSet::new(),
                })
                .collect();
            Ok(snix_build::buildservice::BuildResult {
                outputs,
                log: None,
                timing: None,
            })
        }
    }

    let store_dir = nix_compat::store_path::STORE_DIR;
    let out_sp = fake_sp("live-cpu-invariance-out");
    let mut drv = make_drv();
    drv.outputs.insert("out".to_string(), Output {
        path: Some(out_sp),
        ca_hash: None,
    });
    let action_ref_before = action_ref_for_derivation(&drv, store_dir);
    let policy_refs_before = policy_refs_for_derivation(&drv, store_dir, crate::HermeticityMode::Strict).unwrap();
    let profile = crate::ExecutionProfile::native_compatibility();
    let req = crate::derivation_to_build_request(
        &drv,
        &BTreeMap::new(),
        store_dir,
        &profile,
        crate::HermeticityMode::Strict,
        2,
    )
    .unwrap()
    .build_request;
    let req_id_before = request_identity(&req).unwrap();

    let bs = MemoryBlobService::default();
    let ds = tmp_ds();
    let pis = test_pis();
    let out_dir = tempfile::tempdir().unwrap();
    let keypair = test_keypair();
    let trusted = test_trusted_keys();
    let calls = Arc::new(AtomicUsize::new(0));

    let mut policy = LiveCpuClassifierPolicy::standard();
    policy.sustained_window_ms = 500;
    let mut worker1 = Worker::new(1);
    let tx = worker1.enable_live_cpu_diagnostics(policy, AllocatedCores::new(2).unwrap()).unwrap();
    let tx_slot = Arc::new(std::sync::Mutex::new(Some(tx)));

    let mut paths1 = DerivationRegistry::default();
    let drv_path = register_drv(&mut paths1, "live-cpu-invariance.drv", &drv);
    let mut builder = Builder::new(
        bs.clone(),
        ds,
        SampleEmittingService {
            calls: Arc::clone(&calls),
            blob_service: bs,
            tx: Arc::clone(&tx_slot),
        },
        pis,
        out_dir.path().to_path_buf(),
        store_dir,
        keypair,
        trusted,
        true,
        false,
    );
    worker1.want(&drv_path, &paths1, true).unwrap();
    let res1 = worker1.run(&mut builder, &mut paths1).await.unwrap();
    assert_eq!(res1.outcomes.len(), 1);
    assert!(!res1.outcomes[0].cached);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let diag = worker1.take_live_cpu_diagnostics().expect("live cpu diagnostics report");
    assert_eq!(diag.attempts.len(), 1);
    assert_eq!(diag.attempts[0].activity_class, LiveCpuActivityClass::Heavy);
    assert_eq!(diag.attempts[0].latest_cores_used_milli.map(|m| m.as_u32()), Some(1_700));
    assert_eq!(diag.attempts[0].retired_reason, Some(crate::live_cpu::LiveCpuRetirementReason::Completed));

    // Identities remain bitwise identical after enabling live CPU diagnostics.
    assert_eq!(action_ref_before, action_ref_for_derivation(&drv, store_dir));
    assert_eq!(
        policy_refs_before,
        policy_refs_for_derivation(&drv, store_dir, crate::HermeticityMode::Strict).unwrap()
    );
    assert_eq!(req_id_before, request_identity(&req).unwrap());

    // Second Worker without live CPU diagnostics reuses warm cache from first build!
    *tx_slot.lock().unwrap() = None;
    let mut worker2 = Worker::new(1);
    worker2.want(&drv_path, &paths1, true).unwrap();
    let res2 = worker2.run(&mut builder, &mut paths1).await.unwrap();
    assert_eq!(res2.outcomes.len(), 1);
    assert!(res2.outcomes[0].cached, "live CPU diagnostics must not alter cache reuse");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn live_cpu_diagnostics_retires_cancelled_watch_attempt_and_rejects_stale_generation() {
    use crate::live_cpu::AllocatedCores;
    use crate::live_cpu::AttemptGeneration;
    use crate::live_cpu::CumulativeCpuUsec;
    use crate::live_cpu::LiveCpuAttemptMeta;
    use crate::live_cpu::LiveCpuClassifierPolicy;
    use crate::live_cpu::LiveCpuIngestDisposition;
    use crate::live_cpu::LiveCpuRawMeasurement;
    use crate::live_cpu::LiveCpuSampleEvent;
    use crate::live_cpu::MonotonicTimestampUsec;

    let mut worker = Worker::new(1);
    worker.build_cancellations = Some(HashMap::new());
    let _tx = worker
        .enable_live_cpu_diagnostics(LiveCpuClassifierPolicy::standard(), AllocatedCores::new(4).unwrap())
        .unwrap();

    let drv_key = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-cancel-live-cpu.drv".to_string();
    let ctx1 = worker.prepare_live_cpu_attempt(&drv_key).unwrap();
    assert_eq!(ctx1.generation, 1);

    worker.watch_request_cancellation(std::slice::from_ref(&drv_key));

    // Stale sample from retired generation 1 must be rejected cleanly.
    let stale_event = LiveCpuSampleEvent {
        meta: LiveCpuAttemptMeta {
            attempt_id: 1,
            drv_key: drv_key.clone(),
            generation: AttemptGeneration::new(ctx1.generation).unwrap(),
            allocated_cores: AllocatedCores::new(4).unwrap(),
        },
        measurement: LiveCpuRawMeasurement::Sampled {
            observed_at_usec: MonotonicTimestampUsec::from_usec(2_000_000),
            cumulative_cpu_usec: CumulativeCpuUsec::from_usec(500_000),
        },
    };
    assert_eq!(worker.record_live_cpu_event(&stale_event), Some(LiveCpuIngestDisposition::StaleGenerationIgnored));

    // New generation 2 starts cleanly and never absorbs generation 1 samples.
    let ctx2 = worker.prepare_live_cpu_attempt(&drv_key).unwrap();
    assert_eq!(ctx2.generation, 2);
    assert_eq!(worker.record_live_cpu_event(&stale_event), Some(LiveCpuIngestDisposition::StaleGenerationIgnored));
}
