#![forbid(unsafe_code)]

use std::io::Write;
use std::process::Command;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use mantle_drvcs::KilnAttachDerivationRequest;
use mantle_drvcs::KilnRecordProofRequest;
use mantle_drvcs_core::CommutativityProof;
use mantle_drvcs_core::CommutativityVerdict;
use mantle_drvcs_core::DerivationReceipt;
use mantle_drvcs_core::TransformDerivation;
use mantle_drvcs_core::TransformOp;
use mantle_drvcs_core::blake3_bytes;
use tempfile::TempDir;

const TEST_TOOLCHAIN: &str = "blake3:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn bin_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mantle-drvcs"))
}

fn write_file(dir: &Dir, rel_path: &str, bytes: &[u8]) {
    if let Some((parent, _)) = rel_path.rsplit_once('/') {
        dir.create_dir_all(parent).expect("create parent dirs");
    }
    let mut f = dir.create(rel_path).expect("create file");
    f.write_all(bytes).expect("write bytes");
    f.flush().expect("flush");
}

#[test]
fn cli_tree_hash_replay_materialize_and_prove_end_to_end() {
    let ws_tmp = TempDir::new().expect("ws tempdir");
    let out_tmp = TempDir::new().expect("out tempdir");
    let json_tmp = TempDir::new().expect("json tempdir");

    let ws_dir = Dir::open_ambient_dir(ws_tmp.path(), ambient_authority()).expect("open ws");
    let json_dir = Dir::open_ambient_dir(json_tmp.path(), ambient_authority()).expect("open json");

    let initial_lib = b"pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { 2 }\n";
    write_file(&ws_dir, "src/lib.rs", initial_lib);
    write_file(&ws_dir, ".git/HEAD", b"ignored\n");

    // 1. tree-hash
    let hash_out = bin_cmd()
        .args(["tree-hash", ws_tmp.path().to_str().expect("utf8 path")])
        .output()
        .expect("run tree-hash");
    assert!(hash_out.status.success(), "tree-hash failed: {:?}", hash_out);
    let hash_val: serde_json::Value = serde_json::from_slice(&hash_out.stdout).expect("parse tree-hash json");
    let base_digest = hash_val
        .get("tree_blake3")
        .and_then(serde_json::Value::as_str)
        .expect("tree_blake3 string")
        .to_string();
    assert_eq!(hash_val.get("file_count").and_then(serde_json::Value::as_u64), Some(1));

    // 2. replay + --write-to
    let drv_a = TransformDerivation {
        derivation_id: "drv-a".to_string(),
        parent_tree_blake3: base_digest.clone(),
        op: TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "alpha".to_string(),
            to: "alpha_v2".to_string(),
        },
        toolchain_digest: TEST_TOOLCHAIN.to_string(),
        touched_units: vec!["src".to_string()],
    };
    let drv_b = TransformDerivation {
        derivation_id: "drv-b".to_string(),
        parent_tree_blake3: base_digest.clone(),
        op: TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "beta".to_string(),
            to: "beta_v2".to_string(),
        },
        toolchain_digest: TEST_TOOLCHAIN.to_string(),
        touched_units: vec!["src".to_string()],
    };

    write_file(&json_dir, "chain.json", &serde_json::to_vec_pretty(&vec![drv_a.clone()]).expect("serialize chain"));
    write_file(&json_dir, "drv_a.json", &serde_json::to_vec_pretty(&drv_a).expect("serialize drv_a"));
    write_file(&json_dir, "drv_b.json", &serde_json::to_vec_pretty(&drv_b).expect("serialize drv_b"));

    let materialized_dir = out_tmp.path().join("materialized");
    let replay_out = bin_cmd()
        .args([
            "replay",
            ws_tmp.path().to_str().expect("ws path"),
            json_tmp.path().join("chain.json").to_str().expect("chain path"),
            "--write-to",
            materialized_dir.to_str().expect("out path"),
        ])
        .output()
        .expect("run replay");
    assert!(replay_out.status.success(), "replay failed: {:?}", replay_out);
    let receipts: Vec<DerivationReceipt> = serde_json::from_slice(&replay_out.stdout).expect("parse receipts");
    assert_eq!(receipts.len(), 1);
    let expected_out_digest = receipts.first().expect("receipt").output_tree_blake3.clone();

    // tree-hash on materialized dir matches output_tree_blake3 exactly.
    let mat_hash_out = bin_cmd()
        .args(["tree-hash", materialized_dir.to_str().expect("mat path")])
        .output()
        .expect("run tree-hash on materialized");
    assert!(mat_hash_out.status.success());
    let mat_val: serde_json::Value = serde_json::from_slice(&mat_hash_out.stdout).expect("parse mat json");
    assert_eq!(mat_val.get("tree_blake3").and_then(serde_json::Value::as_str), Some(expected_out_digest.as_str()));

    // 3. replay with --kiln-actor and --pr-number
    let attach_out = bin_cmd()
        .args([
            "replay",
            ws_tmp.path().to_str().expect("ws path"),
            json_tmp.path().join("chain.json").to_str().expect("chain path"),
            "--kiln-actor",
            "ci-bot",
            "--pr-number",
            "42",
        ])
        .output()
        .expect("run replay kiln attach");
    assert!(attach_out.status.success(), "attach failed: {:?}", attach_out);
    let attach_req: KilnAttachDerivationRequest = serde_json::from_slice(&attach_out.stdout).expect("parse attach req");
    assert_eq!(attach_req.actor, "ci-bot");
    assert_eq!(attach_req.pr_number, 42);
    assert_eq!(attach_req.derivation.op_kind, "rename_symbol");
    assert_eq!(attach_req.derivation.output_tree_blake3, expected_out_digest);
    assert!(!attach_req.derivation.early_cutoff_hit);

    // 4. prove plain JSON
    let prove_out = bin_cmd()
        .args([
            "prove",
            ws_tmp.path().to_str().expect("ws path"),
            json_tmp.path().join("drv_a.json").to_str().expect("drv_a path"),
            json_tmp.path().join("drv_b.json").to_str().expect("drv_b path"),
        ])
        .output()
        .expect("run prove");
    assert!(prove_out.status.success(), "prove failed: {:?}", prove_out);
    let proof: CommutativityProof = serde_json::from_slice(&prove_out.stdout).expect("parse proof");
    assert!(proof.verify_proof_digest());
    assert!(matches!(proof.verdict, CommutativityVerdict::Commutative {
        disjoint_paths: false,
        ..
    }));

    // 5. prove --kiln-json
    let kiln_prove_out = bin_cmd()
        .args([
            "prove",
            ws_tmp.path().to_str().expect("ws path"),
            json_tmp.path().join("drv_a.json").to_str().expect("drv_a path"),
            json_tmp.path().join("drv_b.json").to_str().expect("drv_b path"),
            "--kiln-json",
            "--actor",
            "ci-bot",
            "--base-sha",
            "0123456789abcdef",
            "--pr-a",
            "10",
            "--pr-b",
            "11",
        ])
        .output()
        .expect("run prove --kiln-json");
    assert!(kiln_prove_out.status.success(), "prove kiln failed: {:?}", kiln_prove_out);
    let kiln_req: KilnRecordProofRequest = serde_json::from_slice(&kiln_prove_out.stdout).expect("parse kiln proof");
    assert_eq!(kiln_req.actor, "ci-bot");
    assert_eq!(kiln_req.pr_a, 10);
    assert_eq!(kiln_req.pr_b, 11);
    assert_eq!(kiln_req.base_sha, "0123456789abcdef");
    assert_eq!(kiln_req.ab_tree_blake3, kiln_req.ba_tree_blake3);
    assert!(!kiln_req.disjoint_paths);

    // 6. Conflict with --kiln-json must exit non-zero.
    let conflict_a = TransformDerivation {
        derivation_id: "c-a".to_string(),
        parent_tree_blake3: base_digest.clone(),
        op: TransformOp::RawPatch {
            path: "src/lib.rs".to_string(),
            expected_before_blake3: Some(blake3_bytes(initial_lib)),
            replacement: b"one\n".to_vec(),
        },
        toolchain_digest: TEST_TOOLCHAIN.to_string(),
        touched_units: vec!["src".to_string()],
    };
    let conflict_b = TransformDerivation {
        derivation_id: "c-b".to_string(),
        parent_tree_blake3: base_digest,
        op: TransformOp::RawPatch {
            path: "src/lib.rs".to_string(),
            expected_before_blake3: Some(blake3_bytes(initial_lib)),
            replacement: b"two\n".to_vec(),
        },
        toolchain_digest: TEST_TOOLCHAIN.to_string(),
        touched_units: vec!["src".to_string()],
    };
    write_file(&json_dir, "conflict_a.json", &serde_json::to_vec(&conflict_a).expect("serialize c_a"));
    write_file(&json_dir, "conflict_b.json", &serde_json::to_vec(&conflict_b).expect("serialize c_b"));

    let conflict_fail = bin_cmd()
        .args([
            "prove",
            ws_tmp.path().to_str().expect("ws path"),
            json_tmp.path().join("conflict_a.json").to_str().expect("c_a path"),
            json_tmp.path().join("conflict_b.json").to_str().expect("c_b path"),
            "--kiln-json",
            "--actor",
            "ci-bot",
            "--base-sha",
            "0123456789abcdef",
            "--pr-a",
            "10",
            "--pr-b",
            "11",
        ])
        .output()
        .expect("run conflict prove --kiln-json");
    assert!(!conflict_fail.status.success(), "conflict --kiln-json must fail closed");
}

