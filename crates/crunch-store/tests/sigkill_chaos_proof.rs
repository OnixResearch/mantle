#![forbid(unsafe_code)]

//! Proof #5 ("Pull the Plug" Chaos & TigerBeetle-Style Crash-Safety Proof):
//! Concurrent SIGKILL / truncation / bit-rot / task-abort chaos harness for `crunch-store`.
//!
//! Complements `crash_dst_1000.rs` (1,000 single-process DST seeds) with:
//! - 240 seeded multi-task concurrent chaos waves across 8 shards:
//!   * Concurrent reader tasks hammering `PathInfoService` + Ed25519 signature + castore
//!     completeness checks while concurrent writers contend on `StoreMutationGuard`, commit
//!     batches, abort mid-flight via `JoinHandle::abort()`, or hit fail-closed mid-batch
//!     rejections.
//!   * Simulated abrupt power-loss/truncation of staging files and orphan temp residue across
//!     `state_dir`, `state_dir/blobs`, and `store_root`.
//!   * Deterministic bit-rot and mid-file truncation injection into persisted blobs with
//!     fail-closed rejection verification (`corrupt_blobs_rejected > 0`) and healthy sibling
//!     isolation.
//!   * Corrupted/truncated `store-mutation.lock` metadata recovery (`leaked_locks == 0`).
//!   * Immediate cold `StoreHandle::open` reopen without any repair daemon, measuring recovery
//!     reopen latency distribution in milliseconds.
//! - 16 live OS `SIGKILL` child-process crash waves:
//!   * Spawns real child worker processes that acquire `StoreMutationGuard`, open `StoreHandle`,
//!     write orphan/truncated staging residue, and actively adopt store paths while the parent
//!     sends real OS `SIGKILL` (`Child::kill()`) mid-flight.
//!   * Immediately acquires `StoreMutationGuard` and cold-reopens `StoreHandle` without any repair
//!     daemon, asserting zero leaked locks, zero unrecovered reopens, and strict linearizable crash
//!     atomicity (committed entries 100% intact; in-flight entries either cleanly absent or 100%
//!     valid, signed, and hash-exact).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::StoreMutationGuard;
use crunch_store::adopt_store_paths;
use crunch_store::calculate_nar_digests;
use data_encoding::HEXLOWER;
use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::narinfo::fingerprint_with_store_dir;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::StorePathRef;
use serde::Serialize;
use snix_castore::B3Digest;
use snix_castore::Node;
use snix_castore::blobservice::BlobService;
use snix_castore::blobservice::MemoryBlobService;
use snix_castore::directoryservice::DirectoryService;
use snix_castore::directoryservice::RedbDirectoryService;
use snix_castore::directoryservice::RedbDirectoryServiceConfig;
use snix_castore::import::fs::ingest_path;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncWriteExt as _;

const IN_PROCESS_CHAOS_SHARDS: u64 = 8;
const WAVES_PER_SHARD: u64 = 30;
const IN_PROCESS_CHAOS_WAVES: u64 = IN_PROCESS_CHAOS_SHARDS * WAVES_PER_SHARD;
const SIGKILL_CHILD_WAVES: u64 = 16;
const TOTAL_CHAOS_WAVES: u64 = IN_PROCESS_CHAOS_WAVES + SIGKILL_CHILD_WAVES;
const LIFECYCLE_WAVES_PER_STORE: u64 = 10;
const CONCURRENT_READERS_PER_WAVE: usize = 3;
const SIGKILL_CANDIDATES_PER_WAVE: usize = 6;
const NIXBASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

const CHILD_STATE_DIR_ENV: &str = "MANTLE_DUEL5_SIGKILL_STATE_DIR";
const CHILD_STORE_ROOT_ENV: &str = "MANTLE_DUEL5_SIGKILL_STORE_ROOT";
const CHILD_EXPORT_DIR_ENV: &str = "MANTLE_DUEL5_SIGKILL_EXPORT_DIR";
const CHILD_READY_FILE_ENV: &str = "MANTLE_DUEL5_SIGKILL_READY_FILE";
const CHILD_WAVE_SEED_ENV: &str = "MANTLE_DUEL5_SIGKILL_WAVE_SEED";
const CHILD_CANDIDATES_ENV: &str = "MANTLE_DUEL5_SIGKILL_CANDIDATES";

/// Deterministic SplitMix64 PRNG — zero wall-clock or OS-entropy nondeterminism.
#[derive(Debug, Clone, Copy)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "PRNG bound must be positive");
        let bound_u64 = u64::try_from(bound).expect("bound fits in u64");
        usize::try_from(self.next_u64() % bound_u64).expect("remainder fits in usize")
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            let len = chunk.len();
            chunk.copy_from_slice(&bytes[..len]);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ChaosWaveKind {
    AbruptWriterTaskAbort,
    StagingTruncationAndOrphanFlood,
    BitRotAndTruncationRejection,
    ConcurrentMultiWriterLockContention,
    ConcurrentAdoptAndDirectBatchReopen,
}

impl ChaosWaveKind {
    const ALL: [Self; 5] = [
        Self::AbruptWriterTaskAbort,
        Self::StagingTruncationAndOrphanFlood,
        Self::BitRotAndTruncationRejection,
        Self::ConcurrentMultiWriterLockContention,
        Self::ConcurrentAdoptAndDirectBatchReopen,
    ];

    fn from_wave_seed(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(29));
        let idx = rng.next_usize(Self::ALL.len());
        Self::ALL[idx]
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::AbruptWriterTaskAbort => "abrupt_writer_task_abort",
            Self::StagingTruncationAndOrphanFlood => "staging_truncation_and_orphan_flood",
            Self::BitRotAndTruncationRejection => "bit_rot_and_truncation_rejection",
            Self::ConcurrentMultiWriterLockContention => "concurrent_multi_writer_lock_contention",
            Self::ConcurrentAdoptAndDirectBatchReopen => "concurrent_adopt_and_direct_batch_reopen",
        }
    }
}

#[derive(Debug, Clone)]
struct ExpectedEntry {
    store_path: StorePath<String>,
    nar_size: u64,
    nar_sha256: [u8; 32],
    nar_blake3_hex: String,
}

#[derive(Debug, Default)]
struct ChaosTelemetry {
    waves_run: u64,
    in_process_chaos_waves: u64,
    sigkill_child_waves: u64,
    torn_reads: u64,
    corrupt_visible_entries: u64,
    leaked_locks: u64,
    unrecovered_reopens: u64,
    corrupt_blobs_rejected: u64,
    concurrent_reads_verified: u64,
    orphan_temp_files_injected: u64,
    staging_truncations_injected: u64,
    aborted_writer_tasks: u64,
    reopen_latencies_us: Vec<u64>,
    scenario_counts: BTreeMap<String, u64>,
}

