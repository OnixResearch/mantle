//! Portable filesystem shell for Multi-Builder Ed25519 Quorum Attestation
//! persistence and automatic quorum promotion receipts.
//!
//! Performs strictly bounded, non-symlink, atomic portable I/O (zero Unix-only
//! APIs) via `tempfile::Builder` + `sync_all` + `persist`, delegating all
//! cryptographic signature verification, policy enforcement, reproducibility
//! divergence detection, and canonical receipt digesting to the pure
//! `#![no_std]` core in [`crunch_rust_cache_core::quorum`].

use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

pub use crunch_rust_cache_core::quorum::BuilderAttestationPayload;
pub use crunch_rust_cache_core::quorum::ED25519_PUBLIC_KEY_BYTES;
pub use crunch_rust_cache_core::quorum::ED25519_PUBLIC_KEY_HEX_CHARS;
pub use crunch_rust_cache_core::quorum::ED25519_SIGNATURE_BYTES;
pub use crunch_rust_cache_core::quorum::ED25519_SIGNATURE_HEX_CHARS;
pub use crunch_rust_cache_core::quorum::MAX_ATTESTATIONS_PER_EVALUATION;
pub use crunch_rust_cache_core::quorum::MAX_QUORUM_BUILDERS;
pub use crunch_rust_cache_core::quorum::MAX_QUORUM_IDENTIFIER_BYTES;
pub use crunch_rust_cache_core::quorum::MIN_QUORUM_BUILDERS;
pub use crunch_rust_cache_core::quorum::QuorumError;
pub use crunch_rust_cache_core::quorum::QuorumEvaluationOutcome;
pub use crunch_rust_cache_core::quorum::QuorumPromotionPolicy;
pub use crunch_rust_cache_core::quorum::QuorumPromotionReceipt;
pub use crunch_rust_cache_core::quorum::RUST_BUILDER_ATTESTATION_SCHEMA;
pub use crunch_rust_cache_core::quorum::RUST_QUORUM_RECEIPT_SCHEMA;
pub use crunch_rust_cache_core::quorum::SignedBuilderAttestation;
pub use crunch_rust_cache_core::quorum::TrustedBuilderKey;
pub use crunch_rust_cache_core::quorum::VerifiedBuilderAttestation;
pub use crunch_rust_cache_core::quorum::compute_quorum_receipt_digest;
pub use crunch_rust_cache_core::quorum::evaluate_quorum_promotion;
pub use crunch_rust_cache_core::quorum::sign_builder_attestation;
pub use crunch_rust_cache_core::quorum::validate_attestation_payload;
pub use crunch_rust_cache_core::quorum::validate_blake3_hex;
pub use crunch_rust_cache_core::quorum::validate_builder_id;
pub use crunch_rust_cache_core::quorum::validate_quorum_policy;
pub use crunch_rust_cache_core::quorum::validate_quorum_receipt;
pub use crunch_rust_cache_core::quorum::validate_signed_builder_attestation_format;
pub use crunch_rust_cache_core::quorum::verify_builder_attestation;
pub use crunch_rust_cache_core::quorum::verify_quorum_promotion_receipt;
use serde::Deserialize;
use serde::Serialize;
use snix_castore::blobservice::MemoryBlobService;
use snix_castore::directoryservice::RedbDirectoryService;
use snix_castore::directoryservice::RedbDirectoryServiceConfig;
use tempfile::Builder;

use super::Error;
use super::INDEX_DIRECTORY;
use super::RESULT_DIRECTORY;
use super::RUST_CACHE_STATE_DIRECTORY;
use super::RustCache;
use super::STAGING_DIRECTORY;

/// Strict upper bound on serialized quorum attestation or promotion receipt
/// JSON files (64 KiB).
pub const MAX_QUORUM_JSON_BYTES: u64 = 65_536;

/// Subdirectory under the cache root storing signed per-builder attestations.
pub const QUORUM_ATTESTATIONS_DIRECTORY: &str = "quorum-attestations";

/// Subdirectory under the cache root storing promoted quorum receipts.
pub const QUORUM_RECEIPTS_DIRECTORY: &str = "quorum-receipts";

/// Deterministic fail-closed outcome of checking whether an action digest has
/// satisfied multi-builder quorum promotion requirements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuorumPromotionGateDecision {
    pub promoted: bool,
    pub action_digest_blake3: String,
    pub required_builders: usize,
    pub verified_builders: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tree_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_cutoff_digest_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<QuorumPromotionReceipt>,
}

/// Generate a fresh Ed25519 signing key using the portable OS-backed CSPRNG
/// provided by `rustls`'s `ring` crypto provider.
pub fn generate_ed25519_signing_key() -> Result<ed25519_dalek::SigningKey, Error> {
    let mut seed = [0_u8; ED25519_PUBLIC_KEY_BYTES];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut seed)
        .map_err(|_| Error::State("quorum-ed25519-csprng-failed".to_string()))?;
    if seed.iter().all(|&byte| byte == 0) {
        return Err(Error::State("quorum-ed25519-csprng-all-zero".to_string()));
    }
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    assert_eq!(signing_key.to_bytes().len(), ED25519_PUBLIC_KEY_BYTES);
    Ok(signing_key)
}

