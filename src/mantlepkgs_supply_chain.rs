//! Quorum SLSA-4 Supply Chain Gate, Compact SPDX 2.3 JSON SBOM Generator, and
//! CVE Promotion Policy Gate for `mantlepkgs`.
//!
//! Enforces 2-of-N independent-node bit-for-bit reproducibility via Ed25519
//! builder attestations, emits SPDX 2.3 JSON SBOMs with BLAKE3 + SHA-256
//! checksums and `DEPENDS_ON` edges, and gates package promotion on CVE severity.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use crate::mantlepkgs_catalog_index::{CatalogPackageEntry, CveAdvisory, CveSeverity};

/// Domain-separation tag for canonical Ed25519 builder attestation signatures.
pub const REPRO_ATTESTATION_DOMAIN: &str = "mantlepkgs.repro-quorum.v1";

/// SPDX 2.3 specification version emitted by `generate_spdx_sbom`.
pub const SPDX_VERSION: &str = "SPDX-2.3";

/// Signed build reproducibility attestation produced by an independent builder node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderAttestation {
    pub node_id: String,
    pub pubkey_hex: String,
    pub package: String,
    pub version: String,
    pub source_blake3: String,
    pub sandbox_hash: String,
    pub output_blake3: String,
    pub signature_hex: String,
}

/// Detailed diagnostic explaining why a reproducibility quorum verification failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuorumRejectionReason {
    /// Caller requested a zero quorum threshold (fail closed).
    InvalidQuorumThreshold { required_quorum: usize },
    /// No attestations were supplied.
    EmptyAttestationSet,
    /// Attestation public key is not in the trusted builder key set.
    UntrustedPublicKey { node_id: String, pubkey_hex: String },
    /// Public key hex could not be decoded as a 32-byte Ed25519 verifying key.
    InvalidPublicKeyEncoding { node_id: String },
    /// Signature hex could not be decoded as a 64-byte Ed25519 signature.
    InvalidSignatureEncoding { node_id: String },
    /// Ed25519 strict signature verification failed.
    InvalidSignature { node_id: String },
    /// The same `node_id` appeared more than once in the attestation batch.
    DuplicateNodeId { node_id: String },
    /// Two different `node_id`s presented the same Ed25519 public key.
    DuplicatePublicKey {
        pubkey_hex: String,
        first_node_id: String,
        duplicate_node_id: String,
    },
    /// A builder attested to a different package/version/source/sandbox input tuple.
    InputMismatch {
        node_id: String,
        expected_package: String,
        expected_version: String,
        expected_source_blake3: String,
        expected_sandbox_hash: String,
        actual_package: String,
        actual_version: String,
        actual_source_blake3: String,
        actual_sandbox_hash: String,
    },
    /// Independent builders produced divergent `output_blake3` digests from identical inputs.
    OutputDivergence {
        outputs_by_digest: BTreeMap<String, Vec<String>>,
    },
    /// Fewer than `required_quorum` distinct trusted nodes confirmed the build.
    InsufficientQuorum {
        valid_confirmations: usize,
        required_quorum: usize,
    },
}

/// Outcome of verifying a set of builder attestations against a 2-of-N quorum gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuorumVerdict {
    /// At least `required_quorum` distinct trusted nodes unanimously reproduced `agreed_output_blake3`.
    Passed {
        package: String,
        version: String,
        agreed_output_blake3: String,
        confirming_nodes: Vec<String>,
        required_quorum: usize,
    },
    /// Quorum gate failed closed with one or more diagnostic reasons.
    Rejected {
        reasons: Vec<QuorumRejectionReason>,
        valid_confirmations: usize,
        required_quorum: usize,
    },
}

