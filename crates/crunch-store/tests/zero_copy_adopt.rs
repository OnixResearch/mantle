#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crunch_store::AdoptBlobMode;
use crunch_store::AdoptOptions;
use crunch_store::AdoptPathStatus;
use crunch_store::RuntimeClosureQueryOptions;
use crunch_store::STORE_BACKED_BLOBS_INDEX_FILENAME;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::adopt_store_paths;
use crunch_store::adopt_store_paths_with_options;
use crunch_store::calculate_nar_digests;
use crunch_store::export_castore_to_disk;
use crunch_store::resolve_closure;
use crunch_store::store_runtime_closure;
use data_encoding::HEXLOWER;
use nix_compat::narinfo::SigningKey;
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

fn synthetic_store_base(index: usize, label: &str) -> String {
    format!("{}-{label}-{index:04}", deterministic_nix_hash(index))
}

fn test_signing_key() -> SigningKey<ed25519_dalek::SigningKey> {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0x55u8; 32]);
    SigningKey::new("mantle-zero-copy-1".to_string(), secret)
}

#[cfg(unix)]
fn test_verifying_key() -> nix_compat::narinfo::VerifyingKey {
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0x55u8; 32]);
    nix_compat::narinfo::VerifyingKey::new("mantle-zero-copy-1".to_string(), secret.verifying_key())
}

fn count_regular_files_and_bytes(root: &Path) -> (usize, u64) {
    if !root.exists() {
        return (0, 0);
    }
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&path) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let entry_path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push(entry_path);
            } else if meta.file_type().is_file() {
                files = files.saturating_add(1);
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    (files, bytes)
}

