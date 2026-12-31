#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use crunch_store::AdoptBlobMode;
use crunch_store::AdoptOptions;
use crunch_store::AdoptPathStatus;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::adopt_store_paths;
use crunch_store::adopt_store_paths_with_options;
use crunch_store::calculate_nar_digests;
use data_encoding::HEXLOWER;
use nix_compat::narinfo::SigningKey;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;

const NIXBASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

async fn open_snix_store(state_dir: PathBuf, store_prefix: &str, output_dir: PathBuf) -> StoreHandle {
    StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir,
        output_dir,
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: store_prefix.to_string(),
        base_state_dirs: Vec::new(),
    })
    .await
    .expect("open Snix store")
}

fn deterministic_nix_hash(index: usize) -> String {
    let mut out = [b'0'; 32];
    let mut value = index.saturating_add(1);
    for slot in out.iter_mut().rev() {
        *slot = NIXBASE32_ALPHABET[value & 31];
        value >>= 5;
        if value == 0 {
            break;
        }
    }
    String::from_utf8(out.to_vec()).expect("valid ASCII nixbase32")
}

fn synthetic_store_base(index: usize) -> String {
    format!("{}-pkg-{index:04}", deterministic_nix_hash(index))
}

/// Seed `count` deterministic synthetic Nix store entries under `store_root`, exercising:
/// - Single regular files (including an empty file)
/// - Nested directory trees with subdirectories and empty directories
/// - Executable scripts (`0o755`)
/// - Internal relative symlinks
/// - Duplicate file content and identical subdirectories across entries
/// - Cross-references (full store path, hash-only, self-reference, and 64 KiB boundary straddle)
fn seed_synthetic_store_entries(store_root: &Path, store_prefix: &str, count: usize) -> Vec<String> {
    assert!(count >= 4, "need at least 4 entries for cross-reference coverage");
    fs::create_dir_all(store_root).expect("create synthetic store root");

    let bases: Vec<String> = (0..count).map(synthetic_store_base).collect();
    let hashes: Vec<String> = (0..count).map(deterministic_nix_hash).collect();
    let mut full_paths = Vec::with_capacity(count);

    for idx in 0..count {
        let base = &bases[idx];
        let entry_path = store_root.join(base);
        let full_path = format!("{store_prefix}/{base}");

        if idx == 0 {
            // Single empty regular file.
            fs::write(&entry_path, b"").expect("write empty file entry");
        } else if idx % 17 == 0 {
            // Single non-empty regular file referencing entry 0 and previous entry.
            let payload = format!(
                "single-file-entry-{idx}\nref-zero={store_prefix}/{}\nref-prev={}\n",
                bases[0],
                hashes[idx - 1],
            );
            fs::write(&entry_path, payload.as_bytes()).expect("write regular file entry");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&entry_path, fs::Permissions::from_mode(0o755)).expect("chmod executable file");
            }
        } else {
            // Directory entry with nested files, executable, symlink, shared content, and refs.
            fs::create_dir_all(entry_path.join("bin")).expect("mkdir bin");
            fs::create_dir_all(entry_path.join("share/doc")).expect("mkdir share/doc");
            fs::create_dir_all(entry_path.join("empty-sub")).expect("mkdir empty-sub");

            // Shared identical content across entries to exercise blob deduplication.
            fs::write(entry_path.join("share/LICENSE"), b"AGPL-3.0-or-later\ncommon-license-blob\n")
                .expect("write shared license");

            // Cross-reference payload: full path ref to earlier dep, hash-only ref, and self ref.
            let dep_a = idx.saturating_sub(1);
            let dep_b = idx / 2;
            let script_body = format!(
                "#!/bin/sh\n# dep_a={store_prefix}/{}\n# dep_b_hash={}\n# self={}\necho pkg-{idx}\n",
                bases[dep_a], hashes[dep_b], hashes[idx],
            );
            let bin_path = entry_path.join("bin/tool");
            fs::write(&bin_path, script_body.as_bytes()).expect("write bin/tool");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("chmod bin/tool");
                std::os::unix::fs::symlink("../share/LICENSE", entry_path.join("bin/license-link"))
                    .expect("create relative symlink");
            }

            // Deterministic ~24 KiB data file (plus 64 KiB chunk-boundary straddle on selected entries).
            let mut data_buf = Vec::with_capacity(24 * 1024);
            for line in 0..384usize {
                let line_str = format!("pkg={idx:04} rec={line:04} payload=mantle-m2-parallel-adopt-data\n");
                data_buf.extend_from_slice(line_str.as_bytes());
            }
            if idx % 19 == 0 {
                // Place a hash straddling the 64 KiB read buffer boundary.
                let pad_len = 65_536usize.saturating_sub(16).saturating_sub(data_buf.len());
                data_buf.resize(data_buf.len().saturating_add(pad_len), b'Z');
                data_buf.extend_from_slice(hashes[0].as_bytes());
                data_buf.extend_from_slice(b"-boundary-tail\n");
            }
            fs::write(entry_path.join("share/doc/data.txt"), &data_buf).expect("write data.txt");
        }

        full_paths.push(full_path);
    }

    full_paths
}

