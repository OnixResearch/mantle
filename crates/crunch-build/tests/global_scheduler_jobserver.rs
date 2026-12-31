use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crunch_build::chunk_affinity::BuildPlacementDemand;
use crunch_build::chunk_affinity::ChunkTransferWeight;
use crunch_build::chunk_affinity::IneligibleBuilderReason;
use crunch_build::chunk_affinity::PLACEMENT_DECISION_SCHEMA;
use crunch_build::chunk_affinity::PlacementError;
use crunch_build::chunk_affinity::RemoteBuilderProfile;
use crunch_build::chunk_affinity::score_builder_placement;
use crunch_build::jobserver::DEFAULT_FIFO_PERMISSIONS;
use crunch_build::jobserver::JOBSERVER_TOKEN_BYTE;
use crunch_build::jobserver::JobserverMode;
use crunch_build::jobserver::JobserverPool;
use crunch_build::jobserver::MAKEFLAGS_FIFO_PREFIX;
use crunch_build::scheduling::GlobalAdmissionRequest;
use crunch_build::scheduling::GlobalBuildScheduler;
use crunch_build::scheduling::GlobalSchedulerLimits;
use crunch_build::scheduling::OperatorPolicyClass;
use crunch_build::scheduling::SchedulerError;
use crunch_build::scheduling::WorkKind;

fn chunk(seed: u8, compressed_bytes: u64) -> ChunkTransferWeight {
    ChunkTransferWeight {
        digest: [seed; 32],
        compressed_bytes,
    }
}

fn builder_profile(
    builder_id: &str,
    speed_factor_milli: u32,
    upload_bps: u64,
    download_bps: u64,
    estimated_queue_wait_ms: u64,
    features: &[&str],
    have_chunks: &[[u8; 32]],
) -> RemoteBuilderProfile {
    RemoteBuilderProfile {
        builder_id: builder_id.to_string(),
        max_jobs: 8,
        active_jobs: 0,
        queued_jobs: 0,
        estimated_queue_wait_ms,
        upload_bps,
        download_bps,
        speed_factor_milli,
        supported_features: features.iter().map(|s| (*s).to_string()).collect(),
        have_chunk_digests: have_chunks.iter().copied().collect(),
    }
}

fn admission_req(
    client_id: &str,
    priority_class: OperatorPolicyClass,
    requested_cores: u32,
    requested_memory_bytes: u64,
    work_kind: WorkKind,
) -> GlobalAdmissionRequest {
    GlobalAdmissionRequest {
        client_id: client_id.to_string(),
        priority_class,
        requested_cores,
        requested_memory_bytes,
        work_kind,
    }
}

#[cfg(unix)]
#[test]
fn jobserver_makeflags_format_and_modes() {
    let dir = tempfile::tempdir().unwrap();

    let implicit_pool = JobserverPool::create(dir.path(), 6).unwrap();
    let makeflags = implicit_pool.makeflags_value();
    assert!(makeflags.starts_with(MAKEFLAGS_FIFO_PREFIX));
    assert_eq!(makeflags, format!("--jobserver-auth=fifo:{}", implicit_pool.fifo_path().display()));
    assert_eq!(implicit_pool.total_slots(), 6);
    assert_eq!(implicit_pool.mode(), JobserverMode::ImplicitFirstToken);
    assert_eq!(implicit_pool.initial_fifo_tokens(), 5);

    let explicit_pool = JobserverPool::create_with_mode(
        dir.path(),
        6,
        JobserverMode::from_implicit_first_token(false),
        DEFAULT_FIFO_PERMISSIONS,
    )
    .unwrap();
    assert_eq!(explicit_pool.mode(), JobserverMode::ExplicitAllTokens);
    assert_eq!(explicit_pool.initial_fifo_tokens(), 6);

    let mut guards = Vec::new();
    while let Some(guard) = explicit_pool.try_acquire().unwrap() {
        assert_eq!(guard.token_bytes(), &[JOBSERVER_TOKEN_BYTE]);
        guards.push(guard);
    }
    assert_eq!(guards.len(), 6);
    assert_eq!(explicit_pool.active_guard_tokens(), 6);
    assert!(explicit_pool.try_acquire().unwrap().is_none());

    drop(guards);
    assert_eq!(explicit_pool.active_guard_tokens(), 0);
    let report = explicit_pool.inspect_health().unwrap();
    assert_eq!(report.expected, 6);
    assert_eq!(report.observed, 6);
    assert_eq!(report.repaired, 0);
    assert!(report.is_healthy());
}

