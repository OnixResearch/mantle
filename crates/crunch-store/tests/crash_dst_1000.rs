#![forbid(unsafe_code)]

//! 1,000-seed deterministic crash-injection simulation test (DST) for `crunch-store`.
//!
//! Exercises `put_path_infos_batch`, `adopt_store_paths`, `StoreHandle` disk reopen,
//! `StoreMutationGuard`, overlay composition (`StoreHandle::open_overlay`), and
//! interleaved concurrent readers across 1,000 deterministic SplitMix64 seeds with
//! zero wall-clock nondeterminism.
//!
//! Proves strict atomicity and zero torn/corrupt store states across:
//! - mid-batch invalid paths (missing, wrong prefix, malformed digest, collision)
//! - symlink traversal injection (escaping symlink root & `..` traversal)
//! - corrupt / missing blob injection (bit-flip, truncation, deletion)
//! - partial temp files / crash residue before disk reopen
//! - duplicate commits & repeated reopen cycles
//! - mutation lock exclusivity, stale metadata recovery & symlink rejection
//! - overlay composition base-layer immutability & upper-layer fault isolation
//! - interleaved concurrent readers never observing partial/unsigned/corrupt state

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crunch_store::AdoptPathStatus;
use crunch_store::Error;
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
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::StorePathRef;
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

const TOTAL_DST_SEEDS: u64 = 1_000;
const DST_SHARDS: u64 = 8;
const SEEDS_PER_SHARD: u64 = TOTAL_DST_SEEDS / DST_SHARDS;
const LIFECYCLE_ROTATION_SEEDS: u64 = 25;
const NIXBASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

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
enum FaultScenario {
    MidBatchInvalidPath,
    SymlinkTraversalInjection,
    AtomicBatchAdoptWithReaders,
    DirectPutBatchAndIdempotency,
    PartialTempFilesAndDiskReopen,
    CorruptOrMissingBlobDetection,
    MutationLockExclusivityAndSymlink,
    OverlayCompositionAndFaultIsolation,
}

impl FaultScenario {
    const ALL: [Self; 8] = [
        Self::MidBatchInvalidPath,
        Self::SymlinkTraversalInjection,
        Self::AtomicBatchAdoptWithReaders,
        Self::DirectPutBatchAndIdempotency,
        Self::PartialTempFilesAndDiskReopen,
        Self::CorruptOrMissingBlobDetection,
        Self::MutationLockExclusivityAndSymlink,
        Self::OverlayCompositionAndFaultIsolation,
    ];

    fn from_seed(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(17));
        let idx = rng.next_usize(Self::ALL.len());
        Self::ALL[idx]
    }
}

#[derive(Debug, Clone)]
struct ExpectedEntry {
    store_path: StorePath<String>,
    nar_size: u64,
    nar_sha256: [u8; 32],
    nar_blake3_hex: String,
    is_base_layer: bool,
}

#[derive(Debug, Default)]
struct ShardTelemetry {
    seeds_run: u64,
    scenario_counts: BTreeMap<FaultScenario, u64>,
    reopens_verified: u64,
    atomic_rejections_verified: u64,
    corrupt_blobs_detected: u64,
    concurrent_reads_verified: u64,
}

impl ShardTelemetry {
    fn merge(&mut self, other: Self) {
        self.seeds_run = self.seeds_run.saturating_add(other.seeds_run);
        self.reopens_verified = self.reopens_verified.saturating_add(other.reopens_verified);
        self.atomic_rejections_verified =
            self.atomic_rejections_verified.saturating_add(other.atomic_rejections_verified);
        self.corrupt_blobs_detected = self.corrupt_blobs_detected.saturating_add(other.corrupt_blobs_detected);
        self.concurrent_reads_verified = self.concurrent_reads_verified.saturating_add(other.concurrent_reads_verified);
        for (scenario, count) in other.scenario_counts {
            *self.scenario_counts.entry(scenario).or_insert(0) += count;
        }
    }
}

fn dst_signing_key() -> SigningKey<ed25519_dalek::SigningKey> {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0x5Au8; 32]);
    SigningKey::new("mantle-dst-1".to_string(), secret)
}

fn dst_verifying_key() -> VerifyingKey {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0x5Au8; 32]);
    VerifyingKey::new("mantle-dst-1".to_string(), secret.verifying_key())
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

async fn open_snix_store(state_dir: &Path, store_prefix: &str, output_dir: &Path) -> StoreHandle {
    StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir: state_dir.to_path_buf(),
        output_dir: output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Strict,
        store_dir: store_prefix.to_string(),
        base_state_dirs: Vec::new(),
    })
    .await
    .expect("open Snix store")
}

async fn open_snix_overlay(
    overlay_state_dir: &Path,
    base_state_dir: &Path,
    store_prefix: &str,
    output_dir: &Path,
) -> StoreHandle {
    fs::write(overlay_state_dir.join("overlay-trusted-public-keys"), format!("{}\n", dst_verifying_key()))
        .expect("write overlay trusted public keys");
    StoreHandle::open_overlay(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir: overlay_state_dir.to_path_buf(),
        output_dir: output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Strict,
        store_dir: store_prefix.to_string(),
        base_state_dirs: vec![base_state_dir.to_path_buf()],
    })
    .await
    .expect("open Snix overlay store")
}

