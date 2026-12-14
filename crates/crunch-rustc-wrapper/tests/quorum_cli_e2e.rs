use std::ffi::CString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use crunch_rust_cache::RustCache;
use crunch_rust_cache::quorum::QUORUM_ATTESTATIONS_DIRECTORY;
use crunch_rust_cache::quorum::QUORUM_RECEIPTS_DIRECTORY;
use crunch_rust_cache::quorum::QuorumPromotionPolicy;
use crunch_rust_cache::quorum::QuorumPromotionReceipt;
use crunch_rust_cache::quorum::TrustedBuilderKey;
use crunch_rust_cache_core::PERTURB_CHECK_REPORT_SCHEMA;
use crunch_rust_cache_core::PerturbCheckReport;
use crunch_rust_cache_core::PerturbCheckVerdict;
use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use crunch_rust_cache_core::canonical_remap::CANONICAL_REMAP_PLAN_SCHEMA;
use crunch_rust_cache_core::canonical_remap::CanonicalRemapPlan;
use crunch_rust_cache_core::repro_diff::DivergenceCategory;
use crunch_rust_cache_core::repro_diff::EntropyLeakCategory;
use crunch_rust_cache_core::repro_diff::EntropyScanReport;
use crunch_rust_cache_core::repro_diff::ReproDiffReport;
use crunch_rustc_wrapper::quorum_cli::EXIT_REPRODUCIBILITY_DIVERGENCE;
use crunch_rustc_wrapper::quorum_cli::EXIT_USAGE;
use crunch_rustc_wrapper::quorum_cli::KeygenOutput;
use crunch_rustc_wrapper::quorum_cli::QUORUM_PROMOTION_POLICY_FILENAME;
use crunch_rustc_wrapper::quorum_cli::QuorumCliReport;
use crunch_rustc_wrapper::quorum_cli::QuorumStatus;
use crunch_rustc_wrapper::quorum_cli::check_quorum_promotion_gate;
use crunch_rustc_wrapper::quorum_cli::load_optional_daemon_quorum_policy;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_mantle-rust-cache-quorum")
}

fn run_quorum(args: &[&str]) -> std::process::Output {
    Command::new(bin_path()).args(args).output().expect("spawn mantle-rust-cache-quorum")
}

fn hash_hex(label: &[u8]) -> String {
    blake3::hash(label).to_hex().to_string()
}

fn create_symlink(target: &Path, link: &Path) {
    let target_cstr = CString::new(target.to_str().expect("utf8 target")).expect("cstring target");
    let link_cstr = CString::new(link.to_str().expect("utf8 link")).expect("cstring link");
    // SAFETY: `target_cstr` and `link_cstr` are valid NUL-terminated C strings.
    let rc = unsafe { libc::symlink(target_cstr.as_ptr(), link_cstr.as_ptr()) };
    assert_eq!(rc, 0, "create test symlink {} -> {}", link.display(), target.display());
}

fn write_two_builder_policy(path: &Path, pub_a: &str, pub_b: &str, require_abi: bool) -> QuorumPromotionPolicy {
    let policy = QuorumPromotionPolicy {
        min_distinct_builders: 2,
        trusted_builders: vec![
            TrustedBuilderKey {
                builder_id: "builder-a".to_string(),
                key_id: "builder-a-k1".to_string(),
                public_key_hex: pub_a.to_string(),
            },
            TrustedBuilderKey {
                builder_id: "builder-b".to_string(),
                key_id: "builder-b-k1".to_string(),
                public_key_hex: pub_b.to_string(),
            },
        ],
        require_abi_cutoff_digest: require_abi,
    };
    fs::write(path, serde_json::to_vec_pretty(&policy).expect("encode policy")).expect("write policy");
    policy
}

