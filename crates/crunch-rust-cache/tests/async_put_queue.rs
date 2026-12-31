#![forbid(unsafe_code)]

use std::fs;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

use crunch_rust_cache::async_put_queue::AsyncPutError;
use crunch_rust_cache::async_put_queue::AsyncPutQueue;
use crunch_rust_cache::async_put_queue::AsyncPutQueueConfig;
use crunch_rust_cache::async_put_queue::EnqueueOutcome;
use crunch_rust_cache::async_put_queue::Mutability;
use crunch_rust_cache::async_put_queue::PackTier;
use crunch_rust_cache::async_put_queue::PutBackpressurePolicy;
use crunch_rust_cache::async_put_queue::PutOutcome;
use crunch_rust_cache::async_put_queue::RemoteMirrorHook;
use crunch_rust_cache::async_put_queue::TieredPackConfig;
use crunch_rust_cache::async_put_queue::TieredPackStore;
use tempfile::tempdir;

#[derive(Default)]
struct GateState {
    released: bool,
    arrived: usize,
}

struct TestGate {
    state: Mutex<GateState>,
    condvar: Condvar,
}

impl TestGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState::default()),
            condvar: Condvar::new(),
        })
    }

    fn arrive_and_wait(&self) {
        let mut guard = self.state.lock().expect("lock gate");
        guard.arrived += 1;
        self.condvar.notify_all();
        while !guard.released {
            guard = self.condvar.wait(guard).expect("wait gate");
        }
    }

    fn wait_for_arrivals(&self, expected: usize) {
        let mut guard = self.state.lock().expect("lock gate");
        while guard.arrived < expected {
            guard = self.condvar.wait(guard).expect("wait arrivals");
        }
    }

    fn release(&self) {
        let mut guard = self.state.lock().expect("lock gate");
        guard.released = true;
        self.condvar.notify_all();
    }
}

fn open_store(
    hot_budget: u64,
    cold_budget: Option<u64>,
    max_entry_bytes: u64,
) -> (tempfile::TempDir, Arc<TieredPackStore>) {
    let dir = tempdir().expect("tempdir");
    let hot_dir = dir.path().join("hot");
    let (cold_dir, cold_budget_bytes) = match cold_budget {
        Some(budget) => (Some(dir.path().join("cold")), budget),
        None => (None, 0),
    };
    let store = TieredPackStore::open(TieredPackConfig {
        hot_dir,
        hot_budget_bytes: hot_budget,
        cold_dir,
        cold_budget_bytes,
        max_entry_bytes,
    })
    .expect("open TieredPackStore");
    (dir, Arc::new(store))
}

