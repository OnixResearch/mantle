#![no_std]
#![forbid(unsafe_code)]

//! Purely-functional VCS and typed transformation derivation core.
//!
//! Models repository states as bounded, canonical [`TreeSnapshot`] values identified
//! by domain-separated BLAKE3 digests, typed repository edits as deterministic
//! [`TransformOp`] / [`TransformDerivation`] values, sequential execution with
//! early-cutoff short-circuiting and bounded caching via [`replay_chain`], and
//! order-independence witnesses via [`prove_commutativity`].

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod commutativity;
pub mod error;
pub mod ops;
pub mod replay;
pub mod tree;

pub use commutativity::COMMUTATIVITY_PROOF_DOMAIN;
pub use commutativity::CommutativityProof;
pub use commutativity::CommutativityVerdict;
pub use commutativity::prove_commutativity;
pub use error::DrvcsError;
pub use ops::DERIVATION_DIGEST_DOMAIN;
pub use ops::MAX_IDENT_BYTES;
pub use ops::MAX_IMPORT_LINE_BYTES;
pub use ops::MAX_METADATA_BYTES;
pub use ops::MAX_PATTERN_BYTES;
pub use ops::MAX_RULE_ID_BYTES;
pub use ops::MAX_TARGET_PATHS;
pub use ops::OP_DIGEST_DOMAIN;
pub use ops::TransformDerivation;
pub use ops::TransformOp;
pub use replay::CacheKey;
pub use replay::DerivationCache;
pub use replay::DerivationReceipt;
pub use replay::MAX_CACHE_ENTRIES;
pub use replay::replay_chain;
pub use replay::replay_derivation;
pub use tree::BLAKE3_HEX_LEN;
pub use tree::BLAKE3_PREFIX;
pub use tree::MAX_FILE_BYTES;
pub use tree::MAX_PATH_BYTES;
pub use tree::MAX_TREE_FILES;
pub use tree::TREE_DIGEST_DOMAIN;
pub use tree::TreeSnapshot;
pub use tree::blake3_bytes;
pub use tree::format_blake3_digest;
pub use tree::path_matches_prefix;
pub use tree::validate_blake3_digest;
pub use tree::validate_path_prefix;
pub use tree::validate_repo_path;

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

    fn sample_tree(entries: &[(&str, &[u8])]) -> TreeSnapshot {
        let mut tree = TreeSnapshot::new();
        for &(path, bytes) in entries {
            tree.insert(path.to_string(), bytes.to_vec()).expect("test fixture tree entry must be valid");
        }
        tree
    }

    fn make_drv(id: &str, parent: &str, op: TransformOp) -> TransformDerivation {
        TransformDerivation {
            derivation_id: id.to_string(),
            parent_tree_blake3: parent.to_string(),
            op,
            toolchain_digest: "blake3:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            touched_units: vec!["crates/demo".to_string()],
        }
    }

    #[test]
    fn tree_blake3_is_canonical_and_order_independent() {
        let tree_a = sample_tree(&[("b/two.rs", b"fn two() {}"), ("a/one.rs", b"fn one() {}")]);
        let tree_b = sample_tree(&[("a/one.rs", b"fn one() {}"), ("b/two.rs", b"fn two() {}")]);

        let digest_a = tree_a.tree_blake3();
        let digest_b = tree_b.tree_blake3();
        assert_eq!(digest_a, digest_b);
        assert!(validate_blake3_digest(&digest_a));

        let mut tree_c = tree_a.clone();
        tree_c.insert("a/one.rs".to_string(), b"fn one() { /* changed */ }".to_vec()).expect("valid insert");
        assert_ne!(digest_a, tree_c.tree_blake3());
    }

    #[test]
    fn invalid_repo_paths_are_rejected_fail_closed() {
        let bad_paths = [
            "",
            "/etc/passwd",
            "src/",
            "src//lib.rs",
            ".",
            "..",
            "src/./lib.rs",
            "src/../lib.rs",
            "src\\lib.rs",
            "src/\0bad.rs",
        ];
        for bad in bad_paths {
            assert!(
                matches!(validate_repo_path(bad), Err(DrvcsError::InvalidPath { .. })),
                "expected InvalidPath for `{bad:?}`"
            );
        }

        let too_long = "a".repeat(MAX_PATH_BYTES + 1);
        assert!(matches!(validate_repo_path(&too_long), Err(DrvcsError::InvalidPath { .. })));

        let mut tree = TreeSnapshot::new();
        let oversized = vec![0u8; MAX_FILE_BYTES + 1];
        assert!(matches!(tree.insert("big.bin".to_string(), oversized), Err(DrvcsError::FileTooLarge { .. })));
    }

    #[test]
    fn tree_snapshot_enforces_max_file_count() {
        let mut files = BTreeMap::new();
        for idx in 0..=MAX_TREE_FILES {
            files.insert(alloc::format!("f/{idx}.txt"), b"x".to_vec());
        }
        assert!(matches!(TreeSnapshot::from_files(files), Err(DrvcsError::TreeTooManyFiles { .. })));
    }

    #[test]
    fn rename_symbol_respects_identifier_boundaries_and_prefix() {
        let base = sample_tree(&[
            ("src/lib.rs", b"fn foo(foo_bar: u32, my_foo: u32) -> u32 { foo1(foo) + 1foo }\n"),
            ("other/lib.rs", b"fn foo() {}\n"),
            ("src/bin.dat", &[0xff, 0xfe, 0x00, 0x01]),
        ]);
        let drv = make_drv("drv-rename", &base.tree_blake3(), TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "foo".to_string(),
            to: "baz".to_string(),
        });
        let (out, receipt) = replay_derivation(&base, &drv).expect("rename succeeds");
        assert!(!receipt.early_cutoff_hit);
        assert_eq!(receipt.changed_paths, vec!["src/lib.rs".to_string()]);
        assert_eq!(
            out.get("src/lib.rs").expect("src/lib.rs exists"),
            b"fn baz(foo_bar: u32, my_foo: u32) -> u32 { foo1(baz) + 1foo }\n"
        );
        assert_eq!(out.get("other/lib.rs").expect("other/lib.rs exists"), b"fn foo() {}\n");
        assert_eq!(out.get("src/bin.dat").expect("binary preserved"), &[0xff, 0xfe, 0x00, 0x01]);
    }

    #[test]
    fn same_file_commuting_renames_prove_commutative() {
        let base = sample_tree(&[(
            "src/lib.rs",
            b"pub fn alpha() -> u32 { beta() + alpha_helper() }\npub fn beta() -> u32 { 7 }\n",
        )]);
        let base_digest = base.tree_blake3();
        let drv_a = make_drv("rename-alpha", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "alpha".to_string(),
            to: "alpha_v2".to_string(),
        });
        let drv_b = make_drv("rename-beta", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "beta".to_string(),
            to: "beta_v2".to_string(),
        });

        let proof = prove_commutativity(&base, &drv_a, &drv_b).expect("proof succeeds");
        assert!(proof.verify_proof_digest());
        assert_eq!(proof.ab_tree_blake3, proof.ba_tree_blake3);
        match &proof.verdict {
            CommutativityVerdict::Commutative {
                merged_tree_blake3,
                disjoint_paths,
            } => {
                assert!(!disjoint_paths, "both transforms edit src/lib.rs");
                assert_eq!(Some(merged_tree_blake3), proof.ab_tree_blake3.as_ref());
            }
            other => panic!("expected Commutative verdict, got {other:?}"),
        }
    }

    #[test]
    fn same_file_vein_extracts_commute_and_are_idempotent() {
        let base = sample_tree(&[("src/lib.rs", b"pub fn entry() -> u32 { 1 }\n")]);
        let base_digest = base.tree_blake3();
        let drv_a = make_drv("extract-alpha", &base_digest, TransformOp::VeinExtract {
            source_path: "src/lib.rs".to_string(),
            target_path: "src/alpha.rs".to_string(),
            symbol_name: "alpha".to_string(),
            extracted_body: b"pub fn alpha() {}\n".to_vec(),
            import_line: "use crate::alpha;".to_string(),
        });
        let drv_b = make_drv("extract-beta", &base_digest, TransformOp::VeinExtract {
            source_path: "src/lib.rs".to_string(),
            target_path: "src/beta.rs".to_string(),
            symbol_name: "beta".to_string(),
            extracted_body: b"pub fn beta() {}\n".to_vec(),
            import_line: "use crate::beta;".to_string(),
        });

        let proof = prove_commutativity(&base, &drv_a, &drv_b).expect("vein extracts commute");
        assert!(proof.verify_proof_digest());
        assert!(matches!(proof.verdict, CommutativityVerdict::Commutative {
            disjoint_paths: false,
            ..
        }));

        let (once, r1) = replay_derivation(&base, &drv_a).expect("first extract");
        assert!(!r1.early_cutoff_hit);
        let drv_a_again = drv_a.retarget_parent(once.tree_blake3());
        let (_twice, r2) = replay_derivation(&once, &drv_a_again).expect("idempotent re-extract");
        assert!(r2.early_cutoff_hit);
        assert!(r2.changed_paths.is_empty());

        let conflicting = make_drv("extract-conflict", &once.tree_blake3(), TransformOp::VeinExtract {
            source_path: "src/lib.rs".to_string(),
            target_path: "src/alpha.rs".to_string(),
            symbol_name: "alpha".to_string(),
            extracted_body: b"pub fn alpha() { /* different */ }\n".to_vec(),
            import_line: "use crate::alpha;".to_string(),
        });
        assert!(matches!(replay_derivation(&once, &conflicting), Err(DrvcsError::FileAlreadyExists { .. })));
    }

    #[test]
    fn disjoint_path_transforms_prove_commutative_with_disjoint_flag() {
        let base = sample_tree(&[
            ("config/a.ncl", b"{ old_timeout = 30, old_timeout_ms = 30000 }\n"),
            ("src/mod.rs", b"let x = val.unwrap();\n"),
        ]);
        let base_digest = base.tree_blake3();
        let drv_a = make_drv("ncl-migrate", &base_digest, TransformOp::NickelSchemaMigrate {
            target_paths: vec!["config/a.ncl".to_string()],
            from_field: "old_timeout".to_string(),
            to_field: "timeout_secs".to_string(),
        });
        let drv_b = make_drv("octet-fix", &base_digest, TransformOp::OctetAutoFix {
            rule_id: "OCTET-001".to_string(),
            target_paths: vec!["src/mod.rs".to_string()],
            pattern: "val.unwrap()".to_string(),
            replacement: "val?".to_string(),
        });

        let proof = prove_commutativity(&base, &drv_a, &drv_b).expect("disjoint proof succeeds");
        assert!(proof.verify_proof_digest());
        assert!(matches!(proof.verdict, CommutativityVerdict::Commutative {
            disjoint_paths: true,
            ..
        }));

        let (after_a, _) = replay_derivation(&base, &drv_a).expect("ncl migrate");
        assert_eq!(
            after_a.get("config/a.ncl").expect("ncl present"),
            b"{ timeout_secs = 30, old_timeout_ms = 30000 }\n"
        );
    }

    #[test]
    fn non_commutative_renames_report_diverging_paths() {
        let base = sample_tree(&[("src/lib.rs", b"fn alpha() { beta(); }\n")]);
        let base_digest = base.tree_blake3();
        let drv_a = make_drv("a-to-b", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "alpha".to_string(),
            to: "beta".to_string(),
        });
        let drv_b = make_drv("b-to-c", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "beta".to_string(),
            to: "gamma".to_string(),
        });

        let proof = prove_commutativity(&base, &drv_a, &drv_b).expect("proof evaluates");
        assert!(proof.verify_proof_digest());
        match &proof.verdict {
            CommutativityVerdict::NonCommutative {
                ab_tree_blake3,
                ba_tree_blake3,
                diverging_paths,
            } => {
                assert_ne!(ab_tree_blake3, ba_tree_blake3);
                assert_eq!(diverging_paths, &vec!["src/lib.rs".to_string()]);
            }
            other => panic!("expected NonCommutative verdict, got {other:?}"),
        }
    }

    #[test]
    fn conflicting_raw_patches_report_conflict_verdict() {
        let base = sample_tree(&[("Cargo.toml", b"[package]\nname = \"demo\"\n")]);
        let base_digest = base.tree_blake3();
        let file_digest = blake3_bytes(base.get("Cargo.toml").expect("file exists"));

        let drv_a = make_drv("patch-a", &base_digest, TransformOp::RawPatch {
            path: "Cargo.toml".to_string(),
            expected_before_blake3: Some(file_digest.clone()),
            replacement: b"[package]\nname = \"demo-a\"\n".to_vec(),
        });
        let drv_b = make_drv("patch-b", &base_digest, TransformOp::RawPatch {
            path: "Cargo.toml".to_string(),
            expected_before_blake3: Some(file_digest),
            replacement: b"[package]\nname = \"demo-b\"\n".to_vec(),
        });

        let proof = prove_commutativity(&base, &drv_a, &drv_b).expect("conflict proof succeeds");
        assert!(proof.verify_proof_digest());
        assert_eq!(proof.ab_tree_blake3, None);
        assert_eq!(proof.ba_tree_blake3, None);
        match &proof.verdict {
            CommutativityVerdict::Conflict {
                order_ab_error,
                order_ba_error,
            } => {
                assert!(order_ab_error.is_some());
                assert!(order_ba_error.is_some());
            }
            other => panic!("expected Conflict verdict, got {other:?}"),
        }
    }

    #[test]
    fn early_cutoff_and_cache_hits_work_across_replay_chain() {
        let base = sample_tree(&[("src/lib.rs", b"pub fn keep() {}\n")]);
        let base_digest = base.tree_blake3();
        let mut cache = DerivationCache::new();

        let noop = make_drv("noop-rename", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "absent_ident".to_string(),
            to: "renamed_ident".to_string(),
        });
        let real_edit = make_drv("real-rename", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "keep".to_string(),
            to: "retained".to_string(),
        });

        // First run: populates cache for (base_digest, real_edit).
        let (first_out, first_receipts) =
            replay_chain(&base, core::slice::from_ref(&real_edit), &mut cache).expect("first chain");
        assert_eq!(first_receipts.len(), 1);
        assert!(!first_receipts[0].cache_hit);
        assert!(!first_receipts[0].early_cutoff_hit);

        // Second run: prepend a no-op before real_edit. Early cutoff keeps parent digest equal
        // to base_digest, so real_edit hits the content-addressed cache!
        let (second_out, second_receipts) =
            replay_chain(&base, &[noop.clone(), real_edit.clone()], &mut cache).expect("second chain");
        assert_eq!(first_out, second_out);
        assert_eq!(second_receipts.len(), 2);
        assert!(second_receipts[0].early_cutoff_hit);
        assert!(!second_receipts[0].cache_hit);
        assert!(second_receipts[1].cache_hit);
        assert_eq!(second_receipts[1].output_tree_blake3, first_out.tree_blake3());

        // Third run: both noop and real_edit hit cache.
        let (_third_out, third_receipts) = replay_chain(&base, &[noop, real_edit], &mut cache).expect("third chain");
        assert!(third_receipts[0].cache_hit);
        assert!(third_receipts[0].early_cutoff_hit);
        assert!(third_receipts[1].cache_hit);
    }

    #[test]
    fn cache_enforces_bounded_capacity() {
        let mut cache = DerivationCache::with_max_entries(2);
        let base = sample_tree(&[("a.txt", b"hello")]);
        let digest = base.tree_blake3();

        for idx in 0..5u8 {
            let drv = make_drv(&alloc::format!("d-{idx}"), &digest, TransformOp::RawPatch {
                path: alloc::format!("new-{idx}.txt"),
                expected_before_blake3: None,
                replacement: vec![idx],
            });
            let _ = replay_chain(&base, &[drv], &mut cache).expect("chain succeeds");
            assert!(cache.len() <= 2);
        }
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn tamper_detection_rejects_modified_commutativity_proof() {
        let base = sample_tree(&[("a.txt", b"one"), ("b.txt", b"two")]);
        let base_digest = base.tree_blake3();
        let a_digest = blake3_bytes(b"one");
        let b_digest = blake3_bytes(b"two");

        let drv_a = make_drv("a", &base_digest, TransformOp::RawPatch {
            path: "a.txt".to_string(),
            expected_before_blake3: Some(a_digest),
            replacement: b"ONE".to_vec(),
        });
        let drv_b = make_drv("b", &base_digest, TransformOp::RawPatch {
            path: "b.txt".to_string(),
            expected_before_blake3: Some(b_digest),
            replacement: b"TWO".to_vec(),
        });

        let proof = prove_commutativity(&base, &drv_a, &drv_b).expect("proof");
        assert!(proof.verify_proof_digest());

        let mut tampered_verdict = proof.clone();
        tampered_verdict.verdict = CommutativityVerdict::Commutative {
            merged_tree_blake3: base_digest.clone(),
            disjoint_paths: false,
        };
        assert!(!tampered_verdict.verify_proof_digest());

        let mut tampered_digest = proof.clone();
        tampered_digest.proof_blake3 =
            "blake3:0000000000000000000000000000000000000000000000000000000000000000".to_string();
        assert!(!tampered_digest.verify_proof_digest());

        let mut bad_format_digest = proof;
        bad_format_digest.proof_blake3 = "not-a-blake3-digest".to_string();
        assert!(!bad_format_digest.verify_proof_digest());
    }

    #[test]
    fn parent_tree_mismatch_and_nickel_extension_fail_closed() {
        let base = sample_tree(&[("src/lib.rs", b"fn a() {}\n")]);
        let wrong_parent = "blake3:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let drv = make_drv("bad-parent", wrong_parent, TransformOp::RenameSymbol {
            path_prefix: String::new(),
            from: "a".to_string(),
            to: "b".to_string(),
        });
        assert!(matches!(replay_derivation(&base, &drv), Err(DrvcsError::ParentTreeMismatch { .. })));
        let mut cache = DerivationCache::new();
        assert!(matches!(
            replay_chain(&base, core::slice::from_ref(&drv), &mut cache),
            Err(DrvcsError::ParentTreeMismatch { .. })
        ));
        assert!(matches!(prove_commutativity(&base, &drv, &drv), Err(DrvcsError::ParentTreeMismatch { .. })));

        let bad_ncl = make_drv("bad-ncl", &base.tree_blake3(), TransformOp::NickelSchemaMigrate {
            target_paths: vec!["src/lib.rs".to_string()],
            from_field: "a".to_string(),
            to_field: "b".to_string(),
        });
        assert!(matches!(replay_derivation(&base, &bad_ncl), Err(DrvcsError::InvalidOperation { .. })));
    }

    #[test]
    fn op_and_derivation_digests_are_deterministic_and_serde_roundtrip() {
        let base = sample_tree(&[("a.txt", b"init")]);
        let op = TransformOp::RawPatch {
            path: "b.txt".to_string(),
            expected_before_blake3: None,
            replacement: b"created".to_vec(),
        };
        let drv = make_drv("create-b", &base.tree_blake3(), op.clone());

        let op_d1 = op.op_digest().expect("op digest 1");
        let op_d2 = op.op_digest().expect("op digest 2");
        assert_eq!(op_d1, op_d2);
        assert!(validate_blake3_digest(&op_d1));

        let drv_d1 = drv.derivation_blake3().expect("drv digest 1");
        let drv_d2 = drv.derivation_blake3().expect("drv digest 2");
        assert_eq!(drv_d1, drv_d2);
        assert_ne!(op_d1, drv_d1);

        let json = serde_json::to_string(&drv).expect("serialize derivation");
        assert!(json.contains("\"kind\":\"raw_patch\""));
        let decoded: TransformDerivation = serde_json::from_str(&json).expect("deserialize derivation");
        assert_eq!(decoded, drv);
        assert_eq!(decoded.derivation_blake3().expect("decoded digest"), drv_d1);
    }

    #[test]
    fn raw_patch_and_octet_auto_fix_preconditions_fail_closed() {
        let base = sample_tree(&[("a.txt", b"hello"), ("bin.dat", &[0xff, 0xfe])]);
        let base_digest = base.tree_blake3();

        let create_existing = make_drv("create-existing", &base_digest, TransformOp::RawPatch {
            path: "a.txt".to_string(),
            expected_before_blake3: None,
            replacement: b"overwrite".to_vec(),
        });
        assert!(matches!(replay_derivation(&base, &create_existing), Err(DrvcsError::FileAlreadyExists { .. })));

        let patch_wrong_digest = make_drv("wrong-digest", &base_digest, TransformOp::RawPatch {
            path: "a.txt".to_string(),
            expected_before_blake3: Some(blake3_bytes(b"different")),
            replacement: b"updated".to_vec(),
        });
        assert!(matches!(
            replay_derivation(&base, &patch_wrong_digest),
            Err(DrvcsError::ContentDigestMismatch { .. })
        ));

        let patch_missing = make_drv("patch-missing", &base_digest, TransformOp::RawPatch {
            path: "absent.txt".to_string(),
            expected_before_blake3: Some(blake3_bytes(b"hello")),
            replacement: b"updated".to_vec(),
        });
        assert!(matches!(replay_derivation(&base, &patch_missing), Err(DrvcsError::MissingFile { .. })));

        let octet_non_utf8 = make_drv("octet-bin", &base_digest, TransformOp::OctetAutoFix {
            rule_id: "OCTET-002".to_string(),
            target_paths: vec!["bin.dat".to_string()],
            pattern: "x".to_string(),
            replacement: "y".to_string(),
        });
        assert!(matches!(replay_derivation(&base, &octet_non_utf8), Err(DrvcsError::NonUtf8File { .. })));

        let octet_dup = make_drv("octet-dup", &base_digest, TransformOp::OctetAutoFix {
            rule_id: "OCTET-002".to_string(),
            target_paths: vec!["a.txt".to_string(), "a.txt".to_string()],
            pattern: "hello".to_string(),
            replacement: "world".to_string(),
        });
        assert!(matches!(replay_derivation(&base, &octet_dup), Err(DrvcsError::InvalidOperation { .. })));
    }

    #[test]
    fn multi_step_retargeted_chain_and_unicode_boundary_rename() {
        let base = sample_tree(&[("src/utf8.rs", "/* café */ fn foo() { let café_foo = foo; }\n".as_bytes())]);
        let base_digest = base.tree_blake3();

        let step1 = make_drv("step-1", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "foo".to_string(),
            to: "bar".to_string(),
        });
        let (mid, r1) = replay_derivation(&base, &step1).expect("step 1");
        assert_eq!(
            mid.get("src/utf8.rs").expect("utf8 file"),
            "/* café */ fn bar() { let café_foo = bar; }\n".as_bytes()
        );

        let step2 = make_drv("step-2", &base_digest, TransformOp::OctetAutoFix {
            rule_id: "OCTET-009".to_string(),
            target_paths: vec!["src/utf8.rs".to_string()],
            pattern: "fn bar()".to_string(),
            replacement: "pub fn bar()".to_string(),
        })
        .retarget_parent(r1.output_tree_blake3);

        let mut cache = DerivationCache::new();
        let (final_tree, receipts) = replay_chain(&base, &[step1, step2], &mut cache).expect("chained replay");
        assert_eq!(receipts.len(), 2);
        assert_eq!(
            final_tree.get("src/utf8.rs").expect("final utf8"),
            "/* café */ pub fn bar() { let café_foo = bar; }\n".as_bytes()
        );
    }

    #[test]
    fn incremental_max_file_bytes_bounds_prevent_amplification_in_all_text_ops() {
        // 1. RenameSymbol amplification: 150,000 occurrences of "a " (300 KB) expanded to 10-byte ident (>
        //    1 MiB)
        let repeated = "a ".repeat(150_000);
        let base_rename = sample_tree(&[("src/big.rs", repeated.as_bytes())]);
        let rename_drv = make_drv("amp-rename", &base_rename.tree_blake3(), TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "a".to_string(),
            to: "long_ident".to_string(),
        });
        assert!(matches!(
            replay_derivation(&base_rename, &rename_drv),
            Err(DrvcsError::FileTooLarge {
                max: MAX_FILE_BYTES,
                ..
            })
        ));

        // 2. OctetAutoFix amplification
        let octet_drv = make_drv("amp-octet", &base_rename.tree_blake3(), TransformOp::OctetAutoFix {
            rule_id: "OCTET-AMP".to_string(),
            target_paths: vec!["src/big.rs".to_string()],
            pattern: "a ".to_string(),
            replacement: "xxxxxxxxxx".to_string(),
        });
        assert!(matches!(
            replay_derivation(&base_rename, &octet_drv),
            Err(DrvcsError::FileTooLarge {
                max: MAX_FILE_BYTES,
                ..
            })
        ));

        // 3. VeinExtract import insertion exceeding MAX_FILE_BYTES
        let full_file = "x".repeat(MAX_FILE_BYTES);
        let base_vein = sample_tree(&[("src/full.rs", full_file.as_bytes())]);
        let vein_drv = make_drv("amp-vein", &base_vein.tree_blake3(), TransformOp::VeinExtract {
            source_path: "src/full.rs".to_string(),
            target_path: "src/helper.rs".to_string(),
            symbol_name: "helper".to_string(),
            extracted_body: b"pub fn helper() {}\n".to_vec(),
            import_line: "use crate::helper;".to_string(),
        });
        assert!(matches!(
            replay_derivation(&base_vein, &vein_drv),
            Err(DrvcsError::FileTooLarge {
                max: MAX_FILE_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn parameter_and_metadata_length_bounds_fail_closed() {
        let base = sample_tree(&[("src/lib.rs", b"fn a() {}\n")]);
        let base_digest = base.tree_blake3();

        let oversized_ident = "a".repeat(MAX_IDENT_BYTES + 1);
        let drv_bad_ident = make_drv("bad-ident", &base_digest, TransformOp::RenameSymbol {
            path_prefix: String::new(),
            from: oversized_ident,
            to: "b".to_string(),
        });
        assert!(matches!(drv_bad_ident.validate(), Err(DrvcsError::InvalidOperation { .. })));

        let drv_bad_pattern = make_drv("bad-pat", &base_digest, TransformOp::OctetAutoFix {
            rule_id: "R1".to_string(),
            target_paths: vec!["src/lib.rs".to_string()],
            pattern: "x".repeat(MAX_PATTERN_BYTES + 1),
            replacement: "y".to_string(),
        });
        assert!(matches!(drv_bad_pattern.validate(), Err(DrvcsError::InvalidOperation { .. })));

        let drv_bad_rule = make_drv("bad-rule", &base_digest, TransformOp::OctetAutoFix {
            rule_id: "R".repeat(MAX_RULE_ID_BYTES + 1),
            target_paths: vec!["src/lib.rs".to_string()],
            pattern: "a".to_string(),
            replacement: "b".to_string(),
        });
        assert!(matches!(drv_bad_rule.validate(), Err(DrvcsError::InvalidOperation { .. })));

        let drv_bad_import_len = make_drv("bad-imp", &base_digest, TransformOp::VeinExtract {
            source_path: "src/lib.rs".to_string(),
            target_path: "src/b.rs".to_string(),
            symbol_name: "b".to_string(),
            extracted_body: b"pub fn b() {}\n".to_vec(),
            import_line: "u".repeat(MAX_IMPORT_LINE_BYTES + 1),
        });
        assert!(matches!(drv_bad_import_len.validate(), Err(DrvcsError::InvalidOperation { .. })));

        let mut drv_bad_meta = make_drv(&"d".repeat(MAX_METADATA_BYTES + 1), &base_digest, TransformOp::RenameSymbol {
            path_prefix: String::new(),
            from: "a".to_string(),
            to: "b".to_string(),
        });
        assert!(matches!(drv_bad_meta.validate(), Err(DrvcsError::InvalidOperation { .. })));

        drv_bad_meta.derivation_id = "ok".to_string();
        drv_bad_meta.toolchain_digest = "t".repeat(MAX_METADATA_BYTES + 1);
        assert!(matches!(drv_bad_meta.validate(), Err(DrvcsError::InvalidOperation { .. })));

        drv_bad_meta.toolchain_digest = "ok".to_string();
        drv_bad_meta.touched_units = vec!["u".repeat(MAX_PATH_BYTES + 1)];
        assert!(matches!(drv_bad_meta.validate(), Err(DrvcsError::InvalidOperation { .. })));
    }

    #[test]
    fn vein_extract_rejects_multiline_import_lines_and_normalizes_single_trailing_newline() {
        let base = sample_tree(&[("src/lib.rs", b"pub fn main() {}\n")]);
        let base_digest = base.tree_blake3();

        for bad_import in [
            "use crate::a;\nuse crate::b;",
            "use crate::a;\n\n",
            "use crate::a;\ruse crate::b;",
        ] {
            let drv = make_drv("multiline", &base_digest, TransformOp::VeinExtract {
                source_path: "src/lib.rs".to_string(),
                target_path: "src/a.rs".to_string(),
                symbol_name: "a".to_string(),
                extracted_body: b"pub fn a() {}\n".to_vec(),
                import_line: bad_import.to_string(),
            });
            assert!(
                matches!(replay_derivation(&base, &drv), Err(DrvcsError::InvalidOperation { .. })),
                "expected InvalidOperation for multiline import `{bad_import:?}`"
            );
        }

        // Single trailing newline is accepted and strictly idempotent on replay.
        let single_nl = make_drv("single-nl", &base_digest, TransformOp::VeinExtract {
            source_path: "src/lib.rs".to_string(),
            target_path: "src/a.rs".to_string(),
            symbol_name: "a".to_string(),
            extracted_body: b"pub fn a() {}\n".to_vec(),
            import_line: "use crate::a;\n".to_string(),
        });
        let (after_one, r1) = replay_derivation(&base, &single_nl).expect("first extract");
        assert!(!r1.early_cutoff_hit);
        assert_eq!(after_one.get("src/lib.rs").expect("lib.rs"), b"use crate::a;\npub fn main() {}\n");
        let single_nl_again = single_nl.retarget_parent(after_one.tree_blake3());
        let (_after_two, r2) = replay_derivation(&after_one, &single_nl_again).expect("idempotent replay");
        assert!(r2.early_cutoff_hit);
    }

    #[test]
    fn unicode_and_nickel_identifier_boundaries_prevent_partial_token_corruption() {
        // Unicode alphanumeric adjacency must NOT be split by RenameSymbol.
        let base_unicode = sample_tree(&[("src/uni.rs", "let x = caféfoo + fooé + café_foo + foo;\n".as_bytes())]);
        let uni_drv = make_drv("uni-rename", &base_unicode.tree_blake3(), TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "foo".to_string(),
            to: "bar".to_string(),
        });
        let (uni_out, _) = replay_derivation(&base_unicode, &uni_drv).expect("unicode rename");
        assert_eq!(uni_out.get("src/uni.rs").expect("uni.rs"), "let x = caféfoo + fooé + café_foo + bar;\n".as_bytes());

        // Nickel `-` and `'` identifier continuations must NOT be corrupted by NickelSchemaMigrate.
        let base_ncl =
            sample_tree(&[("schema/cfg.ncl", b"{ foo = 1, foo-bar = 2, my-foo = 3, foo' = 4, old-timeout = 30 }\n")]);
        let ncl_drv = make_drv("ncl-boundary", &base_ncl.tree_blake3(), TransformOp::NickelSchemaMigrate {
            target_paths: vec!["schema/cfg.ncl".to_string()],
            from_field: "foo".to_string(),
            to_field: "baz".to_string(),
        });
        let (ncl_out, _) = replay_derivation(&base_ncl, &ncl_drv).expect("ncl boundary migrate");
        assert_eq!(
            ncl_out.get("schema/cfg.ncl").expect("cfg.ncl"),
            b"{ baz = 1, foo-bar = 2, my-foo = 3, foo' = 4, old-timeout = 30 }\n"
        );

        // Hyphenated Nickel field migration is supported while leading `-` is rejected.
        let hyphen_drv = make_drv("ncl-hyphen", &ncl_out.tree_blake3(), TransformOp::NickelSchemaMigrate {
            target_paths: vec!["schema/cfg.ncl".to_string()],
            from_field: "old-timeout".to_string(),
            to_field: "timeout-secs".to_string(),
        });
        let (ncl_out2, _) = replay_derivation(&ncl_out, &hyphen_drv).expect("hyphen migrate");
        assert_eq!(
            ncl_out2.get("schema/cfg.ncl").expect("cfg.ncl"),
            b"{ baz = 1, foo-bar = 2, my-foo = 3, foo' = 4, timeout-secs = 30 }\n"
        );

        let bad_leading_hyphen =
            make_drv("ncl-bad-hyphen", &ncl_out2.tree_blake3(), TransformOp::NickelSchemaMigrate {
                target_paths: vec!["schema/cfg.ncl".to_string()],
                from_field: "-bad".to_string(),
                to_field: "good".to_string(),
            });
        assert!(matches!(bad_leading_hyphen.validate(), Err(DrvcsError::InvalidOperation { .. })));
    }

    #[test]
    fn commutativity_union_disjoint_paths_checks_both_execution_orders() {
        let a_first = vec!["src/a.rs".to_string()];
        let a_second = vec!["src/a.rs".to_string(), "src/shared.rs".to_string()];
        let b_first = vec!["src/b.rs".to_string()];
        let b_second = vec!["src/shared.rs".to_string()];

        assert!(
            !commutativity::union_paths_are_disjoint(&a_first, &a_second, &b_first, &b_second),
            "overlap introduced in second step must mark paths non-disjoint"
        );
        assert!(commutativity::union_paths_are_disjoint(&a_first, &a_first, &b_first, &b_first));
    }

    #[test]
    fn replay_chain_rejects_inconsistent_cache_entry_and_recomputes() {
        let base = sample_tree(&[("src/lib.rs", b"fn old() {}\n")]);
        let base_digest = base.tree_blake3();
        let drv = make_drv("rename-old", &base_digest, TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "old".to_string(),
            to: "new_fn".to_string(),
        });

        let key = CacheKey {
            parent_tree_blake3: base_digest.clone(),
            op_digest: drv.op.op_digest().expect("op digest"),
            toolchain_digest: drv.toolchain_digest.clone(),
        };

        // Insert a deliberately corrupted cache entry whose tree digest disagrees with its receipt.
        let corrupt_tree = sample_tree(&[("src/lib.rs", b"fn corrupted() {}\n")]);
        let bogus_receipt = DerivationReceipt {
            derivation_blake3: drv.derivation_blake3().expect("drv digest"),
            parent_tree_blake3: base_digest.clone(),
            output_tree_blake3: "blake3:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            early_cutoff_hit: false,
            cache_hit: false,
            changed_paths: vec!["src/lib.rs".to_string()],
        };
        let mut cache = DerivationCache::new();
        cache.insert(key, (corrupt_tree, bogus_receipt));

        // First replay must ignore the corrupt cache entry, recompute, and repair the cache.
        let (out1, receipts1) = replay_chain(&base, core::slice::from_ref(&drv), &mut cache).expect("recompute");
        assert_eq!(receipts1.len(), 1);
        assert!(!receipts1[0].cache_hit);
        assert_eq!(out1.get("src/lib.rs").expect("lib.rs"), b"fn new_fn() {}\n");

        // Second replay must now hit the repaired, consistent cache entry.
        let (out2, receipts2) = replay_chain(&base, &[drv], &mut cache).expect("cache hit after repair");
        assert_eq!(out1, out2);
        assert!(receipts2[0].cache_hit);
    }
}