#[test]
fn end_to_end_multi_builder_quorum_lifecycle_and_promotion_gate() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let state_dir = dir.path().join("state");
    let key_a_path = dir.path().join("keys").join("builder-a.key");
    let key_b_path = dir.path().join("keys").join("builder-b.key");
    let policy_path = dir.path().join("quorum-policy.json");

    // 1. Keygen for builder-a and builder-b (private seed must never appear on stdout).
    let out_a = run_quorum(&["keygen", "--out", key_a_path.to_str().expect("utf8")]);
    assert!(out_a.status.success(), "keygen a failed: {}", String::from_utf8_lossy(&out_a.stderr));
    let keygen_a: KeygenOutput = serde_json::from_slice(&out_a.stdout).expect("parse keygen a");
    let seed_a = fs::read_to_string(&key_a_path).expect("read seed a");
    assert_eq!(seed_a.len(), 64);
    assert!(!String::from_utf8_lossy(&out_a.stdout).contains(&seed_a));
    assert_eq!(keygen_a.public_key_hex.len(), 64);

    // Keygen refuses to overwrite an existing key file.
    let overwrite = run_quorum(&["keygen", "--out", key_a_path.to_str().expect("utf8")]);
    assert!(!overwrite.status.success(), "keygen must refuse overwriting existing key");

    let out_b = run_quorum(&["keygen", "--out", key_b_path.to_str().expect("utf8")]);
    assert!(out_b.status.success(), "keygen b failed: {}", String::from_utf8_lossy(&out_b.stderr));
    let keygen_b: KeygenOutput = serde_json::from_slice(&out_b.stdout).expect("parse keygen b");
    let seed_b = fs::read_to_string(&key_b_path).expect("read seed b");
    assert!(!String::from_utf8_lossy(&out_b.stdout).contains(&seed_b));
    assert_ne!(keygen_a.public_key_hex, keygen_b.public_key_hex);

    let policy = write_two_builder_policy(&policy_path, &keygen_a.public_key_hex, &keygen_b.public_key_hex, true);
    let action_digest = hash_hex(b"w60-e2e-action");
    let output_digest = hash_hex(b"w60-e2e-output");
    let abi_digest = hash_hex(b"w60-e2e-rmeta-abi");

    let state_str = state_dir.to_str().expect("utf8");
    let policy_str = policy_path.to_str().expect("utf8");

    // 2. Before any attestations: status is pending 0/2 and verify fails closed.
    let status0 = run_quorum(&[
        "status",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_digest,
    ]);
    assert!(status0.status.success(), "status0 stderr: {}", String::from_utf8_lossy(&status0.stderr));
    let report0: QuorumCliReport = serde_json::from_slice(&status0.stdout).expect("parse status0");
    assert_eq!(report0.status, QuorumStatus::Pending);
    assert!(!report0.promoted);
    assert_eq!(report0.attestation_count, 0);
    assert_eq!(report0.required_quorum, 2);

    let verify0 = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_digest,
    ]);
    assert!(!verify0.status.success(), "verify must fail closed at 0/2");

    // 3. Attest builder-a -> 1/2 pending; verify still fails closed.
    let attest_a = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "builder-a",
        "--key-file",
        key_a_path.to_str().expect("utf8"),
        "--action-digest",
        &action_digest,
        "--output-digest",
        &output_digest,
        "--abi-cutoff-digest",
        &abi_digest,
        "--attested-at-unix-secs",
        "1797217200",
    ]);
    assert!(attest_a.status.success(), "attest a failed: {}", String::from_utf8_lossy(&attest_a.stderr));
    let report_a: QuorumCliReport = serde_json::from_slice(&attest_a.stdout).expect("parse attest a");
    assert_eq!(report_a.status, QuorumStatus::Pending);
    assert!(!report_a.promoted);
    assert_eq!(report_a.attestation_count, 1);
    assert_eq!(report_a.required_quorum, 2);
    assert_eq!(report_a.verified_builders, vec!["builder-a".to_string()]);
    assert_eq!(report_a.receipt_digest_blake3, None);
    assert_eq!(report_a.abi_cutoff_digest_blake3.as_deref(), Some(abi_digest.as_str()));
    assert_eq!(report_a.attested_at_unix_secs, Some(1_797_217_200));

    let verify1 = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_digest,
    ]);
    assert!(!verify1.status.success(), "verify must fail closed at 1/2");

    let cache = RustCache::open_quorum_state(state_dir.clone()).expect("open quorum state");
    let gate1 = check_quorum_promotion_gate(&cache, &format!("{RUST_ACTION_REF_PREFIX}{action_digest}"), &policy)
        .expect("gate 1/2");
    assert!(!gate1.promoted);
    assert_eq!(gate1.verified_builders, vec!["builder-a".to_string()]);

    // 4. Duplicate builder-a retry MUST NOT double-count!
    let attest_a_dup = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "builder-a",
        "--key-file",
        key_a_path.to_str().expect("utf8"),
        "--action-digest",
        &action_digest,
        "--output-digest",
        &output_digest,
        "--abi-cutoff-digest",
        &abi_digest,
    ]);
    assert!(attest_a_dup.status.success());
    let report_a_dup: QuorumCliReport = serde_json::from_slice(&attest_a_dup.stdout).expect("parse dup");
    assert_eq!(report_a_dup.status, QuorumStatus::Pending);
    assert!(!report_a_dup.promoted);
    assert_eq!(report_a_dup.attestation_count, 1);

    let verify_dup = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_digest,
    ]);
    assert!(!verify_dup.status.success(), "duplicate builder-a must not satisfy quorum");

    // 5. Attest builder-b with identical output & ABI cutoff -> 2/2 promoted!
    let attest_b = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "builder-b",
        "--key-file",
        key_b_path.to_str().expect("utf8"),
        "--action-digest",
        &action_digest,
        "--output-digest",
        &output_digest,
        "--abi-cutoff-digest",
        &abi_digest,
        "--attested-at-unix-secs",
        "1797217210",
    ]);
    assert!(attest_b.status.success(), "attest b failed: {}", String::from_utf8_lossy(&attest_b.stderr));
    let report_b: QuorumCliReport = serde_json::from_slice(&attest_b.stdout).expect("parse attest b");
    assert_eq!(report_b.status, QuorumStatus::Promoted);
    assert!(report_b.promoted);
    assert_eq!(report_b.attestation_count, 2);
    assert_eq!(report_b.required_quorum, 2);
    assert_eq!(report_b.verified_builders, vec!["builder-a".to_string(), "builder-b".to_string()]);
    let expected_receipt_digest = report_b.receipt_digest_blake3.clone().expect("receipt digest");

    // 6. Verify exits 0 with matching receipt_digest_blake3 & abi_cutoff_digest_blake3.
    let verify2 = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_digest,
    ]);
    assert!(verify2.status.success(), "verify2 failed: {}", String::from_utf8_lossy(&verify2.stderr));
    let verified_receipt: QuorumPromotionReceipt = serde_json::from_slice(&verify2.stdout).expect("parse receipt");
    assert_eq!(verified_receipt.receipt_digest_blake3, expected_receipt_digest);
    assert_eq!(verified_receipt.output_tree_blake3, output_digest);
    assert_eq!(verified_receipt.abi_cutoff_digest_blake3.as_deref(), Some(abi_digest.as_str()));
    assert_eq!(verified_receipt.attesting_builders, vec!["builder-a".to_string(), "builder-b".to_string()]);

    // 7. Status and promotion gate both report promoted with matching receipt.
    let status2 = run_quorum(&[
        "status",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_digest,
    ]);
    assert!(status2.status.success());
    let report_status2: QuorumCliReport = serde_json::from_slice(&status2.stdout).expect("parse status2");
    assert_eq!(report_status2.status, QuorumStatus::Promoted);
    assert!(report_status2.promoted);
    assert_eq!(report_status2.receipt_digest_blake3.as_deref(), Some(expected_receipt_digest.as_str()));

    let gate2 = check_quorum_promotion_gate(&cache, &format!("{RUST_ACTION_REF_PREFIX}{action_digest}"), &policy)
        .expect("gate 2/2");
    assert!(gate2.promoted);
    assert_eq!(gate2.receipt, Some(verified_receipt));
}