#[test]
fn read_your_writes_coherence_serves_in_flight_entries_before_flush() {
    let (_dir, store) = open_store(16 * 1024, Some(16 * 1024), 4096);
    let gate = TestGate::new();
    let mirrored = Arc::new(Mutex::new(Vec::<String>::new()));

    let hook_gate = Arc::clone(&gate);
    let hook_mirrored = Arc::clone(&mirrored);
    let hook: RemoteMirrorHook = Arc::new(move |key, _value| {
        hook_gate.arrive_and_wait();
        hook_mirrored.lock().expect("lock mirrored").push(key.to_string());
        Ok(())
    });

    let queue = AsyncPutQueue::with_remote_mirror(
        Arc::clone(&store),
        AsyncPutQueueConfig {
            max_queued_entries: 16,
            max_queued_bytes: 64 * 1024,
            worker_threads: 1,
            backpressure: PutBackpressurePolicy::RejectQueueFull,
        },
        hook,
    )
    .expect("create queue");

    let payload_1 = b"artifact-one-in-flight".to_vec();
    let payload_2 = b"artifact-two-queued-behind-gate".to_vec();
    let manifest_v1 = b"manifest-version-1".to_vec();
    let manifest_v2 = b"manifest-version-2-coherent-latest".to_vec();

    let out_1 = queue.enqueue_put("o/in-flight-1", payload_1.clone(), Mutability::Immutable).expect("enqueue 1");
    assert!(matches!(out_1, EnqueueOutcome::Queued { .. }));

    // Wait until the single worker is parked inside the remote mirror hook for o/in-flight-1.
    gate.wait_for_arrivals(1);

    // Enqueue additional entries while the worker is blocked — they stay in the queue.
    let out_2 = queue.enqueue_put("o/in-flight-2", payload_2.clone(), Mutability::Immutable).expect("enqueue 2");
    assert!(matches!(out_2, EnqueueOutcome::Queued { .. }));
    assert!(
        store.get("o/in-flight-2").expect("store get 2").is_none(),
        "o/in-flight-2 must not yet be persisted on disk while worker is blocked"
    );

    queue.enqueue_put("m/build-head", manifest_v1, Mutability::Manifest).expect("enqueue manifest v1");
    queue
        .enqueue_put("m/build-head", manifest_v2.clone(), Mutability::Manifest)
        .expect("enqueue manifest v2");

    // Read-your-writes coherence: every in-flight entry is immediately readable with exact bytes.
    // `o/in-flight-1` already completed local `TieredPackStore::put` and released its pending/queued
    // slot BEFORE entering the slow remote mirror hook (HIGH-4), while `o/in-flight-2` and
    // `m/build-head` are served directly from the in-memory pending table.
    assert_eq!(queue.get("o/in-flight-1").expect("get 1"), Some(payload_1.clone()));
    assert_eq!(queue.get("o/in-flight-2").expect("get 2"), Some(payload_2.clone()));
    assert_eq!(queue.get("m/build-head").expect("get manifest"), Some(manifest_v2.clone()));

    let before_flush = queue.stats();
    assert_eq!(
        before_flush.pending_read_hits, 2,
        "expected 2 pending read hits (o/in-flight-2 + m/build-head) while o/in-flight-1 is already on disk, got {}",
        before_flush.pending_read_hits
    );
    // `o/in-flight-1` was released before remote mirror I/O; 3 queued writes remain
    // (o/in-flight-2, m/build-head v1, m/build-head v2).
    assert_eq!(before_flush.queued_entries, 3);
    assert!(before_flush.queued_bytes > 0);

    // Unblock worker and flush to completion.
    gate.release();
    queue.flush();

    let after_flush = queue.stats();
    assert_eq!(after_flush.queued_entries, 0);
    assert_eq!(after_flush.queued_bytes, 0);
    assert_eq!(after_flush.total_enqueued, 4);
    assert_eq!(after_flush.total_persisted, 4);
    assert_eq!(after_flush.persist_errors, 0);
    assert_eq!(after_flush.remote_mirror_ok, 4);
    assert_eq!(after_flush.remote_mirror_errors, 0);

    // Verify everything is durably persisted in TieredPackStore with latest manifest winning.
    assert_eq!(store.get("o/in-flight-1").expect("store 1"), Some(payload_1));
    assert_eq!(store.get("o/in-flight-2").expect("store 2"), Some(payload_2));
    assert_eq!(store.get("m/build-head").expect("store manifest"), Some(manifest_v2));

    let mirrored_keys = mirrored.lock().expect("lock mirrored");
    assert_eq!(mirrored_keys.len(), 4);
    queue.shutdown();
}

