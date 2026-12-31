//! End-to-end Unix-socket integration tests for `SlotFairness::FewestHeldFirst`.
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crunch_rust_cache_core::slots::SLOT_POLICY_SCHEMA;
use crunch_rust_cache_core::slots::SlotDecision;
use crunch_rust_cache_core::slots::SlotFairness;
use crunch_rust_cache_core::slots::SlotPolicy;
use crunch_rust_cache_core::slots::SlotReceipt;
use crunch_rust_cache_core::slots::SlotStats;
use crunch_rustc_wrapper::read_frame;
use crunch_rustc_wrapper::slots::SLOT_FRAME_BYTES;
use crunch_rustc_wrapper::slots::SlotAcquireRequest;
use crunch_rustc_wrapper::slots::SlotAuthority;
use crunch_rustc_wrapper::slots::SlotClientOutcome;
use crunch_rustc_wrapper::slots::SlotLease;
use crunch_rustc_wrapper::slots::acquire_slot;

fn fewest_held_policy(total_slots: u32, per_build_max: u32) -> SlotPolicy {
    SlotPolicy {
        schema: SLOT_POLICY_SCHEMA.to_string(),
        total_slots,
        per_build_max,
        total_queue: 32,
        per_build_queue: 16,
        wait_timeout_ms: 5_000,
        fairness: SlotFairness::FewestHeldFirst,
    }
}

