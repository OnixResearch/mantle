//! Fail-closed `mantle store delta` CLI command (`plan`, `apply`, `verify`).
//!
//! Exposes `crunch_delta::FastCdcStoreTransfer` directly at the `mantle store`
//! CLI boundary for content-defined chunk delta planning, BLAKE3/Merkle-verified
//! reconstruction, and dry-run envelope verification.

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use clap::Subcommand;
use crunch_delta::FastCdcStoreTransfer;
use crunch_delta::MAX_STORE_DELTA_PAYLOAD_BYTES;
use crunch_delta::StoreDeltaTransferEnvelope;
use crunch_delta::StoreDeltaTransferRequest;
use crunch_delta::StoreDeltaTransferTelemetry;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Parts-per-million scale (`1_000_000` ppm == `100.0000%`).
const WIRE_RATIO_PPM_SCALE: u128 = 1_000_000;
/// Conservative upper expansion factor for JSON-encoded byte arrays (`u8` elements).
const ENVELOPE_JSON_EXPANSION_FACTOR: u64 = 6;
/// Fixed JSON metadata overhead bound for serialized delta envelopes (4 MiB).
const ENVELOPE_JSON_OVERHEAD_BYTES: u64 = 4 * 1024 * 1024;
/// Expected lowercase hex string length for a 32-byte BLAKE3 digest.
const BLAKE3_HEX_LEN: usize = 64;

/// Subcommands under `mantle store delta`.
#[derive(Subcommand, Debug, Clone)]
pub enum StoreDeltaAction {
    /// Plan a verified FastCDC chunk delta envelope from a base file to a target file
    Plan {
        /// Base artifact file already present on the receiver
        #[arg(long, value_name = "FILE")]
        base: PathBuf,

        /// Target artifact file to encode as a verified delta
        #[arg(long, value_name = "FILE")]
        target: PathBuf,

        /// Output path for the canonical serialized delta envelope JSON
        #[arg(long, value_name = "ENVELOPE_FILE")]
        output: PathBuf,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,
    },
    /// Verify and apply a FastCDC delta envelope against a local base file
    Apply {
        /// Local base artifact file to reconstruct from
        #[arg(long, value_name = "FILE")]
        base: PathBuf,

        /// Serialized FastCDC delta envelope JSON file
        #[arg(long, value_name = "ENVELOPE_FILE")]
        delta: PathBuf,

        /// Output path written only after cryptographic verification succeeds
        #[arg(long, value_name = "TARGET_FILE")]
        output: PathBuf,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,
    },
    /// Dry-run cryptographic verification of a FastCDC delta envelope against a base file
    Verify {
        /// Local base artifact file to verify against
        #[arg(long, value_name = "FILE")]
        base: PathBuf,

        /// Serialized FastCDC delta envelope JSON file
        #[arg(long, value_name = "ENVELOPE_FILE")]
        delta: PathBuf,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,
    },
}

/// Deterministic telemetry report emitted by `mantle store delta {plan,apply,verify}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaReport {
    pub action: String,
    pub source_blake3: String,
    pub target_blake3: String,
    pub chunk_merkle_root: String,
    pub target_bytes: u64,
    pub wire_bytes: u64,
    pub reused_bytes: u64,
    pub wire_ratio_ppm: u64,
    pub savings_bps: u16,
    pub reused_chunks: u64,
    pub transferred_chunks: u64,
    pub total_chunks: u64,
    pub envelope_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    #[serde(rename = "verified")]
    pub is_verified: bool,
}

/// Execute `mantle store delta <action>` and emit deterministic human or JSON output.
pub fn run(action: StoreDeltaAction, is_json_output: bool) -> Result<(), RunError> {
    let report = execute_action(&action)?;
    let rendered = render_report(&report, is_json_output)?;
    debug_assert!(!rendered.is_empty());
    debug_assert!(rendered.ends_with('\n'));
    write_stdout_output(rendered.as_bytes())
}

/// Execute a `StoreDeltaAction` and return its structured telemetry report.
pub fn execute_action(action: &StoreDeltaAction) -> Result<StoreDeltaReport, RunError> {
    match action {
        StoreDeltaAction::Plan {
            base,
            target,
            output,
            max_payload_bytes,
        } => execute_plan(base, target, output, *max_payload_bytes),
        StoreDeltaAction::Apply {
            base,
            delta,
            output,
            max_payload_bytes,
        } => execute_apply(base, delta, output, *max_payload_bytes),
        StoreDeltaAction::Verify {
            base,
            delta,
            max_payload_bytes,
        } => execute_verify(base, delta, *max_payload_bytes),
    }
}