impl ChaosTelemetry {
    fn merge(&mut self, other: Self) {
        self.waves_run = self.waves_run.saturating_add(other.waves_run);
        self.in_process_chaos_waves = self.in_process_chaos_waves.saturating_add(other.in_process_chaos_waves);
        self.sigkill_child_waves = self.sigkill_child_waves.saturating_add(other.sigkill_child_waves);
        self.torn_reads = self.torn_reads.saturating_add(other.torn_reads);
        self.corrupt_visible_entries = self.corrupt_visible_entries.saturating_add(other.corrupt_visible_entries);
        self.leaked_locks = self.leaked_locks.saturating_add(other.leaked_locks);
        self.unrecovered_reopens = self.unrecovered_reopens.saturating_add(other.unrecovered_reopens);
        self.corrupt_blobs_rejected = self.corrupt_blobs_rejected.saturating_add(other.corrupt_blobs_rejected);
        self.concurrent_reads_verified = self.concurrent_reads_verified.saturating_add(other.concurrent_reads_verified);
        self.orphan_temp_files_injected =
            self.orphan_temp_files_injected.saturating_add(other.orphan_temp_files_injected);
        self.staging_truncations_injected =
            self.staging_truncations_injected.saturating_add(other.staging_truncations_injected);
        self.aborted_writer_tasks = self.aborted_writer_tasks.saturating_add(other.aborted_writer_tasks);
        self.reopen_latencies_us.extend(other.reopen_latencies_us);
        for (scenario, count) in other.scenario_counts {
            *self.scenario_counts.entry(scenario).or_insert(0) += count;
        }
    }

    fn record_scenario(&mut self, name: &str) {
        *self.scenario_counts.entry(name.to_string()).or_insert(0) += 1;
    }
}

#[derive(Debug, Serialize)]
struct Duel5ChaosReport {
    schema: &'static str,
    total_waves: u64,
    in_process_chaos_waves: u64,
    sigkill_child_waves: u64,
    torn_reads: u64,
    corrupt_visible_entries: u64,
    leaked_locks: u64,
    unrecovered_reopens: u64,
    corrupt_blobs_rejected: u64,
    concurrent_reads_verified: u64,
    orphan_temp_files_injected: u64,
    staging_truncations_injected: u64,
    aborted_writer_tasks: u64,
    reopens_verified: u64,
    mean_reopen_latency_ms: f64,
    p95_reopen_latency_ms: f64,
    max_reopen_latency_ms: f64,
    total_elapsed_ms: f64,
    scenario_counts: BTreeMap<String, u64>,
}

fn chaos_signing_key() -> SigningKey<ed25519_dalek::SigningKey> {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0xC5u8; 32]);
    SigningKey::new("mantle-chaos-duel5-1".to_string(), secret)
}

fn chaos_verifying_key() -> VerifyingKey {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0xC5u8; 32]);
    VerifyingKey::new("mantle-chaos-duel5-1".to_string(), secret.verifying_key())
}

fn deterministic_nixbase32_hash(tag: u64, counter: u64) -> String {
    let mut input = [0u8; 16];
    input[..8].copy_from_slice(&tag.to_le_bytes());
    input[8..].copy_from_slice(&counter.to_le_bytes());
    let digest = *blake3::hash(&input).as_bytes();
    let mut out = [b'0'; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = NIXBASE32_ALPHABET[usize::from(digest[i] & 0x1F)];
    }
    String::from_utf8(out.to_vec()).expect("valid ASCII nixbase32")
}

fn synthetic_store_entry_name(tag: u64, counter: u64, label: &str) -> String {
    format!("{}-{label}-{tag:04}-{counter:04}", deterministic_nixbase32_hash(tag, counter))
}

fn make_store_path(store_prefix: &str, base_name: &str) -> StorePath<String> {
    let full = format!("{store_prefix}/{base_name}");
    StorePath::from_absolute_path_with_prefix(full.as_bytes(), store_prefix).expect("valid synthetic store path")
}

async fn try_open_snix_store_timed(
    state_dir: &Path,
    store_prefix: &str,
    output_dir: &Path,
) -> (Result<StoreHandle, crunch_store::Error>, u64) {
    let started = Instant::now();
    let result = StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir: state_dir.to_path_buf(),
        output_dir: output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Strict,
        store_dir: store_prefix.to_string(),
        base_state_dirs: Vec::new(),
    })
    .await;
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    (result, elapsed_us)
}

async fn open_snix_store(state_dir: &Path, store_prefix: &str, output_dir: &Path) -> StoreHandle {
    let (res, _) = try_open_snix_store_timed(state_dir, store_prefix, output_dir).await;
    res.expect("open Snix store")
}

fn signature_is_valid(pi: &PathInfo, store_prefix: &str, vk: &VerifyingKey) -> bool {
    if pi.signatures.is_empty() {
        return false;
    }
    let sp_ref: StorePathRef<'_> = pi.store_path.as_ref();
    let refs: Vec<StorePathRef<'_>> = pi.references.iter().map(StorePath::as_ref).collect();
    let fp = fingerprint_with_store_dir(&sp_ref, &pi.nar_sha256, pi.nar_size, refs.iter(), store_prefix);
    pi.signatures.iter().any(|sig| vk.verify(&fp, &sig.as_ref()))
}

async fn materialize_deterministic_entry(
    store_root: &Path,
    store_prefix: &str,
    rng: &mut SplitMix64,
    wave_seed: u64,
    entry_idx: u64,
    label: &str,
) -> (String, ExpectedEntry) {
    let base = synthetic_store_entry_name(wave_seed, entry_idx, label);
    let entry_path = store_root.join(&base);
    let full_path = format!("{store_prefix}/{base}");
    let store_path = make_store_path(store_prefix, &base);
    let shape = rng.next_usize(2);

    if shape == 0 {
        let payload_len = 64 + rng.next_usize(2048);
        let mut payload = vec![0u8; payload_len];
        rng.fill_bytes(&mut payload);
        fs::write(&entry_path, &payload).expect("write deterministic chaos file");
    } else {
        fs::create_dir_all(entry_path.join("lib")).expect("mkdir lib");
        fs::create_dir_all(entry_path.join("share")).expect("mkdir share");
        let mut a = vec![0u8; 32 + rng.next_usize(1024)];
        let mut b = vec![0u8; 32 + rng.next_usize(1024)];
        rng.fill_bytes(&mut a);
        rng.fill_bytes(&mut b);
        fs::write(entry_path.join("lib/payload.bin"), &a).expect("write lib/payload.bin");
        fs::write(entry_path.join("share/meta.dat"), &b).expect("write share/meta.dat");
    }

    let mem_blobs: Arc<dyn BlobService> = Arc::new(MemoryBlobService::default());
    let mem_dirs: Arc<dyn DirectoryService> = Arc::new(
        RedbDirectoryService::new_temporary("chaos-oracle".to_string(), RedbDirectoryServiceConfig::default())
            .expect("temporary oracle directory service"),
    );
    let mem_node = ingest_path::<_, _, _, &[u8]>(mem_blobs.clone(), mem_dirs.clone(), &entry_path, None)
        .await
        .expect("oracle ingest_path");
    let summary = calculate_nar_digests(&mem_node, mem_blobs, mem_dirs).await.expect("oracle calculate_nar_digests");
    let expected = ExpectedEntry {
        store_path,
        nar_size: summary.nar_size,
        nar_sha256: summary.nar_sha256,
        nar_blake3_hex: HEXLOWER.encode(&summary.nar_blake3),
    };
    (full_path, expected)
}