fn test_signing_key() -> SigningKey<ed25519_dalek::SigningKey> {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0x42u8; 32]);
    SigningKey::new("mantle-test-1".to_string(), secret)
}

#[cfg(unix)]
fn test_verifying_key() -> nix_compat::narinfo::VerifyingKey {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0x42u8; 32]);
    nix_compat::narinfo::VerifyingKey::new("mantle-test-1".to_string(), secret.verifying_key())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_adopt_matches_single_path_and_is_deterministic_across_runs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_store_dir = temp.path().join("nix-store");
    let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
    let paths = seed_synthetic_store_entries(&fake_store_dir, &store_prefix, 112);
    let signing_key = test_signing_key();

    // Store A: sequential single-path adoption baseline.
    let store_single = open_snix_store(temp.path().join("state-single"), &store_prefix, fake_store_dir.clone()).await;
    let mut single_entries = Vec::with_capacity(paths.len());
    for path in &paths {
        let report = adopt_store_paths(&store_single, std::slice::from_ref(path), Some(&signing_key))
            .await
            .expect("single-path adopt");
        assert_eq!(report.adopted, 1);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.paths.len(), 1);
        single_entries.push(report.paths.into_iter().next().expect("one entry"));
    }

    // Store B: parallel batched adoption run #1.
    let store_batch_1 = open_snix_store(temp.path().join("state-batch-1"), &store_prefix, fake_store_dir.clone()).await;
    let batch_report_1 = adopt_store_paths(&store_batch_1, &paths, Some(&signing_key)).await.expect("batch adopt #1");

    // Store C: parallel batched adoption run #2 (repeated run for determinism check).
    let store_batch_2 = open_snix_store(temp.path().join("state-batch-2"), &store_prefix, fake_store_dir.clone()).await;
    let batch_report_2 = adopt_store_paths(&store_batch_2, &paths, Some(&signing_key)).await.expect("batch adopt #2");

    // Bit-for-bit identical across repeated runs.
    assert_eq!(batch_report_1, batch_report_2, "repeated parallel adopt runs must be bit-for-bit identical");
    assert_eq!(batch_report_1.store_prefix, store_prefix);
    assert_eq!(batch_report_1.adopted, u64::try_from(paths.len()).expect("len fits u64"));
    assert_eq!(batch_report_1.skipped, 0);
    assert_eq!(batch_report_1.paths.len(), single_entries.len());

    // Exact index-by-index parity with single-path adoption + persisted PathInfo & NAR integrity.
    for (idx, (batch_entry, single_entry)) in batch_report_1.paths.iter().zip(single_entries.iter()).enumerate() {
        assert_eq!(batch_entry, single_entry, "AdoptPathEntry mismatch at index {idx} ({})", batch_entry.store_path);

        let sp = StorePath::<String>::from_absolute_path_with_prefix(batch_entry.store_path.as_bytes(), &store_prefix)
            .expect("parse store path");
        let pi_single = store_single
            .pathinfo_service()
            .get(*sp.digest())
            .await
            .expect("get single PathInfo")
            .expect("single PathInfo present");
        let pi_batch = store_batch_1
            .pathinfo_service()
            .get(*sp.digest())
            .await
            .expect("get batch PathInfo")
            .expect("batch PathInfo present");

        assert_eq!(pi_batch.store_path, pi_single.store_path, "store_path mismatch at {idx}");
        assert_eq!(pi_batch.node, pi_single.node, "castore Node mismatch at {idx}");
        assert_eq!(pi_batch.references, pi_single.references, "references mismatch at {idx}");
        assert_eq!(pi_batch.nar_size, pi_single.nar_size, "nar_size mismatch at {idx}");
        assert_eq!(pi_batch.nar_sha256, pi_single.nar_sha256, "nar_sha256 mismatch at {idx}");
        assert_eq!(pi_batch.signatures, pi_single.signatures, "signatures mismatch at {idx}");

        // Re-render NAR from persisted castore blobs + directories.redb to verify full durability.
        let recomputed =
            calculate_nar_digests(&pi_batch.node, store_batch_1.blob_service(), store_batch_1.directory_service())
                .await
                .expect("recompute NAR from persisted castore");
        assert_eq!(recomputed.nar_size, batch_entry.nar_size);
        assert_eq!(NixHash::Sha256(recomputed.nar_sha256).to_sri_string(), batch_entry.nar_hash);
        assert_eq!(Some(HEXLOWER.encode(&recomputed.nar_blake3)).as_deref(), batch_entry.blake3.as_deref());
    }
}

