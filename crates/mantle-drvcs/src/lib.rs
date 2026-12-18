#![forbid(unsafe_code)]

//! Capability-rooted imperative-shell adapter bridging real workspaces to
//! `mantle-drvcs-core` and Kiln's commutative merge train.
//!
//! All filesystem traversal, bounded reads, and materialization operate strictly
//! through caller-granted [`cap_std::fs::Dir`] capabilities with fail-closed
//! symlink rejection, explicit depth/count/size bounds, and zero recursion.

pub mod error;
pub mod kiln_bridge;
pub mod workspace;

pub use error::DrvcsShellError;
pub use kiln_bridge::KilnAttachDerivationRequest;
pub use kiln_bridge::KilnDerivationRefPayload;
pub use kiln_bridge::KilnRecordProofRequest;
pub use kiln_bridge::prove_workspace_commutativity;
pub use kiln_bridge::replay_workspace;
pub use kiln_bridge::to_kiln_attach_derivation;
pub use kiln_bridge::to_kiln_record_proof;
pub use kiln_bridge::transform_op_kind;
pub use workspace::DEFAULT_IGNORED_DIRS;
pub use workspace::DEFAULT_MAX_DEPTH;
pub use workspace::LoadOptions;
pub use workspace::MAX_ALLOWED_DEPTH;
pub use workspace::MAX_ENTRIES_PER_DIR;
pub use workspace::MAX_VISITED_DIRS;
pub use workspace::load_tree_from_dir;
pub use workspace::materialize_tree_to_dir;
pub use workspace::read_bounded_file;