/// Encodes the canonical, domain-separated, length-prefixed signing payload for
/// a `BuilderAttestation`.
pub fn canonical_attestation_payload(
    node_id: &str,
    pubkey_hex: &str,
    package: &str,
    version: &str,
    source_blake3: &str,
    sandbox_hash: &str,
    output_blake3: &str,
) -> Vec<u8> {
    let fields = [
        REPRO_ATTESTATION_DOMAIN,
        node_id,
        pubkey_hex,
        package,
        version,
        source_blake3,
        sandbox_hash,
        output_blake3,
    ];
    let total_len: usize = fields.iter().map(|f| 8 + f.len()).sum();
    let mut buf = Vec::with_capacity(total_len);
    for field in fields {
        buf.extend_from_slice(&(field.len() as u64).to_le_bytes());
        buf.extend_from_slice(field.as_bytes());
    }
    buf
}

/// Signs a `BuilderAttestation` with a real Ed25519 `SigningKey`.
pub fn sign_builder_attestation(
    signing_key: &SigningKey,
    node_id: &str,
    package: &str,
    version: &str,
    source_blake3: &str,
    sandbox_hash: &str,
    output_blake3: &str,
) -> BuilderAttestation {
    let pubkey_hex = data_encoding::HEXLOWER.encode(signing_key.verifying_key().as_bytes());
    let payload = canonical_attestation_payload(
        node_id,
        &pubkey_hex,
        package,
        version,
        source_blake3,
        sandbox_hash,
        output_blake3,
    );
    let signature = signing_key.sign(&payload);
    let signature_hex = data_encoding::HEXLOWER.encode(&signature.to_bytes());
    BuilderAttestation {
        node_id: node_id.to_string(),
        pubkey_hex,
        package: package.to_string(),
        version: version.to_string(),
        source_blake3: source_blake3.to_string(),
        sandbox_hash: sandbox_hash.to_string(),
        output_blake3: output_blake3.to_string(),
        signature_hex,
    }
}

