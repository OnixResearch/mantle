#![forbid(unsafe_code)]
//! Live fail-closed verification of zero-Nix ChaosControl Mantle guest-image manifests
//! (`chaoscontrol.mantle-guest-image.v1`).
//!
//! Validates manifest structure and closure digest via
//! `crunch_attestation_core::chaos_guest_manifest`, stream-hashes every pinned guest artifact on
//! disk via BLAKE3 with constant-time 32-byte digest checks, and invokes `fleet_seal_gate`
//! (`verify_fleet_tcb_ca_dir`) whenever `fleet_tcb_ca_dir` is present.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use crunch_attestation_core::chaos_guest_manifest::GUEST_MANIFEST_BLAKE3_BYTES;
use crunch_attestation_core::chaos_guest_manifest::MantleGuestImageManifest;
use crunch_attestation_core::chaos_guest_manifest::strip_allowed_store_prefix;
use crunch_attestation_core::chaos_guest_manifest::validate_mantle_guest_image_manifest;
use crunch_attestation_core::fleet_seal_gate::ct_eq_32;
use data_encoding::HEXLOWER;
use serde::Serialize;

use crate::Error;
use crate::ingest::VerifyTcbReport;
use crate::ingest::validate_source_path_no_traversal;
use crate::ingest::verify_fleet_tcb_ca_dir;

/// Machine-readable JSON report schema emitted by `mantle store verify-guest-image --json`.
pub const VERIFY_GUEST_IMAGE_REPORT_SCHEMA: &str = "mantle.store.verify-guest-image.v1";

/// Maximum permitted size of a `chaoscontrol.mantle-guest-image.v1` JSON manifest (1 MiB).
pub const MAX_GUEST_IMAGE_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Maximum permitted size of any single guest-image artifact hashed on disk (4 GiB).
pub const MAX_GUEST_IMAGE_COMPONENT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

const HASH_STREAM_BUFFER_BYTES: usize = 65_536;

/// Verified on-disk summary of one pinned guest-image component.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedGuestComponentReport {
    pub role: String,
    pub store_path: String,
    pub blake3: String,
    pub bytes: u64,
}

/// Structured fail-closed verification report returned by [`verify_guest_image_manifest`]
/// (`mantle store verify-guest-image`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifyGuestImageReport {
    pub schema: String,
    pub status: String,
    pub manifest_path: String,
    pub manifest_schema: String,
    pub profile: String,
    pub target_arch: String,
    pub nix_free: bool,
    pub kernel_blake3: String,
    pub initrd_blake3: String,
    pub guest_bin_blake3: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rescue_bin_blake3: Option<String>,
    pub closure_digest_blake3: String,
    pub components: Vec<VerifiedGuestComponentReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fleet_tcb: Option<VerifyTcbReport>,
    pub non_claims: Vec<String>,
}

