#![forbid(unsafe_code)]
//! Content-addressed early cutoff and `k`-of-`N` builder attestation quorum verification.
//!
//! Versioned schema: `mantle.ca-realization.v1`.
//!
//! When an upstream derivation rebuilds (for example after a source comment edit or
//! internal refactor) and produces either the exact same content-addressed output
//! (`output_ca_blake3`) or the exact same public ABI surface (`abi_digest`),
//! downstream build nodes whose upstream dependencies all hit early cutoff are
//! skipped with zero sandbox executions. When a [`QuorumPolicy`] is configured,
//! reused realizations must carry valid Ed25519 attestations from at least
//! `min_distinct_signers` distinct trusted verifying keys — untrusted keys,
//! duplicate signers, or tampered digests fail closed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;

use data_encoding::HEXLOWER;
use data_encoding::HEXLOWER_PERMISSIVE;
use ed25519_dalek::PUBLIC_KEY_LENGTH;
use ed25519_dalek::SIGNATURE_LENGTH;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;

/// Versioned schema identifier for persisted CA realization stores and canonical
/// Ed25519 attestation payloads.
pub const CA_REALIZATION_SCHEMA: &str = "mantle.ca-realization.v1";

/// Domain separator for downstream dependency CA fingerprints.
pub const CA_DEP_FINGERPRINT_DOMAIN: &str = "mantle.ca-dep-fingerprint.v1";

/// Optional derivation environment key declaring an explicit public ABI surface digest.
pub const CA_ABI_DIGEST_ENV_KEY: &str = "MANTLE_CA_ABI_DIGEST";

/// Optional derivation environment key declaring a stable logical node identifier
/// across edits that change the `.drv` path.
pub const CA_LOGICAL_NODE_ID_ENV_KEY: &str = "MANTLE_CA_LOGICAL_NODE_ID";

/// Maximum serialized realization store file size read from disk (64 MiB).
pub const MAX_CA_STORE_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum number of DAG nodes processed in a single early-cutoff propagation pass.
pub const MAX_DAG_EARLY_CUTOFF_NODES: usize = 65_536;

/// Lookup key identifying a content-addressed build output realization.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CaRealizationKey {
    /// BLAKE3 hex digest identifying the input derivation or logical build node.
    pub input_drv_blake3: String,
    /// Derivation output name (for example `"out"`, `"lib"`, `"dev"`).
    pub output_name: String,
}

/// Ed25519 builder attestation over a [`CaRealization`]'s canonical domain-separated payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaAttestation {
    /// Human-readable builder or host identifier.
    pub signer_id: String,
    /// 32-byte Ed25519 verifying key encoded as hex.
    pub verifying_key_hex: String,
    /// 64-byte Ed25519 signature encoded as hex.
    pub signature_hex: String,
}

/// Recorded content-addressed realization for a single `(input_drv_blake3, output_name)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaRealization {
    /// Realization lookup key.
    pub key: CaRealizationKey,
    /// BLAKE3 hex digest of the realized content-addressed output.
    pub output_ca_blake3: String,
    /// Optional BLAKE3 hex digest of the public ABI surface (e.g. `.rmeta` / header ABI).
    pub abi_digest: Option<String>,
    /// Builder Ed25519 attestations over this realization.
    pub attestations: Vec<CaAttestation>,
}

/// Fail-closed `k`-of-`N` builder attestation quorum policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuorumPolicy {
    /// Minimum number of distinct trusted Ed25519 verifying keys required (`>= 1`).
    pub min_distinct_signers: usize,
    /// Set of trusted 32-byte Ed25519 verifying keys encoded as hex.
    pub trusted_verifying_keys_hex: BTreeSet<String>,
}

/// Reason a rebuilt output satisfied content-addressed early cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CutoffMatchKind {
    /// The rebuilt output produced the exact same `output_ca_blake3` digest.
    ExactOutput,
    /// The rebuilt output bytes changed, but the non-empty public `abi_digest` stayed identical.
    AbiSurface,
}

/// Outcome of evaluating content-addressed early cutoff for a single output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EarlyCutoffDecision {
    /// Downstream consumers can skip rebuilding by reusing the prior realization.
    CutoffHit {
        /// Reused content-addressed output BLAKE3 digest from the prior realization.
        reused_output_ca_blake3: String,
        /// Whether cutoff matched on exact output bytes or public ABI surface.
        matched_via: CutoffMatchKind,
    },
    /// Downstream consumers must rebuild.
    RebuildRequired {
        /// Human-readable reason early cutoff did not apply.
        reason: String,
    },
    /// Prior realization failed `k`-of-`N` builder quorum verification (fail-closed).
    QuorumRejected {
        /// Number of distinct trusted signers that passed verification.
        verified_signers: usize,
        /// Minimum distinct trusted signers required by policy.
        required_signers: usize,
    },
}

impl EarlyCutoffDecision {
    /// Returns `true` iff this decision authorizes early-cutoff skipping.
    #[must_use]
    pub fn is_cutoff_hit(&self) -> bool {
        matches!(self, Self::CutoffHit { .. })
    }
}

/// Fail-closed error taxonomy for [`verify_quorum_attestations`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuorumError {
    #[error("invalid quorum policy: {reason}")]
    InvalidPolicy { reason: String },

    #[error("invalid CA realization payload: {reason}")]
    InvalidRealization { reason: String },

    #[error("malformed verifying key for signer '{signer_id}': {reason}")]
    MalformedVerifyingKey { signer_id: String, reason: String },

    #[error("untrusted signer '{signer_id}' with key '{verifying_key_hex}'")]
    UntrustedSigner {
        signer_id: String,
        verifying_key_hex: String,
    },

    #[error("malformed signature for signer '{signer_id}': {reason}")]
    MalformedSignature { signer_id: String, reason: String },

    #[error("invalid Ed25519 signature for signer '{signer_id}' with key '{verifying_key_hex}'")]
    InvalidSignature {
        signer_id: String,
        verifying_key_hex: String,
    },

    #[error("insufficient distinct trusted signers: verified {verified_signers}, required {required_signers}")]
    InsufficientQuorum {
        verified_signers: usize,
        required_signers: usize,
    },
}