#[cfg(unix)]
#[test]
fn jobserver_conserves_tokens_across_concurrent_threads() {
    let dir = tempfile::tempdir().unwrap();
    let total_slots = 8;
    let pool = Arc::new(
        JobserverPool::create_with_mode(
            dir.path(),
            total_slots,
            JobserverMode::ExplicitAllTokens,
            DEFAULT_FIFO_PERMISSIONS,
        )
        .unwrap(),
    );
    let in_use = Arc::new(AtomicUsize::new(0));
    let peak_in_use = Arc::new(AtomicUsize::new(0));
    let total_acquisitions = Arc::new(AtomicUsize::new(0));

    std::thread::scope(|scope| {
        for worker_idx in 0..16 {
            let pool = Arc::clone(&pool);
            let in_use = Arc::clone(&in_use);
            let peak_in_use = Arc::clone(&peak_in_use);
            let total_acquisitions = Arc::clone(&total_acquisitions);
            scope.spawn(move || {
                for iter in 0..40 {
                    let want = if (worker_idx + iter) % 5 == 0 { 2 } else { 1 };
                    let guard = loop {
                        let maybe = if want == 1 {
                            pool.try_acquire().unwrap()
                        } else {
                            pool.acquire_many(want).unwrap()
                        };
                        if let Some(g) = maybe {
                            break g;
                        }
                        std::thread::yield_now();
                    };
                    assert_eq!(guard.token_count(), want);
                    let current = in_use.fetch_add(want, Ordering::SeqCst) + want;
                    assert!(current <= total_slots, "concurrent tokens {current} exceeded pool capacity {total_slots}");
                    peak_in_use.fetch_max(current, Ordering::SeqCst);
                    total_acquisitions.fetch_add(1, Ordering::Relaxed);
                    std::thread::yield_now();
                    in_use.fetch_sub(want, Ordering::SeqCst);
                    drop(guard);
                }
            });
        }
    });

    assert_eq!(in_use.load(Ordering::SeqCst), 0);
    assert!(peak_in_use.load(Ordering::SeqCst) <= total_slots);
    assert_eq!(total_acquisitions.load(Ordering::Relaxed), 16 * 40);
    assert_eq!(pool.active_guard_tokens(), 0);

    let report = pool.inspect_health().unwrap();
    assert_eq!(report.expected, total_slots);
    assert_eq!(report.observed, total_slots);
    assert_eq!(report.repaired, 0);
    assert!(report.is_healthy());
}

#[cfg(unix)]
#[test]
fn jobserver_raii_guard_returns_tokens_even_on_panic() {
    let dir = tempfile::tempdir().unwrap();
    let pool =
        JobserverPool::create_with_mode(dir.path(), 4, JobserverMode::ExplicitAllTokens, DEFAULT_FIFO_PERMISSIONS)
            .unwrap();

    let single_panic = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let _guard = pool.try_acquire().unwrap().expect("token available");
        panic!("simulated single-slot worker panic");
    }));
    assert!(single_panic.is_err());

    let multi_panic = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let _guard = pool.acquire_many(3).unwrap().expect("3 tokens available");
        panic!("simulated multi-slot worker panic");
    }));
    assert!(multi_panic.is_err());

    assert_eq!(pool.active_guard_tokens(), 0);
    let report = pool.inspect_health().unwrap();
    assert_eq!(report.expected, 4);
    assert_eq!(report.observed, 4);
    assert_eq!(report.repaired, 0);

    let all_four = pool.acquire_many(4).unwrap().expect("all 4 tokens must be returned");
    assert_eq!(all_four.token_count(), 4);
    drop(all_four);
}