#[test]
fn reproducibility_divergence_fails_closed_for_output_and_abi_cutoff() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let state_dir = dir.path().join("state");
    let key_a_path = dir.path().join("builder-a.key");
    let key_b_path = dir.path().join("builder-b.key");
    let policy_path = dir.path().join("policy.json");

    let keygen_a: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", key_a_path.to_str().expect("utf8")]).stdout)
            .expect("keygen a");
    let keygen_b: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", key_b_path.to_str().expect("utf8")]).stdout)
            .expect("keygen b");
    write_two_builder_policy(&policy_path, &keygen_a.public_key_hex, &keygen_b.public_key_hex, true);

    let state_str = state_dir.to_str().expect("utf8");
    let policy_str = policy_path.to_str().expect("utf8");

    // Case A: Diverging output_digest.
    let action_out = hash_hex(b"div-output-action");
    let output_1 = hash_hex(b"output-v1");
    let output_2 = hash_hex(b"output-v2");
    let abi_1 = hash_hex(b"abi-v1");

    let att1 = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "builder-a",
        "--key-file",
        key_a_path.to_str().expect("utf8"),
        "--action-digest",
        &action_out,
        "--output-digest",
        &output_1,
        "--abi-cutoff-digest",
        &abi_1,
    ]);
    assert!(att1.status.success());

    let att2_div = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "builder-b",
        "--key-file",
        key_b_path.to_str().expect("utf8"),
        "--action-digest",
        &action_out,
        "--output-digest",
        &output_2,
        "--abi-cutoff-digest",
        &abi_1,
    ]);
    assert_eq!(att2_div.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let div_report: QuorumCliReport = serde_json::from_slice(&att2_div.stdout).expect("parse divergence json");
    assert_eq!(div_report.status, QuorumStatus::Divergent);
    assert!(!div_report.promoted);
    assert_eq!(div_report.error_code.as_deref(), Some("rust-quorum-reproducibility-divergence"));

    let verify_div = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_out,
    ]);
    assert!(!verify_div.status.success(), "verify must fail closed after output divergence");

    // Case B: Diverging abi_cutoff_digest with identical output_digest.
    let action_abi = hash_hex(b"div-abi-action");
    let abi_2 = hash_hex(b"abi-v2");
    assert!(
        run_quorum(&[
            "attest",
            "--state-dir",
            state_str,
            "--policy",
            policy_str,
            "--builder-id",
            "builder-a",
            "--key-file",
            key_a_path.to_str().expect("utf8"),
            "--action-digest",
            &action_abi,
            "--output-digest",
            &output_1,
            "--abi-cutoff-digest",
            &abi_1,
        ])
        .status
        .success()
    );
    let att2_abi_div = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "builder-b",
        "--key-file",
        key_b_path.to_str().expect("utf8"),
        "--action-digest",
        &action_abi,
        "--output-digest",
        &output_1,
        "--abi-cutoff-digest",
        &abi_2,
    ]);
    assert_eq!(att2_abi_div.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let abi_div_report: QuorumCliReport = serde_json::from_slice(&att2_abi_div.stdout).expect("parse abi div json");
    assert_eq!(abi_div_report.status, QuorumStatus::Divergent);
    assert!(!abi_div_report.promoted);
}

#[test]
fn untrusted_builder_and_tampered_receipt_or_attestation_fail_closed() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let state_dir = dir.path().join("state");
    let key_a_path = dir.path().join("builder-a.key");
    let key_b_path = dir.path().join("builder-b.key");
    let rogue_key_path = dir.path().join("rogue.key");
    let policy_path = dir.path().join("policy.json");

    let keygen_a: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", key_a_path.to_str().expect("utf8")]).stdout)
            .expect("keygen a");
    let keygen_b: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", key_b_path.to_str().expect("utf8")]).stdout)
            .expect("keygen b");
    assert!(run_quorum(&["keygen", "--out", rogue_key_path.to_str().expect("utf8")]).status.success());
    write_two_builder_policy(&policy_path, &keygen_a.public_key_hex, &keygen_b.public_key_hex, false);

    let state_str = state_dir.to_str().expect("utf8");
    let policy_str = policy_path.to_str().expect("utf8");
    let action = hash_hex(b"tamper-action");
    let output = hash_hex(b"tamper-output");

    // Untrusted builder ID rejected.
    let unknown_builder = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "rogue-builder",
        "--key-file",
        rogue_key_path.to_str().expect("utf8"),
        "--action-digest",
        &action,
        "--output-digest",
        &output,
    ]);
    assert!(!unknown_builder.status.success());
    assert!(String::from_utf8_lossy(&unknown_builder.stderr).contains("rust-quorum-unknown-builder"));

    // Trusted builder ID signed with rogue key rejected.
    let forged_sig = run_quorum(&[
        "attest",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--builder-id",
        "builder-a",
        "--key-file",
        rogue_key_path.to_str().expect("utf8"),
        "--action-digest",
        &action,
        "--output-digest",
        &output,
    ]);
    assert!(!forged_sig.status.success());
    assert!(String::from_utf8_lossy(&forged_sig.stderr).contains("rust-quorum-invalid-ed25519-signature"));

    // Promote validly, then tamper receipt on disk -> verify must fail closed.
    assert!(
        run_quorum(&[
            "attest",
            "--state-dir",
            state_str,
            "--policy",
            policy_str,
            "--builder-id",
            "builder-a",
            "--key-file",
            key_a_path.to_str().expect("utf8"),
            "--action-digest",
            &action,
            "--output-digest",
            &output,
        ])
        .status
        .success()
    );
    assert!(
        run_quorum(&[
            "attest",
            "--state-dir",
            state_str,
            "--policy",
            policy_str,
            "--builder-id",
            "builder-b",
            "--key-file",
            key_b_path.to_str().expect("utf8"),
            "--action-digest",
            &action,
            "--output-digest",
            &output,
        ])
        .status
        .success()
    );

    let receipt_path = state_dir
        .join(crunch_rust_cache::RUST_CACHE_STATE_DIRECTORY)
        .join(QUORUM_RECEIPTS_DIRECTORY)
        .join(format!("{action}.json"));
    let original_receipt = fs::read(&receipt_path).expect("read receipt");
    let mut tampered: QuorumPromotionReceipt = serde_json::from_slice(&original_receipt).expect("decode receipt");
    tampered.receipt_digest_blake3 = "0".repeat(64);
    fs::write(&receipt_path, serde_json::to_vec(&tampered).expect("encode tampered")).expect("write tampered");

    let verify_tampered = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action,
    ]);
    assert!(!verify_tampered.status.success(), "tampered receipt must fail verify");
    assert!(String::from_utf8_lossy(&verify_tampered.stderr).contains("rust-quorum-receipt-digest-mismatch"));

    // Restore receipt, tamper backing attestation -> verify must still fail closed!
    fs::write(&receipt_path, &original_receipt).expect("restore receipt");
    let att_path = state_dir
        .join(crunch_rust_cache::RUST_CACHE_STATE_DIRECTORY)
        .join(QUORUM_ATTESTATIONS_DIRECTORY)
        .join(&action)
        .join("builder-b.json");
    let mut att_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&att_path).expect("read att")).expect("decode att");
    att_json["payload"]["host_arch"] = serde_json::json!("tampered-arch");
    fs::write(&att_path, serde_json::to_vec(&att_json).expect("encode tampered att")).expect("write tampered att");

    let verify_tampered_att = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action,
    ]);
    assert!(!verify_tampered_att.status.success(), "tampered attestation must fail verify");
    assert!(String::from_utf8_lossy(&verify_tampered_att.stderr).contains("rust-quorum-invalid-ed25519-signature"));
}