fn execute_plan(
    base_path: &Path,
    target_path: &Path,
    output_path: &Path,
    max_payload_bytes: Option<u64>,
) -> Result<StoreDeltaReport, RunError> {
    let transfer = build_transfer(max_payload_bytes)?;
    let limit_bytes = transfer.max_payload_bytes();
    let base_bytes = read_bounded_payload_file(base_path, "base", limit_bytes)?;
    let target_bytes = read_bounded_payload_file(target_path, "target", limit_bytes)?;

    let envelope = transfer
        .plan(StoreDeltaTransferRequest {
            base_payload: &base_bytes,
            target_payload: &target_bytes,
        })
        .map_err(|err| RunError::Internal(format!("planning FastCDC store delta: {err}")))?;

    let mut encoded = serde_json::to_vec(&envelope)
        .map_err(|err| RunError::Internal(format!("serializing FastCDC delta envelope: {err}")))?;
    encoded.push(b'\n');
    write_atomic_bytes(output_path, &encoded, "delta envelope")?;

    let target_len_bytes = u64::try_from(target_bytes.len()).unwrap_or(u64::MAX);
    debug_assert_eq!(envelope.delta.stats.total_bytes(), target_len_bytes);
    debug_assert_eq!(envelope.wire_bytes.saturating_add(envelope.reused_bytes), target_len_bytes);

    Ok(report_from_envelope("plan", &envelope, output_path))
}

fn execute_apply(
    base_path: &Path,
    delta_path: &Path,
    output_path: &Path,
    max_payload_bytes: Option<u64>,
) -> Result<StoreDeltaReport, RunError> {
    let transfer = build_transfer(max_payload_bytes)?;
    let limit_bytes = transfer.max_payload_bytes();
    let base_bytes = read_bounded_payload_file(base_path, "base", limit_bytes)?;
    let envelope = read_delta_envelope(delta_path, limit_bytes)?;

    // Fail-closed cryptographic verification MUST complete before touching `output_path`.
    let applied = transfer
        .apply(&base_bytes, &envelope)
        .map_err(|err| RunError::Internal(format!("applying FastCDC store delta: {err}")))?;

    write_atomic_bytes(output_path, &applied.payload, "reconstructed target")?;
    debug_assert_eq!(u64::try_from(applied.payload.len()).unwrap_or(u64::MAX), applied.telemetry.total_bytes);
    debug_assert_eq!(*blake3::hash(&applied.payload).as_bytes(), applied.telemetry.target_blake3);

    Ok(report_from_telemetry("apply", applied.telemetry, delta_path, Some(output_path)))
}

fn execute_verify(
    base_path: &Path,
    delta_path: &Path,
    max_payload_bytes: Option<u64>,
) -> Result<StoreDeltaReport, RunError> {
    let transfer = build_transfer(max_payload_bytes)?;
    let limit_bytes = transfer.max_payload_bytes();
    let base_bytes = read_bounded_payload_file(base_path, "base", limit_bytes)?;
    let envelope = read_delta_envelope(delta_path, limit_bytes)?;

    let verified = transfer
        .apply(&base_bytes, &envelope)
        .map_err(|err| RunError::Internal(format!("verifying FastCDC store delta: {err}")))?;

    debug_assert_eq!(u64::try_from(verified.payload.len()).unwrap_or(u64::MAX), verified.telemetry.total_bytes);
    debug_assert_eq!(*blake3::hash(&verified.payload).as_bytes(), verified.telemetry.target_blake3);

    Ok(report_from_telemetry("verify", verified.telemetry, delta_path, None))
}

fn build_transfer(max_payload_bytes: Option<u64>) -> Result<FastCdcStoreTransfer, RunError> {
    let base = FastCdcStoreTransfer::default_16k();
    let transfer = match max_payload_bytes {
        Some(limit) => base
            .with_max_payload_bytes(limit)
            .map_err(|err| RunError::Internal(format!("configuring FastCDC store delta transfer: {err}")))?,
        None => base,
    };
    debug_assert!(transfer.max_payload_bytes() > 0);
    debug_assert_eq!(transfer.max_payload_bytes(), max_payload_bytes.unwrap_or(MAX_STORE_DELTA_PAYLOAD_BYTES));
    Ok(transfer)
}