#[cfg(unix)]
#[test]
fn jobserver_reclaim_abandoned_tokens_never_oversubscribes_live_children_and_caps_at_capacity() {
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    // 6 total slots in ImplicitFirstToken mode -> 5 FIFO tokens; 0o660 for subuid group sharing.
    let pool = JobserverPool::create_with_mode(dir.path(), 6, JobserverMode::ImplicitFirstToken, 0o660).unwrap();
    assert_eq!(std::fs::metadata(pool.fifo_path()).unwrap().permissions().mode() & 0o777, 0o660);
    let held_by_parent = pool.try_acquire().unwrap().expect("parent guard acquired");

    // Child A is a LIVE external Make/Cargo process holding 1 token.
    let mut live_child_fifo = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pool.fifo_path())
        .unwrap();
    let mut live_child_token = [0_u8; 1];
    live_child_fifo.read_exact(&mut live_child_token).unwrap();
    assert_eq!(live_child_token, [JOBSERVER_TOKEN_BYTE]);

    // Child B opens the FIFO, consumes 2 tokens, and crashes without writing them back.
    {
        let mut crashed_child_fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pool.fifo_path())
            .unwrap();
        let mut leaked = [0_u8; 2];
        crashed_child_fifo.read_exact(&mut leaked).unwrap();
        assert_eq!(leaked, [JOBSERVER_TOKEN_BYTE; 2]);
    }

    // State: capacity = 5, active_guards = 1, live_child = 1, crashed_child = 2, observed in FIFO = 1.
    // Read-only inspect_health MUST NOT inject tokens (must not mistake live child for leaked).
    let inspect = pool.inspect_health().unwrap();
    assert_eq!(inspect.in_flight_guards, 1);
    assert_eq!(inspect.expected, 4);
    assert_eq!(inspect.observed, 1);
    assert_eq!(inspect.repaired, 0);
    assert!(!inspect.is_healthy());

    // Confirm FIFO still has exactly 1 byte (read-only inspection did not mutate it).
    assert_eq!(pool.inspect_health().unwrap().observed, 1);

    // Explicitly reclaim ONLY the 2 tokens belonging to reaped crashed child B.
    let reclaim_b = pool.reclaim_abandoned_tokens(2).unwrap();
    assert_eq!(reclaim_b.in_flight_guards, 1);
    assert_eq!(reclaim_b.expected, 4);
    assert_eq!(reclaim_b.observed, 1);
    assert_eq!(reclaim_b.repaired, 2);

    // Now FIFO has 1 + 2 = 3 bytes, live child still holds 1, parent holds 1 -> total = 5!
    assert_eq!(pool.inspect_health().unwrap().observed, 3);

    // Live child A finishes and writes its 1 token back cleanly -> FIFO now has 4 bytes.
    live_child_fifo.write_all(&live_child_token).unwrap();
    drop(live_child_fifo);
    let after_live_return = pool.inspect_health().unwrap();
    assert_eq!(after_live_return.expected, 4);
    assert_eq!(after_live_return.observed, 4);
    assert_eq!(after_live_return.repaired, 0);
    assert!(after_live_return.is_healthy());

    // Over-reporting dead_child_tokens MUST be capacity-capped at 0 when FIFO + guards == capacity!
    let over_report = pool.reclaim_abandoned_tokens(10).unwrap();
    assert_eq!(over_report.repaired, 0);
    assert_eq!(over_report.observed, 4);
    assert!(over_report.is_healthy());

    // Also test partial capacity cap: if 1 token is genuinely missing and caller over-reports 99,
    // reclaim_abandoned_tokens injects at most 1 so observed + guards + repaired <= capacity (5).
    {
        let mut crashed_c = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pool.fifo_path())
            .unwrap();
        let mut one = [0_u8; 1];
        crashed_c.read_exact(&mut one).unwrap();
    }
    let capped_report = pool.reclaim_abandoned_tokens(99).unwrap();
    assert_eq!(capped_report.observed, 3);
    assert_eq!(capped_report.in_flight_guards, 1);
    assert_eq!(capped_report.repaired, 1);
    assert_eq!(capped_report.observed + capped_report.in_flight_guards + capped_report.repaired, 5);

    // Releasing the parent guard restores exact 5 initial FIFO tokens (never 6+).
    drop(held_by_parent);
    let final_guard = pool.acquire_many(5).unwrap().expect("all 5 FIFO tokens available");
    assert_eq!(final_guard.token_count(), 5);
    assert!(pool.try_acquire().unwrap().is_none(), "pool must never be oversubscribed beyond capacity");
}