#[tokio::test]
async fn re_adopt_hits_fast_skip_path_and_handles_batch_duplicates() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_store_dir = temp.path().join("nix-store");
    let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
    let paths = seed_synthetic_store_entries(&fake_store_dir, &store_prefix, 40);
    let store = open_snix_store(temp.path().join("state"), &store_prefix, fake_store_dir.clone()).await;

    // 1. Batch containing duplicate inputs in arbitrary order: [p0, p5, p0, p10, p5].
    let dup_batch = vec![
        paths[0].clone(),
        paths[5].clone(),
        paths[0].clone(),
        paths[10].clone(),
        paths[5].clone(),
    ];
    let dup_report = adopt_store_paths(&store, &dup_batch, None).await.expect("adopt with duplicates");
    assert_eq!(dup_report.adopted, 3);
    assert_eq!(dup_report.skipped, 2);
    assert_eq!(dup_report.paths.len(), 5);
    assert_eq!(dup_report.paths[0].status, AdoptPathStatus::Adopted);
    assert!(dup_report.paths[0].blake3.is_some());
    assert_eq!(dup_report.paths[1].status, AdoptPathStatus::Adopted);
    assert!(dup_report.paths[1].blake3.is_some());
    assert_eq!(dup_report.paths[2].status, AdoptPathStatus::Skipped);
    assert!(dup_report.paths[2].blake3.is_none());
    assert_eq!(dup_report.paths[2].nar_hash, dup_report.paths[0].nar_hash);
    assert_eq!(dup_report.paths[3].status, AdoptPathStatus::Adopted);
    assert_eq!(dup_report.paths[4].status, AdoptPathStatus::Skipped);
    assert_eq!(dup_report.paths[4].nar_hash, dup_report.paths[1].nar_hash);

    // 2. Mixed batch: 3 already present + 37 new entries -> exact input order preserved.
    let mixed_report = adopt_store_paths(&store, &paths, None).await.expect("mixed adopt");
    assert_eq!(mixed_report.adopted, 37);
    assert_eq!(mixed_report.skipped, 3);
    assert_eq!(mixed_report.paths.len(), paths.len());
    for (idx, entry) in mixed_report.paths.iter().enumerate() {
        assert_eq!(entry.store_path, paths[idx]);
        if matches!(idx, 0 | 5 | 10) {
            assert_eq!(entry.status, AdoptPathStatus::Skipped);
            assert!(entry.blake3.is_none());
        } else {
            assert_eq!(entry.status, AdoptPathStatus::Adopted);
            assert!(entry.blake3.is_some());
        }
    }

    // 3. Full re-adopt hits O(1) skip fast-path for all 40 entries.
    let repeat_report = adopt_store_paths(&store, &paths, None).await.expect("repeat adopt");
    assert_eq!(repeat_report.adopted, 0);
    assert_eq!(repeat_report.skipped, 40);
    for (idx, entry) in repeat_report.paths.iter().enumerate() {
        assert_eq!(entry.store_path, paths[idx]);
        assert_eq!(entry.status, AdoptPathStatus::Skipped);
        assert!(entry.blake3.is_none());
        assert_eq!(entry.nar_hash, mixed_report.paths[idx].nar_hash);
        assert_eq!(entry.nar_size, mixed_report.paths[idx].nar_size);
        assert_eq!(entry.references, mixed_report.paths[idx].references);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_valid_and_invalid_batch_fails_closed_without_partial_commits() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_store_dir = temp.path().join("nix-store");
    let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
    let valid_paths = seed_synthetic_store_entries(&fake_store_dir, &store_prefix, 24);
    let store = open_snix_store(temp.path().join("state"), &store_prefix, fake_store_dir.clone()).await;

    let assert_store_is_empty = |store: &StoreHandle, paths: &[String]| {
        let store_prefix = store_prefix.clone();
        let pathinfo_svc = store.pathinfo_service();
        let owned_paths = paths.to_vec();
        async move {
            for p in &owned_paths {
                let sp = StorePath::<String>::from_absolute_path_with_prefix(p.as_bytes(), &store_prefix)
                    .expect("parse valid path");
                assert!(
                    pathinfo_svc.get(*sp.digest()).await.expect("get pi").is_none(),
                    "failed batch must not leave partial PathInfo for {p}"
                );
            }
        }
    };

    // Case 1: valid paths + path outside store prefix.
    let outside = temp.path().join("outside-secret");
    fs::write(&outside, b"outside").expect("write outside");
    let mut batch_outside = valid_paths.clone();
    batch_outside.push(outside.to_string_lossy().into_owned());
    assert!(adopt_store_paths(&store, &batch_outside, None).await.is_err());
    assert_store_is_empty(&store, &valid_paths).await;

    // Case 2: valid paths + `..` traversal path.
    let mut batch_traversal = valid_paths.clone();
    batch_traversal.push(format!("{store_prefix}/../nix-store/{}", synthetic_store_base(0)));
    assert!(adopt_store_paths(&store, &batch_traversal, None).await.is_err());
    assert_store_is_empty(&store, &valid_paths).await;

    // Case 3: valid paths + root symlink inside store prefix.
    #[cfg(unix)]
    {
        let sym_base = format!("{}-evil-root-symlink", deterministic_nix_hash(900));
        let sym_path = fake_store_dir.join(&sym_base);
        std::os::unix::fs::symlink(&outside, &sym_path).expect("create root symlink");
        let mut batch_symlink = valid_paths.clone();
        batch_symlink.push(format!("{store_prefix}/{sym_base}"));
        let err = adopt_store_paths(&store, &batch_symlink, None).await.expect_err("root symlink must fail");
        assert!(err.to_string().contains("must not be a symlink"));
        assert_store_is_empty(&store, &valid_paths).await;
        fs::remove_file(&sym_path).expect("cleanup symlink");
    }

    // Case 4: valid paths + directory containing forbidden `.unpkg` artifact (fails during worker
    // observation!).
    let unpkg_base = format!("{}-bad-unpkg-dir", deterministic_nix_hash(901));
    let unpkg_dir = fake_store_dir.join(&unpkg_base);
    fs::create_dir_all(&unpkg_dir).expect("mkdir bad unpkg dir");
    fs::write(unpkg_dir.join("dev.unpkg"), b"UNPK\x01\x00\x00\x00payload").expect("write forbidden unpkg");
    let mut batch_unpkg = valid_paths.clone();
    batch_unpkg.push(format!("{store_prefix}/{unpkg_base}"));
    let unpkg_err = adopt_store_paths(&store, &batch_unpkg, None).await.expect_err(".unpkg dir must fail closed");
    assert!(unpkg_err.to_string().contains(".unpkg") || unpkg_err.to_string().contains("forbidden"));
    assert_store_is_empty(&store, &valid_paths).await;
    fs::remove_dir_all(&unpkg_dir).expect("cleanup bad unpkg dir");

    // Case 5: digest collision within the same batch (same 32-char hash, different store name).
    let collision_hash = deterministic_nix_hash(902);
    let col_a = format!("{collision_hash}-alpha");
    let col_b = format!("{collision_hash}-beta");
    fs::write(fake_store_dir.join(&col_a), b"alpha").expect("write col_a");
    fs::write(fake_store_dir.join(&col_b), b"beta").expect("write col_b");
    let mut batch_collision = valid_paths.clone();
    batch_collision.push(format!("{store_prefix}/{col_a}"));
    batch_collision.push(format!("{store_prefix}/{col_b}"));
    let col_err = adopt_store_paths(&store, &batch_collision, None).await.expect_err("digest collision must fail");
    assert!(col_err.to_string().contains("collision"));
    assert_store_is_empty(&store, &valid_paths).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn batch_adopt_128_entries_throughput_and_skip_fast_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_store_dir = temp.path().join("nix-store");
    let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
    let entry_count: usize = 128;
    let paths = seed_synthetic_store_entries(&fake_store_dir, &store_prefix, entry_count);

    // Measure sequential 1-by-1 adoption (one redb commit per path).
    let store_seq = open_snix_store(temp.path().join("state-seq"), &store_prefix, fake_store_dir.clone()).await;
    let seq_start = Instant::now();
    for path in &paths {
        let rep = adopt_store_paths(&store_seq, std::slice::from_ref(path), None).await.expect("seq adopt");
        assert_eq!(rep.adopted, 1);
    }
    let seq_elapsed = seq_start.elapsed();
    let seq_ms = seq_elapsed.as_secs_f64() * 1_000.0;
    let seq_rate = (entry_count as f64) / seq_elapsed.as_secs_f64().max(1e-9);

    // Measure parallel batched adoption (all 128 entries in one adopt_store_paths call).
    let store_batch = open_snix_store(temp.path().join("state-batch"), &store_prefix, fake_store_dir.clone()).await;
    let batch_start = Instant::now();
    let batch_rep = adopt_store_paths(&store_batch, &paths, None).await.expect("batch adopt");
    let batch_elapsed = batch_start.elapsed();
    assert_eq!(batch_rep.adopted, u64::try_from(entry_count).expect("len fits u64"));
    assert_eq!(batch_rep.skipped, 0);
    let batch_ms = batch_elapsed.as_secs_f64() * 1_000.0;
    let batch_rate = (entry_count as f64) / batch_elapsed.as_secs_f64().max(1e-9);
    let speedup = seq_elapsed.as_secs_f64() / batch_elapsed.as_secs_f64().max(1e-9);

    // Measure re-adopt skip fast-path.
    let skip_start = Instant::now();
    let skip_rep = adopt_store_paths(&store_batch, &paths, None).await.expect("skip adopt");
    let skip_elapsed = skip_start.elapsed();
    assert_eq!(skip_rep.adopted, 0);
    assert_eq!(skip_rep.skipped, u64::try_from(entry_count).expect("len fits u64"));
    let skip_ms = skip_elapsed.as_secs_f64() * 1_000.0;
    let skip_rate = (entry_count as f64) / skip_elapsed.as_secs_f64().max(1e-9);

    eprintln!(
        "parallel_adopt benchmark ({entry_count} entries): \
         single-path={seq_ms:.2}ms ({seq_rate:.1} paths/sec) | \
         batch-parallel={batch_ms:.2}ms ({batch_rate:.1} paths/sec) | \
         speedup={speedup:.2}x | \
         re-adopt-skip={skip_ms:.2}ms ({skip_rate:.1} paths/sec)"
    );
}