/// Errors returned by [`CaRealizationStore`] persistence operations.
#[derive(Debug, thiserror::Error)]
pub enum CaStoreError {
    #[error("I/O error accessing CA realization store: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization/deserialization error in CA realization store: {0}")]
    Json(#[from] serde_json::Error),

    #[error("unsupported CA realization store schema '{found}', expected '{expected}'")]
    UnsupportedSchema { found: String, expected: &'static str },

    #[error("CA realization store file size {actual_bytes} exceeds maximum {max_bytes} bytes")]
    FileTooLarge { actual_bytes: u64, max_bytes: u64 },

    #[error("duplicate CA realization key ({input_drv_blake3}, {output_name}) in persisted store")]
    DuplicateKey {
        input_drv_blake3: String,
        output_name: String,
    },
}

/// Build graph node used by [`plan_dag_early_cutoff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagBuildNode {
    /// Stable node identifier within the DAG (for example a derivation path or unit ID).
    pub node_id: String,
    /// Input derivation BLAKE3 digest used to look up prior realizations in [`CaRealizationStore`].
    pub input_drv_blake3: String,
    /// Output name produced by this node (for example `"out"`).
    pub output_name: String,
    /// Direct upstream dependency `node_id`s in the build DAG.
    pub dependencies: Vec<String>,
}

/// Observed rebuild outcome for an upstream DAG node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpstreamChangeStatus {
    /// Node was evaluated and produced an [`EarlyCutoffDecision`] (only `CutoffHit` propagates
    /// skips).
    CutoffHit(EarlyCutoffDecision),
    /// Node rebuilt and produced a genuinely new output digest.
    Changed { new_output_ca_blake3: String },
    /// Node failed quorum verification and must trigger conservative downstream rebuilds.
    QuorumRejected {
        verified_signers: usize,
        required_signers: usize,
    },
}

/// Action planned for a single node in [`DagEarlyCutoffPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DagNodeAction {
    /// Skip executing this node via content-addressed early cutoff.
    SkipEarlyCutoff {
        reused_output_ca_blake3: Option<String>,
        reason: String,
    },
    /// Execute/rebuild this node.
    Rebuild { reason: String },
}

impl DagNodeAction {
    /// Returns `true` iff the node is skipped via early cutoff.
    #[must_use]
    pub fn is_skipped(&self) -> bool {
        matches!(self, Self::SkipEarlyCutoff { .. })
    }
}

/// Result of propagating early-cutoff decisions across a build DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagEarlyCutoffPlan {
    /// Planned action for every node keyed by `node_id`.
    pub node_actions: BTreeMap<String, DagNodeAction>,
    /// Nodes skipped via early cutoff in deterministic topological order.
    pub skipped_nodes: Vec<String>,
    /// Nodes requiring rebuild in deterministic topological order.
    pub rebuild_nodes: Vec<String>,
}

/// Encode an Ed25519 verifying key as canonical lowercase hex (64 characters).
#[must_use]
pub fn verifying_key_hex(verifying_key: &VerifyingKey) -> String {
    let encoded = HEXLOWER.encode(verifying_key.as_bytes());
    debug_assert_eq!(encoded.len(), PUBLIC_KEY_LENGTH * 2);
    encoded
}

/// Build the canonical domain-separated payload bytes signed by builder attestations:
/// `"mantle.ca-realization.v1\0" || input_drv_blake3 || "\0" || output_name || "\0" ||
/// output_ca_blake3 || "\0" || abi_digest.unwrap_or("")`.
#[must_use]
pub fn canonical_attestation_bytes(
    key: &CaRealizationKey,
    output_ca_blake3: &str,
    abi_digest: Option<&str>,
) -> Vec<u8> {
    let abi = abi_digest.unwrap_or("");
    let total_len = CA_REALIZATION_SCHEMA
        .len()
        .saturating_add(key.input_drv_blake3.len())
        .saturating_add(key.output_name.len())
        .saturating_add(output_ca_blake3.len())
        .saturating_add(abi.len())
        .saturating_add(4);
    let mut payload = Vec::with_capacity(total_len);
    payload.extend_from_slice(CA_REALIZATION_SCHEMA.as_bytes());
    payload.push(0);
    payload.extend_from_slice(key.input_drv_blake3.as_bytes());
    payload.push(0);
    payload.extend_from_slice(key.output_name.as_bytes());
    payload.push(0);
    payload.extend_from_slice(output_ca_blake3.as_bytes());
    payload.push(0);
    payload.extend_from_slice(abi.as_bytes());
    debug_assert_eq!(payload.len(), total_len);
    payload
}

/// Sign a CA realization with an Ed25519 signing key, producing a canonical [`CaAttestation`].
#[must_use]
pub fn sign_realization_attestation(
    signer_id: impl Into<String>,
    signing_key: &SigningKey,
    key: &CaRealizationKey,
    output_ca_blake3: &str,
    abi_digest: Option<&str>,
) -> CaAttestation {
    let payload = canonical_attestation_bytes(key, output_ca_blake3, abi_digest);
    let signature = signing_key.sign(&payload);
    let verifying = signing_key.verifying_key();
    CaAttestation {
        signer_id: signer_id.into(),
        verifying_key_hex: verifying_key_hex(&verifying),
        signature_hex: HEXLOWER.encode(&signature.to_bytes()),
    }
}

fn parse_verifying_key_hex(raw_hex: &str) -> Result<(VerifyingKey, [u8; PUBLIC_KEY_LENGTH]), String> {
    let trimmed = raw_hex.trim();
    if trimmed.len() != PUBLIC_KEY_LENGTH * 2 {
        return Err(format!("expected {} hex characters, got {}", PUBLIC_KEY_LENGTH * 2, trimmed.len()));
    }
    let decoded = HEXLOWER_PERMISSIVE
        .decode(trimmed.as_bytes())
        .map_err(|err| format!("invalid hex encoding: {err}"))?;
    let key_bytes: [u8; PUBLIC_KEY_LENGTH] =
        decoded.try_into().map_err(|_| format!("expected {PUBLIC_KEY_LENGTH} verifying key bytes"))?;
    let verifying_key =
        VerifyingKey::from_bytes(&key_bytes).map_err(|err| format!("invalid Ed25519 public key: {err}"))?;
    Ok((verifying_key, key_bytes))
}