/// Verifies a 2-of-N independent-node reproducibility quorum.
///
/// Fails closed if:
/// - `required_quorum == 0` or `attestations` is empty,
/// - any attestation uses an untrusted or malformed Ed25519 key or fails strict signature verification,
/// - any `node_id` or `pubkey_hex` is duplicated (preventing single-node quorum spoofing),
/// - any builder attested to mismatched `(package, version, source_blake3, sandbox_hash)`,
/// - any builders diverged on `output_blake3`, or
/// - fewer than `required_quorum` distinct trusted nodes confirmed the same output.
pub fn verify_reproducibility_quorum(
    attestations: &[BuilderAttestation],
    required_quorum: usize,
    trusted_pubkeys: &BTreeSet<String>,
) -> QuorumVerdict {
    if required_quorum == 0 {
        return QuorumVerdict::Rejected {
            reasons: vec![QuorumRejectionReason::InvalidQuorumThreshold { required_quorum }],
            valid_confirmations: 0,
            required_quorum,
        };
    }
    if attestations.is_empty() {
        return QuorumVerdict::Rejected {
            reasons: vec![QuorumRejectionReason::EmptyAttestationSet],
            valid_confirmations: 0,
            required_quorum,
        };
    }

    let trusted_lower: BTreeSet<String> = trusted_pubkeys
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .collect();

    let mut reasons = Vec::new();
    let mut seen_nodes: BTreeSet<String> = BTreeSet::new();
    let mut seen_pubkeys: BTreeMap<String, String> = BTreeMap::new();
    let mut expected_inputs: Option<(String, String, String, String)> = None;
    let mut outputs_by_digest: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut valid_nodes: Vec<String> = Vec::new();

    for att in attestations {
        let pubkey_lower = att.pubkey_hex.trim().to_ascii_lowercase();

        // 1. Trust check.
        if !trusted_lower.contains(&pubkey_lower) {
            reasons.push(QuorumRejectionReason::UntrustedPublicKey {
                node_id: att.node_id.clone(),
                pubkey_hex: att.pubkey_hex.clone(),
            });
            continue;
        }

        // 2. Decode verifying key & signature.
        let Ok(pubkey_bytes) = data_encoding::HEXLOWER_PERMISSIVE.decode(pubkey_lower.as_bytes())
        else {
            reasons.push(QuorumRejectionReason::InvalidPublicKeyEncoding {
                node_id: att.node_id.clone(),
            });
            continue;
        };
        let Ok(pubkey_array): Result<[u8; 32], _> = pubkey_bytes.try_into() else {
            reasons.push(QuorumRejectionReason::InvalidPublicKeyEncoding {
                node_id: att.node_id.clone(),
            });
            continue;
        };
        let Ok(verifying_key) = VerifyingKey::from_bytes(&pubkey_array) else {
            reasons.push(QuorumRejectionReason::InvalidPublicKeyEncoding {
                node_id: att.node_id.clone(),
            });
            continue;
        };

        let sig_lower = att.signature_hex.trim().to_ascii_lowercase();
        let Ok(sig_bytes) = data_encoding::HEXLOWER_PERMISSIVE.decode(sig_lower.as_bytes()) else {
            reasons.push(QuorumRejectionReason::InvalidSignatureEncoding {
                node_id: att.node_id.clone(),
            });
            continue;
        };
        let Ok(sig_array): Result<[u8; 64], _> = sig_bytes.try_into() else {
            reasons.push(QuorumRejectionReason::InvalidSignatureEncoding {
                node_id: att.node_id.clone(),
            });
            continue;
        };
        let signature = Signature::from_bytes(&sig_array);

        // 3. Strict Ed25519 signature verification over canonical payload.
        let payload = canonical_attestation_payload(
            &att.node_id,
            &pubkey_lower,
            &att.package,
            &att.version,
            &att.source_blake3,
            &att.sandbox_hash,
            &att.output_blake3,
        );
        if verifying_key.verify_strict(&payload, &signature).is_err() {
            reasons.push(QuorumRejectionReason::InvalidSignature {
                node_id: att.node_id.clone(),
            });
            continue;
        }

        // 4. Reject duplicate node_id or duplicate pubkey (independent-node requirement).
        if !seen_nodes.insert(att.node_id.clone()) {
            reasons.push(QuorumRejectionReason::DuplicateNodeId {
                node_id: att.node_id.clone(),
            });
            continue;
        }
        if let Some(first_node_id) = seen_pubkeys.get(&pubkey_lower) {
            reasons.push(QuorumRejectionReason::DuplicatePublicKey {
                pubkey_hex: pubkey_lower,
                first_node_id: first_node_id.clone(),
                duplicate_node_id: att.node_id.clone(),
            });
            continue;
        }
        seen_pubkeys.insert(pubkey_lower, att.node_id.clone());

        // 5. Verify identical build inputs across all attestations.
        let current_inputs = (
            att.package.clone(),
            att.version.clone(),
            att.source_blake3.clone(),
            att.sandbox_hash.clone(),
        );
        match &expected_inputs {
            None => expected_inputs = Some(current_inputs),
            Some(expected) if expected != &current_inputs => {
                reasons.push(QuorumRejectionReason::InputMismatch {
                    node_id: att.node_id.clone(),
                    expected_package: expected.0.clone(),
                    expected_version: expected.1.clone(),
                    expected_source_blake3: expected.2.clone(),
                    expected_sandbox_hash: expected.3.clone(),
                    actual_package: current_inputs.0,
                    actual_version: current_inputs.1,
                    actual_source_blake3: current_inputs.2,
                    actual_sandbox_hash: current_inputs.3,
                });
                continue;
            }
            Some(_) => {}
        }

        outputs_by_digest
            .entry(att.output_blake3.clone())
            .or_default()
            .push(att.node_id.clone());
        valid_nodes.push(att.node_id.clone());
    }

    // 6. Check for bit-for-bit divergence among valid builders.
    if outputs_by_digest.len() > 1 {
        reasons.push(QuorumRejectionReason::OutputDivergence {
            outputs_by_digest: outputs_by_digest.clone(),
        });
    }

    let valid_confirmations = outputs_by_digest
        .values()
        .map(Vec::len)
        .max()
        .unwrap_or(0);

    if valid_confirmations < required_quorum {
        reasons.push(QuorumRejectionReason::InsufficientQuorum {
            valid_confirmations,
            required_quorum,
        });
    }

    if !reasons.is_empty() {
        return QuorumVerdict::Rejected {
            reasons,
            valid_confirmations,
            required_quorum,
        };
    }

    let (agreed_output_blake3, mut confirming_nodes) = outputs_by_digest
        .into_iter()
        .next()
        .unwrap_or_default();
    confirming_nodes.sort();
    let (package, version, _, _) = expected_inputs.unwrap_or_default();

    QuorumVerdict::Passed {
        package,
        version,
        agreed_output_blake3,
        confirming_nodes,
        required_quorum,
    }
}