#[cfg(unix)]
fn set_tree_read_only(root: &Path, read_only: bool) {
    use std::os::unix::fs::PermissionsExt as _;

    fn walk(path: &Path, read_only: bool) {
        let meta = fs::symlink_metadata(path).expect("stat overlay base member");
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.file_type().is_dir() {
            if !read_only {
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod dir rw");
            }
            for entry in fs::read_dir(path).expect("read overlay base dir") {
                let entry = entry.expect("overlay base dir entry");
                walk(&entry.path(), read_only);
            }
            if read_only {
                fs::set_permissions(path, fs::Permissions::from_mode(0o555)).expect("chmod dir ro");
            }
        } else {
            let mode = if read_only { 0o444 } else { 0o644 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod file");
        }
    }

    if root.exists() {
        walk(root, read_only);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_adopt_commits_atomically_on_overlay_store() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_store_dir = temp.path().join("nix-store");
    let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
    let paths = seed_synthetic_store_entries(&fake_store_dir, &store_prefix, 16);
    let signing_key = test_signing_key();

    // Seed read-only base store with the first 6 signed entries + trusted public key.
    let base_state = temp.path().join("base-state");
    {
        let base_store = open_snix_store(base_state.clone(), &store_prefix, fake_store_dir.clone()).await;
        let base_rep = adopt_store_paths(&base_store, &paths[..6], Some(&signing_key)).await.expect("seed base store");
        assert_eq!(base_rep.adopted, 6);
        assert_eq!(base_rep.skipped, 0);
        let pubkey_line = format!("{}\n", test_verifying_key());
        fs::write(base_state.join("overlay-trusted-public-keys"), pubkey_line)
            .expect("write overlay trusted public keys");
    }
    set_tree_read_only(&base_state, true);

    // Open overlay store over the read-only base and adopt all 16 entries in one batch.
    let overlay_state = temp.path().join("overlay-state");
    let overlay_store = StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir: overlay_state,
        output_dir: fake_store_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: store_prefix.clone(),
        base_state_dirs: vec![base_state.clone()],
    })
    .await
    .expect("open overlay store");

    let rep = adopt_store_paths(&overlay_store, &paths, Some(&signing_key)).await.expect("overlay batch adopt");
    assert_eq!(rep.skipped, 6, "entries already present in read-only base must be skipped");
    assert_eq!(rep.adopted, 10, "new entries must be adopted atomically into writable overlay");
    assert_eq!(rep.paths.len(), 16);
    for (idx, entry) in rep.paths.iter().enumerate() {
        assert_eq!(entry.store_path, paths[idx]);
        if idx < 6 {
            assert_eq!(entry.status, AdoptPathStatus::Skipped);
        } else {
            assert_eq!(entry.status, AdoptPathStatus::Adopted);
            let sp = StorePath::<String>::from_absolute_path_with_prefix(entry.store_path.as_bytes(), &store_prefix)
                .expect("parse overlay store path");
            let pi = overlay_store
                .pathinfo_service()
                .get(*sp.digest())
                .await
                .expect("get overlay PathInfo")
                .expect("overlay PathInfo persisted");
            let recomputed =
                calculate_nar_digests(&pi.node, overlay_store.blob_service(), overlay_store.directory_service())
                    .await
                    .expect("recompute overlay NAR");
            assert_eq!(recomputed.nar_size, entry.nar_size);
        }
    }

    drop(overlay_store);
    set_tree_read_only(&base_state, false);
}

