#![forbid(unsafe_code)]
//! Canonical `onixos.rising-tide-evidence.v1` receipt builder and atomic publisher.
//!
//! Used by `mantle store verify-tcb --emit-rising-tide-receipt <PATH>` and
//! `mantle store verify-guest-image --emit-rising-tide-receipt <PATH>` to emit a durable,
//! crash-safe verification receipt ONLY after fail-closed verification succeeds.

use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

use crate::Error;
use crate::commit_tree::is_canonical_blake3_hex;
use crate::guest_image::VerifyGuestImageReport;
use crate::ingest::VerifyTcbReport;
use crate::ingest::validate_source_path_no_traversal;

/// Canonical Rising-Tide evidence receipt schema identifier.
pub const RISING_TIDE_EVIDENCE_SCHEMA_V1: &str = "onixos.rising-tide-evidence.v1";
/// Canonical repository identifier recorded on Mantle verification receipts.
pub const RISING_TIDE_REPO_MANTLE: &str = "Mantle";
/// Default provenance class recorded when `--provenance-class` is omitted.
pub const DEFAULT_RISING_TIDE_PROVENANCE_CLASS: &str = "fresh_physical_host";
/// Mandatory baseline non-claim attached to every store verification receipt.
pub const DEFAULT_STORE_VERIFICATION_NON_CLAIM: &str =
    "store-verification-receipt-does-not-prove-chaoscontrol-vm-or-cross-host-quorum";

const FLEET_TCB_CLOSURE_DIGEST_DOMAIN: &str = "onixos.rising-tide.fleet-tcb-closure.v1";
const MAX_PROVENANCE_CLASS_BYTES: usize = 128;
const MAX_HOST_BYTES: usize = 255;
const MAX_HOSTNAME_FILE_BYTES: u64 = 1_024;
const VERIFIED_STATUS: &str = "verified";

/// Optional operator overrides for Rising-Tide receipt metadata.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RisingTideReceiptParams<'a> {
    pub provenance_class: Option<&'a str>,
    pub host: Option<&'a str>,
}

/// Canonical `onixos.rising-tide-evidence.v1` verification receipt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RisingTideEvidenceReceipt {
    pub schema: String,
    pub repo: String,
    pub provenance_class: String,
    pub status: String,
    pub subject_digest_blake3: String,
    pub host: String,
    pub arch: String,
    pub non_claims: Vec<String>,
}

