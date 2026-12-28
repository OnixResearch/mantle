#![forbid(unsafe_code)]

//! Fail-closed aggregator, SHA-256 fingerprinter, and GitHub-Markdown renderer for the
//! 6 Head-to-Head Mantle vs. Nix proof duels (`mantle.vs-nix-duel.v1` ->
//! `mantle.vs-nix-proof-bundle.v1`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Deserialize;
use serde::Serialize;

/// Exact schema version required on every individual duel receipt JSON file.
pub const DUEL_RECEIPT_SCHEMA_V1: &str = "mantle.vs-nix-duel.v1";

/// Exact schema version emitted on the verified proof bundle JSON artifact.
pub const PROOF_BUNDLE_SCHEMA_V1: &str = "mantle.vs-nix-proof-bundle.v1";

/// Hard upper bound on any single duel receipt JSON file size (4 MiB).
const MAX_RECEIPT_BYTES: u64 = 4 * 1024 * 1024;

/// Canonical ordered list of all 6 mandatory head-to-head proof duels.
pub const EXPECTED_DUEL_IDS: [&str; 6] = [
    "duel_1_devshell",
    "duel_2_abi_cutoff",
    "duel_3_fastcdc_bandwidth",
    "duel_4_composefs_cow",
    "duel_5_chaos_dst",
    "duel_6_tcb_security",
];

/// Individual duel receipt conforming to `mantle.vs-nix-duel.v1`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuelReceipt {
    pub schema: String,
    pub duel_id: String,
    pub title: String,
    pub passed: bool,
    pub nix_metric_label: String,
    pub nix_value: f64,
    pub mantle_metric_label: String,
    pub mantle_value: f64,
    pub unit: String,
    pub higher_is_better: bool,
    pub improvement_factor: f64,
    pub summary: String,
    pub reproduce_cmd: String,
    pub details: serde_json::Value,
}

/// Validated 20-byte (40 lowercase hex character) git commit revision stamped onto a proof bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedGitCommit {
    sha1_bytes: [u8; 20],
}

impl VerifiedGitCommit {
    /// Parse a full 40-character lowercase hexadecimal git commit SHA.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().as_bytes();
        if trimmed.len() != 40 {
            return None;
        }
        let mut sha1_bytes = [0u8; 20];
        for (i, pair) in trimmed.chunks_exact(2).enumerate() {
            let hi = decode_lower_hex_nibble(pair[0])?;
            let lo = decode_lower_hex_nibble(pair[1])?;
            sha1_bytes[i] = (hi << 4) | lo;
        }
        Some(Self { sha1_bytes })
    }
}

fn decode_lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

impl std::fmt::Display for VerifiedGitCommit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.sha1_bytes {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Serialize for VerifiedGitCommit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for VerifiedGitCommit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).ok_or_else(|| serde::de::Error::custom("expected 40-char lowercase hex git commit SHA"))
    }
}

/// Verified aggregated proof bundle conforming to `mantle.vs-nix-proof-bundle.v1`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofBundle {
    pub schema: String,
    pub verdict: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<VerifiedGitCommit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_tree_dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_utc: Option<String>,
    pub duels_passed: usize,
    pub duels_total: usize,
    pub quantitative_duel_ids: Vec<String>,
    pub geometric_mean_improvement_factor: f64,
    pub all_duels_geometric_mean_factor: f64,
    pub content_fingerprint: String,
    pub duels: Vec<DuelReceipt>,
}

pub(crate) struct ReportCliSpec<'a> {
    pub(crate) subcommand: &'a str,
    pub(crate) usage: &'a str,
    pub(crate) bundle_label: &'a str,
}

pub(crate) struct ReceiptCollectionSpec<'a> {
    pub(crate) expected_ids: &'a [&'a str],
    pub(crate) unknown_scope: &'a str,
    pub(crate) duplicate_scope: &'a str,
    pub(crate) missing_label: &'a str,
}

pub(crate) struct ScoreboardTableSpec<'a> {
    pub(crate) start_num: usize,
    pub(crate) baseline_column: &'a str,
    pub(crate) baseline_summary: &'a str,
}

/// CLI entry point for `mantle-bench prove-report`.
pub fn run_prove_report_cli(args: &[String]) -> ExitCode {
    run_report_cli(
        args,
        ReportCliSpec {
            subcommand: "prove-report",
            usage: "usage: mantle-bench prove-report --input-dir <dir> [--out-json <bundle.json>] [--out-md <SCOREBOARD.md>]",
            bundle_label: "proof bundle",
        },
        load_and_verify_dir_with_provenance,
        render_markdown,
    )
}

fn current_git_commit_sha(dir: &Path) -> Option<VerifiedGitCommit> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", "HEAD"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    VerifiedGitCommit::parse(&String::from_utf8_lossy(&out.stdout))
}