#[tokio::test]
async fn global_scheduler_enforces_all_resource_caps_and_prevents_oversubscription() {
    let limits = GlobalSchedulerLimits {
        max_jobs: 2,
        max_cores: 4,
        max_substitution_jobs: 2,
        max_memory_bytes: 1_024,
    };
    let scheduler = GlobalBuildScheduler::new(limits);

    // Build cap (max_jobs = 2), cores = 2 + 2 = 4, memory = 512 + 512 = 1024.
    let b1 = scheduler
        .try_acquire(&admission_req("client-a", OperatorPolicyClass::Ordinary, 2, 512, WorkKind::Build))
        .unwrap()
        .expect("first build admitted");
    let b2 = scheduler
        .try_acquire(&admission_req("client-b", OperatorPolicyClass::Ordinary, 2, 512, WorkKind::Build))
        .unwrap()
        .expect("second build admitted");

    // Third build rejected by try_acquire (max_jobs, max_cores, max_memory all full).
    assert!(
        scheduler
            .try_acquire(&admission_req("client-c", OperatorPolicyClass::Urgent, 1, 128, WorkKind::Build))
            .unwrap()
            .is_none()
    );

    // Zero-core/zero-memory substitution still fits under max_substitution_jobs = 2!
    let s1 = scheduler
        .try_acquire(&admission_req("client-d", OperatorPolicyClass::Ordinary, 0, 0, WorkKind::Substitution))
        .unwrap()
        .expect("first substitution admitted");
    let s2 = scheduler
        .try_acquire(&admission_req("client-e", OperatorPolicyClass::Ordinary, 0, 0, WorkKind::Substitution))
        .unwrap()
        .expect("second substitution admitted");
    // Third substitution blocked by max_substitution_jobs.
    assert!(
        scheduler
            .try_acquire(&admission_req("client-f", OperatorPolicyClass::Urgent, 0, 0, WorkKind::Substitution))
            .unwrap()
            .is_none()
    );

    let snap = scheduler.snapshot();
    assert_eq!(snap.active_jobs, 2);
    assert_eq!(snap.active_cores, 4);
    assert_eq!(snap.active_substitutions, 2);
    assert_eq!(snap.reserved_memory_bytes, 1_024);
    assert_eq!(snap.queued_waiters, 0);
    assert_eq!(snap.total_admitted, 4);
    assert_eq!(snap.total_rejected_oversized, 0);

    drop(b1);
    drop(b2);
    drop(s1);
    drop(s2);

    let empty = scheduler.snapshot();
    assert_eq!(empty.active_jobs, 0);
    assert_eq!(empty.active_cores, 0);
    assert_eq!(empty.active_substitutions, 0);
    assert_eq!(empty.reserved_memory_bytes, 0);
}