#[test]
fn symlinked_key_policy_and_sidecar_paths_are_rejected_fail_closed() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let state_dir = dir.path().join("state");
    let real_key = dir.path().join("real-a.key");
    let real_key_b = dir.path().join("real-b.key");
    let real_policy = dir.path().join("real-policy.json");

    let keygen_a: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", real_key.to_str().expect("utf8")]).stdout)
            .expect("keygen a");
    let keygen_b: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", real_key_b.to_str().expect("utf8")]).stdout)
            .expect("keygen b");
    write_two_builder_policy(&real_policy, &keygen_a.public_key_hex, &keygen_b.public_key_hex, false);

    // 1. Symlinked keygen output target (both live and dangling) must be rejected without clobbering.
    let target_sentinel = dir.path().join("sentinel.txt");
    fs::write(&target_sentinel, b"do-not-clobber").expect("write sentinel");
    let symlink_out = dir.path().join("symlink-out.key");
    create_symlink(&target_sentinel, &symlink_out);
    let keygen_symlink = run_quorum(&["keygen", "--out", symlink_out.to_str().expect("utf8")]);
    assert!(!keygen_symlink.status.success());
    assert!(String::from_utf8_lossy(&keygen_symlink.stderr).contains("quorum-key-path-is-symlink"));
    assert_eq!(fs::read(&target_sentinel).expect("sentinel intact"), b"do-not-clobber");

    // 2. Symlinked --key-file rejected by attest.
    let symlink_key = dir.path().join("symlink-a.key");
    create_symlink(&real_key, &symlink_key);
    let action = hash_hex(b"symlink-action");
    let output = hash_hex(b"symlink-output");
    let attest_symlink_key = run_quorum(&[
        "attest",
        "--state-dir",
        state_dir.to_str().expect("utf8"),
        "--policy",
        real_policy.to_str().expect("utf8"),
        "--builder-id",
        "builder-a",
        "--key-file",
        symlink_key.to_str().expect("utf8"),
        "--action-digest",
        &action,
        "--output-digest",
        &output,
    ]);
    assert!(!attest_symlink_key.status.success());
    assert!(String::from_utf8_lossy(&attest_symlink_key.stderr).contains("quorum-key-path-is-symlink"));

    // 3. Symlinked --policy rejected by attest, verify, and status.
    let symlink_policy = dir.path().join("symlink-policy.json");
    create_symlink(&real_policy, &symlink_policy);
    for subcmd in ["verify", "status"] {
        let out = run_quorum(&[
            subcmd,
            "--state-dir",
            state_dir.to_str().expect("utf8"),
            "--policy",
            symlink_policy.to_str().expect("utf8"),
            "--action-digest",
            &action,
        ]);
        assert!(!out.status.success(), "{subcmd} must reject symlinked policy");
        assert!(String::from_utf8_lossy(&out.stderr).contains("quorum-policy-not-regular-file"));
    }

    let attest_symlink_policy = run_quorum(&[
        "attest",
        "--state-dir",
        state_dir.to_str().expect("utf8"),
        "--policy",
        symlink_policy.to_str().expect("utf8"),
        "--builder-id",
        "builder-a",
        "--key-file",
        real_key.to_str().expect("utf8"),
        "--action-digest",
        &action,
        "--output-digest",
        &output,
    ]);
    assert!(!attest_symlink_policy.status.success());
    assert!(String::from_utf8_lossy(&attest_symlink_policy.stderr).contains("quorum-policy-not-regular-file"));

    // 4. Optional daemon quorum sidecar rejects symlinks fail-closed.
    let daemon_dir = dir.path().join("daemon-cfg");
    fs::create_dir_all(&daemon_dir).expect("mkdir daemon-cfg");
    let daemon_policy_path = daemon_dir.join("daemon-policy.json");
    assert_eq!(load_optional_daemon_quorum_policy(&daemon_policy_path).expect("missing sidecar"), None);
    let sidecar_link = daemon_dir.join(QUORUM_PROMOTION_POLICY_FILENAME);
    create_symlink(&real_policy, &sidecar_link);
    assert!(load_optional_daemon_quorum_policy(&daemon_policy_path).is_err());
}