async fn build_signed_direct_path_info(
    handle: &StoreHandle,
    store_prefix: &str,
    rng: &mut SplitMix64,
    wave_seed: u64,
    idx: u64,
    signing_key: &SigningKey<ed25519_dalek::SigningKey>,
) -> (PathInfo, ExpectedEntry) {
    let base = synthetic_store_entry_name(wave_seed, idx, "direct");
    let store_path = make_store_path(store_prefix, &base);
    let len = 96 + rng.next_usize(2048);
    let mut bytes = vec![0u8; len];
    rng.fill_bytes(&mut bytes);

    let b3 = B3Digest::from(blake3::hash(&bytes).as_bytes());
    let mut writer = handle.blob_service().open_write().await;
    writer.write_all(&bytes).await.expect("write direct blob");
    let written_digest = writer.close().await.expect("close direct blob");
    assert_eq!(written_digest, b3);

    let node = Node::File {
        digest: b3,
        size: u64::try_from(bytes.len()).expect("len fits u64"),
        executable: false,
    };
    let (nar_sha256, nar_size) = handle.recompute_nar_sha256(&node).await.expect("compute direct NAR");

    let mut nar_buf = Vec::new();
    handle.render_nar(&node, &mut nar_buf).await.expect("render direct NAR");
    let nar_blake3_hex = HEXLOWER.encode(blake3::hash(&nar_buf).as_bytes());

    let mut pi = PathInfo {
        store_path: store_path.clone(),
        node,
        references: Vec::new(),
        nar_size,
        nar_sha256,
        signatures: Vec::new(),
        deriver: None,
        ca: None,
    };
    let sp_ref: StorePathRef<'_> = pi.store_path.as_ref();
    let fp = fingerprint_with_store_dir(&sp_ref, &pi.nar_sha256, pi.nar_size, std::iter::empty(), store_prefix);
    pi.signatures.push(signing_key.sign(fp.as_bytes()).to_owned());

    let expected = ExpectedEntry {
        store_path,
        nar_size,
        nar_sha256,
        nar_blake3_hex,
    };
    (pi, expected)
}

/// Injects simulated power-loss staging truncations and orphan temp files across
/// `state_dir`, `state_dir/blobs`, and `store_root`. Returns `(orphans, truncations)`.
fn inject_staging_truncations_and_orphans(
    state_dir: &Path,
    store_root: &Path,
    rng: &mut SplitMix64,
    wave_seed: u64,
) -> (u64, u64) {
    let mut orphan_buf = vec![0u8; 24 + rng.next_usize(256)];
    rng.fill_bytes(&mut orphan_buf);

    let orphan_paths = [
        state_dir.join(format!("pathinfo.redb.tmp.{wave_seed}")),
        state_dir.join(format!("directories.redb.orphan.{wave_seed}.tmp")),
        state_dir.join("blobs").join(format!("staged-orphan-{wave_seed}.partial")),
        store_root.join(format!(".tmp-staging-orphan-{wave_seed}")),
    ];
    for path in &orphan_paths {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(path, &orphan_buf).expect("write orphan temp artifact");
    }

    // Truncated staging artifacts (0-byte, 1-byte, and torn half-header files).
    let truncated_paths = [
        (state_dir.join(format!("staging-zero-{wave_seed}.staging")), &[][..]),
        (state_dir.join("blobs").join("b3").join(format!("trunc-{wave_seed}.tmp")), &orphan_buf[..1]),
        (
            state_dir.join(format!("nar-staging-{wave_seed}.part")),
            &orphan_buf[..(orphan_buf.len() / 2).max(1)],
        ),
    ];
    for (path, slice) in &truncated_paths {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(path, slice).expect("write truncated staging artifact");
    }

    (
        u64::try_from(orphan_paths.len()).expect("len fits u64"),
        u64::try_from(truncated_paths.len()).expect("len fits u64"),
    )
}

fn find_regular_files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&cur) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.is_file() {
                    files.push(path);
                }
            }
        }
    }
    files.sort();
    files
}

/// Spawns `CONCURRENT_READERS_PER_WAVE` concurrent reader tasks that continuously
/// verify committed entries while `stop` is false. Returns join handles yielding
/// `(verified_reads, torn_reads)`.
fn spawn_concurrent_readers(
    handle: &StoreHandle,
    store_prefix: &str,
    committed: &BTreeMap<[u8; 20], ExpectedEntry>,
    stop: &Arc<AtomicBool>,
) -> Vec<tokio::task::JoinHandle<(u64, u64)>> {
    let snapshot: Arc<Vec<ExpectedEntry>> = Arc::new(committed.values().take(6).cloned().collect());
    let vk = Arc::new(chaos_verifying_key());
    let mut tasks = Vec::with_capacity(CONCURRENT_READERS_PER_WAVE);

    for reader_idx in 0..CONCURRENT_READERS_PER_WAVE {
        let pi_svc = handle.pathinfo_service();
        let blob_svc = handle.blob_service();
        let dir_svc = handle.directory_service();
        let prefix = store_prefix.to_string();
        let snap = Arc::clone(&snapshot);
        let stop_flag = Arc::clone(stop);
        let vk_ref = Arc::clone(&vk);

        tasks.push(tokio::spawn(async move {
            let mut verified_reads: u64 = 0;
            let mut torn_reads: u64 = 0;
            let mut pass: usize = 0;

            loop {
                if snap.is_empty() {
                    if stop_flag.load(Ordering::Acquire) || pass >= 2 {
                        break;
                    }
                    tokio::task::yield_now().await;
                    pass += 1;
                    continue;
                }

                for (idx, expected) in snap.iter().enumerate() {
                    match pi_svc.get(*expected.store_path.digest()).await {
                        Ok(Some(pi)) => {
                            let fields_ok = pi.store_path == expected.store_path
                                && pi.nar_size == expected.nar_size
                                && pi.nar_sha256 == expected.nar_sha256
                                && signature_is_valid(&pi, &prefix, &vk_ref);
                            let content_ok = if (idx + reader_idx) % 2 == 0 {
                                calculate_nar_digests(&pi.node, blob_svc.clone(), dir_svc.clone())
                                    .await
                                    .map(|s| s.nar_size == expected.nar_size && s.nar_sha256 == expected.nar_sha256)
                                    .unwrap_or(false)
                            } else {
                                true
                            };
                            if fields_ok && content_ok {
                                verified_reads += 1;
                            } else {
                                torn_reads += 1;
                            }
                        }
                        Ok(None) | Err(_) => {
                            torn_reads += 1;
                        }
                    }
                }

                pass += 1;
                if stop_flag.load(Ordering::Acquire) || pass >= 4 {
                    break;
                }
                tokio::task::yield_now().await;
            }

            (verified_reads, torn_reads)
        }));
    }

    tasks
}

async fn join_readers(tasks: Vec<tokio::task::JoinHandle<(u64, u64)>>, telemetry: &mut ChaosTelemetry) {
    for task in tasks {
        let (verified, torn) = task.await.expect("concurrent reader task must not panic");
        telemetry.concurrent_reads_verified += verified;
        telemetry.torn_reads += torn;
    }
}

/// Checks every committed entry is intact and every rejected entry is absent.
/// Returns the count of any corrupt/torn visible entries discovered (must be 0).
async fn audit_reopened_store_entries(
    handle: &StoreHandle,
    store_prefix: &str,
    committed: &BTreeMap<[u8; 20], ExpectedEntry>,
    rejected: &[StorePath<String>],
    deep_nar_recompute: bool,
) -> u64 {
    let vk = chaos_verifying_key();
    let pi_svc = handle.pathinfo_service();
    let mut corrupt_visible: u64 = 0;

    for absent in rejected {
        match pi_svc.get(*absent.digest()).await {
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => {
                corrupt_visible += 1;
            }
        }
    }

    for (digest, expected) in committed {
        let Ok(Some(pi)) = pi_svc.get(*digest).await else {
            corrupt_visible += 1;
            continue;
        };
        if pi.store_path != expected.store_path
            || pi.nar_size != expected.nar_size
            || pi.nar_sha256 != expected.nar_sha256
            || !signature_is_valid(&pi, store_prefix, &vk)
        {
            corrupt_visible += 1;
            continue;
        }
        let complete = handle.castore_has_complete_content(&pi.node).await.unwrap_or(false);
        if !complete {
            corrupt_visible += 1;
            continue;
        }
        if deep_nar_recompute {
            let deep_ok = calculate_nar_digests(&pi.node, handle.blob_service(), handle.directory_service())
                .await
                .map(|recomputed| {
                    recomputed.nar_size == expected.nar_size
                        && recomputed.nar_sha256 == expected.nar_sha256
                        && HEXLOWER.encode(&recomputed.nar_blake3) == expected.nar_blake3_hex
                })
                .unwrap_or(false);
            if !deep_ok {
                corrupt_visible += 1;
            }
        }
    }

    corrupt_visible
}

