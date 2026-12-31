#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use crunch_rust_cache::store_ids::AbsentLookupLog;
use crunch_rust_cache::store_ids::ManifestValidationOutcome;
use crunch_rust_cache::store_ids::StoreFileIdentity;
use crunch_rust_cache::store_ids::StoreIdError;
use crunch_rust_cache::store_ids::StoreIdentityMemo;
use crunch_rust_cache::store_ids::StoreRootConfinement;
use crunch_rust_cache::store_ids::check_absent_lookups_on_disk;
use crunch_rust_cache::store_ids::revalidate_cc_manifest_on_disk;
use tempfile::TempDir;

fn make_store_dir(temp: &TempDir) -> (PathBuf, StoreRootConfinement) {
    let store = temp.path().join("store");
    fs::create_dir_all(&store).expect("create store root");
    let confinement = StoreRootConfinement::new([store.to_str().expect("utf8 store root")]).expect("valid confinement");
    (store, confinement)
}

#[test]
fn store_identity_memo_batch_hits_and_exact_abc_vector() {
    let temp = TempDir::new().expect("tempdir");
    let (store, confinement) = make_store_dir(&temp);

    let files: Vec<(PathBuf, &[u8])> = vec![
        (store.join("pkg-a/include/abc.h"), b"abc"),
        (store.join("pkg-a/include/empty.h"), b""),
        (store.join("pkg-b/include/defs.h"), b"#define MANTLE_VERSION 1\n"),
        (store.join("pkg-c/include/types.h"), b"typedef unsigned long u64;\n"),
    ];
    for (path, bytes) in &files {
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(path, bytes).expect("write fixture");
    }

    let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
    let memo = StoreIdentityMemo::new(confinement);

    // First batch: every file is a miss and hashed from disk.
    let first = memo.batch_identities(&paths);
    assert_eq!(first.len(), files.len());
    let stats_after_first = memo.stats();
    assert_eq!(stats_after_first.memo_misses, files.len() as u64);
    assert_eq!(stats_after_first.memo_hits, 0);
    assert_eq!(memo.len(), files.len());

    // Verify exact BLAKE3-256 and compact ekacache 128-bit vector for "abc".
    let abc_id = first[0].as_ref().expect("abc ok").expect("abc present");
    assert_eq!(abc_id.full_id(), "b3:6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85");
    assert_eq!(abc_id.compact_ekacache_id(), "C:6437b3ac38465133ffb63b75273a8db5");

    // Second batch: every lookup hits the memoized stamp with zero additional misses.
    let second = memo.batch_identities(&paths);
    let stats_after_second = memo.stats();
    assert_eq!(stats_after_second.memo_hits, files.len() as u64);
    assert_eq!(
        stats_after_second.memo_misses - stats_after_first.memo_misses,
        0,
        "second batch must not re-hash any unchanged store file"
    );

    for (index, ((_, raw_bytes), (r1, r2))) in files.iter().zip(first.iter().zip(second.iter())).enumerate() {
        let id1 = r1.as_ref().expect("first ok").expect("first present");
        let id2 = r2.as_ref().expect("second ok").expect("second present");
        let expected = StoreFileIdentity::hash_bytes(raw_bytes);
        assert_eq!(id1, expected, "file {index} first digest mismatch");
        assert_eq!(id2, expected, "file {index} second digest mismatch");
        assert_eq!(id1.full_id(), id2.full_id());
        assert_eq!(id1.compact_ekacache_id(), id2.compact_ekacache_id());
    }
}