#[cfg(unix)]
struct DirModeRestoreGuard {
    dirs: Vec<PathBuf>,
}

#[cfg(unix)]
impl DirModeRestoreGuard {
    fn lock_unreadable(dirs: Vec<PathBuf>) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        for dir in &dirs {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).expect("chmod dir 0000");
        }
        Self { dirs }
    }

    fn restore_now(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        for dir in self.dirs.drain(..) {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        }
    }
}

#[cfg(unix)]
impl Drop for DirModeRestoreGuard {
    fn drop(&mut self) {
        self.restore_now();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incremental_dirty_closure_adopt_skips_already_adopted_paths_without_rehash() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_store_dir = temp.path().join("nix-store");
    let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
    fs::create_dir_all(&fake_store_dir).expect("create fake store dir");

    const EXISTING_CLOSURE_LEN: usize = 25;
    let mut existing_bases = Vec::with_capacity(EXISTING_CLOSURE_LEN);
    let mut existing_dirs = Vec::with_capacity(EXISTING_CLOSURE_LEN);
    let mut existing_full_paths = Vec::with_capacity(EXISTING_CLOSURE_LEN);

    for idx in 0..EXISTING_CLOSURE_LEN {
        let base = synthetic_store_base(idx);
        let dir = fake_store_dir.join(&base);
        fs::create_dir_all(dir.join("data")).expect("mkdir data");

        let mut payload = Vec::with_capacity(128 * 1024);
        let header = if idx == 0 {
            format!("base-leaf-{idx:04}\n")
        } else {
            format!(
                "node-{idx:04}\nprev={store_prefix}/{}\nmid={store_prefix}/{}\n",
                existing_bases[idx - 1],
                existing_bases[idx / 2],
            )
        };
        payload.extend_from_slice(header.as_bytes());
        while payload.len() < 128 * 1024 {
            payload.extend_from_slice(format!("pkg={idx:04}-block-{:06}\n", payload.len()).as_bytes());
        }
        fs::write(dir.join("data/payload.bin"), &payload).expect("write payload.bin");

        existing_full_paths.push(format!("{store_prefix}/{base}"));
        existing_dirs.push(dir);
        existing_bases.push(base);
    }

    let store = open_snix_store(temp.path().join("state"), &store_prefix, fake_store_dir.clone()).await;
    let closure_opts = AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: true,
    };