#[test]
fn write_once_immutability_preserves_blobs_and_allows_manifest_updates() {
    let (_dir, store) = open_store(512, Some(512), 4096);

    // Direct TieredPackStore verification.
    let orig = b"write-once-object-blob-v1";
    let orig_digest = *blake3::hash(orig).as_bytes();
    let other = b"attempted-overwrite-blob-v2";
    let other_digest = *blake3::hash(other).as_bytes();

    let inserted = store.put("o/direct-blob", orig, Mutability::Immutable).expect("insert immutable");
    assert!(matches!(
        inserted,
        PutOutcome::Inserted { entry_digest, write_seq: 1 } if entry_digest == orig_digest
    ));

    // Identical digest is an idempotent no-op.
    let idempotent = store.put("o/direct-blob", orig, Mutability::Immutable).expect("idempotent put");
    assert_eq!(idempotent, PutOutcome::IdempotentNoOp {
        entry_digest: orig_digest,
        write_seq: 1,
    });

    // Different digest MUST NOT overwrite an immutable key (even if caller asks for Manifest).
    let rejected_imm = store.put("o/direct-blob", other, Mutability::Immutable).expect("reject overwrite immutable");
    assert_eq!(rejected_imm, PutOutcome::AlreadyPresentImmutable {
        existing_digest: orig_digest,
        attempted_digest: other_digest,
    });
    let rejected_as_manifest =
        store.put("o/direct-blob", other, Mutability::Manifest).expect("reject downgrade overwrite");
    assert_eq!(rejected_as_manifest, PutOutcome::AlreadyPresentImmutable {
        existing_digest: orig_digest,
        attempted_digest: other_digest,
    });
    assert_eq!(store.get("o/direct-blob").expect("get direct"), Some(orig.to_vec()));

    // Mutable manifest updates cleanly, including when promoted back from cold tier.
    let m1 = vec![b'A'; 200];
    let m2 = vec![b'B'; 200];
    store.put("m/index-root", &m1, Mutability::Manifest).expect("put manifest 1");
    // Push m/index-root to cold tier via larger immutable entries.
    store.put("o/filler-1", &[1_u8; 300], Mutability::Immutable).expect("f1");
    store.put("o/filler-2", &[2_u8; 300], Mutability::Immutable).expect("f2");
    assert_eq!(store.metadata("m/index-root").expect("meta").tier, PackTier::Cold);

    let updated = store.put("m/index-root", &m2, Mutability::Manifest).expect("update manifest");
    assert!(matches!(updated, PutOutcome::UpdatedManifest { .. }));
    assert_eq!(store.metadata("m/index-root").expect("meta").tier, PackTier::Hot);
    assert_eq!(store.get("m/index-root").expect("get manifest"), Some(m2));

    // AsyncPutQueue write-once coherence both while in-flight and after flush.
    let gate = TestGate::new();
    let hook_gate = Arc::clone(&gate);
    let queue = AsyncPutQueue::with_remote_mirror(
        Arc::clone(&store),
        AsyncPutQueueConfig {
            max_queued_entries: 16,
            max_queued_bytes: 16 * 1024,
            worker_threads: 1,
            backpressure: PutBackpressurePolicy::RejectQueueFull,
        },
        Arc::new(move |_, _| {
            hook_gate.arrive_and_wait();
            Ok(())
        }),
    )
    .expect("queue");

    let q_orig = b"queued-immutable-original".to_vec();
    let q_orig_digest = *blake3::hash(&q_orig).as_bytes();
    let q_alt = b"queued-immutable-tamper".to_vec();
    let q_alt_digest = *blake3::hash(&q_alt).as_bytes();

    queue.enqueue_put("o/queued-blob", q_orig.clone(), Mutability::Immutable).expect("enqueue orig");
    gate.wait_for_arrivals(1);

    // Attempt overwrite while still in-flight.
    let inflight_reject =
        queue.enqueue_put("o/queued-blob", q_alt.clone(), Mutability::Immutable).expect("enqueue tamper");
    assert_eq!(inflight_reject, EnqueueOutcome::AlreadyPresentImmutable {
        existing_digest: q_orig_digest,
        attempted_digest: q_alt_digest,
    });
    assert_eq!(queue.get("o/queued-blob").expect("get inflight"), Some(q_orig.clone()));

    gate.release();
    queue.flush();

    // Attempt overwrite after flush.
    let post_flush_reject = queue
        .enqueue_put("o/queued-blob", q_alt, Mutability::Immutable)
        .expect("enqueue tamper after flush");
    assert_eq!(post_flush_reject, EnqueueOutcome::AlreadyPresentImmutable {
        existing_digest: q_orig_digest,
        attempted_digest: q_alt_digest,
    });
    assert_eq!(queue.get("o/queued-blob").expect("get persisted"), Some(q_orig));
}

