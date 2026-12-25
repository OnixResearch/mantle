//! Integration tests for Leap 4 (`src/composefs_store.rs`):
//! - Deterministic 1,000-file `/mantle/store` closure -> `VerifiedComposefsImage` + `O(1)`
//!   zero-materialization `ComposefsMountPlan` (`< 5 ms` mount-plan generation).
//! - 4 KiB-block `fs-verity` Merkle tree & `O(log N)` inclusion proofs (SHA-256 & BLAKE3) where any
//!   1-bit flip in any page, leaf, sibling, CAS blob, or superblock fails closed.
//! - Content-addressed CAS blob deduplication storing only 1 physical CAS object across duplicate
//!   store entries.
//! - Fail-closed rejection of traversal (`..`), non-canonical prefixes, symlink escapes, and
//!   mount-option injection.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::time::Instant;

use crunch_store::store_prefix::MANTLE_STORE_ROOT;
use mantle::composefs_store::COMPOSEFS_MANIFEST_SCHEMA;
use mantle::composefs_store::COMPOSEFS_MOUNT_PLAN_SCHEMA;
use mantle::composefs_store::COMPOSEFS_SUPERBLOCK_SCHEMA;
use mantle::composefs_store::ComposefsEntryKind;
use mantle::composefs_store::EROFS_SUPER_MAGIC_V1;
use mantle::composefs_store::EROFS_SUPER_OFFSET_BYTES;
use mantle::composefs_store::FSVERITY_BLOCK_SIZE_BYTES;
use mantle::composefs_store::FsverityHashAlgorithm;
use mantle::composefs_store::build_composefs_closure_image;
use mantle::composefs_store::build_o1_mount_plan;
use mantle::composefs_store::compute_fsverity_merkle_tree;
use mantle::composefs_store::verify_composefs_manifest;
use mantle::composefs_store::verify_composefs_superblock_image;
use mantle::composefs_store::verify_entry_page_against_image;
use mantle::composefs_store::verify_fsverity_leaf_proof;
use mantle::composefs_store::verify_fsverity_page_proof;
use tempfile::TempDir;

fn count_physical_cas_objects(cas_dir: &Path) -> usize {
    let objects_dir = cas_dir.join("objects");
    if !objects_dir.is_dir() {
        return 0;
    }
    let mut total = 0usize;
    for shard_res in fs::read_dir(&objects_dir).expect("read cas/objects") {
        let shard = shard_res.expect("shard entry").path();
        if shard.is_dir() {
            for obj_res in fs::read_dir(&shard).expect("read cas shard") {
                if obj_res.expect("object entry").path().is_file() {
                    total += 1;
                }
            }
        }
    }
    total
}

fn populate_synthetic_1000_file_closure(root: &Path, reverse_order: bool) {
    let package_count = 20usize;
    let files_per_package = 50usize; // 20 * 50 = 1,000 regular files

    let pkg_indices: Vec<usize> = if reverse_order {
        (0..package_count).rev().collect()
    } else {
        (0..package_count).collect()
    };

    for pkg_idx in pkg_indices {
        let pkg_dir = root.join(format!("{pkg_idx:032x}-pkg-{pkg_idx:02}"));
        let bin_dir = pkg_dir.join("bin");
        let lib_dir = pkg_dir.join("lib");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        fs::create_dir_all(&lib_dir).expect("mkdir lib");

        let file_indices: Vec<usize> = if reverse_order {
            (0..files_per_package).rev().collect()
        } else {
            (0..files_per_package).collect()
        };

        for file_idx in file_indices {
            let global_idx = pkg_idx * files_per_package + file_idx;
            let (target_path, payload) = if file_idx % 5 == 0 {
                // Multi-page file (> 4 KiB) to exercise multi-level fs-verity Merkle trees.
                let mut data = vec![0u8; 5_000 + (file_idx * 17)];
                for (offset, byte) in data.iter_mut().enumerate() {
                    *byte = u8::try_from((global_idx.wrapping_mul(13).wrapping_add(offset)) % 251)
                        .expect("mod 251 fits u8");
                }
                (bin_dir.join(format!("tool-{file_idx:02}")), data)
            } else if file_idx % 7 == 0 {
                // Shared payload across packages to exercise CAS deduplication.
                let shared = format!("mantle-shared-runtime-chunk-{file_idx:02}\n").repeat(64);
                (lib_dir.join(format!("shared-{file_idx:02}.so")), shared.into_bytes())
            } else {
                let unique = format!("mantle-store-entry pkg={pkg_idx:02} file={file_idx:02} global={global_idx:04}\n");
                (lib_dir.join(format!("unit-{file_idx:02}.dat")), unique.into_bytes())
            };
            fs::write(&target_path, payload).expect("write closure file");

            #[cfg(unix)]
            if file_idx % 5 == 0 {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&target_path, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
            }
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("tool-00", bin_dir.join("current")).expect("create intra-closure symlink");
        }
    }
}