    // 1. Cold adopt of the 25-path transitive closure from its top root.
    let cold_start = Instant::now();
    let cold = adopt_store_paths_with_options(
        &store,
        std::slice::from_ref(existing_full_paths.last().expect("25 paths")),
        None,
        closure_opts,
    )
    .await
    .expect("cold 25-path zero-copy closure adopt");
    let cold_elapsed = cold_start.elapsed();

    assert!(cold.zero_copy);
    assert!(cold.closure);
    assert_eq!(cold.adopted, EXISTING_CLOSURE_LEN as u64);
    assert_eq!(cold.skipped, 0);
    assert_eq!(cold.skipped_already_present_count, 0);
    assert_eq!(cold.paths.len(), EXISTING_CLOSURE_LEN);
    assert_eq!(cold.store_backed_blobs_registered, EXISTING_CLOSURE_LEN as u64);
    assert!(cold.paths.iter().all(|entry| entry.status == AdoptPathStatus::Adopted && !entry.already_present));

    // 2. Add 1 new leaf root referencing the already-adopted 25-path closure.
    let new_leaf_base = synthetic_store_base(EXISTING_CLOSURE_LEN);
    let new_leaf_dir = fake_store_dir.join(&new_leaf_base);
    fs::create_dir_all(&new_leaf_dir).expect("mkdir new leaf");
    fs::write(
        new_leaf_dir.join("manifest.txt"),
        format!("new-leaf-root -> {}\n", existing_full_paths[EXISTING_CLOSURE_LEN - 1]).as_bytes(),
    )
    .expect("write new leaf manifest");
    let new_leaf_full = format!("{store_prefix}/{new_leaf_base}");