fn set_tree_read_only(root: &Path, read_only: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut dirs = vec![root.to_path_buf()];
        let mut all_dirs = Vec::new();
        while let Some(dir) = dirs.pop() {
            if !read_only {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
            }
            all_dirs.push(dir.clone());
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        dirs.push(path);
                    } else if !read_only {
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
                    } else {
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o444));
                    }
                }
            }
        }
        if read_only {
            for dir in all_dirs.into_iter().rev() {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o555));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (root, read_only);
    }
}

/// Deterministically materialize either a regular file or nested directory tree
/// inside `store_root` and return its logical path, parsed `StorePath`, and
/// ground-truth `(nar_size, nar_sha256, nar_blake3_hex)`.
async fn materialize_deterministic_entry(
    store_root: &Path,
    store_prefix: &str,
    rng: &mut SplitMix64,
    seed: u64,
    entry_idx: u64,
    label: &str,
    existing_ref: Option<&StorePath<String>>,
) -> (String, ExpectedEntry) {
    let base = synthetic_store_entry_name(seed, entry_idx, label);
    let entry_path = store_root.join(&base);
    let full_path = format!("{store_prefix}/{base}");
    let store_path = make_store_path(store_prefix, &base);
    let shape = rng.next_usize(3);

    match shape {
        0 => {
            // Regular file with deterministic PRNG payload + optional ref.
            let payload_len = 32 + rng.next_usize(1024);
            let mut payload = vec![0u8; payload_len];
            rng.fill_bytes(&mut payload);
            if let Some(dep) = existing_ref {
                let ref_line = format!("\nref={store_prefix}/{dep}\n");
                payload.extend_from_slice(ref_line.as_bytes());
            }
            fs::write(&entry_path, &payload).expect("write deterministic regular file");
        }
        1 => {
            // Directory with nested files + executable script + relative symlink.
            fs::create_dir_all(entry_path.join("bin")).expect("mkdir bin");
            fs::create_dir_all(entry_path.join("share")).expect("mkdir share");
            let mut data = vec![0u8; 64 + rng.next_usize(512)];
            rng.fill_bytes(&mut data);
            fs::write(entry_path.join("share/blob.bin"), &data).expect("write share/blob.bin");
            let mut script = format!("#!/bin/sh\necho dst-seed-{seed}-{entry_idx}\n");
            if let Some(dep) = existing_ref {
                script.push_str(&format!("# dep={store_prefix}/{dep}\n"));
            }
            let tool = entry_path.join("bin/tool");
            fs::write(&tool, script.as_bytes()).expect("write bin/tool");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod bin/tool");
                std::os::unix::fs::symlink("../share/blob.bin", entry_path.join("bin/data-link"))
                    .expect("create internal relative symlink");
            }
        }
        _ => {
            // Small multi-file directory with empty subdir.
            fs::create_dir_all(entry_path.join("lib")).expect("mkdir lib");
            fs::create_dir_all(entry_path.join("empty")).expect("mkdir empty");
            let mut a = vec![0u8; 16 + rng.next_usize(256)];
            let mut b = vec![0u8; 16 + rng.next_usize(256)];
            rng.fill_bytes(&mut a);
            rng.fill_bytes(&mut b);
            fs::write(entry_path.join("lib/a.dat"), &a).expect("write lib/a.dat");
            fs::write(entry_path.join("lib/b.dat"), &b).expect("write lib/b.dat");
        }
    }

    let mem_blobs: Arc<dyn BlobService> = Arc::new(MemoryBlobService::default());
    let mem_dirs: Arc<dyn DirectoryService> = Arc::new(
        RedbDirectoryService::new_temporary("dst-oracle".to_string(), RedbDirectoryServiceConfig::default())
            .expect("temporary in-memory directory service"),
    );
    let mem_node = ingest_path::<_, _, _, &[u8]>(mem_blobs.clone(), mem_dirs.clone(), &entry_path, None)
        .await
        .expect("in-memory ground-truth ingest");
    let summary = calculate_nar_digests(&mem_node, mem_blobs, mem_dirs)
        .await
        .expect("calculate ground-truth NAR digests");
    let expected = ExpectedEntry {
        store_path,
        nar_size: summary.nar_size,
        nar_sha256: summary.nar_sha256,
        nar_blake3_hex: HEXLOWER.encode(&summary.nar_blake3),
        is_base_layer: false,
    };
    (full_path, expected)
}

