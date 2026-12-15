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
use crunch_rust_cache_core::AR_CANONICALIZE_REPORT_SCHEMA;
use crunch_rust_cache_core::ARCHIVE_CANONICALIZE_SCHEMA_V1;
use crunch_rust_cache_core::ArCanonicalizeReport;
use crunch_rust_cache_core::ArchiveCanonicalizeDetail;
use crunch_rust_cache_core::ArchiveCanonicalizeReport;
use crunch_rust_cache_core::ArchiveFormat;
use crunch_rust_cache_core::ELF_CANONICALIZE_SCHEMA_V1;
use crunch_rust_cache_core::ElfCanonicalizeReport;
use crunch_rust_cache_core::GZIP_CANONICALIZE_SCHEMA_V1;
use crunch_rust_cache_core::GzipCanonicalizeReport;
use crunch_rust_cache_core::MACHO_CANONICALIZE_SCHEMA_V1;
use crunch_rust_cache_core::MachOCanonicalizeReport;
use crunch_rust_cache_core::PERTURB_CHECK_REPORT_SCHEMA;
use crunch_rust_cache_core::PerturbCheckReport;
use crunch_rust_cache_core::PerturbCheckVerdict;
use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use crunch_rust_cache_core::TAR_CANONICALIZE_REPORT_SCHEMA;
use crunch_rust_cache_core::TarCanonicalizeReport;
use crunch_rust_cache_core::ZIP_CANONICALIZE_SCHEMA_V1;
use crunch_rust_cache_core::ZipCanonicalizeReport;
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

fn perturb_ar_member_headers(archive: &[u8], mtime: &str, uid: &str, gid: &str, mode: &str) -> Vec<u8> {
    assert!(archive.starts_with(b"!<arch>\n"));
    let mut out = archive.to_vec();
    let mut offset = 8usize;
    while offset < out.len() {
        let header_end = offset + 60;
        assert!(header_end <= out.len());
        assert_eq!(&out[offset + 58..offset + 60], b"`\n");
        let size_str = std::str::from_utf8(&out[offset + 48..offset + 58]).expect("utf8 size").trim();
        let size: usize = size_str.parse().expect("parse size");
        let is_special = {
            let raw_name = std::str::from_utf8(&out[offset..offset + 16]).expect("utf8 name").trim();
            matches!(raw_name, "/" | "//" | "/SYM64/")
        };

        let mtime_field = format!("{mtime:<12}");
        let uid_field = format!("{uid:<6}");
        let gid_field = format!("{gid:<6}");
        out[offset + 16..offset + 28].copy_from_slice(mtime_field.as_bytes());
        out[offset + 28..offset + 34].copy_from_slice(uid_field.as_bytes());
        out[offset + 34..offset + 40].copy_from_slice(gid_field.as_bytes());
        if !is_special {
            let mode_field = format!("{mode:<8}");
            out[offset + 40..offset + 48].copy_from_slice(mode_field.as_bytes());
        }

        offset = header_end + size;
        if size % 2 == 1 && offset < out.len() {
            offset += 1;
        }
    }
    out
}

#[test]
fn end_to_end_canonicalize_ar_normalizes_real_rlib_links_downstream_and_sorts_archives() {
    let rustc_path = find_executable_in_path("rustc");
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Compile a real Rust library (.rlib) containing a GNU ar `/` symbol table, `//`, `lib.rmeta`,
    //    and object code.
    let lib_src = dir.path().join("lib.rs");
    fs::write(
        &lib_src,
        concat!(
            "#[inline(never)]\n",
            "pub fn mix_value(a: u64, b: u64) -> u64 {\n",
            "    a.wrapping_mul(13).wrapping_add(b ^ 0x55)\n",
            "}\n",
        ),
    )
    .expect("write lib.rs");

    let orig_rlib = dir.path().join("libcanon_lib.rlib");
    let lib_compile = Command::new(&rustc_path)
        .args([
            "--crate-name",
            "canon_lib",
            "--crate-type",
            "rlib",
            "--emit=link",
            "-o",
            orig_rlib.to_str().expect("utf8 orig_rlib"),
            lib_src.to_str().expect("utf8 lib_src"),
        ])
        .output()
        .expect("compile libcanon_lib.rlib");
    assert!(lib_compile.status.success(), "rustc lib failed: {}", String::from_utf8_lossy(&lib_compile.stderr));

    // 2. Perturb every member's mtime/uid/gid/mode in a copy -> diff reports exit 2 (timestamp-leak).
    let orig_bytes = fs::read(&orig_rlib).expect("read orig rlib");
    let perturbed_bytes = perturb_ar_member_headers(&orig_bytes, "1777777777", "1000", "100", "100755");
    let perturbed_rlib = dir.path().join("libcanon_lib_perturbed.rlib");
    fs::write(&perturbed_rlib, &perturbed_bytes).expect("write perturbed rlib");

    let diff_before = run_quorum(&[
        "diff",
        "--left",
        orig_rlib.to_str().expect("utf8"),
        "--right",
        perturbed_rlib.to_str().expect("utf8"),
    ]);
    assert_eq!(diff_before.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let before_report: ReproDiffReport = serde_json::from_slice(&diff_before.stdout).expect("parse before diff");
    assert!(!before_report.identical);
    assert_eq!(before_report.primary_category, DivergenceCategory::TimestampLeak);

    // 3. Canonicalize both real .rlib files via `mantle-rust-cache-quorum canonicalize-ar`.
    let orig_canon = dir.path().join("libcanon_lib_orig_canon.rlib");
    let perturbed_canon = dir.path().join("libcanon_lib_perturbed_canon.rlib");

    let canon_a = run_quorum(&[
        "canonicalize-ar",
        "--input",
        orig_rlib.to_str().expect("utf8"),
        "--output",
        orig_canon.to_str().expect("utf8"),
    ]);
    assert!(canon_a.status.success(), "canonicalize orig failed: {}", String::from_utf8_lossy(&canon_a.stderr));
    let report_a: ArCanonicalizeReport = serde_json::from_slice(&canon_a.stdout).expect("parse report_a");
    assert_eq!(report_a.schema, AR_CANONICALIZE_REPORT_SCHEMA);
    assert!(report_a.has_symbol_table);
    assert!(!report_a.members_reordered);
    assert!(report_a.member_count >= 3);

    let canon_b = run_quorum(&[
        "canonicalize-ar",
        "--input",
        perturbed_rlib.to_str().expect("utf8"),
        "--output",
        perturbed_canon.to_str().expect("utf8"),
        "--sort-members",
    ]);
    assert!(
        canon_b.status.success(),
        "canonicalize perturbed failed: {}",
        String::from_utf8_lossy(&canon_b.stderr)
    );
    let report_b: ArCanonicalizeReport = serde_json::from_slice(&canon_b.stdout).expect("parse report_b");
    assert!(report_b.changed);
    assert!(report_b.has_symbol_table);
    assert!(!report_b.members_reordered, "symbol table must block member reordering");
    assert_eq!(report_a.output_blake3, report_b.output_blake3);

    // 4. Diff after canonicalization -> exit 0 (identical)!
    let diff_after = run_quorum(&[
        "diff",
        "--left",
        orig_canon.to_str().expect("utf8"),
        "--right",
        perturbed_canon.to_str().expect("utf8"),
    ]);
    assert!(diff_after.status.success(), "diff after stderr={}", String::from_utf8_lossy(&diff_after.stderr));
    let after_report: ReproDiffReport = serde_json::from_slice(&diff_after.stdout).expect("parse after diff");
    assert!(after_report.identical);
    assert_eq!(after_report.primary_category, DivergenceCategory::Identical);

    // 5. Second canonicalize pass is strictly idempotent (`changed == false`).
    let second_pass = dir.path().join("libcanon_lib_second_pass.rlib");
    let canon_second = run_quorum(&[
        "canonicalize-ar",
        "--input",
        perturbed_canon.to_str().expect("utf8"),
        "--output",
        second_pass.to_str().expect("utf8"),
    ]);
    assert!(canon_second.status.success());
    let report_second: ArCanonicalizeReport = serde_json::from_slice(&canon_second.stdout).expect("parse second");
    assert!(!report_second.changed);
    assert_eq!(report_second.headers_normalized, 0);
    assert_eq!(report_second.input_blake3, report_second.output_blake3);
    assert_eq!(fs::read(&perturbed_canon).expect("read p"), fs::read(&second_pass).expect("read s"));

    // 6. Link and execute a real downstream Rust binary against the canonicalized .rlib!
    let main_src = dir.path().join("main.rs");
    fs::write(&main_src, "fn main() { println!(\"{}\", canon_lib::mix_value(7, 9)); }\n").expect("write main.rs");
    let downstream_bin = dir.path().join("downstream_app");
    let extern_arg = format!("canon_lib={}", perturbed_canon.display());
    let link_out = Command::new(&rustc_path)
        .args([
            "--crate-name",
            "downstream_app",
            "--crate-type",
            "bin",
            "--extern",
            &extern_arg,
            "-o",
            downstream_bin.to_str().expect("utf8 bin"),
            main_src.to_str().expect("utf8 main.rs"),
        ])
        .output()
        .expect("link downstream binary against canonicalized rlib");
    assert!(
        link_out.status.success(),
        "rustc MUST link downstream binary against canonicalized .rlib: {}",
        String::from_utf8_lossy(&link_out.stderr)
    );
    let run_bin = Command::new(&downstream_bin).output().expect("execute downstream binary");
    assert!(run_bin.status.success());
    let expected = 7u64.wrapping_mul(13).wrapping_add(9 ^ 0x55);
    assert_eq!(String::from_utf8_lossy(&run_bin.stdout).trim(), expected.to_string());

    // 7. Symbol-table-free archive with reversed member order -> ReaddirOrderLeak becomes Identical
    //    with --sort-members.
    let unsort_a = dir.path().join("unsort_a.a");
    let unsort_b = dir.path().join("unsort_b.a");
    fs::write(
        &unsort_a,
        synthetic_ar(&[
            ("alpha.o", 100, 1000, 1000, b"aaa"),
            ("beta.o", 200, 1000, 1000, b"bbb"),
        ]),
    )
    .expect("write unsort_a");
    fs::write(&unsort_b, synthetic_ar(&[("beta.o", 300, 0, 0, b"bbb"), ("alpha.o", 400, 0, 0, b"aaa")]))
        .expect("write unsort_b");

    let ord_diff_before = run_quorum(&[
        "diff",
        "--left",
        unsort_a.to_str().expect("utf8"),
        "--right",
        unsort_b.to_str().expect("utf8"),
    ]);
    assert_eq!(ord_diff_before.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let ord_before_report: ReproDiffReport = serde_json::from_slice(&ord_diff_before.stdout).expect("parse ord before");
    assert_eq!(ord_before_report.primary_category, DivergenceCategory::ReaddirOrderLeak);

    let sorted_a = dir.path().join("sorted_a.a");
    let sorted_b = dir.path().join("sorted_b.a");
    assert!(
        run_quorum(&[
            "canonicalize-ar",
            "--input",
            unsort_a.to_str().expect("utf8"),
            "--output",
            sorted_a.to_str().expect("utf8"),
            "--sort-members",
        ])
        .status
        .success()
    );
    let sort_b_out = run_quorum(&[
        "canonicalize-ar",
        "--input",
        unsort_b.to_str().expect("utf8"),
        "--output",
        sorted_b.to_str().expect("utf8"),
        "--sort-members",
    ]);
    assert!(sort_b_out.status.success());
    let sort_b_report: ArCanonicalizeReport = serde_json::from_slice(&sort_b_out.stdout).expect("parse sort_b");
    assert!(sort_b_report.members_reordered);
    assert!(!sort_b_report.has_symbol_table);

    let ord_diff_after = run_quorum(&[
        "diff",
        "--left",
        sorted_a.to_str().expect("utf8"),
        "--right",
        sorted_b.to_str().expect("utf8"),
    ]);
    assert!(ord_diff_after.status.success());
    let ord_after_report: ReproDiffReport = serde_json::from_slice(&ord_diff_after.stdout).expect("parse ord after");
    assert!(ord_after_report.identical);
    assert_eq!(ord_after_report.primary_category, DivergenceCategory::Identical);

    // 8. Fail-closed checks: no-clobber existing output, reject symlinks, reject malformed archive, and
    //    exit 64 on invalid usage.
    let clobber = run_quorum(&[
        "canonicalize-ar",
        "--input",
        orig_rlib.to_str().expect("utf8"),
        "--output",
        orig_canon.to_str().expect("utf8"),
    ]);
    assert_eq!(clobber.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&clobber.stderr).contains("already-exists"));

    let sym_in = dir.path().join("sym_in.rlib");
    create_symlink(&orig_rlib, &sym_in);
    let sym_out_target = dir.path().join("sym_out_target.rlib");
    let sym_in_res = run_quorum(&[
        "canonicalize-ar",
        "--input",
        sym_in.to_str().expect("utf8"),
        "--output",
        sym_out_target.to_str().expect("utf8"),
    ]);
    assert_eq!(sym_in_res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&sym_in_res.stderr).contains("repro-artifact-path-is-symlink"));

    let bad_ar = dir.path().join("malformed.a");
    fs::write(&bad_ar, b"!<arch>\ntruncated").expect("write malformed");
    let bad_out = dir.path().join("malformed_out.a");
    let bad_res = run_quorum(&[
        "canonicalize-ar",
        "--input",
        bad_ar.to_str().expect("utf8"),
        "--output",
        bad_out.to_str().expect("utf8"),
    ]);
    assert_eq!(bad_res.status.code(), Some(1));
    assert!(!bad_out.exists());

    let bad_usage = run_quorum(&["canonicalize-ar", "--input", orig_rlib.to_str().expect("utf8")]);
    assert_eq!(bad_usage.status.code(), Some(EXIT_USAGE));
}

struct SyntheticUstarSpec<'a> {
    name: &'a str,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u64,
    typeflag: u8,
    linkname: &'a str,
    uname: &'a str,
    gname: &'a str,
    payload: &'a [u8],
}

fn synthetic_ustar_entry(spec: SyntheticUstarSpec<'_>) -> Vec<u8> {
    let mut header = [0u8; 512];
    header[0..spec.name.len()].copy_from_slice(spec.name.as_bytes());
    header[100..108].copy_from_slice(format!("{:07o}\0", spec.mode).as_bytes());
    header[108..116].copy_from_slice(format!("{:07o}\0", spec.uid).as_bytes());
    header[116..124].copy_from_slice(format!("{:07o}\0", spec.gid).as_bytes());
    header[124..136].copy_from_slice(format!("{:011o}\0", spec.payload.len()).as_bytes());
    header[136..148].copy_from_slice(format!("{:011o}\0", spec.mtime).as_bytes());
    header[148..156].copy_from_slice(b"        ");
    header[156] = spec.typeflag;
    header[157..157 + spec.linkname.len()].copy_from_slice(spec.linkname.as_bytes());
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[265..265 + spec.uname.len()].copy_from_slice(spec.uname.as_bytes());
    header[297..297 + spec.gname.len()].copy_from_slice(spec.gname.as_bytes());
    header[329..337].copy_from_slice(b"0000001\0");
    header[337..345].copy_from_slice(b"0000002\0");

    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

    let mut out = Vec::with_capacity(512 + spec.payload.len() + 512);
    out.extend_from_slice(&header);
    out.extend_from_slice(spec.payload);
    let rem = spec.payload.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0u8);
    }
    out
}