/// Read and strictly validate a [`QuorumPromotionPolicy`] JSON file under
/// [`MAX_QUORUM_JSON_BYTES`], failing closed on symlinks, non-regular files,
/// oversize payloads, malformed JSON, unknown fields, or invalid policy rules.
pub fn read_quorum_policy_bounded(path: &Path) -> Result<QuorumPromotionPolicy, Error> {
    let bytes = read_bounded_regular_file(path, "quorum-policy")?;
    let policy: QuorumPromotionPolicy =
        serde_json::from_slice(&bytes).map_err(|error| Error::Json(format!("quorum-policy-decode:{error}")))?;
    validate_quorum_policy(&policy).map_err(quorum_err)?;
    Ok(policy)
}

/// Atomically persist a structurally validated [`SignedBuilderAttestation`]
/// JSON file via `tempfile::Builder` + `sync_all` + `persist`.
pub fn write_builder_attestation_atomic(path: &Path, attestation: &SignedBuilderAttestation) -> Result<(), Error> {
    validate_signed_builder_attestation_format(attestation).map_err(quorum_err)?;
    write_atomic_json_bounded(path, "quorum-attestation-", attestation)
}

/// Read and strictly validate a persisted [`SignedBuilderAttestation`] JSON
/// file under [`MAX_QUORUM_JSON_BYTES`], failing closed on symlinks, non-regular
/// files, oversize payloads, malformed JSON, or unknown fields.
pub fn read_builder_attestation_bounded(path: &Path) -> Result<SignedBuilderAttestation, Error> {
    let bytes = read_bounded_regular_file(path, "quorum-attestation")?;
    let attestation: SignedBuilderAttestation =
        serde_json::from_slice(&bytes).map_err(|error| Error::Json(format!("quorum-attestation-decode:{error}")))?;
    validate_signed_builder_attestation_format(&attestation).map_err(quorum_err)?;
    Ok(attestation)
}

/// Atomically persist a self-verifying [`QuorumPromotionReceipt`] JSON file via
/// `tempfile::Builder` + `sync_all` + `persist`.
pub fn write_quorum_receipt_atomic(path: &Path, receipt: &QuorumPromotionReceipt) -> Result<(), Error> {
    validate_quorum_receipt(receipt).map_err(quorum_err)?;
    write_atomic_json_bounded(path, "quorum-receipt-", receipt)
}

/// Read and strictly verify a persisted [`QuorumPromotionReceipt`] JSON file
/// under [`MAX_QUORUM_JSON_BYTES`], failing closed on symlinks, non-regular
/// files, oversize payloads, malformed JSON, unknown fields, or tampered
/// `receipt_digest_blake3`.
pub fn read_quorum_receipt_bounded(path: &Path) -> Result<QuorumPromotionReceipt, Error> {
    let bytes = read_bounded_regular_file(path, "quorum-receipt")?;
    let receipt: QuorumPromotionReceipt =
        serde_json::from_slice(&bytes).map_err(|error| Error::Json(format!("quorum-receipt-decode:{error}")))?;
    validate_quorum_receipt(&receipt).map_err(quorum_err)?;
    Ok(receipt)
}

/// Read and strictly verify an optional persisted [`QuorumPromotionReceipt`],
/// returning `Ok(None)` only when the file does not exist.
pub fn read_quorum_receipt_optional(path: &Path) -> Result<Option<QuorumPromotionReceipt>, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => read_quorum_receipt_bounded(path).map(Some),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-quorum-receipt:{}", path.display()),
            source,
        }),
    }
}

impl RustCache {
    /// Open a lightweight, lock-free [`RustCache`] view over `state_dir` for
    /// multi-builder quorum attestation persistence, verification, and
    /// promotion-gate evaluation without opening or locking an underlying
    /// castore database.
    pub fn open_quorum_state(state_dir: PathBuf) -> Result<Self, Error> {
        if state_dir.as_os_str().is_empty() {
            return Err(Error::State("state-directory-empty".to_string()));
        }
        let _ = check_optional_non_symlink_directory(&state_dir, "quorum-state-dir")?;
        let cache_dir = state_dir.join(RUST_CACHE_STATE_DIRECTORY);
        let _ = check_optional_non_symlink_directory(&cache_dir, "quorum-cache-dir")?;
        let indexes_dir = cache_dir.join(INDEX_DIRECTORY);
        let results_dir = cache_dir.join(RESULT_DIRECTORY);
        let staging_dir = cache_dir.join(STAGING_DIRECTORY);
        let directory_service =
            RedbDirectoryService::new_temporary("quorum-state".to_string(), RedbDirectoryServiceConfig {
                path: None,
                read_only: false,
                cache_size: None,
            })
            .map_err(|error| Error::Castore(format!("open-quorum-directory-service:{error}")))?;
        assert!(cache_dir.starts_with(&state_dir));
        Ok(Self {
            state_dir,
            cache_dir,
            indexes_dir,
            results_dir,
            staging_dir,
            blob_service: Arc::new(MemoryBlobService::default()),
            directory_service: Arc::new(directory_service),
            durable_store: None,
        })
    }