fn verify_path_info_signature(pi: &PathInfo, store_prefix: &str, vk: &VerifyingKey) {
    assert!(!pi.signatures.is_empty(), "committed PathInfo {} must carry signature", pi.store_path);
    let sp_ref: StorePathRef<'_> = pi.store_path.as_ref();
    let refs: Vec<StorePathRef<'_>> = pi.references.iter().map(StorePath::as_ref).collect();
    let fp = fingerprint_with_store_dir(&sp_ref, &pi.nar_sha256, pi.nar_size, refs.iter(), store_prefix);
    let valid = pi.signatures.iter().any(|sig| vk.verify(&fp, &sig.as_ref()));
    assert!(valid, "PathInfo signature verification failed for {}", pi.store_path);
}

fn inject_partial_temp_files(state_dir: &Path, rng: &mut SplitMix64, seed: u64) {
    let mut junk = vec![0u8; 17 + rng.next_usize(128)];
    rng.fill_bytes(&mut junk);
    let candidates = [
        state_dir.join(format!("pathinfo.redb.tmp.{seed}")),
        state_dir.join(format!("directories.redb.partial.{seed}")),
        state_dir.join(format!("crash-residue-{seed}.tmp")),
        state_dir.join("blobs").join(format!("orphan-{seed}.partial")),
    ];
    for path in candidates {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&path, &junk).expect("write crash-residue temp file");
    }
}

async fn verify_store_invariants(
    handle: &StoreHandle,
    store_prefix: &str,
    committed: &BTreeMap<[u8; 20], ExpectedEntry>,
    rejected: &[StorePath<String>],
    deep_nar_recompute: bool,
) {
    let vk = dst_verifying_key();
    let pi_svc = handle.pathinfo_service();

    // 1. Every rejected/uncommitted entry MUST be completely absent (zero partial rows).
    for absent in rejected {
        let got = pi_svc.get(*absent.digest()).await.expect("pathinfo get for rejected entry must not error");
        assert!(
            got.is_none(),
            "ATOMICITY VIOLATION: rejected/failed-batch entry {absent} leaked into pathinfo store!"
        );
    }

    // 2. Every committed entry MUST exist, match exact NAR SHA-256 & size, pass Ed25519 signature, and
    //    have complete castore content.
    for (digest, expected) in committed {
        let pi = pi_svc
            .get(*digest)
            .await
            .expect("pathinfo get for committed entry")
            .unwrap_or_else(|| panic!("committed entry {} missing from store!", expected.store_path));
        assert_eq!(pi.store_path, expected.store_path, "store_path mismatch");
        assert_eq!(pi.nar_size, expected.nar_size, "nar_size mismatch for {}", expected.store_path);
        assert_eq!(pi.nar_sha256, expected.nar_sha256, "nar_sha256 mismatch for {}", expected.store_path);
        verify_path_info_signature(&pi, store_prefix, &vk);
        let complete = handle.castore_has_complete_content(&pi.node).await.expect("castore completeness check");
        assert!(complete, "castore incomplete for committed entry {}", expected.store_path);

        if deep_nar_recompute {
            let recomputed = calculate_nar_digests(&pi.node, handle.blob_service(), handle.directory_service())
                .await
                .expect("recompute NAR SHA-256 + BLAKE3 from castore");
            assert_eq!(recomputed.nar_size, expected.nar_size, "recomputed NAR size mismatch");
            assert_eq!(recomputed.nar_sha256, expected.nar_sha256, "recomputed NAR SHA-256 mismatch");
            assert_eq!(
                HEXLOWER.encode(&recomputed.nar_blake3),
                expected.nar_blake3_hex,
                "recomputed NAR BLAKE3 mismatch"
            );
        }
    }
}

async fn build_signed_direct_path_info(
    handle: &StoreHandle,
    store_prefix: &str,
    rng: &mut SplitMix64,
    seed: u64,
    idx: u64,
    signing_key: &SigningKey<ed25519_dalek::SigningKey>,
) -> (PathInfo, ExpectedEntry) {
    let base = synthetic_store_entry_name(seed, idx, "direct");
    let store_path = make_store_path(store_prefix, &base);
    let len = 48 + rng.next_usize(512);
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

    // Compute NAR BLAKE3 directly by rendering NAR bytes into a Vec.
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
        is_base_layer: false,
    };
    (pi, expected)
}

fn find_regular_files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&cur) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    files.push(p);
                }
            }
        }
    }
    files.sort();
    files
}