fn seed_diverse_entries(store_root: &Path, store_prefix: &str, count: usize) -> Vec<String> {
    assert!(count >= 4);
    fs::create_dir_all(store_root).expect("mkdir store root");
    let bases: Vec<String> = (0..count).map(|idx| synthetic_store_base(idx, "zc")).collect();
    let hashes: Vec<String> = (0..count).map(deterministic_nix_hash).collect();
    let mut full_paths = Vec::with_capacity(count);

    for idx in 0..count {
        let entry_path = store_root.join(&bases[idx]);
        let full_path = format!("{store_prefix}/{}", bases[idx]);
        if idx == 0 {
            fs::write(&entry_path, b"").expect("write empty file");
        } else if idx % 11 == 0 {
            let body =
                format!("single-file-{idx}\nref={store_prefix}/{}\nprev={store_prefix}/{}\n", bases[0], bases[idx - 1]);
            fs::write(&entry_path, body.as_bytes()).expect("write single file");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&entry_path, fs::Permissions::from_mode(0o755)).expect("chmod");
            }
        } else {
            fs::create_dir_all(entry_path.join("bin")).expect("mkdir bin");
            fs::create_dir_all(entry_path.join("share/doc")).expect("mkdir share/doc");
            fs::create_dir_all(entry_path.join("empty")).expect("mkdir empty");
            fs::write(entry_path.join("share/LICENSE"), b"shared-license-payload-for-dedup\n").expect("write license");

            let dep = idx.saturating_sub(1);
            let script =
                format!("#!/bin/sh\n# dep={store_prefix}/{}\n# self={}\necho zc-{idx}\n", bases[dep], hashes[idx]);
            let bin_path = entry_path.join("bin/app");
            fs::write(&bin_path, script.as_bytes()).expect("write bin/app");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("chmod bin/app");
                std::os::unix::fs::symlink("../share/LICENSE", entry_path.join("bin/license-link")).expect("symlink");
            }

            let mut data = format!("entry={idx:04}\n").into_bytes();
            data.resize(8192, b'A');
            if idx % 13 == 0 {
                let pad = 65_536usize.saturating_sub(16).saturating_sub(data.len());
                data.resize(data.len().saturating_add(pad), b'Q');
                data.extend_from_slice(hashes[0].as_bytes());
                data.extend_from_slice(b"-boundary\n");
            }
            fs::write(entry_path.join("share/doc/blob.dat"), &data).expect("write blob.dat");
        }
        full_paths.push(full_path);
    }
    full_paths
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_copy_adopt_writes_zero_blobs_matches_copy_adopt_and_serves_reads_across_reopen() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    let paths = seed_diverse_entries(&store_root, &store_prefix, 64);
    let signing_key = test_signing_key();

    // Baseline: standard copy-blobs adoption.
    let state_copy = temp.path().join("state-copy");
    let store_copy = open_snix_store(state_copy.clone(), &store_prefix, store_root.clone()).await;
    let copy_report = adopt_store_paths(&store_copy, &paths, Some(&signing_key)).await.expect("copy adopt");
    let (copy_blob_files, copy_blob_bytes) = count_regular_files_and_bytes(&state_copy.join("blobs"));
    assert!(copy_blob_files > 0, "baseline copy adopt must materialize blobs");
    assert!(copy_blob_bytes > 0, "baseline copy adopt must write blob bytes");

    // Zero-copy store-backed adoption.
    let state_zc = temp.path().join("state-zero-copy");
    let store_zc = open_snix_store(state_zc.clone(), &store_prefix, store_root.clone()).await;
    let zc_report = adopt_store_paths_with_options(&store_zc, &paths, Some(&signing_key), AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect("zero-copy adopt");

    assert!(zc_report.zero_copy);
    assert!(!zc_report.closure);
    assert!(zc_report.store_backed_blobs_registered > 0);
    assert_eq!(zc_report.adopted, u64::try_from(paths.len()).expect("len"));
    assert_eq!(zc_report.skipped, 0);
    assert_eq!(zc_report.paths, copy_report.paths, "zero-copy AdoptPathEntry records must match copy adopt exactly");

    // Verify 0 blob files / 0 blob bytes were duplicated into <state_dir>/blobs.
    let (zc_blob_files, zc_blob_bytes) = count_regular_files_and_bytes(&state_zc.join("blobs"));
    assert_eq!(zc_blob_files, 0, "zero-copy adopt must write 0 blob files into <state_dir>/blobs");
    assert_eq!(zc_blob_bytes, 0, "zero-copy adopt must duplicate 0 bytes into <state_dir>/blobs");
    assert!(state_zc.join(STORE_BACKED_BLOBS_INDEX_FILENAME).is_file());

    // Drop and reopen fresh from disk (simulating a brand-new process).
    drop(store_zc);
    let reopened = open_snix_store(state_zc.clone(), &store_prefix, store_root.clone()).await;

    // 1) `store list` parity: all 64 paths present.
    let listed = reopened.list_pathinfos_with_layer().await.expect("list pathinfos");
    assert_eq!(listed.len(), paths.len());

    // 2) Exact PathInfo parity + completeness + NAR re-rendering + closure resolution.
    for (idx, path_str) in paths.iter().enumerate() {
        let sp = StorePath::<String>::from_absolute_path_with_prefix(path_str.as_bytes(), &store_prefix)
            .expect("parse store path");
        let pi_copy = store_copy
            .pathinfo_service()
            .get(*sp.digest())
            .await
            .expect("get copy pi")
            .expect("copy pi present");
        let pi_zc = reopened.pathinfo_service().get(*sp.digest()).await.expect("get zc pi").expect("zc pi present");

        assert_eq!(pi_zc.store_path, pi_copy.store_path, "store_path mismatch at {idx}");
        assert_eq!(pi_zc.node, pi_copy.node, "castore Node mismatch at {idx}");
        assert_eq!(pi_zc.references, pi_copy.references, "references mismatch at {idx}");
        assert_eq!(pi_zc.nar_size, pi_copy.nar_size, "nar_size mismatch at {idx}");
        assert_eq!(pi_zc.nar_sha256, pi_copy.nar_sha256, "nar_sha256 mismatch at {idx}");
        assert_eq!(pi_zc.signatures, pi_copy.signatures, "signatures mismatch at {idx}");

        assert!(
            reopened.castore_has_complete_content(&pi_zc.node).await.expect("completeness check"),
            "zero-copy entry {path_str} must pass recursive castore completeness"
        );

        let nar = calculate_nar_digests(&pi_zc.node, reopened.blob_service(), reopened.directory_service())
            .await
            .expect("re-render NAR via store-backed blob read-back");
        assert_eq!(nar.nar_size, pi_zc.nar_size);
        assert_eq!(nar.nar_sha256, pi_zc.nar_sha256);
        assert_eq!(Some(HEXLOWER.encode(&nar.nar_blake3)).as_deref(), zc_report.paths[idx].blake3.as_deref());
    }

    // 3) `store info` runtime closure explanation + `resolve_closure` on the top entry.
    let top_sp = StorePath::<String>::from_absolute_path_with_prefix(paths.last().unwrap().as_bytes(), &store_prefix)
        .expect("parse top store path");
    let closure =
        resolve_closure(&top_sp, reopened.pathinfo_service().as_ref(), None, StoreFallbackMode::Strict, &store_prefix)
            .await
            .expect("resolve_closure on zero-copy store");
    assert_eq!(closure.paths.len(), paths.len(), "chain closure must resolve all 64 paths");

    let explanation =
        store_runtime_closure(&reopened, std::slice::from_ref(&top_sp), RuntimeClosureQueryOptions::local_only(true))
            .await
            .expect("store_runtime_closure must succeed on zero-copy adopted entries");
    assert_eq!(explanation.members.len(), paths.len());

    // 4) Direct export-store read-back reconstructs a directory entry cleanly to another path.
    let sample_sp =
        StorePath::<String>::from_absolute_path_with_prefix(paths[5].as_bytes(), &store_prefix).expect("parse sample");
    let sample_pi = reopened.pathinfo_service().get(*sample_sp.digest()).await.expect("get").expect("present");
    let export_dest = temp.path().join("re-exported-sample");
    export_castore_to_disk(
        &sample_pi.node,
        export_dest.to_str().expect("utf8"),
        &reopened.blob_service(),
        &reopened.directory_service(),
    )
    .await
    .expect("export from zero-copy store-backed blobs");
    assert!(export_dest.join("bin/app").is_file());
    assert_eq!(
        fs::read(export_dest.join("share/LICENSE")).expect("read exported license"),
        b"shared-license-payload-for-dedup\n"
    );

    // Still 0 blobs in <state_dir>/blobs after all reads and exports.
    let (zc_blob_files_after, _) = count_regular_files_and_bytes(&state_zc.join("blobs"));
    assert_eq!(zc_blob_files_after, 0);
}

