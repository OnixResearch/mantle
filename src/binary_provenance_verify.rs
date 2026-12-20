//! Offline SLSA-4 `.note.mantle.provenance` signing, constant-memory ELF64 stamping,
//! and fail-closed quorum verification for self-verifying Mantle binaries.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;

use data_encoding::HEXLOWER;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;

use crate::elf_shrinkwrap::ElfStampReport;
use crate::elf_shrinkwrap::PROVENANCE_NOTE_SECTION;
use crate::elf_shrinkwrap::read_elf_provenance_constant_memory;
use crate::elf_shrinkwrap::stamp_elf_provenance_constant_memory;
use crate::errors::RunError;

/// Schema identifier for [`MantleProvenanceClaims`] records.
pub const SLSA_PROVENANCE_SCHEMA_V1: &str = "mantle.slsa-provenance.v1";

/// Domain separation prefix for Ed25519 signatures over provenance claims.
pub const SLSA_SIGNING_DOMAIN: &str = "mantle.slsa-provenance.sig.v1";

/// A single builder/verifier quorum signature over canonical provenance claims.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuorumSignatureEntry {
    pub signer_id: String,
    pub pubkey_hex: String,
    pub signature_hex: String,
}

/// Canonical SLSA-4 build provenance claims embedded into an ELF64 binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MantleProvenanceClaims {
    pub schema: String,
    pub action_digest: String,
    pub sandbox_profile_hash: String,
    pub source_blake3: String,
    pub output_name: String,
    pub builder_endpoint_id: String,
    pub built_at_unix_s: u64,
}

/// Signed provenance envelope stored inside `.note.mantle.provenance`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SignedBinaryProvenance {
    pub claims: MantleProvenanceClaims,
    pub claims_blake3: String,
    pub quorum_signatures: Vec<QuorumSignatureEntry>,
}

/// Offline verification policy enforced against a binary's embedded provenance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BinaryVerifyPolicy {
    pub trusted_pubkeys_hex: Vec<String>,
    pub min_quorum: usize,
    pub expected_sandbox_hash: Option<String>,
    pub expected_source_blake3: Option<String>,
}

/// Structured result of offline `.note.mantle.provenance` verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BinaryVerifyReport {
    pub elf_path: PathBuf,
    pub verified: bool,
    pub claims: Option<MantleProvenanceClaims>,
    pub valid_trusted_signers: Vec<String>,
    pub rejected_signatures: Vec<String>,
    pub failure_reasons: Vec<String>,
}

/// Computes the canonical `blake3:<64-hex>` digest of `claims`.
pub fn compute_claims_blake3(claims: &MantleProvenanceClaims) -> Result<String, RunError> {
    let canonical_json = serde_json::to_vec(claims)
        .map_err(|err| RunError::Internal(format!("failed to serialize provenance claims canonically: {err}")))?;
    Ok(format!("blake3:{}", blake3::hash(&canonical_json).to_hex()))
}

fn domain_signing_message(claims_blake3: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(SLSA_SIGNING_DOMAIN.len() + 1 + claims_blake3.len());
    msg.extend_from_slice(SLSA_SIGNING_DOMAIN.as_bytes());
    msg.push(0);
    msg.extend_from_slice(claims_blake3.as_bytes());
    msg
}