#[tokio::test]
async fn global_scheduler_rejects_oversized_requests_immediately_without_deadlock() {
    let scheduler = GlobalBuildScheduler::new(GlobalSchedulerLimits {
        max_jobs: 2,
        max_cores: 4,
        max_substitution_jobs: 0,
        max_memory_bytes: 2_048,
    });

    let too_many_cores = scheduler
        .acquire(admission_req("client-a", OperatorPolicyClass::Urgent, 5, 512, WorkKind::Build))
        .await;
    assert!(matches!(
        too_many_cores,
        Err(SchedulerError::ExceedsPoolCapacity {
            resource: "max_cores",
            requested: 5,
            capacity: 4,
        })
    ));

    let too_much_memory =
        scheduler.try_acquire(&admission_req("client-b", OperatorPolicyClass::Ordinary, 1, 4_096, WorkKind::Build));
    assert!(matches!(
        too_much_memory,
        Err(SchedulerError::ExceedsPoolCapacity {
            resource: "max_memory_bytes",
            requested: 4_096,
            capacity: 2_048,
        })
    ));

    let disabled_sub = scheduler
        .acquire(admission_req("client-c", OperatorPolicyClass::Ordinary, 0, 0, WorkKind::Substitution))
        .await;
    assert!(matches!(
        disabled_sub,
        Err(SchedulerError::ExceedsPoolCapacity {
            resource: "max_substitution_jobs",
            requested: 1,
            capacity: 0,
        })
    ));

    let snap = scheduler.snapshot();
    assert_eq!(snap.total_rejected_oversized, 3);
    assert_eq!(snap.total_admitted, 0);
    assert_eq!(snap.queued_waiters, 0);
}

#[tokio::test]
async fn global_scheduler_wakes_waiters_in_deterministic_priority_and_fifo_order() {
    let scheduler = GlobalBuildScheduler::new(GlobalSchedulerLimits {
        max_jobs: 1,
        max_cores: 4,
        max_substitution_jobs: 1,
        max_memory_bytes: 4_096,
    });

    // Occupy the single build slot.
    let holder = scheduler
        .acquire(admission_req("holder", OperatorPolicyClass::Ordinary, 4, 1_024, WorkKind::Build))
        .await
        .unwrap();

    let order = Arc::new(Mutex::new(Vec::<String>::new()));

    // Queue waiters in mixed priority order: Background, Ordinary-1, Urgent-1, Ordinary-2, Urgent-2.
    let specs = [
        ("bg-1", OperatorPolicyClass::Background),
        ("ord-1", OperatorPolicyClass::Ordinary),
        ("urg-1", OperatorPolicyClass::Urgent),
        ("ord-2", OperatorPolicyClass::Ordinary),
        ("urg-2", OperatorPolicyClass::Urgent),
    ];

    let mut handles = Vec::new();
    for (idx, (client, prio)) in specs.into_iter().enumerate() {
        let sched = scheduler.clone();
        let order = Arc::clone(&order);
        handles.push(tokio::spawn(async move {
            let lease = sched.acquire(admission_req(client, prio, 2, 512, WorkKind::Build)).await.unwrap();
            order.lock().unwrap().push(lease.client_id().to_string());
            // Hold briefly before releasing so each wakeup is serialized cleanly.
            tokio::task::yield_now().await;
            drop(lease);
        }));

        // Wait until this waiter is registered in the queue before enqueueing the next one
        // so arrival FIFO order within each priority class is deterministic.
        let expected_waiters = u32::try_from(idx + 1).unwrap();
        while scheduler.snapshot().queued_waiters < expected_waiters {
            tokio::task::yield_now().await;
        }
    }

    assert_eq!(scheduler.snapshot().queued_waiters, 5);
    drop(holder);

    for handle in handles {
        handle.await.unwrap();
    }

    let observed = order.lock().unwrap().clone();
    assert_eq!(observed, vec!["urg-1", "urg-2", "ord-1", "ord-2", "bg-1"]);
    let final_snap = scheduler.snapshot();
    assert_eq!(final_snap.active_jobs, 0);
    assert_eq!(final_snap.queued_waiters, 0);
    assert_eq!(final_snap.total_admitted, 6);
}