#[test]
fn cli_replay_rejects_symlink_write_to_and_avoids_writing_on_invalid_kiln_args() {
    let ws_tmp = TempDir::new().expect("ws tempdir");
    let out_tmp = TempDir::new().expect("out tempdir");
    let json_tmp = TempDir::new().expect("json tempdir");

    let ws_dir = Dir::open_ambient_dir(ws_tmp.path(), ambient_authority()).expect("open ws");
    let out_parent = Dir::open_ambient_dir(out_tmp.path(), ambient_authority()).expect("open out parent");
    let json_dir = Dir::open_ambient_dir(json_tmp.path(), ambient_authority()).expect("open json");

    write_file(&ws_dir, "src/lib.rs", b"pub fn alpha() -> u32 { 1 }\n");

    let hash_out = bin_cmd()
        .args(["tree-hash", ws_tmp.path().to_str().expect("ws path")])
        .output()
        .expect("run tree-hash");
    assert!(hash_out.status.success());
    let hash_val: serde_json::Value = serde_json::from_slice(&hash_out.stdout).expect("parse hash json");
    let base_digest = hash_val.get("tree_blake3").and_then(serde_json::Value::as_str).expect("tree_blake3").to_string();

    let drv = TransformDerivation {
        derivation_id: "drv-1".to_string(),
        parent_tree_blake3: base_digest,
        op: TransformOp::RenameSymbol {
            path_prefix: "src".to_string(),
            from: "alpha".to_string(),
            to: "beta".to_string(),
        },
        toolchain_digest: TEST_TOOLCHAIN.to_string(),
        touched_units: vec!["src".to_string()],
    };
    write_file(&json_dir, "chain.json", &serde_json::to_vec(&vec![drv]).expect("serialize chain"));

    // 1. Symlink `--write-to` must fail closed without writing into the symlink target.
    out_parent.create_dir_all("real_target").expect("create real_target");
    out_parent.symlink_contents("real_target", "link_out").expect("create symlink out dir");
    let symlink_out = bin_cmd()
        .args([
            "replay",
            ws_tmp.path().to_str().expect("ws path"),
            json_tmp.path().join("chain.json").to_str().expect("chain path"),
            "--write-to",
            out_tmp.path().join("link_out").to_str().expect("link path"),
        ])
        .output()
        .expect("run replay symlink write-to");
    assert!(!symlink_out.status.success(), "symlink --write-to must fail closed");
    assert!(!out_tmp.path().join("real_target/src/lib.rs").exists(), "symlink target must remain untouched");

    // 2. Invalid `--pr-number 0` with `--write-to` must fail BEFORE creating or writing `--write-to`.
    let untouched_dir = out_tmp.path().join("should_not_exist");
    let invalid_pr = bin_cmd()
        .args([
            "replay",
            ws_tmp.path().to_str().expect("ws path"),
            json_tmp.path().join("chain.json").to_str().expect("chain path"),
            "--write-to",
            untouched_dir.to_str().expect("untouched path"),
            "--kiln-actor",
            "ci-bot",
            "--pr-number",
            "0",
        ])
        .output()
        .expect("run replay invalid pr_number");
    assert!(!invalid_pr.status.success(), "pr_number=0 must fail");
    assert!(!untouched_dir.exists(), "--write-to must not be created when CLI args are invalid");
}