    /// Evaluate the fail-closed multi-builder quorum promotion gate for
    /// `action_digest` under `policy`.
    ///
    /// - Returns `Ok(QuorumPromotionGateDecision { promoted: false, .. })` when zero or fewer than
    ///   `policy.min_distinct_builders` distinct trusted builders have attested (and verifies no
    ///   orphaned/forged receipt exists).
    /// - Returns `Ok(QuorumPromotionGateDecision { promoted: true, receipt: Some(..), .. })` only
    ///   when `>= policy.min_distinct_builders` distinct trusted builders agree bit-for-bit AND the
    ///   persisted [`QuorumPromotionReceipt`] passes full cryptographic re-verification against
    ///   `policy` and all backing attestations.
    /// - Fails closed (`Err`) on `ReproducibilityDivergence`, untrusted builder, forged signature,
    ///   tampered/orphaned/missing receipt, or symlinked state.
    pub fn check_quorum_promotion_gate(
        &self,
        action_digest: &str,
        policy: &QuorumPromotionPolicy,
    ) -> Result<QuorumPromotionGateDecision, Error> {
        validate_quorum_policy(policy).map_err(quorum_err)?;
        validate_blake3_hex(action_digest, "action_digest").map_err(quorum_err)?;

        let attestations = self.list_builder_attestations(action_digest)?;
        if attestations.is_empty() {
            if self.lookup_quorum_receipt(action_digest)?.is_some() {
                return Err(Error::State("quorum-receipt-without-attestations".to_string()));
            }
            return Ok(QuorumPromotionGateDecision {
                promoted: false,
                action_digest_blake3: action_digest.to_string(),
                required_builders: policy.min_distinct_builders,
                verified_builders: Vec::new(),
                output_tree_blake3: None,
                abi_cutoff_digest_blake3: None,
                receipt: None,
            });
        }

        match evaluate_quorum_promotion(policy, action_digest, &attestations).map_err(quorum_err)? {
            QuorumEvaluationOutcome::PendingQuorum {
                action_digest_blake3,
                output_tree_blake3,
                abi_cutoff_digest_blake3,
                verified_builders,
                required_builders,
            } => {
                if self.lookup_quorum_receipt(action_digest)?.is_some() {
                    return Err(Error::State("quorum-receipt-present-below-quorum".to_string()));
                }
                assert!(verified_builders.len() < required_builders);
                Ok(QuorumPromotionGateDecision {
                    promoted: false,
                    action_digest_blake3,
                    required_builders,
                    verified_builders,
                    output_tree_blake3: Some(output_tree_blake3),
                    abi_cutoff_digest_blake3,
                    receipt: None,
                })
            }
            QuorumEvaluationOutcome::Promoted(_) => {
                let Some(receipt) = self.lookup_verified_quorum_receipt(action_digest, policy)? else {
                    return Err(Error::State("quorum-promotion-receipt-missing".to_string()));
                };
                assert!(receipt.attesting_builders.len() >= policy.min_distinct_builders);
                Ok(QuorumPromotionGateDecision {
                    promoted: true,
                    action_digest_blake3: receipt.action_digest_blake3.clone(),
                    required_builders: receipt.required_builders,
                    verified_builders: receipt.attesting_builders.clone(),
                    output_tree_blake3: Some(receipt.output_tree_blake3.clone()),
                    abi_cutoff_digest_blake3: receipt.abi_cutoff_digest_blake3.clone(),
                    receipt: Some(receipt),
                })
            }
        }
    }

    /// Require a cryptographically verified promoted [`QuorumPromotionReceipt`]
    /// for `action_digest` under `policy`, failing closed if the action is still
    /// pending quorum, missing a receipt, tampered, or divergent.
    pub fn require_quorum_promotion_receipt(
        &self,
        action_digest: &str,
        policy: &QuorumPromotionPolicy,
    ) -> Result<QuorumPromotionReceipt, Error> {
        let decision = self.check_quorum_promotion_gate(action_digest, policy)?;
        match (decision.promoted, decision.receipt) {
            (true, Some(receipt)) => Ok(receipt),
            _ => Err(quorum_err(QuorumError::QuorumNotMet {
                verified_count: decision.verified_builders.len(),
                required_builders: decision.required_builders,
            })),
        }
    }

    /// Verify `attestation` under `policy`, evaluate multi-builder quorum
    /// against all previously recorded attestations for the same
    /// `action_digest_blake3`, persist the verified attestation atomically at
    /// `<cache_root>/quorum-attestations/<action_digest>/<builder_id>.json`, and
    /// automatically persist `<cache_root>/quorum-receipts/<action_digest>.json`
    /// once quorum is reached.
    ///
    /// Fails closed (without writing any promoted receipt) on invalid policy,
    /// untrusted builder, forged signature, missing required ABI cutoff digest,
    /// or ANY reproducibility divergence across trusted builders.
    pub fn record_builder_attestation_and_evaluate(
        &self,
        policy: &QuorumPromotionPolicy,
        attestation: &SignedBuilderAttestation,
    ) -> Result<QuorumEvaluationOutcome, Error> {
        let verified = verify_builder_attestation(policy, attestation).map_err(quorum_err)?;
        let action_digest = &verified.payload.action_digest_blake3;
        let builder_id = &verified.payload.builder_id;

        let mut combined = self.list_builder_attestations(action_digest)?;
        combined.push(attestation.clone());

        let outcome = evaluate_quorum_promotion(policy, action_digest, &combined).map_err(quorum_err)?;

        ensure_non_symlink_directory(&self.state_dir, "quorum-state-dir")?;
        ensure_non_symlink_directory(&self.cache_dir, "quorum-cache-dir")?;
        let attestations_root = self.cache_dir.join(QUORUM_ATTESTATIONS_DIRECTORY);
        ensure_non_symlink_directory(&attestations_root, "quorum-attestations-root")?;
        let action_dir = self.quorum_attestations_dir(action_digest)?;
        ensure_non_symlink_directory(&action_dir, "quorum-attestations-action")?;

        let attestation_path = self.quorum_attestation_path(action_digest, builder_id)?;
        write_builder_attestation_atomic(&attestation_path, attestation)?;

        if let QuorumEvaluationOutcome::Promoted(ref receipt) = outcome {
            let receipts_root = self.cache_dir.join(QUORUM_RECEIPTS_DIRECTORY);
            ensure_non_symlink_directory(&receipts_root, "quorum-receipts-root")?;
            let receipt_path = self.quorum_receipt_path(action_digest)?;
            write_quorum_receipt_atomic(&receipt_path, receipt)?;
            assert!(receipt_path.is_file());
        }

        assert!(attestation_path.is_file());
        Ok(outcome)
    }