fn spawn_slot_daemon(
    root: &Path,
    policy: SlotPolicy,
    connections: u32,
) -> (Arc<SlotAuthority>, PathBuf, thread::JoinHandle<()>, mpsc::Receiver<SlotReceipt>) {
    let socket_path = root.join("fewest-held-slots.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let (sink_tx, receipts_rx) = mpsc::channel();
    let authority = Arc::new(
        SlotAuthority::with_receipt_sink(
            policy,
            Arc::new(move |receipt| {
                let _ = sink_tx.send(receipt.clone());
            }),
        )
        .unwrap(),
    );
    let server_authority = Arc::clone(&authority);
    let server = thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..connections {
            let (mut stream, _) = listener.accept().unwrap();
            let authority = Arc::clone(&server_authority);
            workers.push(thread::spawn(move || {
                let request: SlotAcquireRequest = read_frame(&mut stream, SLOT_FRAME_BYTES).unwrap();
                // Abrupt client disconnects legitimately fail final receipt writes.
                let _ = authority.handle_connection(&mut stream, request);
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
    });
    (authority, socket_path, server, receipts_rx)
}

fn acquire_granted(socket: &Path, build_id: &str) -> SlotLease {
    match acquire_slot(socket, build_id, Duration::from_secs(5)) {
        SlotClientOutcome::Granted(lease) => lease,
        SlotClientOutcome::Degraded(degraded) => {
            panic!("expected granted slot for {build_id}, got degraded: {degraded:?}");
        }
    }
}

fn await_occupancy(authority: &SlotAuthority, expected: (u32, u32)) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while authority.occupancy().unwrap() != expected {
        assert!(
            Instant::now() < deadline,
            "occupancy did not reach {expected:?}; current={:?}",
            authority.occupancy().unwrap()
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn configure_probe_preempts_six_queued_heavy_waiters_immediately() {
    let root = tempfile::tempdir().unwrap();
    // 4 initial heavy + 6 queued heavy + 1 configure-probe = 11 connections.
    let (authority, socket, server, receipts) = spawn_slot_daemon(root.path(), fewest_held_policy(4, 4), 11);

    // Step 1: Heavy build "heavy-j16" fills all 4 slots.
    let mut heavy_active = Vec::new();
    for _ in 0..4 {
        let lease = acquire_granted(&socket, "heavy-j16");
        assert_eq!(lease.grant_receipt.fairness, SlotFairness::FewestHeldFirst);
        heavy_active.push(lease);
    }
    assert_eq!(authority.stats().unwrap(), SlotStats {
        active_slots: 4,
        queued_requests: 0,
        active_builds: 1,
        max_held_by_single_build: 4,
    });

    // Step 2: Queue 6 additional waiters for "heavy-j16" and wait until all 6 are queued.
    let (heavy_waiter_tx, heavy_waiter_rx) = mpsc::channel();
    let mut heavy_waiter_threads = Vec::new();
    for idx in 0..6 {
        let socket = socket.clone();
        let tx = heavy_waiter_tx.clone();
        heavy_waiter_threads.push(thread::spawn(move || {
            let lease = acquire_granted(&socket, "heavy-j16");
            tx.send((idx, lease)).unwrap();
        }));
    }
    await_occupancy(&authority, (4, 6));

    // Step 3: Serial probe build "configure-probe" (holding 0 slots) arrives AFTER all 6 heavy waiters.
    let (probe_tx, probe_rx) = mpsc::channel();
    let probe_socket = socket.clone();
    let probe_thread = thread::spawn(move || {
        let lease = acquire_granted(&probe_socket, "configure-probe");
        probe_tx.send(lease).unwrap();
    });
    await_occupancy(&authority, (4, 7));
    assert!(matches!(heavy_waiter_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert!(matches!(probe_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // Step 4: Release 1 slot from "heavy-j16" -> "configure-probe" MUST be granted
    // immediately ahead of all 6 queued "heavy-j16" waiters.
    assert_eq!(heavy_active.pop().unwrap().release().unwrap().decision, SlotDecision::Released);
    let probe_lease = probe_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(probe_lease.grant_receipt.build_id, "configure-probe");
    assert_eq!(probe_lease.grant_receipt.fairness, SlotFairness::FewestHeldFirst);
    assert!(matches!(heavy_waiter_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert_eq!(authority.stats().unwrap(), SlotStats {
        active_slots: 4,
        queued_requests: 6,
        active_builds: 2,
        max_held_by_single_build: 3,
    });

    // Step 5: Release probe and remaining heavy leases, draining all 6 queued heavy waiters cleanly.
    assert_eq!(probe_lease.release().unwrap().decision, SlotDecision::Released);
    for lease in heavy_active {
        assert_eq!(lease.release().unwrap().decision, SlotDecision::Released);
    }
    for _ in 0..6 {
        let (_idx, lease) = heavy_waiter_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(lease.grant_receipt.build_id, "heavy-j16");
        assert_eq!(lease.release().unwrap().decision, SlotDecision::Released);
    }

    probe_thread.join().unwrap();
    for handle in heavy_waiter_threads {
        handle.join().unwrap();
    }
    server.join().unwrap();
    assert_eq!(authority.stats().unwrap(), SlotStats {
        active_slots: 0,
        queued_requests: 0,
        active_builds: 0,
        max_held_by_single_build: 0,
    });

    let all_receipts: Vec<_> = receipts.try_iter().collect();
    assert!(all_receipts.iter().all(|r| r.fairness == SlotFairness::FewestHeldFirst));
    let granted_order: Vec<_> = all_receipts
        .iter()
        .filter(|r| r.decision == SlotDecision::Granted)
        .map(|r| r.build_id.as_str())
        .collect();
    assert_eq!(granted_order, vec![
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "configure-probe",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
    ]);
}

#[test]
fn abrupt_client_socket_drop_reclaims_slot_and_grants_fewest_held_waiter() {
    let root = tempfile::tempdir().unwrap();
    // 4 initial heavy + 3 queued heavy + 1 zero-slot probe = 8 connections.
    let (authority, socket, server, receipts) = spawn_slot_daemon(root.path(), fewest_held_policy(4, 4), 8);

    let mut dropped_lease = acquire_granted(&socket, "heavy-j16");
    let mut command = Command::new("/bin/sleep");
    command.arg("30");
    let mut child = dropped_lease.spawn(&mut command).unwrap();
    drop(command);

    let mut heavy_active = Vec::new();
    for _ in 0..3 {
        heavy_active.push(acquire_granted(&socket, "heavy-j16"));
    }
    await_occupancy(&authority, (4, 0));

    let (heavy_q_tx, heavy_q_rx) = mpsc::channel();
    let mut heavy_waiters = Vec::new();
    for _ in 0..3 {
        let socket = socket.clone();
        let tx = heavy_q_tx.clone();
        heavy_waiters.push(thread::spawn(move || {
            tx.send(acquire_granted(&socket, "heavy-j16")).unwrap();
        }));
    }
    await_occupancy(&authority, (4, 3));

    let (probe_tx, probe_rx) = mpsc::channel();
    let probe_socket = socket.clone();
    let probe_waiter = thread::spawn(move || {
        probe_tx.send(acquire_granted(&probe_socket, "probe-after-drop")).unwrap();
    });
    await_occupancy(&authority, (4, 4));

    // Simulate abrupt driver crash: drop the lease socket without sending RELEASE.
    drop(dropped_lease);

    // Daemon must kill the owned child group, reclaim the slot, and grant it
    // immediately to the 0-slot "probe-after-drop" ahead of all 3 queued heavy waiters.
    let probe_lease = probe_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(probe_lease.grant_receipt.build_id, "probe-after-drop");
    assert_eq!(probe_lease.grant_receipt.fairness, SlotFairness::FewestHeldFirst);
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    assert!(matches!(heavy_q_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

    assert_eq!(probe_lease.release().unwrap().decision, SlotDecision::Released);
    for lease in heavy_active {
        assert_eq!(lease.release().unwrap().decision, SlotDecision::Released);
    }
    for _ in 0..3 {
        let lease = heavy_q_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(lease.release().unwrap().decision, SlotDecision::Released);
    }

    probe_waiter.join().unwrap();
    for handle in heavy_waiters {
        handle.join().unwrap();
    }
    server.join().unwrap();
    assert_eq!(authority.stats().unwrap(), SlotStats {
        active_slots: 0,
        queued_requests: 0,
        active_builds: 0,
        max_held_by_single_build: 0,
    });

    let all_receipts: Vec<_> = receipts.try_iter().collect();
    let granted_order: Vec<_> = all_receipts
        .iter()
        .filter(|r| r.decision == SlotDecision::Granted)
        .map(|r| r.build_id.as_str())
        .collect();
    assert_eq!(granted_order, vec![
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "probe-after-drop",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
    ]);
}

#[test]
fn zero_slot_tie_break_preserves_fifo_arrival_order() {
    let root = tempfile::tempdir().unwrap();
    // 4 initial heavy + 2 queued heavy + 3 zero-slot probes = 9 connections.
    let (authority, socket, server, receipts) = spawn_slot_daemon(root.path(), fewest_held_policy(4, 4), 9);

    let mut heavy_active = Vec::new();
    for _ in 0..4 {
        heavy_active.push(acquire_granted(&socket, "heavy-j16"));
    }

    let (heavy_q_tx, heavy_q_rx) = mpsc::channel();
    let mut heavy_waiters = Vec::new();
    for _ in 0..2 {
        let socket = socket.clone();
        let tx = heavy_q_tx.clone();
        heavy_waiters.push(thread::spawn(move || {
            tx.send(acquire_granted(&socket, "heavy-j16")).unwrap();
        }));
    }
    await_occupancy(&authority, (4, 2));

    // Queue three distinct 0-slot builds one-by-one so their daemon arrival order
    // (request_id) is strictly probe-first < probe-second < probe-third.
    let (grant_tx, grant_rx) = mpsc::channel();
    let mut probe_threads = Vec::new();
    for (expected_queue, build_id) in [(3, "probe-first"), (4, "probe-second"), (5, "probe-third")] {
        let socket = socket.clone();
        let tx = grant_tx.clone();
        probe_threads.push(thread::spawn(move || {
            let lease = acquire_granted(&socket, build_id);
            tx.send((build_id, lease)).unwrap();
        }));
        await_occupancy(&authority, (4, expected_queue));
    }

    // Release 3 slots from "heavy-j16" one at a time (heavy stays at 3 -> 2 -> 1 active).
    // The three 0-slot builds MUST be granted in exact FIFO arrival order ahead of heavy-j16.
    let mut probe_leases = Vec::new();
    for expected_build in ["probe-first", "probe-second", "probe-third"] {
        assert_eq!(heavy_active.pop().unwrap().release().unwrap().decision, SlotDecision::Released);
        let (granted_build, lease) = grant_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(granted_build, expected_build);
        assert_eq!(lease.grant_receipt.build_id, expected_build);
        assert!(matches!(heavy_q_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        probe_leases.push(lease);
    }

    assert_eq!(authority.stats().unwrap(), SlotStats {
        active_slots: 4,
        queued_requests: 2,
        active_builds: 4,
        max_held_by_single_build: 1,
    });

    // Release all remaining leases cleanly.
    for lease in probe_leases {
        assert_eq!(lease.release().unwrap().decision, SlotDecision::Released);
    }
    for lease in heavy_active {
        assert_eq!(lease.release().unwrap().decision, SlotDecision::Released);
    }
    for _ in 0..2 {
        let lease = heavy_q_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(lease.release().unwrap().decision, SlotDecision::Released);
    }

    for handle in probe_threads {
        handle.join().unwrap();
    }
    for handle in heavy_waiters {
        handle.join().unwrap();
    }
    server.join().unwrap();
    assert_eq!(authority.stats().unwrap(), SlotStats {
        active_slots: 0,
        queued_requests: 0,
        active_builds: 0,
        max_held_by_single_build: 0,
    });

    let all_receipts: Vec<_> = receipts.try_iter().collect();
    let granted_order: Vec<_> = all_receipts
        .iter()
        .filter(|r| r.decision == SlotDecision::Granted)
        .map(|r| r.build_id.as_str())
        .collect();
    assert_eq!(granted_order, vec![
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "heavy-j16",
        "probe-first",
        "probe-second",
        "probe-third",
        "heavy-j16",
        "heavy-j16",
    ]);
}