#[test]
fn synthetic_1000_file_closure_is_bit_identical_and_o1_mount_plan_under_5ms() {
    let tmp = TempDir::new().expect("create tempdir");

    // Two identically named closures populated in opposite orders to prove traversal/sorting
    // determinism.
    let closure_a = tmp.path().join("run-a/store-gen-1000");
    let closure_b = tmp.path().join("run-b/store-gen-1000");
    populate_synthetic_1000_file_closure(&closure_a, false);
    populate_synthetic_1000_file_closure(&closure_b, true);

    let cas_dir = tmp.path().join("cas");
    let manifest_a = tmp.path().join("out-a/composefs-manifest.json");
    let manifest_b = tmp.path().join("out-b/composefs-manifest.json");

    let build_start = Instant::now();
    let verified_a = build_composefs_closure_image(&closure_a, MANTLE_STORE_ROOT, &cas_dir, &manifest_a)
        .expect("build closure image A");
    let build_elapsed = build_start.elapsed();

    let verified_b = build_composefs_closure_image(&closure_b, MANTLE_STORE_ROOT, &cas_dir, &manifest_b)
        .expect("build closure image B");

    assert_eq!(verified_a.manifest().schema, COMPOSEFS_MANIFEST_SCHEMA);
    assert_eq!(verified_a.superblock_descriptor().schema, COMPOSEFS_SUPERBLOCK_SCHEMA);
    assert_eq!(verified_a.verified_file_count(), 1_000);
    assert_eq!(verified_b.verified_file_count(), 1_000);
    assert!(
        verified_a.deduplicated_file_count() > 0,
        "expected deduplicated shared blobs across 1,000-file closure"
    );

    // Bit-for-bit determinism across manifest, superblock descriptor, and binary EROFS superblock.
    assert_eq!(verified_a.manifest(), verified_b.manifest());
    assert_eq!(verified_a.manifest_blake3(), verified_b.manifest_blake3());
    assert_eq!(verified_a.erofs_image_blake3(), verified_b.erofs_image_blake3());
    assert_eq!(verified_a.superblock_descriptor(), verified_b.superblock_descriptor());

    let raw_manifest_a = fs::read(&manifest_a).expect("read manifest A");
    let raw_manifest_b = fs::read(&manifest_b).expect("read manifest B");
    assert_eq!(raw_manifest_a, raw_manifest_b);

    let sb_bytes_a = fs::read(verified_a.superblock_image_path()).expect("read superblock A");
    let sb_bytes_b = fs::read(verified_b.superblock_image_path()).expect("read superblock B");
    assert_eq!(sb_bytes_a, sb_bytes_b);
    assert_eq!(sb_bytes_a.len() % FSVERITY_BLOCK_SIZE_BYTES, 0);
    let magic = u32::from_le_bytes(
        sb_bytes_a[EROFS_SUPER_OFFSET_BYTES..EROFS_SUPER_OFFSET_BYTES + 4]
            .try_into()
            .expect("4-byte EROFS magic"),
    );
    assert_eq!(magic, EROFS_SUPER_MAGIC_V1);

    // Verify full round-trip from disk succeeds and matches in-memory witness.
    let reverified = verify_composefs_manifest(&manifest_a, &cas_dir).expect("verify 1,000-file manifest");
    assert_eq!(reverified.manifest(), verified_a.manifest());
    assert_eq!(reverified.superblock_descriptor(), verified_a.superblock_descriptor());
    verify_composefs_superblock_image(&reverified).expect("verify superblock image");

    // Measure O(1) kernel mount plan generation latency on the 1,000-file closure.
    let mountpoint = Path::new("/run/mantle/generations/gen-1000");
    let plan_start = Instant::now();
    let plan_a = build_o1_mount_plan(&verified_a, &cas_dir, mountpoint).expect("build mount plan A");
    let plan_elapsed = plan_start.elapsed();

    let plan_reverified = build_o1_mount_plan(&reverified, &cas_dir, mountpoint).expect("build mount plan reverified");
    assert_eq!(plan_a, plan_reverified);

    assert_eq!(plan_a.schema, COMPOSEFS_MOUNT_PLAN_SCHEMA);
    assert_eq!(plan_a.filesystem_type, "composefs");
    assert_eq!(plan_a.overlay_driver, "overlay");
    assert_eq!(plan_a.store_prefix, MANTLE_STORE_ROOT);
    assert_eq!(plan_a.indexed_file_count, 1_000);
    assert_eq!(plan_a.extracted_file_count, 0);
    assert_eq!(plan_a.copied_bytes, 0);
    assert_eq!(
        plan_a.mount_options_string,
        format!(
            "basedir={},digest={},verity=require,ro,nosuid,nodev",
            cas_dir.display(),
            verified_a.superblock_descriptor().superblock_fsverity_sha256
        )
    );

    // Verify deterministic mount-plan equivalence for run-a vs run-b on logical mount invariants.
    let plan_b = build_o1_mount_plan(&verified_b, &cas_dir, mountpoint).expect("build mount plan B");
    assert_eq!(plan_a.fsverity_root_digest, plan_b.fsverity_root_digest);
    assert_eq!(plan_a.fsverity_descriptor_digest, plan_b.fsverity_descriptor_digest);
    assert_eq!(plan_a.manifest_blake3, plan_b.manifest_blake3);
    assert_eq!(plan_a.mount_options_string, plan_b.mount_options_string);
    assert_eq!(plan_a.indexed_file_count, plan_b.indexed_file_count);
    assert_eq!(plan_a.unique_cas_blob_count, plan_b.unique_cas_blob_count);

    // Also emit to the exact same manifest path twice and confirm bit-for-bit identical plan_blake3.
    let verified_a_again = build_composefs_closure_image(&closure_b, MANTLE_STORE_ROOT, &cas_dir, &manifest_a)
        .expect("rebuild to same manifest path");
    let plan_a_again = build_o1_mount_plan(&verified_a_again, &cas_dir, mountpoint).expect("rebuild plan");
    assert_eq!(plan_a, plan_a_again);

    eprintln!(
        "[composefs-o1-bench] 1000-file closure image build: {:.3} ms | O(1) mount plan: {:.3} ms | unique_blobs={} deduped_files={} extracted_files={}",
        build_elapsed.as_secs_f64() * 1_000.0,
        plan_elapsed.as_secs_f64() * 1_000.0,
        plan_a.unique_cas_blob_count,
        verified_a.deduplicated_file_count(),
        plan_a.extracted_file_count,
    );
    assert!(
        plan_elapsed.as_secs_f64() * 1_000.0 < 5.0,
        "O(1) mount plan generation exceeded 5 ms budget: {:.3} ms",
        plan_elapsed.as_secs_f64() * 1_000.0
    );
}