/// Verify a `chaoscontrol.mantle-guest-image.v1` manifest fail-closed against live disk contents.
///
/// When `store_root` is `None`, every logical `/nix/store/<entry>` and `/mantle/store/<entry>`
/// path in the manifest is verified directly on the host filesystem. When `store_root` is
/// `Some(dir)`, each logical store path's `<entry>` suffix is resolved strictly within `dir`
/// (rejecting any canonical escape outside `dir`).
pub fn verify_guest_image_manifest(
    manifest_path: &Path,
    store_root: Option<&Path>,
) -> Result<VerifyGuestImageReport, Error> {
    validate_source_path_no_traversal(manifest_path)?;
    let manifest_bytes =
        read_bounded_regular_file(manifest_path, MAX_GUEST_IMAGE_MANIFEST_BYTES, "guest-image manifest")?;
    let manifest: MantleGuestImageManifest = serde_json::from_slice(&manifest_bytes).map_err(|error| {
        Error::Store(format!("parsing guest-image manifest '{}': {error}", manifest_path.display()))
    })?;
    let validated = validate_mantle_guest_image_manifest(&manifest).map_err(|error| {
        Error::Store(format!("validating guest-image manifest '{}': {error}", manifest_path.display()))
    })?;

    let canonical_root = match store_root {
        Some(root) => {
            validate_source_path_no_traversal(root)?;
            let meta = fs::metadata(root).map_err(|error| {
                Error::Store(format!("inspecting guest-image store root '{}': {error}", root.display()))
            })?;
            if !meta.is_dir() {
                return Err(Error::Store(format!("guest-image store root '{}' must be a directory", root.display())));
            }
            Some(fs::canonicalize(root).map_err(|error| {
                Error::Store(format!("canonicalizing guest-image store root '{}': {error}", root.display()))
            })?)
        }
        None => None,
    };

    let mut components = Vec::with_capacity(if validated.rescue_bin_blake3.is_some() { 4 } else { 3 });
    components.push(verify_component_on_disk(
        "kernel",
        &manifest.kernel_path,
        &validated.kernel_blake3,
        store_root,
        canonical_root.as_deref(),
    )?);
    components.push(verify_component_on_disk(
        "initrd",
        &manifest.initrd_path,
        &validated.initrd_blake3,
        store_root,
        canonical_root.as_deref(),
    )?);
    components.push(verify_component_on_disk(
        "guest_bin",
        &manifest.guest_bin_path,
        &validated.guest_bin_blake3,
        store_root,
        canonical_root.as_deref(),
    )?);

    if let (Some(rescue_path), Some(rescue_digest)) =
        (manifest.rescue_bin_path.as_deref(), validated.rescue_bin_blake3.as_ref())
    {
        components.push(verify_component_on_disk(
            "rescue_bin",
            rescue_path,
            rescue_digest,
            store_root,
            canonical_root.as_deref(),
        )?);
    }

    let fleet_tcb = match manifest.fleet_tcb_ca_dir.as_deref() {
        Some(ca_dir_logical) => {
            let ca_dir_disk =
                resolve_store_disk_path("fleet_tcb_ca_dir", ca_dir_logical, store_root, canonical_root.as_deref())?;
            let tcb_report = verify_fleet_tcb_ca_dir(&ca_dir_disk).map_err(|error| {
                Error::Store(format!(
                    "guest-image fleet_tcb_ca_dir '{}' failed fleet_seal_gate verification: {error}",
                    ca_dir_logical
                ))
            })?;
            Some(tcb_report)
        }
        None => None,
    };

    assert!(manifest.nix_free, "validated guest-image manifest must be nix_free");
    assert!(!manifest.non_claims.is_empty(), "validated guest-image manifest must carry non_claims");

    Ok(VerifyGuestImageReport {
        schema: VERIFY_GUEST_IMAGE_REPORT_SCHEMA.to_string(),
        status: "verified".to_string(),
        manifest_path: manifest_path.display().to_string(),
        manifest_schema: manifest.schema,
        profile: manifest.profile,
        target_arch: manifest.target_arch,
        nix_free: manifest.nix_free,
        kernel_blake3: manifest.kernel_blake3,
        initrd_blake3: manifest.initrd_blake3,
        guest_bin_blake3: manifest.guest_bin_blake3,
        rescue_bin_blake3: manifest.rescue_bin_blake3,
        closure_digest_blake3: manifest.closure_digest_blake3,
        components,
        fleet_tcb,
        non_claims: manifest.non_claims,
    })
}