/// Signs [`MantleProvenanceClaims`] with one or more Ed25519 signers using
/// domain-separated signatures bound to the canonical claims BLAKE3 digest.
pub fn sign_provenance_claims(
    claims: &MantleProvenanceClaims,
    signers: &[(&str, &SigningKey)],
) -> Result<SignedBinaryProvenance, RunError> {
    if claims.schema != SLSA_PROVENANCE_SCHEMA_V1 {
        return Err(RunError::Internal(format!(
            "unsupported provenance schema `{}` (expected `{SLSA_PROVENANCE_SCHEMA_V1}`)",
            claims.schema
        )));
    }
    if signers.is_empty() {
        return Err(RunError::Internal(
            "at least one Ed25519 signer is required to sign provenance claims".to_string(),
        ));
    }

    let claims_blake3 = compute_claims_blake3(claims)?;
    let signing_msg = domain_signing_message(&claims_blake3);

    let mut quorum_signatures = Vec::with_capacity(signers.len());
    for &(signer_id, signing_key) in signers {
        if signer_id.trim().is_empty() {
            return Err(RunError::Internal("signer_id must not be empty".to_string()));
        }
        let verifying_key = signing_key.verifying_key();
        let signature = signing_key.sign(&signing_msg);
        quorum_signatures.push(QuorumSignatureEntry {
            signer_id: signer_id.to_string(),
            pubkey_hex: HEXLOWER.encode(verifying_key.as_bytes()),
            signature_hex: HEXLOWER.encode(&signature.to_bytes()),
        });
    }

    Ok(SignedBinaryProvenance {
        claims: claims.clone(),
        claims_blake3,
        quorum_signatures,
    })
}

/// Signs [`MantleProvenanceClaims`] using a Mantle [`crunch_build::KeyPair`]
/// (`nix_compat::narinfo::SigningKey` + `VerifyingKey`) without exposing raw secret bytes.
pub fn sign_provenance_claims_with_narinfo_keypair(
    claims: &MantleProvenanceClaims,
    keypair: &crunch_build::KeyPair,
) -> Result<SignedBinaryProvenance, RunError> {
    if claims.schema != SLSA_PROVENANCE_SCHEMA_V1 {
        return Err(RunError::Internal(format!(
            "unsupported provenance schema `{}` (expected `{SLSA_PROVENANCE_SCHEMA_V1}`)",
            claims.schema
        )));
    }
    let signer_id = keypair.verifying_key.name();
    if signer_id.trim().is_empty() {
        return Err(RunError::Internal("signing keypair name must not be empty".to_string()));
    }
    let claims_blake3 = compute_claims_blake3(claims)?;
    let signing_msg = domain_signing_message(&claims_blake3);
    let signature_ref = keypair.signing_key.sign(&signing_msg);
    let pubkey_bytes = keypair.verifying_key.public_key_bytes();
    let quorum_signatures = vec![QuorumSignatureEntry {
        signer_id: signer_id.to_string(),
        pubkey_hex: HEXLOWER.encode(&pubkey_bytes),
        signature_hex: HEXLOWER.encode(signature_ref.bytes()),
    }];
    Ok(SignedBinaryProvenance {
        claims: claims.clone(),
        claims_blake3,
        quorum_signatures,
    })
}

/// Stamps a [`SignedBinaryProvenance`] JSON envelope into an ELF64 binary's
/// `.note.mantle.provenance` section in O(1) memory relative to binary size.
pub fn stamp_signed_provenance_on_elf(
    elf_path: &Path,
    provenance: &SignedBinaryProvenance,
) -> Result<ElfStampReport, RunError> {
    let payload = serde_json::to_vec(provenance)
        .map_err(|err| RunError::Internal(format!("failed to encode signed provenance JSON: {err}")))?;
    stamp_elf_provenance_constant_memory(elf_path, &payload)
}