fn synthetic_ustar_archive(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        out.extend_from_slice(entry);
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

#[test]
fn end_to_end_canonicalize_tar_eliminates_metadata_and_order_entropy_and_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");

    let tar_a_bytes = synthetic_ustar_archive(&[
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "./src/lib.rs",
            mode: 0o600,
            uid: 1000,
            gid: 1000,
            mtime: 1_700_000_100,
            typeflag: b'0',
            linkname: "",
            uname: "alice",
            gname: "users",
            payload: b"pub fn hello() -> u32 { 7 }\n",
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "bin/tool",
            mode: 0o711,
            uid: 1000,
            gid: 1000,
            mtime: 1_700_000_200,
            typeflag: b'0',
            linkname: "",
            uname: "alice",
            gname: "users",
            payload: b"exec-data",
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "bin",
            mode: 0o700,
            uid: 1000,
            gid: 1000,
            mtime: 1_700_000_300,
            typeflag: b'5',
            linkname: "",
            uname: "alice",
            gname: "users",
            payload: &[],
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "bin/latest",
            mode: 0o755,
            uid: 1000,
            gid: 1000,
            mtime: 1_700_000_400,
            typeflag: b'2',
            linkname: "tool",
            uname: "alice",
            gname: "users",
            payload: &[],
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "Cargo.toml",
            mode: 0o640,
            uid: 1000,
            gid: 1000,
            mtime: 1_700_000_500,
            typeflag: b'0',
            linkname: "",
            uname: "alice",
            gname: "users",
            payload: b"[package]\n",
        }),
    ]);

    let tar_b_bytes = synthetic_ustar_archive(&[
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "Cargo.toml",
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 1_900_000_999,
            typeflag: b'0',
            linkname: "",
            uname: "root",
            gname: "wheel",
            payload: b"[package]\n",
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "bin/",
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 1_900_000_888,
            typeflag: b'5',
            linkname: "",
            uname: "root",
            gname: "wheel",
            payload: &[],
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "bin/latest",
            mode: 0o777,
            uid: 0,
            gid: 0,
            mtime: 1_900_000_777,
            typeflag: b'2',
            linkname: "tool",
            uname: "root",
            gname: "wheel",
            payload: &[],
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "bin/tool",
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 1_900_000_666,
            typeflag: b'0',
            linkname: "",
            uname: "root",
            gname: "wheel",
            payload: b"exec-data",
        }),
        synthetic_ustar_entry(SyntheticUstarSpec {
            name: "src/lib.rs",
            mode: 0o644,
            uid: 501,
            gid: 20,
            mtime: 1_900_000_555,
            typeflag: b'0',
            linkname: "",
            uname: "bob",
            gname: "staff",
            payload: b"pub fn hello() -> u32 { 7 }\n",
        }),
    ]);

    let tar_a = dir.path().join("bundle_a.tar");
    let tar_b = dir.path().join("bundle_b.tar");
    fs::write(&tar_a, &tar_a_bytes).expect("write tar_a");
    fs::write(&tar_b, &tar_b_bytes).expect("write tar_b");

    // 1. Before canonicalization: diff exits 2 (divergent).
    let diff_before = run_quorum(&[
        "diff",
        "--left",
        tar_a.to_str().expect("utf8"),
        "--right",
        tar_b.to_str().expect("utf8"),
    ]);
    assert_eq!(diff_before.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let before_report: ReproDiffReport = serde_json::from_slice(&diff_before.stdout).expect("parse before diff");
    assert!(!before_report.identical);

    // 2. Canonicalize both USTAR archives.
    let canon_a = dir.path().join("bundle_a_canon.tar");
    let canon_b = dir.path().join("bundle_b_canon.tar");
    let out_a = run_quorum(&[
        "canonicalize-tar",
        "--input",
        tar_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert!(out_a.status.success(), "canonicalize-tar a failed: {}", String::from_utf8_lossy(&out_a.stderr));
    let report_a: TarCanonicalizeReport = serde_json::from_slice(&out_a.stdout).expect("parse report_a");
    assert_eq!(report_a.schema, TAR_CANONICALIZE_REPORT_SCHEMA);
    assert!(report_a.changed);
    assert_eq!(report_a.entry_count, 5);
    assert_eq!(report_a.headers_normalized, 5);
    assert!(report_a.entries_reordered);

    let out_b = run_quorum(&[
        "canonicalize-tar",
        "--input",
        tar_b.to_str().expect("utf8"),
        "--output",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(out_b.status.success(), "canonicalize-tar b failed: {}", String::from_utf8_lossy(&out_b.stderr));
    let report_b: TarCanonicalizeReport = serde_json::from_slice(&out_b.stdout).expect("parse report_b");
    assert!(report_b.changed);
    assert_eq!(report_b.entry_count, 5);
    assert_eq!(report_a.output_blake3, report_b.output_blake3);

    // 3. Diff after canonicalization -> exit 0 (identical)!
    let diff_after = run_quorum(&[
        "diff",
        "--left",
        canon_a.to_str().expect("utf8"),
        "--right",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(diff_after.status.success(), "diff after stderr={}", String::from_utf8_lossy(&diff_after.stderr));
    let after_report: ReproDiffReport = serde_json::from_slice(&diff_after.stdout).expect("parse after diff");
    assert!(after_report.identical);
    assert_eq!(after_report.primary_category, DivergenceCategory::Identical);

    // 4. Second pass is strictly idempotent (`changed == false`).
    let second_pass = dir.path().join("bundle_a_second.tar");
    let out_second = run_quorum(&[
        "canonicalize-tar",
        "--input",
        canon_a.to_str().expect("utf8"),
        "--output",
        second_pass.to_str().expect("utf8"),
    ]);
    assert!(out_second.status.success());
    let report_second: TarCanonicalizeReport = serde_json::from_slice(&out_second.stdout).expect("parse second");
    assert!(!report_second.changed);
    assert_eq!(report_second.headers_normalized, 0);
    assert!(!report_second.entries_reordered);
    assert_eq!(report_second.input_blake3, report_second.output_blake3);

    // 5. Fail-closed checks: no-clobber, symlink input, symlink output, traversal tar, bad usage.
    let clobber = run_quorum(&[
        "canonicalize-tar",
        "--input",
        tar_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert_eq!(clobber.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&clobber.stderr).contains("already-exists"));

    let sym_in = dir.path().join("sym_in.tar");
    create_symlink(&tar_a, &sym_in);
    let sym_out = dir.path().join("sym_out.tar");
    let sym_in_res = run_quorum(&[
        "canonicalize-tar",
        "--input",
        sym_in.to_str().expect("utf8"),
        "--output",
        sym_out.to_str().expect("utf8"),
    ]);
    assert_eq!(sym_in_res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&sym_in_res.stderr).contains("repro-artifact-path-is-symlink"));

    let bad_tar = dir.path().join("traversal.tar");
    fs::write(
        &bad_tar,
        synthetic_ustar_archive(&[synthetic_ustar_entry(SyntheticUstarSpec {
            name: "../escape.txt",
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 0,
            typeflag: b'0',
            linkname: "",
            uname: "",
            gname: "",
            payload: b"bad",
        })]),
    )
    .expect("write bad tar");
    let bad_out = dir.path().join("traversal_out.tar");
    let bad_res = run_quorum(&[
        "canonicalize-tar",
        "--input",
        bad_tar.to_str().expect("utf8"),
        "--output",
        bad_out.to_str().expect("utf8"),
    ]);
    assert_eq!(bad_res.status.code(), Some(1));
    assert!(!bad_out.exists());

    let bad_usage = run_quorum(&["canonicalize-tar", "--input", tar_a.to_str().expect("utf8")]);
    assert_eq!(bad_usage.status.code(), Some(EXIT_USAGE));
}

#[test]
fn end_to_end_perturb_check_with_canonicalize_ar_on_real_rustc_build() {
    let rustc_path = find_executable_in_path("rustc");
    let bwrap_path = find_executable_in_path("bwrap");
    let rustc_str = rustc_path.to_str().expect("utf8 rustc");
    let bwrap_str = bwrap_path.to_str().expect("utf8 bwrap");

    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("ar-perturb-src");
    fs::create_dir_all(&src_dir).expect("create src_dir");
    fs::write(
        src_dir.join("lib.rs"),
        concat!(
            "pub fn tag() -> &'static str { file!() }\n",
            "pub fn fold(a: u64, b: u64) -> u64 { a.wrapping_mul(31).wrapping_add(b) }\n",
        ),
    )
    .expect("write lib.rs");
    let src_str = src_dir.to_str().expect("utf8 src_dir");

    // 1. Real rustc rlib + bwrap + --canonical-remap + --canonicalize-ar -> exit 0 with
    //    `canonicalize_ar_enabled: true`.
    let out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libar_perturb.rlib",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-ar",
        "--",
        "--crate-name",
        "ar_perturb",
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
        out.status.success(),
        "perturb-check --canonicalize-ar failed: code={:?} stderr={} stdout={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let json_val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse json value");
    assert_eq!(json_val["canonicalize_ar_enabled"], true);

    let report: PerturbCheckReport = serde_json::from_slice(&out.stdout).expect("parse report");
    assert_eq!(report.schema, PERTURB_CHECK_REPORT_SCHEMA);
    assert_eq!(report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(report.canonical_sandbox_enforced);
    assert!(report.canonical_remap_enabled);
    assert!(report.canonicalize_ar_enabled);
    assert!(report.diff_report.identical);
    assert_eq!(report.artifact_a_blake3, report.artifact_b_blake3);
    assert!(report.entropy_leaks_a.is_empty());
    assert!(report.entropy_leaks_b.is_empty());

    // 2. --canonicalize-ar fails closed (exit 1) if the produced artifact is NOT a GNU ar archive (e.g.
    //    a raw ELF object emitted via `--emit=obj`).
    let non_ar = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "not_an_archive.o",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-ar",
        "--",
        "--crate-name",
        "not_an_archive",
        "--crate-type",
        "rlib",
        "--emit=obj",
        "-o",
        "{OUT}/not_an_archive.o",
        "{SRC}/lib.rs",
    ]);
    assert_eq!(
        non_ar.status.code(),
        Some(1),
        "expected exit 1 for non-ar artifact: stderr={}",
        String::from_utf8_lossy(&non_ar.stderr)
    );
    assert!(
        String::from_utf8_lossy(&non_ar.stderr).contains("ar-canonicalize-invalid-magic"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&non_ar.stderr)
    );
}

fn test_ieee_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

struct SyntheticZipSpec<'a> {
    name: &'a str,
    flags: u16,
    dos_time: u16,
    dos_date: u16,
    local_extra: &'a [u8],
    cd_extra: &'a [u8],
    comment: &'a [u8],
    external_attrs: u32,
    payload: &'a [u8],
}

fn synthetic_zip_archive(entries: &[SyntheticZipSpec<'_>], archive_comment: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offsets = Vec::with_capacity(entries.len());

    for spec in entries {
        offsets.push(out.len() as u32);
        let crc = test_ieee_crc32(spec.payload);
        let size = spec.payload.len() as u32;
        let dd = (spec.flags & 0x0008) != 0;

        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&spec.flags.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // STORED
        out.extend_from_slice(&spec.dos_time.to_le_bytes());
        out.extend_from_slice(&spec.dos_date.to_le_bytes());
        out.extend_from_slice(&(if dd { 0 } else { crc }).to_le_bytes());
        out.extend_from_slice(&(if dd { 0 } else { size }).to_le_bytes());
        out.extend_from_slice(&(if dd { 0 } else { size }).to_le_bytes());
        out.extend_from_slice(&(spec.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(spec.local_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(spec.name.as_bytes());
        out.extend_from_slice(spec.local_extra);
        out.extend_from_slice(spec.payload);
        if dd {
            out.extend_from_slice(&0x0807_4b50_u32.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
        }
    }

    let cd_offset = out.len() as u32;
    for (spec, &local_offset) in entries.iter().zip(offsets.iter()) {
        let crc = test_ieee_crc32(spec.payload);
        let size = spec.payload.len() as u32;
        out.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 30).to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&spec.flags.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&spec.dos_time.to_le_bytes());
        out.extend_from_slice(&spec.dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(spec.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(spec.cd_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(&(spec.comment.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&spec.external_attrs.to_le_bytes());
        out.extend_from_slice(&local_offset.to_le_bytes());
        out.extend_from_slice(spec.name.as_bytes());
        out.extend_from_slice(spec.cd_extra);
        out.extend_from_slice(spec.comment);
    }
    let cd_size = (out.len() as u32).saturating_sub(cd_offset);

    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&(archive_comment.len() as u16).to_le_bytes());
    out.extend_from_slice(archive_comment);
    out
}

#[test]
fn end_to_end_canonicalize_zip_eliminates_metadata_extra_fields_and_order_entropy_and_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");

    let ext_ts = [0x55, 0x54, 0x05, 0x00, 0x01, 0xaa, 0xbb, 0xcc, 0x65];
    let ext_uid = [
        0x75, 0x78, 0x0b, 0x00, 0x01, 0x04, 0xe8, 0x03, 0x00, 0x00, 0x04, 0xe8, 0x03, 0x00, 0x00,
    ];

    let zip_a_bytes = synthetic_zip_archive(
        &[
            SyntheticZipSpec {
                name: "pkg/main.rs",
                flags: 0x0008,
                dos_time: 0x1111,
                dos_date: 0x5521,
                local_extra: &ext_ts,
                cd_extra: &ext_uid,
                comment: b"builder-a comment",
                external_attrs: 0o10_0600_u32 << 16,
                payload: b"fn main() {}\n",
            },
            SyntheticZipSpec {
                name: "bin/tool",
                flags: 0,
                dos_time: 0x2222,
                dos_date: 0x5621,
                local_extra: &ext_uid,
                cd_extra: &[],
                comment: b"",
                external_attrs: 0o10_0711_u32 << 16,
                payload: b"exec-payload",
            },
            SyntheticZipSpec {
                name: "bin",
                flags: 0,
                dos_time: 0x3333,
                dos_date: 0x5721,
                local_extra: &[],
                cd_extra: &ext_ts,
                comment: b"",
                external_attrs: 0o04_0700_u32 << 16,
                payload: &[],
            },
        ],
        b"zip-a archive comment",
    );

    let zip_b_bytes = synthetic_zip_archive(
        &[
            SyntheticZipSpec {
                name: "bin/",
                flags: 0,
                dos_time: 0x4444,
                dos_date: 0x5821,
                local_extra: &[],
                cd_extra: &[],
                comment: b"",
                external_attrs: 0o04_0755_u32 << 16,
                payload: &[],
            },
            SyntheticZipSpec {
                name: "bin/tool",
                flags: 0,
                dos_time: 0x5555,
                dos_date: 0x5921,
                local_extra: &[],
                cd_extra: &[],
                comment: b"",
                external_attrs: 0o10_0755_u32 << 16,
                payload: b"exec-payload",
            },
            SyntheticZipSpec {
                name: "pkg/main.rs",
                flags: 0,
                dos_time: 0x6666,
                dos_date: 0x5a21,
                local_extra: &[],
                cd_extra: &[],
                comment: b"",
                external_attrs: 0o10_0644_u32 << 16,
                payload: b"fn main() {}\n",
            },
        ],
        b"",
    );

    let zip_a = dir.path().join("wheel_a.zip");
    let zip_b = dir.path().join("wheel_b.zip");
    fs::write(&zip_a, &zip_a_bytes).expect("write zip_a");
    fs::write(&zip_b, &zip_b_bytes).expect("write zip_b");

    // 1. Before canonicalization: diff exits 2 (divergent).
    let diff_before = run_quorum(&[
        "diff",
        "--left",
        zip_a.to_str().expect("utf8"),
        "--right",
        zip_b.to_str().expect("utf8"),
    ]);
    assert_eq!(diff_before.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));

    // 2. Canonicalize both ZIPs.
    let canon_a = dir.path().join("wheel_a_canon.zip");
    let canon_b = dir.path().join("wheel_b_canon.zip");
    let out_a = run_quorum(&[
        "canonicalize-zip",
        "--input",
        zip_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert!(out_a.status.success(), "canonicalize-zip a failed: {}", String::from_utf8_lossy(&out_a.stderr));
    let report_a: ZipCanonicalizeReport = serde_json::from_slice(&out_a.stdout).expect("parse report_a");
    assert_eq!(report_a.schema, ZIP_CANONICALIZE_SCHEMA_V1);
    assert!(report_a.changed);
    assert_eq!(report_a.entry_count, 3);
    assert_eq!(report_a.headers_normalized, 3);
    assert_eq!(report_a.extra_fields_stripped, 4);
    assert!(report_a.entries_reordered);

    let out_b = run_quorum(&[
        "canonicalize-zip",
        "--input",
        zip_b.to_str().expect("utf8"),
        "--output",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(out_b.status.success(), "canonicalize-zip b failed: {}", String::from_utf8_lossy(&out_b.stderr));
    let report_b: ZipCanonicalizeReport = serde_json::from_slice(&out_b.stdout).expect("parse report_b");
    assert!(report_b.changed);
    assert_eq!(report_b.entry_count, 3);
    assert_eq!(report_a.output_blake3, report_b.output_blake3);

    // 3. Diff after canonicalization -> exit 0 (identical)!
    let diff_after = run_quorum(&[
        "diff",
        "--left",
        canon_a.to_str().expect("utf8"),
        "--right",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(diff_after.status.success(), "diff after stderr={}", String::from_utf8_lossy(&diff_after.stderr));
    let after_report: ReproDiffReport = serde_json::from_slice(&diff_after.stdout).expect("parse after diff");
    assert!(after_report.identical);
    assert_eq!(after_report.primary_category, DivergenceCategory::Identical);

    // 4. Second pass is strictly idempotent (`changed == false`).
    let second_pass = dir.path().join("wheel_a_second.zip");
    let out_second = run_quorum(&[
        "canonicalize-zip",
        "--input",
        canon_a.to_str().expect("utf8"),
        "--output",
        second_pass.to_str().expect("utf8"),
    ]);
    assert!(out_second.status.success());
    let report_second: ZipCanonicalizeReport = serde_json::from_slice(&out_second.stdout).expect("parse second");
    assert!(!report_second.changed);
    assert_eq!(report_second.headers_normalized, 0);
    assert_eq!(report_second.extra_fields_stripped, 0);
    assert!(!report_second.entries_reordered);
    assert_eq!(report_second.input_blake3, report_second.output_blake3);

    // 5. Fail-closed checks: no-clobber, symlink input, traversal, encrypted, Zip64, corrupt, usage.
    let clobber = run_quorum(&[
        "canonicalize-zip",
        "--input",
        zip_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert_eq!(clobber.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&clobber.stderr).contains("already-exists"));

    let sym_in = dir.path().join("sym_in.zip");
    create_symlink(&zip_a, &sym_in);
    let sym_out = dir.path().join("sym_out.zip");
    let sym_res = run_quorum(&[
        "canonicalize-zip",
        "--input",
        sym_in.to_str().expect("utf8"),
        "--output",
        sym_out.to_str().expect("utf8"),
    ]);
    assert_eq!(sym_res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&sym_res.stderr).contains("repro-artifact-path-is-symlink"));

    let traversal_zip = dir.path().join("traversal.zip");
    fs::write(
        &traversal_zip,
        synthetic_zip_archive(
            &[SyntheticZipSpec {
                name: "../escape.txt",
                flags: 0,
                dos_time: 0,
                dos_date: 0x0021,
                local_extra: &[],
                cd_extra: &[],
                comment: b"",
                external_attrs: 0o10_0644_u32 << 16,
                payload: b"bad",
            }],
            b"",
        ),
    )
    .expect("write traversal zip");
    let traversal_out = dir.path().join("traversal_out.zip");
    let trav_res = run_quorum(&[
        "canonicalize-zip",
        "--input",
        traversal_zip.to_str().expect("utf8"),
        "--output",
        traversal_out.to_str().expect("utf8"),
    ]);
    assert_eq!(trav_res.status.code(), Some(1));
    assert!(!traversal_out.exists());

    let encrypted_zip = dir.path().join("encrypted.zip");
    fs::write(
        &encrypted_zip,
        synthetic_zip_archive(
            &[SyntheticZipSpec {
                name: "secret.txt",
                flags: 0x0001,
                dos_time: 0,
                dos_date: 0x0021,
                local_extra: &[],
                cd_extra: &[],
                comment: b"",
                external_attrs: 0o10_0644_u32 << 16,
                payload: b"enc",
            }],
            b"",
        ),
    )
    .expect("write encrypted zip");
    let encrypted_out = dir.path().join("encrypted_out.zip");
    let enc_res = run_quorum(&[
        "canonicalize-zip",
        "--input",
        encrypted_zip.to_str().expect("utf8"),
        "--output",
        encrypted_out.to_str().expect("utf8"),
    ]);
    assert_eq!(enc_res.status.code(), Some(1));
    assert!(!encrypted_out.exists());

    let corrupt_zip = dir.path().join("corrupt.zip");
    fs::write(&corrupt_zip, b"PK\x03\x04truncated").expect("write corrupt zip");
    let corrupt_out = dir.path().join("corrupt_out.zip");
    let corrupt_res = run_quorum(&[
        "canonicalize-zip",
        "--input",
        corrupt_zip.to_str().expect("utf8"),
        "--output",
        corrupt_out.to_str().expect("utf8"),
    ]);
    assert_eq!(corrupt_res.status.code(), Some(1));
    assert!(!corrupt_out.exists());

    let bad_usage = run_quorum(&["canonicalize-zip", "--input", zip_a.to_str().expect("utf8")]);
    assert_eq!(bad_usage.status.code(), Some(EXIT_USAGE));
}

fn find_optional_executable_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[test]
fn end_to_end_canonicalize_gz_eliminates_header_entropy_and_preserves_gzip_compatibility() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Valid RFC-1951 DEFLATE stream for b"mantle deterministic gzip\n"
    let plain = b"hello world\n";
    let deflate_body: &[u8] = &[
        0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0xe1, 0x02, 0x00,
    ];
    let crc = test_ieee_crc32(plain);
    let isize_u32 = plain.len() as u32;

    let build_gz = |mtime: u32, xfl: u8, os: u8, fname: &[u8], comment: &[u8], with_fhcrc: bool| -> Vec<u8> {
        let mut flg = 0x08u8 | 0x10u8;
        if with_fhcrc {
            flg |= 0x02;
        }
        let mut out = vec![0x1f, 0x8b, 0x08, flg];
        out.extend_from_slice(&mtime.to_le_bytes());
        out.push(xfl);
        out.push(os);
        out.extend_from_slice(fname);
        out.push(0);
        out.extend_from_slice(comment);
        out.push(0);
        if with_fhcrc {
            let crc16 = (test_ieee_crc32(&out) & 0xFFFF) as u16;
            out.extend_from_slice(&crc16.to_le_bytes());
        }
        out.extend_from_slice(deflate_body);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&isize_u32.to_le_bytes());
        out
    };

    let gz_a = dir.path().join("artifact_a.gz");
    let gz_b = dir.path().join("artifact_b.gz");
    fs::write(&gz_a, build_gz(1_700_000_100, 2, 0, b"first.txt", b"host-a", true)).expect("write gz_a");
    fs::write(&gz_b, build_gz(1_850_000_999, 4, 7, b"second.txt", b"host-b", false)).expect("write gz_b");

    // 1. Before canonicalization: diff exits 2.
    let diff_before = run_quorum(&[
        "diff",
        "--left",
        gz_a.to_str().expect("utf8"),
        "--right",
        gz_b.to_str().expect("utf8"),
    ]);
    assert_eq!(diff_before.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));

    // 2. Canonicalize both streams.
    let canon_a = dir.path().join("artifact_a_canon.gz");
    let canon_b = dir.path().join("artifact_b_canon.gz");
    let out_a = run_quorum(&[
        "canonicalize-gz",
        "--input",
        gz_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert!(out_a.status.success(), "canonicalize-gz a failed: {}", String::from_utf8_lossy(&out_a.stderr));
    let report_a: GzipCanonicalizeReport = serde_json::from_slice(&out_a.stdout).expect("parse gz report_a");
    assert_eq!(report_a.schema, GZIP_CANONICALIZE_SCHEMA_V1);
    assert!(report_a.changed);
    assert!(report_a.mtime_cleared);
    assert!(report_a.xfl_normalized);
    assert!(report_a.os_normalized);
    assert!(report_a.fname_stripped);
    assert!(report_a.fcomment_stripped);
    assert!(report_a.fhcrc_stripped);

    let out_b = run_quorum(&[
        "canonicalize-gz",
        "--input",
        gz_b.to_str().expect("utf8"),
        "--output",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(out_b.status.success(), "canonicalize-gz b failed: {}", String::from_utf8_lossy(&out_b.stderr));
    let report_b: GzipCanonicalizeReport = serde_json::from_slice(&out_b.stdout).expect("parse gz report_b");
    assert!(report_b.changed);
    assert_eq!(report_a.output_blake3, report_b.output_blake3);

    // 3. Diff after canonicalization -> exit 0 (identical)!
    let diff_after = run_quorum(&[
        "diff",
        "--left",
        canon_a.to_str().expect("utf8"),
        "--right",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(diff_after.status.success());

    // 4. Second pass is strictly idempotent.
    let second_pass = dir.path().join("artifact_a_second.gz");
    let out_second = run_quorum(&[
        "canonicalize-gz",
        "--input",
        canon_a.to_str().expect("utf8"),
        "--output",
        second_pass.to_str().expect("utf8"),
    ]);
    assert!(out_second.status.success());
    let report_second: GzipCanonicalizeReport = serde_json::from_slice(&out_second.stdout).expect("parse second");
    assert!(!report_second.changed);
    assert!(!report_second.mtime_cleared);
    assert!(!report_second.xfl_normalized);
    assert!(!report_second.os_normalized);
    assert!(!report_second.extra_stripped);
    assert!(!report_second.fname_stripped);
    assert!(!report_second.fcomment_stripped);
    assert!(!report_second.fhcrc_stripped);
    assert_eq!(report_second.input_blake3, report_second.output_blake3);

    // 5. If real `gzip` is on PATH, verify real-world round-trip & `gzip -t` / `gzip -dc`.
    if let Some(gzip_bin) = find_optional_executable_in_path("gzip") {
        let test_out = Command::new(&gzip_bin)
            .args(["-dc", canon_a.to_str().expect("utf8")])
            .output()
            .expect("run gzip -dc on synthetic canon");
        assert!(
            test_out.status.success(),
            "gzip -dc failed on canonicalized synthetic stream: {}",
            String::from_utf8_lossy(&test_out.stderr)
        );
        assert_eq!(test_out.stdout.as_slice(), plain);

        let payload = b"mantle reproducible archive suite payload line 1\nmantle line 2\n";
        let raw_1 = dir.path().join("alpha_name.txt");
        let raw_2 = dir.path().join("beta_different_name.txt");
        fs::write(&raw_1, payload).expect("write raw_1");
        fs::write(&raw_2, payload).expect("write raw_2");

        assert!(
            Command::new(&gzip_bin)
                .args(["-k", raw_1.to_str().expect("utf8")])
                .status()
                .expect("gzip 1")
                .success()
        );
        assert!(
            Command::new(&gzip_bin)
                .args(["-k", raw_2.to_str().expect("utf8")])
                .status()
                .expect("gzip 2")
                .success()
        );

        let raw_gz_1 = dir.path().join("alpha_name.txt.gz");
        let raw_gz_2 = dir.path().join("beta_different_name.txt.gz");
        assert_ne!(fs::read(&raw_gz_1).expect("read 1"), fs::read(&raw_gz_2).expect("read 2"));

        let real_canon_1 = dir.path().join("real_canon_1.gz");
        let real_canon_2 = dir.path().join("real_canon_2.gz");
        assert!(
            run_quorum(&[
                "canonicalize-gz",
                "--input",
                raw_gz_1.to_str().expect("utf8"),
                "--output",
                real_canon_1.to_str().expect("utf8"),
            ])
            .status
            .success()
        );
        assert!(
            run_quorum(&[
                "canonicalize-gz",
                "--input",
                raw_gz_2.to_str().expect("utf8"),
                "--output",
                real_canon_2.to_str().expect("utf8"),
            ])
            .status
            .success()
        );
        assert_eq!(
            fs::read(&real_canon_1).expect("read real_canon_1"),
            fs::read(&real_canon_2).expect("read real_canon_2")
        );

        let gzip_t = Command::new(&gzip_bin)
            .args(["-t", real_canon_1.to_str().expect("utf8")])
            .output()
            .expect("gzip -t");
        assert!(gzip_t.status.success(), "gzip -t failed: {}", String::from_utf8_lossy(&gzip_t.stderr));

        let gzip_dc = Command::new(&gzip_bin)
            .args(["-dc", real_canon_1.to_str().expect("utf8")])
            .output()
            .expect("gzip -dc");
        assert!(gzip_dc.status.success());
        assert_eq!(gzip_dc.stdout.as_slice(), payload);
    }

    // 6. Fail-closed checks: no-clobber, corrupt magic, bad FHCRC, reserved flags, usage.
    let clobber = run_quorum(&[
        "canonicalize-gz",
        "--input",
        gz_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert_eq!(clobber.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&clobber.stderr).contains("already-exists"));

    let bad_gz = dir.path().join("bad_magic.gz");
    fs::write(&bad_gz, b"NOT_A_GZIP_STREAM_AT_ALL_0000").expect("write bad_gz");
    let bad_out = dir.path().join("bad_magic_out.gz");
    let bad_res = run_quorum(&[
        "canonicalize-gz",
        "--input",
        bad_gz.to_str().expect("utf8"),
        "--output",
        bad_out.to_str().expect("utf8"),
    ]);
    assert_eq!(bad_res.status.code(), Some(1));
    assert!(!bad_out.exists());

    let mut bad_fhcrc_bytes = build_gz(123, 0, 3, b"a", b"b", true);
    bad_fhcrc_bytes[14] ^= 0xFF;
    let bad_fhcrc = dir.path().join("bad_fhcrc.gz");
    fs::write(&bad_fhcrc, &bad_fhcrc_bytes).expect("write bad_fhcrc");
    let bad_fhcrc_out = dir.path().join("bad_fhcrc_out.gz");
    let fhcrc_res = run_quorum(&[
        "canonicalize-gz",
        "--input",
        bad_fhcrc.to_str().expect("utf8"),
        "--output",
        bad_fhcrc_out.to_str().expect("utf8"),
    ]);
    assert_eq!(fhcrc_res.status.code(), Some(1));
    assert!(!bad_fhcrc_out.exists());

    let bad_usage = run_quorum(&["canonicalize-gz", "--input", gz_a.to_str().expect("utf8")]);
    assert_eq!(bad_usage.status.code(), Some(EXIT_USAGE));
}

#[test]
fn end_to_end_canonicalize_auto_normalizes_all_four_archive_formats_and_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. GNU ar pair (different mtime/uid/gid and member order).
    let ar_a_path = dir.path().join("auto_a.a");
    let ar_b_path = dir.path().join("auto_b.a");
    fs::write(
        &ar_a_path,
        synthetic_ar(&[
            ("beta.o", 1_700_000_001, 1000, 1000, b"beta-payload"),
            ("alpha.o", 1_700_000_002, 1000, 1000, b"alpha-payload"),
        ]),
    )
    .expect("write ar_a");
    fs::write(
        &ar_b_path,
        synthetic_ar(&[
            ("alpha.o", 1_850_000_001, 0, 0, b"alpha-payload"),
            ("beta.o", 1_850_000_002, 0, 0, b"beta-payload"),
        ]),
    )
    .expect("write ar_b");

    let ar_canon_a = dir.path().join("auto_a_canon.a");
    let ar_canon_b = dir.path().join("auto_b_canon.a");
    let ar_out_a = run_quorum(&[
        "canonicalize-auto",
        "--input",
        ar_a_path.to_str().expect("utf8"),
        "--output",
        ar_canon_a.to_str().expect("utf8"),
    ]);
    assert!(ar_out_a.status.success(), "auto ar a stderr={}", String::from_utf8_lossy(&ar_out_a.stderr));
    let ar_rep_a: ArchiveCanonicalizeReport = serde_json::from_slice(&ar_out_a.stdout).expect("parse auto ar a");
    assert_eq!(ar_rep_a.schema, ARCHIVE_CANONICALIZE_SCHEMA_V1);
    assert_eq!(ar_rep_a.format, ArchiveFormat::Ar);
    assert!(ar_rep_a.changed);
    assert!(matches!(ar_rep_a.detail, ArchiveCanonicalizeDetail::Ar(_)));

    let ar_out_b = run_quorum(&[
        "canonicalize-auto",
        "--input",
        ar_b_path.to_str().expect("utf8"),
        "--output",
        ar_canon_b.to_str().expect("utf8"),
    ]);
    assert!(ar_out_b.status.success(), "auto ar b stderr={}", String::from_utf8_lossy(&ar_out_b.stderr));
    let ar_rep_b: ArchiveCanonicalizeReport = serde_json::from_slice(&ar_out_b.stdout).expect("parse auto ar b");
    assert_eq!(ar_rep_a.output_blake3, ar_rep_b.output_blake3);
    assert_eq!(fs::read(&ar_canon_a).expect("read ar a"), fs::read(&ar_canon_b).expect("read ar b"));

    // 2. USTAR tar pair.
    let tar_a_path = dir.path().join("auto_a.tar");
    let tar_b_path = dir.path().join("auto_b.tar");
    fs::write(
        &tar_a_path,
        synthetic_ustar_archive(&[
            synthetic_ustar_entry(SyntheticUstarSpec {
                name: "b.txt",
                mode: 0o600,
                uid: 1000,
                gid: 1000,
                mtime: 1_700_000_001,
                typeflag: b'0',
                linkname: "",
                uname: "alice",
                gname: "staff",
                payload: b"bbb",
            }),
            synthetic_ustar_entry(SyntheticUstarSpec {
                name: "a.txt",
                mode: 0o640,
                uid: 1000,
                gid: 1000,
                mtime: 1_700_000_002,
                typeflag: b'0',
                linkname: "",
                uname: "alice",
                gname: "staff",
                payload: b"aaa",
            }),
        ]),
    )
    .expect("write tar_a");
    fs::write(
        &tar_b_path,
        synthetic_ustar_archive(&[
            synthetic_ustar_entry(SyntheticUstarSpec {
                name: "a.txt",
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 1_900_000_001,
                typeflag: b'0',
                linkname: "",
                uname: "root",
                gname: "root",
                payload: b"aaa",
            }),
            synthetic_ustar_entry(SyntheticUstarSpec {
                name: "b.txt",
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 1_900_000_002,
                typeflag: b'0',
                linkname: "",
                uname: "root",
                gname: "root",
                payload: b"bbb",
            }),
        ]),
    )
    .expect("write tar_b");

    let tar_canon_a = dir.path().join("auto_a_canon.tar");
    let tar_canon_b = dir.path().join("auto_b_canon.tar");
    let tar_out_a = run_quorum(&[
        "canonicalize-auto",
        "--input",
        tar_a_path.to_str().expect("utf8"),
        "--output",
        tar_canon_a.to_str().expect("utf8"),
    ]);
    assert!(tar_out_a.status.success(), "auto tar a stderr={}", String::from_utf8_lossy(&tar_out_a.stderr));
    let tar_rep_a: ArchiveCanonicalizeReport = serde_json::from_slice(&tar_out_a.stdout).expect("parse auto tar a");
    assert_eq!(tar_rep_a.format, ArchiveFormat::UstarTar);
    assert!(tar_rep_a.changed);
    assert!(matches!(tar_rep_a.detail, ArchiveCanonicalizeDetail::UstarTar(_)));

    let tar_out_b = run_quorum(&[
        "canonicalize-auto",
        "--input",
        tar_b_path.to_str().expect("utf8"),
        "--output",
        tar_canon_b.to_str().expect("utf8"),
    ]);
    assert!(tar_out_b.status.success());
    let tar_rep_b: ArchiveCanonicalizeReport = serde_json::from_slice(&tar_out_b.stdout).expect("parse auto tar b");
    assert_eq!(tar_rep_a.output_blake3, tar_rep_b.output_blake3);

    // 3. ZIP pair.
    let zip_a_path = dir.path().join("auto_a.zip");
    let zip_b_path = dir.path().join("auto_b.zip");
    fs::write(
        &zip_a_path,
        synthetic_zip_archive(
            &[SyntheticZipSpec {
                name: "pkg/lib.rs",
                flags: 0,
                dos_time: 0x1234,
                dos_date: 0x5521,
                local_extra: &[],
                cd_extra: &[],
                comment: b"host-a",
                external_attrs: 0o10_0600_u32 << 16,
                payload: b"pub fn z() {}\n",
            }],
            b"comment-a",
        ),
    )
    .expect("write zip_a");
    fs::write(
        &zip_b_path,
        synthetic_zip_archive(
            &[SyntheticZipSpec {
                name: "pkg/lib.rs",
                flags: 0,
                dos_time: 0x5678,
                dos_date: 0x5921,
                local_extra: &[],
                cd_extra: &[],
                comment: b"host-b",
                external_attrs: 0o10_0644_u32 << 16,
                payload: b"pub fn z() {}\n",
            }],
            b"",
        ),
    )
    .expect("write zip_b");

    let zip_canon_a = dir.path().join("auto_a_canon.zip");
    let zip_canon_b = dir.path().join("auto_b_canon.zip");
    let zip_out_a = run_quorum(&[
        "canonicalize-auto",
        "--input",
        zip_a_path.to_str().expect("utf8"),
        "--output",
        zip_canon_a.to_str().expect("utf8"),
    ]);
    assert!(zip_out_a.status.success(), "auto zip a stderr={}", String::from_utf8_lossy(&zip_out_a.stderr));
    let zip_rep_a: ArchiveCanonicalizeReport = serde_json::from_slice(&zip_out_a.stdout).expect("parse auto zip a");
    assert_eq!(zip_rep_a.format, ArchiveFormat::Zip);
    assert!(zip_rep_a.changed);
    assert!(matches!(zip_rep_a.detail, ArchiveCanonicalizeDetail::Zip(_)));

    let zip_out_b = run_quorum(&[
        "canonicalize-auto",
        "--input",
        zip_b_path.to_str().expect("utf8"),
        "--output",
        zip_canon_b.to_str().expect("utf8"),
    ]);
    assert!(zip_out_b.status.success());
    let zip_rep_b: ArchiveCanonicalizeReport = serde_json::from_slice(&zip_out_b.stdout).expect("parse auto zip b");
    assert_eq!(zip_rep_a.output_blake3, zip_rep_b.output_blake3);

    // 4. Gzip pair.
    let plain = b"hello world\n";
    let deflate_body: &[u8] = &[
        0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0xe1, 0x02, 0x00,
    ];
    let crc = test_ieee_crc32(plain);
    let make_gz = |mtime: u32, os: u8, name: &[u8]| -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 0x08, 0x08];
        out.extend_from_slice(&mtime.to_le_bytes());
        out.push(2);
        out.push(os);
        out.extend_from_slice(name);
        out.push(0);
        out.extend_from_slice(deflate_body);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out
    };
    let gz_a_path = dir.path().join("auto_a.gz");
    let gz_b_path = dir.path().join("auto_b.gz");
    fs::write(&gz_a_path, make_gz(1_700_000_001, 0, b"one.txt")).expect("write gz_a");
    fs::write(&gz_b_path, make_gz(1_900_000_002, 7, b"two.txt")).expect("write gz_b");

    let gz_canon_a = dir.path().join("auto_a_canon.gz");
    let gz_canon_b = dir.path().join("auto_b_canon.gz");
    let gz_out_a = run_quorum(&[
        "canonicalize-auto",
        "--input",
        gz_a_path.to_str().expect("utf8"),
        "--output",
        gz_canon_a.to_str().expect("utf8"),
    ]);
    assert!(gz_out_a.status.success(), "auto gz a stderr={}", String::from_utf8_lossy(&gz_out_a.stderr));
    let gz_rep_a: ArchiveCanonicalizeReport = serde_json::from_slice(&gz_out_a.stdout).expect("parse auto gz a");
    assert_eq!(gz_rep_a.format, ArchiveFormat::Gzip);
    assert!(gz_rep_a.changed);
    assert!(matches!(gz_rep_a.detail, ArchiveCanonicalizeDetail::Gzip(_)));

    let gz_out_b = run_quorum(&[
        "canonicalize-auto",
        "--input",
        gz_b_path.to_str().expect("utf8"),
        "--output",
        gz_canon_b.to_str().expect("utf8"),
    ]);
    assert!(gz_out_b.status.success());
    let gz_rep_b: ArchiveCanonicalizeReport = serde_json::from_slice(&gz_out_b.stdout).expect("parse auto gz b");
    assert_eq!(gz_rep_a.output_blake3, gz_rep_b.output_blake3);

    // Second pass on canonicalized output is strictly idempotent (`changed == false`).
    let gz_second = dir.path().join("auto_a_second.gz");
    let gz_out_second = run_quorum(&[
        "canonicalize-auto",
        "--input",
        gz_canon_a.to_str().expect("utf8"),
        "--output",
        gz_second.to_str().expect("utf8"),
    ]);
    assert!(gz_out_second.status.success());
    let gz_rep_second: ArchiveCanonicalizeReport =
        serde_json::from_slice(&gz_out_second.stdout).expect("parse second gz");
    assert!(!gz_rep_second.changed);
    assert_eq!(gz_rep_second.input_blake3, gz_rep_second.output_blake3);

    // 5. Fail-closed checks: unknown format, corrupt archive, no-clobber, usage (64).
    let unknown_path = dir.path().join("plain.txt");
    let unknown_out = dir.path().join("plain_out.txt");
    fs::write(&unknown_path, b"\x7fELF\x02\x01\x01\x00not-an-archive").expect("write unknown");
    let unknown_res = run_quorum(&[
        "canonicalize-auto",
        "--input",
        unknown_path.to_str().expect("utf8"),
        "--output",
        unknown_out.to_str().expect("utf8"),
    ]);
    assert_eq!(unknown_res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unknown_res.stderr).contains("archive-canonicalize-unsupported-format"));
    assert!(!unknown_out.exists());

    let corrupt_path = dir.path().join("corrupt.zip");
    let corrupt_out = dir.path().join("corrupt_out.zip");
    fs::write(&corrupt_path, b"PK\x03\x04truncated").expect("write corrupt");
    let corrupt_res = run_quorum(&[
        "canonicalize-auto",
        "--input",
        corrupt_path.to_str().expect("utf8"),
        "--output",
        corrupt_out.to_str().expect("utf8"),
    ]);
    assert_eq!(corrupt_res.status.code(), Some(1));
    assert!(!corrupt_out.exists());

    let clobber = run_quorum(&[
        "canonicalize-auto",
        "--input",
        ar_a_path.to_str().expect("utf8"),
        "--output",
        ar_canon_a.to_str().expect("utf8"),
    ]);
    assert_eq!(clobber.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&clobber.stderr).contains("already-exists"));

    let bad_usage = run_quorum(&["canonicalize-auto", "--input", ar_a_path.to_str().expect("utf8")]);
    assert_eq!(bad_usage.status.code(), Some(EXIT_USAGE));
}

#[test]
fn end_to_end_perturb_check_with_canonicalize_archives_handles_real_rlib_and_non_archive_obj() {
    let rustc_path = find_executable_in_path("rustc");
    let bwrap_path = find_executable_in_path("bwrap");
    let rustc_str = rustc_path.to_str().expect("utf8 rustc");
    let bwrap_str = bwrap_path.to_str().expect("utf8 bwrap");

    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("archives-perturb-src");
    fs::create_dir_all(&src_dir).expect("create src_dir");
    fs::write(
        src_dir.join("lib.rs"),
        concat!(
            "pub fn src_tag() -> &'static str { file!() }\n",
            "pub fn mix(x: u64, y: u64) -> u64 { x.wrapping_mul(17).wrapping_add(y) }\n",
        ),
    )
    .expect("write lib.rs");
    let src_str = src_dir.to_str().expect("utf8 src_dir");

    // 1. Real rustc .rlib with --canonicalize-archives normalizes archive headers and reports
    //    `canonicalize_archives_enabled: true`.
    let rlib_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libarchives_perturb.rlib",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-archives",
        "--",
        "--crate-name",
        "archives_perturb",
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
        rlib_out.status.success(),
        "perturb-check --canonicalize-archives rlib failed: code={:?} stderr={}",
        rlib_out.status.code(),
        String::from_utf8_lossy(&rlib_out.stderr)
    );
    let rlib_json: serde_json::Value = serde_json::from_slice(&rlib_out.stdout).expect("parse json");
    assert_eq!(rlib_json["canonicalize_archives_enabled"], true);
    assert_eq!(rlib_json["canonicalize_ar_enabled"], false);
    let rlib_report: PerturbCheckReport = serde_json::from_slice(&rlib_out.stdout).expect("parse report");
    assert_eq!(rlib_report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(rlib_report.canonicalize_archives_enabled);
    assert!(!rlib_report.canonicalize_ar_enabled);
    assert_eq!(rlib_report.artifact_a_blake3, rlib_report.artifact_b_blake3);

    // 2. Non-archive ELF object (--emit=obj) passes through cleanly under --canonicalize-archives
    //    (unlike --canonicalize-ar which strictly requires GNU ar).
    let obj_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "plain_obj.o",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-archives",
        "--",
        "--crate-name",
        "plain_obj",
        "--crate-type",
        "rlib",
        "--emit=obj",
        "-o",
        "{OUT}/plain_obj.o",
        "{SRC}/lib.rs",
    ]);
    assert!(
        obj_out.status.success(),
        "perturb-check --canonicalize-archives obj failed: code={:?} stderr={}",
        obj_out.status.code(),
        String::from_utf8_lossy(&obj_out.stderr)
    );
    let obj_report: PerturbCheckReport = serde_json::from_slice(&obj_out.stdout).expect("parse obj report");
    assert_eq!(obj_report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(obj_report.canonicalize_archives_enabled);
    assert_eq!(obj_report.artifact_a_blake3, obj_report.artifact_b_blake3);
}

fn synthetic_gnu_build_id_note(desc: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&4u32.to_le_bytes()); // namesz = len("GNU\0")
    out.extend_from_slice(&(desc.len() as u32).to_le_bytes());
    out.extend_from_slice(&3u32.to_le_bytes()); // NT_GNU_BUILD_ID = 3
    out.extend_from_slice(b"GNU\0");
    out.extend_from_slice(desc);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out
}

#[test]
fn end_to_end_diff_surfaces_elf_gnu_build_id_hex_and_dwarf_debug_str_diagnostics() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Real ELF64 .note.gnu.build-id mismatch reports exact hex descriptors.
    let bid_left = synthetic_gnu_build_id_note(&[
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01, 0x02, 0x03,
        0x04, 0x05,
    ]);
    let bid_right = synthetic_gnu_build_id_note(&[
        0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x10, 0x20,
        0x30, 0x40,
    ]);
    let elf_bid_a = dir.path().join("bid_a.elf");
    let elf_bid_b = dir.path().join("bid_b.elf");
    fs::write(&elf_bid_a, synthetic_elf64_le(&[(".text", 1, &[0x90, 0xc3]), (".note.gnu.build-id", 7, &bid_left)]))
        .expect("write bid_a");
    fs::write(
        &elf_bid_b,
        synthetic_elf64_le(&[(".text", 1, &[0x90, 0xc3]), (".note.gnu.build-id", 7, &bid_right)]),
    )
    .expect("write bid_b");

    let bid_diff = run_quorum(&[
        "diff",
        "--left",
        elf_bid_a.to_str().expect("utf8"),
        "--right",
        elf_bid_b.to_str().expect("utf8"),
    ]);
    assert_eq!(bid_diff.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let bid_report: ReproDiffReport = serde_json::from_slice(&bid_diff.stdout).expect("parse bid diff");
    assert_eq!(bid_report.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
    assert_eq!(bid_report.left_build_id_hex.as_deref(), Some("112233445566778899aabbccddeeff0102030405"));
    assert_eq!(bid_report.right_build_id_hex.as_deref(), Some("aabbccddeeff0011223344556677889910203040"));

    // 2. Pure DWARF divergence (.debug_line + .debug_str + .note.gnu.build-id) classifies as
    //    `debug-info-divergence` and surfaces exact DWARF sections + build-IDs.
    let elf_dwarf_a = dir.path().join("dwarf_a.elf");
    let elf_dwarf_b = dir.path().join("dwarf_b.elf");
    fs::write(
        &elf_dwarf_a,
        synthetic_elf64_le(&[
            (".text", 1, &[0x48, 0x89, 0xe5, 0xc3]),
            (".note.gnu.build-id", 7, &bid_left),
            (".debug_str", 1, b"/build/work/src/lib.rs\0unit_a\0"),
            (".debug_line", 1, &[0x01, 0x02, 0x03]),
        ]),
    )
    .expect("write dwarf_a");
    fs::write(
        &elf_dwarf_b,
        synthetic_elf64_le(&[
            (".text", 1, &[0x48, 0x89, 0xe5, 0xc3]),
            (".note.gnu.build-id", 7, &bid_right),
            (".debug_str", 1, b"/build/work/src/lib.rs\0unit_b\0"),
            (".debug_line", 1, &[0x01, 0x02, 0x09]),
        ]),
    )
    .expect("write dwarf_b");

    let dwarf_diff = run_quorum(&[
        "diff",
        "--left",
        elf_dwarf_a.to_str().expect("utf8"),
        "--right",
        elf_dwarf_b.to_str().expect("utf8"),
    ]);
    assert_eq!(dwarf_diff.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let dwarf_report: ReproDiffReport = serde_json::from_slice(&dwarf_diff.stdout).expect("parse dwarf diff");
    assert_eq!(dwarf_report.primary_category, DivergenceCategory::DebugInfoDivergence);
    assert_eq!(dwarf_report.dwarf_sections_diverged, vec![".debug_line", ".debug_str"]);
    assert!(dwarf_report.debug_str_path_leaks.is_empty());
    assert!(dwarf_report.left_build_id_hex.is_some());
    assert!(dwarf_report.right_build_id_hex.is_some());

    // 3. `.debug_str` host path leak surfaces `dwarf_sections_diverged` AND `debug_str_path_leaks`.
    let elf_leak_a = dir.path().join("debug_str_leak_a.elf");
    let elf_leak_b = dir.path().join("debug_str_leak_b.elf");
    fs::write(
        &elf_leak_a,
        synthetic_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".debug_str", 1, b"cu\0/home/alice/checkout/src/lib.rs\0"),
        ]),
    )
    .expect("write leak_a");
    fs::write(
        &elf_leak_b,
        synthetic_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".debug_str", 1, b"cu\0/home/bob/checkout/src/lib.rs\0"),
        ]),
    )
    .expect("write leak_b");

    let leak_diff = run_quorum(&[
        "diff",
        "--left",
        elf_leak_a.to_str().expect("utf8"),
        "--right",
        elf_leak_b.to_str().expect("utf8"),
    ]);
    assert_eq!(leak_diff.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let leak_report: ReproDiffReport = serde_json::from_slice(&leak_diff.stdout).expect("parse leak diff");
    assert_eq!(leak_report.primary_category, DivergenceCategory::PathLeak);
    assert_eq!(leak_report.dwarf_sections_diverged, vec![".debug_str"]);
    assert_eq!(leak_report.debug_str_path_leaks, vec![
        "/home/alice/checkout/src/lib.rs",
        "/home/bob/checkout/src/lib.rs"
    ]);
    assert_eq!(leak_report.dwarf_string_path_leaks.len(), 2);
    assert!(leak_report.dwarf_string_path_leaks.iter().all(|l| l.section_name == ".debug_str"));

    // 4. DWARF v5 `.debug_line_str` unremapped build-root leak surfaces section attribution and
    //    concrete leaked paths while ignoring canonical `/build/work/...`.
    let elf_line_str_a = dir.path().join("debug_line_str_a.elf");
    let elf_line_str_b = dir.path().join("debug_line_str_b.elf");
    fs::write(
        &elf_line_str_a,
        synthetic_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".debug_line_str", 1, b"/build/work/ok.rs\0/build/ci-worker-a/src/main.rs\0"),
        ]),
    )
    .expect("write line_str_a");
    fs::write(
        &elf_line_str_b,
        synthetic_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".debug_line_str", 1, b"/build/work/ok.rs\0/build/ci-worker-b/src/main.rs\0"),
        ]),
    )
    .expect("write line_str_b");

    let line_str_diff = run_quorum(&[
        "diff",
        "--left",
        elf_line_str_a.to_str().expect("utf8"),
        "--right",
        elf_line_str_b.to_str().expect("utf8"),
    ]);
    assert_eq!(line_str_diff.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let line_str_report: ReproDiffReport = serde_json::from_slice(&line_str_diff.stdout).expect("parse line_str diff");
    assert_eq!(line_str_report.primary_category, DivergenceCategory::PathLeak);
    assert_eq!(line_str_report.dwarf_sections_diverged, vec![".debug_line_str"]);
    assert_eq!(line_str_report.debug_str_path_leaks, vec![
        "/build/ci-worker-a/src/main.rs",
        "/build/ci-worker-b/src/main.rs"
    ]);
    assert_eq!(line_str_report.dwarf_string_path_leaks.len(), 2);
    assert!(line_str_report.dwarf_string_path_leaks.iter().all(|l| l.section_name == ".debug_line_str"));
    assert!(line_str_report.dwarf_string_path_leaks.iter().all(|l| l.matched_prefix == "/build/"));
}

#[test]
fn end_to_end_canonicalize_elf_normalizes_real_rustc_binaries_executes_and_fails_closed() {
    let rustc_path = find_executable_in_path("rustc");
    let dir = tempfile::tempdir().expect("tempdir");

    let src_path = dir.path().join("main.rs");
    fs::write(&src_path, "fn main() { println!(\"mantle-elf-e2e-ok:777\"); }\n").expect("write main.rs");

    let raw_bin_a = dir.path().join("app_raw_a");
    let raw_bin_b = dir.path().join("app_raw_b");
    let compile_a = Command::new(&rustc_path)
        .args([
            "--crate-name",
            "elf_e2e_app",
            "--crate-type",
            "bin",
            "-C",
            "link-arg=-Wl,--build-id=0x1111111111111111111111111111111111111111",
            "-o",
            raw_bin_a.to_str().expect("utf8"),
            src_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("compile raw_bin_a");
    assert!(compile_a.status.success(), "rustc a failed: {}", String::from_utf8_lossy(&compile_a.stderr));

    let compile_b = Command::new(&rustc_path)
        .args([
            "--crate-name",
            "elf_e2e_app",
            "--crate-type",
            "bin",
            "-C",
            "link-arg=-Wl,--build-id=0x2222222222222222222222222222222222222222",
            "-o",
            raw_bin_b.to_str().expect("utf8"),
            src_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("compile raw_bin_b");
    assert!(compile_b.status.success(), "rustc b failed: {}", String::from_utf8_lossy(&compile_b.stderr));

    let raw_bytes_a = fs::read(&raw_bin_a).expect("read raw_a");
    let raw_bytes_b = fs::read(&raw_bin_b).expect("read raw_b");
    assert_ne!(
        blake3::hash(&raw_bytes_a),
        blake3::hash(&raw_bytes_b),
        "raw binaries with distinct GNU build-IDs must differ before canonicalization"
    );

    // 1. Canonicalize both real ELF binaries via CLI.
    let canon_bin_a = dir.path().join("app_canon_a");
    let canon_bin_b = dir.path().join("app_canon_b");
    let out_a = run_quorum(&[
        "canonicalize-elf",
        "--input",
        raw_bin_a.to_str().expect("utf8"),
        "--output",
        canon_bin_a.to_str().expect("utf8"),
    ]);
    assert!(out_a.status.success(), "canonicalize-elf a stderr={}", String::from_utf8_lossy(&out_a.stderr));
    let rep_a: ElfCanonicalizeReport = serde_json::from_slice(&out_a.stdout).expect("parse rep_a");
    assert_eq!(rep_a.schema, ELF_CANONICALIZE_SCHEMA_V1);
    assert!(rep_a.changed);
    assert!(rep_a.build_id_present);
    assert!(rep_a.build_id_normalized);
    assert_eq!(rep_a.original_build_id_hex.as_deref(), Some("1111111111111111111111111111111111111111"));
    assert!(rep_a.section_count > 0);

    let out_b = run_quorum(&[
        "canonicalize-elf",
        "--input",
        raw_bin_b.to_str().expect("utf8"),
        "--output",
        canon_bin_b.to_str().expect("utf8"),
    ]);
    assert!(out_b.status.success(), "canonicalize-elf b stderr={}", String::from_utf8_lossy(&out_b.stderr));
    let rep_b: ElfCanonicalizeReport = serde_json::from_slice(&out_b.stdout).expect("parse rep_b");
    assert_eq!(rep_b.original_build_id_hex.as_deref(), Some("2222222222222222222222222222222222222222"));

    // 2. Outputs MUST be 100% byte-identical with matching canonical build-ID and BLAKE3.
    assert_eq!(rep_a.output_blake3, rep_b.output_blake3);
    assert_eq!(rep_a.canonical_build_id_hex, rep_b.canonical_build_id_hex);
    assert_eq!(fs::read(&canon_bin_a).expect("read canon_a"), fs::read(&canon_bin_b).expect("read canon_b"));

    // 3. Pass-2 idempotence on canonicalized binary.
    let canon_second = dir.path().join("app_canon_second");
    let out_second = run_quorum(&[
        "canonicalize-elf",
        "--input",
        canon_bin_a.to_str().expect("utf8"),
        "--output",
        canon_second.to_str().expect("utf8"),
    ]);
    assert!(out_second.status.success());
    let rep_second: ElfCanonicalizeReport = serde_json::from_slice(&out_second.stdout).expect("parse rep_second");
    assert!(!rep_second.changed);
    assert!(rep_second.build_id_present);
    assert!(!rep_second.build_id_normalized);
    assert_eq!(rep_second.input_blake3, rep_second.output_blake3);
    assert_eq!(rep_second.original_build_id_hex, rep_second.canonical_build_id_hex);

    // 4. Actually execute BOTH canonicalized ELF binaries and confirm exit 0 + exact stdout!
    for exec_path in [&canon_bin_a, &canon_bin_b] {
        let exec_out = Command::new(exec_path).output().expect("execute canonicalized ELF binary");
        assert!(
            exec_out.status.success(),
            "canonicalized binary {} failed: status={:?} stderr={}",
            exec_path.display(),
            exec_out.status.code(),
            String::from_utf8_lossy(&exec_out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&exec_out.stdout).trim(), "mantle-elf-e2e-ok:777");
    }

    // 5. Relocatable `.o` without GNU build-ID passes through untouched.
    let obj_path = dir.path().join("unit.o");
    let compile_obj = Command::new(&rustc_path)
        .args([
            "--crate-name",
            "elf_e2e_obj",
            "--crate-type",
            "lib",
            "--emit=obj",
            "-o",
            obj_path.to_str().expect("utf8"),
            src_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("compile unit.o");
    assert!(compile_obj.status.success(), "rustc obj failed: {}", String::from_utf8_lossy(&compile_obj.stderr));
    let obj_canon = dir.path().join("unit_canon.o");
    let obj_out = run_quorum(&[
        "canonicalize-elf",
        "--input",
        obj_path.to_str().expect("utf8"),
        "--output",
        obj_canon.to_str().expect("utf8"),
    ]);
    assert!(obj_out.status.success(), "canonicalize-elf obj stderr={}", String::from_utf8_lossy(&obj_out.stderr));
    let obj_rep: ElfCanonicalizeReport = serde_json::from_slice(&obj_out.stdout).expect("parse obj_rep");
    assert!(!obj_rep.changed);
    assert!(!obj_rep.build_id_present);
    assert!(!obj_rep.build_id_normalized);
    assert_eq!(obj_rep.original_build_id_hex, None);
    assert_eq!(obj_rep.canonical_build_id_hex, None);
    assert_eq!(fs::read(&obj_path).expect("read obj"), fs::read(&obj_canon).expect("read obj_canon"));

    // 6. Fail-closed checks: no-clobber, non-ELF, corrupt ELF, usage (64).
    let clobber = run_quorum(&[
        "canonicalize-elf",
        "--input",
        raw_bin_a.to_str().expect("utf8"),
        "--output",
        canon_bin_a.to_str().expect("utf8"),
    ]);
    assert_eq!(clobber.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&clobber.stderr).contains("already-exists"));

    let non_elf = dir.path().join("not_elf.txt");
    let non_elf_out = dir.path().join("not_elf_out.txt");
    fs::write(&non_elf, b"definitely-not-an-elf-binary-payload-padding-to-exceed-64-bytes-0123456789")
        .expect("write non_elf");
    let non_elf_res = run_quorum(&[
        "canonicalize-elf",
        "--input",
        non_elf.to_str().expect("utf8"),
        "--output",
        non_elf_out.to_str().expect("utf8"),
    ]);
    assert_eq!(non_elf_res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&non_elf_res.stderr).contains("elf-canonicalize-not-elf64-le"));
    assert!(!non_elf_out.exists());

    let bad_usage = run_quorum(&["canonicalize-elf", "--input", raw_bin_a.to_str().expect("utf8")]);
    assert_eq!(bad_usage.status.code(), Some(EXIT_USAGE));
}

#[test]
fn end_to_end_perturb_check_with_canonicalize_elf_normalizes_real_rustc_binary_and_5_format_combo() {
    let rustc_path = find_executable_in_path("rustc");
    let cc_path = find_executable_in_path("cc");
    let bwrap_path = find_executable_in_path("bwrap");
    let rustc_str = rustc_path.to_str().expect("utf8 rustc");
    let cc_arg = format!("linker={}", cc_path.to_str().expect("utf8 cc"));
    let bwrap_str = bwrap_path.to_str().expect("utf8 bwrap");

    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("elf-perturb-src");
    fs::create_dir_all(&src_dir).expect("create src_dir");
    fs::write(src_dir.join("main.rs"), "fn main() { println!(\"mantle-elf-check-ok\"); }\n").expect("write main.rs");
    fs::write(src_dir.join("lib.rs"), "pub fn val(x: u32) -> u32 { x.wrapping_add(1) }\n").expect("write lib.rs");
    let src_str = src_dir.to_str().expect("utf8 src_dir");

    // 0. Without --canonicalize-elf, random UUID build-IDs MUST fail with BuildIdOrRandomnessLeak.
    let raw_uuid_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "elf_perturb_bin",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--",
        "--crate-name",
        "elf_perturb_bin",
        "--crate-type",
        "bin",
        "--emit=link",
        "-C",
        &cc_arg,
        "-C",
        "link-arg=-Wl,--build-id=uuid",
        "--out-dir",
        "{OUT}",
        "{SRC}/main.rs",
    ]);
    assert_eq!(
        raw_uuid_out.status.code(),
        Some(EXIT_REPRODUCIBILITY_DIVERGENCE),
        "raw uuid build-id must diverge: code={:?} stderr={}",
        raw_uuid_out.status.code(),
        String::from_utf8_lossy(&raw_uuid_out.stderr)
    );
    let raw_uuid_report: PerturbCheckReport = serde_json::from_slice(&raw_uuid_out.stdout).expect("parse uuid report");
    assert_eq!(raw_uuid_report.verdict, PerturbCheckVerdict::NonReproducibleDivergence);
    assert_eq!(raw_uuid_report.diff_report.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
    assert!(!raw_uuid_report.canonicalize_elf_enabled);

    // 1. With --canonicalize-elf, random UUID build-IDs are deterministically normalized to bit-for-bit
    //    identical outputs!
    let bin_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "elf_perturb_bin",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-elf",
        "--",
        "--crate-name",
        "elf_perturb_bin",
        "--crate-type",
        "bin",
        "--emit=link",
        "-C",
        &cc_arg,
        "-C",
        "link-arg=-Wl,--build-id=uuid",
        "--out-dir",
        "{OUT}",
        "{SRC}/main.rs",
    ]);
    assert!(
        bin_out.status.success(),
        "perturb-check --canonicalize-elf failed: code={:?} stderr={}",
        bin_out.status.code(),
        String::from_utf8_lossy(&bin_out.stderr)
    );
    let bin_json: serde_json::Value = serde_json::from_slice(&bin_out.stdout).expect("parse bin json");
    assert_eq!(bin_json["canonicalize_elf_enabled"], true);
    assert_eq!(bin_json["canonicalize_archives_enabled"], false);
    let bin_report: PerturbCheckReport = serde_json::from_slice(&bin_out.stdout).expect("parse bin report");
    assert_eq!(bin_report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(bin_report.canonicalize_elf_enabled);
    assert_eq!(bin_report.artifact_a_blake3, bin_report.artifact_b_blake3);

    // 2. Combined 5-format mode (--canonicalize-archives --canonicalize-elf) works on BOTH real ELF
    //    binaries (with random UUID build-IDs) AND real `.rlib` archives.
    let combo_bin_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "elf_perturb_combo_bin",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-archives",
        "--canonicalize-elf",
        "--",
        "--crate-name",
        "elf_perturb_combo_bin",
        "--crate-type",
        "bin",
        "--emit=link",
        "-C",
        &cc_arg,
        "-C",
        "link-arg=-Wl,--build-id=uuid",
        "--out-dir",
        "{OUT}",
        "{SRC}/main.rs",
    ]);
    assert!(
        combo_bin_out.status.success(),
        "perturb-check 5-format bin failed: code={:?} stderr={}",
        combo_bin_out.status.code(),
        String::from_utf8_lossy(&combo_bin_out.stderr)
    );
    let combo_bin_report: PerturbCheckReport =
        serde_json::from_slice(&combo_bin_out.stdout).expect("parse combo bin report");
    assert_eq!(combo_bin_report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(combo_bin_report.canonicalize_archives_enabled);
    assert!(combo_bin_report.canonicalize_elf_enabled);
    assert_eq!(combo_bin_report.artifact_a_blake3, combo_bin_report.artifact_b_blake3);

    let combo_rlib_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libelf_combo.rlib",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-archives",
        "--canonicalize-elf",
        "--",
        "--crate-name",
        "elf_combo",
        "--crate-type",
        "rlib",
        "--emit=link",
        "--out-dir",
        "{OUT}",
        "{SRC}/lib.rs",
    ]);
    assert!(
        combo_rlib_out.status.success(),
        "perturb-check 5-format rlib failed: code={:?} stderr={}",
        combo_rlib_out.status.code(),
        String::from_utf8_lossy(&combo_rlib_out.stderr)
    );
    let combo_report: PerturbCheckReport = serde_json::from_slice(&combo_rlib_out.stdout).expect("parse combo report");
    assert_eq!(combo_report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
    assert!(combo_report.canonicalize_archives_enabled);
    assert!(combo_report.canonicalize_elf_enabled);
    assert_eq!(combo_report.artifact_a_blake3, combo_report.artifact_b_blake3);

    // 3. Strict --canonicalize-elf (without --canonicalize-archives) fails closed on non-ELF `.rlib`.
    let non_elf_out = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libelf_strict_fail.rlib",
        "--bwrap",
        bwrap_str,
        "--canonical-remap",
        "--canonicalize-elf",
        "--",
        "--crate-name",
        "elf_strict_fail",
        "--crate-type",
        "rlib",
        "--emit=link",
        "--out-dir",
        "{OUT}",
        "{SRC}/lib.rs",
    ]);
    assert_eq!(non_elf_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&non_elf_out.stderr).contains("perturb-check-canonicalize-elf"));

    // 4. Conflicting --canonicalize-ar + --canonicalize-elf or --canonicalize-archives MUST fail closed
    //    with EX_USAGE (64).
    let conflict_ar_elf = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "elf_conflict",
        "--canonicalize-ar",
        "--canonicalize-elf",
        "--",
        "{SRC}/main.rs",
    ]);
    assert_eq!(conflict_ar_elf.status.code(), Some(EXIT_USAGE));
    assert!(String::from_utf8_lossy(&conflict_ar_elf.stderr).contains("conflicting-options:--canonicalize-ar"));

    let conflict_ar_archives = run_quorum(&[
        "perturb-check",
        "--source-dir",
        src_str,
        "--compiler",
        rustc_str,
        "--output-name",
        "libconflict.rlib",
        "--canonicalize-ar",
        "--canonicalize-archives",
        "--",
        "{SRC}/lib.rs",
    ]);
    assert_eq!(conflict_ar_archives.status.code(), Some(EXIT_USAGE));
    assert!(String::from_utf8_lossy(&conflict_ar_archives.stderr).contains("conflicting-options:--canonicalize-ar"));
}