async fn run_corrupt_or_missing_blob_seed(
    seed: u64,
    rng: &mut SplitMix64,
    signing_key: &SigningKey<ed25519_dalek::SigningKey>,
) {
    let tmp = tempfile::tempdir().expect("corrupt blob scratch tempdir");
    let state_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("export");
    let store_root = tmp.path().join("store");
    fs::create_dir_all(&store_root).expect("mkdir store");
    let store_prefix = store_root.to_str().expect("utf8 store prefix").to_string();

    let handle = open_snix_store(&state_dir, &store_prefix, &out_dir).await;
    let (target_pi, target_exp) =
        build_signed_direct_path_info(&handle, &store_prefix, rng, seed, 1, signing_key).await;
    let (sibling_pi, sibling_exp) =
        build_signed_direct_path_info(&handle, &store_prefix, rng, seed, 2, signing_key).await;
    handle
        .put_path_infos_batch(vec![target_pi.clone(), sibling_pi.clone()])
        .await
        .expect("commit target + sibling");
    drop(handle);

    // Locate stored blob files under state_dir/blobs.
    let blob_files = find_regular_files_under(&state_dir.join("blobs"));
    assert!(!blob_files.is_empty(), "expected persisted blob files under blobs/");

    let fault_mode = rng.next_usize(3);
    let target_digest_hex = match &target_pi.node {
        Node::File { digest, .. } => HEXLOWER.encode(digest.as_slice()),
        _ => panic!("expected file node"),
    };
    let target_files: Vec<PathBuf> =
        blob_files.iter().filter(|p| p.to_string_lossy().contains(&target_digest_hex)).cloned().collect();
    assert!(
        !target_files.is_empty(),
        "expected persisted blob/chunk files for target digest {target_digest_hex}"
    );

    match fault_mode {
        0 => {
            // Delete all persisted blob/chunk files for target (missing blob fault).
            for path in &target_files {
                fs::remove_file(path).expect("delete target blob file");
            }
        }
        1 => {
            // Truncate all persisted blob/chunk files for target to half their length.
            for path in &target_files {
                let raw = fs::read(path).expect("read target blob file");
                let truncated_len = raw.len() / 2;
                fs::write(path, &raw[..truncated_len]).expect("truncate target blob file");
            }
        }
        _ => {
            // Bit-flip bytes inside all persisted blob/chunk files for target (corrupt bytes fault).
            for path in &target_files {
                let mut raw = fs::read(path).expect("read target blob file");
                if !raw.is_empty() {
                    let flip_idx = rng.next_usize(raw.len());
                    raw[flip_idx] ^= 0xFF;
                }
                fs::write(path, &raw).expect("write corrupted target blob file");
            }
        }
    }

    // Reopen from disk — store MUST reopen cleanly without panicking or losing metadata.
    let reopened = open_snix_store(&state_dir, &store_prefix, &out_dir).await;
    let loaded_target = reopened
        .pathinfo_service()
        .get(*target_exp.store_path.digest())
        .await
        .expect("get target PathInfo after blob fault")
        .expect("target PathInfo metadata persists");

    // Verify fail-closed detection: either completeness returns false/Err, or recomputed
    // NAR SHA-256 fails or differs from recorded digest!
    let complete_ok = reopened.castore_has_complete_content(&loaded_target.node).await.unwrap_or(false);
    let nar_matches = match reopened.recompute_nar_sha256(&loaded_target.node).await {
        Ok((sha, size)) => sha == target_exp.nar_sha256 && size == target_exp.nar_size,
        Err(_) => false,
    };
    assert!(
        !complete_ok || !nar_matches,
        "seed {seed} (mode {fault_mode}): blob corruption/deletion was silently accepted!"
    );

    // If the corrupted blob wasn't shared with the sibling, the sibling MUST still verify intact.
    let sibling_digest_hex = match &sibling_pi.node {
        Node::File { digest, .. } => HEXLOWER.encode(digest.as_slice()),
        _ => panic!("expected sibling file node"),
    };
    if sibling_digest_hex != target_digest_hex {
        let loaded_sibling = reopened
            .pathinfo_service()
            .get(*sibling_exp.store_path.digest())
            .await
            .expect("get sibling PathInfo")
            .expect("sibling PathInfo persists");
        let (sib_sha, sib_size) =
            reopened.recompute_nar_sha256(&loaded_sibling.node).await.expect("sibling NAR must stay readable");
        assert_eq!(sib_sha, sibling_exp.nar_sha256);
        assert_eq!(sib_size, sibling_exp.nar_size);
    }
}

fn run_mutation_lock_seed(state_dir: &Path, seed: u64, rng: &mut SplitMix64) {
    // 1. Acquire exclusive lock and prove contention fails closed.
    let role = format!("dst-holder-{seed}");
    let guard = StoreMutationGuard::try_acquire_for(state_dir, &role).expect("acquire mutation lock");
    let contended =
        StoreMutationGuard::try_acquire_nonblocking(state_dir, "dst-contender").expect("nonblocking probe succeeds");
    assert!(contended.is_none(), "seed {seed}: second holder acquired busy mutation lock!");
    let err = StoreMutationGuard::try_acquire_for(state_dir, "dst-contender")
        .expect_err("contended try_acquire_for must return MutationLock error");
    assert!(matches!(err, Error::MutationLock(_)), "expected Error::MutationLock, got {err:?}");
    drop(guard);

    // 2. Corrupt/truncate lock metadata while unlocked -> next acquire MUST recover cleanly.
    let lock_file = state_dir.join("store-mutation.lock");
    let mut junk = vec![0u8; 8 + rng.next_usize(64)];
    rng.fill_bytes(&mut junk);
    fs::write(&lock_file, &junk).expect("write junk lock metadata");
    let recovered = StoreMutationGuard::try_acquire_for(state_dir, "dst-recovered")
        .expect("mutation lock must recover from corrupt owner metadata");
    drop(recovered);

    // 3. On an isolated scratch dir, prove symlink lock target is rejected fail-closed.
    #[cfg(unix)]
    {
        let scratch = tempfile::tempdir().expect("lock symlink scratch");
        let target = scratch.path().join("outside-target");
        fs::write(&target, b"do-not-clobber").expect("write target");
        let symlink_dir = scratch.path().join("state");
        fs::create_dir_all(&symlink_dir).expect("mkdir symlink_dir");
        std::os::unix::fs::symlink(&target, symlink_dir.join("store-mutation.lock")).expect("create symlink lock file");
        let rejected = StoreMutationGuard::try_acquire(&symlink_dir);
        assert!(rejected.is_err(), "seed {seed}: symlink store-mutation.lock must be rejected");
        assert_eq!(fs::read(&target).expect("read target"), b"do-not-clobber");
    }
}

