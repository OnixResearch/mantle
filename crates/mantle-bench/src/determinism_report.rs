#![forbid(unsafe_code)]

//! Fail-closed aggregator, SHA-256 fingerprinter, and GitHub-Markdown renderer for the
//! 6 Cross-OS Determinism & Post-POSIX Reproducibility proof duels (`mantle.vs-nix-duel.v1`
//! -> `mantle.determinism-proof-bundle.v1`).

use std::path::Path;
use std::process::ExitCode;

use serde::Deserialize;
use serde::Serialize;

use crate::vs_nix_report::DuelReceipt;
use crate::vs_nix_report::ReceiptCollectionSpec;
use crate::vs_nix_report::ReportCliSpec;
use crate::vs_nix_report::ScoreboardTableSpec;
use crate::vs_nix_report::compute_receipts_fingerprint;
use crate::vs_nix_report::geometric_mean;
use crate::vs_nix_report::load_receipts_from_dir;
use crate::vs_nix_report::order_validated_receipts;
use crate::vs_nix_report::render_duel_table_and_summaries;
use crate::vs_nix_report::round2;
use crate::vs_nix_report::run_report_cli;

/// Exact schema version emitted on the verified cross-OS determinism proof bundle JSON artifact.
pub const DETERMINISM_BUNDLE_SCHEMA_V1: &str = "mantle.determinism-proof-bundle.v1";

/// Canonical ordered list of all 6 mandatory cross-OS determinism proof duels (Duels 7..12).
pub const EXPECTED_DETERMINISM_DUEL_IDS: [&str; 6] = [
    "duel_7_cross_os_tree",
    "duel_8_binary_purity",
    "duel_9_perturbation_repro",
    "duel_10_nssa_npkg_unikernel",
    "duel_11_cross_os_quorum",
    "duel_12_cross_os_portability",
];

/// Verified aggregated cross-OS determinism proof bundle conforming to
/// `mantle.determinism-proof-bundle.v1`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeterminismProofBundle {
    pub schema: String,
    pub verdict: String,
    pub passed: bool,
    pub duels_passed: usize,
    pub duels_total: usize,
    pub all_duels_geometric_mean_factor: f64,
    pub content_fingerprint: String,
    pub duels: Vec<DuelReceipt>,
}

/// CLI entry point for `mantle-bench determinism-report`.
pub fn run_determinism_report_cli(args: &[String]) -> ExitCode {
    run_report_cli(
        args,
        ReportCliSpec {
            subcommand: "determinism-report",
            usage: "usage: mantle-bench determinism-report --input-dir <dir> [--out-json <bundle.json>] [--out-md <DETERMINISM_SCOREBOARD.md>]",
            bundle_label: "determinism proof bundle",
        },
        load_and_verify_dir,
        render_markdown,
    )
}

/// Loads all 6 expected determinism duel receipt JSON files from `input_dir`,
/// validates them fail-closed, and builds the verified [`DeterminismProofBundle`].
pub fn load_and_verify_dir(input_dir: &Path) -> Result<DeterminismProofBundle, String> {
    let receipts = load_receipts_from_dir(input_dir, &EXPECTED_DETERMINISM_DUEL_IDS, "determinism duel receipt(s)")?;
    build_determinism_bundle(receipts)
}

/// Validates a set of determinism duel receipts fail-closed, sorts them canonically,
/// computes the geometric mean proof factor and deterministic SHA-256 content
/// fingerprint, and returns a verified [`DeterminismProofBundle`].
pub fn build_determinism_bundle(receipts: Vec<DuelReceipt>) -> Result<DeterminismProofBundle, String> {
    let ordered = order_validated_receipts(
        receipts,
        ReceiptCollectionSpec {
            expected_ids: &EXPECTED_DETERMINISM_DUEL_IDS,
            unknown_scope: "expected determinism duels 7..12",
            duplicate_scope: "determinism proof inputs",
            missing_label: "determinism duel receipt(s)",
        },
        validate_determinism_metric_direction,
    )?;

    let all_factors: Vec<f64> = ordered.iter().map(|r| r.improvement_factor).collect();
    let all_duels_geometric_mean_factor = round2(geometric_mean(&all_factors)?);
    let content_fingerprint = compute_determinism_fingerprint(&ordered)?;

    Ok(DeterminismProofBundle {
        schema: DETERMINISM_BUNDLE_SCHEMA_V1.to_string(),
        verdict: "PASS".to_string(),
        passed: true,
        duels_passed: ordered.len(),
        duels_total: EXPECTED_DETERMINISM_DUEL_IDS.len(),
        all_duels_geometric_mean_factor,
        content_fingerprint,
        duels: ordered,
    })
}