fn current_code_tree_dirty(dir: &Path) -> Option<bool> {
    let top = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !top.status.success() {
        return None;
    }
    let repo_root = String::from_utf8_lossy(&top.stdout).trim().to_string();
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args([
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--",
            ".",
            ":!proofs/results",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

fn format_epoch_rfc3339_utc(epoch_secs: u64) -> String {
    let mut rem_days = epoch_secs / 86_400;
    let day_secs = epoch_secs % 86_400;
    let mut year = 1970u64;
    loop {
        let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
        let year_days = if leap { 366 } else { 365 };
        if rem_days < year_days {
            let month_lengths = [
                31u64,
                if leap { 29 } else { 28 },
                31,
                30,
                31,
                30,
                31,
                31,
                30,
                31,
                30,
                31,
            ];
            let mut month = 1u64;
            for len in month_lengths {
                if rem_days < len {
                    break;
                }
                rem_days -= len;
                month += 1;
            }
            let day = rem_days + 1;
            let hour = day_secs / 3_600;
            let minute = (day_secs % 3_600) / 60;
            let second = day_secs % 60;
            return format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z");
        }
        rem_days -= year_days;
        year += 1;
    }
}

fn load_and_verify_dir_with_provenance(input_dir: &Path) -> Result<ProofBundle, String> {
    let mut bundle = load_and_verify_dir(input_dir)?;
    bundle.commit_sha = current_git_commit_sha(input_dir);
    bundle.code_tree_dirty = current_code_tree_dirty(input_dir);
    let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    bundle.timestamp_utc = Some(format_epoch_rfc3339_utc(now_secs));
    Ok(bundle)
}

pub(crate) fn run_report_cli<B, FLoad, FRender>(
    args: &[String],
    spec: ReportCliSpec<'_>,
    load: FLoad,
    render: FRender,
) -> ExitCode
where
    B: Serialize,
    FLoad: FnOnce(&Path) -> Result<B, String>,
    FRender: FnOnce(&B) -> String,
{
    let mut input_dir: Option<PathBuf> = None;
    let mut out_json: Option<PathBuf> = None;
    let mut out_md: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--input-dir" if i + 1 < args.len() => {
                input_dir = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out-json" if i + 1 < args.len() => {
                out_json = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out-md" if i + 1 < args.len() => {
                out_md = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "-h" | "--help" => {
                eprintln!("{}", spec.usage);
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown or incomplete {} argument '{other}'", spec.subcommand);
                eprintln!("{}", spec.usage);
                return ExitCode::from(2);
            }
        }
    }

    let Some(input_dir) = input_dir else {
        eprintln!("error: --input-dir is required for {}", spec.subcommand);
        eprintln!("{}", spec.usage);
        return ExitCode::from(2);
    };

    let bundle = match load(&input_dir) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("error: {} verification failed: {err}", spec.subcommand);
            return ExitCode::from(1);
        }
    };

    let json = match serde_json::to_string_pretty(&bundle) {
        Ok(j) => format!("{j}\n"),
        Err(err) => {
            eprintln!("error: serialize {}: {err}", spec.bundle_label);
            return ExitCode::from(1);
        }
    };
    let md = render(&bundle);

    if let Some(json_path) = &out_json
        && let Err(err) = write_file_with_parents(json_path, &json)
    {
        eprintln!("error: write '{}': {err}", json_path.display());
        return ExitCode::from(1);
    }
    if let Some(md_path) = &out_md
        && let Err(err) = write_file_with_parents(md_path, &md)
    {
        eprintln!("error: write '{}': {err}", md_path.display());
        return ExitCode::from(1);
    }

    print!("{md}");
    ExitCode::SUCCESS
}

fn write_file_with_parents(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| format!("create parent dir '{}': {err}", parent.display()))?;
    }
    fs::write(path, content).map_err(|err| err.to_string())
}

/// Loads all 6 expected duel receipt JSON files from `input_dir`, validates them fail-closed,
/// and builds the verified [`ProofBundle`].
pub fn load_and_verify_dir(input_dir: &Path) -> Result<ProofBundle, String> {
    let receipts = load_receipts_from_dir(input_dir, &EXPECTED_DUEL_IDS, "duel receipt(s)")?;
    build_proof_bundle(receipts)
}