#[tokio::test]
async fn zero_copy_adopt_fails_closed_when_backing_store_file_is_deleted_or_tampered() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    fs::create_dir_all(&store_root).expect("mkdir store");

    let base = synthetic_store_base(1, "tamper");
    let entry_dir = store_root.join(&base);
    fs::create_dir_all(&entry_dir).expect("mkdir entry");
    let data_file = entry_dir.join("payload.txt");
    fs::write(&data_file, b"exact-16-byte-ok").expect("write payload");
    let full = format!("{store_prefix}/{base}");

    let store = open_snix_store(temp.path().join("state"), &store_prefix, store_root.clone()).await;
    let report = adopt_store_paths_with_options(&store, std::slice::from_ref(&full), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect("zero-copy adopt");
    assert_eq!(report.adopted, 1);

    let sp = StorePath::<String>::from_absolute_path_with_prefix(full.as_bytes(), &store_prefix).expect("parse");
    let pi = store.pathinfo_service().get(*sp.digest()).await.expect("get").expect("present");
    assert!(store.castore_has_complete_content(&pi.node).await.expect("initial complete"));

    // 1) Same-length silent corruption -> BLAKE3 completeness check fails closed.
    fs::write(&data_file, b"EXACT-16-BYTE-XX").expect("corrupt bytes");
    assert!(
        !store.castore_has_complete_content(&pi.node).await.expect("completeness check"),
        "same-length byte tampering must fail BLAKE3 completeness verification"
    );

    // 2) Length mutation -> blob service fails closed immediately.
    fs::write(&data_file, b"truncated").expect("truncate");
    assert!(!store.castore_has_complete_content(&pi.node).await.expect("completeness check"));

    // 3) Backing file deletion -> fails closed.
    fs::remove_file(&data_file).expect("delete");
    assert!(!store.castore_has_complete_content(&pi.node).await.expect("completeness check"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_copy_closure_adopt_discovers_transitive_dag_cycles_and_missing_deps_atomically() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    fs::create_dir_all(&store_root).expect("mkdir store");

    let leaf_base = synthetic_store_base(1, "leaf");
    let mid_a_base = synthetic_store_base(2, "mid-a");
    let mid_b_base = synthetic_store_base(3, "mid-b");
    let cyc_a_base = synthetic_store_base(4, "cyc-a");
    let cyc_b_base = synthetic_store_base(5, "cyc-b");
    let root_base = synthetic_store_base(6, "root");
    let unrelated_base = synthetic_store_base(7, "unrelated");

    let mk_entry = |base: &str, body: String| {
        let dir = store_root.join(base);
        fs::create_dir_all(&dir).expect("mkdir entry");
        fs::write(dir.join("ref.txt"), body.as_bytes()).expect("write ref.txt");
        format!("{store_prefix}/{base}")
    };

    let leaf = mk_entry(&leaf_base, "leaf-no-refs\n".to_string());
    let mid_a = mk_entry(&mid_a_base, format!("depends on {leaf}\n"));
    let mid_b = mk_entry(&mid_b_base, format!("diamond depends on {leaf}\n"));
    let cyc_a = mk_entry(&cyc_a_base, format!("cycle -> {store_prefix}/{cyc_b_base}\n"));
    let cyc_b = mk_entry(&cyc_b_base, format!("cycle -> {store_prefix}/{cyc_a_base} and {leaf}\n"));
    let root =
        mk_entry(&root_base, format!("root -> {mid_a}\nroot -> {mid_b}\nroot -> {cyc_a}\nself -> {root_base}\n"));
    let unrelated = mk_entry(&unrelated_base, "not referenced by root\n".to_string());

    let state_dir = temp.path().join("state-closure");
    let store = open_snix_store(state_dir.clone(), &store_prefix, store_root.clone()).await;

    // Single call with ONLY `root` + `--zero-copy --closure` discovers all 6 transitive entries!
    let report = adopt_store_paths_with_options(&store, std::slice::from_ref(&root), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: true,
    })
    .await
    .expect("zero-copy closure adopt");

    assert!(report.zero_copy);
    assert!(report.closure);
    assert_eq!(report.adopted, 6);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.paths.len(), 6);
    assert_eq!(report.paths[0].store_path, root, "explicit input root must come first");

    let adopted_set: BTreeSet<&str> = report.paths.iter().map(|entry| entry.store_path.as_str()).collect();
    for expected in [&root, &mid_a, &mid_b, &leaf, &cyc_a, &cyc_b] {
        assert!(adopted_set.contains(expected.as_str()), "missing transitive closure member {expected}");
    }
    assert!(!adopted_set.contains(unrelated.as_str()), "unreferenced store entry must NOT be adopted");

    let (blob_files, blob_bytes) = count_regular_files_and_bytes(&state_dir.join("blobs"));
    assert_eq!(blob_files, 0);
    assert_eq!(blob_bytes, 0);

    // Second `--closure` run skips all 6 entries cleanly in O(1).
    let second = adopt_store_paths_with_options(&store, std::slice::from_ref(&root), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: true,
    })
    .await
    .expect("repeat closure adopt");
    assert_eq!(second.adopted, 0);
    assert_eq!(second.skipped, 6);
    assert_eq!(second.paths.len(), 6);

    // Partial-closure catch-up: adopt ONLY `root` into a fresh store, then run `--closure` on `root`.
    let state_partial = temp.path().join("state-partial");
    let store_partial = open_snix_store(state_partial.clone(), &store_prefix, store_root.clone()).await;
    let first_only_root =
        adopt_store_paths_with_options(&store_partial, std::slice::from_ref(&root), None, AdoptOptions {
            blob_mode: AdoptBlobMode::ZeroCopy,
            closure: false,
        })
        .await
        .expect("adopt root only");
    assert_eq!(first_only_root.adopted, 1);

    let catch_up = adopt_store_paths_with_options(&store_partial, std::slice::from_ref(&root), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: true,
    })
    .await
    .expect("closure catch-up from already-adopted root");
    assert_eq!(catch_up.skipped, 1, "already-adopted root must be skipped");
    assert_eq!(catch_up.adopted, 5, "all 5 missing transitive deps must be adopted");
    assert_eq!(catch_up.paths[0].status, AdoptPathStatus::Skipped);
    assert_eq!(count_regular_files_and_bytes(&state_partial.join("blobs")).0, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_copy_and_closure_reject_invalid_paths_without_partial_commits() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    fs::create_dir_all(&store_root).expect("mkdir store");

    let valid_base = synthetic_store_base(1, "valid");
    let bad_dep_base = synthetic_store_base(2, "bad-unpkg-dep");
    let root_to_bad_base = synthetic_store_base(3, "root-to-bad");
    let missing_dep_base = synthetic_store_base(4, "missing-dep");
    let root_to_missing_base = synthetic_store_base(5, "root-to-missing");

    fs::write(store_root.join(&valid_base), b"valid-file").expect("write valid");
    fs::create_dir_all(store_root.join(&bad_dep_base)).expect("mkdir bad dep");
    fs::write(store_root.join(&bad_dep_base).join("evil.unpkg"), b"UNPKG\0corrupt").expect("write unpkg");
    fs::write(store_root.join(&root_to_bad_base), format!("ref={store_prefix}/{bad_dep_base}").as_bytes())
        .expect("write root-to-bad");

    let valid_full = format!("{store_prefix}/{valid_base}");
    let root_to_bad_full = format!("{store_prefix}/{root_to_bad_base}");

    let state_dir = temp.path().join("state-fail-closed");
    let store = open_snix_store(state_dir.clone(), &store_prefix, store_root.clone()).await;

    // 1) Mixed batch with outside path fails closed with 0 commits.
    let outside = temp.path().join("outside-file");
    fs::write(&outside, b"outside").expect("write outside");
    assert!(
        adopt_store_paths_with_options(
            &store,
            &[valid_full.clone(), outside.to_string_lossy().into_owned()],
            None,
            AdoptOptions {
                blob_mode: AdoptBlobMode::ZeroCopy,
                closure: false,
            }
        )
        .await
        .is_err()
    );

    // 2) Path traversal fails closed.
    let traversal = format!("{store_prefix}/../outside-file");
    assert!(
        adopt_store_paths_with_options(&store, &[valid_full.clone(), traversal], None, AdoptOptions {
            blob_mode: AdoptBlobMode::ZeroCopy,
            closure: false,
        })
        .await
        .is_err()
    );

    // 3) Root symlink fails closed.
    #[cfg(unix)]
    {
        let sym_base = synthetic_store_base(9, "root-symlink");
        std::os::unix::fs::symlink(&outside, store_root.join(&sym_base)).expect("symlink");
        let sym_full = format!("{store_prefix}/{sym_base}");
        assert!(
            adopt_store_paths_with_options(&store, &[valid_full.clone(), sym_full], None, AdoptOptions {
                blob_mode: AdoptBlobMode::ZeroCopy,
                closure: false,
            })
            .await
            .is_err()
        );
    }

    // 4) Transitive closure dependency containing forbidden `.unpkg` fails closed with ZERO partial
    //    commits!
    assert!(
        adopt_store_paths_with_options(&store, std::slice::from_ref(&root_to_bad_full), None, AdoptOptions {
            blob_mode: AdoptBlobMode::ZeroCopy,
            closure: true,
        })
        .await
        .is_err(),
        "forbidden transitive dep must fail closed"
    );

    assert!(
        store.list_pathinfos_with_layer().await.expect("list").is_empty(),
        "failed batches/closures must leave pathinfo.redb completely empty"
    );
    assert!(
        !state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME).exists(),
        "failed zero-copy batches must not create store-backed-blobs.index"
    );
    assert_eq!(count_regular_files_and_bytes(&state_dir.join("blobs")).0, 0);

    // 5) Missing transitive dep referenced by an already-adopted PathInfo fails closed in `--closure`.
    fs::write(store_root.join(&missing_dep_base), b"ephemeral-dep").expect("write missing dep");
    fs::write(store_root.join(&root_to_missing_base), format!("ref={store_prefix}/{missing_dep_base}").as_bytes())
        .expect("write root-to-missing");
    let root_to_missing_full = format!("{store_prefix}/{root_to_missing_base}");
    adopt_store_paths_with_options(&store, std::slice::from_ref(&root_to_missing_full), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect("adopt root while dep still exists");
    fs::remove_file(store_root.join(&missing_dep_base)).expect("remove dep before closure run");
    let err = adopt_store_paths_with_options(&store, std::slice::from_ref(&root_to_missing_full), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: true,
    })
    .await
    .expect_err("closure must fail closed when a referenced dep is missing on disk and not in pathinfo");
    assert!(!err.to_string().is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_copy_base_store_works_as_read_only_overlay_base() {
    use std::os::unix::fs::PermissionsExt as _;

    fn chmod_tree_ro(path: &Path) {
        let meta = fs::symlink_metadata(path).expect("stat");
        if meta.file_type().is_dir() {
            for entry in fs::read_dir(path).expect("read_dir").flatten() {
                chmod_tree_ro(&entry.path());
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o555)).expect("chmod dir ro");
        } else if meta.file_type().is_file() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).expect("chmod file ro");
        }
    }

    fn chmod_tree_rw(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_dir() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    chmod_tree_rw(&entry.path());
                }
            }
        } else if meta.file_type().is_file() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    let paths = seed_diverse_entries(&store_root, &store_prefix, 12);
    let signing_key = test_signing_key();
    let verifying_key = test_verifying_key();

    let base_state = temp.path().join("base-state");
    fs::create_dir_all(&base_state).expect("mkdir base");
    fs::write(base_state.join("overlay-trusted-public-keys"), format!("{verifying_key}\n")).expect("write keys");
    let base_store = open_snix_store(base_state.clone(), &store_prefix, store_root.clone()).await;
    let base_report = adopt_store_paths_with_options(
        &base_store,
        std::slice::from_ref(paths.last().unwrap()),
        Some(&signing_key),
        AdoptOptions {
            blob_mode: AdoptBlobMode::ZeroCopy,
            closure: true,
        },
    )
    .await
    .expect("zero-copy closure adopt into base");
    assert_eq!(base_report.adopted, 12);
    assert_eq!(count_regular_files_and_bytes(&base_state.join("blobs")).0, 0);
    drop(base_store);

    chmod_tree_ro(&base_state);

    let overlay_state = temp.path().join("overlay-state");
    fs::create_dir_all(&overlay_state).expect("mkdir overlay");
    fs::write(overlay_state.join("overlay-trusted-public-keys"), format!("{verifying_key}\n")).expect("write keys");
    let overlay_store = StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir: overlay_state.clone(),
        output_dir: store_root.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: store_prefix.clone(),
        base_state_dirs: vec![base_state.clone()],
    })
    .await
    .expect("open overlay over zero-copy read-only base");

    let top_sp = StorePath::<String>::from_absolute_path_with_prefix(paths.last().unwrap().as_bytes(), &store_prefix)
        .expect("parse top");
    let top_pi = overlay_store
        .path_info_with_layer(&top_sp)
        .await
        .expect("lookup in overlay")
        .expect("present via base")
        .value;
    assert!(
        overlay_store
            .castore_has_complete_content(&top_pi.node)
            .await
            .expect("completeness through overlay"),
        "overlay must read zero-copy base blobs transparently from <store_prefix>"
    );
    let nar = calculate_nar_digests(&top_pi.node, overlay_store.blob_service(), overlay_store.directory_service())
        .await
        .expect("render NAR through overlay");
    assert_eq!(nar.nar_size, top_pi.nar_size);
    assert_eq!(nar.nar_sha256, top_pi.nar_sha256);

    drop(overlay_store);
    chmod_tree_rw(&base_state);
}