async fn run_shard(shard_idx: u64) -> ShardTelemetry {
    let start_seed = shard_idx * SEEDS_PER_SHARD;
    let end_seed = start_seed + SEEDS_PER_SHARD;
    let signing_key = dst_signing_key();
    let vk = dst_verifying_key();
    let mut telemetry = ShardTelemetry::default();

    let mut lifecycle_start = start_seed;
    while lifecycle_start < end_seed {
        let lifecycle_end = (lifecycle_start + LIFECYCLE_ROTATION_SEEDS).min(end_seed);

        // Fresh isolated workspace for this lifecycle (main store + base/overlay pair).
        let workspace = tempfile::tempdir().expect("create shard lifecycle workspace");
        let store_root = workspace.path().join("store");
        let state_dir = workspace.path().join("state");
        let export_dir = workspace.path().join("export");
        let base_state_dir = workspace.path().join("base-state");
        let overlay_state_dir = workspace.path().join("overlay-state");
        let overlay_export_dir = workspace.path().join("overlay-export");
        fs::create_dir_all(&store_root).expect("mkdir store_root");
        fs::create_dir_all(&state_dir).expect("mkdir state_dir");
        fs::create_dir_all(&base_state_dir).expect("mkdir base_state_dir");
        fs::create_dir_all(&overlay_state_dir).expect("mkdir overlay_state_dir");
        let store_prefix = store_root.to_str().expect("utf8 store_prefix").to_string();

        // Seed 2 base-layer entries into base_state_dir and freeze base_state_dir read-only.
        let mut init_rng = SplitMix64::new(lifecycle_start ^ 0x55AA_55AA_55AA_55AA);
        let mut overlay_committed: BTreeMap<[u8; 20], ExpectedEntry> = BTreeMap::new();
        let mut overlay_rejected: Vec<StorePath<String>> = Vec::new();
        {
            let base_handle = open_snix_store(&base_state_dir, &store_prefix, &export_dir).await;
            let mut base_paths = Vec::with_capacity(2);
            for base_idx in 0..2u64 {
                let (full, mut exp) = materialize_deterministic_entry(
                    &store_root,
                    &store_prefix,
                    &mut init_rng,
                    lifecycle_start,
                    9000 + base_idx,
                    "base",
                    None,
                )
                .await;
                exp.is_base_layer = true;
                overlay_committed.insert(*exp.store_path.digest(), exp);
                base_paths.push(full);
            }
            let base_report = adopt_store_paths(&base_handle, &base_paths, Some(&signing_key))
                .await
                .expect("adopt base layer entries");
            assert_eq!(base_report.adopted, 2);
            drop(base_handle);
            fs::write(base_state_dir.join("overlay-trusted-public-keys"), format!("{}\n", dst_verifying_key()))
                .expect("write base layer trusted public keys");
            set_tree_read_only(&base_state_dir, true);
        }

        let mut handle = open_snix_store(&state_dir, &store_prefix, &export_dir).await;
        let mut overlay_handle =
            open_snix_overlay(&overlay_state_dir, &base_state_dir, &store_prefix, &overlay_export_dir).await;
        let mut committed: BTreeMap<[u8; 20], ExpectedEntry> = BTreeMap::new();
        let mut rejected: Vec<StorePath<String>> = Vec::new();
        let mut entry_counter: u64 = 1;

        for seed in lifecycle_start..lifecycle_end {
            let mut rng = SplitMix64::new(seed);
            let scenario = FaultScenario::from_seed(seed);
            *telemetry.scenario_counts.entry(scenario).or_insert(0) += 1;
            telemetry.seeds_run += 1;

            match scenario {
                FaultScenario::MidBatchInvalidPath => {
                    let valid_count = 1 + rng.next_usize(2);
                    let mut batch_paths = Vec::with_capacity(valid_count + 1);
                    let mut staged_candidates = Vec::with_capacity(valid_count);
                    for _ in 0..valid_count {
                        let idx = entry_counter;
                        entry_counter += 1;
                        let (full, exp) = materialize_deterministic_entry(
                            &store_root,
                            &store_prefix,
                            &mut rng,
                            seed,
                            idx,
                            "midbad",
                            None,
                        )
                        .await;
                        staged_candidates.push(exp.store_path);
                        batch_paths.push(full);
                    }
                    let fault_variant = rng.next_usize(4);
                    let bad_path = match fault_variant {
                        0 => format!("{store_prefix}/{}-missing-entry", deterministic_nixbase32_hash(seed, 777)),
                        1 => format!("/wrong/prefix/{}-wrong-prefix", deterministic_nixbase32_hash(seed, 778)),
                        2 => format!("{store_prefix}/not-a-valid-hash-entry"),
                        _ => {
                            // Digest collision with first staged candidate (same 32-char hash, different name).
                            let first_hash = staged_candidates[0].to_string()[..32].to_string();
                            let coll_base = format!("{first_hash}-colliding-name");
                            fs::write(store_root.join(&coll_base), b"collision").expect("write collision file");
                            format!("{store_prefix}/{coll_base}")
                        }
                    };
                    let insert_at = rng.next_usize(batch_paths.len() + 1);
                    batch_paths.insert(insert_at, bad_path);

                    let res = adopt_store_paths(&handle, &batch_paths, Some(&signing_key)).await;
                    assert!(res.is_err(), "seed {seed}: mid-batch invalid path MUST fail closed");
                    rejected.extend(staged_candidates);
                    telemetry.atomic_rejections_verified += 1;
                    verify_store_invariants(&handle, &store_prefix, &committed, &rejected, false).await;
                }

                FaultScenario::SymlinkTraversalInjection => {
                    let idx = entry_counter;
                    entry_counter += 1;
                    let (valid_full, valid_exp) = materialize_deterministic_entry(
                        &store_root,
                        &store_prefix,
                        &mut rng,
                        seed,
                        idx,
                        "symvalid",
                        None,
                    )
                    .await;
                    let use_dotdot = rng.next_usize(2) == 0;
                    let bad_path = if use_dotdot {
                        format!("{store_prefix}/../escape-{seed}")
                    } else {
                        let escape_target = workspace.path().join(format!("outside-secret-{seed}.txt"));
                        fs::write(&escape_target, b"outside-store-secret").expect("write escape target");
                        let sym_base = synthetic_store_entry_name(seed, idx + 500, "symescape");
                        let sym_path = store_root.join(&sym_base);
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(&escape_target, &sym_path).expect("create escaping symlink root");
                        #[cfg(not(unix))]
                        fs::write(&sym_path, b"fallback").expect("fallback");
                        format!("{store_prefix}/{sym_base}")
                    };

                    let batch = if rng.next_usize(2) == 0 {
                        vec![valid_full, bad_path]
                    } else {
                        vec![bad_path, valid_full]
                    };
                    let res = adopt_store_paths(&handle, &batch, Some(&signing_key)).await;
                    #[cfg(unix)]
                    {
                        assert!(res.is_err(), "seed {seed}: symlink/traversal injection MUST fail closed");
                        rejected.push(valid_exp.store_path);
                        telemetry.atomic_rejections_verified += 1;
                        verify_store_invariants(&handle, &store_prefix, &committed, &rejected, false).await;
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = (res, valid_exp);
                    }
                }

                FaultScenario::AtomicBatchAdoptWithReaders => {
                    // Spawn interleaved concurrent readers inspecting already-committed entries.
                    let reader_snapshot: Vec<ExpectedEntry> = committed.values().take(4).cloned().collect();
                    let reader_pi_svc = handle.pathinfo_service();
                    let reader_prefix = store_prefix.clone();
                    let reader_vk = vk.clone();
                    let reader_task = tokio::spawn(async move {
                        let mut verified_reads: u64 = 0;
                        for entry in &reader_snapshot {
                            let pi = reader_pi_svc
                                .get(*entry.store_path.digest())
                                .await
                                .expect("concurrent reader get")
                                .expect("concurrent reader must see committed entry");
                            assert_eq!(pi.nar_sha256, entry.nar_sha256);
                            assert_eq!(pi.nar_size, entry.nar_size);
                            verify_path_info_signature(&pi, &reader_prefix, &reader_vk);
                            verified_reads += 1;
                        }
                        verified_reads
                    });

                    let count = 1 + rng.next_usize(2);
                    let existing_ref = committed.values().next().map(|e| e.store_path.clone());
                    let mut batch_paths = Vec::with_capacity(count + 1);
                    let mut staged = Vec::with_capacity(count);
                    for _ in 0..count {
                        let idx = entry_counter;
                        entry_counter += 1;
                        let (full, exp) = materialize_deterministic_entry(
                            &store_root,
                            &store_prefix,
                            &mut rng,
                            seed,
                            idx,
                            "adopt",
                            existing_ref.as_ref(),
                        )
                        .await;
                        batch_paths.push(full);
                        staged.push(exp);
                    }
                    // Deterministically inject an in-batch duplicate to verify dedup idempotency.
                    let has_dup = rng.next_usize(2) == 1;
                    if has_dup {
                        batch_paths.push(batch_paths[0].clone());
                    }

                    let report = adopt_store_paths(&handle, &batch_paths, Some(&signing_key))
                        .await
                        .expect("valid adopt batch must succeed");
                    let expected_adopted = u64::try_from(staged.len()).expect("len fits u64");
                    assert_eq!(report.adopted, expected_adopted);
                    assert_eq!(report.skipped, if has_dup { 1 } else { 0 });

                    for (idx, exp) in staged.iter().enumerate() {
                        let row = &report.paths[idx];
                        assert_eq!(row.status, AdoptPathStatus::Adopted);
                        assert_eq!(row.nar_size, exp.nar_size);
                        assert_eq!(row.nar_hash, NixHash::Sha256(exp.nar_sha256).to_sri_string());
                        assert_eq!(row.blake3.as_deref(), Some(exp.nar_blake3_hex.as_str()));
                    }
                    if has_dup {
                        assert_eq!(report.paths[staged.len()].status, AdoptPathStatus::Skipped);
                    }

                    let reads = reader_task.await.expect("concurrent reader join");
                    telemetry.concurrent_reads_verified += reads;

                    for exp in staged {
                        committed.insert(*exp.store_path.digest(), exp);
                    }
                    verify_store_invariants(&handle, &store_prefix, &committed, &rejected, false).await;
                }

                FaultScenario::DirectPutBatchAndIdempotency => {
                    let count = 1 + rng.next_usize(2);
                    let mut batch = Vec::with_capacity(count);
                    let mut expected_items = Vec::with_capacity(count);
                    for _ in 0..count {
                        let idx = entry_counter;
                        entry_counter += 1;
                        let (pi, exp) =
                            build_signed_direct_path_info(&handle, &store_prefix, &mut rng, seed, idx, &signing_key)
                                .await;
                        batch.push(pi);
                        expected_items.push(exp);
                    }
                    handle
                        .put_path_infos_batch(batch.clone())
                        .await
                        .expect("direct put_path_infos_batch must commit atomically");
                    // Idempotent replay of identical batch must also succeed without corruption.
                    handle
                        .put_path_infos_batch(batch)
                        .await
                        .expect("idempotent put_path_infos_batch replay must succeed");

                    for exp in expected_items {
                        committed.insert(*exp.store_path.digest(), exp);
                    }
                    verify_store_invariants(&handle, &store_prefix, &committed, &rejected, false).await;
                }

                FaultScenario::PartialTempFilesAndDiskReopen => {
                    inject_partial_temp_files(&state_dir, &mut rng, seed);
                    drop(handle);
                    handle = open_snix_store(&state_dir, &store_prefix, &export_dir).await;
                    telemetry.reopens_verified += 1;
                    verify_store_invariants(&handle, &store_prefix, &committed, &rejected, true).await;
                }

                FaultScenario::CorruptOrMissingBlobDetection => {
                    run_corrupt_or_missing_blob_seed(seed, &mut rng, &signing_key).await;
                    telemetry.corrupt_blobs_detected += 1;
                    telemetry.reopens_verified += 1;
                }

                FaultScenario::MutationLockExclusivityAndSymlink => {
                    run_mutation_lock_seed(&state_dir, seed, &mut rng);
                }

                FaultScenario::OverlayCompositionAndFaultIsolation => {
                    // 1. Inject upper-layer fault (mid-batch invalid or partial temp files).
                    let idx_bad = entry_counter;
                    entry_counter += 1;
                    let (bad_sibling, bad_exp) = materialize_deterministic_entry(
                        &store_root,
                        &store_prefix,
                        &mut rng,
                        seed,
                        idx_bad,
                        "ovbad",
                        None,
                    )
                    .await;
                    let bad_batch = vec![bad_sibling, format!("{store_prefix}/../ov-traversal-{seed}")];
                    let fault_res = adopt_store_paths(&overlay_handle, &bad_batch, Some(&signing_key)).await;
                    assert!(fault_res.is_err(), "seed {seed}: overlay upper-layer invalid batch MUST fail closed");
                    overlay_rejected.push(bad_exp.store_path);
                    telemetry.atomic_rejections_verified += 1;

                    // 2. Commit a valid upper-layer entry + inject partial temp files + reopen overlay.
                    let idx_ok = entry_counter;
                    entry_counter += 1;
                    let (ok_full, ok_exp) = materialize_deterministic_entry(
                        &store_root,
                        &store_prefix,
                        &mut rng,
                        seed,
                        idx_ok,
                        "ovok",
                        None,
                    )
                    .await;
                    let ov_report = adopt_store_paths(&overlay_handle, &[ok_full], Some(&signing_key))
                        .await
                        .expect("valid overlay upper adopt");
                    assert_eq!(ov_report.adopted, 1);
                    overlay_committed.insert(*ok_exp.store_path.digest(), ok_exp);

                    inject_partial_temp_files(&overlay_state_dir, &mut rng, seed);
                    drop(overlay_handle);
                    overlay_handle =
                        open_snix_overlay(&overlay_state_dir, &base_state_dir, &store_prefix, &overlay_export_dir)
                            .await;
                    overlay_handle.revalidate_overlay_bases().expect("overlay bases must remain valid");
                    telemetry.reopens_verified += 1;

                    // Verify layer provenance & strict absence of rejected entries.
                    for (digest, exp) in &overlay_committed {
                        let layered = overlay_handle
                            .path_info_with_layer(&exp.store_path)
                            .await
                            .expect("overlay path_info_with_layer")
                            .unwrap_or_else(|| panic!("overlay missing committed {}", exp.store_path));
                        assert_eq!(layered.value.nar_sha256, exp.nar_sha256);
                        assert_eq!(layered.value.nar_size, exp.nar_size);
                        assert_eq!(
                            layered.layer.is_overlay(),
                            !exp.is_base_layer,
                            "seed {seed}: wrong layer provenance for {} (digest {:02x?})",
                            exp.store_path,
                            digest
                        );
                    }
                    let listed = overlay_handle.list_pathinfos_with_layer().await.expect("list_pathinfos_with_layer");
                    assert!(
                        listed.len() >= overlay_committed.len(),
                        "overlay listing must include all committed base + upper entries"
                    );
                    verify_store_invariants(
                        &overlay_handle,
                        &store_prefix,
                        &overlay_committed,
                        &overlay_rejected,
                        false,
                    )
                    .await;
                }
            }
        }

        // End-of-lifecycle cold reopen & exhaustive deep NAR verification for both main and overlay stores.
        drop(handle);
        let reopened_main = open_snix_store(&state_dir, &store_prefix, &export_dir).await;
        telemetry.reopens_verified += 1;
        verify_store_invariants(&reopened_main, &store_prefix, &committed, &rejected, true).await;
        drop(reopened_main);

        drop(overlay_handle);
        let reopened_overlay =
            open_snix_overlay(&overlay_state_dir, &base_state_dir, &store_prefix, &overlay_export_dir).await;
        telemetry.reopens_verified += 1;
        verify_store_invariants(&reopened_overlay, &store_prefix, &overlay_committed, &overlay_rejected, true).await;
        drop(reopened_overlay);

        // Restore write permissions on base_state_dir before TempDir cleanup.
        set_tree_read_only(&base_state_dir, false);
        lifecycle_start = lifecycle_end;
    }

    telemetry
}