pub(crate) fn load_receipts_from_dir(
    input_dir: &Path,
    expected_ids: &[&str],
    missing_label: &str,
) -> Result<Vec<DuelReceipt>, String> {
    if !input_dir.is_dir() {
        return Err(format!("input directory '{}' does not exist or is not a directory", input_dir.display()));
    }

    let mut receipts = Vec::with_capacity(expected_ids.len());
    let mut missing = Vec::new();

    for &expected_id in expected_ids {
        let receipt_path = input_dir.join(format!("{expected_id}.json"));
        let meta = match fs::metadata(&receipt_path) {
            Ok(m) => m,
            Err(_) => {
                missing.push(expected_id);
                continue;
            }
        };
        if !meta.is_file() {
            return Err(format!("receipt path '{}' is not a regular file", receipt_path.display()));
        }
        if meta.len() > MAX_RECEIPT_BYTES {
            return Err(format!(
                "receipt '{}' exceeds maximum allowed size of {MAX_RECEIPT_BYTES} bytes",
                receipt_path.display()
            ));
        }
        let raw = fs::read(&receipt_path).map_err(|err| format!("read '{}': {err}", receipt_path.display()))?;
        let receipt: DuelReceipt =
            serde_json::from_slice(&raw).map_err(|err| format!("parse '{}': {err}", receipt_path.display()))?;
        if receipt.duel_id != expected_id {
            return Err(format!(
                "receipt '{}' declares duel_id '{}' but filename requires '{expected_id}'",
                receipt_path.display(),
                receipt.duel_id
            ));
        }
        receipts.push(receipt);
    }

    if !missing.is_empty() {
        return Err(format!("missing required {missing_label}: {}", missing.join(", ")));
    }

    Ok(receipts)
}

/// Validates a set of duel receipts fail-closed, sorts them canonically, computes geometric
/// means and deterministic SHA-256 content fingerprint, and returns a verified [`ProofBundle`].
pub fn build_proof_bundle(receipts: Vec<DuelReceipt>) -> Result<ProofBundle, String> {
    let ordered = order_validated_receipts(
        receipts,
        ReceiptCollectionSpec {
            expected_ids: &EXPECTED_DUEL_IDS,
            unknown_scope: "expected 6 duels",
            duplicate_scope: "proof inputs",
            missing_label: "duel receipt(s)",
        },
        validate_vs_nix_metric_direction,
    )?;

    let quantitative: Vec<&DuelReceipt> = ordered.iter().filter(|r| r.nix_value > 0.0).collect();
    let quantitative_duel_ids: Vec<String> = quantitative.iter().map(|r| r.duel_id.clone()).collect();

    let quant_factors: Vec<f64> = if quantitative.is_empty() {
        ordered.iter().map(|r| r.improvement_factor).collect()
    } else {
        quantitative.iter().map(|r| r.improvement_factor).collect()
    };
    let all_factors: Vec<f64> = ordered.iter().map(|r| r.improvement_factor).collect();

    let geometric_mean_improvement_factor = round2(geometric_mean(&quant_factors)?);
    let all_duels_geometric_mean_factor = round2(geometric_mean(&all_factors)?);
    let content_fingerprint = compute_bundle_fingerprint(&ordered)?;

    Ok(ProofBundle {
        schema: PROOF_BUNDLE_SCHEMA_V1.to_string(),
        verdict: "PASS".to_string(),
        passed: true,
        commit_sha: None,
        code_tree_dirty: None,
        timestamp_utc: None,
        duels_passed: ordered.len(),
        duels_total: EXPECTED_DUEL_IDS.len(),
        quantitative_duel_ids,
        geometric_mean_improvement_factor,
        all_duels_geometric_mean_factor,
        content_fingerprint,
        duels: ordered,
    })
}

pub(crate) fn order_validated_receipts<F>(
    receipts: Vec<DuelReceipt>,
    spec: ReceiptCollectionSpec<'_>,
    validate_direction: F,
) -> Result<Vec<DuelReceipt>, String>
where
    F: Fn(&DuelReceipt) -> Result<(), String>,
{
    let expected_set: BTreeSet<&str> = spec.expected_ids.iter().copied().collect();
    let mut by_id: BTreeMap<String, DuelReceipt> = BTreeMap::new();

    for receipt in receipts {
        validate_common_receipt(&receipt, &expected_set, spec.unknown_scope)?;
        validate_direction(&receipt)?;
        if by_id.contains_key(&receipt.duel_id) {
            return Err(format!("duplicate duel_id '{}' in {}", receipt.duel_id, spec.duplicate_scope));
        }
        by_id.insert(receipt.duel_id.clone(), receipt);
    }

    let missing: Vec<&str> = spec.expected_ids.iter().copied().filter(|id| !by_id.contains_key(*id)).collect();
    if !missing.is_empty() {
        return Err(format!("missing required {}: {}", spec.missing_label, missing.join(", ")));
    }

    let mut ordered = Vec::with_capacity(spec.expected_ids.len());
    for &id in spec.expected_ids {
        if let Some(r) = by_id.remove(id) {
            ordered.push(r);
        }
    }
    Ok(ordered)
}