/// Maximum permitted size in bytes for CLI JSON input files (4 MiB).
pub const MAX_INPUT_JSON_BYTES: usize = 4 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use std::io::Write;

    use cap_std::ambient_authority;
    use cap_std::fs::Dir;
    use mantle_drvcs_core::CommutativityVerdict;
    use mantle_drvcs_core::DrvcsError;
    use mantle_drvcs_core::MAX_FILE_BYTES;
    use mantle_drvcs_core::TransformDerivation;
    use mantle_drvcs_core::TransformOp;
    use mantle_drvcs_core::TreeSnapshot;
    use mantle_drvcs_core::blake3_bytes;
    use mantle_drvcs_core::replay_derivation;
    use tempfile::TempDir;

    use super::*;

    const TEST_TOOLCHAIN: &str = "blake3:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn open_temp_cap(temp: &TempDir) -> Dir {
        Dir::open_ambient_dir(temp.path(), ambient_authority()).expect("open tempdir capability")
    }

    fn write_rel_file(dir: &Dir, rel_path: &str, bytes: &[u8]) {
        if let Some((parent, _)) = rel_path.rsplit_once('/') {
            dir.create_dir_all(parent).expect("create parent dirs");
        }
        let mut f = dir.create(rel_path).expect("create file");
        f.write_all(bytes).expect("write bytes");
        f.flush().expect("flush file");
    }

    fn make_drv(id: &str, parent_tree_blake3: &str, op: TransformOp) -> TransformDerivation {
        TransformDerivation {
            derivation_id: id.to_string(),
            parent_tree_blake3: parent_tree_blake3.to_string(),
            op,
            toolchain_digest: TEST_TOOLCHAIN.to_string(),
            touched_units: vec!["crates/demo".to_string()],
        }
    }

    #[test]
    fn load_tree_is_deterministic_and_ignores_default_dirs() {
        let dir_a_tmp = TempDir::new().expect("tempdir a");
        let dir_b_tmp = TempDir::new().expect("tempdir b");
        let dir_a = open_temp_cap(&dir_a_tmp);
        let dir_b = open_temp_cap(&dir_b_tmp);

        // Write files in opposite orders plus ignored top-level and nested dirs.
        write_rel_file(&dir_a, "z/last.rs", b"pub fn last() {}\n");
        write_rel_file(&dir_a, "a/first.rs", b"pub fn first() {}\n");
        write_rel_file(&dir_a, ".git/HEAD", b"ref: refs/heads/main\n");
        write_rel_file(&dir_a, ".jj/store/type", b"git\n");
        write_rel_file(&dir_a, "target/debug/bin", b"ignored\n");
        write_rel_file(&dir_a, "sub/node_modules/pkg/index.js", b"ignored\n");
        write_rel_file(&dir_a, ".direnv/env", b"ignored\n");
        write_rel_file(&dir_a, "nested/.mantle/cache", b"ignored\n");

        write_rel_file(&dir_b, "a/first.rs", b"pub fn first() {}\n");
        write_rel_file(&dir_b, "z/last.rs", b"pub fn last() {}\n");

        let tree_a = load_tree_from_dir(&dir_a, &LoadOptions::default()).expect("load dir_a");
        let tree_b = load_tree_from_dir(&dir_b, &LoadOptions::default()).expect("load dir_b");

        assert_eq!(tree_a.len(), 2);
        assert_eq!(tree_a, tree_b);
        assert_eq!(tree_a.tree_blake3(), tree_b.tree_blake3());
        assert_eq!(tree_a.get("a/first.rs"), Some(b"pub fn first() {}\n".as_slice()));
        assert_eq!(tree_a.get("z/last.rs"), Some(b"pub fn last() {}\n".as_slice()));
    }

    #[test]
    fn load_tree_rejects_file_and_dir_symlinks_fail_closed() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        write_rel_file(&root, "src/lib.rs", b"pub fn ok() {}\n");
        root.symlink_contents("src/lib.rs", "link.rs").expect("create file symlink");

        let err = load_tree_from_dir(&root, &LoadOptions::default()).expect_err("file symlink must fail closed");
        assert!(matches!(err, DrvcsShellError::SymlinkRejected { ref path } if path == "link.rs"));

        // Allowing symlinks skips them without following.
        let opts = LoadOptions {
            allow_symlinks: true,
            ..LoadOptions::default()
        };
        let tree = load_tree_from_dir(&root, &opts).expect("allow_symlinks skips symlinks");
        assert_eq!(tree.len(), 1);
        assert!(tree.contains_path("src/lib.rs"));
        assert!(!tree.contains_path("link.rs"));

        // Directory symlink is also rejected when allow_symlinks is false.
        let dir_tmp = TempDir::new().expect("tempdir dir symlink");
        let dir_root = open_temp_cap(&dir_tmp);
        write_rel_file(&dir_root, "real/a.rs", b"fn a() {}\n");
        dir_root.symlink_contents("real", "alias").expect("create dir symlink");
        let err = load_tree_from_dir(&dir_root, &LoadOptions::default()).expect_err("dir symlink must fail closed");
        assert!(matches!(err, DrvcsShellError::SymlinkRejected { ref path } if path == "alias"));
    }

    #[test]
    fn load_tree_rejects_oversized_file_without_oom() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        write_rel_file(&root, "small.txt", b"ok");
        write_rel_file(&root, "big.bin", &[b'x'; 1024]);

        let opts = LoadOptions {
            max_file_bytes: 16,
            ..LoadOptions::default()
        };
        let err = load_tree_from_dir(&root, &opts).expect_err("oversized file must fail");
        assert!(matches!(
            err,
            DrvcsShellError::FileTooLarge {
                ref path,
                max_bytes: 16,
            } if path == "big.bin"
        ));

        // Also verify a file larger than MAX_FILE_BYTES (1 MiB) is rejected under default options.
        let large_tmp = TempDir::new().expect("tempdir large");
        let large_root = open_temp_cap(&large_tmp);
        let mut f = large_root.create("huge.bin").expect("create huge.bin");
        let chunk = [b'a'; 65_536];
        for _ in 0..33 {
            f.write_all(&chunk).expect("write chunk");
        }
        f.flush().expect("flush huge.bin");
        drop(f);

        let err = load_tree_from_dir(&large_root, &LoadOptions::default()).expect_err("2 MiB file must fail");
        assert!(matches!(
            err,
            DrvcsShellError::FileTooLarge {
                ref path,
                max_bytes,
            } if path == "huge.bin" && max_bytes == MAX_FILE_BYTES
        ));
    }

    #[test]
    fn load_tree_rejects_excessive_depth_and_too_many_files() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        write_rel_file(&root, "d1/d2/d3/leaf.rs", b"fn deep() {}\n");

        let opts = LoadOptions {
            max_depth: 2,
            ..LoadOptions::default()
        };
        let err = load_tree_from_dir(&root, &opts).expect_err("depth 3 must fail when max_depth=2");
        assert!(matches!(
            err,
            DrvcsShellError::DepthExceeded {
                ref path,
                depth: 3,
                max_depth: 2,
            } if path == "d1/d2/d3"
        ));

        let ok_opts = LoadOptions {
            max_depth: 3,
            ..LoadOptions::default()
        };
        let loaded = load_tree_from_dir(&root, &ok_opts).expect("depth 3 allowed when max_depth=3");
        assert_eq!(loaded.len(), 1);

        // Enforce max_files bound.
        let count_tmp = TempDir::new().expect("tempdir count");
        let count_root = open_temp_cap(&count_tmp);
        write_rel_file(&count_root, "a.rs", b"a");
        write_rel_file(&count_root, "b.rs", b"b");
        write_rel_file(&count_root, "c.rs", b"c");

        let count_opts = LoadOptions {
            max_files: 2,
            ..LoadOptions::default()
        };
        let err = load_tree_from_dir(&count_root, &count_opts).expect_err("3 files must exceed max_files=2");
        assert!(matches!(err, DrvcsShellError::Core(DrvcsError::TreeTooManyFiles { count: 3, max: 2 })));
    }

    #[test]
    fn materialize_round_trip_preserves_exact_tree_blake3() {
        let src_tmp = TempDir::new().expect("src tempdir");
        let dst_tmp = TempDir::new().expect("dst tempdir");
        let src_root = open_temp_cap(&src_tmp);
        let dst_root = open_temp_cap(&dst_tmp);

        write_rel_file(&src_root, "Cargo.toml", b"[package]\nname = \"demo\"\n");
        write_rel_file(&src_root, "src/lib.rs", b"pub fn answer() -> u32 { 42 }\n");
        write_rel_file(&src_root, "src/nested/mod.rs", b"pub const X: u8 = 7;\n");
        write_rel_file(&src_root, "assets/raw.bin", &[0_u8, 1, 2, 255, 128]);

        let loaded = load_tree_from_dir(&src_root, &LoadOptions::default()).expect("load src");
        materialize_tree_to_dir(&dst_root, &loaded).expect("materialize dst");
        let reloaded = load_tree_from_dir(&dst_root, &LoadOptions::default()).expect("reload dst");

        assert_eq!(loaded, reloaded);
        assert_eq!(loaded.tree_blake3(), reloaded.tree_blake3());
    }

    #[test]
    fn materialize_rejects_existing_leaf_and_parent_symlinks() {
        let mut tree = TreeSnapshot::new();
        tree.insert("src/lib.rs".to_string(), b"pub fn safe() {}\n".to_vec()).expect("insert");

        // Existing leaf symlink rejected.
        let leaf_tmp = TempDir::new().expect("leaf tempdir");
        let leaf_root = open_temp_cap(&leaf_tmp);
        write_rel_file(&leaf_root, "victim.rs", b"untouched");
        leaf_root.create_dir_all("src").expect("create src");
        leaf_root.symlink_contents("../victim.rs", "src/lib.rs").expect("create leaf symlink");

        let err = materialize_tree_to_dir(&leaf_root, &tree).expect_err("leaf symlink must fail closed");
        assert!(matches!(err, DrvcsShellError::SymlinkRejected { ref path } if path == "src/lib.rs"));

        // Existing parent dir symlink rejected.
        let parent_tmp = TempDir::new().expect("parent tempdir");
        let parent_root = open_temp_cap(&parent_tmp);
        parent_root.create_dir_all("elsewhere").expect("create elsewhere");
        parent_root.symlink_contents("elsewhere", "src").expect("create parent symlink");

        let err = materialize_tree_to_dir(&parent_root, &tree).expect_err("parent symlink must fail closed");
        assert!(matches!(err, DrvcsShellError::SymlinkRejected { ref path } if path == "src"));
    }

    #[test]
    fn prove_workspace_commutativity_and_kiln_record_proof_same_file_commuting() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        write_rel_file(&root, "src/lib.rs", b"pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { 2 }\n");

        let base = load_tree_from_dir(&root, &LoadOptions::default()).expect("load base");
        let base_digest = base.tree_blake3();

        let drv_a = make_drv("drv-a", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "alpha".to_string(),
            to: "alpha_v2".to_string(),
        });
        let drv_b = make_drv("drv-b", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "beta".to_string(),
            to: "beta_v2".to_string(),
        });

        let proof = prove_workspace_commutativity(&root, &LoadOptions::default(), &drv_a, &drv_b)
            .expect("prove same-file commuting");
        assert!(proof.verify_proof_digest());
        assert!(matches!(proof.verdict, CommutativityVerdict::Commutative {
            disjoint_paths: false,
            ..
        }));

        let req = to_kiln_record_proof("ci-bot", 101, 102, "abc123def", &proof).expect("convert to kiln record proof");
        assert_eq!(req.actor, "ci-bot");
        assert_eq!(req.pr_a, 101);
        assert_eq!(req.pr_b, 102);
        assert_eq!(req.base_sha, "abc123def");
        assert_eq!(req.base_tree_blake3, base_digest);
        assert_eq!(req.ab_tree_blake3, req.ba_tree_blake3);
        assert_eq!(req.proof_blake3, proof.proof_blake3);
        assert!(!req.disjoint_paths);

        // Verify wire-exact JSON keys.
        let json_val = serde_json::to_value(&req).expect("serialize req");
        let obj = json_val.as_object().expect("json object");
        assert_eq!(obj.len(), 9);
        assert!(obj.contains_key("actor"));
        assert!(obj.contains_key("pr_a"));
        assert!(obj.contains_key("pr_b"));
        assert!(obj.contains_key("base_sha"));
        assert!(obj.contains_key("base_tree_blake3"));
        assert!(obj.contains_key("ab_tree_blake3"));
        assert!(obj.contains_key("ba_tree_blake3"));
        assert!(obj.contains_key("proof_blake3"));
        assert!(obj.contains_key("disjoint_paths"));
    }

    #[test]
    fn prove_workspace_commutativity_and_kiln_record_proof_non_commutative() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        write_rel_file(&root, "src/lib.rs", b"pub fn foo() -> u32 { bar() }\n");

        let base = load_tree_from_dir(&root, &LoadOptions::default()).expect("load base");
        let base_digest = base.tree_blake3();

        // Applying A then B renames foo -> bar -> baz; applying B then A renames bar -> baz then foo ->
        // bar.
        let drv_a = make_drv("drv-a", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "foo".to_string(),
            to: "bar".to_string(),
        });
        let drv_b = make_drv("drv-b", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "bar".to_string(),
            to: "baz".to_string(),
        });

        let proof = prove_workspace_commutativity(&root, &LoadOptions::default(), &drv_a, &drv_b)
            .expect("prove non-commutative");
        assert!(proof.verify_proof_digest());
        assert!(matches!(proof.verdict, CommutativityVerdict::NonCommutative { .. }));

        // Diverging proofs MUST still convert so Kiln can record conflict detection!
        let req = to_kiln_record_proof("ci-bot", 201, 202, "deadbeef", &proof).expect("convert diverging proof");
        assert_ne!(req.ab_tree_blake3, req.ba_tree_blake3);
        assert!(!req.disjoint_paths);
    }

    #[test]
    fn to_kiln_record_proof_rejects_tampered_proof_and_conflict() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        let initial = b"initial\n";
        write_rel_file(&root, "src/lib.rs", initial);

        let base = load_tree_from_dir(&root, &LoadOptions::default()).expect("load base");
        let base_digest = base.tree_blake3();
        let initial_digest = blake3_bytes(initial);

        // 1. Disjoint commuting proof -> tamper -> must fail closed.
        let drv_ok_a = make_drv("drv-ok-a", &base_digest, TransformOp::RawPatch {
            path: "a.txt".to_string(),
            expected_before_blake3: None,
            replacement: b"aaa".to_vec(),
        });
        let drv_ok_b = make_drv("drv-ok-b", &base_digest, TransformOp::RawPatch {
            path: "b.txt".to_string(),
            expected_before_blake3: None,
            replacement: b"bbb".to_vec(),
        });
        let valid_proof = prove_workspace_commutativity(&root, &LoadOptions::default(), &drv_ok_a, &drv_ok_b)
            .expect("prove disjoint");
        let valid_req = to_kiln_record_proof("ci-bot", 1, 2, "sha1", &valid_proof).expect("disjoint req");
        assert!(valid_req.disjoint_paths);

        let mut tampered = valid_proof.clone();
        tampered.proof_blake3 = TEST_TOOLCHAIN.to_string();
        let err = to_kiln_record_proof("ci-bot", 1, 2, "sha1", &tampered).expect_err("tampered proof must fail");
        assert!(matches!(err, DrvcsShellError::InvalidArgument { ref field, .. } if field == "proof.proof_blake3"));

        // Invalid PR pairs & blank actor/base_sha rejected.
        assert!(matches!(
            to_kiln_record_proof("ci-bot", 0, 2, "sha1", &valid_proof),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "pr_pair"
        ));
        assert!(matches!(
            to_kiln_record_proof("ci-bot", 5, 5, "sha1", &valid_proof),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "pr_pair"
        ));
        assert!(matches!(
            to_kiln_record_proof("   ", 1, 2, "sha1", &valid_proof),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "actor"
        ));
        assert!(matches!(
            to_kiln_record_proof("ci-bot", 1, 2, "", &valid_proof),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "base_sha"
        ));

        // 2. Conflicting RawPatches on same file -> Conflict -> ConflictCannotProduceTreeDigests.
        let drv_conflict_a = make_drv("drv-c-a", &base_digest, TransformOp::RawPatch {
            path: "src/lib.rs".to_string(),
            expected_before_blake3: Some(initial_digest.clone()),
            replacement: b"branch a\n".to_vec(),
        });
        let drv_conflict_b = make_drv("drv-c-b", &base_digest, TransformOp::RawPatch {
            path: "src/lib.rs".to_string(),
            expected_before_blake3: Some(initial_digest),
            replacement: b"branch b\n".to_vec(),
        });
        let conflict_proof =
            prove_workspace_commutativity(&root, &LoadOptions::default(), &drv_conflict_a, &drv_conflict_b)
                .expect("prove conflict");
        assert!(matches!(conflict_proof.verdict, CommutativityVerdict::Conflict { .. }));
        assert!(conflict_proof.ab_tree_blake3.is_none());
        assert!(conflict_proof.ba_tree_blake3.is_none());

        let err = to_kiln_record_proof("ci-bot", 10, 11, "sha2", &conflict_proof)
            .expect_err("conflict proof must not produce tree digests");
        assert!(matches!(err, DrvcsShellError::ConflictCannotProduceTreeDigests { .. }));
    }

    #[test]
    fn to_kiln_attach_derivation_covers_all_five_transform_ops_and_early_cutoff() {
        let mut base = TreeSnapshot::new();
        base.insert("src/lib.rs".to_string(), b"pub fn old_sym() { let x = 1; }\n".to_vec())
            .expect("insert rs");
        base.insert("config/schema.ncl".to_string(), b"{ old_field = 1 }\n".to_vec()).expect("insert ncl");
        let base_digest = base.tree_blake3();

        let cases: Vec<(TransformOp, &str, bool)> = vec![
            (
                TransformOp::RenameSymbol {
                    path_prefix: "src".to_string(),
                    from: "old_sym".to_string(),
                    to: "new_sym".to_string(),
                },
                "rename_symbol",
                false,
            ),
            (
                TransformOp::OctetAutoFix {
                    rule_id: "octet/no-let-x".to_string(),
                    target_paths: vec!["src/lib.rs".to_string()],
                    pattern: "let x = 1;".to_string(),
                    replacement: "let val = 1;".to_string(),
                },
                "octet_auto_fix",
                false,
            ),
            (
                TransformOp::VeinExtract {
                    source_path: "src/lib.rs".to_string(),
                    target_path: "src/extracted.rs".to_string(),
                    symbol_name: "helper".to_string(),
                    extracted_body: b"pub fn helper() {}\n".to_vec(),
                    import_line: "use crate::extracted::helper;".to_string(),
                },
                "vein_extract",
                false,
            ),
            (
                TransformOp::NickelSchemaMigrate {
                    target_paths: vec!["config/schema.ncl".to_string()],
                    from_field: "old_field".to_string(),
                    to_field: "new_field".to_string(),
                },
                "nickel_schema_migrate",
                false,
            ),
            (
                TransformOp::RawPatch {
                    path: "README.md".to_string(),
                    expected_before_blake3: None,
                    replacement: b"# Demo\n".to_vec(),
                },
                "raw_patch",
                false,
            ),
            // Early-cutoff hit: renaming an absent symbol leaves the tree unchanged.
            (
                TransformOp::RenameSymbol {
                    path_prefix: "src".to_string(),
                    from: "absent_sym".to_string(),
                    to: "still_absent".to_string(),
                },
                "rename_symbol",
                true,
            ),
        ];

        for (idx, (op, expected_kind, expected_early_cutoff)) in cases.into_iter().enumerate() {
            let drv = make_drv(&format!("drv-{idx}"), &base_digest, op);
            let (_out, receipt) = replay_derivation(&base, &drv).expect("replay derivation");
            assert_eq!(receipt.early_cutoff_hit, expected_early_cutoff);

            let pr_number = u64::try_from(idx).expect("idx fits u64").saturating_add(1);
            let req =
                to_kiln_attach_derivation("mantle-bot", pr_number, &drv, &receipt).expect("convert attach derivation");

            assert_eq!(req.actor, "mantle-bot");
            assert_eq!(req.pr_number, pr_number);
            assert_eq!(req.derivation.op_kind, expected_kind);
            assert_eq!(req.derivation.early_cutoff_hit, expected_early_cutoff);
            assert_eq!(req.derivation.derivation_blake3, receipt.derivation_blake3);
            assert_eq!(req.derivation.parent_tree_blake3, base_digest);
            assert_eq!(req.derivation.output_tree_blake3, receipt.output_tree_blake3);

            // Verify exact wire JSON structure.
            let val = serde_json::to_value(&req).expect("serialize attach req");
            let obj = val.as_object().expect("top-level object");
            assert_eq!(obj.len(), 3);
            let drv_obj = obj.get("derivation").and_then(serde_json::Value::as_object).expect("derivation object");
            assert_eq!(drv_obj.len(), 5);
            assert_eq!(drv_obj.get("op_kind").and_then(serde_json::Value::as_str), Some(expected_kind));
            assert_eq!(
                drv_obj.get("early_cutoff_hit").and_then(serde_json::Value::as_bool),
                Some(expected_early_cutoff)
            );
        }

        // Reject pr_number == 0 and mismatched receipt.
        let drv = make_drv("drv-err", &base_digest, TransformOp::RawPatch {
            path: "a.txt".to_string(),
            expected_before_blake3: None,
            replacement: b"hi".to_vec(),
        });
        let (_out, mut receipt) = replay_derivation(&base, &drv).expect("replay");
        assert!(matches!(
            to_kiln_attach_derivation("mantle-bot", 0, &drv, &receipt),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "pr_number"
        ));
        receipt.derivation_blake3 = TEST_TOOLCHAIN.to_string();
        assert!(matches!(
            to_kiln_attach_derivation("mantle-bot", 7, &drv, &receipt),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "receipt.derivation_blake3"
        ));
    }

    #[test]
    fn replay_workspace_chain_updates_tree_and_emits_receipts() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        write_rel_file(&root, "src/lib.rs", b"pub fn alpha() {}\n");

        let base = load_tree_from_dir(&root, &LoadOptions::default()).expect("load base");
        let drv1 = make_drv("step-1", &base.tree_blake3(), TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "alpha".to_string(),
            to: "beta".to_string(),
        });
        let (mid, r1) = replay_derivation(&base, &drv1).expect("step 1");
        let drv2 = make_drv("step-2", &mid.tree_blake3(), TransformOp::RawPatch {
            path: "NOTES.md".to_string(),
            expected_before_blake3: None,
            replacement: b"done\n".to_vec(),
        });

        let (final_tree, receipts) =
            replay_workspace(&root, &LoadOptions::default(), &[drv1, drv2]).expect("replay workspace");
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts.first().map(|r| r.output_tree_blake3.as_str()), Some(r1.output_tree_blake3.as_str()));
        assert_eq!(final_tree.get("src/lib.rs"), Some(b"pub fn beta() {}\n".as_slice()));
        assert_eq!(final_tree.get("NOTES.md"), Some(b"done\n".as_slice()));
    }

    #[test]
    fn read_bounded_file_rejects_oversized_and_symlink() {
        let tmp = TempDir::new().expect("tempdir");
        let root = open_temp_cap(&tmp);
        write_rel_file(&root, "ok.json", b"{}");
        write_rel_file(&root, "big.json", &[b' '; 64]);
        root.symlink_contents("ok.json", "link.json").expect("symlink");

        let ok = read_bounded_file(&root, "ok.json", 32).expect("read ok.json");
        assert_eq!(ok, b"{}");

        let err = read_bounded_file(&root, "big.json", 32).expect_err("big.json must fail");
        assert!(matches!(err, DrvcsShellError::FileTooLarge { max_bytes: 32, .. }));

        let err = read_bounded_file(&root, "link.json", 32).expect_err("link.json must fail");
        assert!(matches!(err, DrvcsShellError::SymlinkRejected { .. }));
    }

    #[test]
    fn to_kiln_record_proof_rejects_control_chars_whitespace_and_verdict_mismatch() {
        use mantle_drvcs_core::COMMUTATIVITY_PROOF_DOMAIN;
        use mantle_drvcs_core::CommutativityProof;
        use mantle_drvcs_core::tree::domain_json_digest;
        use serde::Serialize;

        #[derive(Serialize)]
        struct DigestView<'a> {
            base_tree_blake3: &'a str,
            derivation_a_blake3: &'a str,
            derivation_b_blake3: &'a str,
            ab_tree_blake3: &'a Option<String>,
            ba_tree_blake3: &'a Option<String>,
            verdict: &'a CommutativityVerdict,
        }

        let digest_base = blake3_bytes(b"base");
        let digest_a = blake3_bytes(b"tree-a");
        let digest_b = blake3_bytes(b"tree-b");

        let build_signed_proof =
            |ab: Option<String>, ba: Option<String>, verdict: CommutativityVerdict| -> CommutativityProof {
                let proof_blake3 = domain_json_digest(COMMUTATIVITY_PROOF_DOMAIN, &DigestView {
                    base_tree_blake3: &digest_base,
                    derivation_a_blake3: TEST_TOOLCHAIN,
                    derivation_b_blake3: TEST_TOOLCHAIN,
                    ab_tree_blake3: &ab,
                    ba_tree_blake3: &ba,
                    verdict: &verdict,
                })
                .expect("compute proof digest");
                let proof = CommutativityProof {
                    base_tree_blake3: digest_base.clone(),
                    derivation_a_blake3: TEST_TOOLCHAIN.to_string(),
                    derivation_b_blake3: TEST_TOOLCHAIN.to_string(),
                    ab_tree_blake3: ab,
                    ba_tree_blake3: ba,
                    verdict,
                    proof_blake3,
                };
                assert!(proof.verify_proof_digest());
                proof
            };

        let valid_proof =
            build_signed_proof(Some(digest_a.clone()), Some(digest_a.clone()), CommutativityVerdict::Commutative {
                merged_tree_blake3: digest_a.clone(),
                disjoint_paths: true,
            });

        // Control chars in actor and base_sha, plus whitespace in base_sha, must fail closed.
        assert!(matches!(
            to_kiln_record_proof("ci\x1bbot", 1, 2, "abc123", &valid_proof),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "actor"
        ));
        assert!(matches!(
            to_kiln_record_proof("ci-bot", 1, 2, "abc\t123", &valid_proof),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "base_sha"
        ));
        assert!(matches!(
            to_kiln_record_proof("ci-bot", 1, 2, "abc 123", &valid_proof),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "base_sha"
        ));

        // Defense-in-depth: Commutative verdict with ab != ba must fail even with valid proof_blake3.
        let bad_commutative =
            build_signed_proof(Some(digest_a.clone()), Some(digest_b.clone()), CommutativityVerdict::Commutative {
                merged_tree_blake3: digest_a.clone(),
                disjoint_paths: true,
            });
        assert!(matches!(
            to_kiln_record_proof("ci-bot", 1, 2, "abc123", &bad_commutative),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "proof.verdict"
        ));

        // Defense-in-depth: NonCommutative verdict with ab == ba must fail even with valid proof_blake3.
        let bad_non_commutative =
            build_signed_proof(Some(digest_a.clone()), Some(digest_a.clone()), CommutativityVerdict::NonCommutative {
                ab_tree_blake3: digest_a.clone(),
                ba_tree_blake3: digest_a,
                diverging_paths: vec![],
            });
        assert!(matches!(
            to_kiln_record_proof("ci-bot", 1, 2, "abc123", &bad_non_commutative),
            Err(DrvcsShellError::InvalidArgument { ref field, .. }) if field == "proof.verdict"
        ));
    }
}