/// Compute a deterministic, location-independent BLAKE3 closure digest over a verified
/// Fleet Security TCB report (`fleet-tcb-pins.json` schema + sorted verified bundle digests).
pub fn compute_verify_tcb_subject_digest(report: &VerifyTcbReport) -> String {
    let mut bundles: Vec<_> = report.bundles.iter().collect();
    bundles.sort_by(|lhs, rhs| lhs.bundle_id.cmp(&rhs.bundle_id).then_with(|| lhs.filename.cmp(&rhs.filename)));

    let mut hasher = blake3::Hasher::new();
    hasher.update(FLEET_TCB_CLOSURE_DIGEST_DOMAIN.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(report.manifest_schema.as_bytes());
    hasher.update(&[0u8]);
    let bundle_count = u64::try_from(bundles.len()).unwrap_or(u64::MAX);
    hasher.update(&bundle_count.to_le_bytes());

    for bundle in bundles {
        hasher.update(bundle.bundle_id.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(bundle.filename.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(bundle.blake3.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(bundle.spec_id.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(bundle.artifact_blake3.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(bundle.proof_table_blake3.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(&bundle.dual_isa_kernels.to_le_bytes());
        let isa_count = u64::try_from(bundle.isas.len()).unwrap_or(u64::MAX);
        hasher.update(&isa_count.to_le_bytes());
        for isa in &bundle.isas {
            hasher.update(isa.as_bytes());
            hasher.update(&[0u8]);
        }
    }

    hasher.finalize().to_hex().to_string()
}

/// Build a canonical `onixos.rising-tide-evidence.v1` receipt from a passing `verify-tcb` report.
pub fn build_rising_tide_receipt_for_tcb(
    report: &VerifyTcbReport,
    params: &RisingTideReceiptParams<'_>,
) -> Result<RisingTideEvidenceReceipt, Error> {
    if report.status != VERIFIED_STATUS {
        return Err(Error::Store(format!(
            "refusing to emit Rising-Tide receipt for non-verified TCB status '{}'",
            report.status
        )));
    }
    if report.bundles.is_empty() {
        return Err(Error::Store("refusing to emit Rising-Tide receipt for empty TCB bundle set".to_string()));
    }
    let subject_digest_blake3 = compute_verify_tcb_subject_digest(report);
    build_verified_receipt(subject_digest_blake3, vec![DEFAULT_STORE_VERIFICATION_NON_CLAIM.to_string()], params)
}

/// Build a canonical `onixos.rising-tide-evidence.v1` receipt from a passing `verify-guest-image`
/// report.
pub fn build_rising_tide_receipt_for_guest_image(
    report: &VerifyGuestImageReport,
    params: &RisingTideReceiptParams<'_>,
) -> Result<RisingTideEvidenceReceipt, Error> {
    if report.status != VERIFIED_STATUS {
        return Err(Error::Store(format!(
            "refusing to emit Rising-Tide receipt for non-verified guest-image status '{}'",
            report.status
        )));
    }
    let mut non_claims = vec![DEFAULT_STORE_VERIFICATION_NON_CLAIM.to_string()];
    for claim in &report.non_claims {
        let trimmed = claim.trim();
        if !trimmed.is_empty() && !non_claims.iter().any(|existing| existing == trimmed) {
            non_claims.push(trimmed.to_string());
        }
    }
    build_verified_receipt(report.closure_digest_blake3.clone(), non_claims, params)
}

/// Atomically publish a canonical `onixos.rising-tide-evidence.v1` JSON receipt using a
/// same-directory temporary file, `sync_all`, and atomic rename (`persist`).
pub fn write_rising_tide_receipt_atomic(path: &Path, receipt: &RisingTideEvidenceReceipt) -> Result<(), Error> {
    validate_source_path_no_traversal(path)?;
    validate_receipt_invariants(receipt)?;

    if let Ok(existing_meta) = fs::symlink_metadata(path) {
        if existing_meta.file_type().is_symlink() {
            return Err(Error::Store(format!(
                "refusing to write Rising-Tide receipt through symlink '{}'",
                path.display()
            )));
        }
        if existing_meta.file_type().is_dir() {
            return Err(Error::Store(format!(
                "refusing to write Rising-Tide receipt onto directory '{}'",
                path.display()
            )));
        }
    }

    let parent_dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent_dir).map_err(|error| {
        Error::Store(format!("creating parent directory '{}' for Rising-Tide receipt: {error}", parent_dir.display()))
    })?;

    let mut json_bytes = serde_json::to_vec_pretty(receipt)
        .map_err(|error| Error::Store(format!("serializing Rising-Tide receipt JSON: {error}")))?;
    json_bytes.push(b'\n');

    let mut temp = tempfile::Builder::new()
        .prefix(".rising-tide-receipt-")
        .suffix(".tmp")
        .tempfile_in(parent_dir)
        .map_err(|error| {
            Error::Store(format!(
                "creating staging temp file in '{}' for Rising-Tide receipt: {error}",
                parent_dir.display()
            ))
        })?;
    temp.write_all(&json_bytes).map_err(|error| {
        Error::Store(format!("writing staging Rising-Tide receipt for '{}': {error}", path.display()))
    })?;
    temp.flush().map_err(|error| {
        Error::Store(format!("flushing staging Rising-Tide receipt for '{}': {error}", path.display()))
    })?;
    temp.as_file().sync_all().map_err(|error| {
        Error::Store(format!("syncing staging Rising-Tide receipt for '{}': {error}", path.display()))
    })?;
    temp.persist(path).map_err(|error| {
        Error::Store(format!("atomically renaming Rising-Tide receipt to '{}': {}", path.display(), error.error))
    })?;

    sync_directory_best_effort(parent_dir)?;
    Ok(())
}

fn build_verified_receipt(
    subject_digest_blake3: String,
    non_claims: Vec<String>,
    params: &RisingTideReceiptParams<'_>,
) -> Result<RisingTideEvidenceReceipt, Error> {
    let provenance_class = resolve_provenance_class(params.provenance_class)?;
    let host = resolve_host(params.host)?;
    let receipt = RisingTideEvidenceReceipt {
        schema: RISING_TIDE_EVIDENCE_SCHEMA_V1.to_string(),
        repo: RISING_TIDE_REPO_MANTLE.to_string(),
        provenance_class,
        status: VERIFIED_STATUS.to_string(),
        subject_digest_blake3,
        host,
        arch: std::env::consts::ARCH.to_string(),
        non_claims,
    };
    validate_receipt_invariants(&receipt)?;
    Ok(receipt)
}

fn validate_receipt_invariants(receipt: &RisingTideEvidenceReceipt) -> Result<(), Error> {
    if receipt.schema != RISING_TIDE_EVIDENCE_SCHEMA_V1 {
        return Err(Error::Store(format!(
            "invalid Rising-Tide receipt schema '{}' (expected '{RISING_TIDE_EVIDENCE_SCHEMA_V1}')",
            receipt.schema
        )));
    }
    if receipt.repo != RISING_TIDE_REPO_MANTLE {
        return Err(Error::Store(format!(
            "invalid Rising-Tide receipt repo '{}' (expected '{RISING_TIDE_REPO_MANTLE}')",
            receipt.repo
        )));
    }
    if receipt.status != VERIFIED_STATUS {
        return Err(Error::Store(format!(
            "refusing to publish Rising-Tide receipt with non-verified status '{}'",
            receipt.status
        )));
    }
    if !is_canonical_blake3_hex(&receipt.subject_digest_blake3) {
        return Err(Error::Store(format!(
            "Rising-Tide receipt subject_digest_blake3 '{}' must be canonical 64-char lowercase hex",
            receipt.subject_digest_blake3
        )));
    }
    validate_provenance_class(&receipt.provenance_class)?;
    validate_host(&receipt.host)?;
    if receipt.arch.trim().is_empty() {
        return Err(Error::Store("Rising-Tide receipt arch must be non-empty".to_string()));
    }
    if receipt.non_claims.is_empty() || receipt.non_claims.iter().any(|claim| claim.trim().is_empty()) {
        return Err(Error::Store("Rising-Tide receipt non_claims must be non-empty".to_string()));
    }
    Ok(())
}

fn resolve_provenance_class(explicit: Option<&str>) -> Result<String, Error> {
    match explicit {
        Some(raw) => validate_provenance_class(raw),
        None => Ok(DEFAULT_RISING_TIDE_PROVENANCE_CLASS.to_string()),
    }
}

fn validate_provenance_class(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PROVENANCE_CLASS_BYTES {
        return Err(Error::Store(format!(
            "Rising-Tide provenance_class must be 1..={MAX_PROVENANCE_CLASS_BYTES} bytes"
        )));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
        return Err(Error::Store(format!("Rising-Tide provenance_class '{trimmed}' contains invalid characters")));
    }
    Ok(trimmed.to_string())
}

fn resolve_host(explicit: Option<&str>) -> Result<String, Error> {
    if let Some(raw) = explicit {
        return validate_host(raw);
    }
    if let Some(kernel_host) = read_trimmed_hostname_file(Path::new("/proc/sys/kernel/hostname"))
        && let Ok(valid) = validate_host(&kernel_host)
    {
        return Ok(valid);
    }
    if let Some(etc_host) = read_trimmed_hostname_file(Path::new("/etc/hostname"))
        && let Ok(valid) = validate_host(&etc_host)
    {
        return Ok(valid);
    }
    for env_key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(env_key)
            && let Ok(valid) = validate_host(&val)
        {
            return Ok(valid);
        }
    }
    Ok("unknown-host".to_string())
}

fn validate_host(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_HOST_BYTES {
        return Err(Error::Store(format!("Rising-Tide host must be 1..={MAX_HOST_BYTES} bytes")));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::Store(format!("Rising-Tide host '{trimmed}' contains whitespace or control characters")));
    }
    Ok(trimmed.to_string())
}

fn read_trimmed_hostname_file(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_HOSTNAME_FILE_BYTES).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8(buf).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn sync_directory_best_effort(dir: &Path) -> Result<(), Error> {
    match fs::File::open(dir) {
        Ok(dir_file) => match dir_file.sync_all() {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::Unsupported
                ) =>
            {
                Ok(())
            }
            Err(error) => {
                Err(Error::Store(format!("syncing Rising-Tide receipt parent directory '{}': {error}", dir.display())))
            }
        },
        Err(error)
            if matches!(error.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported) =>
        {
            Ok(())
        }
        Err(error) => {
            Err(Error::Store(format!("opening Rising-Tide receipt parent directory '{}': {error}", dir.display())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::VerifiedTcbBundleReport;

    fn sample_tcb_report() -> VerifyTcbReport {
        VerifyTcbReport {
            schema: "mantle.store.verify-tcb.v1".to_string(),
            status: "verified".to_string(),
            ca_dir: "/mantle/store/sample-tcb".to_string(),
            manifest_schema: "noble-fleet-tcb-npkg-v3-manifest/v1".to_string(),
            bundle_count: 1,
            total_dual_isa_kernels: 4,
            bundles: vec![VerifiedTcbBundleReport {
                bundle_id: "fleet-crypto-tcb".to_string(),
                filename: "fleet-crypto-tcb.npkg".to_string(),
                blake3: "11".repeat(32),
                spec_id: "22".repeat(32),
                artifact_blake3: "33".repeat(32),
                proof_table_blake3: "44".repeat(32),
                version: 3,
                flags: 0x69,
                verification_depth: 3,
                total_file_len: 1024,
                proof_table_off: 576,
                proof_table_len: 384,
                proof_entry_count: 8,
                dual_isa_kernels: 4,
                isas: vec!["x86_64".to_string(), "aarch64".to_string()],
            }],
        }
    }

    #[test]
    fn tcb_receipt_builds_deterministically_and_writes_atomically() {
        let report_a = sample_tcb_report();
        let mut report_b = sample_tcb_report();
        report_b.ca_dir = "/tmp/other-location".to_string();

        let receipt_a = build_rising_tide_receipt_for_tcb(&report_a, &RisingTideReceiptParams {
            provenance_class: None,
            host: Some("britton-desktop"),
        })
        .expect("build receipt a");
        let receipt_b = build_rising_tide_receipt_for_tcb(&report_b, &RisingTideReceiptParams {
            provenance_class: None,
            host: Some("britton-desktop"),
        })
        .expect("build receipt b");

        assert_eq!(receipt_a, receipt_b, "subject digest must be location-independent");
        assert_eq!(receipt_a.schema, RISING_TIDE_EVIDENCE_SCHEMA_V1);
        assert_eq!(receipt_a.repo, RISING_TIDE_REPO_MANTLE);
        assert_eq!(receipt_a.provenance_class, DEFAULT_RISING_TIDE_PROVENANCE_CLASS);
        assert_eq!(receipt_a.status, "verified");
        assert_eq!(receipt_a.host, "britton-desktop");
        assert_eq!(receipt_a.arch, std::env::consts::ARCH);
        assert_eq!(receipt_a.non_claims, vec![DEFAULT_STORE_VERIFICATION_NON_CLAIM.to_string()]);
        assert!(is_canonical_blake3_hex(&receipt_a.subject_digest_blake3));

        let temp = tempfile::tempdir().expect("tempdir");
        let receipt_path = temp.path().join("nested/receipt.json");
        write_rising_tide_receipt_atomic(&receipt_path, &receipt_a).expect("write receipt");
        let parsed: RisingTideEvidenceReceipt =
            serde_json::from_slice(&fs::read(&receipt_path).expect("read receipt")).expect("parse receipt");
        assert_eq!(parsed, receipt_a);

        // No staging temp files left behind.
        let leftovers = fs::read_dir(receipt_path.parent().expect("parent"))
            .expect("read dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".rising-tide-receipt-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn receipt_rejects_non_verified_status_invalid_provenance_and_traversal() {
        let mut bad_report = sample_tcb_report();
        bad_report.status = "failed".to_string();
        assert!(build_rising_tide_receipt_for_tcb(&bad_report, &RisingTideReceiptParams::default()).is_err());

        let ok_report = sample_tcb_report();
        assert!(
            build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
                provenance_class: Some("bad class with spaces"),
                host: Some("host-1"),
            })
            .is_err()
        );
        assert!(
            build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
                provenance_class: Some("ci_ephemeral"),
                host: Some("bad host"),
            })
            .is_err()
        );

        let receipt = build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
            provenance_class: Some("ci_ephemeral"),
            host: Some("host-1"),
        })
        .expect("valid receipt");
        assert!(write_rising_tide_receipt_atomic(Path::new("/tmp/../escape.json"), &receipt).is_err());
    }
}