fn envelope_file_limit_bytes(max_payload_bytes: u64) -> u64 {
    let baseline = max_payload_bytes.max(MAX_STORE_DELTA_PAYLOAD_BYTES);
    let limit = baseline.saturating_mul(ENVELOPE_JSON_EXPANSION_FACTOR).saturating_add(ENVELOPE_JSON_OVERHEAD_BYTES);
    debug_assert!(limit >= max_payload_bytes);
    debug_assert!(limit >= ENVELOPE_JSON_OVERHEAD_BYTES);
    limit
}

fn read_bounded_payload_file(path: &Path, label: &str, max_payload_bytes: u64) -> Result<Vec<u8>, RunError> {
    assert!(!label.is_empty());
    assert!(max_payload_bytes > 0);
    let file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("opening {label} file {}: {err}", path.display())))?;
    let read_limit_bytes = max_payload_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    let mut bounded_reader = file.take(read_limit_bytes);
    let _read_count = bounded_reader
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading {label} file {}: {err}", path.display())))?;
    let actual_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_bytes > max_payload_bytes {
        return Err(RunError::Internal(format!(
            "{label} file {} exceeds configured --max-payload-bytes bound ({actual_bytes} > {max_payload_bytes} bytes)",
            path.display()
        )));
    }
    debug_assert!(actual_bytes <= max_payload_bytes);
    Ok(bytes)
}

fn read_delta_envelope(path: &Path, max_payload_bytes: u64) -> Result<StoreDeltaTransferEnvelope, RunError> {
    assert!(max_payload_bytes > 0);
    let limit_bytes = envelope_file_limit_bytes(max_payload_bytes);
    let file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("opening delta envelope {}: {err}", path.display())))?;
    let mut bytes = Vec::new();
    let mut bounded_reader = file.take(limit_bytes.saturating_add(1));
    let _read_count = bounded_reader
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading delta envelope {}: {err}", path.display())))?;
    let actual_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_bytes > limit_bytes {
        return Err(RunError::Internal(format!(
            "delta envelope {} exceeds maximum envelope file bound ({actual_bytes} > {limit_bytes} bytes)",
            path.display()
        )));
    }
    debug_assert!(actual_bytes <= limit_bytes);
    serde_json::from_slice(&bytes)
        .map_err(|err| RunError::Internal(format!("parsing delta envelope JSON {}: {err}", path.display())))
}

fn write_atomic_bytes(out_path: &Path, content: &[u8], label: &str) -> Result<(), RunError> {
    assert!(!out_path.as_os_str().is_empty());
    assert!(!label.is_empty());
    let parent = match out_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|err| {
        RunError::Internal(format!("creating parent directory {} for {label}: {err}", parent.display()))
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|err| RunError::Internal(format!("creating temporary {label} file in {}: {err}", parent.display())))?;
    temp.write_all(content)
        .map_err(|err| RunError::Internal(format!("writing {label} {}: {err}", out_path.display())))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| RunError::Internal(format!("syncing {label} {}: {err}", out_path.display())))?;
    temp.persist(out_path)
        .map_err(|err| RunError::Internal(format!("persisting {label} {}: {err}", out_path.display())))?;
    Ok(())
}

fn report_from_envelope(action: &str, envelope: &StoreDeltaTransferEnvelope, envelope_path: &Path) -> StoreDeltaReport {
    let target_bytes = envelope.delta.stats.total_bytes();
    let reused_chunks = envelope.delta.stats.reused_chunks;
    let transferred_chunks = envelope.delta.stats.transferred_chunks;
    let total_chunks = envelope.delta.stats.total_chunks();
    let source_blake3 = encode_digest_hex(&envelope.source_blake3);
    let target_blake3 = encode_digest_hex(&envelope.target_blake3);
    let chunk_merkle_root = encode_digest_hex(&envelope.delta.chunk_merkle_root);
    debug_assert_eq!(source_blake3.len(), BLAKE3_HEX_LEN);
    debug_assert_eq!(target_blake3.len(), BLAKE3_HEX_LEN);

    StoreDeltaReport {
        action: action.to_string(),
        source_blake3,
        target_blake3,
        chunk_merkle_root,
        target_bytes,
        wire_bytes: envelope.wire_bytes,
        reused_bytes: envelope.reused_bytes,
        wire_ratio_ppm: compute_wire_ratio_ppm(envelope.wire_bytes, target_bytes),
        savings_bps: envelope.savings_bps,
        reused_chunks,
        transferred_chunks,
        total_chunks,
        envelope_path: envelope_path.display().to_string(),
        output_path: None,
        is_verified: true,
    }
}