fn validate_common_receipt(
    receipt: &DuelReceipt,
    expected_set: &BTreeSet<&str>,
    unknown_scope: &str,
) -> Result<(), String> {
    if receipt.schema != DUEL_RECEIPT_SCHEMA_V1 {
        return Err(format!(
            "duel '{}' has invalid schema '{}' (expected '{DUEL_RECEIPT_SCHEMA_V1}')",
            receipt.duel_id, receipt.schema
        ));
    }
    if !expected_set.contains(receipt.duel_id.as_str()) {
        return Err(format!("unknown duel_id '{}' (not in {unknown_scope})", receipt.duel_id));
    }
    if !receipt.passed {
        return Err(format!("duel '{}' failed (passed=false): {}", receipt.duel_id, receipt.summary));
    }
    for (field, value) in [
        ("title", receipt.title.as_str()),
        ("nix_metric_label", receipt.nix_metric_label.as_str()),
        ("mantle_metric_label", receipt.mantle_metric_label.as_str()),
        ("unit", receipt.unit.as_str()),
        ("summary", receipt.summary.as_str()),
        ("reproduce_cmd", receipt.reproduce_cmd.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(format!("duel '{}' has empty required field '{field}'", receipt.duel_id));
        }
    }
    if !receipt.nix_value.is_finite() || receipt.nix_value < 0.0 {
        return Err(format!(
            "duel '{}' has invalid nix_value '{}' (must be finite and >= 0)",
            receipt.duel_id, receipt.nix_value
        ));
    }
    if !receipt.mantle_value.is_finite() || receipt.mantle_value < 0.0 {
        return Err(format!(
            "duel '{}' has invalid mantle_value '{}' (must be finite and >= 0)",
            receipt.duel_id, receipt.mantle_value
        ));
    }
    if !receipt.improvement_factor.is_finite() || receipt.improvement_factor <= 0.0 {
        return Err(format!(
            "duel '{}' has invalid improvement_factor '{}' (must be finite and > 0)",
            receipt.duel_id, receipt.improvement_factor
        ));
    }
    if !receipt.details.is_object() {
        return Err(format!("duel '{}' details field must be a JSON object", receipt.duel_id));
    }
    Ok(())
}

fn validate_vs_nix_metric_direction(receipt: &DuelReceipt) -> Result<(), String> {
    if !receipt.higher_is_better && (receipt.nix_value <= 0.0 || receipt.mantle_value <= 0.0) {
        return Err(format!(
            "duel '{}' has lower-is-better metric with non-positive value (nix={}, mantle={})",
            receipt.duel_id, receipt.nix_value, receipt.mantle_value
        ));
    }
    if receipt.higher_is_better && receipt.mantle_value <= 0.0 {
        return Err(format!(
            "duel '{}' has higher-is-better metric with non-positive mantle_value ({})",
            receipt.duel_id, receipt.mantle_value
        ));
    }
    Ok(())
}

pub(crate) fn geometric_mean(values: &[f64]) -> Result<f64, String> {
    if values.is_empty() {
        return Err("geometric mean requires at least one positive value".to_string());
    }
    let mut sum_ln = 0.0_f64;
    for &v in values {
        if !v.is_finite() || v <= 0.0 {
            return Err(format!("geometric mean received invalid value '{v}'"));
        }
        sum_ln += v.ln();
    }
    let gm = (sum_ln / (values.len() as f64)).exp();
    if !gm.is_finite() || gm <= 0.0 {
        return Err("geometric mean overflowed to non-finite value".to_string());
    }
    Ok(gm)
}

pub(crate) fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Computes a deterministic domain-separated SHA-256 fingerprint over the canonically sorted
/// duel receipts (independent of input file ordering, JSON whitespace, or JSON object key order).
pub fn compute_bundle_fingerprint(ordered_receipts: &[DuelReceipt]) -> Result<String, String> {
    compute_receipts_fingerprint(PROOF_BUNDLE_SCHEMA_V1, ordered_receipts)
}