fn validate_determinism_metric_direction(receipt: &DuelReceipt) -> Result<(), String> {
    if receipt.higher_is_better {
        if receipt.mantle_value <= 0.0 {
            return Err(format!(
                "duel '{}' has higher-is-better metric with non-positive mantle_value ({})",
                receipt.duel_id, receipt.mantle_value
            ));
        }
        if receipt.mantle_value < receipt.nix_value {
            return Err(format!(
                "duel '{}' regressed on higher-is-better metric (mantle={} < baseline={})",
                receipt.duel_id, receipt.mantle_value, receipt.nix_value
            ));
        }
    } else {
        // Lower-is-better determinism metrics (e.g., differing_bytes under hostile perturbation)
        // require a positive baseline divergence while permitting exact 0.0 for Mantle.
        if receipt.nix_value <= 0.0 {
            return Err(format!(
                "duel '{}' has lower-is-better metric with non-positive baseline nix_value ({})",
                receipt.duel_id, receipt.nix_value
            ));
        }
        if receipt.mantle_value > receipt.nix_value {
            return Err(format!(
                "duel '{}' regressed on lower-is-better metric (mantle={} > baseline={})",
                receipt.duel_id, receipt.mantle_value, receipt.nix_value
            ));
        }
    }
    Ok(())
}

/// Computes a deterministic domain-separated SHA-256 fingerprint over the canonically sorted
/// determinism duel receipts (independent of input ordering, whitespace, or JSON key order).
pub fn compute_determinism_fingerprint(ordered_receipts: &[DuelReceipt]) -> Result<String, String> {
    compute_receipts_fingerprint(DETERMINISM_BUNDLE_SCHEMA_V1, ordered_receipts)
}

/// Renders a clean GitHub-Markdown scoreboard table for the verified [`DeterminismProofBundle`].
pub fn render_markdown(bundle: &DeterminismProofBundle) -> String {
    let mut out = String::new();
    out.push_str("# Mantle Cross-OS Determinism & Post-POSIX Proof Scoreboard\n\n");
    out.push_str(&format!(
        "- **Verdict:** `{}` ({}/{} duels passed)\n",
        bundle.verdict, bundle.duels_passed, bundle.duels_total
    ));
    out.push_str(&format!(
        "- **All-6 Geometric Mean Proof Factor:** **{:.2}x**\n",
        bundle.all_duels_geometric_mean_factor
    ));
    out.push_str(&format!("- **Schema:** `{}`\n", bundle.schema));
    out.push_str(&format!("- **Content Fingerprint:** `{}`\n\n", bundle.content_fingerprint));

    render_duel_table_and_summaries(
        &mut out,
        &bundle.duels,
        ScoreboardTableSpec {
            start_num: 7,
            baseline_column: "Baseline",
            baseline_summary: "Baseline",
        },
        format_factor,
    );

    out
}