#[tokio::test]
async fn zero_copy_adopt_rejects_casita_backend_fail_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    fs::create_dir_all(&store_root).expect("mkdir store");
    let base = synthetic_store_base(1, "casita");
    fs::write(store_root.join(&base), b"hello").expect("write");
    let full = format!("{store_prefix}/{base}");

    let state_dir = temp.path().join("casita-state");
    fs::create_dir_all(&state_dir).expect("mkdir state");
    let secret = ed25519_dalek::SigningKey::from_bytes(&[0x77u8; 32]);
    let verifying = nix_compat::narinfo::VerifyingKey::new("casita-test-1".to_string(), secret.verifying_key());
    fs::write(state_dir.join("casita-trusted-public-keys"), format!("{verifying}\n")).expect("write casita trust");

    let store = StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Casita,
        state_dir,
        output_dir: store_root,
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: store_prefix,
        base_state_dirs: Vec::new(),
    })
    .await
    .expect("open Casita store");

    let err = adopt_store_paths_with_options(&store, &[full], None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect_err("zero-copy adopt must fail closed on Casita backend");
    assert!(err.to_string().contains("zero-copy"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_copy_batch_adopt_256_entries_writes_zero_blobs_in_one_atomic_transaction() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    let paths = seed_diverse_entries(&store_root, &store_prefix, 256);
    let state_dir = temp.path().join("state-256");
    let store = open_snix_store(state_dir.clone(), &store_prefix, store_root).await;

    let report = adopt_store_paths_with_options(&store, &paths, None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect("256-entry zero-copy batch adopt");

    assert_eq!(report.adopted, 256);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.paths.len(), 256);
    assert_eq!(count_regular_files_and_bytes(&state_dir.join("blobs")), (0, 0));

    let listed = store.list_pathinfos_with_layer().await.expect("list 256 entries");
    assert_eq!(listed.len(), 256);
}

#[cfg(unix)]
#[tokio::test]
async fn zero_copy_adopt_readonly_chmod_overwrite_chmod_0444_fails_closed_via_ctime() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    fs::create_dir_all(&store_root).expect("mkdir store");

    let base = synthetic_store_base(17, "immut-tamper");
    let entry_dir = store_root.join(&base);
    let systemd_dir = entry_dir.join("etc/systemd/system");
    fs::create_dir_all(&systemd_dir).expect("mkdir systemd dir");
    let data_file = systemd_dir.join("system-systemd\\x2dmute\\x2dconsole.slice");
    fs::write(&data_file, b"exact-16-byte-ok").expect("write systemd unit");
    fs::set_permissions(&data_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
    let original_mtime =
        filetime::FileTime::from_last_modification_time(&fs::symlink_metadata(&data_file).expect("stat"));
    // Wait past the 1s racy-git age guard so zero-copy adopt records an ImmutableStatStamp.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let full = format!("{store_prefix}/{base}");

    let state_dir = temp.path().join("state");
    let store = open_snix_store(state_dir.clone(), &store_prefix, store_root.clone()).await;
    let report = adopt_store_paths_with_options(&store, std::slice::from_ref(&full), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect("zero-copy adopt readonly systemd unit");
    assert_eq!(report.adopted, 1);

    let sp = StorePath::<String>::from_absolute_path_with_prefix(full.as_bytes(), &store_prefix).expect("parse");
    let pi = store.pathinfo_service().get(*sp.digest()).await.expect("get").expect("present");
    let file_digest = snix_castore::B3Digest::from(blake3::hash(b"exact-16-byte-ok").as_bytes());
    drop(store);

    // Fresh handle passes fast-path verified completeness on untouched read-only file.
    let mut reopened = open_snix_store(state_dir.clone(), &store_prefix, store_root.clone()).await;
    assert!(
        reopened.castore_node_verified_complete(&pi.node).await.expect("reopened verified complete"),
        "untouched read-only zero-copy entry must pass fast-path completeness"
    );
    drop(reopened);

    // Attack: chmod +w -> same-length overwrite -> restore original mtime -> chmod 0444.
    tokio::time::sleep(Duration::from_millis(20)).await;
    fs::set_permissions(&data_file, fs::Permissions::from_mode(0o644)).expect("chmod +w");
    fs::write(&data_file, b"EXACT-16-BYTE-XX").expect("overwrite same length");
    filetime::set_file_mtime(&data_file, original_mtime).expect("restore mtime");
    fs::set_permissions(&data_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");

    // Fresh handle must fail closed because kernel ctime changed, forcing full BLAKE3 rehash.
    let mut after_tamper = open_snix_store(state_dir, &store_prefix, store_root).await;
    assert!(
        !after_tamper.castore_node_verified_complete(&pi.node).await.expect("verified complete after tamper"),
        "chmod +w + same-length overwrite + chmod 0444 must fail closed via ctime invalidation"
    );
    assert!(
        !after_tamper.castore_has_complete_content(&pi.node).await.expect("full completeness after tamper"),
        "full BLAKE3 completeness check must also fail closed"
    );
    assert!(
        after_tamper.blob_service().open_read(&file_digest).await.expect("open_read after tamper").is_none(),
        "open_read defense-in-depth must refuse serving tampered bytes when ImmutableStatStamp mismatches"
    );

    fs::set_permissions(&data_file, fs::Permissions::from_mode(0o644)).expect("restore perms for cleanup");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlay_tamper_shadowing_intact_base_fails_closed_and_refuses_tampered_bytes() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use tokio::io::AsyncReadExt as _;

    fn chmod_tree(path: &Path, dir_mode: u32, file_mode: u32) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_dir() {
            if dir_mode & 0o200 != 0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(dir_mode));
            }
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    chmod_tree(&entry.path(), dir_mode, file_mode);
                }
            }
            if dir_mode & 0o200 == 0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(dir_mode));
            }
        } else if meta.file_type().is_file() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(file_mode));
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    fs::create_dir_all(&store_root).expect("mkdir store");

    let payload = b"shared-16-byte!!";
    let file_digest = snix_castore::B3Digest::from(blake3::hash(payload).as_bytes());
    let base_pkg = synthetic_store_base(31, "base-shadow");
    let overlay_pkg = synthetic_store_base(32, "overlay-shadow");
    let base_file = store_root.join(&base_pkg).join("payload.txt");
    let overlay_file = store_root.join(&overlay_pkg).join("payload.txt");
    fs::create_dir_all(base_file.parent().expect("parent")).expect("mkdir base pkg");
    fs::create_dir_all(overlay_file.parent().expect("parent")).expect("mkdir overlay pkg");
    fs::write(&base_file, payload).expect("write base file");
    fs::write(&overlay_file, payload).expect("write overlay file");
    fs::set_permissions(&base_file, fs::Permissions::from_mode(0o444)).expect("chmod base ro");
    fs::set_permissions(&overlay_file, fs::Permissions::from_mode(0o444)).expect("chmod overlay ro");

    // Wait past the 1s racy-git age guard so both layers record ImmutableStatStamp at adopt time.
    tokio::time::sleep(Duration::from_millis(1100)).await;

    let signing_key = test_signing_key();
    let verifying_key = test_verifying_key();

    let base_state = temp.path().join("base-state");
    fs::create_dir_all(&base_state).expect("mkdir base state");
    fs::write(base_state.join("overlay-trusted-public-keys"), format!("{verifying_key}\n")).expect("write base keys");
    let base_full = format!("{store_prefix}/{base_pkg}");
    let base_store = open_snix_store(base_state.clone(), &store_prefix, store_root.clone()).await;
    adopt_store_paths_with_options(&base_store, std::slice::from_ref(&base_full), Some(&signing_key), AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect("adopt base");
    drop(base_store);
    chmod_tree(&base_state, 0o555, 0o444);

    let overlay_state = temp.path().join("overlay-state");
    fs::create_dir_all(&overlay_state).expect("mkdir overlay state");
    fs::write(overlay_state.join("overlay-trusted-public-keys"), format!("{verifying_key}\n"))
        .expect("write overlay keys");
    let overlay_full = format!("{store_prefix}/{overlay_pkg}");
    let mut overlay_store = StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir: overlay_state.clone(),
        output_dir: store_root.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: store_prefix.clone(),
        base_state_dirs: vec![base_state.clone()],
    })
    .await
    .expect("open overlay");
    adopt_store_paths_with_options(
        &overlay_store,
        std::slice::from_ref(&overlay_full),
        Some(&signing_key),
        AdoptOptions {
            blob_mode: AdoptBlobMode::ZeroCopy,
            closure: false,
        },
    )
    .await
    .expect("adopt overlay");

    let overlay_sp =
        StorePath::<String>::from_absolute_path_with_prefix(overlay_full.as_bytes(), &store_prefix).expect("parse");
    let overlay_pi = overlay_store
        .path_info_with_layer(&overlay_sp)
        .await
        .expect("lookup overlay pi")
        .expect("present")
        .value;
    assert!(
        overlay_store
            .castore_node_verified_complete(&overlay_pi.node)
            .await
            .expect("initial overlay verified complete")
    );
    drop(overlay_store);

    // Tamper ONLY the overlay file while keeping the base file intact.
    tokio::time::sleep(Duration::from_millis(20)).await;
    fs::set_permissions(&overlay_file, fs::Permissions::from_mode(0o644)).expect("chmod overlay +w");
    fs::write(&overlay_file, b"TAMPERED-OVERLAY").expect("overwrite overlay file");
    fs::set_permissions(&overlay_file, fs::Permissions::from_mode(0o444)).expect("chmod overlay ro");

    let mut reopened_overlay = StoreHandle::open(StoreConfig {
        source_admission: None,
        backend: StoreBackend::Snix,
        state_dir: overlay_state,
        output_dir: store_root,
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: store_prefix,
        base_state_dirs: vec![base_state.clone()],
    })
    .await
    .expect("reopen overlay");
    assert!(
        !reopened_overlay
            .castore_node_verified_complete(&overlay_pi.node)
            .await
            .expect("verified complete after overlay tamper"),
        "tampered overlay file shadowing intact base file MUST return false"
    );
    match reopened_overlay.blob_service().open_read(&file_digest).await {
        Ok(Some(mut reader)) => {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.expect("read");
            assert_ne!(bytes.as_slice(), b"TAMPERED-OVERLAY", "open_read MUST NEVER serve tampered overlay bytes");
            panic!("expected open_read to fail closed on tampered overlay blob, but got reader");
        }
        Ok(None) | Err(_) => {}
    }

    drop(reopened_overlay);
    chmod_tree(&base_state, 0o755, 0o644);
    fs::set_permissions(&base_file, fs::Permissions::from_mode(0o644)).expect("restore base file perms");
    fs::set_permissions(&overlay_file, fs::Permissions::from_mode(0o644)).expect("restore overlay file perms");
}