#[test]
fn store_identity_memo_invalidates_on_gc_and_rebuild_at_same_path() {
    let temp = TempDir::new().expect("tempdir");
    let (store, confinement) = make_store_dir(&temp);
    let header_path = store.join("pkg/include/config.h");
    fs::create_dir_all(header_path.parent().expect("parent")).expect("mkdir");
    fs::write(&header_path, b"abc").expect("write v1");

    let memo = StoreIdentityMemo::new(confinement);
    let id_v1 = memo.identity_of(&header_path).expect("v1 ok").expect("v1 present");
    assert_eq!(id_v1.compact_ekacache_id(), "C:6437b3ac38465133ffb63b75273a8db5");
    assert_eq!(memo.stats().memo_misses, 1);
    assert_eq!(memo.stats().memo_hits, 0);

    // Repeat lookup hits memo.
    assert_eq!(memo.identity_of(&header_path).expect("v1 hit"), Some(id_v1));
    assert_eq!(memo.stats().memo_hits, 1);

    // Simulate GC + rebuild with new inode and new content/size via atomic rename.
    let staged_v2 = store.join("pkg/include/.config.h.rebuilt-v2");
    fs::write(&staged_v2, b"#define REBUILT_VERSION 2\n").expect("write staged v2");
    fs::rename(&staged_v2, &header_path).expect("atomic replace v2");

    let id_v2 = memo.identity_of(&header_path).expect("v2 ok").expect("v2 present");
    assert_ne!(id_v2, id_v1);
    assert_eq!(id_v2, StoreFileIdentity::hash_bytes(b"#define REBUILT_VERSION 2\n"));
    assert_eq!(memo.stats().memo_misses, 2);
    assert_eq!(memo.stats().invalidations, 1);
    assert_eq!(memo.len(), 1);

    // Simulate same-size atomic replacement (new inode, identical byte length).
    let staged_v3 = store.join("pkg/include/.config.h.rebuilt-v3");
    fs::write(&staged_v3, b"#define REBUILT_VERSION 3\n").expect("write staged v3");
    fs::rename(&staged_v3, &header_path).expect("atomic replace v3");

    let id_v3 = memo.identity_of(&header_path).expect("v3 ok").expect("v3 present");
    assert_ne!(id_v3, id_v2);
    assert_eq!(id_v3, StoreFileIdentity::hash_bytes(b"#define REBUILT_VERSION 3\n"));
    assert_eq!(memo.stats().memo_misses, 3);
    assert_eq!(memo.stats().invalidations, 2);
    assert_eq!(memo.len(), 1);
}

#[test]
fn store_identity_memo_strictly_enforces_security_confinement() {
    let temp = TempDir::new().expect("tempdir");
    let (store, confinement) = make_store_dir(&temp);
    let outside_dir = temp.path().join("outside");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    let outside_secret = outside_dir.join("secret.txt");
    fs::write(&outside_secret, b"TOP-SECRET-OUTSIDE-STORE").expect("write outside secret");

    let sibling_prefix_dir = temp.path().join("store-evil");
    fs::create_dir_all(&sibling_prefix_dir).expect("create sibling prefix dir");
    let sibling_file = sibling_prefix_dir.join("evil.h");
    fs::write(&sibling_file, b"evil").expect("write sibling file");

    let memo = StoreIdentityMemo::new(confinement);

    // 1. Path outside store root (/etc/hosts and temp outside file).
    assert!(matches!(memo.identity_of(Path::new("/etc/hosts")), Err(StoreIdError::OutsideStoreRoot { .. })));
    assert!(matches!(memo.identity_of(&outside_secret), Err(StoreIdError::OutsideStoreRoot { .. })));

    // 2. Prefix boundary attack (/.../store-evil/evil.h).
    assert!(matches!(memo.identity_of(&sibling_file), Err(StoreIdError::OutsideStoreRoot { .. })));

    // 3. Bare store root itself.
    assert!(matches!(memo.identity_of(&store), Err(StoreIdError::OutsideStoreRoot { .. })));

    // 4. Parent traversal (/store/../etc/hosts and /store/../outside/secret.txt).
    let traversal_etc = PathBuf::from(format!("{}/../etc/hosts", store.display()));
    assert!(matches!(
        memo.identity_of(&traversal_etc),
        Err(StoreIdError::InvalidPath {
            reason: "parent-traversal",
            ..
        })
    ));
    let traversal_outside = PathBuf::from(format!("{}/../outside/secret.txt", store.display()));
    assert!(matches!(
        memo.identity_of(&traversal_outside),
        Err(StoreIdError::InvalidPath {
            reason: "parent-traversal",
            ..
        })
    ));

    // 5. Relative path.
    assert!(matches!(
        memo.identity_of(Path::new("store/header.h")),
        Err(StoreIdError::InvalidPath {
            reason: "relative-path",
            ..
        })
    ));

    // 6. Symlink escapes (Unix).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        // Make outside secret unreadable too so any attempted open would fail loudly
        // even if confinement were somehow bypassed.
        fs::set_permissions(&outside_secret, fs::Permissions::from_mode(0o000)).expect("chmod 000");

        let abs_escape = store.join("escape_abs");
        symlink(&outside_secret, &abs_escape).expect("abs symlink");
        assert!(matches!(memo.identity_of(&abs_escape), Err(StoreIdError::SymlinkEscape { .. })));

        let rel_escape = store.join("escape_rel");
        symlink("../outside/secret.txt", &rel_escape).expect("rel symlink");
        assert!(matches!(memo.identity_of(&rel_escape), Err(StoreIdError::SymlinkEscape { .. })));

        let dir_escape = store.join("dir_escape");
        symlink(&outside_dir, &dir_escape).expect("dir symlink");
        assert!(matches!(memo.identity_of(&dir_escape.join("secret.txt")), Err(StoreIdError::SymlinkEscape { .. })));

        let dangling_escape = store.join("dangling_escape");
        symlink(outside_dir.join("does-not-exist"), &dangling_escape).expect("dangling escape symlink");
        assert!(matches!(memo.identity_of(&dangling_escape), Err(StoreIdError::SymlinkEscape { .. })));

        // Non-regular files inside the store (directory and Unix socket) return Ok(None).
        let subdir = store.join("non_regular_dir");
        fs::create_dir_all(&subdir).expect("subdir");
        assert_eq!(memo.identity_of(&subdir).expect("dir returns None"), None);

        let sock_path = store.join("control.sock");
        let _listener = UnixListener::bind(&sock_path).expect("bind unix socket");
        assert_eq!(memo.identity_of(&sock_path).expect("socket returns None"), None);

        // Restore permissions so TempDir cleanup succeeds cleanly.
        fs::set_permissions(&outside_secret, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }

    // Nothing was hashed or cached across all rejected/non-regular lookups!
    let stats = memo.stats();
    assert_eq!(stats.memo_hits, 0);
    assert_eq!(stats.memo_misses, 0);
    assert!(memo.is_empty());
}