fn verify_component_on_disk(
    role: &'static str,
    logical_path: &str,
    expected_blake3: &[u8; GUEST_MANIFEST_BLAKE3_BYTES],
    store_root: Option<&Path>,
    canonical_root: Option<&Path>,
) -> Result<VerifiedGuestComponentReport, Error> {
    let disk_path = resolve_store_disk_path(role, logical_path, store_root, canonical_root)?;
    let meta = fs::symlink_metadata(&disk_path).map_err(|error| {
        Error::Store(format!("inspecting guest-image {role} at '{}': {error}", disk_path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(Error::Store(format!(
            "guest-image {role} at '{}' must be a regular non-symlink file",
            disk_path.display()
        )));
    }
    if meta.len() > MAX_GUEST_IMAGE_COMPONENT_BYTES {
        return Err(Error::Store(format!(
            "guest-image {role} at '{}' size {} exceeds bound {MAX_GUEST_IMAGE_COMPONENT_BYTES} bytes",
            disk_path.display(),
            meta.len()
        )));
    }

    let (observed_blake3, observed_bytes) = hash_regular_file_blake3_bounded(&disk_path, role)?;
    if !ct_eq_32(&observed_blake3, expected_blake3) {
        return Err(Error::Store(format!(
            "guest-image {role} BLAKE3 digest mismatch for '{logical_path}' (disk '{}'): expected {}, observed {}",
            disk_path.display(),
            HEXLOWER.encode(expected_blake3),
            HEXLOWER.encode(&observed_blake3),
        )));
    }

    Ok(VerifiedGuestComponentReport {
        role: role.to_string(),
        store_path: logical_path.to_string(),
        blake3: HEXLOWER.encode(&observed_blake3),
        bytes: observed_bytes,
    })
}

fn resolve_store_disk_path(
    role: &'static str,
    logical_path: &str,
    store_root: Option<&Path>,
    canonical_root: Option<&Path>,
) -> Result<PathBuf, Error> {
    let Some((prefix, rel)) = strip_allowed_store_prefix(logical_path) else {
        return Err(Error::Store(format!(
            "guest-image {role} path '{logical_path}' does not have an allowed store prefix"
        )));
    };
    let (base_dir, canon_base) = match (store_root, canonical_root) {
        (Some(root), Some(canon_root)) => (root.to_path_buf(), canon_root.to_path_buf()),
        (Some(root), None) => {
            let canon = fs::canonicalize(root).map_err(|error| {
                Error::Store(format!("canonicalizing guest-image store root '{}': {error}", root.display()))
            })?;
            (root.to_path_buf(), canon)
        }
        (None, _) => {
            let prefix_dir = Path::new(prefix.trim_end_matches('/'));
            let canon = fs::canonicalize(prefix_dir).map_err(|error| {
                Error::Store(format!(
                    "canonicalizing host store prefix '{}' for guest-image {role} '{logical_path}': {error}",
                    prefix_dir.display()
                ))
            })?;
            (prefix_dir.to_path_buf(), canon)
        }
    };

    // Walk every component along `rel` and fail closed on any symlink (intermediate directory or
    // leaf) before canonicalizing or opening the target.
    let mut walked = base_dir;
    for segment in rel.split('/') {
        walked.push(segment);
        let seg_meta = fs::symlink_metadata(&walked).map_err(|error| {
            Error::Store(format!(
                "inspecting guest-image {role} component '{}' for '{logical_path}': {error}",
                walked.display()
            ))
        })?;
        if seg_meta.file_type().is_symlink() {
            return Err(Error::Store(format!(
                "guest-image {role} path '{logical_path}' traverses forbidden symlink component '{}'",
                walked.display()
            )));
        }
    }

    validate_source_path_no_traversal(&walked)?;
    let canon_target = fs::canonicalize(&walked).map_err(|error| {
        Error::Store(format!(
            "canonicalizing guest-image {role} '{logical_path}' under store root '{}': {error}",
            canon_base.display()
        ))
    })?;
    if !canon_target.starts_with(&canon_base) {
        return Err(Error::Store(format!(
            "guest-image {role} '{logical_path}' resolved to '{}' outside store root '{}'",
            canon_target.display(),
            canon_base.display()
        )));
    }
    Ok(walked)
}

fn hash_regular_file_blake3_bounded(
    path: &Path,
    role: &'static str,
) -> Result<([u8; GUEST_MANIFEST_BLAKE3_BYTES], u64), Error> {
    let mut file = fs::File::open(path)
        .map_err(|error| Error::Store(format!("opening guest-image {role} at '{}': {error}", path.display())))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; HASH_STREAM_BUFFER_BYTES];
    let mut total_bytes: u64 = 0;

    loop {
        let read_len = file
            .read(&mut buf)
            .map_err(|error| Error::Store(format!("reading guest-image {role} at '{}': {error}", path.display())))?;
        if read_len == 0 {
            break;
        }
        let chunk_len = u64::try_from(read_len)
            .map_err(|_| Error::Store(format!("chunk size overflow reading guest-image {role}")))?;
        total_bytes = total_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| Error::Store(format!("byte count overflow reading guest-image {role}")))?;
        if total_bytes > MAX_GUEST_IMAGE_COMPONENT_BYTES {
            return Err(Error::Store(format!(
                "guest-image {role} at '{}' exceeded maximum bound {MAX_GUEST_IMAGE_COMPONENT_BYTES} bytes during read",
                path.display()
            )));
        }
        hasher.update(&buf[..read_len]);
    }

    Ok((*hasher.finalize().as_bytes(), total_bytes))
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, Error> {
    assert!(max_bytes > 0, "file read bound must be positive");
    let meta = fs::symlink_metadata(path)
        .map_err(|error| Error::Store(format!("inspecting {label} at '{}': {error}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(Error::Store(format!("{label} at '{}' must be a regular non-symlink file", path.display())));
    }
    if meta.len() > max_bytes {
        return Err(Error::Store(format!(
            "{label} at '{}' size {} exceeds maximum bound {max_bytes} bytes",
            path.display(),
            meta.len()
        )));
    }

    let file = fs::File::open(path)
        .map_err(|error| Error::Store(format!("opening {label} at '{}': {error}", path.display())))?;
    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|error| Error::Store(format!("reading {label} at '{}': {error}", path.display())))?;
    let actual_len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    if actual_len > max_bytes {
        return Err(Error::Store(format!(
            "{label} at '{}' exceeded maximum bound {max_bytes} bytes during read",
            path.display()
        )));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use crunch_attestation_core::chaos_guest_manifest::MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1;
    use crunch_attestation_core::chaos_guest_manifest::compute_guest_image_closure_digest;
    use crunch_attestation_core::fleet_seal_gate::FLAG_ELF_EXEC;
    use crunch_attestation_core::fleet_seal_gate::FLAG_FAT_MULTI_ISA;
    use crunch_attestation_core::fleet_seal_gate::FLAG_HAS_EXEC_TEXT;
    use crunch_attestation_core::fleet_seal_gate::FLAG_HAS_PROOF_TABLE;
    use crunch_attestation_core::fleet_seal_gate::NPKG_MAGIC_V3;
    use crunch_attestation_core::fleet_seal_gate::NPKG_PROOF_ENTRY_BYTES;
    use crunch_attestation_core::fleet_seal_gate::NPKG_PROOF_TABLE_HEADER_BYTES;
    use crunch_attestation_core::fleet_seal_gate::NPKG_PROOF_TABLE_MAGIC;
    use crunch_attestation_core::fleet_seal_gate::NPKG_V3_DEPTH_SPEC_VERIFIED;
    use crunch_attestation_core::fleet_seal_gate::NPKG_V3_HEADER_BYTES;
    use crunch_attestation_core::fleet_seal_gate::NPKG_VERSION_V3;
    use crunch_attestation_core::fleet_seal_gate::compute_npkg_v3_ext_header_blake3;

    use super::*;
    use crate::ingest::FLEET_TCB_MANIFEST_SCHEMA;
    use crate::ingest::FLEET_TCB_PINS_FILENAME;

    fn build_valid_npkg_v3_fixture(proof_entry_count: u32, seed: u8) -> (Vec<u8>, String) {
        let pt_off = NPKG_V3_HEADER_BYTES;
        let pt_len = (NPKG_PROOF_TABLE_HEADER_BYTES as usize)
            + (proof_entry_count as usize) * (NPKG_PROOF_ENTRY_BYTES as usize)
            + 64;
        let total_len = pt_off + pt_len + 64;
        let mut buf = vec![0u8; total_len];

        buf[0..8].copy_from_slice(&NPKG_MAGIC_V3);
        buf[8..12].copy_from_slice(&NPKG_VERSION_V3.to_le_bytes());
        let flags = FLAG_HAS_EXEC_TEXT | FLAG_ELF_EXEC | FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE;
        buf[12..16].copy_from_slice(&flags.to_le_bytes());
        buf[16..48].copy_from_slice(&[seed.wrapping_add(1); 32]);
        buf[112..144].copy_from_slice(&[seed.wrapping_add(2); 32]);
        buf[240..248].copy_from_slice(&(total_len as u64).to_le_bytes());

        buf[512..520].copy_from_slice(&(pt_off as u64).to_le_bytes());
        buf[520..528].copy_from_slice(&(pt_len as u64).to_le_bytes());
        buf[528..532].copy_from_slice(&proof_entry_count.to_le_bytes());
        buf[532..536].copy_from_slice(&NPKG_PROOF_ENTRY_BYTES.to_le_bytes());
        buf[536..540].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());

        buf[pt_off..pt_off + 8].copy_from_slice(&NPKG_PROOF_TABLE_MAGIC);
        buf[pt_off + 8..pt_off + 12].copy_from_slice(&proof_entry_count.to_le_bytes());
        for byte in &mut buf[pt_off + pt_len..] {
            *byte = seed;
        }

        let pt_b3 = *blake3::hash(&buf[pt_off..pt_off + pt_len]).as_bytes();
        buf[544..576].copy_from_slice(&pt_b3);

        let ext_slice: [u8; 64] = buf[512..576].try_into().expect("64-byte ext header");
        let ext_b3 = compute_npkg_v3_ext_header_blake3(&ext_slice);
        buf[448..480].copy_from_slice(&ext_b3);

        let hdr_b3 = *blake3::hash(&buf[0..480]).as_bytes();
        buf[480..512].copy_from_slice(&hdr_b3);

        let digest_hex = blake3::hash(&buf).to_hex().to_string();
        (buf, digest_hex)
    }

    fn seed_fleet_tcb_dir(dir: &Path) {
        fs::create_dir_all(dir).expect("mkdir fleet tcb dir");
        let specs: [(&str, &str, u32, u8); 4] = [
            ("fleet-crypto-tcb", "fleet-crypto-tcb.npkg", 20, 0x11),
            ("fleet-gatekeeper-compositor-tcb", "fleet-gatekeeper-compositor-tcb.npkg", 5, 0x22),
            ("fleet-storage-sqlite-tcb", "fleet-storage-sqlite-tcb.npkg", 3, 0x33),
            ("fleet-decision-antilockout-tcb", "fleet-decision-antilockout-tcb.npkg", 4, 0x44),
        ];
        let mut bundles = Vec::with_capacity(4);
        for (bundle_id, filename, kernels, seed) in specs {
            let (bytes, digest_hex) = build_valid_npkg_v3_fixture(kernels * 2, seed);
            fs::write(dir.join(filename), &bytes).expect("write tcb bundle");
            bundles.push(serde_json::json!({
                "bundle_id": bundle_id,
                "filename": filename,
                "blake3": digest_hex,
                "isas": ["x86_64", "aarch64"],
                "dual_isa_kernels": kernels,
            }));
        }
        let manifest = serde_json::json!({
            "schema": FLEET_TCB_MANIFEST_SCHEMA,
            "required_isas": ["x86_64", "aarch64"],
            "bundles": bundles,
        });
        fs::write(dir.join(FLEET_TCB_PINS_FILENAME), serde_json::to_vec_pretty(&manifest).expect("json"))
            .expect("write fleet-tcb-pins.json");
    }

    fn seed_guest_image_fixture(root: &Path, include_rescue: bool, include_tcb: bool) -> (PathBuf, PathBuf) {
        let mock_store = root.join("mock-store");
        let kernel_rel = "0000000000000000000000000000000a-linux-6.12/bzImage";
        let initrd_rel = "0000000000000000000000000000000b-initrd/initrd.zst";
        let guest_rel = "0000000000000000000000000000000c-molten-guest-node/bin/molten-guest-node";
        let rescue_rel = "0000000000000000000000000000000d-onixos-rescue/bin/onixos-rescue";
        let tcb_rel = "0000000000000000000000000000000e-noble-fleet-tcb";

        let kernel_bytes = b"MANTLE-ZERO-NIX-BZIMAGE-PAYLOAD-V1";
        let initrd_bytes = b"MANTLE-ZERO-NIX-INITRD-ZST-PAYLOAD-V1";
        let guest_bytes = b"\x7fELF-molten-guest-node-static-musl-v1";
        let rescue_bytes = b"\x7fELF-onixos-rescue-static-musl-v1";

        for (rel, data) in [
            (kernel_rel, kernel_bytes.as_slice()),
            (initrd_rel, initrd_bytes.as_slice()),
            (guest_rel, guest_bytes.as_slice()),
        ] {
            let full = mock_store.join(rel);
            fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
            fs::write(&full, data).expect("write component");
        }

        let (rescue_bin_path, rescue_bin_blake3) = if include_rescue {
            let full = mock_store.join(rescue_rel);
            fs::create_dir_all(full.parent().expect("parent")).expect("mkdir rescue");
            fs::write(&full, rescue_bytes).expect("write rescue");
            (Some(format!("/mantle/store/{rescue_rel}")), Some(blake3::hash(rescue_bytes).to_hex().to_string()))
        } else {
            (None, None)
        };

        let fleet_tcb_ca_dir = if include_tcb {
            seed_fleet_tcb_dir(&mock_store.join(tcb_rel));
            Some(format!("/mantle/store/{tcb_rel}"))
        } else {
            None
        };

        let mut manifest = MantleGuestImageManifest {
            schema: MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1.to_string(),
            profile: "chaoscontrol-npkg-tcb-v1".to_string(),
            target_arch: "x86_64-linux".to_string(),
            nix_free: true,
            kernel_path: format!("/mantle/store/{kernel_rel}"),
            kernel_blake3: blake3::hash(kernel_bytes).to_hex().to_string(),
            initrd_path: format!("/mantle/store/{initrd_rel}"),
            initrd_blake3: blake3::hash(initrd_bytes).to_hex().to_string(),
            guest_bin_path: format!("/nix/store/{guest_rel}"),
            guest_bin_blake3: blake3::hash(guest_bytes).to_hex().to_string(),
            rescue_bin_path,
            rescue_bin_blake3,
            fleet_tcb_ca_dir,
            closure_digest_blake3: String::new(),
            non_claims: vec![
                "Does not verify KVM hypervisor firmware or host BIOS state.".to_string(),
                "Does not substitute for live ChaosControl fault-campaign execution receipts.".to_string(),
            ],
        };
        manifest.closure_digest_blake3 = compute_guest_image_closure_digest(&manifest);

        let manifest_path = root.join("guest-image-manifest.json");
        fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).expect("serialize manifest"))
            .expect("write manifest");
        (manifest_path, mock_store)
    }

    #[test]
    fn verifies_valid_guest_image_and_rejects_1byte_tamper_on_kernel_guest_and_tcb() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (manifest_path, mock_store) = seed_guest_image_fixture(temp.path(), true, true);

        // 1. Full valid manifest (with rescue_bin + fleet_tcb_ca_dir) passes live hashing & TCB gate.
        let report = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
            .expect("valid guest-image manifest must verify");
        assert_eq!(report.schema, VERIFY_GUEST_IMAGE_REPORT_SCHEMA);
        assert_eq!(report.status, "verified");
        assert!(report.nix_free);
        assert_eq!(report.components.len(), 4);
        assert_eq!(report.non_claims.len(), 2);
        let tcb = report.fleet_tcb.expect("fleet_tcb must be verified");
        assert_eq!(tcb.status, "verified");
        assert_eq!(tcb.bundle_count, 4);
        assert_eq!(tcb.total_dual_isa_kernels, 32);

        // 2. Flip 1 byte in kernel on disk -> fail closed!
        let kernel_disk = mock_store.join("0000000000000000000000000000000a-linux-6.12/bzImage");
        let orig_kernel = fs::read(&kernel_disk).expect("read kernel");
        let mut tampered_kernel = orig_kernel.clone();
        tampered_kernel[0] ^= 0x01;
        fs::write(&kernel_disk, &tampered_kernel).expect("write tampered kernel");
        let err = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
            .expect_err("1-byte kernel tamper must fail closed");
        assert!(format!("{err}").contains("kernel BLAKE3 digest mismatch"), "unexpected err: {err}");
        fs::write(&kernel_disk, &orig_kernel).expect("restore kernel");

        // 3. Flip 1 byte in guest_bin on disk -> fail closed!
        let guest_disk = mock_store.join("0000000000000000000000000000000c-molten-guest-node/bin/molten-guest-node");
        let orig_guest = fs::read(&guest_disk).expect("read guest_bin");
        let mut tampered_guest = orig_guest.clone();
        let last = tampered_guest.len() - 1;
        tampered_guest[last] ^= 0x80;
        fs::write(&guest_disk, &tampered_guest).expect("write tampered guest_bin");
        let err = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
            .expect_err("1-byte guest_bin tamper must fail closed");
        assert!(format!("{err}").contains("guest_bin BLAKE3 digest mismatch"), "unexpected err: {err}");
        fs::write(&guest_disk, &orig_guest).expect("restore guest_bin");

        // 4. Flip 1 byte in a Fleet TCB .npkg bundle -> fail closed via fleet_seal_gate!
        let tcb_bundle = mock_store.join("0000000000000000000000000000000e-noble-fleet-tcb/fleet-crypto-tcb.npkg");
        let mut tampered_tcb = fs::read(&tcb_bundle).expect("read tcb bundle");
        let tcb_last = tampered_tcb.len() - 1;
        tampered_tcb[tcb_last] ^= 0x01;
        fs::write(&tcb_bundle, &tampered_tcb).expect("write tampered tcb");
        let err = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
            .expect_err("1-byte TCB bundle tamper must fail closed");
        assert!(format!("{err}").contains("fleet_seal_gate"), "unexpected err: {err}");
    }

    #[test]
    fn verifies_minimal_guest_image_without_rescue_or_tcb_and_rejects_symlinks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (manifest_path, mock_store) = seed_guest_image_fixture(temp.path(), false, false);

        let report = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
            .expect("minimal guest-image manifest must verify");
        assert_eq!(report.components.len(), 3);
        assert!(report.rescue_bin_blake3.is_none());
        assert!(report.fleet_tcb.is_none());

        #[cfg(unix)]
        {
            // 1. Leaf symlink pointing outside store root must fail closed.
            let outside = temp.path().join("outside-initrd");
            let initrd_disk = mock_store.join("0000000000000000000000000000000b-initrd/initrd.zst");
            let orig = fs::read(&initrd_disk).expect("read initrd");
            fs::write(&outside, &orig).expect("write outside");
            fs::remove_file(&initrd_disk).expect("remove initrd");
            std::os::unix::fs::symlink(&outside, &initrd_disk).expect("symlink initrd");

            let err = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
                .expect_err("symlinked component must fail closed");
            assert!(
                format!("{err}").contains("traverses forbidden symlink component")
                    || format!("{err}").contains("outside store root"),
                "unexpected err: {err}"
            );

            // Restore leaf file, then replace intermediate `bin/` directory with a symlink
            // escaping outside the store root.
            fs::remove_file(&initrd_disk).expect("remove initrd symlink");
            fs::write(&initrd_disk, &orig).expect("restore initrd");

            let guest_bin_dir = mock_store.join("0000000000000000000000000000000c-molten-guest-node/bin");
            let guest_bin_file = guest_bin_dir.join("molten-guest-node");
            let orig_guest = fs::read(&guest_bin_file).expect("read guest_bin");
            let outside_bin_dir = temp.path().join("outside-bin-dir");
            fs::create_dir_all(&outside_bin_dir).expect("mkdir outside bin dir");
            fs::write(outside_bin_dir.join("molten-guest-node"), &orig_guest).expect("write outside guest_bin");
            fs::remove_dir_all(&guest_bin_dir).expect("remove original bin dir");
            std::os::unix::fs::symlink(&outside_bin_dir, &guest_bin_dir).expect("symlink intermediate dir");

            let err = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
                .expect_err("intermediate directory symlink escaping store root must fail closed");
            assert!(format!("{err}").contains("traverses forbidden symlink component"), "unexpected err: {err}");

            // Also verify an intermediate directory symlink staying INSIDE store root is rejected.
            fs::remove_file(&guest_bin_dir).expect("remove outside dir symlink");
            let inside_alt_dir = mock_store.join("0000000000000000000000000000000c-molten-guest-node/alt-bin");
            fs::create_dir_all(&inside_alt_dir).expect("mkdir inside alt dir");
            fs::write(inside_alt_dir.join("molten-guest-node"), &orig_guest).expect("write inside alt guest_bin");
            std::os::unix::fs::symlink(&inside_alt_dir, &guest_bin_dir).expect("symlink inside intermediate dir");

            let err = verify_guest_image_manifest(&manifest_path, Some(&mock_store))
                .expect_err("intermediate directory symlink inside store root must fail closed");
            assert!(format!("{err}").contains("traverses forbidden symlink component"), "unexpected err: {err}");
        }
    }
}