fn format_factor(duel: &DuelReceipt) -> String {
    let suffix = if !duel.higher_is_better && duel.mantle_value == 0.0 {
        " (0 drift)"
    } else if duel.nix_value == 0.0 {
        " (vs 0)"
    } else {
        ""
    };
    if duel.improvement_factor >= 100.0 {
        format!("{:.1}x{suffix}", duel.improvement_factor)
    } else {
        format!("{:.2}x{suffix}", duel.improvement_factor)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use serde_json::json;

    use super::*;
    use crate::vs_nix_report::DUEL_RECEIPT_SCHEMA_V1;
    use crate::vs_nix_report::Sha256;
    use crate::vs_nix_report::hex_lower;

    fn sample_determinism_receipts() -> Vec<DuelReceipt> {
        vec![
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_7_cross_os_tree".to_string(),
                title: "Canonical Cross-OS Tree Admission & 500-Permutation Invariance".to_string(),
                passed: true,
                nix_metric_label: "Nix cross-OS case/NFD/Windows-hazard admission gates".to_string(),
                nix_value: 0.0,
                mantle_metric_label: "Mantle verified hostile FS permutations (0 divergences)".to_string(),
                mantle_value: 500.0,
                unit: "verified_permutations".to_string(),
                higher_is_better: true,
                improvement_factor: 500.0,
                summary: "500/500 hostile FS permutations produced bit-identical digest with 100% hazard rejection"
                    .to_string(),
                reproduce_cmd: "nu proofs/duel_7_cross_os_tree.nu --release".to_string(),
                details: json!({"b": 2, "a": 1}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_8_binary_purity".to_string(),
                title: "Multi-OS Binary Purity Scrubber & Root-Cause Diffoscope".to_string(),
                passed: true,
                nix_metric_label: "Nix built-in multi-OS binary purity scrubbers".to_string(),
                nix_value: 0.0,
                mantle_metric_label: "Mantle verified executable/archive formats scrubbed bit-identical".to_string(),
                mantle_value: 5.0,
                unit: "verified_binary_formats".to_string(),
                higher_is_better: true,
                improvement_factor: 5.0,
                summary: "5/5 formats (ELF64, Mach-O64, PE64, ar/.rlib, WASM) scrubbed bit-identical".to_string(),
                reproduce_cmd: "nu proofs/duel_8_binary_purity.nu --release".to_string(),
                details: json!({"formats": 5}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_9_perturbation_repro".to_string(),
                title: "10-Axis Hostile Perturbation Double-Build Proof (Real rustc)".to_string(),
                passed: true,
                nix_metric_label: "Naive ambient rustc differing bytes under 10-axis perturbation".to_string(),
                nix_value: 256.0,
                mantle_metric_label: "Mantle deterministic build differing bytes under 10-axis perturbation"
                    .to_string(),
                mantle_value: 0.0,
                unit: "differing_bytes".to_string(),
                higher_is_better: false,
                improvement_factor: 256.0,
                summary: "Control naive rustc diverged by 256 bytes; Mantle produced 0 differing bytes".to_string(),
                reproduce_cmd: "nu proofs/duel_9_perturbation_repro.nu --release".to_string(),
                details: json!({"axes": 10, "control_diff_bytes": 256, "mantle_diff_bytes": 0}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_10_nssa_npkg_unikernel".to_string(),
                title: "Canonical NSSA IR, Zero-Path npkg & 4-Backend Deterministic Unikernel".to_string(),
                passed: true,
                nix_metric_label: "Nix alpha-equivalent IR / zero-path npkg / deterministic unikernel backends"
                    .to_string(),
                nix_value: 0.0,
                mantle_metric_label: "Mantle verified alpha-renamings + 4-platform unikernel invariance".to_string(),
                mantle_value: 100.0,
                unit: "verified_semantic_invariants".to_string(),
                higher_is_better: true,
                improvement_factor: 100.0,
                summary: "100/100 alpha-renamings and 4/4 unikernel host backends bit-identical".to_string(),
                reproduce_cmd: "nu proofs/duel_10_nssa_npkg_unikernel.nu --release".to_string(),
                details: json!({"alpha_renamings": 100, "unikernel_backends": 4}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_11_cross_os_quorum".to_string(),
                title: "Cryptographic Multi-OS Reproducibility Quorum & Divergence Forensics".to_string(),
                passed: true,
                nix_metric_label: "Nix built-in multi-OS cryptographic reproducibility quorum gates".to_string(),
                nix_value: 0.0,
                mantle_metric_label: "Mantle verified adversarial multi-OS quorum scenarios (0 bypasses)".to_string(),
                mantle_value: 100.0,
                unit: "verified_quorum_scenarios".to_string(),
                higher_is_better: true,
                improvement_factor: 100.0,
                summary: "100/100 adversarial multi-OS quorum scenarios verified with 0 Sybil or forgery bypasses"
                    .to_string(),
                reproduce_cmd: "nu proofs/duel_11_cross_os_quorum.nu --release".to_string(),
                details: json!({"scenarios": 100, "bypasses": 0}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_12_cross_os_portability".to_string(),
                title: "Cross-OS Portable -core Boundary Audit".to_string(),
                passed: true,
                nix_metric_label: "Nix OS-agnostic portable -core crates with zero host-OS leaks".to_string(),
                nix_value: 0.0,
                mantle_metric_label: "Mantle workspace *-core crates with 0 host-OS leaks".to_string(),
                mantle_value: 42.0,
                unit: "clean_portable_core_crates".to_string(),
                higher_is_better: true,
                improvement_factor: 42.0,
                summary: "42/42 workspace *-core crates across 287 files verified with 0 host-OS leaks".to_string(),
                reproduce_cmd: "nu proofs/duel_12_cross_os_portability.nu --release".to_string(),
                details: json!({"portable_core_crates_scanned": 42, "host_os_leak_count": 0}),
            },
        ]
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        let mut h_empty = Sha256::new();
        h_empty.update(b"");
        assert_eq!(hex_lower(&h_empty.finalize()), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");

        let mut h_abc = Sha256::new();
        h_abc.update(b"abc");
        assert_eq!(hex_lower(&h_abc.finalize()), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn happy_path_builds_determinism_bundle_and_renders_markdown() {
        let bundle =
            build_determinism_bundle(sample_determinism_receipts()).expect("valid 6-duel determinism bundle must pass");
        assert_eq!(bundle.schema, DETERMINISM_BUNDLE_SCHEMA_V1);
        assert_eq!(bundle.verdict, "PASS");
        assert!(bundle.passed);
        assert_eq!(bundle.duels_passed, 6);
        assert_eq!(bundle.duels_total, 6);
        assert!(bundle.all_duels_geometric_mean_factor > 1.0);
        assert!(bundle.content_fingerprint.starts_with("sha256:"));
        assert_eq!(bundle.content_fingerprint.len(), "sha256:".len() + 64);

        let md = render_markdown(&bundle);
        assert!(md.contains("# Mantle Cross-OS Determinism & Post-POSIX Proof Scoreboard"));
        assert!(md.contains("`PASS` (6/6 duels passed)"));
        assert!(md.contains("0 differing_bytes"));
        assert!(md.contains("(0 drift)"));
        assert!(md.contains(&bundle.content_fingerprint));
        for id in EXPECTED_DETERMINISM_DUEL_IDS {
            assert!(md.contains(id), "markdown missing {id}");
        }
    }

    #[test]
    fn missing_duel_rejected_fail_closed() {
        let mut receipts = sample_determinism_receipts();
        receipts.pop();
        let err = build_determinism_bundle(receipts).expect_err("5 duels must fail closed");
        assert!(err.contains("missing required determinism duel receipt(s)"));
        assert!(err.contains("duel_12_cross_os_portability"));
    }

    #[test]
    fn failed_duel_rejected_fail_closed() {
        let mut receipts = sample_determinism_receipts();
        receipts[3].passed = false;
        let err = build_determinism_bundle(receipts).expect_err("failed duel must fail closed");
        assert!(err.contains("duel_10_nssa_npkg_unikernel"));
        assert!(err.contains("passed=false"));
    }

    #[test]
    fn nan_infinite_and_non_positive_improvement_factor_rejected() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -3.0] {
            let mut receipts = sample_determinism_receipts();
            receipts[0].improvement_factor = bad;
            let err = build_determinism_bundle(receipts).expect_err("invalid improvement_factor must fail closed");
            assert!(err.contains("invalid improvement_factor"), "unexpected error: {err}");
        }
    }

    #[test]
    fn lower_is_better_zero_baseline_or_regression_rejected() {
        let mut zero_base = sample_determinism_receipts();
        zero_base[2].nix_value = 0.0;
        let err = build_determinism_bundle(zero_base).expect_err("zero baseline divergence must fail closed");
        assert!(err.contains("non-positive baseline nix_value"));

        let mut regressed = sample_determinism_receipts();
        regressed[2].mantle_value = 512.0;
        let err = build_determinism_bundle(regressed).expect_err("regressed mantle_value must fail closed");
        assert!(err.contains("regressed on lower-is-better metric"));
    }

    #[test]
    fn tampered_schema_unknown_and_duplicate_duels_rejected() {
        let mut wrong_schema = sample_determinism_receipts();
        wrong_schema[1].schema = "mantle.vs-nix-duel.v999".to_string();
        let err = build_determinism_bundle(wrong_schema).expect_err("wrong schema must fail closed");
        assert!(err.contains("invalid schema"));

        let mut unknown = sample_determinism_receipts();
        unknown[0].duel_id = "duel_1_devshell".to_string();
        let err = build_determinism_bundle(unknown).expect_err("non-determinism duel_id must fail closed");
        assert!(err.contains("unknown duel_id"));

        let mut dup = sample_determinism_receipts();
        let clone_first = dup[0].clone();
        dup.push(clone_first);
        let err = build_determinism_bundle(dup).expect_err("duplicate duel_id must fail closed");
        assert!(err.contains("duplicate duel_id"));
    }

    #[test]
    fn deterministic_fingerprint_is_order_invariant_and_tamper_sensitive() {
        let forward = sample_determinism_receipts();
        let mut reversed = forward.clone();
        reversed.reverse();
        reversed[5].details = json!({"a": 1, "b": 2});

        let b1 = build_determinism_bundle(forward).expect("forward bundle");
        let b2 = build_determinism_bundle(reversed).expect("reversed bundle");
        assert_eq!(b1.content_fingerprint, b2.content_fingerprint);

        let mut tampered = sample_determinism_receipts();
        tampered[2].nix_value = 257.0;
        let b3 = build_determinism_bundle(tampered).expect("tampered bundle");
        assert_ne!(b1.content_fingerprint, b3.content_fingerprint);
    }

    #[test]
    fn load_and_verify_dir_reads_receipts_and_rejects_filename_mismatch() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp_dir = std::env::temp_dir().join(format!("mantle-det-report-test-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&tmp_dir).expect("create temp test dir");

        let receipts = sample_determinism_receipts();
        for r in &receipts {
            let path = tmp_dir.join(format!("{}.json", r.duel_id));
            let body = serde_json::to_string_pretty(r).expect("serialize receipt");
            fs::write(&path, body).expect("write receipt");
        }

        let bundle = load_and_verify_dir(&tmp_dir).expect("directory load must succeed");
        assert_eq!(bundle.duels_passed, 6);

        let mut bad = receipts[0].clone();
        bad.duel_id = "duel_8_binary_purity".to_string();
        fs::write(tmp_dir.join("duel_7_cross_os_tree.json"), serde_json::to_string(&bad).expect("serialize bad"))
            .expect("overwrite bad receipt");
        let err = load_and_verify_dir(&tmp_dir).expect_err("filename mismatch must fail closed");
        assert!(err.contains("filename requires 'duel_7_cross_os_tree'"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cli_writes_verified_determinism_bundle_json_and_markdown() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp_dir = std::env::temp_dir().join(format!("mantle-det-cli-test-{}-{nonce}", std::process::id()));
        let input_dir = tmp_dir.join("results");
        fs::create_dir_all(&input_dir).expect("create input dir");

        for r in &sample_determinism_receipts() {
            let path = input_dir.join(format!("{}.json", r.duel_id));
            fs::write(&path, serde_json::to_string_pretty(r).expect("serialize")).expect("write");
        }

        let out_json = tmp_dir.join("out/determinism-proof-bundle.json");
        let out_md = tmp_dir.join("out/DETERMINISM_SCOREBOARD.md");
        let args = vec![
            "--input-dir".to_string(),
            input_dir.display().to_string(),
            "--out-json".to_string(),
            out_json.display().to_string(),
            "--out-md".to_string(),
            out_md.display().to_string(),
        ];

        assert_eq!(run_determinism_report_cli(&args), ExitCode::SUCCESS);

        let bundle_raw = fs::read_to_string(&out_json).expect("read out_json");
        let bundle: DeterminismProofBundle = serde_json::from_str(&bundle_raw).expect("parse out_json");
        assert_eq!(bundle.schema, DETERMINISM_BUNDLE_SCHEMA_V1);
        assert_eq!(bundle.duels_passed, 6);

        let md = fs::read_to_string(&out_md).expect("read out_md");
        assert!(md.contains(&bundle.content_fingerprint));
        assert!(md.contains("duel_12_cross_os_portability"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