fn report_from_telemetry(
    action: &str,
    telemetry: StoreDeltaTransferTelemetry,
    envelope_path: &Path,
    output_path: Option<&Path>,
) -> StoreDeltaReport {
    let total_chunks = telemetry.reused_chunks.saturating_add(telemetry.transferred_chunks);
    let source_blake3 = encode_digest_hex(&telemetry.source_blake3);
    let target_blake3 = encode_digest_hex(&telemetry.target_blake3);
    let chunk_merkle_root = encode_digest_hex(&telemetry.chunk_merkle_root);
    debug_assert_eq!(source_blake3.len(), BLAKE3_HEX_LEN);
    debug_assert_eq!(target_blake3.len(), BLAKE3_HEX_LEN);

    StoreDeltaReport {
        action: action.to_string(),
        source_blake3,
        target_blake3,
        chunk_merkle_root,
        target_bytes: telemetry.total_bytes,
        wire_bytes: telemetry.wire_bytes,
        reused_bytes: telemetry.reused_bytes,
        wire_ratio_ppm: compute_wire_ratio_ppm(telemetry.wire_bytes, telemetry.total_bytes),
        savings_bps: telemetry.savings_bps,
        reused_chunks: telemetry.reused_chunks,
        transferred_chunks: telemetry.transferred_chunks,
        total_chunks,
        envelope_path: envelope_path.display().to_string(),
        output_path: output_path.map(|path| path.display().to_string()),
        is_verified: true,
    }
}

fn compute_wire_ratio_ppm(wire_bytes: u64, target_bytes: u64) -> u64 {
    if target_bytes == 0 {
        debug_assert_eq!(wire_bytes, 0);
        return 0;
    }
    let scaled = u128::from(wire_bytes).saturating_mul(WIRE_RATIO_PPM_SCALE);
    let ratio = scaled / u128::from(target_bytes);
    let ppm = u64::try_from(ratio).unwrap_or(u64::MAX);
    debug_assert!(wire_bytes > target_bytes || ppm <= 1_000_000);
    ppm
}

fn encode_digest_hex(digest: &[u8; 32]) -> String {
    let encoded = data_encoding::HEXLOWER.encode(digest);
    debug_assert_eq!(encoded.len(), BLAKE3_HEX_LEN);
    encoded
}

/// Render a deterministic human-readable or JSON telemetry report (trailing newline).
pub fn render_report(report: &StoreDeltaReport, is_json_output: bool) -> Result<String, RunError> {
    assert!(!report.action.is_empty());
    let rendered = if is_json_output {
        let mut json = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("serializing store delta report JSON: {err}")))?;
        json.push('\n');
        json
    } else {
        match report.output_path.as_deref() {
            Some(output_path) => format!(
                "store delta {} ok: source_blake3={} target_blake3={} target_bytes={} wire_bytes={} wire_ratio_ppm={} reused_chunks={} transferred_chunks={} total_chunks={} envelope_path={} output_path={}\n",
                report.action,
                report.source_blake3,
                report.target_blake3,
                report.target_bytes,
                report.wire_bytes,
                report.wire_ratio_ppm,
                report.reused_chunks,
                report.transferred_chunks,
                report.total_chunks,
                report.envelope_path,
                output_path,
            ),
            None => format!(
                "store delta {} ok: source_blake3={} target_blake3={} target_bytes={} wire_bytes={} wire_ratio_ppm={} reused_chunks={} transferred_chunks={} total_chunks={} envelope_path={}\n",
                report.action,
                report.source_blake3,
                report.target_blake3,
                report.target_bytes,
                report.wire_bytes,
                report.wire_ratio_ppm,
                report.reused_chunks,
                report.transferred_chunks,
                report.total_chunks,
                report.envelope_path,
            ),
        }
    };
    debug_assert!(rendered.ends_with('\n'));
    Ok(rendered)
}