#[test]
fn missing_or_invalid_cli_args_exit_with_usage_64() {
    let cases: &[&[&str]] = &[
        &[],
        &["unknown-cmd"],
        &["keygen"],
        &["keygen", "--out"],
        &["attest", "--state-dir", "/tmp/state"],
        &["verify", "--state-dir", "/tmp/state", "--policy", "/tmp/p.json"],
        &["status", "--unknown-flag", "x"],
    ];
    for args in cases {
        let out = run_quorum(args);
        assert_eq!(
            out.status.code(),
            Some(EXIT_USAGE),
            "expected exit 64 for args={args:?}, got {:?} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn status_reports_divergent_and_rejects_orphaned_receipt_fail_closed() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let state_dir = dir.path().join("state");
    let key_a_path = dir.path().join("builder-a.key");
    let key_b_path = dir.path().join("builder-b.key");
    let policy_path = dir.path().join("policy.json");

    let keygen_a: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", key_a_path.to_str().expect("utf8")]).stdout)
            .expect("keygen a");
    let keygen_b: KeygenOutput =
        serde_json::from_slice(&run_quorum(&["keygen", "--out", key_b_path.to_str().expect("utf8")]).stdout)
            .expect("keygen b");
    let policy = write_two_builder_policy(&policy_path, &keygen_a.public_key_hex, &keygen_b.public_key_hex, false);

    let state_str = state_dir.to_str().expect("utf8");
    let policy_str = policy_path.to_str().expect("utf8");

    // Promote an action first, then delete backing attestations to create an orphaned receipt.
    let action_orphan = hash_hex(b"orphan-receipt-action");
    let output_1 = hash_hex(b"orphan-output-1");
    for (builder_id, key_path) in [("builder-a", &key_a_path), ("builder-b", &key_b_path)] {
        assert!(
            run_quorum(&[
                "attest",
                "--state-dir",
                state_str,
                "--policy",
                policy_str,
                "--builder-id",
                builder_id,
                "--key-file",
                key_path.to_str().expect("utf8"),
                "--action-digest",
                &action_orphan,
                "--output-digest",
                &output_1,
            ])
            .status
            .success()
        );
    }
    let orphan_att_dir = state_dir
        .join(crunch_rust_cache::RUST_CACHE_STATE_DIRECTORY)
        .join(QUORUM_ATTESTATIONS_DIRECTORY)
        .join(&action_orphan);
    fs::remove_dir_all(&orphan_att_dir).expect("remove attestations");

    let verify_orphan = run_quorum(&[
        "verify",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_orphan,
    ]);
    assert!(!verify_orphan.status.success(), "orphaned receipt must fail verify");
    let status_orphan = run_quorum(&[
        "status",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_orphan,
    ]);
    assert!(!status_orphan.status.success(), "orphaned receipt must fail status");
    let cache = RustCache::open_quorum_state(state_dir.clone()).expect("open quorum state");
    assert!(check_quorum_promotion_gate(&cache, &action_orphan, &policy).is_err());

    // Place two conflicting valid signed attestations on disk -> status reports divergent, gate &
    // verify fail closed.
    let action_div = hash_hex(b"disk-divergent-action");
    let output_a = hash_hex(b"disk-output-a");
    let output_b = hash_hex(b"disk-output-b");
    assert!(
        run_quorum(&[
            "attest",
            "--state-dir",
            state_str,
            "--policy",
            policy_str,
            "--builder-id",
            "builder-a",
            "--key-file",
            key_a_path.to_str().expect("utf8"),
            "--action-digest",
            &action_div,
            "--output-digest",
            &output_a,
        ])
        .status
        .success()
    );
    let key_b = crunch_rustc_wrapper::quorum_cli::load_quorum_signing_key(&key_b_path).expect("load key b");
    let signed_b = crunch_rust_cache::quorum::sign_builder_attestation(
        crunch_rust_cache::quorum::BuilderAttestationPayload {
            schema: crunch_rust_cache::quorum::RUST_BUILDER_ATTESTATION_SCHEMA.to_string(),
            action_digest_blake3: action_div.clone(),
            output_tree_blake3: output_b,
            abi_cutoff_digest_blake3: None,
            builder_id: "builder-b".to_string(),
            host_arch: "x86_64-linux".to_string(),
            rustc_version_digest: hash_hex(b"rustc-1.96.0"),
        },
        "builder-b-k1".to_string(),
        &key_b,
    )
    .expect("sign conflicting b");
    let att_b_path = state_dir
        .join(crunch_rust_cache::RUST_CACHE_STATE_DIRECTORY)
        .join(QUORUM_ATTESTATIONS_DIRECTORY)
        .join(&action_div)
        .join("builder-b.json");
    crunch_rust_cache::quorum::write_builder_attestation_atomic(&att_b_path, &signed_b).expect("write att b");

    let status_div = run_quorum(&[
        "status",
        "--state-dir",
        state_str,
        "--policy",
        policy_str,
        "--action-digest",
        &action_div,
    ]);
    assert!(status_div.status.success(), "status stderr: {}", String::from_utf8_lossy(&status_div.stderr));
    let div_report: QuorumCliReport = serde_json::from_slice(&status_div.stdout).expect("parse divergent status");
    assert_eq!(div_report.status, QuorumStatus::Divergent);
    assert!(!div_report.promoted);
    assert_eq!(div_report.error_code.as_deref(), Some("rust-quorum-reproducibility-divergence"));

    assert!(check_quorum_promotion_gate(&cache, &action_div, &policy).is_err());
    assert!(
        !run_quorum(&[
            "verify",
            "--state-dir",
            state_str,
            "--policy",
            policy_str,
            "--action-digest",
            &action_div,
        ])
        .status
        .success()
    );
}

fn synthetic_ar(entries: &[(&str, u64, u32, u32, &[u8])]) -> Vec<u8> {
    let mut out = b"!<arch>\n".to_vec();
    for &(name, mtime, uid, gid, payload) in entries {
        let formatted_name = if name.starts_with('/') {
            name.to_string()
        } else {
            format!("{name}/")
        };
        let header = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n",
            formatted_name,
            mtime,
            uid,
            gid,
            0o100644u32,
            payload.len()
        );
        assert_eq!(header.len(), 60);
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    out
}

fn synthetic_elf64_le(sections: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut shstrtab = vec![0u8];
    let mut name_offsets = Vec::with_capacity(sections.len());
    for &(name, _, _) in sections {
        name_offsets.push(u32::try_from(shstrtab.len()).expect("offset"));
        shstrtab.extend_from_slice(name.as_bytes());
        shstrtab.push(0);
    }
    let shstrtab_name_off = u32::try_from(shstrtab.len()).expect("offset");
    shstrtab.extend_from_slice(b".shstrtab\0");

    let mut image = vec![0u8; 64];
    image[0..4].copy_from_slice(b"\x7fELF");
    image[4] = 2; // ELFCLASS64
    image[5] = 1; // ELFDATA2LSB
    image[6] = 1;

    let mut data_offsets = Vec::with_capacity(sections.len());
    for &(_, _, data) in sections {
        data_offsets.push(u64::try_from(image.len()).expect("offset"));
        image.extend_from_slice(data);
    }
    let shstrtab_data_off = u64::try_from(image.len()).expect("offset");
    image.extend_from_slice(&shstrtab);
    while !image.len().is_multiple_of(8) {
        image.push(0);
    }

    let shoff = u64::try_from(image.len()).expect("shoff");
    let shnum = u16::try_from(sections.len() + 2).expect("shnum");
    let shstrndx = u16::try_from(sections.len() + 1).expect("shstrndx");
    image[40..48].copy_from_slice(&shoff.to_le_bytes());
    image[58..60].copy_from_slice(&64u16.to_le_bytes());
    image[60..62].copy_from_slice(&shnum.to_le_bytes());
    image[62..64].copy_from_slice(&shstrndx.to_le_bytes());

    image.extend_from_slice(&[0u8; 64]); // SHT_NULL
    for (idx, &(_, sh_type, data)) in sections.iter().enumerate() {
        let mut shdr = [0u8; 64];
        shdr[0..4].copy_from_slice(&name_offsets[idx].to_le_bytes());
        shdr[4..8].copy_from_slice(&sh_type.to_le_bytes());
        shdr[24..32].copy_from_slice(&data_offsets[idx].to_le_bytes());
        shdr[32..40].copy_from_slice(&u64::try_from(data.len()).expect("len").to_le_bytes());
        image.extend_from_slice(&shdr);
    }

    let mut strtab_shdr = [0u8; 64];
    strtab_shdr[0..4].copy_from_slice(&shstrtab_name_off.to_le_bytes());
    strtab_shdr[4..8].copy_from_slice(&3u32.to_le_bytes());
    strtab_shdr[24..32].copy_from_slice(&shstrtab_data_off.to_le_bytes());
    strtab_shdr[32..40].copy_from_slice(&u64::try_from(shstrtab.len()).expect("len").to_le_bytes());
    image.extend_from_slice(&strtab_shdr);

    image
}

#[test]
fn end_to_end_repro_diff_classifies_all_divergence_categories_and_rejects_symlinks() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Identical GNU ar archive -> exit 0.
    let ar_a = dir.path().join("identical_a.rlib");
    let ar_b = dir.path().join("identical_b.rlib");
    let identical_bytes = synthetic_ar(&[("unit.o", 1, 0, 0, b"clean-bytes")]);
    fs::write(&ar_a, &identical_bytes).expect("write ar_a");
    fs::write(&ar_b, &identical_bytes).expect("write ar_b");
    let out_eq = run_quorum(&[
        "diff",
        "--left",
        ar_a.to_str().expect("utf8"),
        "--right",
        ar_b.to_str().expect("utf8"),
    ]);
    assert!(out_eq.status.success(), "stderr={}", String::from_utf8_lossy(&out_eq.stderr));
    let eq_report: ReproDiffReport = serde_json::from_slice(&out_eq.stdout).expect("parse eq report");
    assert!(eq_report.identical);
    assert_eq!(eq_report.primary_category, DivergenceCategory::Identical);

    // 2. TimestampLeak -> exit 2.
    let ts_a = dir.path().join("ts_a.rlib");
    let ts_b = dir.path().join("ts_b.rlib");
    fs::write(&ts_a, synthetic_ar(&[("unit.o", 100, 1000, 1000, b"same-payload")])).expect("write ts_a");
    fs::write(&ts_b, synthetic_ar(&[("unit.o", 200, 0, 0, b"same-payload")])).expect("write ts_b");
    let out_ts = run_quorum(&[
        "diff",
        "--left",
        ts_a.to_str().expect("utf8"),
        "--right",
        ts_b.to_str().expect("utf8"),
    ]);
    assert_eq!(out_ts.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let ts_report: ReproDiffReport = serde_json::from_slice(&out_ts.stdout).expect("parse ts report");
    assert!(!ts_report.identical);
    assert_eq!(ts_report.primary_category, DivergenceCategory::TimestampLeak);
    assert_eq!(ts_report.ar_member_deltas.len(), 1);

    // 3. ReaddirOrderLeak -> exit 2.
    let ord_a = dir.path().join("ord_a.rlib");
    let ord_b = dir.path().join("ord_b.rlib");
    fs::write(&ord_a, synthetic_ar(&[("a.o", 1, 0, 0, b"aaa"), ("b.o", 1, 0, 0, b"bbb")])).expect("write ord_a");
    fs::write(&ord_b, synthetic_ar(&[("b.o", 1, 0, 0, b"bbb"), ("a.o", 1, 0, 0, b"aaa")])).expect("write ord_b");
    let out_ord = run_quorum(&[
        "diff",
        "--left",
        ord_a.to_str().expect("utf8"),
        "--right",
        ord_b.to_str().expect("utf8"),
    ]);
    assert_eq!(out_ord.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let ord_report: ReproDiffReport = serde_json::from_slice(&out_ord.stdout).expect("parse ord report");
    assert_eq!(ord_report.primary_category, DivergenceCategory::ReaddirOrderLeak);

    // 4. PathLeak with explicit --left-root / --right-root -> exit 2.
    let path_a = dir.path().join("path_a.rlib");
    let path_b = dir.path().join("path_b.rlib");
    fs::write(&path_a, synthetic_ar(&[("unit.o", 1, 0, 0, b"src=/work/tree-a/src/lib.rs\0")])).expect("write path_a");
    fs::write(&path_b, synthetic_ar(&[("unit.o", 1, 0, 0, b"src=/work/tree-b/src/lib.rs\0")])).expect("write path_b");
    let out_path = run_quorum(&[
        "diff",
        "--left",
        path_a.to_str().expect("utf8"),
        "--right",
        path_b.to_str().expect("utf8"),
        "--left-root",
        "/work/tree-a",
        "--right-root",
        "/work/tree-b",
    ]);
    assert_eq!(out_path.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let path_report: ReproDiffReport = serde_json::from_slice(&out_path.stdout).expect("parse path report");
    assert_eq!(path_report.primary_category, DivergenceCategory::PathLeak);
    assert!(!path_report.entropy_leaks.is_empty());

    // 5. ELF64 BuildIdOrRandomnessLeak -> exit 2.
    let elf_a = dir.path().join("elf_a.so");
    let elf_b = dir.path().join("elf_b.so");
    fs::write(
        &elf_a,
        synthetic_elf64_le(&[
            (".text", 1, &[0x90, 0xC3, 0x00, 0x00]),
            (".note.gnu.build-id", 7, &[0x11; 20]),
        ]),
    )
    .expect("write elf_a");
    fs::write(
        &elf_b,
        synthetic_elf64_le(&[
            (".text", 1, &[0x90, 0xC3, 0x00, 0x00]),
            (".note.gnu.build-id", 7, &[0x22; 20]),
        ]),
    )
    .expect("write elf_b");
    let out_elf = run_quorum(&[
        "diff",
        "--left",
        elf_a.to_str().expect("utf8"),
        "--right",
        elf_b.to_str().expect("utf8"),
    ]);
    assert_eq!(out_elf.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let elf_report: ReproDiffReport = serde_json::from_slice(&out_elf.stdout).expect("parse elf report");
    assert_eq!(elf_report.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
    assert_eq!(elf_report.elf_section_deltas.len(), 1);
    assert_eq!(elf_report.elf_section_deltas[0].section_name, ".note.gnu.build-id");

    // 6. Symlinked artifact rejected fail-closed.
    let sym_left = dir.path().join("symlink_left.rlib");
    create_symlink(&ar_a, &sym_left);
    let out_sym = run_quorum(&[
        "diff",
        "--left",
        sym_left.to_str().expect("utf8"),
        "--right",
        ar_b.to_str().expect("utf8"),
    ]);
    assert_eq!(out_sym.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out_sym.stderr).contains("repro-artifact-path-is-symlink"));

    // 7. Missing/invalid diff args exit 64.
    let out_usage = run_quorum(&["diff", "--left", ar_a.to_str().expect("utf8")]);
    assert_eq!(out_usage.status.code(), Some(EXIT_USAGE));
}

#[test]
fn end_to_end_repro_probe_enforces_entropy_leak_scanning_and_diff_gates() {
    let dir = tempfile::tempdir().expect("tempdir");

    let clean_path = dir.path().join("clean.bin");
    fs::write(&clean_path, b"pure-canonical-mantle-artifact").expect("write clean");

    let leaky_path = dir.path().join("leaky.bin");
    fs::write(&leaky_path, b"hdr:/home/alice/repo:/tmp/.tmpABC/stage:britton-desktop:end").expect("write leaky");

    // 1. --scan-only clean -> exit 0.
    let scan_clean = run_quorum(&[
        "repro-probe",
        "--scan-only",
        clean_path.to_str().expect("utf8"),
        "--forbidden",
        "britton-desktop",
    ]);
    assert!(scan_clean.status.success(), "stderr={}", String::from_utf8_lossy(&scan_clean.stderr));
    let clean_report: EntropyScanReport = serde_json::from_slice(&scan_clean.stdout).expect("parse clean scan");
    assert!(clean_report.clean);
    assert!(clean_report.findings.is_empty());

    // 2. --scan-only leaky -> exit 2 with exact findings.
    let scan_leaky = run_quorum(&[
        "repro-probe",
        "--scan-only",
        leaky_path.to_str().expect("utf8"),
        "--forbidden",
        "britton-desktop",
    ]);
    assert_eq!(scan_leaky.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let leaky_report: EntropyScanReport = serde_json::from_slice(&scan_leaky.stdout).expect("parse leaky scan");
    assert!(!leaky_report.clean);
    assert_eq!(leaky_report.findings.len(), 3);
    assert_eq!(leaky_report.findings[0].category, EntropyLeakCategory::HomeDirectoryPath);
    assert_eq!(leaky_report.findings[1].category, EntropyLeakCategory::EphemeralTmpPath);
    assert_eq!(leaky_report.findings[2].category, EntropyLeakCategory::ForbiddenCustomPrefix);

    // 3. repro-probe diff mode on identical clean files -> exit 0.
    let probe_clean = run_quorum(&[
        "repro-probe",
        "--left",
        clean_path.to_str().expect("utf8"),
        "--right",
        clean_path.to_str().expect("utf8"),
    ]);
    assert!(probe_clean.status.success());

    // 4. repro-probe diff mode on identical LEAKY files -> exit 2 (entropy leak blocks promotion!).
    let probe_identical_leaky = run_quorum(&[
        "repro-probe",
        "--left",
        leaky_path.to_str().expect("utf8"),
        "--right",
        leaky_path.to_str().expect("utf8"),
    ]);
    assert_eq!(probe_identical_leaky.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let leaky_diff_report: ReproDiffReport =
        serde_json::from_slice(&probe_identical_leaky.stdout).expect("parse leaky diff");
    assert!(leaky_diff_report.identical);
    assert!(!leaky_diff_report.entropy_leaks.is_empty());

    // 5. Conflicting --scan-only + --left -> exit 64.
    let conflict = run_quorum(&[
        "repro-probe",
        "--scan-only",
        clean_path.to_str().expect("utf8"),
        "--left",
        clean_path.to_str().expect("utf8"),
    ]);
    assert_eq!(conflict.status.code(), Some(EXIT_USAGE));
}

#[test]
fn end_to_end_remap_plan_cli_emits_deterministic_longest_prefix_first_json() {
    let out = run_quorum(&[
        "remap-plan",
        "--work-dir",
        "/tmp/tree-alpha/work",
        "--stage-dir",
        "/tmp/tree-alpha/work/.stage-001",
        "--input-root",
        "/home/alice/deps",
        "--input-root",
        "/tmp/extra-inputs",
    ]);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let plan: CanonicalRemapPlan = serde_json::from_slice(&out.stdout).expect("parse remap plan");
    assert_eq!(plan.schema, CANONICAL_REMAP_PLAN_SCHEMA);
    assert!(plan.applicable);
    assert_eq!(plan.rules.len(), 4);
    assert_eq!(plan.rules[0].from_prefix, "/tmp/tree-alpha/work/.stage-001");
    assert_eq!(plan.rules[0].to_prefix, "/build/out");
    assert_eq!(plan.rules[1].from_prefix, "/tmp/tree-alpha/work");
    assert_eq!(plan.rules[1].to_prefix, "/build/work");
    assert_eq!(plan.rules[2].from_prefix, "/tmp/extra-inputs");
    assert_eq!(plan.rules[2].to_prefix, "/build/in/1");
    assert_eq!(plan.rules[3].from_prefix, "/home/alice/deps");
    assert_eq!(plan.rules[3].to_prefix, "/build/in/0");

    // Traversal source path fails closed (non-zero exit).
    let bad = run_quorum(&[
        "remap-plan",
        "--work-dir",
        "/tmp/../escape",
        "--stage-dir",
        "/tmp/stage",
    ]);
    assert!(!bad.status.success(), "traversal source path must be rejected");
}

fn find_executable_in_path(name: &str) -> PathBuf {
    let path_var = std::env::var_os("PATH").expect("PATH environment variable must be set");
    for entry in std::env::split_paths(&path_var) {
        let candidate = entry.join(name);
        if candidate.is_file() {
            return fs::canonicalize(&candidate).unwrap_or(candidate);
        }
    }
    panic!("required executable '{name}' not found in PATH");
}

#[test]
fn end_to_end_perturb_check_real_rustc_and_bwrap_proves_bit_for_bit_repro_and_catches_path_leak() {
    let rustc_path = find_executable_in_path("rustc");
    let bwrap_path = find_executable_in_path("bwrap");
    let rustc_str = rustc_path.to_str().expect("utf8 rustc");
    let bwrap_str = bwrap_path.to_str().expect("utf8 bwrap");

    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("crate-src");
    fs::create_dir_all(&src_dir).expect("create crate-src");
    fs::write(
        src_dir.join("lib.rs"),
        concat!(
            "pub fn source_file() -> &'static str { file!() }\n",
            "pub fn file_and_line() -> (&'static str, u32) { (file!(), line!()) }\n",
            "pub fn mix(x: u64, y: u64) -> u64 { x.wrapping_add(y).wrapping_mul(0x9e37_79b9) }\n",
        ),
    )
    .expect("write lib.rs");
    let src_str = src_dir.to_str().expect("utf8 src_dir");

    // 1. Real rustc + real bwrap + --canonical-remap with file!() & -C debuginfo=2 -> exit 0, verdict =
    //    "reproducible-bit-for-bit", byte-identical BLAKE3, 0 entropy leaks!
    let clean_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libperturb_demo.rlib",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--",
        "--crate-name",
        "perturb_demo",
        "--crate-type",
        "rlib",
        "--emit=link",
        "-C",
        "debuginfo=2",
        "--out-dir",
        "{OUT}",
        "{SRC}/lib.rs",
    ]);
    assert!(
        clean_out.status.success(),
        "perturb-check with bwrap + canonical-remap must succeed: code={:?} stderr={} stdout={}",
        clean_out.status.code(),
        String::from_utf8_lossy(&clean_out.stderr),
        String::from_utf8_lossy(&clean_out.stdout)
    );
    let clean_json: serde_json::Value = serde_json::from_slice(&clean_out.stdout).expect("parse json value");
    assert_eq!(clean_json["schema"], PERTURB_CHECK_REPORT_SCHEMA);
    assert_eq!(clean_json["verdict"], "reproducible-bit-for-bit");

    let clean_report: PerturbCheckReport = serde_json::from_slice(&clean_out.stdout).expect("parse clean report");
    assert_eq!(clean_report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(clean_report.canonical_sandbox_enforced);
    assert!(clean_report.canonical_remap_enabled);
    assert_eq!(clean_report.profile_a.name, "baseline-short-utc");
    assert_eq!(clean_report.profile_b.name, "perturbed-nested-tokyo");
    assert_eq!(clean_report.artifact_a_blake3, clean_report.artifact_b_blake3);
    assert_eq!(clean_report.artifact_a_blake3.len(), 64);
    assert!(clean_report.diff_report.identical);
    assert_eq!(clean_report.diff_report.primary_category, DivergenceCategory::Identical);
    assert!(clean_report.entropy_leaks_a.is_empty(), "expected 0 leaks in A: {:?}", clean_report.entropy_leaks_a);
    assert!(clean_report.entropy_leaks_b.is_empty(), "expected 0 leaks in B: {:?}", clean_report.entropy_leaks_b);

    // 2. Exact same crate run WITHOUT --canonical-remap -> exit 2, verdict =
    //    "non-reproducible-divergence", primary_category = "path-leak"!
    let leaky_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libperturb_demo.rlib",
        "--bwrap",
        bwrap_str,
        "--",
        "--crate-name",
        "perturb_demo",
        "--crate-type",
        "rlib",
        "--emit=link",
        "-C",
        "debuginfo=2",
        "--out-dir",
        "{OUT}",
        "{SRC}/lib.rs",
    ]);
    assert_eq!(
        leaky_out.status.code(),
        Some(EXIT_REPRODUCIBILITY_DIVERGENCE),
        "unremapped build must fail with exit 2: stderr={}",
        String::from_utf8_lossy(&leaky_out.stderr)
    );
    let leaky_json: serde_json::Value = serde_json::from_slice(&leaky_out.stdout).expect("parse leaky json");
    assert_eq!(leaky_json["verdict"], "non-reproducible-divergence");
    assert_eq!(leaky_json["diff_report"]["primary_category"], "path-leak");

    let leaky_report: PerturbCheckReport = serde_json::from_slice(&leaky_out.stdout).expect("parse leaky report");
    assert_eq!(leaky_report.verdict, PerturbCheckVerdict::NonReproducibleDivergence);
    assert!(leaky_report.canonical_sandbox_enforced);
    assert!(!leaky_report.canonical_remap_enabled);
    assert_ne!(leaky_report.artifact_a_blake3, leaky_report.artifact_b_blake3);
    assert!(!leaky_report.diff_report.identical);
    assert_eq!(leaky_report.diff_report.primary_category, DivergenceCategory::PathLeak);
    assert!(!leaky_report.entropy_leaks_a.is_empty());
    assert!(!leaky_report.entropy_leaks_b.is_empty());
}

#[test]
fn end_to_end_perturb_check_catches_epoch_divergence_without_sandbox_and_neutralizes_with_bwrap() {
    let rustc_path = find_executable_in_path("rustc");
    let bwrap_path = find_executable_in_path("bwrap");
    let rustc_str = rustc_path.to_str().expect("utf8 rustc");
    let bwrap_str = bwrap_path.to_str().expect("utf8 bwrap");

    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("epoch-src");
    fs::create_dir_all(&src_dir).expect("create epoch-src");
    fs::write(
        src_dir.join("lib.rs"),
        concat!(
            "pub fn build_epoch() -> &'static str { option_env!(\"SOURCE_DATE_EPOCH\").unwrap_or(\"unset\") }\n",
            "pub fn build_tz() -> &'static str { option_env!(\"TZ\").unwrap_or(\"unset\") }\n",
        ),
    )
    .expect("write lib.rs");
    let src_str = src_dir.to_str().expect("utf8 src_dir");

    // 1. With --no-canonical-sandbox (even with --canonical-remap so paths don't mask the env leak):
    //    Profile A (SOURCE_DATE_EPOCH=1, TZ=UTC) vs Profile B (SOURCE_DATE_EPOCH=1900000000,
    //    TZ=Asia/Tokyo) -> exit 2 (catches epoch/env divergence!).
    let unisolated = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libepoch_demo.rlib",
        "--no-canonical-sandbox",
        "--canonical-remap",
        "--",
        "--crate-name",
        "epoch_demo",
        "--crate-type",
        "rlib",
        "--emit=link",
        "-C",
        "debuginfo=0",
        "--out-dir",
        "{OUT}",
        "{SRC}/lib.rs",
    ]);
    assert_eq!(
        unisolated.status.code(),
        Some(EXIT_REPRODUCIBILITY_DIVERGENCE),
        "unisolated epoch build must exit 2: stderr={}",
        String::from_utf8_lossy(&unisolated.stderr)
    );
    let unisolated_report: PerturbCheckReport =
        serde_json::from_slice(&unisolated.stdout).expect("parse unisolated report");
    assert_eq!(unisolated_report.verdict, PerturbCheckVerdict::NonReproducibleDivergence);
    assert!(!unisolated_report.canonical_sandbox_enforced);
    assert!(unisolated_report.canonical_remap_enabled);
    assert!(!unisolated_report.diff_report.identical);
    assert_ne!(unisolated_report.artifact_a_blake3, unisolated_report.artifact_b_blake3);

    // 2. Same crate with --bwrap <bwrap> --canonical-remap: canonical bwrap sandbox pins
    //    SOURCE_DATE_EPOCH=1, TZ=UTC, LC_ALL=C, LANG=C, hostname=mantle-build -> exit 0!
    let sandboxed = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libepoch_demo.rlib",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--",
        "--crate-name",
        "epoch_demo",
        "--crate-type",
        "rlib",
        "--emit=link",
        "-C",
        "debuginfo=0",
        "--out-dir",
        "{OUT}",
        "{SRC}/lib.rs",
    ]);
    assert!(
        sandboxed.status.success(),
        "bwrap-sandboxed epoch build must exit 0: code={:?} stderr={}",
        sandboxed.status.code(),
        String::from_utf8_lossy(&sandboxed.stderr)
    );
    let sandboxed_report: PerturbCheckReport =
        serde_json::from_slice(&sandboxed.stdout).expect("parse sandboxed report");
    assert_eq!(sandboxed_report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(sandboxed_report.canonical_sandbox_enforced);
    assert!(sandboxed_report.canonical_remap_enabled);
    assert!(sandboxed_report.diff_report.identical);
    assert_eq!(sandboxed_report.artifact_a_blake3, sandboxed_report.artifact_b_blake3);
    assert!(sandboxed_report.entropy_leaks_a.is_empty());
    assert!(sandboxed_report.entropy_leaks_b.is_empty());

    // 3. Symlink inside --source-dir fails closed; invalid CLI args exit 64.
    let target = dir.path().join("outside.rs");
    fs::write(&target, b"pub fn nope() {}\n").expect("write outside.rs");
    create_symlink(&target, &src_dir.join("escape.rs"));
    let sym_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libepoch_demo.rlib",
        "--no-canonical-sandbox",
        "--",
        "--crate-type",
        "rlib",
        "--out-dir",
        "{OUT}",
        "{SRC}/lib.rs",
    ]);
    assert_eq!(sym_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&sym_out.stderr).contains("perturb-source-symlink-rejected"));

    let bad_args = run_quorum(&["perturb-check", "--source-dir", src_str]);
    assert_eq!(bad_args.status.code(), Some(EXIT_USAGE));
}