    /// Look up and self-verify a persisted [`QuorumPromotionReceipt`] for
    /// `action_digest`, failing closed on invalid action digest, symlinks,
    /// oversize/malformed JSON, unknown fields, path/action mismatch, or
    /// tampered `receipt_digest_blake3`.
    pub fn lookup_quorum_receipt(&self, action_digest: &str) -> Result<Option<QuorumPromotionReceipt>, Error> {
        let receipt_path = self.quorum_receipt_path(action_digest)?;
        if check_optional_non_symlink_directory(&self.state_dir, "quorum-state-dir")?.is_none() {
            return Ok(None);
        }
        if check_optional_non_symlink_directory(&self.cache_dir, "quorum-cache-dir")?.is_none() {
            return Ok(None);
        }
        let receipts_root = self.cache_dir.join(QUORUM_RECEIPTS_DIRECTORY);
        if check_optional_non_symlink_directory(&receipts_root, "quorum-receipts-root")?.is_none() {
            return Ok(None);
        }
        let Some(receipt) = read_quorum_receipt_optional(&receipt_path)? else {
            return Ok(None);
        };
        if receipt.action_digest_blake3 != action_digest {
            return Err(Error::State(format!(
                "quorum-receipt-action-digest-mismatch:expected={action_digest}:actual={}",
                receipt.action_digest_blake3
            )));
        }
        Ok(Some(receipt))
    }

    /// Look up a persisted [`QuorumPromotionReceipt`] for `action_digest` and
    /// cryptographically re-verify it against `policy` and all persisted
    /// signed builder attestations on disk.
    pub fn lookup_verified_quorum_receipt(
        &self,
        action_digest: &str,
        policy: &QuorumPromotionPolicy,
    ) -> Result<Option<QuorumPromotionReceipt>, Error> {
        validate_quorum_policy(policy).map_err(quorum_err)?;
        let Some(receipt) = self.lookup_quorum_receipt(action_digest)? else {
            return Ok(None);
        };
        let attestations = self.list_builder_attestations(action_digest)?;
        verify_quorum_promotion_receipt(policy, &receipt, &attestations).map_err(quorum_err)?;
        Ok(Some(receipt))
    }

    /// List and structurally validate all persisted [`SignedBuilderAttestation`]
    /// files recorded for `action_digest`, sorted deterministically by builder
    /// filename.
    pub fn list_builder_attestations(&self, action_digest: &str) -> Result<Vec<SignedBuilderAttestation>, Error> {
        let action_dir = self.quorum_attestations_dir(action_digest)?;
        if check_optional_non_symlink_directory(&self.state_dir, "quorum-state-dir")?.is_none() {
            return Ok(Vec::new());
        }
        if check_optional_non_symlink_directory(&self.cache_dir, "quorum-cache-dir")?.is_none() {
            return Ok(Vec::new());
        }
        let attestations_root = self.cache_dir.join(QUORUM_ATTESTATIONS_DIRECTORY);
        if check_optional_non_symlink_directory(&attestations_root, "quorum-attestations-root")?.is_none() {
            return Ok(Vec::new());
        }
        if check_optional_non_symlink_directory(&action_dir, "quorum-attestations-action")?.is_none() {
            return Ok(Vec::new());
        }

        let entries = fs::read_dir(&action_dir).map_err(|source| Error::Io {
            context: format!("read-quorum-attestations-dir:{}", action_dir.display()),
            source,
        })?;

        let mut paths = Vec::new();
        for entry in entries {
            if paths.len() >= MAX_ATTESTATIONS_PER_EVALUATION {
                return Err(Error::Bound(format!(
                    "quorum-attestations-entry-limit-exceeded:>{MAX_ATTESTATIONS_PER_EVALUATION}"
                )));
            }
            let entry = entry.map_err(|source| Error::Io {
                context: format!("read-quorum-attestations-entry:{}", action_dir.display()),
                source,
            })?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|source| Error::Io {
                context: format!("stat-quorum-attestation-entry:{}", path.display()),
                source,
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(Error::State(format!("quorum-attestation-entry-not-regular-file:{}", path.display())));
            }
            let file_name = entry
                .file_name()
                .into_string()
                .map_err(|_| Error::State(format!("quorum-attestation-filename-non-utf8:{}", path.display())))?;
            if !file_name.ends_with(".json") {
                return Err(Error::State(format!("quorum-attestation-unexpected-filename:{file_name}")));
            }
            paths.push((file_name, path));
        }

        paths.sort_by(|left, right| left.0.cmp(&right.0));

        let mut attestations = Vec::with_capacity(paths.len());
        for (file_name, path) in paths {
            let expected_builder_id = file_name
                .strip_suffix(".json")
                .ok_or_else(|| Error::State(format!("quorum-attestation-missing-json-suffix:{file_name}")))?;
            validate_builder_id(expected_builder_id, "attestation_filename").map_err(quorum_err)?;
            let attestation = read_builder_attestation_bounded(&path)?;
            if attestation.payload.action_digest_blake3 != action_digest {
                return Err(Error::State(format!(
                    "quorum-attestation-action-digest-mismatch:expected={action_digest}:actual={}",
                    attestation.payload.action_digest_blake3
                )));
            }
            if attestation.payload.builder_id != expected_builder_id {
                return Err(Error::State(format!(
                    "quorum-attestation-builder-id-filename-mismatch:expected={expected_builder_id}:actual={}",
                    attestation.payload.builder_id
                )));
            }
            attestations.push(attestation);
        }

        assert!(attestations.len() <= MAX_ATTESTATIONS_PER_EVALUATION);
        Ok(attestations)
    }