#[test]
fn tiered_demotion_and_deterministic_eviction_respect_budgets() {
    // Hot budget = 200 bytes (2 entries of 100B), Cold budget = 200 bytes (2 entries of 100B).
    let (_dir, store) = open_store(200, Some(200), 1024);

    let v = |tag: u8| vec![tag; 100];

    store.put("o/k1", &v(1), Mutability::Immutable).expect("k1");
    store.put("o/k2", &v(2), Mutability::Immutable).expect("k2");
    let s2 = store.stats();
    assert_eq!(s2.hot_entries, 2);
    assert_eq!(s2.hot_bytes, 200);
    assert_eq!(s2.cold_entries, 0);
    assert_eq!(s2.cold_bytes, 0);
    assert_eq!(s2.demotions, 0);
    assert_eq!(s2.evictions, 0);

    // 3rd entry overflows hot -> k1 demotes to cold and remains readable.
    store.put("o/k3", &v(3), Mutability::Immutable).expect("k3");
    let s3 = store.stats();
    assert_eq!(s3.hot_entries, 2);
    assert_eq!(s3.hot_bytes, 200);
    assert_eq!(s3.cold_entries, 1);
    assert_eq!(s3.cold_bytes, 100);
    assert_eq!(s3.demotions, 1);
    assert_eq!(s3.evictions, 0);
    assert_eq!(store.metadata("o/k1").expect("meta k1").tier, PackTier::Cold);
    assert_eq!(store.metadata("o/k2").expect("meta k2").tier, PackTier::Hot);
    assert_eq!(store.metadata("o/k3").expect("meta k3").tier, PackTier::Hot);
    assert_eq!(store.get("o/k1").expect("read demoted k1"), Some(v(1)));

    // 4th entry overflows hot -> k2 demotes to cold.
    store.put("o/k4", &v(4), Mutability::Immutable).expect("k4");
    assert_eq!(store.metadata("o/k1").expect("meta k1").tier, PackTier::Cold);
    assert_eq!(store.metadata("o/k2").expect("meta k2").tier, PackTier::Cold);
    assert_eq!(store.get("o/k1").expect("get k1"), Some(v(1)));
    assert_eq!(store.get("o/k2").expect("get k2"), Some(v(2)));

    // 5th and 6th entries overflow hot + cold -> oldest (k1, k2) evict deterministically!
    store.put("o/k5", &v(5), Mutability::Immutable).expect("k5");
    store.put("o/k6", &v(6), Mutability::Immutable).expect("k6");
    let s6 = store.stats();
    assert_eq!(s6.hot_entries, 2);
    assert_eq!(s6.hot_bytes, 200);
    assert_eq!(s6.cold_entries, 2);
    assert_eq!(s6.cold_bytes, 200);
    assert_eq!(s6.demotions, 4);
    assert_eq!(s6.evictions, 2);

    assert_eq!(store.get("o/k1").expect("evicted k1"), None);
    assert_eq!(store.get("o/k2").expect("evicted k2"), None);
    assert_eq!(store.metadata("o/k3").expect("meta k3").tier, PackTier::Cold);
    assert_eq!(store.metadata("o/k4").expect("meta k4").tier, PackTier::Cold);
    assert_eq!(store.metadata("o/k5").expect("meta k5").tier, PackTier::Hot);
    assert_eq!(store.metadata("o/k6").expect("meta k6").tier, PackTier::Hot);
    assert_eq!(store.get("o/k3").expect("get k3"), Some(v(3)));
    assert_eq!(store.get("o/k4").expect("get k4"), Some(v(4)));
    assert_eq!(store.get("o/k5").expect("get k5"), Some(v(5)));
    assert_eq!(store.get("o/k6").expect("get k6"), Some(v(6)));

    // Hot-only mode (no cold_dir): oldest entries evict directly from hot tier.
    let (_hot_only_dir, hot_only) = open_store(200, None, 1024);
    hot_only.put("o/h1", &v(11), Mutability::Immutable).expect("h1");
    hot_only.put("o/h2", &v(12), Mutability::Immutable).expect("h2");
    hot_only.put("o/h3", &v(13), Mutability::Immutable).expect("h3");
    let hs = hot_only.stats();
    assert_eq!(hs.hot_entries, 2);
    assert_eq!(hs.hot_bytes, 200);
    assert_eq!(hs.cold_entries, 0);
    assert_eq!(hs.demotions, 0);
    assert_eq!(hs.evictions, 1);
    assert_eq!(hot_only.get("o/h1").expect("evicted h1"), None);
    assert_eq!(hot_only.get("o/h2").expect("h2"), Some(v(12)));
    assert_eq!(hot_only.get("o/h3").expect("h3"), Some(v(13)));
}