#[test]
fn absent_lookup_log_prevents_header_shadowing_and_revalidates_cc_manifest() {
    let temp = TempDir::new().expect("tempdir");
    let (store, confinement) = make_store_dir(&temp);
    let build_tree = temp.path().join("build");
    let local_inc = build_tree.join("include");
    let src_dir = build_tree.join("src");
    fs::create_dir_all(&local_inc).expect("local include dir");
    fs::create_dir_all(&src_dir).expect("src dir");

    // Store header resolved via fallback `-I<store>/glibc/include`.
    let store_header = store.join("glibc/include/foo.h");
    fs::create_dir_all(store_header.parent().expect("parent")).expect("store header dir");
    fs::write(&store_header, b"#define FOO 1\n").expect("write store header");

    // Local source file outside the store.
    let local_source = src_dir.join("main.c");
    fs::write(&local_source, b"#include \"foo.h\"\nint main(void) { return FOO; }\n").expect("write main.c");

    // Earlier `-I` search path probed during compilation that did NOT exist yet.
    let shadowing_header = local_inc.join("foo.h");
    let other_absent = local_inc.join("bar.h");

    let absent_raw =
        format!("{}\n{}\n{}\n", shadowing_header.display(), other_absent.display(), shadowing_header.display());
    let absent_log = AbsentLookupLog::parse(&absent_raw).expect("parse absent log");
    assert_eq!(absent_log.len(), 2);

    let memo = StoreIdentityMemo::new(confinement);
    let store_header_id = memo.identity_of(&store_header).expect("store header").expect("present");
    let local_source_id = StoreFileIdentity::hash_bytes(b"#include \"foo.h\"\nint main(void) { return FOO; }\n");

    let mut present_inputs = BTreeMap::new();
    present_inputs.insert(store_header.to_str().expect("utf8").to_string(), store_header_id);
    present_inputs.insert(local_source.to_str().expect("utf8").to_string(), local_source_id);

    // Manifest digest binds both present inputs and absent lookups.
    let digest_with_absent = absent_log.manifest_digest(&present_inputs);
    let digest_without_absent = AbsentLookupLog::empty().manifest_digest(&present_inputs);
    assert_ne!(digest_with_absent, digest_without_absent);

    // Initially valid: all present inputs match and no absent path exists.
    assert_eq!(check_absent_lookups_on_disk(&absent_log), None);
    let outcome_valid = revalidate_cc_manifest_on_disk(&memo, &present_inputs, &absent_log).expect("revalidate valid");
    assert_eq!(outcome_valid, ManifestValidationOutcome::Valid);
    assert!(outcome_valid.is_valid());
    assert_eq!(memo.stats().memo_hits, 1, "store header lookup should hit daemon memo");

    // Now drop a shadowing header at the recorded absent path!
    fs::write(&shadowing_header, b"#define FOO 999\n").expect("write shadowing header");
    let expected_shadow_str = shadowing_header.to_str().expect("utf8").to_string();
    assert_eq!(check_absent_lookups_on_disk(&absent_log), Some(expected_shadow_str.clone()));

    let outcome_shadowed =
        revalidate_cc_manifest_on_disk(&memo, &present_inputs, &absent_log).expect("revalidate shadowed");
    assert_eq!(outcome_shadowed, ManifestValidationOutcome::ShadowedByNewFile {
        absent_path: expected_shadow_str,
    });
    assert!(!outcome_shadowed.is_valid());

    // Remove the shadowing header and mutate the local source -> StalePresentInput.
    fs::remove_file(&shadowing_header).expect("remove shadowing header");
    fs::write(&local_source, b"#include \"foo.h\"\nint main(void) { return FOO + 1; }\n").expect("mutate main.c");
    let outcome_stale = revalidate_cc_manifest_on_disk(&memo, &present_inputs, &absent_log).expect("revalidate stale");
    assert_eq!(outcome_stale, ManifestValidationOutcome::StalePresentInput {
        path: local_source.to_str().expect("utf8").to_string(),
    });

    // Delete the local source -> MissingInput.
    fs::remove_file(&local_source).expect("remove main.c");
    let outcome_missing =
        revalidate_cc_manifest_on_disk(&memo, &present_inputs, &absent_log).expect("revalidate missing");
    assert_eq!(outcome_missing, ManifestValidationOutcome::MissingInput {
        path: local_source.to_str().expect("utf8").to_string(),
    });
}