pub(crate) fn compute_receipts_fingerprint(
    bundle_schema: &str,
    ordered_receipts: &[DuelReceipt],
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    hasher.update(bundle_schema.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(&(ordered_receipts.len() as u64).to_be_bytes());

    for receipt in ordered_receipts {
        let value = serde_json::to_value(receipt)
            .map_err(|err| format!("canonicalize receipt '{}': {err}", receipt.duel_id))?;
        let mut canonical = String::new();
        write_canonical_json(&value, &mut canonical)?;
        let bytes = canonical.as_bytes();
        hasher.update(&(bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }

    let digest = hasher.finalize();
    Ok(format!("sha256:{}", hex_lower(&digest)))
}

fn write_canonical_json(value: &serde_json::Value, out: &mut String) -> Result<(), String> {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
        serde_json::Value::String(s) => {
            let encoded = serde_json::to_string(s).map_err(|err| err.to_string())?;
            out.push_str(&encoded);
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out)?;
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            let mut sorted: Vec<(&str, &serde_json::Value)> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            sorted.sort_by(|a, b| a.0.cmp(b.0));
            out.push('{');
            for (idx, (k, v)) in sorted.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                let encoded_key = serde_json::to_string(k).map_err(|err| err.to_string())?;
                out.push_str(&encoded_key);
                out.push(':');
                write_canonical_json(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Renders a clean GitHub-Markdown scoreboard table for the verified [`ProofBundle`].
pub fn render_markdown(bundle: &ProofBundle) -> String {
    let mut out = String::new();
    out.push_str("# Mantle vs. Nix Head-to-Head Proof Scoreboard\n\n");
    out.push_str(&format!(
        "- **Verdict:** `{}` ({}/{} duels passed)\n",
        bundle.verdict, bundle.duels_passed, bundle.duels_total
    ));
    if let Some(sha) = &bundle.commit_sha {
        out.push_str(&format!("- **Commit:** `{sha}`\n"));
    }
    if let Some(dirty) = bundle.code_tree_dirty {
        out.push_str(&format!("- **Code Tree Clean:** `{}`\n", !dirty));
    }
    if let Some(ts) = &bundle.timestamp_utc {
        out.push_str(&format!("- **UTC:** `{ts}`\n"));
    }
    out.push_str(&format!(
        "- **Quantitative Head-to-Head Geometric Mean ({} duels with Nix > 0 baseline; excludes qualitative vs-0 counts):** **{:.2}x**\n",
        bundle.quantitative_duel_ids.len(),
        bundle.geometric_mean_improvement_factor
    ));
    out.push_str(&format!("- **Schema:** `{}`\n", bundle.schema));
    out.push_str(&format!("- **Content Fingerprint:** `{}`\n\n", bundle.content_fingerprint));

    render_duel_table_and_summaries(
        &mut out,
        &bundle.duels,
        ScoreboardTableSpec {
            start_num: 1,
            baseline_column: "Nix Baseline",
            baseline_summary: "Nix",
        },
        |duel| format_factor(duel.improvement_factor, duel.nix_value == 0.0),
    );

    out
}

pub(crate) fn render_duel_table_and_summaries(
    out: &mut String,
    duels: &[DuelReceipt],
    spec: ScoreboardTableSpec<'_>,
    format_factor_fn: impl Fn(&DuelReceipt) -> String,
) {
    out.push_str(&format!("| # | Duel | {} | Mantle | Factor | Verdict | Reproduce |\n", spec.baseline_column));
    out.push_str("|---:|---|---:|---:|---:|:---:|---|\n");

    for (idx, duel) in duels.iter().enumerate() {
        let duel_num = idx + spec.start_num;
        let baseline_fmt = format_metric(duel.nix_value, &duel.unit);
        let mantle_fmt = format_metric(duel.mantle_value, &duel.unit);
        let factor_fmt = format_factor_fn(duel);
        let verdict = if duel.passed { "PASS" } else { "FAIL" };
        out.push_str(&format!(
            "| {} | **{}** (`{}`) | {} | {} | **{}** | {} | `{}` |\n",
            duel_num,
            escape_md_cell(&duel.title),
            duel.duel_id,
            escape_md_cell(&baseline_fmt),
            escape_md_cell(&mantle_fmt),
            factor_fmt,
            verdict,
            escape_md_cell(&duel.reproduce_cmd),
        ));
    }

    out.push_str("\n## Duel Summaries\n\n");
    for (idx, duel) in duels.iter().enumerate() {
        let duel_num = idx + spec.start_num;
        out.push_str(&format!(
            "{}. **{}** (`{}`): {}  \n   - {}: {} (`{}`) | Mantle: {} (`{}`)  \n   - Reproduce: `{}`\n",
            duel_num,
            duel.title,
            duel.duel_id,
            duel.summary,
            spec.baseline_summary,
            format_metric(duel.nix_value, &duel.unit),
            duel.nix_metric_label,
            format_metric(duel.mantle_value, &duel.unit),
            duel.mantle_metric_label,
            duel.reproduce_cmd,
        ));
    }
}

fn format_metric(value: f64, unit: &str) -> String {
    if unit == "bytes" {
        if value >= 1024.0 * 1024.0 {
            return format!("{:.2} MiB ({:.0} B)", value / (1024.0 * 1024.0), value);
        }
        if value >= 1024.0 {
            return format!("{:.2} KiB ({:.0} B)", value / 1024.0, value);
        }
        return format!("{value:.0} B");
    }
    if (value - value.round()).abs() < 1e-9 && value.abs() < 1e15 {
        format!("{:.0} {unit}", value)
    } else if value < 1.0 {
        format!("{value:.3} {unit}")
    } else {
        format!("{value:.2} {unit}")
    }
}

fn format_factor(factor: f64, nix_zero: bool) -> String {
    if nix_zero {
        return format!("{factor:.0} (qualitative, Nix=0)");
    }
    if factor >= 100.0 {
        format!("{factor:.1}x")
    } else {
        format!("{factor:.2}x")
    }
}

fn escape_md_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation requiring zero external crates.
pub(crate) struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bits: 0,
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64).wrapping_mul(8));
        let mut offset = 0;

        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            offset += take;
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }

        while offset + 64 <= data.len() {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[offset..offset + 64]);
            self.compress(&block);
            offset += 64;
        }

        if offset < data.len() {
            let rem = data.len() - offset;
            self.buffer[..rem].copy_from_slice(&data[offset..]);
            self.buffer_len = rem;
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bits;
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            for byte in &mut self.buffer[self.buffer_len..] {
                *byte = 0;
            }
            let block = self.buffer;
            self.compress(&block);
            self.buffer = [0u8; 64];
            self.buffer_len = 0;
        } else {
            for byte in &mut self.buffer[self.buffer_len..56] {
                *byte = 0;
            }
        }

        self.buffer[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut digest = [0u8; 32];
        for (idx, word) in self.state.iter().enumerate() {
            digest[idx * 4..(idx + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            *slot = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;

        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(k_i).wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use serde_json::json;

    use super::*;

    fn sample_receipts() -> Vec<DuelReceipt> {
        vec![
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_1_devshell".to_string(),
                title: "Instant DevShell".to_string(),
                passed: true,
                nix_metric_label: "Nix devshell eval".to_string(),
                nix_value: 1000.0,
                mantle_metric_label: "Mantle L2 HotEvalDaemon".to_string(),
                mantle_value: 0.1,
                unit: "ms".to_string(),
                higher_is_better: false,
                improvement_factor: 10000.0,
                summary: "Warm devshell hit in 0.1ms vs 1000ms Nix eval".to_string(),
                reproduce_cmd: "nu proofs/duel_1_devshell.nu".to_string(),
                details: json!({"b": 2, "a": 1}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_2_abi_cutoff".to_string(),
                title: "ABI Early-Cutoff Rebuild".to_string(),
                passed: true,
                nix_metric_label: "Nix input-hash rebuild (24/24 crates)".to_string(),
                nix_value: 4800.0,
                mantle_metric_label: "Mantle L3 ABI cutoff (1/24 crates)".to_string(),
                mantle_value: 240.0,
                unit: "ms".to_string(),
                higher_is_better: false,
                improvement_factor: 20.0,
                summary: "Skipped 23/24 downstream crates on private-body edit".to_string(),
                reproduce_cmd: "nu proofs/duel_2_abi_cutoff.nu".to_string(),
                details: json!({"crates_total": 24, "mantle_recompiled": 1}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_3_fastcdc_bandwidth".to_string(),
                title: "FastCDC Binary Delta Bandwidth".to_string(),
                passed: true,
                nix_metric_label: "Nix NAR transfer bytes".to_string(),
                nix_value: 33_554_432.0,
                mantle_metric_label: "Mantle L5 FastCDC wire bytes".to_string(),
                mantle_value: 335_544.0,
                unit: "bytes".to_string(),
                higher_is_better: false,
                improvement_factor: 100.0,
                summary: "100x wire bandwidth reduction on 32 MiB patched binary".to_string(),
                reproduce_cmd: "nu proofs/duel_3_fastcdc_bandwidth.nu".to_string(),
                details: json!({"payload_mib": 32}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_4_composefs_cow".to_string(),
                title: "O(1) Composefs + CoW Materialization".to_string(),
                passed: true,
                nix_metric_label: "Full closure unpack (1,000 files)".to_string(),
                nix_value: 500.0,
                mantle_metric_label: "Mantle L4 Composefs mount plan".to_string(),
                mantle_value: 1.0,
                unit: "ms".to_string(),
                higher_is_better: false,
                improvement_factor: 500.0,
                summary: "Zero-copy O(1) mount plan vs full file unpack".to_string(),
                reproduce_cmd: "nu proofs/duel_4_composefs_cow.nu".to_string(),
                details: json!({"files": 1000}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_5_chaos_dst".to_string(),
                title: "Crash-Injection DST & SIGKILL Chaos".to_string(),
                passed: true,
                nix_metric_label: "Nix deterministic crash-injection DST seeds in CI".to_string(),
                nix_value: 0.0,
                mantle_metric_label: "Mantle verified crash-injection DST + chaos waves".to_string(),
                mantle_value: 1200.0,
                unit: "verified_crash_waves".to_string(),
                higher_is_better: true,
                improvement_factor: 1200.0,
                summary: "1,200 seeded crash waves with 0 torn reads or corrupt entries".to_string(),
                reproduce_cmd: "nu proofs/duel_5_chaos_dst.nu".to_string(),
                details: json!({"torn_reads": 0}),
            },
            DuelReceipt {
                schema: DUEL_RECEIPT_SCHEMA_V1.to_string(),
                duel_id: "duel_6_tcb_security".to_string(),
                title: "Live TCB & Security Scorecard".to_string(),
                passed: true,
                nix_metric_label: "Nix C++ daemon crates with forbid(unsafe_code)".to_string(),
                nix_value: 0.0,
                mantle_metric_label: "Mantle Rust crate roots with forbid(unsafe_code)".to_string(),
                mantle_value: 59.0,
                unit: "forbid_unsafe_crates".to_string(),
                higher_is_better: true,
                improvement_factor: 59.0,
                summary: "59 forbid(unsafe_code) crate roots, 31/31 TCB ratchets, 0 Nix bench calls".to_string(),
                reproduce_cmd: "nu proofs/duel_6_tcb_security.nu".to_string(),
                details: json!({"tcb_ratchet_gates": 31}),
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

        let mut h_448 = Sha256::new();
        h_448.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(hex_lower(&h_448.finalize()), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
    }

    #[test]
    fn happy_path_builds_bundle_and_renders_markdown() {
        let bundle = build_proof_bundle(sample_receipts()).expect("valid 6-duel bundle must pass");
        assert_eq!(bundle.schema, PROOF_BUNDLE_SCHEMA_V1);
        assert_eq!(bundle.verdict, "PASS");
        assert!(bundle.passed);
        assert_eq!(bundle.duels_passed, 6);
        assert_eq!(bundle.duels_total, 6);
        assert_eq!(bundle.quantitative_duel_ids.len(), 4);
        // Quantitative geometric mean of [10000, 20, 100, 500] = (10^10)^(1/4) = 316.23
        assert!((bundle.geometric_mean_improvement_factor - 316.23).abs() < 0.01);
        assert!(bundle.content_fingerprint.starts_with("sha256:"));
        assert_eq!(bundle.content_fingerprint.len(), "sha256:".len() + 64);

        let md = render_markdown(&bundle);
        assert!(md.contains("# Mantle vs. Nix Head-to-Head Proof Scoreboard"));
        assert!(md.contains("`PASS` (6/6 duels passed)"));
        assert!(md.contains("316.23x"));
        assert!(md.contains(&bundle.content_fingerprint));
        for id in EXPECTED_DUEL_IDS {
            assert!(md.contains(id), "markdown missing {id}");
        }
    }

    #[test]
    fn missing_duel_rejected_fail_closed() {
        let mut receipts = sample_receipts();
        receipts.pop();
        let err = build_proof_bundle(receipts).expect_err("5 duels must fail closed");
        assert!(err.contains("missing required duel receipt(s)"));
        assert!(err.contains("duel_6_tcb_security"));
    }

    #[test]
    fn failed_duel_rejected_fail_closed() {
        let mut receipts = sample_receipts();
        receipts[2].passed = false;
        let err = build_proof_bundle(receipts).expect_err("failed duel must fail closed");
        assert!(err.contains("duel_3_fastcdc_bandwidth"));
        assert!(err.contains("passed=false"));
    }

    #[test]
    fn nan_infinite_and_non_positive_improvement_factor_rejected() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -4.5] {
            let mut receipts = sample_receipts();
            receipts[0].improvement_factor = bad;
            let err = build_proof_bundle(receipts).expect_err("invalid improvement_factor must fail closed");
            assert!(err.contains("invalid improvement_factor"), "unexpected error: {err}");
        }
    }

    #[test]
    fn tampered_schema_unknown_and_duplicate_duels_rejected() {
        let mut wrong_schema = sample_receipts();
        wrong_schema[1].schema = "mantle.vs-nix-duel.v999".to_string();
        let err = build_proof_bundle(wrong_schema).expect_err("wrong schema must fail closed");
        assert!(err.contains("invalid schema"));

        let mut unknown = sample_receipts();
        unknown[0].duel_id = "duel_99_bogus".to_string();
        let err = build_proof_bundle(unknown).expect_err("unknown duel_id must fail closed");
        assert!(err.contains("unknown duel_id"));

        let mut dup = sample_receipts();
        let clone_first = dup[0].clone();
        dup.push(clone_first);
        let err = build_proof_bundle(dup).expect_err("duplicate duel_id must fail closed");
        assert!(err.contains("duplicate duel_id"));
    }

    #[test]
    fn deterministic_fingerprint_is_order_invariant_and_tamper_sensitive() {
        let forward = sample_receipts();
        let mut reversed = forward.clone();
        reversed.reverse();
        // Flip key insertion order in details JSON object on duel_1.
        reversed[5].details = json!({"a": 1, "b": 2});

        let b1 = build_proof_bundle(forward).expect("forward bundle");
        let b2 = build_proof_bundle(reversed).expect("reversed bundle");
        assert_eq!(b1.content_fingerprint, b2.content_fingerprint);

        let mut tampered = sample_receipts();
        tampered[0].mantle_value = 0.11;
        let b3 = build_proof_bundle(tampered).expect("tampered bundle");
        assert_ne!(b1.content_fingerprint, b3.content_fingerprint);
    }

    #[test]
    fn load_and_verify_dir_reads_receipts_and_rejects_filename_mismatch() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp_dir = std::env::temp_dir().join(format!("mantle-vs-nix-report-test-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&tmp_dir).expect("create temp test dir");

        let receipts = sample_receipts();
        for r in &receipts {
            let path = tmp_dir.join(format!("{}.json", r.duel_id));
            let body = serde_json::to_string_pretty(r).expect("serialize receipt");
            fs::write(&path, body).expect("write receipt");
        }

        let bundle = load_and_verify_dir(&tmp_dir).expect("directory load must succeed");
        assert_eq!(bundle.duels_passed, 6);

        // Tamper filename -> duel_id mismatch must fail closed.
        let mut bad = receipts[0].clone();
        bad.duel_id = "duel_2_abi_cutoff".to_string();
        fs::write(tmp_dir.join("duel_1_devshell.json"), serde_json::to_string(&bad).expect("serialize bad"))
            .expect("overwrite bad receipt");
        let err = load_and_verify_dir(&tmp_dir).expect_err("filename mismatch must fail closed");
        assert!(err.contains("filename requires 'duel_1_devshell'"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cli_writes_verified_bundle_json_and_markdown_scoreboard() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp_dir = std::env::temp_dir().join(format!("mantle-vs-nix-cli-test-{}-{nonce}", std::process::id()));
        let input_dir = tmp_dir.join("results");
        fs::create_dir_all(&input_dir).expect("create input dir");

        for r in &sample_receipts() {
            let path = input_dir.join(format!("{}.json", r.duel_id));
            fs::write(&path, serde_json::to_string_pretty(r).expect("serialize")).expect("write");
        }

        let out_json = tmp_dir.join("out/v5-proof-bundle.json");
        let out_md = tmp_dir.join("out/SCOREBOARD.md");
        let args = vec![
            "--input-dir".to_string(),
            input_dir.display().to_string(),
            "--out-json".to_string(),
            out_json.display().to_string(),
            "--out-md".to_string(),
            out_md.display().to_string(),
        ];

        assert_eq!(run_prove_report_cli(&args), ExitCode::SUCCESS);

        let bundle_raw = fs::read_to_string(&out_json).expect("read out_json");
        let bundle: ProofBundle = serde_json::from_str(&bundle_raw).expect("parse out_json");
        assert_eq!(bundle.schema, PROOF_BUNDLE_SCHEMA_V1);
        assert_eq!(bundle.duels_passed, 6);

        let md = fs::read_to_string(&out_md).expect("read out_md");
        assert!(md.contains(&bundle.content_fingerprint));
        assert!(md.contains("duel_6_tcb_security"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn verified_git_commit_parse_and_serde_roundtrip() {
        let valid_hex = "f506eb3ee1bf7f5b5fc7a0d6b862a64e9763d24d";
        let commit = VerifiedGitCommit::parse(&format!("{valid_hex}\n")).expect("valid 40-char sha");
        assert_eq!(commit.to_string(), valid_hex);
        let encoded = serde_json::to_string(&commit).expect("serialize commit");
        assert_eq!(encoded, format!("\"{valid_hex}\""));
        let decoded: VerifiedGitCommit = serde_json::from_str(&encoded).expect("deserialize commit");
        assert_eq!(decoded, commit);

        assert!(VerifiedGitCommit::parse("f506eb3ee").is_none(), "short sha rejected");
        assert!(
            VerifiedGitCommit::parse("F506EB3EE1BF7F5B5FC7A0D6B862A64E9763D24D").is_none(),
            "uppercase hex rejected"
        );
        assert!(VerifiedGitCommit::parse("g506eb3ee1bf7f5b5fc7a0d6b862a64e9763d24d").is_none(), "non-hex rejected");
        assert!(serde_json::from_str::<VerifiedGitCommit>("\"not-a-sha\"").is_err());
    }

    #[test]
    fn format_epoch_rfc3339_utc_handles_epoch_leap_year_and_current_era() {
        assert_eq!(format_epoch_rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_epoch_rfc3339_utc(1_709_210_096), "2024-02-29T12:34:56Z");
        assert_eq!(format_epoch_rfc3339_utc(1_798_415_091), "2026-12-27T23:44:51Z");
    }

    #[test]
    fn provenance_loader_handles_non_git_tempdir_and_stamps_utc() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp_dir = std::env::temp_dir().join(format!("mantle-vs-nix-prov-test-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&tmp_dir).expect("create tmp_dir");
        for r in &sample_receipts() {
            let path = tmp_dir.join(format!("{}.json", r.duel_id));
            fs::write(&path, serde_json::to_string_pretty(r).expect("serialize")).expect("write");
        }
        let bundle = load_and_verify_dir_with_provenance(&tmp_dir).expect("load with provenance");
        let ts = bundle.timestamp_utc.expect("timestamp_utc populated");
        assert!(ts.ends_with('Z') && ts.len() == 20, "expected RFC3339 UTC timestamp, got {ts}");
        assert!(bundle.commit_sha.is_none(), "/tmp dir outside git repo has no commit_sha");
        assert!(bundle.code_tree_dirty.is_none(), "/tmp dir outside git repo has no code_tree_dirty");
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