#[test]
fn backpressure_reject_queue_full_and_sync_fallback() {
    // 1. RejectQueueFull (entry cap + byte cap).
    let (_dir1, store1) = open_store(64 * 1024, None, 4096);
    let gate1 = TestGate::new();
    let hook_gate1 = Arc::clone(&gate1);
    let reject_queue = AsyncPutQueue::with_remote_mirror(
        Arc::clone(&store1),
        AsyncPutQueueConfig {
            max_queued_entries: 2,
            max_queued_bytes: 120,
            worker_threads: 1,
            backpressure: PutBackpressurePolicy::RejectQueueFull,
        },
        Arc::new(move |_, _| {
            hook_gate1.arrive_and_wait();
            Ok(())
        }),
    )
    .expect("reject queue");

    reject_queue.enqueue_put("o/r1", vec![1_u8; 50], Mutability::Immutable).expect("enqueue r1");
    gate1.wait_for_arrivals(1);
    // HIGH-4: r1 already finished local TieredPackStore::put and released its queued slot
    // BEFORE running the slow remote mirror hook!
    assert_eq!(reject_queue.stats().queued_entries, 0);
    assert_eq!(reject_queue.stats().queued_bytes, 0);

    // Worker is busy in r1's mirror hook, so r2 stays queued (1/2 entries, 50/120 bytes).
    reject_queue.enqueue_put("o/r2", vec![2_u8; 50], Mutability::Immutable).expect("enqueue r2");

    // Byte cap: 50 + 80 = 130 > 120 -> rejected immediately.
    let byte_full = reject_queue.enqueue_put("o/r-too-big-for-queue", vec![9_u8; 80], Mutability::Immutable);
    assert!(matches!(byte_full, Err(AsyncPutError::QueueFull { .. })));

    // 50 + 50 = 100 <= 120 and 2 <= 2 -> accepted.
    reject_queue.enqueue_put("o/r3", vec![3_u8; 50], Mutability::Immutable).expect("enqueue r3");

    // Entry cap: 3 > 2 -> rejected immediately.
    let entry_full = reject_queue.enqueue_put("o/r4", vec![4_u8; 10], Mutability::Immutable);
    assert!(matches!(entry_full, Err(AsyncPutError::QueueFull { .. })));

    let rstats_before = reject_queue.stats();
    assert_eq!(rstats_before.rejected_full, 2);
    assert_eq!(rstats_before.sync_fallbacks, 0);

    gate1.release();
    reject_queue.flush();
    assert_eq!(store1.get("o/r1").expect("r1"), Some(vec![1_u8; 50]));
    assert_eq!(store1.get("o/r2").expect("r2"), Some(vec![2_u8; 50]));
    assert_eq!(store1.get("o/r3").expect("r3"), Some(vec![3_u8; 50]));
    assert_eq!(store1.get("o/r4").expect("r4"), None);
    assert_eq!(store1.get("o/r-too-big-for-queue").expect("r-big"), None);

    // 2. SyncFallback (persists synchronously on caller thread when queue is full and invokes
    //    RemoteMirrorHook too).
    let (_dir2, store2) = open_store(64 * 1024, None, 4096);
    let gate2 = TestGate::new();
    let hook_gate2 = Arc::clone(&gate2);
    let fallback_mirrored = Arc::new(Mutex::new(Vec::<String>::new()));
    let fallback_mirrored_hook = Arc::clone(&fallback_mirrored);
    let fallback_queue = AsyncPutQueue::with_remote_mirror(
        Arc::clone(&store2),
        AsyncPutQueueConfig {
            max_queued_entries: 1,
            max_queued_bytes: 100,
            worker_threads: 1,
            backpressure: PutBackpressurePolicy::SyncFallback,
        },
        Arc::new(move |key, _| {
            if key == "o/s1" {
                hook_gate2.arrive_and_wait();
            }
            fallback_mirrored_hook.lock().expect("lock mirrored").push(key.to_string());
            Ok(())
        }),
    )
    .expect("fallback queue");

    fallback_queue.enqueue_put("o/s1", vec![10_u8; 40], Mutability::Immutable).expect("enqueue s1");
    gate2.wait_for_arrivals(1);
    // s1 released its queue slot before entering the slow mirror hook; enqueue s2 to fill 1/1.
    let s2_out = fallback_queue
        .enqueue_put("o/s2-queued", vec![15_u8; 40], Mutability::Immutable)
        .expect("enqueue s2");
    assert!(matches!(s2_out, EnqueueOutcome::Queued { .. }));

    // Queue is full (1/1 entries): next put MUST fall back to synchronous local persistence AND
    // invoke the RemoteMirrorHook.
    let sync_out = fallback_queue
        .enqueue_put("o/s3-sync", vec![20_u8; 40], Mutability::Immutable)
        .expect("sync fallback s3");
    assert!(matches!(sync_out, EnqueueOutcome::PersistedSync(PutOutcome::Inserted { .. })));

    // Entry s3 is ALREADY persisted on disk AND mirrored even while worker is still blocked on s1!
    assert_eq!(store2.get("o/s3-sync").expect("store s3"), Some(vec![20_u8; 40]));

    // Also test byte-cap SyncFallback when a single entry exceeds max_queued_bytes (but <=
    // max_entry_bytes).
    let sync_big = fallback_queue
        .enqueue_put("o/s4-big", vec![30_u8; 150], Mutability::Immutable)
        .expect("sync fallback s4-big");
    assert!(matches!(sync_big, EnqueueOutcome::PersistedSync(PutOutcome::Inserted { .. })));
    assert_eq!(store2.get("o/s4-big").expect("store s4-big"), Some(vec![30_u8; 150]));

    let fstats_before = fallback_queue.stats();
    assert_eq!(fstats_before.sync_fallbacks, 2);
    assert_eq!(fstats_before.rejected_full, 0);
    assert_eq!(fstats_before.remote_mirror_ok, 2);

    gate2.release();
    fallback_queue.flush();
    assert_eq!(store2.get("o/s1").expect("store s1"), Some(vec![10_u8; 40]));
    assert_eq!(store2.get("o/s2-queued").expect("store s2"), Some(vec![15_u8; 40]));
    assert_eq!(fallback_queue.stats().total_persisted, 4);
    assert_eq!(fallback_queue.stats().remote_mirror_ok, 4);
    assert_eq!(fallback_mirrored.lock().expect("lock mirrored").len(), 4);
}