/// Runs an isolated bit-rot / truncation fault-injection wave and proves fail-closed
/// rejection of the corrupted blob while preserving healthy sibling readability.
async fn run_bit_rot_and_truncation_wave(
    wave_seed: u64,
    rng: &mut SplitMix64,
    signing_key: &SigningKey<ed25519_dalek::SigningKey>,
    telemetry: &mut ChaosTelemetry,
) {
    let tmp = tempfile::tempdir().expect("bit-rot wave scratch tempdir");
    let state_dir = tmp.path().join("state");
    let export_dir = tmp.path().join("export");
    let store_root = tmp.path().join("store");
    fs::create_dir_all(&store_root).expect("mkdir store_root");
    let store_prefix = store_root.to_str().expect("utf8 store_prefix").to_string();

    let handle = open_snix_store(&state_dir, &store_prefix, &export_dir).await;
    let (target_pi, target_exp) =
        build_signed_direct_path_info(&handle, &store_prefix, rng, wave_seed, 1, signing_key).await;
    let (sibling_pi, sibling_exp) =
        build_signed_direct_path_info(&handle, &store_prefix, rng, wave_seed, 2, signing_key).await;
    handle
        .put_path_infos_batch(vec![target_pi.clone(), sibling_pi.clone()])
        .await
        .expect("commit target + healthy sibling");
    drop(handle);

    let (orphans, truncs) = inject_staging_truncations_and_orphans(&state_dir, &store_root, rng, wave_seed);
    telemetry.orphan_temp_files_injected += orphans;
    telemetry.staging_truncations_injected += truncs;

    let blob_files = find_regular_files_under(&state_dir.join("blobs"));
    let target_digest_hex = match &target_pi.node {
        Node::File { digest, .. } => HEXLOWER.encode(digest.as_slice()),
        _ => panic!("expected file node for bit-rot target"),
    };
    let target_files: Vec<PathBuf> =
        blob_files.iter().filter(|p| p.to_string_lossy().contains(&target_digest_hex)).cloned().collect();
    assert!(!target_files.is_empty(), "wave {wave_seed}: expected persisted blob file for {target_digest_hex}");

    let inject_truncation = rng.next_usize(2) == 0;
    if inject_truncation {
        for path in &target_files {
            let raw = fs::read(path).expect("read persisted target blob");
            let truncated_len = raw.len() / 3;
            fs::write(path, &raw[..truncated_len]).expect("truncate persisted target blob");
        }
        telemetry.staging_truncations_injected += u64::try_from(target_files.len()).expect("len fits u64");
    } else {
        for path in &target_files {
            let mut raw = fs::read(path).expect("read persisted target blob");
            if !raw.is_empty() {
                let flip_idx = rng.next_usize(raw.len());
                let bit_mask = 1u8 << (rng.next_usize(8));
                raw[flip_idx] ^= bit_mask;
            }
            fs::write(path, &raw).expect("write bit-rotted target blob");
        }
    }

    let (reopen_res, reopen_us) = try_open_snix_store_timed(&state_dir, &store_prefix, &export_dir).await;
    telemetry.reopen_latencies_us.push(reopen_us);
    let reopened = match reopen_res {
        Ok(h) => h,
        Err(_) => {
            telemetry.unrecovered_reopens += 1;
            return;
        }
    };

    let loaded_target = reopened
        .pathinfo_service()
        .get(*target_exp.store_path.digest())
        .await
        .expect("get target PathInfo after bit-rot")
        .expect("target PathInfo metadata persists");

    let complete_ok = reopened.castore_has_complete_content(&loaded_target.node).await.unwrap_or(false);
    let nar_matches = match reopened.recompute_nar_sha256(&loaded_target.node).await {
        Ok((sha, size)) => sha == target_exp.nar_sha256 && size == target_exp.nar_size,
        Err(_) => false,
    };

    if !complete_ok || !nar_matches {
        telemetry.corrupt_blobs_rejected += 1;
    } else {
        telemetry.corrupt_visible_entries += 1;
    }

    // Untouched sibling MUST remain readable and hash-exact.
    let sibling_digest_hex = match &sibling_pi.node {
        Node::File { digest, .. } => HEXLOWER.encode(digest.as_slice()),
        _ => panic!("expected file node for sibling"),
    };
    if sibling_digest_hex != target_digest_hex {
        let sibling_ok = match reopened.pathinfo_service().get(*sibling_exp.store_path.digest()).await {
            Ok(Some(pi)) => reopened
                .recompute_nar_sha256(&pi.node)
                .await
                .map(|(sha, sz)| sha == sibling_exp.nar_sha256 && sz == sibling_exp.nar_size)
                .unwrap_or(false),
            _ => false,
        };
        if !sibling_ok {
            telemetry.corrupt_visible_entries += 1;
        }
    }
}

