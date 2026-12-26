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
use std::path::PathBuf;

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
/// Closed allowlist of honest single-host provenance classes permitted for local store
/// verification receipts. Higher-claim classes such as `deterministic_chaoscontrol_vm` and
/// `cross_host_live` are explicitly rejected fail-closed.
pub const ALLOWED_STORE_PROVENANCE_CLASSES: [&str; 4] = [
    "fresh_physical_host",
    "hermetic_local_vm",
    "loopback_unit",
    "cassette_replay",
];
/// Mandatory baseline non-claim attached to every store verification receipt.
pub const DEFAULT_STORE_VERIFICATION_NON_CLAIM: &str =
    "store-verification-receipt-does-not-prove-chaoscontrol-vm-or-cross-host-quorum";

const FLEET_TCB_CLOSURE_DIGEST_DOMAIN: &str = "onixos.rising-tide.fleet-tcb-closure.v1";
const MAX_REPO_REV_BYTES: usize = 128;
const MAX_HOST_BYTES: usize = 255;
const MAX_HOSTNAME_FILE_BYTES: u64 = 1_024;
const MAX_EXECUTING_BIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const EXECUTING_BIN_HASH_BUFFER_BYTES: usize = 65_536;
const VERIFIED_STATUS: &str = "verified";

/// Optional operator overrides for Rising-Tide receipt metadata.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RisingTideReceiptParams<'a> {
    pub provenance_class: Option<&'a str>,
    pub host: Option<&'a str>,
    pub repo_rev: Option<&'a str>,
}