#[test]
fn store_identity_memo_bounded_capacity_eviction_and_thread_safety() {
    let temp = TempDir::new().expect("tempdir");
    let (store, confinement) = make_store_dir(&temp);

    let mut paths = Vec::new();
    let mut expected_ids = Vec::new();
    for index in 0..10_usize {
        let path = store.join(format!("pkg/header_{index:02}.h"));
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let payload = format!("/* header {index} */\n");
        fs::write(&path, payload.as_bytes()).expect("write header");
        expected_ids.push(StoreFileIdentity::hash_bytes(payload.as_bytes()));
        paths.push(path);
    }

    let memo = Arc::new(StoreIdentityMemo::with_capacity(confinement, 4));
    assert_eq!(memo.max_entries(), 4);

    for (path, expected) in paths.iter().zip(expected_ids.iter()) {
        let observed = memo.identity_of(path).expect("lookup ok").expect("present");
        assert_eq!(observed, *expected);
        assert!(memo.len() <= 4, "memo size {} exceeded max_entries 4", memo.len());
    }

    let stats = memo.stats();
    assert_eq!(stats.entries, 4);
    assert_eq!(stats.memo_misses, 10);
    assert_eq!(stats.evictions, 6);

    // Verify concurrent threads sharing the bounded memo always see exact digests
    // and never exceed capacity.
    let mut handles = Vec::new();
    for _ in 0..4 {
        let memo_clone = Arc::clone(&memo);
        let paths_clone = paths.clone();
        let expected_clone = expected_ids.clone();
        handles.push(thread::spawn(move || {
            let results = memo_clone.batch_identities(&paths_clone);
            for (result, expected) in results.into_iter().zip(expected_clone.into_iter()) {
                assert_eq!(result.expect("concurrent ok"), Some(expected));
            }
            assert!(memo_clone.len() <= 4);
        }));
    }
    for handle in handles {
        handle.join().expect("thread join");
    }
    assert!(memo.len() <= 4);
}