async fn run_in_process_chaos_shard(shard_idx: u64) -> ChaosTelemetry {
    let start_wave = shard_idx * WAVES_PER_SHARD;
    let end_wave = start_wave + WAVES_PER_SHARD;
    let signing_key = chaos_signing_key();
    let mut telemetry = ChaosTelemetry::default();

    let mut lifecycle_start = start_wave;
    while lifecycle_start < end_wave {
        let lifecycle_end = (lifecycle_start + LIFECYCLE_WAVES_PER_STORE).min(end_wave);

        let workspace = tempfile::tempdir().expect("create chaos shard workspace");
        let store_root = workspace.path().join("store");
        let state_dir = workspace.path().join("state");
        let export_dir = workspace.path().join("export");
        fs::create_dir_all(&store_root).expect("mkdir store_root");
        fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        let store_prefix = store_root.to_str().expect("utf8 store_prefix").to_string();

        let mut handle = open_snix_store(&state_dir, &store_prefix, &export_dir).await;
        let mut committed: BTreeMap<[u8; 20], ExpectedEntry> = BTreeMap::new();
        let mut rejected: Vec<StorePath<String>> = Vec::new();
        let mut entry_counter: u64 = 1;

        // Seed 2 initial committed entries so concurrent readers always have live data from wave 0.
        let mut seed_rng = SplitMix64::new(lifecycle_start ^ 0xA55A_5AA5_1234_5678);
        for init_idx in 0..2u64 {
            let (full, exp) = materialize_deterministic_entry(
                &store_root,
                &store_prefix,
                &mut seed_rng,
                lifecycle_start,
                8_000 + init_idx,
                "seed",
            )
            .await;
            let report =
                adopt_store_paths(&handle, &[full], Some(&signing_key)).await.expect("adopt initial seed entry");
            assert_eq!(report.adopted, 1);
            committed.insert(*exp.store_path.digest(), exp);
        }

        for wave_seed in lifecycle_start..lifecycle_end {
            let mut rng = SplitMix64::new(wave_seed.wrapping_add(10_000));
            let kind = ChaosWaveKind::from_wave_seed(wave_seed);
            telemetry.waves_run += 1;
            telemetry.in_process_chaos_waves += 1;
            telemetry.record_scenario(kind.as_str());

            match kind {
                ChaosWaveKind::AbruptWriterTaskAbort => {
                    let stop_readers = Arc::new(AtomicBool::new(false));
                    let reader_tasks = spawn_concurrent_readers(&handle, &store_prefix, &committed, &stop_readers);

                    // Spawn a concurrent writer task that holds StoreMutationGuard, starts writing
                    // unreferenced blob bytes & staging artifacts, and gets abruptly cancelled.
                    let aborted_blob_svc = handle.blob_service();
                    let aborted_state_dir = state_dir.clone();
                    let mut abort_payload = vec![0u8; 4096 + rng.next_usize(4096)];
                    rng.fill_bytes(&mut abort_payload);
                    let started_flag = Arc::new(AtomicBool::new(false));
                    let started_for_writer = Arc::clone(&started_flag);

                    let writer_task = tokio::spawn(async move {
                        let _guard = StoreMutationGuard::try_acquire_for(&aborted_state_dir, "aborted-writer")
                            .expect("aborted writer acquires mutation lock");
                        let mut writer = aborted_blob_svc.open_write().await;
                        let half = abort_payload.len() / 2;
                        let _ = writer.write_all(&abort_payload[..half]).await;
                        started_for_writer.store(true, Ordering::Release);
                        // Wait indefinitely while holding lock & half-written blob so abort() strikes mid-flight.
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        let _ = writer.write_all(&abort_payload[half..]).await;
                        let _ = writer.close().await;
                    });

                    while !started_flag.load(Ordering::Acquire) {
                        tokio::task::yield_now().await;
                    }
                    writer_task.abort();
                    let join_res = writer_task.await;
                    assert!(join_res.is_err(), "aborted writer task must terminate with JoinError::Cancelled");
                    telemetry.aborted_writer_tasks += 1;

                    // Also exercise fail-closed mid-batch rejection with a real staged candidate.
                    let idx = entry_counter;
                    entry_counter += 1;
                    let (valid_full, valid_exp) = materialize_deterministic_entry(
                        &store_root,
                        &store_prefix,
                        &mut rng,
                        wave_seed,
                        idx,
                        "abortcand",
                    )
                    .await;
                    let bad_path =
                        format!("{store_prefix}/{}-missing-after-abort", deterministic_nixbase32_hash(wave_seed, 991));
                    let fail_res = adopt_store_paths(&handle, &[valid_full, bad_path], Some(&signing_key)).await;
                    assert!(fail_res.is_err(), "mid-batch missing path must fail closed");
                    rejected.push(valid_exp.store_path);

                    let (orphans, truncs) =
                        inject_staging_truncations_and_orphans(&state_dir, &store_root, &mut rng, wave_seed);
                    telemetry.orphan_temp_files_injected += orphans;
                    telemetry.staging_truncations_injected += truncs;

                    stop_readers.store(true, Ordering::Release);
                    join_readers(reader_tasks, &mut telemetry).await;

                    // Prove zero leaked locks immediately after writer abort.
                    match StoreMutationGuard::try_acquire_nonblocking(&state_dir, "post-abort-check") {
                        Ok(Some(lock_guard)) => drop(lock_guard),
                        Ok(None) | Err(_) => telemetry.leaked_locks += 1,
                    }

                    // Immediate cold reopen without any repair daemon.
                    drop(handle);
                    let (reopen_res, reopen_us) =
                        try_open_snix_store_timed(&state_dir, &store_prefix, &export_dir).await;
                    telemetry.reopen_latencies_us.push(reopen_us);
                    handle = match reopen_res {
                        Ok(h) => h,
                        Err(err) => {
                            telemetry.unrecovered_reopens += 1;
                            panic!("wave {wave_seed}: unrecovered reopen after writer abort: {err}");
                        }
                    };
                    telemetry.corrupt_visible_entries +=
                        audit_reopened_store_entries(&handle, &store_prefix, &committed, &rejected, false).await;
                }

                ChaosWaveKind::StagingTruncationAndOrphanFlood => {
                    let stop_readers = Arc::new(AtomicBool::new(false));
                    let reader_tasks = spawn_concurrent_readers(&handle, &store_prefix, &committed, &stop_readers);

                    let (orphans, truncs) =
                        inject_staging_truncations_and_orphans(&state_dir, &store_root, &mut rng, wave_seed);
                    telemetry.orphan_temp_files_injected += orphans;
                    telemetry.staging_truncations_injected += truncs;

                    // Commit a valid entry under StoreMutationGuard while orphan/truncated files litter state_dir.
                    let lock_guard = StoreMutationGuard::try_acquire_for(&state_dir, "orphan-flood-writer")
                        .expect("acquire lock during orphan flood");
                    let idx = entry_counter;
                    entry_counter += 1;
                    let (full, exp) = materialize_deterministic_entry(
                        &store_root,
                        &store_prefix,
                        &mut rng,
                        wave_seed,
                        idx,
                        "floodok",
                    )
                    .await;
                    let report = adopt_store_paths(&handle, &[full], Some(&signing_key))
                        .await
                        .expect("valid commit succeeds despite orphan/truncated staging files");
                    assert_eq!(report.adopted, 1);
                    committed.insert(*exp.store_path.digest(), exp);
                    drop(lock_guard);

                    stop_readers.store(true, Ordering::Release);
                    join_readers(reader_tasks, &mut telemetry).await;

                    // Immediate cold reopen with deep NAR verification.
                    drop(handle);
                    let (reopen_res, reopen_us) =
                        try_open_snix_store_timed(&state_dir, &store_prefix, &export_dir).await;
                    telemetry.reopen_latencies_us.push(reopen_us);
                    handle = match reopen_res {
                        Ok(h) => h,
                        Err(err) => {
                            telemetry.unrecovered_reopens += 1;
                            panic!("wave {wave_seed}: unrecovered reopen after orphan flood: {err}");
                        }
                    };
                    telemetry.corrupt_visible_entries +=
                        audit_reopened_store_entries(&handle, &store_prefix, &committed, &rejected, true).await;
                }

                ChaosWaveKind::BitRotAndTruncationRejection => {
                    run_bit_rot_and_truncation_wave(wave_seed, &mut rng, &signing_key, &mut telemetry).await;
                }

                ChaosWaveKind::ConcurrentMultiWriterLockContention => {
                    let stop_readers = Arc::new(AtomicBool::new(false));
                    let reader_tasks = spawn_concurrent_readers(&handle, &store_prefix, &committed, &stop_readers);

                    // Two competing writer tasks serialize via StoreMutationGuard while a nonblocking
                    // probe observes contention cleanly.
                    let state_a = state_dir.clone();
                    let state_b = state_dir.clone();
                    let w1 = tokio::task::spawn_blocking(move || {
                        let guard = StoreMutationGuard::acquire_wait_bounded(&state_a, "writer-alpha", 5_000)
                            .expect("writer-alpha acquires lock");
                        // Contender must fail closed while writer-alpha holds the lock.
                        let busy = StoreMutationGuard::try_acquire_nonblocking(&state_a, "contender-probe")
                            .expect("nonblocking probe must not IO-error");
                        assert!(busy.is_none(), "second holder must not acquire active lock");
                        std::thread::sleep(Duration::from_millis(3));
                        drop(guard);
                    });
                    let w2 = tokio::task::spawn_blocking(move || {
                        let guard = StoreMutationGuard::acquire_wait_bounded(&state_b, "writer-beta", 5_000)
                            .expect("writer-beta acquires lock after alpha drops");
                        drop(guard);
                    });
                    w1.await.expect("writer-alpha join");
                    w2.await.expect("writer-beta join");

                    // Simulate power-loss truncation/corruption of store-mutation.lock metadata.
                    let lock_file = state_dir.join("store-mutation.lock");
                    let mut torn_lock_meta = vec![0u8; 5 + rng.next_usize(32)];
                    rng.fill_bytes(&mut torn_lock_meta);
                    fs::write(&lock_file, &torn_lock_meta).expect("write torn lock metadata");
                    telemetry.staging_truncations_injected += 1;

                    // Next acquire MUST recover cleanly with zero leaked locks.
                    match StoreMutationGuard::try_acquire_nonblocking(&state_dir, "lock-recovered") {
                        Ok(Some(guard)) => drop(guard),
                        Ok(None) | Err(_) => telemetry.leaked_locks += 1,
                    }

                    stop_readers.store(true, Ordering::Release);
                    join_readers(reader_tasks, &mut telemetry).await;

                    drop(handle);
                    let (reopen_res, reopen_us) =
                        try_open_snix_store_timed(&state_dir, &store_prefix, &export_dir).await;
                    telemetry.reopen_latencies_us.push(reopen_us);
                    handle = match reopen_res {
                        Ok(h) => h,
                        Err(err) => {
                            telemetry.unrecovered_reopens += 1;
                            panic!("wave {wave_seed}: unrecovered reopen after lock contention: {err}");
                        }
                    };
                    telemetry.corrupt_visible_entries +=
                        audit_reopened_store_entries(&handle, &store_prefix, &committed, &rejected, false).await;
                }

                ChaosWaveKind::ConcurrentAdoptAndDirectBatchReopen => {
                    let stop_readers = Arc::new(AtomicBool::new(false));
                    let reader_tasks = spawn_concurrent_readers(&handle, &store_prefix, &committed, &stop_readers);

                    let lock_guard = StoreMutationGuard::try_acquire_for(&state_dir, "direct-batch-writer")
                        .expect("acquire lock for direct batch");
                    let idx_a = entry_counter;
                    let idx_b = entry_counter + 1;
                    entry_counter += 2;

                    let (pi_a, exp_a) =
                        build_signed_direct_path_info(&handle, &store_prefix, &mut rng, wave_seed, idx_a, &signing_key)
                            .await;
                    let (pi_b, exp_b) =
                        build_signed_direct_path_info(&handle, &store_prefix, &mut rng, wave_seed, idx_b, &signing_key)
                            .await;
                    handle.put_path_infos_batch(vec![pi_a, pi_b]).await.expect("atomic direct put_path_infos_batch");
                    committed.insert(*exp_a.store_path.digest(), exp_a);
                    committed.insert(*exp_b.store_path.digest(), exp_b);
                    drop(lock_guard);

                    let (orphans, truncs) =
                        inject_staging_truncations_and_orphans(&state_dir, &store_root, &mut rng, wave_seed);
                    telemetry.orphan_temp_files_injected += orphans;
                    telemetry.staging_truncations_injected += truncs;

                    stop_readers.store(true, Ordering::Release);
                    join_readers(reader_tasks, &mut telemetry).await;

                    drop(handle);
                    let (reopen_res, reopen_us) =
                        try_open_snix_store_timed(&state_dir, &store_prefix, &export_dir).await;
                    telemetry.reopen_latencies_us.push(reopen_us);
                    handle = match reopen_res {
                        Ok(h) => h,
                        Err(err) => {
                            telemetry.unrecovered_reopens += 1;
                            panic!("wave {wave_seed}: unrecovered reopen after direct batch: {err}");
                        }
                    };
                    telemetry.corrupt_visible_entries +=
                        audit_reopened_store_entries(&handle, &store_prefix, &committed, &rejected, true).await;
                }
            }
        }

        // End-of-lifecycle deep audit after cold reopen.
        drop(handle);
        let (final_res, final_us) = try_open_snix_store_timed(&state_dir, &store_prefix, &export_dir).await;
        telemetry.reopen_latencies_us.push(final_us);
        match final_res {
            Ok(final_handle) => {
                telemetry.corrupt_visible_entries +=
                    audit_reopened_store_entries(&final_handle, &store_prefix, &committed, &rejected, true).await;
            }
            Err(_) => {
                telemetry.unrecovered_reopens += 1;
            }
        }

        lifecycle_start = lifecycle_end;
    }

    telemetry
}