/// Canonical `onixos.rising-tide-evidence.v1` verification receipt compatible with
/// `onix conformance --fleet-capability-report --receipts-dir`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RisingTideEvidenceReceipt {
    pub schema: String,
    pub repo: String,
    pub repo_rev: String,
    pub provenance_class: String,
    pub status: String,
    pub subject_digest_blake3: String,
    pub executing_bin_blake3: String,
    pub host: String,
    pub arch: String,
    pub host_arch: String,
    pub verify_kvm: bool,
    pub live_npkg_exec: bool,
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
    let mut non_claims = vec![DEFAULT_STORE_VERIFICATION_NON_CLAIM.to_string()];
    for claim in &report.non_claims {
        let trimmed = claim.trim();
        if !trimmed.is_empty() && !non_claims.iter().any(|existing| existing == trimmed) {
            non_claims.push(trimmed.to_string());
        }
    }
    build_verified_receipt(subject_digest_blake3, non_claims, params)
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
/// same-directory temporary file, `sync_all`, and atomic rename (`persist`), rejecting any
/// symlinked ancestor directory or non-regular target file fail-closed.
pub fn write_rising_tide_receipt_atomic(path: &Path, receipt: &RisingTideEvidenceReceipt) -> Result<(), Error> {
    validate_source_path_no_traversal(path)?;
    validate_receipt_invariants(receipt)?;

    let parent_dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    verify_parent_ancestors_no_symlinks(parent_dir)?;
    verify_receipt_target_slot(path)?;

    fs::create_dir_all(parent_dir).map_err(|error| {
        Error::Store(format!("creating parent directory '{}' for Rising-Tide receipt: {error}", parent_dir.display()))
    })?;
    verify_parent_ancestors_no_symlinks(parent_dir)?;
    verify_existing_parent_dir(parent_dir)?;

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

    verify_parent_ancestors_no_symlinks(parent_dir)?;
    verify_receipt_target_slot(path)?;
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
    let repo_rev = resolve_repo_rev(params.repo_rev)?;
    let provenance_class = resolve_provenance_class(params.provenance_class)?;
    let host = resolve_host(params.host)?;
    let executing_bin_blake3 = hash_current_executable_blake3()?;
    let arch = std::env::consts::ARCH.to_string();
    let receipt = RisingTideEvidenceReceipt {
        schema: RISING_TIDE_EVIDENCE_SCHEMA_V1.to_string(),
        repo: RISING_TIDE_REPO_MANTLE.to_string(),
        repo_rev,
        provenance_class,
        status: VERIFIED_STATUS.to_string(),
        subject_digest_blake3,
        executing_bin_blake3,
        host,
        arch: arch.clone(),
        host_arch: arch,
        verify_kvm: false,
        live_npkg_exec: false,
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
    validate_repo_rev(&receipt.repo_rev)?;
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
    if !is_canonical_blake3_hex(&receipt.executing_bin_blake3) {
        return Err(Error::Store(format!(
            "Rising-Tide receipt executing_bin_blake3 '{}' must be canonical 64-char lowercase hex",
            receipt.executing_bin_blake3
        )));
    }
    validate_provenance_class(&receipt.provenance_class)?;
    validate_host(&receipt.host)?;
    if receipt.arch.trim().is_empty() || receipt.host_arch != receipt.arch {
        return Err(Error::Store(format!(
            "Rising-Tide receipt arch '{}' and host_arch '{}' must be non-empty and identical",
            receipt.arch, receipt.host_arch
        )));
    }
    if receipt.verify_kvm {
        return Err(Error::Store("Rising-Tide store verification receipt must record verify_kvm=false".to_string()));
    }
    if receipt.live_npkg_exec {
        return Err(Error::Store(
            "Rising-Tide store verification receipt must record live_npkg_exec=false".to_string(),
        ));
    }
    if receipt.non_claims.is_empty() || receipt.non_claims.iter().any(|claim| claim.trim().is_empty()) {
        return Err(Error::Store("Rising-Tide receipt non_claims must be non-empty".to_string()));
    }
    Ok(())
}

fn verify_parent_ancestors_no_symlinks(parent_dir: &Path) -> Result<(), Error> {
    let mut prefix = PathBuf::new();
    for component in parent_dir.components() {
        prefix.push(component.as_os_str());
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::Store(format!(
                        "refusing to write Rising-Tide receipt through symlinked parent directory '{}'",
                        prefix.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(Error::Store(format!(
                        "Rising-Tide receipt parent path component '{}' is not a directory",
                        prefix.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                break;
            }
            Err(error) => {
                return Err(Error::Store(format!(
                    "inspecting Rising-Tide receipt parent directory component '{}': {error}",
                    prefix.display()
                )));
            }
        }
    }
    Ok(())
}

fn verify_existing_parent_dir(parent_dir: &Path) -> Result<(), Error> {
    let meta = fs::symlink_metadata(parent_dir).map_err(|error| {
        Error::Store(format!("inspecting Rising-Tide receipt parent directory '{}': {error}", parent_dir.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(Error::Store(format!(
            "refusing to write Rising-Tide receipt into symlinked parent directory '{}'",
            parent_dir.display()
        )));
    }
    if !meta.file_type().is_dir() {
        return Err(Error::Store(format!(
            "Rising-Tide receipt parent '{}' must be a real directory",
            parent_dir.display()
        )));
    }
    Ok(())
}

fn verify_receipt_target_slot(path: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Error::Store(format!(
                    "refusing to write Rising-Tide receipt through symlink '{}'",
                    path.display()
                )));
            }
            if meta.file_type().is_dir() {
                return Err(Error::Store(format!(
                    "refusing to write Rising-Tide receipt onto directory '{}'",
                    path.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Err(Error::Store(format!(
                    "refusing to write Rising-Tide receipt onto non-regular file '{}'",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::Store(format!("inspecting Rising-Tide receipt target '{}': {error}", path.display()))),
    }
}

fn resolve_repo_rev(explicit: Option<&str>) -> Result<String, Error> {
    match explicit {
        Some(raw) => validate_repo_rev(raw),
        None => {
            let compiled = option_env!("MANTLE_GIT_REV").unwrap_or(env!("CARGO_PKG_VERSION"));
            validate_repo_rev(compiled)
        }
    }
}

fn validate_repo_rev(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_REPO_REV_BYTES {
        return Err(Error::Store(format!("Rising-Tide repo_rev must be 1..={MAX_REPO_REV_BYTES} bytes")));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::Store(format!(
            "Rising-Tide repo_rev '{trimmed}' contains whitespace or non-ASCII characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn resolve_provenance_class(explicit: Option<&str>) -> Result<String, Error> {
    match explicit {
        Some(raw) => validate_provenance_class(raw),
        None => Ok(DEFAULT_RISING_TIDE_PROVENANCE_CLASS.to_string()),
    }
}

fn validate_provenance_class(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if !ALLOWED_STORE_PROVENANCE_CLASSES.contains(&trimmed) {
        return Err(Error::Store(format!(
            "Rising-Tide provenance_class '{trimmed}' is not permitted for local store verification (allowed: {})",
            ALLOWED_STORE_PROVENANCE_CLASSES.join(", ")
        )));
    }
    Ok(trimmed.to_string())
}

fn hash_current_executable_blake3() -> Result<String, Error> {
    let exe_path = std::env::current_exe()
        .map_err(|error| Error::Store(format!("resolving executing binary path for Rising-Tide receipt: {error}")))?;
    let canonical_exe = fs::canonicalize(&exe_path).map_err(|error| {
        Error::Store(format!(
            "canonicalizing executing binary '{}' for Rising-Tide receipt: {error}",
            exe_path.display()
        ))
    })?;
    let meta = fs::symlink_metadata(&canonical_exe).map_err(|error| {
        Error::Store(format!(
            "inspecting executing binary '{}' for Rising-Tide receipt: {error}",
            canonical_exe.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(Error::Store(format!(
            "executing binary '{}' is not a regular non-symlink file",
            canonical_exe.display()
        )));
    }
    if meta.len() > MAX_EXECUTING_BIN_BYTES {
        return Err(Error::Store(format!(
            "executing binary '{}' size {} exceeds bound {MAX_EXECUTING_BIN_BYTES} bytes",
            canonical_exe.display(),
            meta.len()
        )));
    }
    let mut file = fs::File::open(&canonical_exe).map_err(|error| {
        Error::Store(format!("opening executing binary '{}' for Rising-Tide receipt: {error}", canonical_exe.display()))
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; EXECUTING_BIN_HASH_BUFFER_BYTES];
    let mut total_bytes: u64 = 0;
    loop {
        let read_len = file.read(&mut buf).map_err(|error| {
            Error::Store(format!(
                "reading executing binary '{}' for Rising-Tide receipt: {error}",
                canonical_exe.display()
            ))
        })?;
        if read_len == 0 {
            break;
        }
        let chunk_len =
            u64::try_from(read_len).map_err(|_| Error::Store("executing binary read chunk exceeds u64".to_string()))?;
        total_bytes = total_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| Error::Store("executing binary byte counter overflowed u64".to_string()))?;
        if total_bytes > MAX_EXECUTING_BIN_BYTES {
            return Err(Error::Store(format!(
                "executing binary '{}' grew past bound {MAX_EXECUTING_BIN_BYTES} bytes while hashing",
                canonical_exe.display()
            )));
        }
        hasher.update(&buf[..read_len]);
    }
    if total_bytes == 0 {
        return Err(Error::Store(format!("executing binary '{}' is empty (0 bytes)", canonical_exe.display())));
    }
    Ok(hasher.finalize().to_hex().to_string())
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
            manifest_blake3: "aa".repeat(32),
            manifest_root_pinned: true,
            nld1_cic_replayed: false,
            lms_signature_verified: false,
            bundle_count: 1,
            total_dual_isa_kernels: 4,
            bundles: vec![VerifiedTcbBundleReport {
                bundle_id: "fleet-crypto-tcb".to_string(),
                filename: "fleet-crypto-tcb.npkg".to_string(),
                blake3: crate::Blake3Hex::from_bytes(&[0x11; 32]),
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
            non_claims: vec![
                "Does not replay embedded NLD1 Lean 4.35 CIC proofs through NoStdLeanKernel.".to_string(),
                "Does not verify SP 800-208 LMS/HSS cryptographic publisher signatures.".to_string(),
            ],
        }
    }

    #[test]
    fn tcb_receipt_builds_deterministically_with_onixos_fields_and_writes_atomically() {
        let report_a = sample_tcb_report();
        let mut report_b = sample_tcb_report();
        report_b.ca_dir = "/tmp/other-location".to_string();

        let receipt_a = build_rising_tide_receipt_for_tcb(&report_a, &RisingTideReceiptParams {
            provenance_class: None,
            host: Some("britton-desktop"),
            repo_rev: Some("a5acc317f"),
        })
        .expect("build receipt a");
        let receipt_b = build_rising_tide_receipt_for_tcb(&report_b, &RisingTideReceiptParams {
            provenance_class: None,
            host: Some("britton-desktop"),
            repo_rev: Some("a5acc317f"),
        })
        .expect("build receipt b");

        assert_eq!(receipt_a, receipt_b, "subject digest must be location-independent");
        assert_eq!(receipt_a.schema, RISING_TIDE_EVIDENCE_SCHEMA_V1);
        assert_eq!(receipt_a.repo, RISING_TIDE_REPO_MANTLE);
        assert_eq!(receipt_a.repo_rev, "a5acc317f");
        assert_eq!(receipt_a.provenance_class, DEFAULT_RISING_TIDE_PROVENANCE_CLASS);
        assert_eq!(receipt_a.status, "verified");
        assert_eq!(receipt_a.host, "britton-desktop");
        assert_eq!(receipt_a.arch, std::env::consts::ARCH);
        assert_eq!(receipt_a.host_arch, std::env::consts::ARCH);
        assert!(!receipt_a.verify_kvm);
        assert!(!receipt_a.live_npkg_exec);
        assert_eq!(receipt_a.non_claims, vec![
            DEFAULT_STORE_VERIFICATION_NON_CLAIM.to_string(),
            "Does not replay embedded NLD1 Lean 4.35 CIC proofs through NoStdLeanKernel.".to_string(),
            "Does not verify SP 800-208 LMS/HSS cryptographic publisher signatures.".to_string(),
        ]);
        assert!(is_canonical_blake3_hex(&receipt_a.subject_digest_blake3));
        assert!(is_canonical_blake3_hex(&receipt_a.executing_bin_blake3));

        // Default repo_rev falls back to non-empty ASCII package/git rev.
        let default_rev_receipt = build_rising_tide_receipt_for_tcb(&report_a, &RisingTideReceiptParams {
            provenance_class: Some("loopback_unit"),
            host: Some("britton-desktop"),
            repo_rev: None,
        })
        .expect("default repo_rev receipt");
        assert!(!default_rev_receipt.repo_rev.is_empty());
        assert_eq!(default_rev_receipt.provenance_class, "loopback_unit");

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
    fn receipt_enforces_closed_provenance_allowlist_and_rejects_disallowed_classes() {
        let mut bad_report = sample_tcb_report();
        bad_report.status = "failed".to_string();
        assert!(build_rising_tide_receipt_for_tcb(&bad_report, &RisingTideReceiptParams::default()).is_err());

        let ok_report = sample_tcb_report();
        for allowed in ALLOWED_STORE_PROVENANCE_CLASSES {
            let receipt = build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
                provenance_class: Some(allowed),
                host: Some("host-1"),
                repo_rev: None,
            })
            .expect("allowed provenance class must pass");
            assert_eq!(receipt.provenance_class, allowed);
        }

        for rejected in [
            "deterministic_chaoscontrol_vm",
            "cross_host_live",
            "synthetic_fake",
            "ci_ephemeral",
            "bad class with spaces",
            "",
        ] {
            let err = build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
                provenance_class: Some(rejected),
                host: Some("host-1"),
                repo_rev: None,
            })
            .expect_err("disallowed provenance class must fail closed");
            assert!(
                err.to_string().contains("not permitted for local store verification"),
                "unexpected error for '{rejected}': {err}"
            );
        }

        assert!(
            build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
                provenance_class: Some("hermetic_local_vm"),
                host: Some("bad host"),
                repo_rev: None,
            })
            .is_err()
        );
        assert!(
            build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
                provenance_class: Some("hermetic_local_vm"),
                host: Some("host-1"),
                repo_rev: Some("bad rev with space"),
            })
            .is_err()
        );

        let receipt = build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
            provenance_class: Some("hermetic_local_vm"),
            host: Some("host-1"),
            repo_rev: None,
        })
        .expect("valid receipt");
        assert!(write_rising_tide_receipt_atomic(Path::new("/tmp/../escape.json"), &receipt).is_err());
    }

    #[test]
    fn receipt_atomic_writer_rejects_symlink_target_and_symlink_parent_directory() {
        let ok_report = sample_tcb_report();
        let receipt = build_rising_tide_receipt_for_tcb(&ok_report, &RisingTideReceiptParams {
            provenance_class: Some("loopback_unit"),
            host: Some("host-1"),
            repo_rev: None,
        })
        .expect("valid receipt");

        let temp = tempfile::tempdir().expect("tempdir");
        let real_dir = temp.path().join("real-dir");
        fs::create_dir_all(&real_dir).expect("mkdir real_dir");

        // Writing onto a directory must fail closed.
        let dir_err = write_rising_tide_receipt_atomic(&real_dir, &receipt).expect_err("directory target must fail");
        assert!(dir_err.to_string().contains("onto directory"), "unexpected error: {dir_err}");

        #[cfg(unix)]
        {
            // 1. Symlink target must fail closed without touching the target file.
            let victim = real_dir.join("victim.json");
            fs::write(&victim, b"preserve-me").expect("write victim");
            let sym_target = temp.path().join("receipt-link.json");
            std::os::unix::fs::symlink(&victim, &sym_target).expect("create symlink target");
            let sym_target_err =
                write_rising_tide_receipt_atomic(&sym_target, &receipt).expect_err("symlink target must fail closed");
            assert!(
                sym_target_err.to_string().contains("through symlink"),
                "unexpected symlink target error: {sym_target_err}"
            );
            assert_eq!(fs::read(&victim).expect("read victim"), b"preserve-me");

            // 2. Symlink parent directory (direct parent and ancestor) must fail closed.
            let sym_parent = temp.path().join("sym-parent");
            std::os::unix::fs::symlink(&real_dir, &sym_parent).expect("create symlink parent");
            let via_sym_parent = sym_parent.join("receipt.json");
            let sym_parent_err = write_rising_tide_receipt_atomic(&via_sym_parent, &receipt)
                .expect_err("symlink parent directory must fail closed");
            assert!(
                sym_parent_err.to_string().contains("symlinked parent directory"),
                "unexpected symlink parent error: {sym_parent_err}"
            );

            let via_sym_ancestor = sym_parent.join("sub/nested/receipt.json");
            let sym_ancestor_err = write_rising_tide_receipt_atomic(&via_sym_ancestor, &receipt)
                .expect_err("symlink ancestor directory must fail closed");
            assert!(
                sym_ancestor_err.to_string().contains("symlinked parent directory"),
                "unexpected symlink ancestor error: {sym_ancestor_err}"
            );
            assert!(!real_dir.join("sub").exists(), "must not create dirs through symlinked ancestor");
        }
    }
}