    fn quorum_attestations_dir(&self, action_digest: &str) -> Result<PathBuf, Error> {
        validate_blake3_hex(action_digest, "action_digest").map_err(quorum_err)?;
        let dir = self.cache_dir.join(QUORUM_ATTESTATIONS_DIRECTORY).join(action_digest);
        assert!(dir.starts_with(&self.cache_dir));
        Ok(dir)
    }

    fn quorum_attestation_path(&self, action_digest: &str, builder_id: &str) -> Result<PathBuf, Error> {
        validate_builder_id(builder_id, "builder_id").map_err(quorum_err)?;
        let dir = self.quorum_attestations_dir(action_digest)?;
        let path = dir.join(format!("{builder_id}.json"));
        assert!(path.starts_with(&self.cache_dir));
        Ok(path)
    }

    fn quorum_receipt_path(&self, action_digest: &str) -> Result<PathBuf, Error> {
        validate_blake3_hex(action_digest, "action_digest").map_err(quorum_err)?;
        let path = self.cache_dir.join(QUORUM_RECEIPTS_DIRECTORY).join(format!("{action_digest}.json"));
        assert!(path.starts_with(&self.cache_dir));
        Ok(path)
    }
}

fn ensure_non_symlink_directory(path: &Path, context: &str) -> Result<(), Error> {
    fs::create_dir_all(path).map_err(|source| Error::Io {
        context: format!("create-{context}:{}", path.display()),
        source,
    })?;
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-{context}:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::State(format!("{context}-not-directory:{}", path.display())));
    }
    Ok(())
}

fn check_optional_non_symlink_directory(path: &Path, context: &str) -> Result<Option<bool>, Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(Error::State(format!("{context}-not-directory:{}", path.display())));
            }
            Ok(Some(true))
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-{context}:{}", path.display()),
            source,
        }),
    }
}

fn read_bounded_regular_file(path: &Path, context: &str) -> Result<Vec<u8>, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-{context}:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::State(format!("{context}-not-regular-file:{}", path.display())));
    }
    if metadata.len() > MAX_QUORUM_JSON_BYTES {
        return Err(Error::Bound(format!("{context}-json-too-large:{}>{MAX_QUORUM_JSON_BYTES}", metadata.len())));
    }
    let file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-{context}:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_QUORUM_JSON_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io {
            context: format!("read-{context}:{}", path.display()),
            source,
        })?;
    if bytes.len() as u64 > MAX_QUORUM_JSON_BYTES {
        return Err(Error::Bound(format!("{context}-json-too-large:{}>{MAX_QUORUM_JSON_BYTES}", bytes.len())));
    }
    Ok(bytes)
}

fn write_atomic_json_bounded(path: &Path, prefix: &str, value: &impl Serialize) -> Result<(), Error> {
    let encoded = serde_json::to_vec(value).map_err(|error| Error::Json(format!("{prefix}encode:{error}")))?;
    if encoded.is_empty() || encoded.len() as u64 > MAX_QUORUM_JSON_BYTES {
        return Err(Error::Bound(format!("{prefix}json-size-invalid:{}>{MAX_QUORUM_JSON_BYTES}", encoded.len())));
    }
    let parent = path.parent().ok_or_else(|| Error::State(format!("{prefix}parent-missing")))?;
    ensure_non_symlink_directory(parent, "quorum-parent")?;

    if let Ok(existing) = fs::symlink_metadata(path)
        && (existing.file_type().is_symlink() || !existing.is_file())
    {
        return Err(Error::State(format!("{prefix}target-not-regular-file:{}", path.display())));
    }

    let mut temp = Builder::new().prefix(prefix).tempfile_in(parent).map_err(|source| Error::Io {
        context: format!("create-{prefix}temp:{}", parent.display()),
        source,
    })?;
    temp.as_file_mut().write_all(&encoded).map_err(|source| Error::Io {
        context: format!("write-{prefix}temp:{}", path.display()),
        source,
    })?;
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-{prefix}temp:{}", path.display()),
        source,
    })?;
    temp.persist(path).map_err(|error| Error::Io {
        context: format!("persist-{prefix}target:{}", path.display()),
        source: error.error,
    })?;
    assert!(path.is_file());
    Ok(())
}