/// Verifies an ELF64 binary's `.note.mantle.provenance` section completely offline
/// in O(1) memory relative to binary size.
///
/// Fails closed on missing/corrupt notes, schema mismatch, tampered claims,
/// untrusted keys, invalid or malleable Ed25519 signatures, sybil duplicate
/// signatures from the same public key, insufficient quorum, or sandbox/source
/// digest mismatches.
pub fn verify_elf_provenance_offline(
    elf_path: &Path,
    policy: &BinaryVerifyPolicy,
) -> Result<BinaryVerifyReport, RunError> {
    let Some(raw_note) = read_elf_provenance_constant_memory(elf_path)? else {
        return Ok(BinaryVerifyReport {
            elf_path: elf_path.to_path_buf(),
            verified: false,
            claims: None,
            valid_trusted_signers: Vec::new(),
            rejected_signatures: Vec::new(),
            failure_reasons: vec![format!("missing {PROVENANCE_NOTE_SECTION} ELF note section")],
        });
    };

    let provenance: SignedBinaryProvenance = match serde_json::from_slice(&raw_note) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Ok(BinaryVerifyReport {
                elf_path: elf_path.to_path_buf(),
                verified: false,
                claims: None,
                valid_trusted_signers: Vec::new(),
                rejected_signatures: Vec::new(),
                failure_reasons: vec![format!("invalid provenance JSON payload: {err}")],
            });
        }
    };

    let mut failure_reasons = Vec::new();
    let mut valid_trusted_signers = Vec::new();
    let mut rejected_signatures = Vec::new();

    if provenance.claims.schema != SLSA_PROVENANCE_SCHEMA_V1 {
        failure_reasons.push(format!(
            "unexpected provenance schema `{}` (expected `{SLSA_PROVENANCE_SCHEMA_V1}`)",
            provenance.claims.schema
        ));
    }

    let recomputed_blake3 = compute_claims_blake3(&provenance.claims)?;
    if provenance.claims_blake3 != recomputed_blake3 {
        failure_reasons.push(format!(
            "claims_blake3 mismatch: recorded `{}` != recomputed `{recomputed_blake3}`",
            provenance.claims_blake3
        ));
    }

    if policy.min_quorum == 0 {
        failure_reasons.push("policy min_quorum must be at least 1".to_string());
    }

    if let Some(expected_sandbox) = &policy.expected_sandbox_hash
        && provenance.claims.sandbox_profile_hash != *expected_sandbox
    {
        failure_reasons.push(format!(
            "sandbox_profile_hash mismatch: got `{}` != expected `{expected_sandbox}`",
            provenance.claims.sandbox_profile_hash
        ));
    }

    if let Some(expected_source) = &policy.expected_source_blake3
        && provenance.claims.source_blake3 != *expected_source
    {
        failure_reasons.push(format!(
            "source_blake3 mismatch: got `{}` != expected `{expected_source}`",
            provenance.claims.source_blake3
        ));
    }

    let trusted_keys: BTreeSet<String> = policy
        .trusted_pubkeys_hex
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();

    let signing_msg = domain_signing_message(&recomputed_blake3);
    let mut seen_trusted_pubkeys: BTreeSet<String> = BTreeSet::new();

    for entry in &provenance.quorum_signatures {
        let pubkey_norm = entry.pubkey_hex.trim().to_ascii_lowercase();
        if !trusted_keys.contains(&pubkey_norm) {
            rejected_signatures.push(format!("{}: untrusted public key `{pubkey_norm}`", entry.signer_id));
            continue;
        }
        if seen_trusted_pubkeys.contains(&pubkey_norm) {
            rejected_signatures.push(format!(
                "{}: duplicate signature from public key `{pubkey_norm}` (sybil rejected)",
                entry.signer_id
            ));
            continue;
        }

        let verifying_key = match decode_verifying_key(&pubkey_norm) {
            Ok(vk) => vk,
            Err(reason) => {
                rejected_signatures.push(format!("{}: {reason}", entry.signer_id));
                continue;
            }
        };

        let signature = match decode_signature(&entry.signature_hex) {
            Ok(sig) => sig,
            Err(reason) => {
                rejected_signatures.push(format!("{}: {reason}", entry.signer_id));
                continue;
            }
        };

        if let Err(err) = verifying_key.verify_strict(&signing_msg, &signature) {
            rejected_signatures.push(format!("{}: Ed25519 signature verification failed ({err})", entry.signer_id));
            continue;
        }

        seen_trusted_pubkeys.insert(pubkey_norm);
        valid_trusted_signers.push(entry.signer_id.clone());
    }

    if valid_trusted_signers.len() < policy.min_quorum {
        failure_reasons.push(format!(
            "quorum not met: {} distinct trusted signer(s) verified, {} required",
            valid_trusted_signers.len(),
            policy.min_quorum
        ));
    }

    let verified = failure_reasons.is_empty();
    Ok(BinaryVerifyReport {
        elf_path: elf_path.to_path_buf(),
        verified,
        claims: Some(provenance.claims),
        valid_trusted_signers,
        rejected_signatures,
        failure_reasons,
    })
}