#[tokio::test]
async fn global_scheduler_prevents_oversubscription_under_concurrent_multi_client_storm() {
    let limits = GlobalSchedulerLimits {
        max_jobs: 3,
        max_cores: 6,
        max_substitution_jobs: 2,
        max_memory_bytes: 3_000,
    };
    let scheduler = GlobalBuildScheduler::new(limits);
    let mut handles = Vec::new();

    for idx in 0..24_u32 {
        let sched = scheduler.clone();
        handles.push(tokio::spawn(async move {
            let work_kind = if idx % 4 == 0 {
                WorkKind::Substitution
            } else {
                WorkKind::Build
            };
            let prio = match idx % 3 {
                0 => OperatorPolicyClass::Urgent,
                1 => OperatorPolicyClass::Ordinary,
                _ => OperatorPolicyClass::Background,
            };
            let cores = if work_kind == WorkKind::Substitution {
                1
            } else {
                (idx % 3) + 1
            };
            let mem = u64::from((idx % 3) + 1) * 500;
            let lease =
                sched.acquire(admission_req(&format!("session-{idx}"), prio, cores, mem, work_kind)).await.unwrap();

            let snap = sched.snapshot();
            assert!(snap.active_jobs <= limits.max_jobs);
            assert!(snap.active_cores <= limits.max_cores);
            assert!(snap.active_substitutions <= limits.max_substitution_jobs);
            assert!(snap.reserved_memory_bytes <= limits.max_memory_bytes);

            tokio::time::sleep(Duration::from_millis(2)).await;
            drop(lease);
        }));
    }

    for handle in handles {
        handle.await.unwrap();
    }

    let final_snap = scheduler.snapshot();
    assert_eq!(final_snap.active_jobs, 0);
    assert_eq!(final_snap.active_cores, 0);
    assert_eq!(final_snap.active_substitutions, 0);
    assert_eq!(final_snap.reserved_memory_bytes, 0);
    assert_eq!(final_snap.queued_waiters, 0);
    assert_eq!(final_snap.total_admitted, 24);
}

#[tokio::test]
async fn global_scheduler_cancelled_waiter_does_not_leak_capacity() {
    let scheduler = GlobalBuildScheduler::new(GlobalSchedulerLimits {
        max_jobs: 1,
        max_cores: 2,
        max_substitution_jobs: 1,
        max_memory_bytes: 1_024,
    });

    let holder = scheduler
        .acquire(admission_req("holder", OperatorPolicyClass::Ordinary, 2, 1_024, WorkKind::Build))
        .await
        .unwrap();

    // Start an urgent waiter and cancel it via timeout while blocked.
    let timed_out = tokio::time::timeout(
        Duration::from_millis(15),
        scheduler.acquire(admission_req("cancelled", OperatorPolicyClass::Urgent, 2, 1_024, WorkKind::Build)),
    )
    .await;
    assert!(timed_out.is_err());
    assert_eq!(scheduler.snapshot().queued_waiters, 0);

    // Next waiter succeeds promptly when holder drops.
    let sched = scheduler.clone();
    let waiter = tokio::spawn(async move {
        sched
            .acquire(admission_req("survivor", OperatorPolicyClass::Background, 2, 1_024, WorkKind::Build))
            .await
            .unwrap()
    });
    while scheduler.snapshot().queued_waiters < 1 {
        tokio::task::yield_now().await;
    }
    drop(holder);
    let survivor_lease = waiter.await.unwrap();
    assert_eq!(survivor_lease.client_id(), "survivor");
    drop(survivor_lease);
    assert_eq!(scheduler.snapshot().active_jobs, 0);
}