fn quorum_err(error: QuorumError) -> Error {
    Error::Core(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crunch_rust_cache_core::BLAKE3_HEX_CHARS;
    use crunch_rust_cache_core::early_cutoff::RustAbiCutoffInput;
    use crunch_rust_cache_core::early_cutoff::compute_abi_cutoff_digest;
    use data_encoding::HEXLOWER;
    use pretty_assertions::assert_eq;
    use snix_castore::blobservice::MemoryBlobService;
    use snix_castore::directoryservice::RedbDirectoryService;
    use snix_castore::directoryservice::RedbDirectoryServiceConfig;

    use super::*;

    fn hash_hex(label: &[u8]) -> String {
        blake3::hash(label).to_hex().to_string()
    }

    fn signing_key(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; ED25519_PUBLIC_KEY_BYTES])
    }

    fn pubkey_hex(key: &ed25519_dalek::SigningKey) -> String {
        HEXLOWER.encode(key.verifying_key().as_bytes())
    }

    async fn test_cache(dir: &Path) -> RustCache {
        let state_dir = dir.join("state");
        let directories = RedbDirectoryService::new("quorum-test".to_string(), RedbDirectoryServiceConfig {
            path: None,
            read_only: false,
            cache_size: None,
        })
        .await
        .expect("memory directory service");
        RustCache::new(state_dir, Arc::new(MemoryBlobService::default()), Arc::new(directories)).expect("cache")
    }

    fn policy_two_builders(
        k1: &ed25519_dalek::SigningKey,
        k2: &ed25519_dalek::SigningKey,
        require_abi_cutoff_digest: bool,
    ) -> QuorumPromotionPolicy {
        QuorumPromotionPolicy {
            min_distinct_builders: 2,
            trusted_builders: vec![
                TrustedBuilderKey {
                    builder_id: "aspen1".to_string(),
                    key_id: "aspen1-k1".to_string(),
                    public_key_hex: pubkey_hex(k1),
                },
                TrustedBuilderKey {
                    builder_id: "aspen2".to_string(),
                    key_id: "aspen2-k1".to_string(),
                    public_key_hex: pubkey_hex(k2),
                },
            ],
            require_abi_cutoff_digest,
        }
    }

    fn make_attestation(
        action: &str,
        output: &str,
        abi: Option<&str>,
        builder_id: &str,
        key_id: &str,
        host_arch: &str,
        key: &ed25519_dalek::SigningKey,
    ) -> SignedBuilderAttestation {
        sign_builder_attestation(
            BuilderAttestationPayload {
                schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_string(),
                action_digest_blake3: action.to_string(),
                output_tree_blake3: output.to_string(),
                abi_cutoff_digest_blake3: abi.map(ToString::to_string),
                builder_id: builder_id.to_string(),
                host_arch: host_arch.to_string(),
                rustc_version_digest: hash_hex(b"rustc-1.96.0"),
            },
            key_id.to_string(),
            key,
        )
        .expect("sign attestation")
    }

    #[tokio::test]
    async fn pending_duplicate_and_two_builder_auto_promotion_round_trip() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let cache = test_cache(dir.path()).await;

        let k1 = signing_key(10);
        let k2 = signing_key(20);
        let policy = policy_two_builders(&k1, &k2, true);
        let action = hash_hex(b"action-promote");
        let output = hash_hex(b"output-tree-promote");
        let abi = compute_abi_cutoff_digest(&RustAbiCutoffInput {
            crate_name: "mantle_quorum_fixture".to_string(),
            crate_type: "rlib".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            rustc_version_digest: *blake3::hash(b"rustc-1.96.0").as_bytes(),
            rmeta_blake3: *blake3::hash(b"rmeta-quorum-v1").as_bytes(),
            proc_macro_dylib_blake3: None,
            exported_cfg_flags: BTreeMap::new(),
        })
        .expect("abi cutoff");

        assert_eq!(cache.lookup_quorum_receipt(&action).expect("empty lookup"), None);
        assert!(cache.list_builder_attestations(&action).expect("empty list").is_empty());
        assert!(cache.lookup_quorum_receipt("../escape").is_err());

        // 1st builder -> PendingQuorum (no receipt written).
        let att1 = make_attestation(&action, &output, Some(abi.as_hex()), "aspen1", "aspen1-k1", "x86_64-linux", &k1);
        let out1 = cache.record_builder_attestation_and_evaluate(&policy, &att1).expect("record att1");
        assert_eq!(out1, QuorumEvaluationOutcome::PendingQuorum {
            action_digest_blake3: action.clone(),
            output_tree_blake3: output.clone(),
            abi_cutoff_digest_blake3: Some(abi.as_hex().to_string()),
            verified_builders: vec!["aspen1".to_string()],
            required_builders: 2,
        });
        assert_eq!(cache.lookup_quorum_receipt(&action).expect("still pending"), None);
        assert_eq!(cache.list_builder_attestations(&action).expect("list 1").len(), 1);

        // Same builder submitting twice -> STILL PendingQuorum (never reaches 2!).
        let out_dup = cache.record_builder_attestation_and_evaluate(&policy, &att1).expect("record dup");
        assert_eq!(out_dup, out1);
        assert_eq!(cache.lookup_quorum_receipt(&action).expect("still pending after dup"), None);

        // 2nd distinct builder agreeing on output_tree_blake3 AND abi_cutoff_digest_blake3 -> Promoted!
        let att2 = make_attestation(&action, &output, Some(abi.as_hex()), "aspen2", "aspen2-k1", "aarch64-linux", &k2);
        let out2 = cache.record_builder_attestation_and_evaluate(&policy, &att2).expect("record att2");
        let QuorumEvaluationOutcome::Promoted(receipt) = out2 else {
            panic!("expected Promoted outcome");
        };
        assert_eq!(receipt.attesting_builders, vec!["aspen1".to_string(), "aspen2".to_string()]);
        assert_eq!(receipt.abi_cutoff_digest_blake3.as_deref(), Some(abi.as_hex()));

        // Reload and verify both lightweight lookup and full cryptographic re-verification!
        assert_eq!(cache.lookup_quorum_receipt(&action).expect("reload receipt"), Some(receipt.clone()));
        assert_eq!(cache.lookup_verified_quorum_receipt(&action, &policy).expect("verified reload"), Some(receipt));
        assert_eq!(cache.list_builder_attestations(&action).expect("list 2"), vec![att1, att2]);
    }

    #[tokio::test]
    async fn reproducibility_divergence_fails_closed_and_never_writes_receipt() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let cache = test_cache(dir.path()).await;

        let k1 = signing_key(31);
        let k2 = signing_key(32);
        let policy = policy_two_builders(&k1, &k2, true);
        let action_out = hash_hex(b"action-div-output");
        let action_abi = hash_hex(b"action-div-abi");
        let output_a = hash_hex(b"output-a");
        let output_b = hash_hex(b"output-b");
        let abi_a = hash_hex(b"abi-a");
        let abi_b = hash_hex(b"abi-b");

        // Case 1: output_tree_blake3 divergence.
        let att1 = make_attestation(&action_out, &output_a, Some(&abi_a), "aspen1", "aspen1-k1", "x86_64-linux", &k1);
        cache.record_builder_attestation_and_evaluate(&policy, &att1).expect("record att1");

        let att2_bad_output =
            make_attestation(&action_out, &output_b, Some(&abi_a), "aspen2", "aspen2-k1", "x86_64-linux", &k2);
        let err_out = cache
            .record_builder_attestation_and_evaluate(&policy, &att2_bad_output)
            .expect_err("output divergence must fail closed");
        assert!(err_out.to_string().contains("rust-quorum-reproducibility-divergence"));
        assert!(err_out.to_string().contains("abi_cutoff_diverged=false"));
        assert_eq!(cache.lookup_quorum_receipt(&action_out).expect("no receipt on output divergence"), None);

        // Case 2: abi_cutoff_digest_blake3 divergence (even with identical output_tree_blake3!).
        let att1_abi =
            make_attestation(&action_abi, &output_a, Some(&abi_a), "aspen1", "aspen1-k1", "x86_64-linux", &k1);
        cache.record_builder_attestation_and_evaluate(&policy, &att1_abi).expect("record att1_abi");

        let att2_bad_abi =
            make_attestation(&action_abi, &output_a, Some(&abi_b), "aspen2", "aspen2-k1", "x86_64-linux", &k2);
        let err_abi = cache
            .record_builder_attestation_and_evaluate(&policy, &att2_bad_abi)
            .expect_err("abi divergence must fail closed");
        assert!(err_abi.to_string().contains("rust-quorum-reproducibility-divergence"));
        assert!(err_abi.to_string().contains("abi_cutoff_diverged=true"));
        assert_eq!(cache.lookup_quorum_receipt(&action_abi).expect("no receipt on abi divergence"), None);
    }

    #[tokio::test]
    async fn forged_signature_untrusted_builder_and_tampered_persisted_files_fail_closed() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let cache = test_cache(dir.path()).await;

        let k1 = signing_key(41);
        let k2 = signing_key(42);
        let rogue = signing_key(99);
        let policy = policy_two_builders(&k1, &k2, true);
        let action = hash_hex(b"action-tamper");
        let output = hash_hex(b"output-tamper");
        let abi = hash_hex(b"abi-tamper");

        // Forged signature rejected before writing anything.
        let forged = make_attestation(&action, &output, Some(&abi), "aspen1", "aspen1-k1", "x86_64-linux", &rogue);
        let forged_err = cache
            .record_builder_attestation_and_evaluate(&policy, &forged)
            .expect_err("forged sig must fail closed");
        assert!(forged_err.to_string().contains("rust-quorum-invalid-ed25519-signature"));
        assert!(cache.list_builder_attestations(&action).expect("no forged written").is_empty());

        // Untrusted builder rejected.
        let untrusted = make_attestation(&action, &output, Some(&abi), "rogue1", "rogue1-k1", "x86_64-linux", &rogue);
        let untrusted_err = cache
            .record_builder_attestation_and_evaluate(&policy, &untrusted)
            .expect_err("untrusted builder must fail closed");
        assert!(untrusted_err.to_string().contains("rust-quorum-unknown-builder"));

        // Promote a valid receipt so we can test fail-closed reload tamper scenarios.
        let att1 = make_attestation(&action, &output, Some(&abi), "aspen1", "aspen1-k1", "x86_64-linux", &k1);
        let att2 = make_attestation(&action, &output, Some(&abi), "aspen2", "aspen2-k1", "aarch64-linux", &k2);
        cache.record_builder_attestation_and_evaluate(&policy, &att1).expect("att1");
        let QuorumEvaluationOutcome::Promoted(receipt) =
            cache.record_builder_attestation_and_evaluate(&policy, &att2).expect("att2")
        else {
            panic!("expected Promoted");
        };

        // 1. Tampered receipt_digest_blake3 on disk fails closed.
        let tampered_receipt_path = dir.path().join("tampered-receipt.json");
        let mut tampered = receipt.clone();
        tampered.receipt_digest_blake3 = "0".repeat(BLAKE3_HEX_CHARS);
        fs::write(&tampered_receipt_path, serde_json::to_vec(&tampered).expect("encode")).expect("write");
        let digest_err = read_quorum_receipt_bounded(&tampered_receipt_path).expect_err("tampered digest must fail");
        assert!(digest_err.to_string().contains("rust-quorum-receipt-digest-mismatch"));

        // 2. Malformed JSON fails closed.
        let malformed_path = dir.path().join("malformed.json");
        fs::write(&malformed_path, b"{not json").expect("write malformed");
        assert!(matches!(read_quorum_receipt_bounded(&malformed_path), Err(Error::Json(_))));

        // 3. Unknown JSON field fails closed (#[serde(deny_unknown_fields)]).
        let unknown_path = dir.path().join("unknown.json");
        let mut raw_val = serde_json::to_value(&receipt).expect("to_value");
        raw_val.as_object_mut().expect("object").insert("injected".to_string(), serde_json::json!(true));
        fs::write(&unknown_path, serde_json::to_vec(&raw_val).expect("encode")).expect("write");
        assert!(matches!(read_quorum_receipt_bounded(&unknown_path), Err(Error::Json(_))));

        // 4. Oversize JSON file (> MAX_QUORUM_JSON_BYTES) fails closed before parsing.
        let oversize_path = dir.path().join("oversize.json");
        let oversize_len = usize::try_from(MAX_QUORUM_JSON_BYTES + 32).expect("fits usize");
        fs::write(&oversize_path, vec![b' '; oversize_len]).expect("write oversize");
        assert!(matches!(read_quorum_receipt_bounded(&oversize_path), Err(Error::Bound(_))));

        // 5. Non-regular file (directory in place of receipt) fails closed.
        let dir_as_file = dir.path().join("dir-as-receipt.json");
        fs::create_dir(&dir_as_file).expect("mkdir");
        assert!(matches!(read_quorum_receipt_bounded(&dir_as_file), Err(Error::State(_))));

        // 6. Tampering with a persisted backing attestation fails lookup_verified_quorum_receipt!
        let att2_disk_path = cache.cache_dir.join(QUORUM_ATTESTATIONS_DIRECTORY).join(&action).join("aspen2.json");
        let mut att2_tampered = att2;
        att2_tampered.payload.host_arch = "riscv64-linux".to_string();
        fs::write(&att2_disk_path, serde_json::to_vec(&att2_tampered).expect("encode")).expect("overwrite att2");
        let verify_err = cache
            .lookup_verified_quorum_receipt(&action, &policy)
            .expect_err("tampered backing attestation must fail verified lookup");
        assert!(verify_err.to_string().contains("rust-quorum-invalid-ed25519-signature"));
    }

    #[test]
    fn promotion_gate_and_keygen_enforce_pending_promoted_and_divergence() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let state_dir = dir.path().join("quorum-state");
        let cache = RustCache::open_quorum_state(state_dir).expect("open quorum state");

        let k1 = generate_ed25519_signing_key().expect("generate key 1");
        let k2 = generate_ed25519_signing_key().expect("generate key 2");
        assert_ne!(k1.to_bytes(), k2.to_bytes());

        let policy = policy_two_builders(&k1, &k2, true);
        let policy_path = dir.path().join("policy.json");
        fs::write(&policy_path, serde_json::to_vec(&policy).expect("encode policy")).expect("write policy");
        let reloaded_policy = read_quorum_policy_bounded(&policy_path).expect("reload policy");
        assert_eq!(reloaded_policy, policy);

        let action = hash_hex(b"action-gate-roundtrip");
        let output = hash_hex(b"output-gate-roundtrip");
        let abi = hash_hex(b"abi-gate-roundtrip");

        // 0/2 -> pending, not promoted, require_quorum_promotion_receipt fails closed.
        let gate0 = cache.check_quorum_promotion_gate(&action, &policy).expect("gate 0/2");
        assert!(!gate0.promoted);
        assert!(gate0.verified_builders.is_empty());
        assert_eq!(gate0.receipt, None);
        assert!(cache.require_quorum_promotion_receipt(&action, &policy).is_err());

        // 1/2 -> pending, not promoted.
        let att1 = make_attestation(&action, &output, Some(&abi), "aspen1", "aspen1-k1", "x86_64-linux", &k1);
        cache.record_builder_attestation_and_evaluate(&policy, &att1).expect("record att1");
        let gate1 = cache.check_quorum_promotion_gate(&action, &policy).expect("gate 1/2");
        assert!(!gate1.promoted);
        assert_eq!(gate1.verified_builders, vec!["aspen1".to_string()]);
        assert_eq!(gate1.receipt, None);
        assert!(cache.require_quorum_promotion_receipt(&action, &policy).is_err());

        // 2/2 -> promoted with verified receipt!
        let att2 = make_attestation(&action, &output, Some(&abi), "aspen2", "aspen2-k1", "aarch64-linux", &k2);
        cache.record_builder_attestation_and_evaluate(&policy, &att2).expect("record att2");
        let gate2 = cache.check_quorum_promotion_gate(&action, &policy).expect("gate 2/2");
        assert!(gate2.promoted);
        assert_eq!(gate2.verified_builders, vec!["aspen1".to_string(), "aspen2".to_string()]);
        let receipt = cache.require_quorum_promotion_receipt(&action, &policy).expect("require promoted receipt");
        assert_eq!(gate2.receipt, Some(receipt));
    }
}