fn wait_for_file(path: &Path, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    path.exists()
}

/// Child worker test entry point spawned by `run_sigkill_child_wave`.
/// No-op when invoked directly by `cargo test` without child env vars.
#[tokio::test(flavor = "current_thread")]
async fn sigkill_chaos_child_worker() {
    let Ok(state_dir_str) = std::env::var(CHILD_STATE_DIR_ENV) else {
        return;
    };
    let store_root_str = std::env::var(CHILD_STORE_ROOT_ENV).expect("child store_root env");
    let export_dir_str = std::env::var(CHILD_EXPORT_DIR_ENV).expect("child export_dir env");
    let ready_file_str = std::env::var(CHILD_READY_FILE_ENV).expect("child ready_file env");
    let wave_seed: u64 =
        std::env::var(CHILD_WAVE_SEED_ENV).expect("child wave_seed env").parse().expect("parse wave_seed");
    let candidates_raw = std::env::var(CHILD_CANDIDATES_ENV).expect("child candidates env");

    let state_dir = PathBuf::from(&state_dir_str);
    let store_root = PathBuf::from(&store_root_str);
    let export_dir = PathBuf::from(&export_dir_str);
    let ready_file = PathBuf::from(&ready_file_str);
    let signing_key = chaos_signing_key();
    let mut rng = SplitMix64::new(wave_seed ^ 0xDEAD_BEEF_CAFE_0005);

    // Hold BOTH kernel flock (StoreMutationGuard) AND live redb handles across SIGKILL.
    let guard = StoreMutationGuard::try_acquire_for(&state_dir, "sigkill-child-victim")
        .expect("sigkill child acquires mutation lock");
    let handle = open_snix_store(&state_dir, &store_root_str, &export_dir).await;

    // Signal parent that lock + DB are live and active mutations are starting.
    fs::write(&ready_file, format!("{}", std::process::id())).expect("write child ready marker");

    // Continuously mutate: inject orphan/truncated temp files, open partial blob writers,
    // and adopt candidate entries until parent sends OS SIGKILL.
    let candidates: Vec<String> = candidates_raw.lines().filter(|l| !l.is_empty()).map(ToString::to_string).collect();
    for (idx, cand) in candidates.iter().enumerate() {
        let step_seed = wave_seed.wrapping_mul(31).wrapping_add(u64::try_from(idx).expect("idx fits u64"));
        let _ = inject_staging_truncations_and_orphans(&state_dir, &store_root, &mut rng, step_seed);

        // Start a partial blob write and intentionally leave it unclosed across some steps.
        let mut partial_buf = vec![0u8; 512 + rng.next_usize(1024)];
        rng.fill_bytes(&mut partial_buf);
        let mut blob_writer = handle.blob_service().open_write().await;
        let _ = blob_writer.write_all(&partial_buf).await;
        drop(blob_writer);

        let _ = adopt_store_paths(&handle, std::slice::from_ref(cand), Some(&signing_key)).await;
    }

    // Keep guard and handle alive until SIGKILL lands so Drop never executes.
    std::mem::forget(guard);
    std::mem::forget(handle);
    tokio::time::sleep(Duration::from_secs(30)).await;
}