#[test]
fn corruption_resilience_detects_bit_flips_in_hot_and_cold_tiers() {
    let (_dir, store) = open_store(120, Some(240), 1024);
    let queue = AsyncPutQueue::new(Arc::clone(&store), AsyncPutQueueConfig {
        max_queued_entries: 16,
        max_queued_bytes: 4096,
        worker_threads: 1,
        backpressure: PutBackpressurePolicy::RejectQueueFull,
    })
    .expect("queue");

    let cold_payload = vec![0xAA_u8; 80];
    let hot_payload = vec![0xBB_u8; 80];
    let healthy_payload = vec![0xCC_u8; 40];

    queue
        .enqueue_put("o/cold-target", cold_payload.clone(), Mutability::Immutable)
        .expect("enqueue cold");
    queue.flush();
    queue.enqueue_put("o/hot-target", hot_payload.clone(), Mutability::Immutable).expect("enqueue hot");
    queue
        .enqueue_put("o/healthy", healthy_payload.clone(), Mutability::Immutable)
        .expect("enqueue healthy");
    queue.flush();

    assert_eq!(store.metadata("o/cold-target").expect("cold meta").tier, PackTier::Cold);
    assert_eq!(store.metadata("o/hot-target").expect("hot meta").tier, PackTier::Hot);

    // Flip a payload byte in the persisted hot file on disk.
    let hot_path = store.entry_path("o/hot-target").expect("hot path");
    let mut hot_bytes = fs::read(&hot_path).expect("read hot file");
    let last_idx = hot_bytes.len() - 1;
    hot_bytes[last_idx] ^= 0xFF;
    fs::write(&hot_path, &hot_bytes).expect("write corrupt hot file");

    assert_eq!(
        queue.get("o/hot-target").expect("corrupt hot get"),
        None,
        "corrupt hot entry must never serve poisoned bytes"
    );
    assert!(!hot_path.exists(), "corrupt hot file should be quarantined/removed");
    assert_eq!(store.stats().integrity_failures, 1);

    // Flip a payload byte in the persisted cold file on disk.
    let cold_path = store.entry_path("o/cold-target").expect("cold path");
    let mut cold_bytes = fs::read(&cold_path).expect("read cold file");
    let mid_idx = cold_bytes.len() - 10;
    cold_bytes[mid_idx] ^= 0x01;
    fs::write(&cold_path, &cold_bytes).expect("write corrupt cold file");

    assert_eq!(
        queue.get("o/cold-target").expect("corrupt cold get"),
        None,
        "corrupt cold entry must never serve poisoned bytes"
    );
    assert!(!cold_path.exists(), "corrupt cold file should be quarantined/removed");
    assert_eq!(store.stats().integrity_failures, 2);

    // Healthy sibling entry remains intact and readable.
    assert_eq!(queue.get("o/healthy").expect("get healthy"), Some(healthy_payload));
}