fn parse_signature_hex(raw_hex: &str) -> Result<Signature, String> {
    let trimmed = raw_hex.trim();
    if trimmed.len() != SIGNATURE_LENGTH * 2 {
        return Err(format!("expected {} hex characters, got {}", SIGNATURE_LENGTH * 2, trimmed.len()));
    }
    let decoded = HEXLOWER_PERMISSIVE
        .decode(trimmed.as_bytes())
        .map_err(|err| format!("invalid hex encoding: {err}"))?;
    let sig_bytes: [u8; SIGNATURE_LENGTH] =
        decoded.try_into().map_err(|_| format!("expected {SIGNATURE_LENGTH} signature bytes"))?;
    Ok(Signature::from_bytes(&sig_bytes))
}

fn validate_realization_fields(realization: &CaRealization) -> Result<(), QuorumError> {
    if realization.key.input_drv_blake3.is_empty() {
        return Err(QuorumError::InvalidRealization {
            reason: "input_drv_blake3 must not be empty".to_string(),
        });
    }
    if realization.key.output_name.is_empty() {
        return Err(QuorumError::InvalidRealization {
            reason: "output_name must not be empty".to_string(),
        });
    }
    if realization.output_ca_blake3.is_empty() {
        return Err(QuorumError::InvalidRealization {
            reason: "output_ca_blake3 must not be empty".to_string(),
        });
    }
    let has_nul = realization.key.input_drv_blake3.contains('\0')
        || realization.key.output_name.contains('\0')
        || realization.output_ca_blake3.contains('\0')
        || realization.abi_digest.as_deref().is_some_and(|abi| abi.contains('\0'));
    if has_nul {
        return Err(QuorumError::InvalidRealization {
            reason: "realization fields must not contain NUL bytes".to_string(),
        });
    }
    Ok(())
}

/// Verify `k`-of-`N` builder Ed25519 attestations on a [`CaRealization`] against `policy`.
///
/// Enforces fail-closed invariants:
/// - `policy.min_distinct_signers >= 1` and `<=` number of distinct valid trusted keys.
/// - Every attestation key must parse as a valid Ed25519 verifying key and belong to
///   `policy.trusted_verifying_keys_hex` (rogue/untrusted signers fail closed immediately).
/// - Every Ed25519 signature must pass strict verification (`verify_strict`) over
///   [`canonical_attestation_bytes`].
/// - Signers are deduplicated by canonical 32-byte verifying key so a single key signing multiple
///   times counts at most once.
pub fn verify_quorum_attestations(realization: &CaRealization, policy: &QuorumPolicy) -> Result<usize, QuorumError> {
    if policy.min_distinct_signers == 0 {
        return Err(QuorumError::InvalidPolicy {
            reason: "min_distinct_signers must be at least 1".to_string(),
        });
    }
    if policy.trusted_verifying_keys_hex.is_empty() {
        return Err(QuorumError::InvalidPolicy {
            reason: "trusted_verifying_keys_hex must not be empty".to_string(),
        });
    }

    let mut trusted_keys: BTreeSet<[u8; PUBLIC_KEY_LENGTH]> = BTreeSet::new();
    for raw_key in &policy.trusted_verifying_keys_hex {
        let (_, key_bytes) = parse_verifying_key_hex(raw_key).map_err(|reason| QuorumError::InvalidPolicy {
            reason: format!("invalid trusted verifying key '{raw_key}': {reason}"),
        })?;
        trusted_keys.insert(key_bytes);
    }
    if trusted_keys.len() < policy.min_distinct_signers {
        return Err(QuorumError::InvalidPolicy {
            reason: format!(
                "min_distinct_signers ({}) exceeds distinct trusted key count ({})",
                policy.min_distinct_signers,
                trusted_keys.len()
            ),
        });
    }

    validate_realization_fields(realization)?;
    let message =
        canonical_attestation_bytes(&realization.key, &realization.output_ca_blake3, realization.abi_digest.as_deref());

    let mut verified_keys: BTreeSet<[u8; PUBLIC_KEY_LENGTH]> = BTreeSet::new();
    for attestation in &realization.attestations {
        let (verifying_key, key_bytes) = parse_verifying_key_hex(&attestation.verifying_key_hex).map_err(|reason| {
            QuorumError::MalformedVerifyingKey {
                signer_id: attestation.signer_id.clone(),
                reason,
            }
        })?;
        let canonical_hex = HEXLOWER.encode(&key_bytes);
        if !trusted_keys.contains(&key_bytes) {
            return Err(QuorumError::UntrustedSigner {
                signer_id: attestation.signer_id.clone(),
                verifying_key_hex: canonical_hex,
            });
        }
        let signature =
            parse_signature_hex(&attestation.signature_hex).map_err(|reason| QuorumError::MalformedSignature {
                signer_id: attestation.signer_id.clone(),
                reason,
            })?;
        verifying_key.verify_strict(&message, &signature).map_err(|_| QuorumError::InvalidSignature {
            signer_id: attestation.signer_id.clone(),
            verifying_key_hex: canonical_hex,
        })?;
        verified_keys.insert(key_bytes);
    }

    let verified_signers = verified_keys.len();
    if verified_signers < policy.min_distinct_signers {
        return Err(QuorumError::InsufficientQuorum {
            verified_signers,
            required_signers: policy.min_distinct_signers,
        });
    }
    debug_assert!(verified_signers >= policy.min_distinct_signers);
    Ok(verified_signers)
}

