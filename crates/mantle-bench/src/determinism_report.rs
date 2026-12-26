#![forbid(unsafe_code)]

//! Fail-closed aggregator, SHA-256 fingerprinter, and GitHub-Markdown renderer for the
//! 6 Cross-OS Determinism & Post-POSIX Reproducibility proof duels (`mantle.vs-nix-duel.v1`
//! -> `mantle.determinism-proof-bundle.v1`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Deserialize;
use serde::Serialize;

use crate::vs_nix_report::DUEL_RECEIPT_SCHEMA_V1;
use crate::vs_nix_report::DuelReceipt;

/// Exact schema version emitted on the verified cross-OS determinism proof bundle JSON artifact.
pub const DETERMINISM_BUNDLE_SCHEMA_V1: &str = "mantle.determinism-proof-bundle.v1";

/// Hard upper bound on any single duel receipt JSON file size (4 MiB).
const MAX_RECEIPT_BYTES: u64 = 4 * 1024 * 1024;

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
                print_determinism_report_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown or incomplete determinism-report argument '{other}'");
                print_determinism_report_usage();
                return ExitCode::from(2);
            }
        }
    }

    let Some(input_dir) = input_dir else {
        eprintln!("error: --input-dir is required for determinism-report");
        print_determinism_report_usage();
        return ExitCode::from(2);
    };

    let bundle = match load_and_verify_dir(&input_dir) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("error: determinism-report verification failed: {err}");
            return ExitCode::from(1);
        }
    };

    let json = match serde_json::to_string_pretty(&bundle) {
        Ok(j) => format!("{j}\n"),
        Err(err) => {
            eprintln!("error: serialize determinism proof bundle: {err}");
            return ExitCode::from(1);
        }
    };
    let md = render_markdown(&bundle);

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

fn print_determinism_report_usage() {
    eprintln!(
        "usage: mantle-bench determinism-report --input-dir <dir> [--out-json <bundle.json>] [--out-md <DETERMINISM_SCOREBOARD.md>]"
    );
}

fn write_file_with_parents(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| format!("create parent dir '{}': {err}", parent.display()))?;
    }
    fs::write(path, content).map_err(|err| err.to_string())
}

/// Loads all 6 expected determinism duel receipt JSON files from `input_dir`,
/// validates them fail-closed, and builds the verified [`DeterminismProofBundle`].
pub fn load_and_verify_dir(input_dir: &Path) -> Result<DeterminismProofBundle, String> {
    if !input_dir.is_dir() {
        return Err(format!("input directory '{}' does not exist or is not a directory", input_dir.display()));
    }

    let mut receipts = Vec::with_capacity(EXPECTED_DETERMINISM_DUEL_IDS.len());
    let mut missing = Vec::new();

    for expected_id in EXPECTED_DETERMINISM_DUEL_IDS {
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
        return Err(format!("missing required determinism duel receipt(s): {}", missing.join(", ")));
    }

    build_determinism_bundle(receipts)
}

/// Validates a set of determinism duel receipts fail-closed, sorts them canonically,
/// computes the geometric mean proof factor and deterministic SHA-256 content
/// fingerprint, and returns a verified [`DeterminismProofBundle`].
pub fn build_determinism_bundle(receipts: Vec<DuelReceipt>) -> Result<DeterminismProofBundle, String> {
    let expected_set: BTreeSet<&str> = EXPECTED_DETERMINISM_DUEL_IDS.iter().copied().collect();
    let mut by_id: BTreeMap<String, DuelReceipt> = BTreeMap::new();

    for receipt in receipts {
        validate_receipt(&receipt, &expected_set)?;
        if by_id.contains_key(&receipt.duel_id) {
            return Err(format!("duplicate duel_id '{}' in determinism proof inputs", receipt.duel_id));
        }
        by_id.insert(receipt.duel_id.clone(), receipt);
    }

    let missing: Vec<&str> =
        EXPECTED_DETERMINISM_DUEL_IDS.iter().copied().filter(|id| !by_id.contains_key(*id)).collect();
    if !missing.is_empty() {
        return Err(format!("missing required determinism duel receipt(s): {}", missing.join(", ")));
    }

    let mut ordered = Vec::with_capacity(EXPECTED_DETERMINISM_DUEL_IDS.len());
    for id in EXPECTED_DETERMINISM_DUEL_IDS {
        if let Some(r) = by_id.remove(id) {
            ordered.push(r);
        }
    }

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

fn validate_receipt(receipt: &DuelReceipt, expected_set: &BTreeSet<&str>) -> Result<(), String> {
    if receipt.schema != DUEL_RECEIPT_SCHEMA_V1 {
        return Err(format!(
            "duel '{}' has invalid schema '{}' (expected '{DUEL_RECEIPT_SCHEMA_V1}')",
            receipt.duel_id, receipt.schema
        ));
    }
    if !expected_set.contains(receipt.duel_id.as_str()) {
        return Err(format!("unknown duel_id '{}' (not in expected determinism duels 7..12)", receipt.duel_id));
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
    if !receipt.details.is_object() {
        return Err(format!("duel '{}' details field must be a JSON object", receipt.duel_id));
    }
    Ok(())
}

fn geometric_mean(values: &[f64]) -> Result<f64, String> {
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

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Computes a deterministic domain-separated SHA-256 fingerprint over the canonically sorted
/// determinism duel receipts (independent of input ordering, whitespace, or JSON key order).
pub fn compute_determinism_fingerprint(ordered_receipts: &[DuelReceipt]) -> Result<String, String> {
    let mut hasher = Sha256::new();
    hasher.update(DETERMINISM_BUNDLE_SCHEMA_V1.as_bytes());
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

    out.push_str("| # | Duel | Baseline | Mantle | Factor | Verdict | Reproduce |\n");
    out.push_str("|---:|---|---:|---:|---:|:---:|---|\n");

    for (idx, duel) in bundle.duels.iter().enumerate() {
        let duel_num = idx + 7;
        let baseline_fmt = format_metric(duel.nix_value, &duel.unit);
        let mantle_fmt = format_metric(duel.mantle_value, &duel.unit);
        let factor_fmt = format_factor(duel);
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
    for (idx, duel) in bundle.duels.iter().enumerate() {
        let duel_num = idx + 7;
        out.push_str(&format!(
            "{}. **{}** (`{}`): {}  \n   - Baseline: {} (`{}`) | Mantle: {} (`{}`)  \n   - Reproduce: `{}`\n",
            duel_num,
            duel.title,
            duel.duel_id,
            duel.summary,
            format_metric(duel.nix_value, &duel.unit),
            duel.nix_metric_label,
            format_metric(duel.mantle_value, &duel.unit),
            duel.mantle_metric_label,
            duel.reproduce_cmd,
        ));
    }

    out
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
        format!("{value:.0} {unit}")
    } else if value < 1.0 {
        format!("{value:.3} {unit}")
    } else {
        format!("{value:.2} {unit}")
    }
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

fn escape_md_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation requiring zero external crates.
struct Sha256 {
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

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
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

    fn finalize(mut self) -> [u8; 32] {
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