fn write_stdout_output(content: &[u8]) -> Result<(), RunError> {
    assert!(!content.is_empty());
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(content)
        .map_err(|err| RunError::Internal(format!("writing store delta report to stdout: {err}")))?;
    handle
        .flush()
        .map_err(|err| RunError::Internal(format!("flushing store delta report stdout: {err}")))?;
    debug_assert!(content.ends_with(b"\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    const SAMPLE_PAYLOAD_BYTES: usize = 512 * 1024;

    fn deterministic_binary(len_bytes: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len_bytes);
        let mut state = seed;
        for _ in 0..len_bytes {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    fn parse_cli(argv: &[&str]) -> crate::Args {
        let owned: Vec<String> = argv.iter().map(|arg| (*arg).to_string()).collect();
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || crate::Args::try_parse_from(&owned).expect("clap must parse store delta command"))
            .expect("spawn parser thread")
            .join()
            .expect("join parser thread")
    }

    #[test]
    fn store_delta_single_byte_mutation_512kib_roundtrip_and_wire_savings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let target_path = dir.path().join("target.bin");
        let envelope_path = dir.path().join("delta.envelope.json");
        let reconstructed_path = dir.path().join("reconstructed.bin");

        let base_bytes = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x3001_0000_0000_0001);
        let mut target_bytes = base_bytes.clone();
        target_bytes[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;

        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&target_path, &target_bytes).expect("write target");

        let plan_report = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path.clone(),
            output: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("plan must succeed");

        let expected_base_hex = encode_digest_hex(blake3::hash(&base_bytes).as_bytes());
        let expected_target_hex = encode_digest_hex(blake3::hash(&target_bytes).as_bytes());
        println!(
            "512KiB 1-byte mutation: target_bytes={} wire_bytes={} wire_ratio_ppm={} ({:.2}%) savings_bps={} reused_chunks={}/{}",
            plan_report.target_bytes,
            plan_report.wire_bytes,
            plan_report.wire_ratio_ppm,
            plan_report.wire_ratio_ppm as f64 / 10_000.0,
            plan_report.savings_bps,
            plan_report.reused_chunks,
            plan_report.total_chunks,
        );
        assert_eq!(plan_report.action, "plan");
        assert_eq!(plan_report.source_blake3, expected_base_hex);
        assert_eq!(plan_report.target_blake3, expected_target_hex);
        assert_eq!(plan_report.target_bytes, SAMPLE_PAYLOAD_BYTES as u64);
        assert!(
            plan_report.wire_bytes < plan_report.target_bytes / 5,
            "expected wire_bytes < target_bytes / 5 on 512 KiB 1-byte mutation, got {} / {} (ratio_ppm={})",
            plan_report.wire_bytes,
            plan_report.target_bytes,
            plan_report.wire_ratio_ppm,
        );
        assert_eq!(plan_report.reused_chunks + plan_report.transferred_chunks, plan_report.total_chunks);
        assert!(plan_report.reused_chunks > 0);
        assert!(plan_report.transferred_chunks > 0);
        assert_eq!(plan_report.envelope_path, envelope_path.display().to_string());
        assert!(plan_report.is_verified);

        let verify_report = execute_action(&StoreDeltaAction::Verify {
            base: base_path.clone(),
            delta: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("verify must succeed");
        assert_eq!(verify_report.action, "verify");
        assert_eq!(verify_report.target_blake3, expected_target_hex);
        assert_eq!(verify_report.wire_bytes, plan_report.wire_bytes);
        assert_eq!(verify_report.output_path, None);
        assert!(!reconstructed_path.exists(), "verify must not create output file");

        let apply_report = execute_action(&StoreDeltaAction::Apply {
            base: base_path.clone(),
            delta: envelope_path.clone(),
            output: reconstructed_path.clone(),
            max_payload_bytes: None,
        })
        .expect("apply must succeed");
        assert_eq!(apply_report.action, "apply");
        assert_eq!(apply_report.target_blake3, expected_target_hex);
        assert_eq!(apply_report.output_path, Some(reconstructed_path.display().to_string()));

        let reconstructed = fs::read(&reconstructed_path).expect("read reconstructed output");
        assert_eq!(reconstructed, target_bytes);
        assert_eq!(encode_digest_hex(blake3::hash(&reconstructed).as_bytes()), expected_target_hex);
    }

    #[test]
    fn store_delta_insert_shift_17_bytes_near_start_resynchronizes_with_tiny_wire_transfer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let target_path = dir.path().join("shifted.bin");
        let envelope_path = dir.path().join("shifted.envelope.json");
        let reconstructed_path = dir.path().join("reconstructed.bin");

        let base_bytes = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x3002_0000_0000_0002);
        let insert_offset = 173usize;
        let inserted: [u8; 17] = *b"wave30-shift-17b!";
        let mut target_bytes = Vec::with_capacity(base_bytes.len() + inserted.len());
        target_bytes.extend_from_slice(&base_bytes[..insert_offset]);
        target_bytes.extend_from_slice(&inserted);
        target_bytes.extend_from_slice(&base_bytes[insert_offset..]);

        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&target_path, &target_bytes).expect("write shifted target");

        let plan_report = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path.clone(),
            output: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("plan must succeed");

        println!(
            "512KiB +17B shift mutation: target_bytes={} wire_bytes={} wire_ratio_ppm={} ({:.2}%) savings_bps={} reused_chunks={}/{}",
            plan_report.target_bytes,
            plan_report.wire_bytes,
            plan_report.wire_ratio_ppm,
            plan_report.wire_ratio_ppm as f64 / 10_000.0,
            plan_report.savings_bps,
            plan_report.reused_chunks,
            plan_report.total_chunks,
        );
        assert!(
            plan_report.wire_bytes < plan_report.target_bytes / 5,
            "expected FastCDC resync wire_bytes < target_bytes / 5 after +17B shift, got {} / {} (ratio_ppm={})",
            plan_report.wire_bytes,
            plan_report.target_bytes,
            plan_report.wire_ratio_ppm,
        );
        assert!(plan_report.savings_bps >= 8_000);

        let apply_report = execute_action(&StoreDeltaAction::Apply {
            base: base_path,
            delta: envelope_path,
            output: reconstructed_path.clone(),
            max_payload_bytes: None,
        })
        .expect("apply must reconstruct shifted target");
        assert_eq!(apply_report.target_blake3, plan_report.target_blake3);
        assert_eq!(fs::read(&reconstructed_path).expect("read output"), target_bytes);
    }

    #[test]
    fn store_delta_fails_closed_on_tampered_chunk_wrong_base_corrupted_json_and_payload_ceiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let wrong_base_path = dir.path().join("wrong_base.bin");
        let target_path = dir.path().join("target.bin");
        let envelope_path = dir.path().join("delta.envelope.json");
        let tampered_chunk_path = dir.path().join("tampered_chunk.envelope.json");
        let corrupted_json_path = dir.path().join("corrupted.envelope.json");

        let base_bytes = deterministic_binary(256 * 1024, 0x3003_0000_0000_0003);
        let mut wrong_base_bytes = base_bytes.clone();
        wrong_base_bytes[0] ^= 0x01;
        let mut target_bytes = base_bytes.clone();
        target_bytes[128 * 1024] ^= 0x55;

        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&wrong_base_path, &wrong_base_bytes).expect("write wrong base");
        fs::write(&target_path, &target_bytes).expect("write target");

        let _ = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path.clone(),
            output: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("initial plan must succeed");

        // 1. 1-bit tampered chunk payload in envelope -> fail closed & never create output.
        let mut tampered_env: StoreDeltaTransferEnvelope =
            serde_json::from_slice(&fs::read(&envelope_path).expect("read envelope")).expect("parse envelope");
        assert!(!tampered_env.delta.transmitted_chunks.is_empty());
        tampered_env.delta.transmitted_chunks[0].bytes[0] ^= 0x80;
        fs::write(&tampered_chunk_path, serde_json::to_vec(&tampered_env).expect("encode tampered"))
            .expect("write tampered envelope");

        let out_tampered = dir.path().join("out_tampered.bin");
        let err = execute_action(&StoreDeltaAction::Apply {
            base: base_path.clone(),
            delta: tampered_chunk_path.clone(),
            output: out_tampered.clone(),
            max_payload_bytes: None,
        })
        .expect_err("1-bit tampered chunk payload must fail closed");
        assert!(err.to_string().contains("digest verification"), "unexpected error: {err}");
        assert!(!out_tampered.exists(), "output file must NOT be created on tampered chunk failure");

        let verify_tampered_err = execute_action(&StoreDeltaAction::Verify {
            base: base_path.clone(),
            delta: tampered_chunk_path,
            max_payload_bytes: None,
        })
        .expect_err("verify must reject 1-bit tampered chunk");
        assert!(verify_tampered_err.to_string().contains("digest verification"));

        // 2. Wrong --base file -> fail closed & never create output.
        let out_wrong_base = dir.path().join("out_wrong_base.bin");
        let err = execute_action(&StoreDeltaAction::Apply {
            base: wrong_base_path,
            delta: envelope_path.clone(),
            output: out_wrong_base.clone(),
            max_payload_bytes: None,
        })
        .expect_err("wrong base file must fail closed");
        assert!(err.to_string().contains("BLAKE3 verification"), "unexpected error: {err}");
        assert!(!out_wrong_base.exists(), "output file must NOT be created on wrong base failure");

        // 3. Corrupted envelope JSON -> fail closed & never create output.
        fs::write(&corrupted_json_path, b"{\"delta\": [broken json").expect("write corrupted json");
        let out_corrupted = dir.path().join("out_corrupted.bin");
        let err = execute_action(&StoreDeltaAction::Apply {
            base: base_path.clone(),
            delta: corrupted_json_path,
            output: out_corrupted.clone(),
            max_payload_bytes: None,
        })
        .expect_err("corrupted envelope JSON must fail closed");
        assert!(err.to_string().contains("parsing delta envelope JSON"), "unexpected error: {err}");
        assert!(!out_corrupted.exists(), "output file must NOT be created on corrupted JSON failure");

        // 4. --max-payload-bytes ceiling exceeded on both plan and apply -> fail closed & no output.
        let out_ceiling_plan = dir.path().join("out_ceiling_plan.json");
        let plan_ceiling_err = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path,
            output: out_ceiling_plan.clone(),
            max_payload_bytes: Some(4096),
        })
        .expect_err("plan exceeding --max-payload-bytes must fail closed");
        assert!(plan_ceiling_err.to_string().contains("--max-payload-bytes"), "unexpected error: {plan_ceiling_err}");
        assert!(!out_ceiling_plan.exists(), "envelope file must NOT be created when plan exceeds ceiling");

        let out_ceiling_apply = dir.path().join("out_ceiling_apply.bin");
        let apply_ceiling_err = execute_action(&StoreDeltaAction::Apply {
            base: base_path,
            delta: envelope_path,
            output: out_ceiling_apply.clone(),
            max_payload_bytes: Some(4096),
        })
        .expect_err("apply exceeding --max-payload-bytes must fail closed");
        assert!(
            apply_ceiling_err.to_string().contains("--max-payload-bytes"),
            "unexpected error: {apply_ceiling_err}"
        );
        assert!(!out_ceiling_apply.exists(), "output file must NOT be created when apply exceeds ceiling");
    }

    #[test]
    fn store_delta_json_schema_and_clap_parsing_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let target_path = dir.path().join("target.bin");
        let envelope_path = dir.path().join("env.json");
        let output_path = dir.path().join("out.bin");

        let base_bytes = deterministic_binary(256 * 1024, 0x3004_0000_0000_0004);
        let mut target_bytes = base_bytes.clone();
        target_bytes[65_536] ^= 0xAA;
        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&target_path, &target_bytes).expect("write target");

        // Verify clap parses global --json in trailing position for plan, apply, and verify.
        let plan_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "plan",
            "--base",
            base_path.to_str().expect("utf8 path"),
            "--target",
            target_path.to_str().expect("utf8 path"),
            "--output",
            envelope_path.to_str().expect("utf8 path"),
            "--max-payload-bytes",
            "1048576",
            "--json",
        ]);
        assert!(plan_args.json);
        let crate::Command::Store {
            action: crate::StoreAction::Delta { action: plan_action },
        } = plan_args.command
        else {
            panic!("expected StoreAction::Delta::Plan");
        };
        let plan_report = execute_action(&plan_action).expect("plan action must succeed");
        let plan_json_text = render_report(&plan_report, true).expect("render plan JSON");
        let parsed_json: serde_json::Value = serde_json::from_str(&plan_json_text).expect("valid JSON report");
        let obj = parsed_json.as_object().expect("JSON report must be an object");
        for required_key in [
            "action",
            "source_blake3",
            "target_blake3",
            "chunk_merkle_root",
            "target_bytes",
            "wire_bytes",
            "reused_bytes",
            "wire_ratio_ppm",
            "savings_bps",
            "reused_chunks",
            "transferred_chunks",
            "total_chunks",
            "envelope_path",
            "verified",
        ] {
            assert!(obj.contains_key(required_key), "missing required JSON key '{required_key}'");
        }
        assert_eq!(obj["action"], "plan");
        assert_eq!(obj["verified"], true);
        assert_eq!(obj["source_blake3"].as_str().expect("str").len(), BLAKE3_HEX_LEN);
        assert_eq!(obj["target_blake3"].as_str().expect("str").len(), BLAKE3_HEX_LEN);
        assert!(obj.get("output_path").is_none(), "plan report must omit output_path");

        let verify_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "verify",
            "--base",
            base_path.to_str().expect("utf8 path"),
            "--delta",
            envelope_path.to_str().expect("utf8 path"),
            "--json",
        ]);
        assert!(verify_args.json);
        let crate::Command::Store {
            action: crate::StoreAction::Delta { action: verify_action },
        } = verify_args.command
        else {
            panic!("expected StoreAction::Delta::Verify");
        };
        let verify_report = execute_action(&verify_action).expect("verify action must succeed");
        assert_eq!(verify_report.action, "verify");

        let apply_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "apply",
            "--base",
            base_path.to_str().expect("utf8 path"),
            "--delta",
            envelope_path.to_str().expect("utf8 path"),
            "--output",
            output_path.to_str().expect("utf8 path"),
            "--json",
        ]);
        assert!(apply_args.json);
        let crate::Command::Store {
            action: crate::StoreAction::Delta { action: apply_action },
        } = apply_args.command
        else {
            panic!("expected StoreAction::Delta::Apply");
        };
        let apply_report = execute_action(&apply_action).expect("apply action must succeed");
        let apply_json_text = render_report(&apply_report, true).expect("render apply JSON");
        let apply_json: serde_json::Value = serde_json::from_str(&apply_json_text).expect("valid apply JSON");
        assert_eq!(apply_json["action"], "apply");
        assert_eq!(apply_json["output_path"], output_path.display().to_string());

        let human_text = render_report(&apply_report, false).expect("render human report");
        assert!(human_text.starts_with("store delta apply ok:"));
        assert!(human_text.contains("wire_ratio_ppm="));
        assert!(human_text.ends_with('\n'));
    }

    #[test]
    fn store_delta_identical_empty_zero_limit_and_apply_target_ceiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let empty_path = dir.path().join("empty.bin");
        let env_identical = dir.path().join("identical.envelope.json");
        let env_empty = dir.path().join("empty.envelope.json");
        let out_empty = dir.path().join("reconstructed_empty.bin");

        let payload = deterministic_binary(256 * 1024, 0x3005_0000_0000_0005);
        fs::write(&base_path, &payload).expect("write base");
        fs::write(&empty_path, b"").expect("write empty");

        // Identical files -> 0 wire bytes, 0 ppm ratio, 10_000 bps savings.
        let identical = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: base_path.clone(),
            output: env_identical,
            max_payload_bytes: None,
        })
        .expect("identical plan must succeed");
        assert_eq!(identical.wire_bytes, 0);
        assert_eq!(identical.wire_ratio_ppm, 0);
        assert_eq!(identical.savings_bps, 10_000);
        assert_eq!(identical.transferred_chunks, 0);

        // Truncation to empty target -> 0 wire bytes and reconstructs an empty file.
        let to_empty = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: empty_path,
            output: env_empty.clone(),
            max_payload_bytes: None,
        })
        .expect("plan to empty must succeed");
        assert_eq!(to_empty.target_bytes, 0);
        assert_eq!(to_empty.wire_bytes, 0);
        assert_eq!(to_empty.wire_ratio_ppm, 0);
        let applied_empty = execute_action(&StoreDeltaAction::Apply {
            base: base_path,
            delta: env_empty,
            output: out_empty.clone(),
            max_payload_bytes: None,
        })
        .expect("apply empty target must succeed");
        assert_eq!(applied_empty.target_bytes, 0);
        assert!(fs::read(&out_empty).expect("read empty output").is_empty());

        // Zero --max-payload-bytes fails closed before reading files.
        let zero_err = execute_action(&StoreDeltaAction::Plan {
            base: dir.path().join("nonexistent_a.bin"),
            target: dir.path().join("nonexistent_b.bin"),
            output: dir.path().join("never_written.json"),
            max_payload_bytes: Some(0),
        })
        .expect_err("zero max_payload_bytes must fail closed");
        assert!(zero_err.to_string().contains("greater than zero"), "unexpected error: {zero_err}");

        // Small base <= ceiling, larger target > ceiling: apply must reject envelope target bound without
        // writing output.
        let small_base = dir.path().join("small_base.bin");
        let larger_target = dir.path().join("larger_target.bin");
        let grow_env = dir.path().join("grow.envelope.json");
        let grow_out = dir.path().join("grow_out.bin");
        fs::write(&small_base, vec![0x11u8; 512]).expect("write small base");
        fs::write(&larger_target, deterministic_binary(8192, 0x3006_0000_0000_0006)).expect("write larger target");
        let _ = execute_action(&StoreDeltaAction::Plan {
            base: small_base.clone(),
            target: larger_target,
            output: grow_env.clone(),
            max_payload_bytes: None,
        })
        .expect("unbounded plan must succeed");

        let grow_err = execute_action(&StoreDeltaAction::Apply {
            base: small_base,
            delta: grow_env,
            output: grow_out.clone(),
            max_payload_bytes: Some(1024),
        })
        .expect_err("apply exceeding target payload ceiling must fail closed");
        assert!(grow_err.to_string().contains("exceeds configured bound"), "unexpected error: {grow_err}");
        assert!(!grow_out.exists(), "output file must NOT be created when target exceeds apply ceiling");
    }
}