/// Evaluate whether a rebuilt output satisfies content-addressed early cutoff against
/// a previous [`CaRealization`] and optional [`QuorumPolicy`].
#[must_use]
pub fn evaluate_early_cutoff(
    prev: Option<&CaRealization>,
    current_output_ca_blake3: &str,
    current_abi_digest: Option<&str>,
    policy: Option<&QuorumPolicy>,
) -> EarlyCutoffDecision {
    let Some(previous) = prev else {
        return EarlyCutoffDecision::RebuildRequired {
            reason: "no previous CA realization recorded".to_string(),
        };
    };

    if let Some(quorum_policy) = policy {
        match verify_quorum_attestations(previous, quorum_policy) {
            Ok(_) => {}
            Err(QuorumError::InsufficientQuorum {
                verified_signers,
                required_signers,
            }) => {
                return EarlyCutoffDecision::QuorumRejected {
                    verified_signers,
                    required_signers,
                };
            }
            Err(_) => {
                return EarlyCutoffDecision::QuorumRejected {
                    verified_signers: 0,
                    required_signers: quorum_policy.min_distinct_signers,
                };
            }
        }
    }

    if previous.output_ca_blake3.is_empty() || current_output_ca_blake3.is_empty() {
        return EarlyCutoffDecision::RebuildRequired {
            reason: "empty output CA digest cannot satisfy early cutoff".to_string(),
        };
    }

    if previous.output_ca_blake3 == current_output_ca_blake3 {
        return EarlyCutoffDecision::CutoffHit {
            reused_output_ca_blake3: previous.output_ca_blake3.clone(),
            matched_via: CutoffMatchKind::ExactOutput,
        };
    }

    if let (Some(prev_abi), Some(curr_abi)) = (previous.abi_digest.as_deref(), current_abi_digest)
        && !prev_abi.is_empty()
        && !curr_abi.is_empty()
        && prev_abi == curr_abi
    {
        return EarlyCutoffDecision::CutoffHit {
            reused_output_ca_blake3: previous.output_ca_blake3.clone(),
            matched_via: CutoffMatchKind::AbiSurface,
        };
    }

    EarlyCutoffDecision::RebuildRequired {
        reason: "rebuilt output CA digest and public ABI digest both changed".to_string(),
    }
}

/// Compute a canonical BLAKE3 hex fingerprint over a node's upstream dependency CA outputs.
#[must_use]
pub fn compute_downstream_dep_ca_fingerprint(dep_outputs: &BTreeMap<String, String>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CA_DEP_FINGERPRINT_DOMAIN.as_bytes());
    hasher.update(&[0]);
    for (dep_id, output_ca) in dep_outputs {
        hasher.update(dep_id.as_bytes());
        hasher.update(&[0]);
        hasher.update(output_ca.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedCaRealizationStore {
    schema: String,
    realizations: Vec<CaRealization>,
    #[serde(default)]
    downstream_dep_ca_fingerprints: BTreeMap<String, String>,
}

/// In-memory content-addressed realization store with optional atomic JSON persistence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaRealizationStore {
    realizations: BTreeMap<CaRealizationKey, CaRealization>,
    downstream_dep_ca_fingerprints: BTreeMap<String, String>,
}

impl CaRealizationStore {
    /// Create an empty realization store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a realization by `(input_drv_blake3, output_name)`.
    #[must_use]
    pub fn get(&self, key: &CaRealizationKey) -> Option<&CaRealization> {
        self.realizations.get(key)
    }

    /// Insert or replace a realization without policy checks.
    pub fn insert(&mut self, realization: CaRealization) -> Option<CaRealization> {
        self.realizations.insert(realization.key.clone(), realization)
    }

    /// Verify a realization against `policy` fail-closed before inserting it into the store.
    pub fn insert_verified(&mut self, realization: CaRealization, policy: &QuorumPolicy) -> Result<usize, QuorumError> {
        let verified = verify_quorum_attestations(&realization, policy)?;
        self.realizations.insert(realization.key.clone(), realization);
        Ok(verified)
    }

    /// Upsert a realization and attach `attestation`. If an existing realization for `key`
    /// already matches `output_ca_blake3` and `abi_digest`, distinct attestations are
    /// accumulated rather than overwritten.
    pub fn upsert_with_attestation(
        &mut self,
        key: CaRealizationKey,
        output_ca_blake3: String,
        abi_digest: Option<String>,
        attestation: CaAttestation,
    ) {
        if let Some(existing) = self.realizations.get_mut(&key)
            && existing.output_ca_blake3 == output_ca_blake3
            && existing.abi_digest == abi_digest
        {
            let already_present = existing.attestations.iter().any(|existing_att| {
                existing_att.verifying_key_hex.eq_ignore_ascii_case(&attestation.verifying_key_hex)
            });
            if !already_present {
                existing.attestations.push(attestation);
            }
            return;
        }
        self.realizations.insert(key.clone(), CaRealization {
            key,
            output_ca_blake3,
            abi_digest,
            attestations: vec![attestation],
        });
    }

    /// Number of stored realizations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.realizations.len()
    }

    /// Returns `true` when no realizations are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.realizations.is_empty()
    }

    /// Read-only view of all stored realizations.
    #[must_use]
    pub fn realizations(&self) -> &BTreeMap<CaRealizationKey, CaRealization> {
        &self.realizations
    }

    /// Look up the stored downstream dependency CA fingerprint for a DAG node.
    #[must_use]
    pub fn downstream_dep_ca_fingerprint(&self, node_id: &str) -> Option<&str> {
        self.downstream_dep_ca_fingerprints.get(node_id).map(String::as_str)
    }

    /// Compute and persist the canonical downstream dependency CA fingerprint for `node_id`.
    pub fn record_downstream_dep_ca_fingerprint(
        &mut self,
        node_id: impl Into<String>,
        dep_outputs: &BTreeMap<String, String>,
    ) -> String {
        let fingerprint = compute_downstream_dep_ca_fingerprint(dep_outputs);
        self.downstream_dep_ca_fingerprints.insert(node_id.into(), fingerprint.clone());
        fingerprint
    }

    /// Load a realization store from JSON on disk, verifying the versioned schema fail-closed.
    pub fn load_from_path(path: &Path) -> Result<Self, CaStoreError> {
        let metadata = std::fs::metadata(path)?;
        if metadata.len() > MAX_CA_STORE_FILE_BYTES {
            return Err(CaStoreError::FileTooLarge {
                actual_bytes: metadata.len(),
                max_bytes: MAX_CA_STORE_FILE_BYTES,
            });
        }
        let bytes = std::fs::read(path)?;
        let persisted: PersistedCaRealizationStore = serde_json::from_slice(&bytes)?;
        if persisted.schema != CA_REALIZATION_SCHEMA {
            return Err(CaStoreError::UnsupportedSchema {
                found: persisted.schema,
                expected: CA_REALIZATION_SCHEMA,
            });
        }
        let mut realizations = BTreeMap::new();
        for item in persisted.realizations {
            let key = item.key.clone();
            if realizations.insert(key.clone(), item).is_some() {
                return Err(CaStoreError::DuplicateKey {
                    input_drv_blake3: key.input_drv_blake3,
                    output_name: key.output_name,
                });
            }
        }
        Ok(Self {
            realizations,
            downstream_dep_ca_fingerprints: persisted.downstream_dep_ca_fingerprints,
        })
    }

    /// Persist the store atomically via same-directory temp file + `sync_all` + atomic rename.
    pub fn save_to_path_atomic(&self, path: &Path) -> Result<(), CaStoreError> {
        let parent = path
            .parent()
            .filter(|candidate| !candidate.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;

        let persisted = PersistedCaRealizationStore {
            schema: CA_REALIZATION_SCHEMA.to_string(),
            realizations: self.realizations.values().cloned().collect(),
            downstream_dep_ca_fingerprints: self.downstream_dep_ca_fingerprints.clone(),
        };
        let encoded = serde_json::to_vec_pretty(&persisted)?;

        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(&encoded)?;
        temp.as_file().sync_all()?;
        temp.persist(path).map_err(|err| CaStoreError::Io(err.error))?;

        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropagatedStatus {
    Cutoff,
    Changed,
}

fn topological_order_indices(nodes: &[DagBuildNode]) -> (Vec<usize>, BTreeSet<usize>) {
    let mut index_by_id: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, node) in nodes.iter().enumerate() {
        index_by_id.entry(node.node_id.as_str()).or_insert(idx);
    }

    let mut in_degree: Vec<usize> = vec![0; nodes.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (idx, node) in nodes.iter().enumerate() {
        let mut seen_deps: BTreeSet<usize> = BTreeSet::new();
        for dep_id in &node.dependencies {
            if let Some(&dep_idx) = index_by_id.get(dep_id.as_str())
                && seen_deps.insert(dep_idx)
            {
                in_degree[idx] = in_degree[idx].saturating_add(1);
                dependents[dep_idx].push(idx);
            }
        }
    }

    let mut ready: VecDeque<usize> = VecDeque::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            ready.push_back(idx);
        }
    }

    let mut ordered = Vec::with_capacity(nodes.len());
    while let Some(idx) = ready.pop_front() {
        ordered.push(idx);
        for &child in &dependents[idx] {
            in_degree[child] = in_degree[child].saturating_sub(1);
            if in_degree[child] == 0 {
                ready.push_back(child);
            }
        }
    }

    let mut cyclic = BTreeSet::new();
    if ordered.len() < nodes.len() {
        let visited: BTreeSet<usize> = ordered.iter().copied().collect();
        for idx in 0..nodes.len() {
            if !visited.contains(&idx) {
                cyclic.insert(idx);
                ordered.push(idx);
            }
        }
    }

    debug_assert_eq!(ordered.len(), nodes.len());
    (ordered, cyclic)
}