/// CVE promotion policy gate level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CvePolicy {
    /// Block promotion if any `Critical` CVE is present.
    BlockCritical,
    /// Block promotion if any `High` or `Critical` CVE is present.
    BlockHigh,
    /// Never block promotion; advisories are advisory-only.
    WarnOnly,
}

/// Promotion decision returned by `evaluate_cve_gate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromoteDecision {
    Allow,
    Block { blocking_cves: Vec<CveAdvisory> },
}

/// Evaluates a package's CVE advisories against a promotion policy.
pub fn evaluate_cve_gate(cves: &[CveAdvisory], policy: CvePolicy) -> PromoteDecision {
    let blocking_cves: Vec<CveAdvisory> = match policy {
        CvePolicy::WarnOnly => Vec::new(),
        CvePolicy::BlockCritical => cves
            .iter()
            .filter(|cve| cve.severity >= CveSeverity::Critical)
            .cloned()
            .collect(),
        CvePolicy::BlockHigh => cves
            .iter()
            .filter(|cve| cve.severity >= CveSeverity::High)
            .cloned()
            .collect(),
    };

    if blocking_cves.is_empty() {
        PromoteDecision::Allow
    } else {
        PromoteDecision::Block { blocking_cves }
    }
}

/// SPDX 2.3 JSON creation info header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpdxCreationInfo {
    pub created: String,
    pub creators: Vec<String>,
}

/// SPDX 2.3 checksum entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpdxChecksum {
    pub algorithm: String,
    pub checksum_value: String,
}

/// SPDX 2.3 package descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpdxPackage {
    #[serde(rename = "SPDXID")]
    pub spdx_id: String,
    pub name: String,
    pub version_info: String,
    pub download_location: String,
    pub files_analyzed: bool,
    pub license_concluded: String,
    pub license_declared: String,
    pub checksums: Vec<SpdxChecksum>,
}

/// SPDX 2.3 dependency relationship edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpdxRelationship {
    pub spdx_element_id: String,
    pub relationship_type: String,
    pub related_spdx_element: String,
}

/// Compact SPDX 2.3 JSON Software Bill of Materials (SBOM) document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpdxDocument {
    pub spdx_version: String,
    pub data_license: String,
    #[serde(rename = "SPDXID")]
    pub spdx_id: String,
    pub name: String,
    pub document_namespace: String,
    pub creation_info: SpdxCreationInfo,
    pub packages: Vec<SpdxPackage>,
    pub relationships: Vec<SpdxRelationship>,
}