/// Executes one live OS `SIGKILL` child-process crash wave and verifies zero leaked locks,
/// zero unrecovered reopens, and strict linearizable crash atomicity without any repair daemon.
async fn run_sigkill_child_wave(wave_idx: u64, signing_key: &SigningKey<ed25519_dalek::SigningKey>) -> ChaosTelemetry {
    let mut telemetry = ChaosTelemetry::default();
    let wave_seed = 90_000 + wave_idx;
    let mut rng = SplitMix64::new(wave_seed);
    telemetry.waves_run = 1;
    telemetry.sigkill_child_waves = 1;
    telemetry.record_scenario("os_sigkill_child_crash");

    let workspace = tempfile::tempdir().expect("create sigkill wave workspace");
    let store_root = workspace.path().join("store");
    let state_dir = workspace.path().join("state");
    let export_dir = workspace.path().join("export");
    let ready_file = workspace.path().join("child.ready");
    fs::create_dir_all(&store_root).expect("mkdir store_root");
    fs::create_dir_all(&state_dir).expect("mkdir state_dir");
    let store_prefix = store_root.to_str().expect("utf8 store_prefix").to_string();

    // 1. Seed 2 committed baseline entries and close the store cleanly before spawning child.
    let mut baseline_committed: BTreeMap<[u8; 20], ExpectedEntry> = BTreeMap::new();
    {
        let handle = open_snix_store(&state_dir, &store_prefix, &export_dir).await;
        let mut base_paths = Vec::with_capacity(2);
        for base_idx in 0..2u64 {
            let (full, exp) =
                materialize_deterministic_entry(&store_root, &store_prefix, &mut rng, wave_seed, base_idx, "sigbase")
                    .await;
            baseline_committed.insert(*exp.store_path.digest(), exp);
            base_paths.push(full);
        }
        let report = adopt_store_paths(&handle, &base_paths, Some(signing_key))
            .await
            .expect("commit sigkill baseline entries");
        assert_eq!(report.adopted, 2);
    }

    // 2. Materialize 6 candidate entries on disk and compute oracle ground truth.
    let mut candidate_paths = Vec::with_capacity(SIGKILL_CANDIDATES_PER_WAVE);
    let mut candidate_expected = Vec::with_capacity(SIGKILL_CANDIDATES_PER_WAVE);
    for cand_idx in 0..SIGKILL_CANDIDATES_PER_WAVE {
        let idx_u64 = u64::try_from(cand_idx).expect("cand_idx fits u64");
        let (full, exp) =
            materialize_deterministic_entry(&store_root, &store_prefix, &mut rng, wave_seed, 100 + idx_u64, "sigcand")
                .await;
        candidate_paths.push(full);
        candidate_expected.push(exp);
    }

    // 3. Spawn child worker process that holds StoreMutationGuard + StoreHandle and actively mutates.
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(&exe)
        .arg("sigkill_chaos_child_worker")
        .arg("--exact")
        .arg("--nocapture")
        .env(CHILD_STATE_DIR_ENV, &state_dir)
        .env(CHILD_STORE_ROOT_ENV, &store_root)
        .env(CHILD_EXPORT_DIR_ENV, &export_dir)
        .env(CHILD_READY_FILE_ENV, &ready_file)
        .env(CHILD_WAVE_SEED_ENV, wave_seed.to_string())
        .env(CHILD_CANDIDATES_ENV, candidate_paths.join("\n"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sigkill chaos child worker");

    assert!(wait_for_file(&ready_file, 10_000), "wave {wave_seed}: sigkill child did not signal ready in time");

    // Deterministic chaos delay so SIGKILL lands across varied mutation points.
    let kill_delay_ms = u64::try_from(1 + rng.next_usize(18)).expect("delay fits u64");
    tokio::time::sleep(Duration::from_millis(kill_delay_ms)).await;

    // Pull the plug: real OS SIGKILL (no Drop, no flush, no graceful shutdown).
    let _ = child.kill();
    let exit_status = child.wait().expect("reap sigkilled child");
    assert!(!exit_status.success(), "wave {wave_seed}: sigkilled child must not exit with success");

    // 4. Immediate post-SIGKILL lock acquisition (ZERO sleep, ZERO repair daemon).
    let recovery_guard = match StoreMutationGuard::try_acquire_nonblocking(&state_dir, "post-sigkill-recovery") {
        Ok(Some(g)) => Some(g),
        Ok(None) | Err(_) => {
            telemetry.leaked_locks += 1;
            None
        }
    };

    // 5. Immediate cold StoreHandle::open (ZERO repair daemon).
    let (reopen_res, reopen_us) = try_open_snix_store_timed(&state_dir, &store_prefix, &export_dir).await;
    telemetry.reopen_latencies_us.push(reopen_us);
    let reopened = match reopen_res {
        Ok(h) => h,
        Err(_) => {
            telemetry.unrecovered_reopens += 1;
            return telemetry;
        }
    };

    // 6. Verify ALL baseline entries survived SIGKILL 100% intact with deep NAR verification.
    telemetry.corrupt_visible_entries +=
        audit_reopened_store_entries(&reopened, &store_prefix, &baseline_committed, &[], true).await;

    // 7. Verify linearizable crash atomicity for every in-flight candidate: EITHER cleanly absent
    //    (None) OR 100% valid, signed, complete, and deep-NAR-exact.
    let vk = chaos_verifying_key();
    for expected in &candidate_expected {
        match reopened.pathinfo_service().get(*expected.store_path.digest()).await {
            Ok(None) => {
                // Cleanly absent: rolled back / never committed before SIGKILL.
                telemetry.concurrent_reads_verified += 1;
            }
            Ok(Some(pi)) => {
                let valid = pi.store_path == expected.store_path
                    && pi.nar_size == expected.nar_size
                    && pi.nar_sha256 == expected.nar_sha256
                    && signature_is_valid(&pi, &store_prefix, &vk)
                    && reopened.castore_has_complete_content(&pi.node).await.unwrap_or(false)
                    && calculate_nar_digests(&pi.node, reopened.blob_service(), reopened.directory_service())
                        .await
                        .map(|s| {
                            s.nar_size == expected.nar_size
                                && s.nar_sha256 == expected.nar_sha256
                                && HEXLOWER.encode(&s.nar_blake3) == expected.nar_blake3_hex
                        })
                        .unwrap_or(false);
                if valid {
                    telemetry.concurrent_reads_verified += 1;
                } else {
                    telemetry.corrupt_visible_entries += 1;
                }
            }
            Err(_) => {
                telemetry.corrupt_visible_entries += 1;
            }
        }
    }

    // 8. Prove post-SIGKILL mutability: commit a brand new recovery entry cleanly.
    let (post_full, post_exp) =
        materialize_deterministic_entry(&store_root, &store_prefix, &mut rng, wave_seed, 999, "postcrash").await;
    let post_report = adopt_store_paths(&reopened, &[post_full], Some(signing_key))
        .await
        .expect("store must remain writable immediately after SIGKILL");
    assert_eq!(post_report.adopted, 1);
    baseline_committed.insert(*post_exp.store_path.digest(), post_exp);
    telemetry.corrupt_visible_entries +=
        audit_reopened_store_entries(&reopened, &store_prefix, &baseline_committed, &[], true).await;

    drop(reopened);
    drop(recovery_guard);
    telemetry
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn compute_latency_stats_ms(samples_us: &[u64]) -> (f64, f64, f64) {
    if samples_us.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    let sum_us: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
    let count_u128 = u128::try_from(sorted.len()).expect("len fits u128");
    let mean_us_scaled = (sum_us.saturating_mul(1_000)) / count_u128;
    let mean_ms = u32::try_from(mean_us_scaled).map(|v| f64::from(v) / 1_000_000.0).unwrap_or_else(|_| {
        let whole_ms = u32::try_from(sum_us / (count_u128 * 1_000)).unwrap_or(u32::MAX);
        f64::from(whole_ms)
    });
    let p95_idx = (sorted.len().saturating_mul(95) / 100).min(sorted.len().saturating_sub(1));
    let p95_us = sorted[p95_idx];
    let max_us = sorted[sorted.len().saturating_sub(1)];
    let p95_ms = f64::from(u32::try_from(p95_us).unwrap_or(u32::MAX)) / 1_000.0;
    let max_ms = f64::from(u32::try_from(max_us).unwrap_or(u32::MAX)) / 1_000.0;
    (round3(mean_ms), round3(p95_ms), round3(max_ms))
}

#[test]
fn chaos_wave_schedule_is_deterministic() {
    let run_a: Vec<(ChaosWaveKind, u64)> = (0..IN_PROCESS_CHAOS_WAVES)
        .map(|seed| {
            let mut rng = SplitMix64::new(seed);
            (ChaosWaveKind::from_wave_seed(seed), rng.next_u64())
        })
        .collect();
    let run_b: Vec<(ChaosWaveKind, u64)> = (0..IN_PROCESS_CHAOS_WAVES)
        .map(|seed| {
            let mut rng = SplitMix64::new(seed);
            (ChaosWaveKind::from_wave_seed(seed), rng.next_u64())
        })
        .collect();
    assert_eq!(run_a, run_b, "chaos wave schedule must be bit-for-bit deterministic");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pull_the_plug_concurrent_sigkill_and_truncation_chaos_proof() {
    let total_started = Instant::now();
    let signing_key = chaos_signing_key();

    // Phase 1: 240 concurrent multi-task chaos waves across 8 parallel shards.
    let mut shard_handles = Vec::with_capacity(usize::try_from(IN_PROCESS_CHAOS_SHARDS).expect("shards fit usize"));
    for shard_idx in 0..IN_PROCESS_CHAOS_SHARDS {
        shard_handles.push(tokio::spawn(run_in_process_chaos_shard(shard_idx)));
    }

    let mut total = ChaosTelemetry::default();
    for handle in shard_handles {
        let shard_telemetry = handle.await.expect("chaos shard task must not panic");
        total.merge(shard_telemetry);
    }

    // Phase 2: 16 live OS SIGKILL child-process crash waves (run in batches of 4 for speed).
    let mut sigkill_idx: u64 = 0;
    while sigkill_idx < SIGKILL_CHILD_WAVES {
        let batch_end = (sigkill_idx + 4).min(SIGKILL_CHILD_WAVES);
        let mut batch_tasks = Vec::new();
        for wave_idx in sigkill_idx..batch_end {
            let key_clone = SigningKey::new(
                "mantle-chaos-duel5-1".to_string(),
                ed25519_dalek::SigningKey::from_bytes(&[0xC5u8; 32]),
            );
            batch_tasks.push(tokio::spawn(async move { run_sigkill_child_wave(wave_idx, &key_clone).await }));
        }
        for task in batch_tasks {
            let wave_telemetry = task.await.expect("sigkill child wave task must not panic");
            total.merge(wave_telemetry);
        }
        sigkill_idx = batch_end;
    }
    let _ = signing_key;

    let total_elapsed_us = u32::try_from(total_started.elapsed().as_micros()).unwrap_or(u32::MAX);
    let total_elapsed_ms = round3(f64::from(total_elapsed_us) / 1_000.0);
    let (mean_reopen_latency_ms, p95_reopen_latency_ms, max_reopen_latency_ms) =
        compute_latency_stats_ms(&total.reopen_latencies_us);
    let reopens_verified = u64::try_from(total.reopen_latencies_us.len()).expect("len fits u64");

    // Strict TigerBeetle-style crash-safety assertions.
    assert!(total.waves_run >= 200, "expected >= 200 chaos waves, got {}", total.waves_run);
    assert_eq!(total.waves_run, TOTAL_CHAOS_WAVES, "all {TOTAL_CHAOS_WAVES} chaos waves must execute");
    assert_eq!(total.sigkill_child_waves, SIGKILL_CHILD_WAVES, "all live SIGKILL child waves must execute");
    assert_eq!(total.torn_reads, 0, "CRASH-SAFETY VIOLATION: torn_reads={} != 0", total.torn_reads);
    assert_eq!(
        total.corrupt_visible_entries, 0,
        "CRASH-SAFETY VIOLATION: corrupt_visible_entries={} != 0",
        total.corrupt_visible_entries
    );
    assert_eq!(total.leaked_locks, 0, "LOCK-SAFETY VIOLATION: leaked_locks={} != 0", total.leaked_locks);
    assert_eq!(
        total.unrecovered_reopens, 0,
        "RECOVERY VIOLATION: unrecovered_reopens={} != 0",
        total.unrecovered_reopens
    );
    assert!(
        total.corrupt_blobs_rejected > 0,
        "FAULT-INJECTION PROOF FAILURE: corrupt_blobs_rejected must be > 0 to prove fault injection fired"
    );
    assert!(total.concurrent_reads_verified >= 500, "expected >= 500 concurrent reader verifications");
    assert!(reopens_verified >= TOTAL_CHAOS_WAVES, "expected >= {TOTAL_CHAOS_WAVES} timed reopens");
    for kind in ChaosWaveKind::ALL {
        let count = total.scenario_counts.get(kind.as_str()).copied().unwrap_or(0);
        assert!(count >= 25, "chaos scenario {} under-sampled ({count} < 25)", kind.as_str());
    }

    let report = Duel5ChaosReport {
        schema: "mantle.duel-5-chaos-harness.v1",
        total_waves: total.waves_run,
        in_process_chaos_waves: total.in_process_chaos_waves,
        sigkill_child_waves: total.sigkill_child_waves,
        torn_reads: total.torn_reads,
        corrupt_visible_entries: total.corrupt_visible_entries,
        leaked_locks: total.leaked_locks,
        unrecovered_reopens: total.unrecovered_reopens,
        corrupt_blobs_rejected: total.corrupt_blobs_rejected,
        concurrent_reads_verified: total.concurrent_reads_verified,
        orphan_temp_files_injected: total.orphan_temp_files_injected,
        staging_truncations_injected: total.staging_truncations_injected,
        aborted_writer_tasks: total.aborted_writer_tasks,
        reopens_verified,
        mean_reopen_latency_ms,
        p95_reopen_latency_ms,
        max_reopen_latency_ms,
        total_elapsed_ms,
        scenario_counts: total.scenario_counts,
    };

    let json = serde_json::to_string(&report).expect("serialize Duel5ChaosReport");
    println!("DUEL_5_JSON:{json}");
}