    // Prove zero filesystem walks / reads / BLAKE3 hashing on all 25 existing paths:
    // lock all 25 existing directories unreadable (0o000) so any attempt to read_dir or
    // open files inside them fails immediately on non-root Unix.
    #[cfg(unix)]
    let mut lock_guard = DirModeRestoreGuard::lock_unreadable(existing_dirs.clone());

    let warm_start = Instant::now();
    let warm = adopt_store_paths_with_options(&store, std::slice::from_ref(&new_leaf_full), None, closure_opts)
        .await
        .expect("warm incremental closure adopt must skip all 25 existing paths without walking them");
    let warm_elapsed = warm_start.elapsed();

    assert_eq!(warm.adopted, 1, "only the 1 new leaf root should be adopted");
    assert_eq!(warm.skipped, EXISTING_CLOSURE_LEN as u64, "all 25 existing paths must be skipped");
    assert_eq!(warm.skipped_already_present_count, EXISTING_CLOSURE_LEN as u64);
    assert_eq!(warm.paths.len(), EXISTING_CLOSURE_LEN + 1);
    assert_eq!(
        warm.store_backed_blobs_registered, 1,
        "only the 1 file inside the new leaf root should be hashed and registered"
    );

    assert_eq!(warm.paths[0].store_path, new_leaf_full);
    assert_eq!(warm.paths[0].status, AdoptPathStatus::Adopted);
    assert!(!warm.paths[0].already_present);
    assert!(warm.paths[0].blake3.is_some());
    for skipped_entry in &warm.paths[1..] {
        assert_eq!(skipped_entry.status, AdoptPathStatus::Skipped);
        assert!(skipped_entry.already_present, "skipped closure member must have already_present == true");
        assert!(skipped_entry.blake3.is_none());
    }