/// Propagate content-addressed early-cutoff decisions across a topological build DAG.
///
/// Downstream nodes whose upstream dependencies ALL resolved to `CutoffHit` (and that have
/// a prior realization recorded in `realizations`) are classified as
/// [`DagNodeAction::SkipEarlyCutoff`]. Any node with a genuinely changed dependency,
/// quorum rejection, missing prior realization, or cyclic/unknown dependency fails closed
/// to [`DagNodeAction::Rebuild`].
#[must_use]
pub fn plan_dag_early_cutoff(
    nodes: &[DagBuildNode],
    changed_outputs: &BTreeMap<String, UpstreamChangeStatus>,
    realizations: &CaRealizationStore,
) -> DagEarlyCutoffPlan {
    plan_dag_early_cutoff_with_policy(nodes, changed_outputs, realizations, None)
}

/// Policy-enforcing variant of [`plan_dag_early_cutoff`]. When `policy` is `Some`,
/// every downstream node's prior realization must also pass [`verify_quorum_attestations`]
/// fail-closed before it may be skipped.
#[must_use]
pub fn plan_dag_early_cutoff_with_policy(
    nodes: &[DagBuildNode],
    changed_outputs: &BTreeMap<String, UpstreamChangeStatus>,
    realizations: &CaRealizationStore,
    policy: Option<&QuorumPolicy>,
) -> DagEarlyCutoffPlan {
    assert!(
        nodes.len() <= MAX_DAG_EARLY_CUTOFF_NODES,
        "DAG node count {} exceeds maximum {}",
        nodes.len(),
        MAX_DAG_EARLY_CUTOFF_NODES
    );

    let (ordered_indices, cyclic_indices) = topological_order_indices(nodes);
    let mut propagated: BTreeMap<String, PropagatedStatus> = BTreeMap::new();
    let mut node_actions: BTreeMap<String, DagNodeAction> = BTreeMap::new();
    let mut skipped_nodes: Vec<String> = Vec::new();
    let mut rebuild_nodes: Vec<String> = Vec::new();

    for idx in ordered_indices {
        let node = &nodes[idx];
        let (action, status) = if cyclic_indices.contains(&idx) {
            (
                DagNodeAction::Rebuild {
                    reason: "dependency cycle detected; fail-closed rebuild required".to_string(),
                },
                PropagatedStatus::Changed,
            )
        } else if let Some(explicit) = changed_outputs.get(&node.node_id) {
            match explicit {
                UpstreamChangeStatus::CutoffHit(EarlyCutoffDecision::CutoffHit {
                    reused_output_ca_blake3,
                    matched_via,
                }) => (
                    DagNodeAction::SkipEarlyCutoff {
                        reused_output_ca_blake3: Some(reused_output_ca_blake3.clone()),
                        reason: format!("node hit early cutoff ({matched_via:?})"),
                    },
                    PropagatedStatus::Cutoff,
                ),
                UpstreamChangeStatus::CutoffHit(EarlyCutoffDecision::RebuildRequired { reason }) => {
                    (DagNodeAction::Rebuild { reason: reason.clone() }, PropagatedStatus::Changed)
                }
                UpstreamChangeStatus::CutoffHit(EarlyCutoffDecision::QuorumRejected {
                    verified_signers,
                    required_signers,
                })
                | UpstreamChangeStatus::QuorumRejected {
                    verified_signers,
                    required_signers,
                } => (
                    DagNodeAction::Rebuild {
                        reason: format!("quorum rejected ({verified_signers}/{required_signers} verified signers)"),
                    },
                    PropagatedStatus::Changed,
                ),
                UpstreamChangeStatus::Changed { new_output_ca_blake3 } => (
                    DagNodeAction::Rebuild {
                        reason: format!("upstream output changed to {new_output_ca_blake3}"),
                    },
                    PropagatedStatus::Changed,
                ),
            }
        } else {
            evaluate_downstream_dag_node(node, &propagated, realizations, policy)
        };

        if action.is_skipped() {
            skipped_nodes.push(node.node_id.clone());
        } else {
            rebuild_nodes.push(node.node_id.clone());
        }
        propagated.insert(node.node_id.clone(), status);
        node_actions.insert(node.node_id.clone(), action);
    }

    debug_assert_eq!(skipped_nodes.len().saturating_add(rebuild_nodes.len()), nodes.len());
    DagEarlyCutoffPlan {
        node_actions,
        skipped_nodes,
        rebuild_nodes,
    }
}