#[test]
fn dst_prng_schedule_is_bit_for_bit_deterministic() {
    let run_a: Vec<(FaultScenario, u64)> = (0..TOTAL_DST_SEEDS)
        .map(|seed| {
            let mut rng = SplitMix64::new(seed);
            (FaultScenario::from_seed(seed), rng.next_u64())
        })
        .collect();
    let run_b: Vec<(FaultScenario, u64)> = (0..TOTAL_DST_SEEDS)
        .map(|seed| {
            let mut rng = SplitMix64::new(seed);
            (FaultScenario::from_seed(seed), rng.next_u64())
        })
        .collect();
    assert_eq!(run_a, run_b, "DST schedule and PRNG stream must be bit-for-bit deterministic");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_injection_dst_1000_seeds_zero_torn_or_corrupt_store_states() {
    let mut handles = Vec::with_capacity(usize::try_from(DST_SHARDS).expect("shards fit usize"));
    for shard_idx in 0..DST_SHARDS {
        handles.push(tokio::spawn(run_shard(shard_idx)));
    }

    let mut total = ShardTelemetry::default();
    for handle in handles {
        let shard_result = handle.await.expect("DST shard task must not panic");
        total.merge(shard_result);
    }

    assert_eq!(total.seeds_run, TOTAL_DST_SEEDS, "all 1,000 deterministic seeds must execute");
    for scenario in FaultScenario::ALL {
        let count = total.scenario_counts.get(&scenario).copied().unwrap_or(0);
        assert!(count >= 80, "fault scenario {scenario:?} under-sampled ({count} < 80 across 1,000 seeds)");
    }
    assert!(total.reopens_verified >= 300, "expected >= 300 disk reopen checks, got {}", total.reopens_verified);
    assert!(
        total.atomic_rejections_verified >= 300,
        "expected >= 300 atomic batch rejections verified, got {}",
        total.atomic_rejections_verified
    );
    assert!(
        total.corrupt_blobs_detected >= 80,
        "expected >= 80 corrupt/missing blob detections, got {}",
        total.corrupt_blobs_detected
    );
    assert!(
        total.concurrent_reads_verified >= 100,
        "expected >= 100 interleaved concurrent reader verifications, got {}",
        total.concurrent_reads_verified
    );

    eprintln!(
        "crash_dst_1000 PASS: seeds={} reopens={} atomic_rejections={} corrupt_blobs_detected={} concurrent_reads={}",
        total.seeds_run,
        total.reopens_verified,
        total.atomic_rejections_verified,
        total.corrupt_blobs_detected,
        total.concurrent_reads_verified,
    );
}