#[test]
fn multi_worker_concurrent_puts_and_drop_drains_cleanly() {
    let (_dir, store) = open_store(512 * 1024, Some(512 * 1024), 4096);
    let mirror_count = Arc::new(AtomicUsize::new(0));
    let mirror_count_hook = Arc::clone(&mirror_count);

    {
        let queue = Arc::new(
            AsyncPutQueue::with_remote_mirror(
                Arc::clone(&store),
                AsyncPutQueueConfig {
                    max_queued_entries: 128,
                    max_queued_bytes: 512 * 1024,
                    worker_threads: 4,
                    backpressure: PutBackpressurePolicy::SyncFallback,
                },
                Arc::new(move |_, _| {
                    mirror_count_hook.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }),
            )
            .expect("queue"),
        );

        let mut producers = Vec::new();
        for worker_id in 0..4_usize {
            let q = Arc::clone(&queue);
            producers.push(thread::spawn(move || {
                for item in 0..25_usize {
                    let key = format!("o/p{worker_id}/item-{item}");
                    let val = format!("payload-{worker_id}-{item}").into_bytes();
                    q.enqueue_put(key.clone(), val.clone(), Mutability::Immutable).expect("concurrent enqueue");
                    assert_eq!(q.get(&key).expect("coherent get"), Some(val));
                }
            }));
        }
        for producer in producers {
            producer.join().expect("producer join");
        }
        // Drop `queue` without explicit flush/shutdown to verify Drop drains and joins workers
        // cleanly.
    }

    for worker_id in 0..4_usize {
        for item in 0..25_usize {
            let key = format!("o/p{worker_id}/item-{item}");
            let expected = format!("payload-{worker_id}-{item}").into_bytes();
            assert_eq!(store.get(&key).expect("persisted after drop"), Some(expected));
        }
    }
    assert_eq!(mirror_count.load(Ordering::Relaxed), 100);
}

#[test]
fn oversized_entries_skip_without_self_eviction_and_direct_cold_writes_preserve_hot() {
    // 1. Hot-only store: entry larger than hot_budget_bytes returns SkippedExceedsBudget without
    //    writing, self-evicting, or evicting existing hot entries.
    let (_dir_hot_only, hot_only) = open_store(64, None, 1024);
    let existing = vec![0x11_u8; 48];
    assert!(matches!(
        hot_only.put("o/existing-hot", &existing, Mutability::Immutable).expect("put existing"),
        PutOutcome::Inserted { .. }
    ));

    let too_big = vec![0x22_u8; 100];
    let skipped = hot_only.put("o/too-big-hot-only", &too_big, Mutability::Immutable).expect("put oversized");
    assert_eq!(skipped, PutOutcome::SkippedExceedsBudget);
    assert_eq!(hot_only.get("o/too-big-hot-only").expect("get oversized"), None);
    assert_eq!(hot_only.get("o/existing-hot").expect("existing preserved"), Some(existing.clone()));
    let hot_only_stats = hot_only.stats();
    assert_eq!(hot_only_stats.hot_entries, 1);
    assert_eq!(hot_only_stats.hot_bytes, 48);
    assert_eq!(hot_only_stats.evictions, 0);

    // 2. Two-tier store (hot=64, cold=128):
    //    - 100B entry (> hot, <= cold) writes directly to cold tier without demoting hot entries.
    //    - 200B entry (> hot and > cold) returns SkippedExceedsBudget without touching hot or cold.
    let (_dir_tiered, tiered) = open_store(64, Some(128), 1024);
    assert!(matches!(
        tiered.put("o/hot-keep", &existing, Mutability::Immutable).expect("put hot"),
        PutOutcome::Inserted { .. }
    ));

    let cold_direct = vec![0x33_u8; 100];
    let cold_out = tiered.put("o/cold-direct", &cold_direct, Mutability::Immutable).expect("put direct cold");
    assert!(matches!(cold_out, PutOutcome::Inserted { .. }));
    assert_eq!(tiered.metadata("o/cold-direct").expect("cold meta").tier, PackTier::Cold);
    assert_eq!(tiered.metadata("o/hot-keep").expect("hot meta").tier, PackTier::Hot);
    assert_eq!(tiered.get("o/cold-direct").expect("get cold direct"), Some(cold_direct.clone()));
    assert_eq!(tiered.stats().demotions, 0);
    assert_eq!(tiered.stats().evictions, 0);

    let exceeds_both = vec![0x44_u8; 200];
    let skipped_both = tiered.put("o/exceeds-both", &exceeds_both, Mutability::Immutable).expect("put exceeds both");
    assert_eq!(skipped_both, PutOutcome::SkippedExceedsBudget);
    assert_eq!(tiered.get("o/exceeds-both").expect("get exceeds both"), None);
    assert_eq!(tiered.get("o/hot-keep").expect("hot intact"), Some(existing));
    assert_eq!(tiered.get("o/cold-direct").expect("cold intact"), Some(cold_direct));
    assert_eq!(tiered.stats().evictions, 0);
}