fn evaluate_downstream_dag_node(
    node: &DagBuildNode,
    propagated: &BTreeMap<String, PropagatedStatus>,
    realizations: &CaRealizationStore,
    policy: Option<&QuorumPolicy>,
) -> (DagNodeAction, PropagatedStatus) {
    for dep_id in &node.dependencies {
        match propagated.get(dep_id) {
            Some(PropagatedStatus::Cutoff) => {}
            Some(PropagatedStatus::Changed) => {
                return (
                    DagNodeAction::Rebuild {
                        reason: format!("upstream dependency '{dep_id}' changed"),
                    },
                    PropagatedStatus::Changed,
                );
            }
            None => {
                return (
                    DagNodeAction::Rebuild {
                        reason: format!("upstream dependency '{dep_id}' is unresolved"),
                    },
                    PropagatedStatus::Changed,
                );
            }
        }
    }

    let key = CaRealizationKey {
        input_drv_blake3: node.input_drv_blake3.clone(),
        output_name: node.output_name.clone(),
    };
    let Some(prior) = realizations.get(&key) else {
        return (
            DagNodeAction::Rebuild {
                reason: "no prior CA realization recorded for downstream node".to_string(),
            },
            PropagatedStatus::Changed,
        );
    };

    if let Some(quorum_policy) = policy
        && let Err(err) = verify_quorum_attestations(prior, quorum_policy)
    {
        return (
            DagNodeAction::Rebuild {
                reason: format!("prior CA realization failed quorum verification: {err}"),
            },
            PropagatedStatus::Changed,
        );
    }

    (
        DagNodeAction::SkipEarlyCutoff {
            reused_output_ca_blake3: Some(prior.output_ca_blake3.clone()),
            reason: "all upstream dependencies hit early cutoff".to_string(),
        },
        PropagatedStatus::Cutoff,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signing_key_from_seed(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn digest_hex(label: &str) -> String {
        blake3::hash(label.as_bytes()).to_hex().to_string()
    }

    fn policy_2_of_3() -> (QuorumPolicy, SigningKey, SigningKey, SigningKey) {
        let k1 = signing_key_from_seed(0x11);
        let k2 = signing_key_from_seed(0x22);
        let k3 = signing_key_from_seed(0x33);
        let trusted = BTreeSet::from([
            verifying_key_hex(&k1.verifying_key()),
            verifying_key_hex(&k2.verifying_key()),
            verifying_key_hex(&k3.verifying_key()),
        ]);
        (
            QuorumPolicy {
                min_distinct_signers: 2,
                trusted_verifying_keys_hex: trusted,
            },
            k1,
            k2,
            k3,
        )
    }

    fn make_diamond_dag() -> (Vec<DagBuildNode>, CaRealizationStore) {
        let nodes = vec![
            DagBuildNode {
                node_id: "A".to_string(),
                input_drv_blake3: digest_hex("drv-A"),
                output_name: "out".to_string(),
                dependencies: vec![],
            },
            DagBuildNode {
                node_id: "B".to_string(),
                input_drv_blake3: digest_hex("drv-B"),
                output_name: "out".to_string(),
                dependencies: vec!["A".to_string()],
            },
            DagBuildNode {
                node_id: "C".to_string(),
                input_drv_blake3: digest_hex("drv-C"),
                output_name: "out".to_string(),
                dependencies: vec!["A".to_string()],
            },
            DagBuildNode {
                node_id: "D".to_string(),
                input_drv_blake3: digest_hex("drv-D"),
                output_name: "out".to_string(),
                dependencies: vec!["B".to_string(), "C".to_string()],
            },
        ];

        let mut store = CaRealizationStore::new();
        for node in &nodes {
            store.insert(CaRealization {
                key: CaRealizationKey {
                    input_drv_blake3: node.input_drv_blake3.clone(),
                    output_name: node.output_name.clone(),
                },
                output_ca_blake3: digest_hex(&format!("out-{}", node.node_id)),
                abi_digest: Some(digest_hex(&format!("abi-{}", node.node_id))),
                attestations: vec![],
            });
        }
        (nodes, store)
    }

    #[test]
    fn diamond_dag_skips_b_c_d_on_exact_output_cutoff_hit() {
        let (nodes, store) = make_diamond_dag();
        let prev_a = store
            .get(&CaRealizationKey {
                input_drv_blake3: digest_hex("drv-A"),
                output_name: "out".to_string(),
            })
            .unwrap();
        let decision_a = evaluate_early_cutoff(Some(prev_a), &digest_hex("out-A"), Some(&digest_hex("abi-A")), None);
        assert_eq!(decision_a, EarlyCutoffDecision::CutoffHit {
            reused_output_ca_blake3: digest_hex("out-A"),
            matched_via: CutoffMatchKind::ExactOutput,
        });

        let changed = BTreeMap::from([("A".to_string(), UpstreamChangeStatus::CutoffHit(decision_a))]);
        let plan = plan_dag_early_cutoff(&nodes, &changed, &store);

        assert!(plan.rebuild_nodes.is_empty(), "expected 0 downstream rebuilds, got {:?}", plan.rebuild_nodes);
        assert_eq!(plan.skipped_nodes, vec!["A", "B", "C", "D"]);
        assert!(plan.node_actions["B"].is_skipped());
        assert!(plan.node_actions["C"].is_skipped());
        assert!(plan.node_actions["D"].is_skipped());
    }

    #[test]
    fn diamond_dag_skips_b_c_d_on_abi_surface_cutoff_hit() {
        let (nodes, store) = make_diamond_dag();
        let prev_a = store
            .get(&CaRealizationKey {
                input_drv_blake3: digest_hex("drv-A"),
                output_name: "out".to_string(),
            })
            .unwrap();
        // Output bytes changed, but public ABI digest stayed identical.
        let decision_a = evaluate_early_cutoff(
            Some(prev_a),
            &digest_hex("out-A-refactored-internal"),
            Some(&digest_hex("abi-A")),
            None,
        );
        assert_eq!(decision_a, EarlyCutoffDecision::CutoffHit {
            reused_output_ca_blake3: digest_hex("out-A"),
            matched_via: CutoffMatchKind::AbiSurface,
        });

        let changed = BTreeMap::from([("A".to_string(), UpstreamChangeStatus::CutoffHit(decision_a))]);
        let plan = plan_dag_early_cutoff(&nodes, &changed, &store);

        assert!(plan.rebuild_nodes.is_empty());
        assert_eq!(plan.skipped_nodes, vec!["A", "B", "C", "D"]);
    }

    #[test]
    fn diamond_dag_rebuilds_b_c_d_when_output_and_abi_both_change() {
        let (nodes, store) = make_diamond_dag();
        let prev_a = store
            .get(&CaRealizationKey {
                input_drv_blake3: digest_hex("drv-A"),
                output_name: "out".to_string(),
            })
            .unwrap();
        let new_out_a = digest_hex("out-A-breaking-v2");
        let decision_a = evaluate_early_cutoff(Some(prev_a), &new_out_a, Some(&digest_hex("abi-A-breaking-v2")), None);
        assert!(matches!(decision_a, EarlyCutoffDecision::RebuildRequired { .. }));

        let changed = BTreeMap::from([("A".to_string(), UpstreamChangeStatus::Changed {
            new_output_ca_blake3: new_out_a,
        })]);
        let plan = plan_dag_early_cutoff(&nodes, &changed, &store);

        assert!(plan.skipped_nodes.is_empty());
        assert_eq!(plan.rebuild_nodes, vec!["A", "B", "C", "D"]);
    }

    #[test]
    fn empty_abi_digest_never_satisfies_early_cutoff() {
        let prev = CaRealization {
            key: CaRealizationKey {
                input_drv_blake3: digest_hex("drv-empty-abi"),
                output_name: "out".to_string(),
            },
            output_ca_blake3: digest_hex("out-v1"),
            abi_digest: Some(String::new()),
            attestations: vec![],
        };
        let decision = evaluate_early_cutoff(Some(&prev), &digest_hex("out-v2"), Some(""), None);
        assert!(matches!(decision, EarlyCutoffDecision::RebuildRequired { .. }));
    }

    #[test]
    fn partial_diamond_skips_unchanged_branch_and_rebuilds_changed_branch_and_join() {
        let nodes = vec![
            DagBuildNode {
                node_id: "A1".to_string(),
                input_drv_blake3: digest_hex("drv-A1"),
                output_name: "out".to_string(),
                dependencies: vec![],
            },
            DagBuildNode {
                node_id: "A2".to_string(),
                input_drv_blake3: digest_hex("drv-A2"),
                output_name: "out".to_string(),
                dependencies: vec![],
            },
            DagBuildNode {
                node_id: "B".to_string(),
                input_drv_blake3: digest_hex("drv-B"),
                output_name: "out".to_string(),
                dependencies: vec!["A1".to_string()],
            },
            DagBuildNode {
                node_id: "C".to_string(),
                input_drv_blake3: digest_hex("drv-C"),
                output_name: "out".to_string(),
                dependencies: vec!["A2".to_string()],
            },
            DagBuildNode {
                node_id: "D".to_string(),
                input_drv_blake3: digest_hex("drv-D"),
                output_name: "out".to_string(),
                dependencies: vec!["B".to_string(), "C".to_string()],
            },
        ];
        let mut store = CaRealizationStore::new();
        for node in &nodes {
            store.insert(CaRealization {
                key: CaRealizationKey {
                    input_drv_blake3: node.input_drv_blake3.clone(),
                    output_name: "out".to_string(),
                },
                output_ca_blake3: digest_hex(&format!("out-{}", node.node_id)),
                abi_digest: None,
                attestations: vec![],
            });
        }

        let changed = BTreeMap::from([
            (
                "A1".to_string(),
                UpstreamChangeStatus::CutoffHit(EarlyCutoffDecision::CutoffHit {
                    reused_output_ca_blake3: digest_hex("out-A1"),
                    matched_via: CutoffMatchKind::ExactOutput,
                }),
            ),
            ("A2".to_string(), UpstreamChangeStatus::Changed {
                new_output_ca_blake3: digest_hex("out-A2-new"),
            }),
        ]);
        let plan = plan_dag_early_cutoff(&nodes, &changed, &store);

        assert_eq!(plan.skipped_nodes, vec!["A1", "B"]);
        assert_eq!(plan.rebuild_nodes, vec!["A2", "C", "D"]);
    }

    #[test]
    fn quorum_2_of_3_rejects_rogue_duplicate_and_tampered_and_accepts_two_distinct_trusted() {
        let (policy, k1, k2, _k3) = policy_2_of_3();
        let rogue_key = signing_key_from_seed(0x99);
        let key = CaRealizationKey {
            input_drv_blake3: digest_hex("drv-quorum"),
            output_name: "out".to_string(),
        };
        let output_ca = digest_hex("out-quorum");
        let abi = Some(digest_hex("abi-quorum"));

        let att_k1 = sign_realization_attestation("builder-1", &k1, &key, &output_ca, abi.as_deref());
        let att_k2 = sign_realization_attestation("builder-2", &k2, &key, &output_ca, abi.as_deref());
        let att_rogue = sign_realization_attestation("builder-rogue", &rogue_key, &key, &output_ca, abi.as_deref());

        // 1. Rogue signer rejected fail-closed even alongside a trusted signer.
        let with_rogue = CaRealization {
            key: key.clone(),
            output_ca_blake3: output_ca.clone(),
            abi_digest: abi.clone(),
            attestations: vec![att_k1.clone(), att_rogue],
        };
        assert!(matches!(verify_quorum_attestations(&with_rogue, &policy), Err(QuorumError::UntrustedSigner { .. })));
        assert_eq!(
            evaluate_early_cutoff(Some(&with_rogue), &output_ca, abi.as_deref(), Some(&policy)),
            EarlyCutoffDecision::QuorumRejected {
                verified_signers: 0,
                required_signers: 2,
            }
        );

        // 2. Same trusted signer signing twice (even with uppercase hex & different signer_id) is
        //    deduplicated -> rejected!
        let mut att_k1_dup = sign_realization_attestation("builder-1-spoof", &k1, &key, &output_ca, abi.as_deref());
        att_k1_dup.verifying_key_hex = att_k1_dup.verifying_key_hex.to_uppercase();
        let with_dup = CaRealization {
            key: key.clone(),
            output_ca_blake3: output_ca.clone(),
            abi_digest: abi.clone(),
            attestations: vec![att_k1.clone(), att_k1_dup],
        };
        assert_eq!(
            verify_quorum_attestations(&with_dup, &policy),
            Err(QuorumError::InsufficientQuorum {
                verified_signers: 1,
                required_signers: 2,
            })
        );
        assert_eq!(
            evaluate_early_cutoff(Some(&with_dup), &output_ca, abi.as_deref(), Some(&policy)),
            EarlyCutoffDecision::QuorumRejected {
                verified_signers: 1,
                required_signers: 2,
            }
        );

        // 3. Two distinct trusted signers PASS.
        let valid = CaRealization {
            key: key.clone(),
            output_ca_blake3: output_ca.clone(),
            abi_digest: abi.clone(),
            attestations: vec![att_k1.clone(), att_k2.clone()],
        };
        assert_eq!(verify_quorum_attestations(&valid, &policy), Ok(2));
        assert_eq!(
            evaluate_early_cutoff(Some(&valid), &output_ca, abi.as_deref(), Some(&policy)),
            EarlyCutoffDecision::CutoffHit {
                reused_output_ca_blake3: output_ca.clone(),
                matched_via: CutoffMatchKind::ExactOutput,
            }
        );

        // 4. Tampered output_ca_blake3 invalidates Ed25519 signatures fail-closed.
        let tampered = CaRealization {
            key,
            output_ca_blake3: digest_hex("out-tampered-evil"),
            abi_digest: abi.clone(),
            attestations: vec![att_k1, att_k2],
        };
        assert!(matches!(verify_quorum_attestations(&tampered, &policy), Err(QuorumError::InvalidSignature { .. })));
        assert_eq!(
            evaluate_early_cutoff(Some(&tampered), &digest_hex("out-tampered-evil"), abi.as_deref(), Some(&policy),),
            EarlyCutoffDecision::QuorumRejected {
                verified_signers: 0,
                required_signers: 2,
            }
        );
    }

    #[test]
    fn quorum_policy_enforces_min_distinct_signers_at_least_one() {
        let (mut policy, k1, _k2, _k3) = policy_2_of_3();
        policy.min_distinct_signers = 0;
        let key = CaRealizationKey {
            input_drv_blake3: digest_hex("drv-zero"),
            output_name: "out".to_string(),
        };
        let output_ca = digest_hex("out-zero");
        let realization = CaRealization {
            key: key.clone(),
            output_ca_blake3: output_ca.clone(),
            abi_digest: None,
            attestations: vec![sign_realization_attestation("b1", &k1, &key, &output_ca, None)],
        };
        assert!(matches!(verify_quorum_attestations(&realization, &policy), Err(QuorumError::InvalidPolicy { .. })));
    }

    #[test]
    fn store_atomic_persistence_round_trip_and_schema_rejection() {
        let tmp = tempfile::tempdir().unwrap();
        let store_path = tmp.path().join("nested").join("ca-realizations.json");
        let (_policy, k1, k2, _k3) = policy_2_of_3();

        let mut store = CaRealizationStore::new();
        let key = CaRealizationKey {
            input_drv_blake3: digest_hex("drv-persist"),
            output_name: "out".to_string(),
        };
        let output_ca = digest_hex("out-persist");
        let abi = Some(digest_hex("abi-persist"));
        let att1 = sign_realization_attestation("builder-1", &k1, &key, &output_ca, abi.as_deref());
        let att2 = sign_realization_attestation("builder-2", &k2, &key, &output_ca, abi.as_deref());

        store.upsert_with_attestation(key.clone(), output_ca.clone(), abi.clone(), att1);
        store.upsert_with_attestation(key.clone(), output_ca.clone(), abi.clone(), att2);
        let fp = store.record_downstream_dep_ca_fingerprint(
            "node-D",
            &BTreeMap::from([
                ("node-B".to_string(), digest_hex("out-B")),
                ("node-C".to_string(), digest_hex("out-C")),
            ]),
        );

        store.save_to_path_atomic(&store_path).unwrap();
        let loaded = CaRealizationStore::load_from_path(&store_path).unwrap();
        assert_eq!(loaded, store);
        assert_eq!(loaded.downstream_dep_ca_fingerprint("node-D"), Some(fp.as_str()));
        assert_eq!(loaded.get(&key).unwrap().attestations.len(), 2);

        // Wrong schema version fails closed.
        let bad_schema_path = tmp.path().join("bad-schema.json");
        std::fs::write(
            &bad_schema_path,
            r#"{"schema":"mantle.ca-realization.v999","realizations":[],"downstream_dep_ca_fingerprints":{}}"#,
        )
        .unwrap();
        assert!(matches!(
            CaRealizationStore::load_from_path(&bad_schema_path),
            Err(CaStoreError::UnsupportedSchema { .. })
        ));
    }
}