#[cfg(unix)]
#[tokio::test]
async fn inner_corrupt_blob_shadowing_stamped_zero_copy_file_fails_closed() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use tokio::io::AsyncWriteExt as _;

    fn find_first_regular_file(root: &Path) -> Option<PathBuf> {
        let mut stack = vec![root.to_path_buf()];
        while let Some(path) = stack.pop() {
            for entry in fs::read_dir(&path).ok()?.flatten() {
                let p = entry.path();
                let meta = fs::symlink_metadata(&p).ok()?;
                if meta.file_type().is_dir() {
                    stack.push(p);
                } else if meta.file_type().is_file() {
                    return Some(p);
                }
            }
        }
        None
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store_root = temp.path().join("mantle-store");
    let store_prefix = store_root.to_str().expect("utf8").to_string();
    fs::create_dir_all(&store_root).expect("mkdir store");

    let base = synthetic_store_base(33, "inner-shadow");
    let data_file = store_root.join(&base).join("payload.txt");
    fs::create_dir_all(data_file.parent().expect("parent")).expect("mkdir pkg");
    let payload = b"good-inner-16byt";
    fs::write(&data_file, payload).expect("write payload");
    fs::set_permissions(&data_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
    tokio::time::sleep(Duration::from_millis(1100)).await;

    let full = format!("{store_prefix}/{base}");
    let state_dir = temp.path().join("state");
    let store = open_snix_store(state_dir.clone(), &store_prefix, store_root.clone()).await;
    adopt_store_paths_with_options(&store, std::slice::from_ref(&full), None, AdoptOptions {
        blob_mode: AdoptBlobMode::ZeroCopy,
        closure: false,
    })
    .await
    .expect("zero-copy adopt");

    let sp = StorePath::<String>::from_absolute_path_with_prefix(full.as_bytes(), &store_prefix).expect("parse");
    let pi = store.pathinfo_service().get(*sp.digest()).await.expect("get").expect("present");

    // Materialize the same digest into <state_dir>/blobs, then corrupt the inner blob file on disk.
    let mut writer = store.blob_service().open_write().await;
    writer.write_all(payload).await.expect("write inner blob");
    writer.close().await.expect("close inner blob");
    drop(store);

    let inner_chunk_file = find_first_regular_file(&state_dir.join("blobs").join("chunks"))
        .expect("inner chunk file materialized under <state_dir>/blobs/chunks");
    let corrupt_zstd = zstd::encode_all(&b"CORRUPT-INNER-XX"[..], 0).expect("zstd encode corrupt inner payload");
    fs::write(&inner_chunk_file, corrupt_zstd).expect("corrupt inner chunk on disk");

    // Reopen fresh handle: inner corrupt blob shadows the intact stamped store-backed file -> MUST
    // NOT hit the fast-path `Ok(true)`; ObjectStoreBlobService detects the corrupt chunk and fails
    // closed (`Ok(false)` or `Err`).
    let mut reopened = open_snix_store(state_dir, &store_prefix, store_root).await;
    let outcome = reopened.castore_node_verified_complete(&pi.node).await;
    assert!(
        !matches!(outcome, Ok(true)),
        "corrupt inner <state_dir>/blobs entry shadowing stamped store-backed file MUST fail closed, got {outcome:?}"
    );

    fs::set_permissions(&data_file, fs::Permissions::from_mode(0o644)).expect("restore perms");
}