#[test]
fn sync_fallback_tracks_in_flight_for_flush_barrier_and_preserves_manifest_order() {
    let (_dir, store) = open_store(64 * 1024, None, 4096);
    let sync_mirror_gate = TestGate::new();
    let mirror_order = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));

    let gate_hook = Arc::clone(&sync_mirror_gate);
    let order_hook = Arc::clone(&mirror_order);
    let queue = Arc::new(
        AsyncPutQueue::with_remote_mirror(
            Arc::clone(&store),
            AsyncPutQueueConfig {
                max_queued_entries: 4,
                // Small byte cap so v1 (64B) triggers SyncFallback, while v2 (16B) fits in queue.
                max_queued_bytes: 32,
                worker_threads: 1,
                backpressure: PutBackpressurePolicy::SyncFallback,
            },
            Arc::new(move |key, val| {
                if val.len() == 64 {
                    gate_hook.arrive_and_wait();
                }
                order_hook.lock().expect("lock order").push((key.to_string(), val.to_vec()));
                Ok(())
            }),
        )
        .expect("create queue"),
    );

    let v1 = vec![b'1'; 64];
    let v2 = vec![b'2'; 16];

    // Thread 1 triggers SyncFallback for m/order (64B > 32B) and pauses inside RemoteMirrorHook.
    let q_sync = Arc::clone(&queue);
    let v1_clone = v1.clone();
    let sync_thread = thread::spawn(move || {
        let out = q_sync.enqueue_put("m/order", v1_clone, Mutability::Manifest).expect("sync fallback v1");
        assert!(matches!(out, EnqueueOutcome::PersistedSync(PutOutcome::Inserted { .. })));
    });

    // Wait until SyncFallback is inside RemoteMirrorHook (in_flight_keys + in_flight_seqs active).
    sync_mirror_gate.wait_for_arrivals(1);

    // Enqueue v2 (16B <= 32B) into the async queue while SyncFallback for v1 is still in-flight.
    // Because v1 holds `in_flight_keys`, the worker MUST NOT run v2 until v1 finishes!
    let v2_out = queue.enqueue_put("m/order", v2.clone(), Mutability::Manifest).expect("enqueue v2");
    assert!(matches!(v2_out, EnqueueOutcome::Queued { .. }));

    // Launch flush() on another thread: it MUST block until both SyncFallback (v1) and v2 finish!
    let flush_done = Arc::new(AtomicUsize::new(0));
    let q_flush = Arc::clone(&queue);
    let flush_done_clone = Arc::clone(&flush_done);
    let flush_thread = thread::spawn(move || {
        q_flush.flush();
        flush_done_clone.store(1, Ordering::SeqCst);
    });

    // Give the worker and flusher a brief window; neither may overtake the gated SyncFallback.
    thread::sleep(std::time::Duration::from_millis(25));
    assert_eq!(flush_done.load(Ordering::SeqCst), 0, "flush() must wait for in-flight SyncFallback");
    assert!(
        mirror_order.lock().expect("lock order").is_empty(),
        "v2 must not overtake in-flight SyncFallback v1"
    );

    // Release SyncFallback's mirror gate; both threads complete in strict v1 -> v2 order.
    sync_mirror_gate.release();
    sync_thread.join().expect("join sync thread");
    flush_thread.join().expect("join flush thread");

    assert_eq!(flush_done.load(Ordering::SeqCst), 1);
    assert_eq!(store.get("m/order").expect("final manifest"), Some(v2.clone()));
    let observed = mirror_order.lock().expect("lock order").clone();
    assert_eq!(observed, vec![("m/order".to_string(), v1), ("m/order".to_string(), v2)]);
    let stats = queue.stats();
    assert_eq!(stats.sync_fallbacks, 1);
    assert_eq!(stats.total_persisted, 2);
    assert_eq!(stats.remote_mirror_ok, 2);
}