#[test]
fn flipping_one_bit_in_any_cas_blob_page_or_merkle_proof_leaf_fails_closed() {
    let tmp = TempDir::new().expect("create tempdir");
    let closure_dir = tmp.path().join("verity-closure");
    fs::create_dir_all(closure_dir.join("bin")).expect("mkdir bin");

    // 5 full pages + 777-byte partial tail = 21,257 bytes (6 pages, 2 Merkle levels).
    let mut file_bytes = vec![0u8; (5 * FSVERITY_BLOCK_SIZE_BYTES) + 777];
    for (idx, byte) in file_bytes.iter_mut().enumerate() {
        *byte = u8::try_from((idx.wrapping_mul(17).wrapping_add(43)) % 256).expect("mod 256 fits u8");
    }
    fs::write(closure_dir.join("bin/kernel-image"), &file_bytes).expect("write kernel-image");

    let cas_dir = tmp.path().join("cas");
    let manifest_path = tmp.path().join("composefs-manifest.json");
    let verified = build_composefs_closure_image(&closure_dir, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
        .expect("build verity closure");

    // 1. Exhaustively test every single 4 KiB page under both SHA-256 and BLAKE3 Merkle modes.
    for alg in [FsverityHashAlgorithm::Sha256, FsverityHashAlgorithm::Blake3] {
        let tree = compute_fsverity_merkle_tree(&file_bytes, alg);
        assert_eq!(tree.page_count, 6);
        assert_eq!(tree.depth(), 2);

        for page_idx in 0..tree.page_count {
            let proof = tree.proof_for_page(page_idx).expect("proof for page");
            let start = usize::try_from(page_idx).expect("fits usize") * FSVERITY_BLOCK_SIZE_BYTES;
            let end = (start + FSVERITY_BLOCK_SIZE_BYTES).min(file_bytes.len());
            let page = &file_bytes[start..end];

            verify_fsverity_page_proof(page, &proof, &tree.root_digest).expect("clean page verifies");
            if alg == FsverityHashAlgorithm::Sha256 {
                verify_entry_page_against_image(&verified, "bin/kernel-image", page, &proof)
                    .expect("clean page verifies against sealed image");
            }

            // Flip 1 bit at start, middle, and final byte of this page: every flip must fail closed.
            for &byte_offset in &[0usize, page.len() / 2, page.len() - 1] {
                let mut mutated_page = page.to_vec();
                mutated_page[byte_offset] ^= 0x01;
                assert!(
                    verify_fsverity_page_proof(&mutated_page, &proof, &tree.root_digest).is_err(),
                    "1-bit page flip at page={page_idx} offset={byte_offset} ({}) must fail closed",
                    alg.as_str()
                );
                if alg == FsverityHashAlgorithm::Sha256 {
                    assert!(
                        verify_entry_page_against_image(&verified, "bin/kernel-image", &mutated_page, &proof).is_err(),
                        "1-bit page flip against sealed image must fail closed"
                    );
                }
            }

            // Flip 1 bit in leaf digest directly: must fail closed.
            let mut mutated_leaf = tree.leaf_digests()[usize::try_from(page_idx).expect("fits usize")];
            mutated_leaf[0] ^= 0x80;
            assert!(
                verify_fsverity_leaf_proof(&mutated_leaf, &proof, &tree.root_digest).is_err(),
                "1-bit leaf digest flip must fail closed"
            );

            // Flip 1 bit in sibling digest inside the Merkle proof: must fail closed.
            let mut tampered_proof = proof.clone();
            if let Some(first_prefix) = tampered_proof.steps[0].prefix_siblings.first_mut() {
                first_prefix[15] ^= 0x04;
            } else if let Some(first_suffix) = tampered_proof.steps[0].suffix_siblings.first_mut() {
                first_suffix[15] ^= 0x04;
            }
            assert!(
                verify_fsverity_page_proof(page, &tampered_proof, &tree.root_digest).is_err(),
                "1-bit sibling proof flip must fail closed"
            );
        }
    }

    // 2. Flip 1 bit directly in the on-disk CAS blob (page 4) and verify fail-closed detection.
    let file_entry = verified
        .manifest()
        .entries
        .iter()
        .find(|entry| entry.rel_path == "bin/kernel-image")
        .expect("kernel-image entry");
    let cas_blob_path = cas_dir.join(&file_entry.cas_object_rel);
    let mut cas_bytes = fs::read(&cas_blob_path).expect("read cas blob");
    cas_bytes[(4 * FSVERITY_BLOCK_SIZE_BYTES) + 123] ^= 0x01;
    fs::write(&cas_blob_path, &cas_bytes).expect("write 1-bit tampered cas blob");

    let err_cas = verify_composefs_manifest(&manifest_path, &cas_dir)
        .expect_err("1-bit flip in on-disk CAS blob must fail closed");
    assert!(
        err_cas.message().contains("tampered CAS object"),
        "unexpected CAS tamper error: {}",
        err_cas.message()
    );

    // Restore CAS blob, then flip 1 bit in the binary .composefs.erofs superblock image.
    fs::write(&cas_blob_path, &file_bytes).expect("restore clean cas blob");
    verify_composefs_manifest(&manifest_path, &cas_dir).expect("restored CAS blob passes");

    let sb_path = verified.superblock_image_path().to_path_buf();
    let mut sb_bytes = fs::read(&sb_path).expect("read superblock image");
    sb_bytes[FSVERITY_BLOCK_SIZE_BYTES + 16] ^= 0x01;
    fs::write(&sb_path, &sb_bytes).expect("tamper 1 bit in superblock image");

    let err_sb =
        verify_composefs_superblock_image(&verified).expect_err("1-bit flip in superblock image must fail closed");
    assert!(
        err_sb.message().contains("tampered EROFS superblock image"),
        "unexpected superblock tamper error: {}",
        err_sb.message()
    );
    let err_manifest_sb = verify_composefs_manifest(&manifest_path, &cas_dir)
        .expect_err("verify_composefs_manifest must reject 1-bit superblock flip");
    assert!(
        err_manifest_sb.message().contains("tampered EROFS superblock image"),
        "unexpected manifest superblock error: {}",
        err_manifest_sb.message()
    );
}

#[test]
fn deduplicating_identical_files_across_store_entries_stores_only_one_cas_object() {
    let tmp = TempDir::new().expect("create tempdir");
    let closure_dir = tmp.path().join("dedup-store-closure");

    let identical_payload = vec![0xD5u8; 16_384 + 99];
    let unique_payload = b"single-unique-manifest-entry-payload".to_vec();

    // Write 50 identical copies spread across 10 store package directories + 1 unique file.
    for pkg_idx in 0..10usize {
        let pkg_lib = closure_dir.join(format!("{pkg_idx:032x}-service-{pkg_idx}/lib"));
        fs::create_dir_all(&pkg_lib).expect("mkdir pkg lib");
        for copy_idx in 0..5usize {
            fs::write(pkg_lib.join(format!("libshared-{copy_idx}.so")), &identical_payload)
                .expect("write duplicate file");
        }
    }
    fs::write(closure_dir.join("unique.conf"), &unique_payload).expect("write unique file");

    let cas_dir = tmp.path().join("cas");
    let manifest_path = tmp.path().join("composefs-manifest.json");
    let verified = build_composefs_closure_image(&closure_dir, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
        .expect("build dedup closure");

    assert_eq!(verified.verified_file_count(), 51);
    assert_eq!(verified.unique_cas_blob_count(), 2);
    assert_eq!(verified.deduplicated_file_count(), 49);
    assert_eq!(count_physical_cas_objects(&cas_dir), 2);

    // Every duplicate file entry must reference the exact same CAS object, BLAKE3, and fs-verity root.
    let dup_entries: Vec<_> = verified
        .manifest()
        .entries
        .iter()
        .filter(|entry| entry.kind == ComposefsEntryKind::File && entry.rel_path.ends_with(".so"))
        .collect();
    assert_eq!(dup_entries.len(), 50);
    let expected_rel = &dup_entries[0].cas_object_rel;
    let expected_b3 = &dup_entries[0].blake3;
    let expected_verity = &dup_entries[0].fsverity_sha256;
    for entry in &dup_entries {
        assert_eq!(&entry.cas_object_rel, expected_rel);
        assert_eq!(&entry.blake3, expected_b3);
        assert_eq!(&entry.fsverity_sha256, expected_verity);
    }

    // O(1) mount plan reports exact deduplication accounting and zero extractions.
    let plan =
        build_o1_mount_plan(&verified, &cas_dir, Path::new("/run/mantle/dedup-gen")).expect("build dedup mount plan");
    assert_eq!(plan.indexed_file_count, 51);
    assert_eq!(plan.unique_cas_blob_count, 2);
    assert_eq!(plan.extracted_file_count, 0);
    assert_eq!(plan.copied_bytes, 0);
}

#[test]
fn closure_builder_and_mount_plan_reject_traversal_bad_prefix_and_symlink_escape() {
    let tmp = TempDir::new().expect("create tempdir");
    let cas_dir = tmp.path().join("cas");
    let manifest_path = tmp.path().join("composefs-manifest.json");

    let good_dir = tmp.path().join("good-closure");
    fs::create_dir_all(good_dir.join("bin")).expect("mkdir bin");
    fs::write(good_dir.join("bin/hello"), b"hello").expect("write hello");

    // Non-canonical prefixes fail closed.
    for prefix in [
        "",
        "mantle/store",
        "/var/store",
        "/mantle/store/",
        "/mantle/store/../etc",
    ] {
        assert!(
            build_composefs_closure_image(&good_dir, prefix, &cas_dir, &manifest_path).is_err(),
            "prefix '{prefix}' must fail closed"
        );
    }

    // Path traversal `..` fails closed on closure_dir, cas_dir, and out_manifest_path.
    assert!(
        build_composefs_closure_image(&good_dir.join("../good-closure"), MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
            .is_err()
    );
    assert!(
        build_composefs_closure_image(&good_dir, MANTLE_STORE_ROOT, &cas_dir.join("../cas"), &manifest_path).is_err()
    );
    assert!(
        build_composefs_closure_image(
            &good_dir,
            MANTLE_STORE_ROOT,
            &cas_dir,
            &tmp.path().join("sub/../composefs-manifest.json")
        )
        .is_err()
    );

    // Symlink escapes (both relative and absolute) fail closed.
    #[cfg(unix)]
    {
        let escape_rel = tmp.path().join("escape-rel");
        fs::create_dir_all(escape_rel.join("a")).expect("mkdir a");
        std::os::unix::fs::symlink("../../outside", escape_rel.join("a/bad-link")).expect("symlink");
        assert!(build_composefs_closure_image(&escape_rel, MANTLE_STORE_ROOT, &cas_dir, &manifest_path).is_err());

        let escape_abs = tmp.path().join("escape-abs");
        fs::create_dir_all(&escape_abs).expect("mkdir escape-abs");
        std::os::unix::fs::symlink("/etc/passwd", escape_abs.join("passwd")).expect("symlink");
        assert!(build_composefs_closure_image(&escape_abs, MANTLE_STORE_ROOT, &cas_dir, &manifest_path).is_err());

        let escape_abs_trav = tmp.path().join("escape-abs-trav");
        fs::create_dir_all(&escape_abs_trav).expect("mkdir escape-abs-trav");
        std::os::unix::fs::symlink("/mantle/store/pkg/../../etc/passwd", escape_abs_trav.join("sneaky"))
            .expect("symlink");
        assert!(build_composefs_closure_image(&escape_abs_trav, MANTLE_STORE_ROOT, &cas_dir, &manifest_path).is_err());
    }

    // Mount-plan injection checks.
    let verified = build_composefs_closure_image(&good_dir, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
        .expect("build good closure");
    assert!(build_o1_mount_plan(&verified, &cas_dir, Path::new("relative/mountpoint")).is_err());
    assert!(build_o1_mount_plan(&verified, &cas_dir, Path::new("/run/mantle/../etc")).is_err());
    assert!(build_o1_mount_plan(&verified, Path::new("/tmp/cas,verity=off"), Path::new("/run/mantle/gen")).is_err());
}