/// Generates a compact, valid SPDX 2.3 JSON SBOM for a resolved root package
/// and its transitive closure, including BLAKE3 + SHA-256 checksums, licenses,
/// and `DESCRIBES` / `DEPENDS_ON` relationships.
pub fn generate_spdx_sbom(
    root: &CatalogPackageEntry,
    closure: &[CatalogPackageEntry],
    root_output_blake3: Option<&str>,
    created_utc_rfc3339: &str,
) -> Result<String, serde_json::Error> {
    let mut all_entries: BTreeMap<String, &CatalogPackageEntry> = BTreeMap::new();
    all_entries.insert(root.name.clone(), root);
    for entry in closure {
        all_entries.entry(entry.name.clone()).or_insert(entry);
    }

    let mut spdx_ids: BTreeMap<String, String> = BTreeMap::new();
    for (name, entry) in &all_entries {
        spdx_ids.insert(name.clone(), make_spdx_id(&entry.name, &entry.version));
    }

    let mut packages = Vec::with_capacity(all_entries.len());
    for (name, entry) in &all_entries {
        let canonical_meta = format!(
            "mantlepkgs:{}:{}:{}:{}:{}",
            entry.domain, entry.name, entry.version, entry.license, entry.closure_bytes
        );
        let blake3_hex = if name == &root.name {
            root_output_blake3
                .map(ToString::to_string)
                .unwrap_or_else(|| blake3::hash(canonical_meta.as_bytes()).to_hex().to_string())
        } else {
            blake3::hash(canonical_meta.as_bytes()).to_hex().to_string()
        };
        let mut sha256 = Sha256::new();
        sha256.update(canonical_meta.as_bytes());
        sha256.update(blake3_hex.as_bytes());
        let sha256_hex = data_encoding::HEXLOWER.encode(&sha256.finalize());

        packages.push(SpdxPackage {
            spdx_id: spdx_ids[name].clone(),
            name: entry.name.clone(),
            version_info: entry.version.clone(),
            download_location: format!(
                "https://cache.mantlepkgs.onix.dev/{}/{}-{}",
                entry.domain, entry.name, entry.version
            ),
            files_analyzed: false,
            license_concluded: entry.license.clone(),
            license_declared: entry.license.clone(),
            checksums: vec![
                SpdxChecksum {
                    algorithm: "BLAKE3".to_string(),
                    checksum_value: blake3_hex,
                },
                SpdxChecksum {
                    algorithm: "SHA256".to_string(),
                    checksum_value: sha256_hex,
                },
            ],
        });
    }

    let root_spdx_id = spdx_ids[&root.name].clone();
    let mut relationships = vec![SpdxRelationship {
        spdx_element_id: "SPDXRef-DOCUMENT".to_string(),
        relationship_type: "DESCRIBES".to_string(),
        related_spdx_element: root_spdx_id,
    }];

    for (name, entry) in &all_entries {
        let from_id = &spdx_ids[name];
        let mut unique_deps: BTreeSet<&str> = BTreeSet::new();
        for dep in &entry.deps {
            let dep_base = dep.split('@').next().unwrap_or(dep).trim();
            if unique_deps.insert(dep_base)
                && let Some(target_id) = spdx_ids.get(dep_base)
            {
                relationships.push(SpdxRelationship {
                    spdx_element_id: from_id.clone(),
                    relationship_type: "DEPENDS_ON".to_string(),
                    related_spdx_element: target_id.clone(),
                });
            }
        }
    }

    let ns_seed = format!(
        "{}:{}:{}",
        root.name,
        root.version,
        root_output_blake3.unwrap_or("unverified")
    );
    let ns_hash = blake3::hash(ns_seed.as_bytes()).to_hex();
    let doc = SpdxDocument {
        spdx_version: SPDX_VERSION.to_string(),
        data_license: "CC0-1.0".to_string(),
        spdx_id: "SPDXRef-DOCUMENT".to_string(),
        name: format!("{}-{}-sbom", root.name, root.version),
        document_namespace: format!(
            "https://mantlepkgs.onix.dev/spdx/{}-{}-{}",
            root.name,
            root.version,
            &ns_hash[..16]
        ),
        creation_info: SpdxCreationInfo {
            created: created_utc_rfc3339.to_string(),
            creators: vec!["Tool: mantlepkgs-supply-chain-0.1.0".to_string()],
        },
        packages,
        relationships,
    };

    serde_json::to_string_pretty(&doc)
}