#[test]
fn chunk_affinity_warm_builder_beats_faster_cold_builder_when_upload_dominates() {
    let c1 = chunk(1, 50_000_000); // 50 MB
    let c2 = chunk(2, 50_000_000); // 50 MB
    let demand = BuildPlacementDemand {
        goal_key: "drv:/nix/store/aaaa-heavy-rust-crate.drv".to_string(),
        required_features: BTreeSet::from(["kvm".to_string()]),
        input_chunks: vec![c1, c2],
        estimated_base_run_ms: 4_000,
        estimated_output_compressed_bytes: 1_000_000, // 1 MB
    };

    // Cold builder is 2x faster CPU, 0 queue wait, 10 MB/s upload -> ship = 10_000ms, run = 2_000ms,
    // copy_back = 100ms -> total = 12_100ms.
    let fast_cold = builder_profile("builder-fast-cold", 2_000, 10_000_000, 10_000_000, 0, &["kvm"], &[]);
    // Warm builder is 1x CPU, has both chunks cached -> ship = 0ms, run = 4_000ms, copy_back = 100ms ->
    // total = 4_100ms.
    let warm_slower =
        builder_profile("builder-warm-slower", 1_000, 10_000_000, 10_000_000, 0, &["kvm"], &[c1.digest, c2.digest]);

    let decision = score_builder_placement(&demand, &[fast_cold, warm_slower]).unwrap();
    assert_eq!(decision.schema, PLACEMENT_DECISION_SCHEMA);
    assert_eq!(decision.selected_builder_id, "builder-warm-slower");
    assert_eq!(decision.ranked.len(), 2);

    let warm_score = &decision.ranked[0];
    assert_eq!(warm_score.missing_input_bytes, 0);
    assert_eq!(warm_score.cached_input_bytes, 100_000_000);
    assert_eq!(warm_score.cached_chunk_count, 2);
    assert_eq!(warm_score.ship_ms, 0);
    assert_eq!(warm_score.run_ms, 4_000);
    assert_eq!(warm_score.copy_back_ms, 100);
    assert_eq!(warm_score.total_cost_ms, 4_100);

    let cold_score = &decision.ranked[1];
    assert_eq!(cold_score.missing_input_bytes, 100_000_000);
    assert_eq!(cold_score.ship_ms, 10_000);
    assert_eq!(cold_score.run_ms, 2_000);
    assert_eq!(cold_score.copy_back_ms, 100);
    assert_eq!(cold_score.total_cost_ms, 12_100);

    // Redacted evidence never exposes raw goal key or builder IDs.
    let evidence_json = serde_json::to_string(&decision.evidence).unwrap();
    assert!(!evidence_json.contains("heavy-rust-crate"));
    assert!(!evidence_json.contains("builder-warm-slower"));
    assert!(!evidence_json.contains("builder-fast-cold"));
    assert_eq!(decision.evidence.eligible_builder_count, 2);
    assert_eq!(decision.evidence.rejected_builder_count, 0);
}

#[test]
fn chunk_affinity_verifies_pipelined_max_wait_ship_formula() {
    let c1 = chunk(10, 5_000_000); // 5 MB
    let demand = BuildPlacementDemand {
        goal_key: "drv:pipeline-check".to_string(),
        required_features: BTreeSet::new(),
        input_chunks: vec![c1],
        estimated_base_run_ms: 2_000,
        estimated_output_compressed_bytes: 2_000_000, // 2 MB
    };

    // Case A: queue_wait (3000ms) > ship_ms (500ms) -> pipelined = 3000ms, run = 2000ms, copy_back =
    // 200ms -> total = 5200ms.
    let queue_dominated = builder_profile("queue-dom", 1_000, 10_000_000, 10_000_000, 3_000, &[], &[]);
    // Case B: ship_ms (5000ms) > queue_wait (1500ms) -> pipelined = 5000ms, run = 1000ms, copy_back =
    // 200ms -> total = 6200ms.
    let ship_dominated = builder_profile("ship-dom", 2_000, 1_000_000, 10_000_000, 1_500, &[], &[]);

    let decision = score_builder_placement(&demand, &[ship_dominated, queue_dominated]).unwrap();
    assert_eq!(decision.selected_builder_id, "queue-dom");

    let first = &decision.ranked[0];
    assert_eq!(first.estimated_queue_wait_ms, 3_000);
    assert_eq!(first.ship_ms, 500);
    assert_eq!(first.pipelined_wait_and_ship_ms, 3_000);
    assert_eq!(first.run_ms, 2_000);
    assert_eq!(first.copy_back_ms, 200);
    assert_eq!(first.total_cost_ms, 5_200);

    let second = &decision.ranked[1];
    assert_eq!(second.estimated_queue_wait_ms, 1_500);
    assert_eq!(second.ship_ms, 5_000);
    assert_eq!(second.pipelined_wait_and_ship_ms, 5_000);
    assert_eq!(second.run_ms, 1_000);
    assert_eq!(second.copy_back_ms, 200);
    assert_eq!(second.total_cost_ms, 6_200);
}