fn strip_elf64_section_headers_in_memory(input: &[u8]) -> Vec<u8> {
    assert!(input.len() >= 64);
    assert_eq!(&input[0..4], b"\x7fELF");
    let e_shoff = usize::try_from(u64::from_le_bytes(input[40..48].try_into().expect("shoff"))).expect("usize");
    let e_shentsize = usize::from(u16::from_le_bytes(input[58..60].try_into().expect("shentsize")));
    let e_shnum = usize::from(u16::from_le_bytes(input[60..62].try_into().expect("shnum")));
    let mut out = if e_shoff > 0 && e_shoff + e_shentsize * e_shnum == input.len() {
        input[..e_shoff].to_vec()
    } else {
        input.to_vec()
    };
    out[40..48].copy_from_slice(&0u64.to_le_bytes()); // e_shoff = 0
    out[60..62].copy_from_slice(&0u16.to_le_bytes()); // e_shnum = 0
    out[62..64].copy_from_slice(&0u16.to_le_bytes()); // e_shstrndx = 0
    out
}

#[test]
fn end_to_end_canonicalize_elf_handles_stripped_section_pt_note_rustc_binary_and_executes() {
    let rustc_path = find_executable_in_path("rustc");
    let dir = tempfile::tempdir().expect("tempdir");

    let src_path = dir.path().join("main.rs");
    fs::write(&src_path, "fn main() { println!(\"mantle-stripped-pt-note-ok:909\"); }\n").expect("write main.rs");

    let raw_bin_a = dir.path().join("app_raw_a");
    let raw_bin_b = dir.path().join("app_raw_b");
    for (out_path, bid_flag) in [
        (&raw_bin_a, "link-arg=-Wl,--build-id=0x1111111111111111111111111111111111111111"),
        (&raw_bin_b, "link-arg=-Wl,--build-id=0x2222222222222222222222222222222222222222"),
    ] {
        let compile = Command::new(&rustc_path)
            .args([
                "--crate-name",
                "stripped_pt_note_app",
                "--crate-type",
                "bin",
                "-C",
                bid_flag,
                "-o",
                out_path.to_str().expect("utf8"),
                src_path.to_str().expect("utf8"),
            ])
            .output()
            .expect("compile rustc bin");
        assert!(compile.status.success(), "rustc failed: {}", String::from_utf8_lossy(&compile.stderr));
    }

    // Strip section headers from both real rustc binaries using real `objcopy --strip-section-headers`
    // when available (preserving executable mode), otherwise fall back to pure-Rust section header
    // stripping.
    let stripped_a = dir.path().join("app_stripped_a");
    let stripped_b = dir.path().join("app_stripped_b");
    if let Some(objcopy) = find_optional_executable_in_path("objcopy") {
        for (src, dst) in [(&raw_bin_a, &stripped_a), (&raw_bin_b, &stripped_b)] {
            let status = Command::new(&objcopy)
                .args([
                    "--strip-section-headers",
                    src.to_str().expect("utf8"),
                    dst.to_str().expect("utf8"),
                ])
                .output()
                .expect("run objcopy --strip-section-headers");
            assert!(
                status.status.success(),
                "objcopy --strip-section-headers failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        }
    } else {
        for (src, dst) in [(&raw_bin_a, &stripped_a), (&raw_bin_b, &stripped_b)] {
            let perms = fs::metadata(src).expect("stat raw").permissions();
            let stripped = strip_elf64_section_headers_in_memory(&fs::read(src).expect("read raw"));
            fs::write(dst, stripped).expect("write stripped");
            fs::set_permissions(dst, perms).expect("copy perms");
        }
    }

    // Confirm section headers are genuinely absent (e_shoff == 0 && e_shnum == 0).
    for path in [&stripped_a, &stripped_b] {
        let bytes = fs::read(path).expect("read stripped");
        assert_eq!(u64::from_le_bytes(bytes[40..48].try_into().expect("shoff")), 0);
        assert_eq!(u16::from_le_bytes(bytes[60..62].try_into().expect("shnum")), 0);
        assert!(u64::from_le_bytes(bytes[32..40].try_into().expect("phoff")) >= 64);
        assert!(u16::from_le_bytes(bytes[56..58].try_into().expect("phnum")) > 0);
    }

    // 1. Before canonicalization, `diff` on the stripped binaries still extracts exact PT_NOTE
    //    build-IDs and classifies as BuildIdOrRandomnessLeak.
    let diff_before = run_quorum(&[
        "diff",
        "--left",
        stripped_a.to_str().expect("utf8"),
        "--right",
        stripped_b.to_str().expect("utf8"),
    ]);
    assert_eq!(diff_before.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let before_rep: ReproDiffReport = serde_json::from_slice(&diff_before.stdout).expect("parse before diff");
    assert_eq!(before_rep.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
    assert_eq!(before_rep.left_build_id_hex.as_deref(), Some("1111111111111111111111111111111111111111"));
    assert_eq!(before_rep.right_build_id_hex.as_deref(), Some("2222222222222222222222222222222222222222"));

    // 2. Canonicalize both stripped-section binaries via `canonicalize-elf`.
    let canon_a = dir.path().join("app_stripped_canon_a");
    let canon_b = dir.path().join("app_stripped_canon_b");
    let out_a = run_quorum(&[
        "canonicalize-elf",
        "--input",
        stripped_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert!(out_a.status.success(), "canonicalize stripped a stderr={}", String::from_utf8_lossy(&out_a.stderr));
    let rep_a: ElfCanonicalizeReport = serde_json::from_slice(&out_a.stdout).expect("parse rep_a");
    assert_eq!(rep_a.schema, ELF_CANONICALIZE_SCHEMA_V1);
    assert_eq!(rep_a.section_count, 0);
    assert!(rep_a.changed);
    assert!(rep_a.build_id_present);
    assert!(rep_a.build_id_normalized);
    assert_eq!(rep_a.original_build_id_hex.as_deref(), Some("1111111111111111111111111111111111111111"));

    let out_b = run_quorum(&[
        "canonicalize-elf",
        "--input",
        stripped_b.to_str().expect("utf8"),
        "--output",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(out_b.status.success(), "canonicalize stripped b stderr={}", String::from_utf8_lossy(&out_b.stderr));
    let rep_b: ElfCanonicalizeReport = serde_json::from_slice(&out_b.stdout).expect("parse rep_b");
    assert_eq!(rep_b.section_count, 0);
    assert_eq!(rep_b.original_build_id_hex.as_deref(), Some("2222222222222222222222222222222222222222"));
    assert_eq!(rep_a.canonical_build_id_hex, rep_b.canonical_build_id_hex);
    assert_eq!(rep_a.output_blake3, rep_b.output_blake3);
    assert_eq!(fs::read(&canon_a).expect("read canon_a"), fs::read(&canon_b).expect("read canon_b"));

    // 3. Pass-2 idempotence on stripped-section canonicalized binary.
    let canon_second = dir.path().join("app_stripped_canon_second");
    let out_second = run_quorum(&[
        "canonicalize-elf",
        "--input",
        canon_a.to_str().expect("utf8"),
        "--output",
        canon_second.to_str().expect("utf8"),
    ]);
    assert!(out_second.status.success());
    let rep_second: ElfCanonicalizeReport = serde_json::from_slice(&out_second.stdout).expect("parse rep_second");
    assert!(!rep_second.changed);
    assert!(rep_second.build_id_present);
    assert!(!rep_second.build_id_normalized);
    assert_eq!(rep_second.section_count, 0);
    assert_eq!(rep_second.input_blake3, rep_second.output_blake3);

    // 4. Execute BOTH canonicalized sectionless ELF binaries on Linux and confirm exit 0 + exact
    //    stdout!
    for exec_path in [&canon_a, &canon_b] {
        let exec_out = Command::new(exec_path).output().expect("execute canonicalized stripped ELF binary");
        assert!(
            exec_out.status.success(),
            "canonicalized stripped binary {} failed: status={:?} stderr={}",
            exec_path.display(),
            exec_out.status.code(),
            String::from_utf8_lossy(&exec_out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&exec_out.stdout).trim(), "mantle-stripped-pt-note-ok:909");
    }

    // 5. Also verify pure-Rust section-header stripping (keeping e_shentsize = 64) canonicalizes and
    //    executes identically.
    let manual_stripped = dir.path().join("app_manual_stripped");
    let perms = fs::metadata(&raw_bin_a).expect("stat raw_a").permissions();
    fs::write(&manual_stripped, strip_elf64_section_headers_in_memory(&fs::read(&raw_bin_a).expect("read raw_a")))
        .expect("write manual_stripped");
    fs::set_permissions(&manual_stripped, perms).expect("set perms");
    let manual_canon = dir.path().join("app_manual_stripped_canon");
    let manual_out = run_quorum(&[
        "canonicalize-elf",
        "--input",
        manual_stripped.to_str().expect("utf8"),
        "--output",
        manual_canon.to_str().expect("utf8"),
    ]);
    assert!(
        manual_out.status.success(),
        "manual stripped stderr={}",
        String::from_utf8_lossy(&manual_out.stderr)
    );
    let manual_rep: ElfCanonicalizeReport = serde_json::from_slice(&manual_out.stdout).expect("parse manual rep");
    assert_eq!(manual_rep.section_count, 0);
    assert!(manual_rep.changed);
    assert!(manual_rep.build_id_normalized);
    let manual_exec = Command::new(&manual_canon).output().expect("execute manual stripped canon binary");
    assert!(manual_exec.status.success());
    assert_eq!(String::from_utf8_lossy(&manual_exec.stdout).trim(), "mantle-stripped-pt-note-ok:909");
}

#[test]
fn end_to_end_repro_probe_surfaces_dwarf_debug_str_leaks_on_real_rustc_binaries_and_passes_when_remapped() {
    let rustc_path = find_executable_in_path("rustc");
    let dir = tempfile::tempdir().expect("tempdir");
    // Use a non-`.tmp` subdirectory under `/tmp` so raw `AMBIENT_ENTROPY_PATTERNS` (`/tmp/.tmp`)
    // is NOT the only signal, exercising real ELF64 DWARF `.debug_str`/`.debug_line_str` detection.
    let work_dir = dir.path().join("dwarf-probe-work");
    fs::create_dir_all(&work_dir).expect("create work_dir");
    let src_path = work_dir.join("main.rs");
    fs::write(
        &src_path,
        concat!(
            "#[inline(never)]\n",
            "fn value() -> u32 { 70 }\n",
            "fn main() { println!(\"mantle-repro-probe-dwarf:{}\", value()); }\n",
        ),
    )
    .expect("write main.rs");
    let work_str = work_dir.to_str().expect("utf8 work_dir");
    let src_str = src_path.to_str().expect("utf8 src_path");

    // 1. Real `rustc -C debuginfo=2` WITHOUT `--remap-path-prefix` -> `repro-probe --scan-only` AND
    //    `repro-probe --left/--right` MUST fail closed (exit 2) and surface section-attributed
    //    `.debug_str`/`.debug_line_str` leaks.
    let leaky_bin = work_dir.join("probe_leaky_bin");
    let leaky_bin_str = leaky_bin.to_str().expect("utf8 leaky_bin");
    let compile_leaky = Command::new(&rustc_path)
        .current_dir(&work_dir)
        .args([
            "--crate-name",
            "probe_dwarf_bin",
            "--crate-type",
            "bin",
            "-C",
            "debuginfo=2",
            "-o",
            leaky_bin_str,
            src_str,
        ])
        .output()
        .expect("compile leaky debuginfo binary");
    assert!(
        compile_leaky.status.success(),
        "compile leaky failed: {}",
        String::from_utf8_lossy(&compile_leaky.stderr)
    );

    let scan_leaky = run_quorum(&["repro-probe", "--scan-only", leaky_bin_str]);
    assert_eq!(
        scan_leaky.status.code(),
        Some(EXIT_REPRODUCIBILITY_DIVERGENCE),
        "repro-probe --scan-only on unremapped debuginfo bin must exit 2: stdout={} stderr={}",
        String::from_utf8_lossy(&scan_leaky.stdout),
        String::from_utf8_lossy(&scan_leaky.stderr)
    );
    let leaky_scan_report: EntropyScanReport =
        serde_json::from_slice(&scan_leaky.stdout).expect("parse leaky EntropyScanReport");
    assert!(!leaky_scan_report.clean);
    assert!(
        !leaky_scan_report.dwarf_string_path_leaks.is_empty(),
        "expected structured DWARF leaks: {leaky_scan_report:?}"
    );
    assert!(
        leaky_scan_report.dwarf_string_path_leaks.iter().any(|leak| {
            matches!(leak.section_name.as_str(), ".debug_str" | ".debug_line_str")
                && leak.leaked_path.contains(work_str)
        }),
        "expected section-attributed leak containing {work_str}: {:?}",
        leaky_scan_report.dwarf_string_path_leaks
    );

    let diff_leaky = run_quorum(&["repro-probe", "--left", leaky_bin_str, "--right", leaky_bin_str]);
    assert_eq!(
        diff_leaky.status.code(),
        Some(EXIT_REPRODUCIBILITY_DIVERGENCE),
        "repro-probe diff on identical unremapped debuginfo bin must exit 2"
    );
    let leaky_diff_report: ReproDiffReport =
        serde_json::from_slice(&diff_leaky.stdout).expect("parse leaky ReproDiffReport");
    assert!(leaky_diff_report.identical);
    assert!(!leaky_diff_report.dwarf_string_path_leaks.is_empty());

    // 2. Exact same compilation WITH `--remap-path-prefix=<work_dir>=/build/work` -> `repro-probe
    //    --scan-only` and `repro-probe --left/--right` MUST pass cleanly with exit 0 and 0 leaks.
    let remapped_bin = work_dir.join("probe_remapped_bin");
    let remapped_bin_str = remapped_bin.to_str().expect("utf8 remapped_bin");
    let remap_arg = format!("--remap-path-prefix={work_str}=/build/work");
    let compile_clean = Command::new(&rustc_path)
        .current_dir(&work_dir)
        .args([
            "--crate-name",
            "probe_dwarf_bin",
            "--crate-type",
            "bin",
            "-C",
            "debuginfo=2",
            &remap_arg,
            "-o",
            remapped_bin_str,
            src_str,
        ])
        .output()
        .expect("compile remapped debuginfo binary");
    assert!(
        compile_clean.status.success(),
        "compile remapped failed: {}",
        String::from_utf8_lossy(&compile_clean.stderr)
    );

    let scan_clean = run_quorum(&["repro-probe", "--scan-only", remapped_bin_str]);
    assert!(
        scan_clean.status.success(),
        "repro-probe --scan-only on remapped debuginfo bin must exit 0: code={:?} stdout={} stderr={}",
        scan_clean.status.code(),
        String::from_utf8_lossy(&scan_clean.stdout),
        String::from_utf8_lossy(&scan_clean.stderr)
    );
    let clean_scan_report: EntropyScanReport =
        serde_json::from_slice(&scan_clean.stdout).expect("parse clean EntropyScanReport");
    assert!(clean_scan_report.clean);
    assert!(clean_scan_report.findings.is_empty());
    assert!(clean_scan_report.dwarf_string_path_leaks.is_empty());

    let diff_clean = run_quorum(&["repro-probe", "--left", remapped_bin_str, "--right", remapped_bin_str]);
    assert!(
        diff_clean.status.success(),
        "repro-probe diff on identical remapped debuginfo bin must exit 0: stderr={}",
        String::from_utf8_lossy(&diff_clean.stderr)
    );

    // 3. Synthetic DWARF5 `.debug_line_str` non-canonical `/build/ci-worker-99/src/lib.rs` leak (where
    //    raw literal `findings` is empty!) MUST fail closed under both `--scan-only` and
    //    `--left/--right` with `.debug_line_str` attribution.
    let line_str_elf = work_dir.join("dwarf5_line_str_leak.elf");
    let line_str_elf_str = line_str_elf.to_str().expect("utf8 line_str_elf");
    fs::write(
        &line_str_elf,
        synthetic_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".debug_line_str", 1, b"/build/work/ok.rs\0/build/ci-worker-99/src/lib.rs\0"),
        ]),
    )
    .expect("write dwarf5_line_str_leak.elf");

    let scan_line_str = run_quorum(&["repro-probe", "--scan-only", line_str_elf_str]);
    assert_eq!(scan_line_str.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let line_str_report: EntropyScanReport =
        serde_json::from_slice(&scan_line_str.stdout).expect("parse dwarf5 scan report");
    assert!(!line_str_report.clean);
    assert!(line_str_report.findings.is_empty());
    assert_eq!(line_str_report.dwarf_string_path_leaks.len(), 1);
    assert_eq!(line_str_report.dwarf_string_path_leaks[0].section_name, ".debug_line_str");
    assert_eq!(line_str_report.dwarf_string_path_leaks[0].matched_prefix, "/build/");
    assert_eq!(line_str_report.dwarf_string_path_leaks[0].leaked_path, "/build/ci-worker-99/src/lib.rs");

    let diff_line_str = run_quorum(&["repro-probe", "--left", line_str_elf_str, "--right", line_str_elf_str]);
    assert_eq!(diff_line_str.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let diff_line_str_report: ReproDiffReport =
        serde_json::from_slice(&diff_line_str.stdout).expect("parse dwarf5 diff report");
    assert!(diff_line_str_report.identical);
    assert!(diff_line_str_report.entropy_leaks.is_empty());
    assert_eq!(diff_line_str_report.dwarf_string_path_leaks.len(), 1);
    assert_eq!(diff_line_str_report.dwarf_string_path_leaks[0].section_name, ".debug_line_str");
}

fn synthetic_macho64_le(filetype: u32, commands: &[Vec<u8>], body: &[u8]) -> Vec<u8> {
    let sizeofcmds: usize = commands.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(32 + sizeofcmds + body.len());
    out.extend_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]); // MH_MAGIC_64 LE
    out.extend_from_slice(&0x0100_000Cu32.to_le_bytes()); // CPU_TYPE_ARM64
    out.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
    out.extend_from_slice(&filetype.to_le_bytes());
    out.extend_from_slice(&u32::try_from(commands.len()).expect("u32 ncmds").to_le_bytes());
    out.extend_from_slice(&u32::try_from(sizeofcmds).expect("u32 sizeofcmds").to_le_bytes());
    out.extend_from_slice(&0x0020_0085u32.to_le_bytes()); // flags
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    for cmd in commands {
        out.extend_from_slice(cmd);
    }
    out.extend_from_slice(body);
    out
}

fn synthetic_macho_lc_uuid(uuid: [u8; 16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(24);
    out.extend_from_slice(&0x1Bu32.to_le_bytes()); // LC_UUID
    out.extend_from_slice(&24u32.to_le_bytes()); // cmdsize
    out.extend_from_slice(&uuid);
    out
}

fn synthetic_macho_lc_code_signature(dataoff: u32, datasize: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&0x1Du32.to_le_bytes()); // LC_CODE_SIGNATURE
    out.extend_from_slice(&16u32.to_le_bytes()); // cmdsize
    out.extend_from_slice(&dataoff.to_le_bytes());
    out.extend_from_slice(&datasize.to_le_bytes());
    out
}

#[test]
fn end_to_end_canonicalize_macho_normalizes_uuid_preserves_permissions_and_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let raw_a = dir.path().join("darwin_app_a");
    let raw_b = dir.path().join("darwin_app_b");

    let img_a = synthetic_macho64_le(
        2, // MH_EXECUTE
        &[synthetic_macho_lc_uuid([0x11; 16])],
        b"\xd6\x5f\x03\xc0arm64-darwin-payload",
    );
    let img_b = synthetic_macho64_le(
        2, // MH_EXECUTE
        &[synthetic_macho_lc_uuid([0x22; 16])],
        b"\xd6\x5f\x03\xc0arm64-darwin-payload",
    );
    fs::write(&raw_a, &img_a).expect("write raw_a");
    fs::write(&raw_b, &img_b).expect("write raw_b");

    // Apply executable permissions copied from the test binary itself (portable, zero std::os::unix).
    let exec_perms = fs::metadata(bin_path()).expect("stat bin").permissions();
    fs::set_permissions(&raw_a, exec_perms).expect("set exec perms on raw_a");
    let expected_perms = fs::metadata(&raw_a).expect("stat raw_a").permissions();

    // 1. Canonicalize both Mach-O 64-bit LE binaries via CLI.
    let canon_a = dir.path().join("darwin_app_canon_a");
    let canon_b = dir.path().join("darwin_app_canon_b");
    let out_a = run_quorum(&[
        "canonicalize-macho",
        "--input",
        raw_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert!(out_a.status.success(), "canonicalize-macho a stderr={}", String::from_utf8_lossy(&out_a.stderr));
    let rep_a: MachOCanonicalizeReport = serde_json::from_slice(&out_a.stdout).expect("parse rep_a");
    assert_eq!(rep_a.schema, MACHO_CANONICALIZE_SCHEMA_V1);
    assert!(rep_a.changed);
    assert!(rep_a.uuid_present);
    assert!(rep_a.uuid_normalized);
    assert_eq!(rep_a.load_command_count, 1);
    assert_eq!(rep_a.original_uuid_hex.as_deref(), Some("11111111111111111111111111111111"));

    let out_b = run_quorum(&[
        "canonicalize-macho",
        "--input",
        raw_b.to_str().expect("utf8"),
        "--output",
        canon_b.to_str().expect("utf8"),
    ]);
    assert!(out_b.status.success(), "canonicalize-macho b stderr={}", String::from_utf8_lossy(&out_b.stderr));
    let rep_b: MachOCanonicalizeReport = serde_json::from_slice(&out_b.stdout).expect("parse rep_b");
    assert_eq!(rep_b.original_uuid_hex.as_deref(), Some("22222222222222222222222222222222"));

    // 2. Outputs MUST be 100% byte-identical and preserve executable permissions.
    assert_eq!(rep_a.output_blake3, rep_b.output_blake3);
    assert_eq!(rep_a.canonical_uuid_hex, rep_b.canonical_uuid_hex);
    assert_eq!(fs::read(&canon_a).expect("read canon_a"), fs::read(&canon_b).expect("read canon_b"));
    assert_eq!(fs::metadata(&canon_a).expect("stat canon_a").permissions(), expected_perms);

    // 3. Pass-2 idempotence on canonicalized Mach-O binary.
    let canon_second = dir.path().join("darwin_app_canon_second");
    let out_second = run_quorum(&[
        "canonicalize-macho",
        "--input",
        canon_a.to_str().expect("utf8"),
        "--output",
        canon_second.to_str().expect("utf8"),
    ]);
    assert!(out_second.status.success());
    let rep_second: MachOCanonicalizeReport = serde_json::from_slice(&out_second.stdout).expect("parse rep_second");
    assert!(!rep_second.changed);
    assert!(rep_second.uuid_present);
    assert!(!rep_second.uuid_normalized);
    assert_eq!(rep_second.input_blake3, rep_second.output_blake3);
    assert_eq!(rep_second.original_uuid_hex, rep_second.canonical_uuid_hex);

    // 4. Relocatable MH_OBJECT without LC_UUID passes through untouched.
    let raw_obj = dir.path().join("unit.o");
    let canon_obj = dir.path().join("unit_canon.o");
    fs::write(&raw_obj, synthetic_macho64_le(1, &[], b"macho-relocatable")).expect("write obj");
    let out_obj = run_quorum(&[
        "canonicalize-macho",
        "--input",
        raw_obj.to_str().expect("utf8"),
        "--output",
        canon_obj.to_str().expect("utf8"),
    ]);
    assert!(
        out_obj.status.success(),
        "canonicalize-macho obj stderr={}",
        String::from_utf8_lossy(&out_obj.stderr)
    );
    let rep_obj: MachOCanonicalizeReport = serde_json::from_slice(&out_obj.stdout).expect("parse rep_obj");
    assert!(!rep_obj.changed);
    assert!(!rep_obj.uuid_present);
    assert!(!rep_obj.uuid_normalized);
    assert_eq!(rep_obj.original_uuid_hex, None);
    assert_eq!(rep_obj.canonical_uuid_hex, None);
    assert_eq!(fs::read(&raw_obj).expect("read obj"), fs::read(&canon_obj).expect("read canon_obj"));

    // 5. Fail-closed on LC_CODE_SIGNATURE, non-Mach-O, noclobber, and missing args.
    let signed_in = dir.path().join("signed_app");
    let signed_out = dir.path().join("signed_app_out");
    fs::write(
        &signed_in,
        synthetic_macho64_le(
            2,
            &[
                synthetic_macho_lc_uuid([0x33; 16]),
                synthetic_macho_lc_code_signature(96, 32),
            ],
            b"signed-darwin-payload",
        ),
    )
    .expect("write signed_in");
    let signed_res = run_quorum(&[
        "canonicalize-macho",
        "--input",
        signed_in.to_str().expect("utf8"),
        "--output",
        signed_out.to_str().expect("utf8"),
    ]);
    assert_eq!(signed_res.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&signed_res.stderr).contains("macho-canonicalize-code-signed-binary-unsupported"),
        "expected code-signed rejection: stderr={}",
        String::from_utf8_lossy(&signed_res.stderr)
    );
    assert!(!signed_out.exists());

    let non_macho = dir.path().join("not_macho.elf");
    let non_macho_out = dir.path().join("not_macho_out");
    fs::write(&non_macho, synthetic_elf64_le(&[(".text", 1, &[0x90, 0xc3])])).expect("write elf");
    let non_macho_res = run_quorum(&[
        "canonicalize-macho",
        "--input",
        non_macho.to_str().expect("utf8"),
        "--output",
        non_macho_out.to_str().expect("utf8"),
    ]);
    assert_eq!(non_macho_res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&non_macho_res.stderr).contains("macho-canonicalize-not-macho64-le"));
    assert!(!non_macho_out.exists());

    let clobber = run_quorum(&[
        "canonicalize-macho",
        "--input",
        raw_a.to_str().expect("utf8"),
        "--output",
        canon_a.to_str().expect("utf8"),
    ]);
    assert_eq!(clobber.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&clobber.stderr).contains("already-exists"));

    let bad_usage = run_quorum(&["canonicalize-macho", "--input", raw_a.to_str().expect("utf8")]);
    assert_eq!(bad_usage.status.code(), Some(EXIT_USAGE));
}

#[test]
fn end_to_end_repro_probe_detects_compressed_dwarf_sections_on_real_rustc_binary() {
    let rustc_path = find_executable_in_path("rustc");
    let dir = tempfile::tempdir().expect("tempdir");
    let work_dir = dir.path().join("compressed-dwarf-work");
    fs::create_dir_all(&work_dir).expect("create work_dir");
    let src_path = work_dir.join("main.rs");
    fs::write(
        &src_path,
        concat!(
            "#[inline(never)]\n",
            "fn value() -> u32 { 71 }\n",
            "fn main() { println!(\"mantle-compressed-dwarf:{}\", value()); }\n",
        ),
    )
    .expect("write main.rs");

    let work_str = work_dir.to_str().expect("utf8 work_dir");
    let src_str = src_path.to_str().expect("utf8 src_path");
    let remap_arg = format!("--remap-path-prefix={work_str}=/build/work");

    let bin_a = work_dir.join("compressed_bin_a");
    let bin_a_str = bin_a.to_str().expect("utf8 bin_a");
    let compile_a = Command::new(&rustc_path)
        .current_dir(&work_dir)
        .args([
            "--crate-name",
            "compressed_dwarf_demo",
            "--crate-type",
            "bin",
            "-C",
            "debuginfo=2",
            "-C",
            "link-arg=-Wl,--compress-debug-sections=zlib",
            "-C",
            "link-arg=-Wl,--build-id=0x1111111111111111111111111111111111111111",
            &remap_arg,
            "-o",
            bin_a_str,
            src_str,
        ])
        .output()
        .expect("compile compressed debuginfo binary a");
    assert!(compile_a.status.success(), "compile a failed: {}", String::from_utf8_lossy(&compile_a.stderr));

    // 1. `repro-probe --scan-only` MUST surface `.debug_str` in `compressed_dwarf_sections` instead of
    //    silently hiding compressed DWARF sections!
    let scan_out = run_quorum(&["repro-probe", "--scan-only", bin_a_str]);
    assert!(
        scan_out.status.success(),
        "repro-probe --scan-only on clean compressed debuginfo bin should exit 0: code={:?} stdout={} stderr={}",
        scan_out.status.code(),
        String::from_utf8_lossy(&scan_out.stdout),
        String::from_utf8_lossy(&scan_out.stderr)
    );
    let scan_report: EntropyScanReport = serde_json::from_slice(&scan_out.stdout).expect("parse EntropyScanReport");
    assert!(scan_report.clean);
    assert!(
        scan_report.compressed_dwarf_sections.iter().any(|sec| sec == ".debug_str"),
        "expected `.debug_str` in compressed_dwarf_sections: {:?}",
        scan_report.compressed_dwarf_sections
    );

    // 2. Identical diff surfaces `compressed_dwarf_sections`.
    let identical_diff_out = run_quorum(&["repro-probe", "--left", bin_a_str, "--right", bin_a_str]);
    assert!(identical_diff_out.status.success());
    let identical_diff: ReproDiffReport =
        serde_json::from_slice(&identical_diff_out.stdout).expect("parse identical ReproDiffReport");
    assert!(identical_diff.identical);
    assert!(identical_diff.compressed_dwarf_sections.iter().any(|sec| sec == ".debug_str"));

    // 3. Divergent diff (different build-ID) surfaces BOTH `compressed_dwarf_sections` AND a structured
    //    compressed-DWARF `DivergenceFinding`.
    let bin_b = work_dir.join("compressed_bin_b");
    let bin_b_str = bin_b.to_str().expect("utf8 bin_b");
    let compile_b = Command::new(&rustc_path)
        .current_dir(&work_dir)
        .args([
            "--crate-name",
            "compressed_dwarf_demo",
            "--crate-type",
            "bin",
            "-C",
            "debuginfo=2",
            "-C",
            "link-arg=-Wl,--compress-debug-sections=zlib",
            "-C",
            "link-arg=-Wl,--build-id=0x2222222222222222222222222222222222222222",
            &remap_arg,
            "-o",
            bin_b_str,
            src_str,
        ])
        .output()
        .expect("compile compressed debuginfo binary b");
    assert!(compile_b.status.success(), "compile b failed: {}", String::from_utf8_lossy(&compile_b.stderr));

    let div_diff_out = run_quorum(&["repro-probe", "--left", bin_a_str, "--right", bin_b_str]);
    assert_eq!(div_diff_out.status.code(), Some(EXIT_REPRODUCIBILITY_DIVERGENCE));
    let div_diff: ReproDiffReport = serde_json::from_slice(&div_diff_out.stdout).expect("parse div ReproDiffReport");
    assert!(!div_diff.identical);
    assert!(div_diff.compressed_dwarf_sections.iter().any(|sec| sec == ".debug_str"));
    assert!(
        div_diff.findings.iter().any(|f| {
            f.category == DivergenceCategory::DebugInfoDivergence
                && f.summary.contains("compressed DWARF string section(s) present")
                && f.summary.contains(".debug_str")
        }),
        "expected structured compressed DWARF finding on divergent binary: {:?}",
        div_diff.findings
    );
}

#[test]
fn end_to_end_perturb_check_archives_plus_elf_leaves_unsigned_and_signed_macho_untouched() {
    let rustc_path = find_executable_in_path("rustc");
    let dir = tempfile::tempdir().expect("tempdir");

    // Compile a tiny portable Rust mock emitter (zero shell/python scripts) that copies a fixture
    // file into `-o <OUT>` so `perturb-check --canonicalize-archives --canonicalize-elf` can be
    // verified against BOTH unsigned and code-signed Mach-O 64-bit LE artifacts.
    let emitter_src = dir.path().join("emit_fixture.rs");
    let emitter_bin = dir.path().join("emit_fixture");
    fs::write(
        &emitter_src,
        concat!(
            "fn main() {\n",
            "    let args: Vec<String> = std::env::args().collect();\n",
            "    let src = &args[1];\n",
            "    let out = &args[2];\n",
            "    let bytes = std::fs::read(src).expect(\"read fixture\");\n",
            "    std::fs::write(out, bytes).expect(\"write output\");\n",
            "}\n",
        ),
    )
    .expect("write emit_fixture.rs");
    let compile_emitter = Command::new(&rustc_path)
        .args([
            "--crate-name",
            "emit_fixture",
            "-o",
            emitter_bin.to_str().expect("utf8 emitter_bin"),
            emitter_src.to_str().expect("utf8 emitter_src"),
        ])
        .output()
        .expect("compile emit_fixture");
    assert!(
        compile_emitter.status.success(),
        "compile emit_fixture failed: {}",
        String::from_utf8_lossy(&compile_emitter.stderr)
    );

    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).expect("create src_dir");

    // 1. Unsigned Mach-O 64-bit LE with LC_UUID (plus "ustar\0" at offset 257).
    let mut unsigned_macho = synthetic_macho64_le(2, &[synthetic_macho_lc_uuid([0x11; 16])], b"darwin-arm64");
    unsigned_macho.resize(512, 0);
    unsigned_macho[257..263].copy_from_slice(b"ustar\0");
    let unsigned_blake3 = blake3::hash(&unsigned_macho).to_hex().to_string();
    fs::write(src_dir.join("unsigned.macho"), &unsigned_macho).expect("write unsigned.macho");

    // 2. Code-signed Mach-O 64-bit LE with LC_UUID + LC_CODE_SIGNATURE (0x1D).
    let signed_macho = synthetic_macho64_le(
        2,
        &[
            synthetic_macho_lc_uuid([0x22; 16]),
            synthetic_macho_lc_code_signature(96, 32),
        ],
        b"signed-darwin-arm64-payload-padding",
    );
    let signed_blake3 = blake3::hash(&signed_macho).to_hex().to_string();
    fs::write(src_dir.join("signed.macho"), &signed_macho).expect("write signed.macho");

    for (fixture_name, expected_blake3) in [("unsigned.macho", &unsigned_blake3), ("signed.macho", &signed_blake3)] {
        let src_placeholder = format!("{{SRC}}/{fixture_name}");
        let out = run_quorum(&[
            "perturb-check",
            "--source-dir",
            src_dir.to_str().expect("utf8 src_dir"),
            "--compiler",
            emitter_bin.to_str().expect("utf8 emitter_bin"),
            "--output-name",
            "out.macho",
            "--canonicalize-archives",
            "--canonicalize-elf",
            "--no-canonical-sandbox",
            "--",
            &src_placeholder,
            "{OUT}/out.macho",
        ]);
        assert!(
            out.status.success(),
            "perturb-check --canonicalize-archives --canonicalize-elf must pass through {fixture_name} untouched: code={:?} stdout={} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let report: PerturbCheckReport = serde_json::from_slice(&out.stdout).expect("parse PerturbCheckReport");
        assert_eq!(report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
        assert!(report.canonicalize_archives_enabled);
        assert!(report.canonicalize_elf_enabled);
        assert_eq!(
            &report.artifact_a_blake3, expected_blake3,
            "{fixture_name} must NOT be mutated when Mach-O canonicalization is not opted in"
        );
        assert_eq!(
            &report.artifact_b_blake3, expected_blake3,
            "{fixture_name} must NOT be mutated when Mach-O canonicalization is not opted in"
        );
    }
}