fn make_spdx_id(name: &str, version: &str) -> String {
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    };
    format!("SPDXRef-Package-{}-{}", sanitize(name), sanitize(version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mantlepkgs_catalog_index::PackageSourceTier;

    #[test]
    fn reproducibility_quorum_ed25519_passes_2_of_2_and_rejects_divergence_or_critical_cve() {
        let aspen1_key = SigningKey::from_bytes(&[0x11u8; 32]);
        let aspen2_key = SigningKey::from_bytes(&[0x22u8; 32]);
        let rogue_key = SigningKey::from_bytes(&[0x99u8; 32]);

        let aspen1_pub = data_encoding::HEXLOWER.encode(aspen1_key.verifying_key().as_bytes());
        let aspen2_pub = data_encoding::HEXLOWER.encode(aspen2_key.verifying_key().as_bytes());

        let mut trusted = BTreeSet::new();
        trusted.insert(aspen1_pub);
        trusted.insert(aspen2_pub);

        let src_digest = blake3::hash(b"ripgrep-14.1.1-source-tarball").to_hex().to_string();
        let sandbox_digest = blake3::hash(b"mantle-hermetic-sandbox-v1").to_hex().to_string();
        let good_output = blake3::hash(b"ripgrep-14.1.1-elf-binary").to_hex().to_string();
        let diverged_output = blake3::hash(b"ripgrep-14.1.1-tampered-binary").to_hex().to_string();

        // 1. 2-of-2 independent builders agree -> PASS.
        let att_aspen1 = sign_builder_attestation(
            &aspen1_key,
            "aspen1",
            "ripgrep",
            "14.1.1",
            &src_digest,
            &sandbox_digest,
            &good_output,
        );
        let att_aspen2 = sign_builder_attestation(
            &aspen2_key,
            "aspen2",
            "ripgrep",
            "14.1.1",
            &src_digest,
            &sandbox_digest,
            &good_output,
        );

        let pass_verdict =
            verify_reproducibility_quorum(&[att_aspen1.clone(), att_aspen2.clone()], 2, &trusted);
        assert_eq!(
            pass_verdict,
            QuorumVerdict::Passed {
                package: "ripgrep".to_string(),
                version: "14.1.1".to_string(),
                agreed_output_blake3: good_output.clone(),
                confirming_nodes: vec!["aspen1".to_string(), "aspen2".to_string()],
                required_quorum: 2,
            }
        );

        // 2. Duplicate-node spoof (aspen1 submitting twice) -> REJECT.
        let dup_verdict =
            verify_reproducibility_quorum(&[att_aspen1.clone(), att_aspen1.clone()], 2, &trusted);
        match dup_verdict {
            QuorumVerdict::Rejected { reasons, .. } => {
                assert!(reasons.iter().any(|r| matches!(
                    r,
                    QuorumRejectionReason::DuplicateNodeId { node_id } if node_id == "aspen1"
                )));
            }
            other => panic!("expected duplicate-node rejection, got {other:?}"),
        }

        // 3. Untrusted key -> REJECT.
        let rogue_att = sign_builder_attestation(
            &rogue_key,
            "rogue-node",
            "ripgrep",
            "14.1.1",
            &src_digest,
            &sandbox_digest,
            &good_output,
        );
        let rogue_verdict =
            verify_reproducibility_quorum(&[att_aspen1.clone(), rogue_att], 2, &trusted);
        match rogue_verdict {
            QuorumVerdict::Rejected { reasons, .. } => {
                assert!(reasons.iter().any(|r| matches!(
                    r,
                    QuorumRejectionReason::UntrustedPublicKey { node_id, .. } if node_id == "rogue-node"
                )));
            }
            other => panic!("expected untrusted-key rejection, got {other:?}"),
        }

        // 4. Mismatched output_blake3 between aspen1 and aspen2 -> REJECT with OutputDivergence.
        let att_aspen2_diverged = sign_builder_attestation(
            &aspen2_key,
            "aspen2",
            "ripgrep",
            "14.1.1",
            &src_digest,
            &sandbox_digest,
            &diverged_output,
        );
        let div_verdict = verify_reproducibility_quorum(
            &[att_aspen1, att_aspen2_diverged],
            2,
            &trusted,
        );
        match div_verdict {
            QuorumVerdict::Rejected { reasons, .. } => {
                assert!(reasons.iter().any(|r| matches!(
                    r,
                    QuorumRejectionReason::OutputDivergence { outputs_by_digest }
                        if outputs_by_digest.len() == 2
                            && outputs_by_digest.contains_key(&good_output)
                            && outputs_by_digest.contains_key(&diverged_output)
                )));
            }
            other => panic!("expected output-divergence rejection, got {other:?}"),
        }

        // 5. CVE promotion policy gate: Critical CVE blocks under BlockCritical, allowed under WarnOnly.
        let cves = vec![
            CveAdvisory {
                id: "CVE-2026-0001".to_string(),
                severity: CveSeverity::Critical,
                summary: "Remote code execution in parser".to_string(),
                fixed_in: Some("14.1.2".to_string()),
            },
            CveAdvisory {
                id: "CVE-2026-0002".to_string(),
                severity: CveSeverity::Medium,
                summary: "Minor denial of service".to_string(),
                fixed_in: None,
            },
        ];
        match evaluate_cve_gate(&cves, CvePolicy::BlockCritical) {
            PromoteDecision::Block { blocking_cves } => {
                assert_eq!(blocking_cves.len(), 1);
                assert_eq!(blocking_cves[0].id, "CVE-2026-0001");
            }
            PromoteDecision::Allow => panic!("expected BlockCritical to block critical CVE"),
        }
        assert_eq!(
            evaluate_cve_gate(&cves, CvePolicy::WarnOnly),
            PromoteDecision::Allow
        );

        // 6. Valid SPDX 2.3 JSON SBOM output with BLAKE3 + SHA-256 checksums and DEPENDS_ON edges.
        let pcre2 = CatalogPackageEntry {
            name: "pcre2".to_string(),
            version: "10.44.0".to_string(),
            domain: "core".to_string(),
            description: "Perl-compatible regular expressions library".to_string(),
            license: "BSD-3-Clause".to_string(),
            closure_bytes: 2_400_000,
            deps: vec![],
            cves: vec![],
            source_tier: PackageSourceTier::NativeMantlepkgs,
            abi_cutoff_enabled: true,
        };
        let ripgrep = CatalogPackageEntry {
            name: "ripgrep".to_string(),
            version: "14.1.1".to_string(),
            domain: "cli".to_string(),
            description: "Fast regex search tool".to_string(),
            license: "MIT".to_string(),
            closure_bytes: 6_500_000,
            deps: vec!["pcre2".to_string()],
            cves: vec![],
            source_tier: PackageSourceTier::NativeMantlepkgs,
            abi_cutoff_enabled: true,
        };

        let sbom_json = generate_spdx_sbom(
            &ripgrep,
            &[pcre2],
            Some(&good_output),
            "2026-12-19T05:30:00Z",
        )
        .expect("generate SPDX 2.3 JSON");
        let parsed: SpdxDocument =
            serde_json::from_str(&sbom_json).expect("parse generated SPDX 2.3 JSON");
        assert_eq!(parsed.spdx_version, "SPDX-2.3");
        assert_eq!(parsed.data_license, "CC0-1.0");
        assert_eq!(parsed.packages.len(), 2);
        assert!(parsed.packages.iter().any(|p| {
            p.name == "ripgrep"
                && p.checksums
                    .iter()
                    .any(|c| c.algorithm == "BLAKE3" && c.checksum_value == good_output)
                && p.checksums.iter().any(|c| c.algorithm == "SHA256")
        }));
        assert!(parsed
            .relationships
            .iter()
            .any(|r| r.relationship_type == "DESCRIBES"));
        assert!(parsed.relationships.iter().any(|r| {
            r.relationship_type == "DEPENDS_ON"
                && r.spdx_element_id == "SPDXRef-Package-ripgrep-14.1.1"
                && r.related_spdx_element == "SPDXRef-Package-pcre2-10.44.0"
        }));
    }
}