#[test]
fn chunk_affinity_deterministic_tie_breaking_and_feature_filtering() {
    let c1 = chunk(42, 1_000_000); // 1 MB
    let demand = BuildPlacementDemand {
        goal_key: "drv:tie-break".to_string(),
        required_features: BTreeSet::from(["big-parallel".to_string(), "kvm".to_string()]),
        input_chunks: vec![c1],
        estimated_base_run_ms: 1_000,
        estimated_output_compressed_bytes: 0,
    };

    // Missing `big-parallel` feature -> filtered out.
    let missing_feature =
        builder_profile("aaa-missing-feature", 4_000, 100_000_000, 100_000_000, 0, &["kvm"], &[c1.digest]);

    // Tie on total_cost_ms == 2000ms:
    // - `zeta-warm`: queue_wait = 1000ms, ship = 0ms (cached), run = 1000ms -> total = 2000ms,
    //   missing_bytes = 0.
    // - `alpha-cold`: queue_wait = 0ms, ship = 1000ms (1MB @ 1MB/s), run = 1000ms -> total = 2000ms,
    //   missing_bytes = 1_000_000.
    // - `beta-warm`: identical to `zeta-warm` -> loses/wins on `builder_id` ("beta-warm" <
    //   "zeta-warm").
    let zeta_warm =
        builder_profile("zeta-warm", 1_000, 1_000_000, 1_000_000, 1_000, &["kvm", "big-parallel"], &[c1.digest]);
    let beta_warm =
        builder_profile("beta-warm", 1_000, 1_000_000, 1_000_000, 1_000, &["kvm", "big-parallel"], &[c1.digest]);
    let alpha_cold = builder_profile("alpha-cold", 1_000, 1_000_000, 1_000_000, 0, &["kvm", "big-parallel"], &[]);

    let forward = score_builder_placement(&demand, &[
        missing_feature.clone(),
        zeta_warm.clone(),
        alpha_cold.clone(),
        beta_warm.clone(),
    ])
    .unwrap();
    let reversed =
        score_builder_placement(&demand, &[beta_warm, alpha_cold, zeta_warm, missing_feature.clone()]).unwrap();

    // Permutation-invariant exact ranking and evidence digest.
    assert_eq!(forward, reversed);
    let order: Vec<&str> = forward.ranked.iter().map(|s| s.builder_id.as_str()).collect();
    assert_eq!(order, vec!["beta-warm", "zeta-warm", "alpha-cold"]);
    assert_eq!(forward.rejected.len(), 1);
    assert_eq!(forward.rejected[0].reason, IneligibleBuilderReason::MissingRequiredFeatures { missing_count: 1 });

    // When only ineligible builders exist, return NoEligibleBuilder with rejection evidence.
    let err = score_builder_placement(&demand, &[missing_feature]).unwrap_err();
    assert!(matches!(err, PlacementError::NoEligibleBuilder { total_builders: 1, .. }));
}