/// Renders a human-readable verification report with optional ANSI colors.
pub fn render_binary_verify_report(report: &BinaryVerifyReport, color: bool) -> String {
    let (green, red, yellow, dim, reset) = if color {
        ("\x1b[32;1m", "\x1b[31;1m", "\x1b[33m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };

    let mut out = String::new();
    let badge = if report.verified {
        format!("{green}VERIFIED{reset}")
    } else {
        format!("{red}FAILED{reset}")
    };
    let _ = writeln!(out, "[{badge}] {}", report.elf_path.display());

    if let Some(claims) = &report.claims {
        let _ = writeln!(out, "  {dim}schema:{reset}          {}", claims.schema);
        let _ = writeln!(out, "  {dim}output:{reset}          {}", claims.output_name);
        let _ = writeln!(out, "  {dim}action_digest:{reset}   {}", claims.action_digest);
        let _ = writeln!(out, "  {dim}sandbox_profile:{reset} {}", claims.sandbox_profile_hash);
        let _ = writeln!(out, "  {dim}source_blake3:{reset}   {}", claims.source_blake3);
        let _ = writeln!(
            out,
            "  {dim}builder:{reset}         {} (built_at={})",
            claims.builder_endpoint_id, claims.built_at_unix_s
        );
    }

    if report.valid_trusted_signers.is_empty() {
        let _ = writeln!(out, "  {dim}trusted_signers:{reset} none");
    } else {
        let _ = writeln!(
            out,
            "  {dim}trusted_signers:{reset} {} ({})",
            report.valid_trusted_signers.len(),
            report.valid_trusted_signers.join(", ")
        );
    }

    for rejected in &report.rejected_signatures {
        let _ = writeln!(out, "  {yellow}rejected_sig:{reset}    {rejected}");
    }
    for reason in &report.failure_reasons {
        let _ = writeln!(out, "  {red}failure:{reset}         {reason}");
    }

    out
}

fn decode_verifying_key(pubkey_hex: &str) -> Result<VerifyingKey, String> {
    let bytes = HEXLOWER.decode(pubkey_hex.as_bytes()).map_err(|err| format!("invalid hex pubkey: {err}"))?;
    let array: [u8; 32] = bytes.try_into().map_err(|_| "pubkey must be exactly 32 bytes".to_string())?;
    VerifyingKey::from_bytes(&array).map_err(|err| format!("invalid Ed25519 pubkey: {err}"))
}

fn decode_signature(sig_hex: &str) -> Result<Signature, String> {
    let normalized = sig_hex.trim().to_ascii_lowercase();
    let bytes = HEXLOWER.decode(normalized.as_bytes()).map_err(|err| format!("invalid hex signature: {err}"))?;
    let array: [u8; 64] = bytes.try_into().map_err(|_| "signature must be exactly 64 bytes".to_string())?;
    Ok(Signature::from_bytes(&array))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use super::*;

    fn find_real_nix_jq() -> PathBuf {
        if let Ok(output) = Command::new("which").arg("jq").output()
            && output.status.success()
        {
            let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if let Ok(canon) = fs::canonicalize(raw)
                && canon.to_string_lossy().starts_with("/nix/store/")
            {
                return canon;
            }
        }
        // Scan /nix/store/*-jq-*/bin/jq directly if `jq` is not on PATH.
        if let Ok(entries) = fs::read_dir("/nix/store") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.contains("-jq-") {
                    let candidate = entry.path().join("bin/jq");
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
        std::env::current_exe().expect("fallback to current test executable")
    }

    fn copy_executable(src: &Path, dst: &Path) {
        fs::copy(src, dst).expect("copy ELF binary");
        let mut perms = fs::metadata(dst).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(dst, perms).expect("chmod 0755");
    }

    fn sample_claims() -> MantleProvenanceClaims {
        MantleProvenanceClaims {
            schema: SLSA_PROVENANCE_SCHEMA_V1.to_string(),
            action_digest: "blake3:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            sandbox_profile_hash: "blake3:2222222222222222222222222222222222222222222222222222222222222222".to_string(),
            source_blake3: "blake3:3333333333333333333333333333333333333333333333333333333333333333".to_string(),
            output_name: "bin/jq".to_string(),
            builder_endpoint_id: "builder-node-alpha".to_string(),
            built_at_unix_s: 1_760_000_000,
        }
    }

    fn key_hex(key: &SigningKey) -> String {
        HEXLOWER.encode(key.verifying_key().as_bytes())
    }

    #[test]
    fn real_elf64_stamped_with_two_independent_keys_verifies_and_executes_cleanly() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst_jq = tmp.path().join("jq-verified");
        copy_executable(&src_jq, &dst_jq);

        let key_a = SigningKey::from_bytes(&[0x11u8; 32]);
        let key_b = SigningKey::from_bytes(&[0x22u8; 32]);
        let claims = sample_claims();

        let signed = sign_provenance_claims(&claims, &[("builder-a", &key_a), ("builder-b", &key_b)])
            .expect("sign provenance claims");
        let stamp_report = stamp_signed_provenance_on_elf(&dst_jq, &signed).expect("stamp ELF provenance");
        assert_eq!(stamp_report.section_name, PROVENANCE_NOTE_SECTION);
        assert!(stamp_report.file_size_after > stamp_report.file_size_before);

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_a), key_hex(&key_b)],
            min_quorum: 2,
            expected_sandbox_hash: Some(claims.sandbox_profile_hash.clone()),
            expected_source_blake3: Some(claims.source_blake3.clone()),
        };

        let report = verify_elf_provenance_offline(&dst_jq, &policy).expect("verify stamped binary");
        assert!(report.verified, "expected verified report: {report:?}");
        assert_eq!(report.valid_trusted_signers, vec!["builder-a", "builder-b"]);
        assert!(report.rejected_signatures.is_empty());
        assert!(report.failure_reasons.is_empty());
        assert_eq!(report.claims.as_ref(), Some(&claims));

        let rendered_plain = render_binary_verify_report(&report, false);
        assert!(rendered_plain.contains("[VERIFIED]"));
        assert!(rendered_plain.contains("builder-a, builder-b"));
        let rendered_color = render_binary_verify_report(&report, true);
        assert!(rendered_color.contains("\x1b[32;1mVERIFIED\x1b[0m"));

        // Verify the stamped ELF64 binary STILL executes cleanly!
        let output = Command::new(&dst_jq).arg("--version").output().expect("execute stamped jq");
        assert!(
            output.status.success(),
            "stamped binary failed to execute: status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn sybil_duplicate_signature_from_same_key_fails_closed() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst_jq = tmp.path().join("jq-sybil");
        copy_executable(&src_jq, &dst_jq);

        let key_a = SigningKey::from_bytes(&[0x33u8; 32]);
        let key_b = SigningKey::from_bytes(&[0x44u8; 32]);
        let claims = sample_claims();

        // Same key signs twice under two different signer_ids to attempt a sybil quorum!
        let signed = sign_provenance_claims(&claims, &[("builder-a-1", &key_a), ("builder-a-2", &key_a)])
            .expect("sign sybil provenance");
        stamp_signed_provenance_on_elf(&dst_jq, &signed).expect("stamp ELF");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_a), key_hex(&key_b)],
            min_quorum: 2,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };

        let report = verify_elf_provenance_offline(&dst_jq, &policy).expect("verify sybil");
        assert!(!report.verified, "sybil duplicate key must fail closed");
        assert_eq!(report.valid_trusted_signers, vec!["builder-a-1"]);
        assert_eq!(report.rejected_signatures.len(), 1);
        assert!(report.rejected_signatures[0].contains("sybil rejected"));
        assert!(report.failure_reasons.iter().any(|r| r.contains("quorum not met")));
    }

    #[test]
    fn tampered_provenance_untrusted_key_and_wrong_sandbox_hash_fail_closed() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");

        let key_trusted = SigningKey::from_bytes(&[0x55u8; 32]);
        let key_rogue = SigningKey::from_bytes(&[0x66u8; 32]);
        let claims = sample_claims();

        // 1. Tampered claims after signing -> fails closed.
        let tampered_elf = tmp.path().join("jq-tampered");
        copy_executable(&src_jq, &tampered_elf);
        let mut tampered = sign_provenance_claims(&claims, &[("trusted-1", &key_trusted)]).expect("sign");
        tampered.claims.output_name = "bin/evil".to_string();
        stamp_signed_provenance_on_elf(&tampered_elf, &tampered).expect("stamp tampered");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_trusted)],
            min_quorum: 1,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };
        let report_tampered = verify_elf_provenance_offline(&tampered_elf, &policy).expect("verify tampered");
        assert!(!report_tampered.verified);
        assert!(report_tampered.failure_reasons.iter().any(|r| r.contains("claims_blake3 mismatch")));
        assert!(report_tampered.valid_trusted_signers.is_empty());

        // 2. Untrusted key -> fails closed.
        let rogue_elf = tmp.path().join("jq-rogue");
        copy_executable(&src_jq, &rogue_elf);
        let rogue_signed = sign_provenance_claims(&claims, &[("rogue-builder", &key_rogue)]).expect("sign rogue");
        stamp_signed_provenance_on_elf(&rogue_elf, &rogue_signed).expect("stamp rogue");

        let report_rogue = verify_elf_provenance_offline(&rogue_elf, &policy).expect("verify rogue");
        assert!(!report_rogue.verified);
        assert!(report_rogue.valid_trusted_signers.is_empty());
        assert!(report_rogue.rejected_signatures.iter().any(|r| r.contains("untrusted public key")));

        // 3. Valid signature, wrong expected_sandbox_hash -> fails closed.
        let good_elf = tmp.path().join("jq-good");
        copy_executable(&src_jq, &good_elf);
        let good_signed = sign_provenance_claims(&claims, &[("trusted-1", &key_trusted)]).expect("sign good");
        stamp_signed_provenance_on_elf(&good_elf, &good_signed).expect("stamp good");

        let strict_policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_trusted)],
            min_quorum: 1,
            expected_sandbox_hash: Some("blake3:deadbeef".to_string()),
            expected_source_blake3: None,
        };
        let report_wrong_sb = verify_elf_provenance_offline(&good_elf, &strict_policy).expect("verify wrong sb");
        assert!(!report_wrong_sb.verified);
        assert!(report_wrong_sb.failure_reasons.iter().any(|r| r.contains("sandbox_profile_hash mismatch")));

        let rendered_fail = render_binary_verify_report(&report_wrong_sb, false);
        assert!(rendered_fail.contains("[FAILED]"));
        assert!(rendered_fail.contains("sandbox_profile_hash mismatch"));

        // 4. Unstamped ELF -> fails closed cleanly.
        let unstamped_elf = tmp.path().join("jq-unstamped");
        copy_executable(&src_jq, &unstamped_elf);
        let report_unstamped = verify_elf_provenance_offline(&unstamped_elf, &policy).expect("verify unstamped");
        assert!(!report_unstamped.verified);
        assert!(report_unstamped.claims.is_none());
        assert!(report_unstamped.failure_reasons.iter().any(|r| r.contains("missing .note.mantle.provenance")));
    }
}