    // 3. Second idempotent run adopts 0 and completes purely via fast PathInfo lookups.
    let idempotent_start = Instant::now();
    let idempotent = adopt_store_paths_with_options(&store, std::slice::from_ref(&new_leaf_full), None, closure_opts)
        .await
        .expect("idempotent closure adopt must succeed without walking already-adopted paths");
    let idempotent_elapsed = idempotent_start.elapsed();

    assert_eq!(idempotent.adopted, 0);
    assert_eq!(idempotent.skipped, (EXISTING_CLOSURE_LEN + 1) as u64);
    assert_eq!(idempotent.skipped_already_present_count, (EXISTING_CLOSURE_LEN + 1) as u64);
    assert_eq!(idempotent.paths.len(), EXISTING_CLOSURE_LEN + 1);
    assert_eq!(idempotent.store_backed_blobs_registered, 0);
    assert!(
        idempotent
            .paths
            .iter()
            .all(|entry| entry.status == AdoptPathStatus::Skipped && entry.already_present && entry.blake3.is_none())
    );
    assert!(
        idempotent_elapsed < std::time::Duration::from_secs(2),
        "idempotent closure adopt should complete quickly, took {idempotent_elapsed:?}"
    );

    #[cfg(unix)]
    lock_guard.restore_now();

    // Confirm the newly adopted leaf PathInfo is complete and renders its exact NAR.
    let leaf_sp =
        StorePath::<String>::from_absolute_path_with_prefix(new_leaf_full.as_bytes(), &store_prefix).expect("parse");
    let leaf_pi = store.pathinfo_service().get(*leaf_sp.digest()).await.expect("get pi").expect("leaf pi present");
    let recomputed = calculate_nar_digests(&leaf_pi.node, store.blob_service(), store.directory_service())
        .await
        .expect("recompute leaf NAR");
    assert_eq!(recomputed.nar_size, warm.paths[0].nar_size);
    assert_eq!(NixHash::Sha256(recomputed.nar_sha256).to_sri_string(), warm.paths[0].nar_hash);

    eprintln!(
        "incremental dirty-closure adopt (25 existing + 1 new): \
         cold={:.2}ms | warm_incremental={:.2}ms | idempotent={:.2}ms",
        cold_elapsed.as_secs_f64() * 1_000.0,
        warm_elapsed.as_secs_f64() * 1_000.0,
        idempotent_elapsed.as_secs_f64() * 1_000.0,
    );
}
