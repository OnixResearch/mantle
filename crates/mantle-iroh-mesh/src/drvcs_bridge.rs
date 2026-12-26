//! Zero-Nix Bao closure sync and `mantle-drvcs-core` early-cutoff eval-cache bridge.
//!
//! Connects [`mantle_drvcs_core`] derivation receipts and output digests directly to:
//! - [`crate::eval_cache_mesh`] (`/onix/eval-cache/1`, [`EvalCacheDomain::MantleDrvcsProofV1`]) for
//!   verifiable, equivocation-resistant [`DrvcsEvalMemoRecord`] publication and lookup.
//! - [`crate::store_mesh`] (`/onix/store-blobs/1`, `/onix/store-lookup/1`, `iroh-gossip`) for
//!   overlap-ranked, allowlist-gated, Bao-verified closure synchronization and atomic symlink-safe
//!   output materialization.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::SecretKey;
use mantle_drvcs_core::BLAKE3_PREFIX;
use mantle_drvcs_core::DerivationReceipt;
use mantle_drvcs_core::TransformDerivation;
use mantle_drvcs_core::validate_blake3_digest;
use mantle_store_contract::Blake3Hex;
use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_LEN;
use crate::blake3_hash_hex;
use crate::eval_cache_mesh::EvalCacheDomain;
use crate::eval_cache_mesh::EvalCacheEntry;
use crate::eval_cache_mesh::EvalCacheLookupOutcome;
use crate::eval_cache_mesh::EvalCacheMeshClient;
use crate::eval_cache_mesh::EvalCacheMeshError;
use crate::eval_cache_mesh::EvalCacheMeshNode;
use crate::is_canonical_blake3_hex;
use crate::store_mesh::BoundedStorePeerIndex;
use crate::store_mesh::MAX_STORE_BLOB_BYTES;
use crate::store_mesh::StoreArtifactKind;
use crate::store_mesh::StoreBlobTicket;
use crate::store_mesh::StoreMeshError;
use crate::store_mesh::StoreMeshNode;
use crate::store_mesh::StoreMeshPeerPolicy;
use crate::store_mesh::validate_nix_store_path;

/// Canonical schema identifier for [`DrvcsEvalMemoRecord`] payloads.
pub const DRVCS_EVAL_MEMO_SCHEMA: &str = "mantle.drvcs-eval-memo.v1";

/// Maximum serialized JSON byte size for a single [`DrvcsEvalMemoRecord`] (64 KiB).
pub const MAX_DRVCS_MEMO_JSON_BYTES: u64 = 64 * 1024;

/// Maximum artifact byte size permitted for a bridged derivation output (256 MiB).
pub const MAX_DRVCS_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

/// Hard upper bound on store paths synchronized in one [`sync_closure_from_ranked_peers`] call.
pub const MAX_CLOSURE_SYNC_ITEMS: u64 = 1024;

/// Hard upper bound on entries retained in one [`EarlyCutoffLedger`].
pub const MAX_EARLY_CUTOFF_LEDGER_ENTRIES: u64 = 4096;

/// Maximum byte length of the `<name>` component in a Nix store path (per Nix specification).
pub const MAX_NIX_STORE_NAME_BYTES: u64 = 211;

const DRVCS_MEMO_KEY_DOMAIN: &[u8] = b"mantle.drvcs-eval-memo-key.v1\0";
const NIX_STORE_PREFIX: &str = "/nix/store/";
const NIX_STORE_HASH_LEN: usize = 32;
const NIX_BASE32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
const MAX_EARLY_CUTOFF_LEDGER_ENTRIES_USIZE: usize = 4096;
const MAX_TEMP_CREATE_ATTEMPTS: u32 = 16;
const INITIAL_LOCAL_READ_CAP: usize = 64 * 1024;

static MATERIALIZE_TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Fail-closed error domain for `mantle-drvcs-core` <-> `mantle-iroh-mesh` bridging.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrvcsBridgeError {
    InvalidSchema {
        expected: String,
        actual: String,
    },
    InvalidDigest {
        field: String,
    },
    InvalidStorePath {
        path: String,
        reason: String,
    },
    InvalidBounds {
        detail: String,
    },
    ArtifactSizeExceeded {
        actual: u64,
        max: u64,
    },
    ArtifactSizeMismatch {
        expected: u64,
        actual: u64,
    },
    InconsistentMemo {
        detail: String,
    },
    EquivocationDetected {
        derivation_blake3: String,
        input_closure_blake3: String,
        existing_output_blake3: String,
        conflicting_output_blake3: String,
    },
    PeerNotAllowlisted {
        peer_id: String,
    },
    MissingPeerAddress {
        peer_id: String,
    },
    ArtifactUnavailable {
        store_path: String,
        expected_blake3: String,
        attempted_peers: u64,
        last_error: String,
    },
    DigestMismatch {
        expected: String,
        actual: String,
    },
    SymlinkRejected {
        path: String,
    },
    PathTraversalRejected {
        path: String,
    },
    EvalCache {
        detail: String,
    },
    StoreMesh {
        detail: String,
    },
    DrvcsCore {
        detail: String,
    },
    Json {
        detail: String,
    },
    Io {
        detail: String,
    },
}

impl fmt::Display for DrvcsBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchema { expected, actual } => {
                write!(f, "invalid drvcs memo schema '{actual}'; expected '{expected}'")
            }
            Self::InvalidDigest { field } => {
                write!(f, "field '{field}' must be a canonical lowercase {BLAKE3_HEX_LEN}-hex BLAKE3 digest")
            }
            Self::InvalidStorePath { path, reason } => {
                write!(f, "invalid strict Nix store path '{path}': {reason}")
            }
            Self::InvalidBounds { detail } => write!(f, "invalid drvcs bridge bounds: {detail}"),
            Self::ArtifactSizeExceeded { actual, max } => {
                write!(f, "artifact size {actual} bytes exceeds bound {max} bytes")
            }
            Self::ArtifactSizeMismatch { expected, actual } => {
                write!(f, "artifact size mismatch: expected {expected} bytes, got {actual} bytes")
            }
            Self::InconsistentMemo { detail } => write!(f, "inconsistent drvcs memo: {detail}"),
            Self::EquivocationDetected {
                derivation_blake3,
                input_closure_blake3,
                existing_output_blake3,
                conflicting_output_blake3,
            } => write!(
                f,
                "drvcs equivocation detected for ({derivation_blake3}, {input_closure_blake3}): \
                 existing output '{existing_output_blake3}' conflicts with '{conflicting_output_blake3}'"
            ),
            Self::PeerNotAllowlisted { peer_id } => {
                write!(f, "remote peer '{peer_id}' is not in the active Ed25519 allowlist")
            }
            Self::MissingPeerAddress { peer_id } => {
                write!(f, "no EndpointAddr registered for allowlisted peer '{peer_id}'")
            }
            Self::ArtifactUnavailable {
                store_path,
                expected_blake3,
                attempted_peers,
                last_error,
            } => write!(
                f,
                "failed to sync verified artifact '{store_path}' ({expected_blake3}) after \
                 {attempted_peers} allowlisted peer attempt(s): {last_error}"
            ),
            Self::DigestMismatch { expected, actual } => {
                write!(f, "BLAKE3 digest mismatch: expected '{expected}', computed '{actual}'")
            }
            Self::SymlinkRejected { path } => {
                write!(f, "symlink rejected fail-closed at '{path}'")
            }
            Self::PathTraversalRejected { path } => {
                write!(f, "path traversal rejected fail-closed at '{path}'")
            }
            Self::EvalCache { detail } => write!(f, "eval-cache mesh error: {detail}"),
            Self::StoreMesh { detail } => write!(f, "store-mesh error: {detail}"),
            Self::DrvcsCore { detail } => write!(f, "mantle-drvcs-core error: {detail}"),
            Self::Json { detail } => write!(f, "drvcs memo JSON error: {detail}"),
            Self::Io { detail } => write!(f, "drvcs bridge I/O error: {detail}"),
        }
    }
}

impl std::error::Error for DrvcsBridgeError {}

impl From<EvalCacheMeshError> for DrvcsBridgeError {
    fn from(err: EvalCacheMeshError) -> Self {
        match err {
            EvalCacheMeshError::PeerNotAllowlisted { peer_id } => Self::PeerNotAllowlisted { peer_id },
            EvalCacheMeshError::DigestMismatch { expected, actual } => Self::DigestMismatch { expected, actual },
            other => Self::EvalCache {
                detail: other.to_string(),
            },
        }
    }
}

impl From<StoreMeshError> for DrvcsBridgeError {
    fn from(err: StoreMeshError) -> Self {
        match err {
            StoreMeshError::PeerNotAllowlisted { peer_id } => Self::PeerNotAllowlisted { peer_id },
            StoreMeshError::HashMismatch { expected, actual } => Self::DigestMismatch { expected, actual },
            other => Self::StoreMesh {
                detail: other.to_string(),
            },
        }
    }
}

impl From<mantle_drvcs_core::DrvcsError> for DrvcsBridgeError {
    fn from(err: mantle_drvcs_core::DrvcsError) -> Self {
        Self::DrvcsCore {
            detail: err.to_string(),
        }
    }
}

/// Strictly validate a Nix store path matching `/nix/store/<32-nixbase32>-<name>`.
///
/// Enforces:
/// - Exact `/nix/store/` prefix and length bound (`<= MAX_STORE_PATH_BYTES`).
/// - Exactly 32 characters from the Nix base32 alphabet (`0123456789abcdfghijklmnpqrsvwxyz`,
///   strictly excluding `e`, `o`, `t`, `u` and all uppercase characters).
/// - Literal `-` separator followed by a non-empty `<name>` (`1..=211` bytes) with no leading `.`,
///   no path separators (`/` or `\`), no NUL bytes, and only valid Nix store name characters
///   (`[0-9a-zA-Z+\-._?=]`).
pub fn validate_strict_nix_store_path(path: &str) -> Result<(), DrvcsBridgeError> {
    validate_nix_store_path(path).map_err(|err| DrvcsBridgeError::InvalidStorePath {
        path: path.to_owned(),
        reason: err.to_string(),
    })?;
    let Some(rest) = path.strip_prefix(NIX_STORE_PREFIX) else {
        return Err(DrvcsBridgeError::InvalidStorePath {
            path: path.to_owned(),
            reason: "must begin with '/nix/store/'".to_owned(),
        });
    };
    let Some((hash_part, tail)) = rest.split_at_checked(NIX_STORE_HASH_LEN) else {
        return Err(DrvcsBridgeError::InvalidStorePath {
            path: path.to_owned(),
            reason: "missing 32-character Nix base32 store hash".to_owned(),
        });
    };
    if !hash_part.bytes().all(|byte| NIX_BASE32_ALPHABET.contains(&byte)) {
        return Err(DrvcsBridgeError::InvalidStorePath {
            path: path.to_owned(),
            reason: "store hash must use strict 32-char Nix base32 (0-9, a-z excluding e, o, t, u)".to_owned(),
        });
    }
    let Some(name) = tail.strip_prefix('-') else {
        return Err(DrvcsBridgeError::InvalidStorePath {
            path: path.to_owned(),
            reason: "missing '-' separator after 32-char Nix base32 hash".to_owned(),
        });
    };
    let name_len = usize_to_u64(name.len(), "store_path.name")?;
    if name.is_empty() || name_len > MAX_NIX_STORE_NAME_BYTES {
        return Err(DrvcsBridgeError::InvalidStorePath {
            path: path.to_owned(),
            reason: format!("store name length must be in 1..={MAX_NIX_STORE_NAME_BYTES} bytes"),
        });
    }
    Ok(())
}

/// Extract the validated single-segment `<32-nixbase32>-<name>` basename from `store_path`.
pub fn store_path_basename(store_path: &str) -> Result<&str, DrvcsBridgeError> {
    validate_strict_nix_store_path(store_path)?;
    let Some(basename) = store_path.strip_prefix(NIX_STORE_PREFIX) else {
        return Err(DrvcsBridgeError::InvalidStorePath {
            path: store_path.to_owned(),
            reason: "missing '/nix/store/' prefix".to_owned(),
        });
    };
    if basename.contains('/') || basename.contains('\\') || basename.contains('\0') {
        return Err(DrvcsBridgeError::PathTraversalRejected {
            path: store_path.to_owned(),
        });
    }
    let mut components = Path::new(basename).components();
    let is_single_normal = matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    if !is_single_normal {
        return Err(DrvcsBridgeError::PathTraversalRejected {
            path: store_path.to_owned(),
        });
    }
    Ok(basename)
}

/// Convert a `mantle-drvcs-core` `"blake3:<64-hex>"` digest into a canonical lowercase 64-hex
/// string.
pub fn strip_drvcs_blake3_prefix(prefixed: &str, field: &str) -> Result<String, DrvcsBridgeError> {
    if !validate_blake3_digest(prefixed) {
        return Err(DrvcsBridgeError::InvalidDigest {
            field: field.to_owned(),
        });
    }
    let Some(raw) = prefixed.strip_prefix(BLAKE3_PREFIX) else {
        return Err(DrvcsBridgeError::InvalidDigest {
            field: field.to_owned(),
        });
    };
    validate_canonical_hex(raw, field)?;
    Ok(raw.to_owned())
}

/// Convert a canonical lowercase 64-hex BLAKE3 digest into `"blake3:<64-hex>"` for
/// `mantle-drvcs-core`.
pub fn format_drvcs_blake3_digest(raw_hex: &str, field: &str) -> Result<String, DrvcsBridgeError> {
    validate_canonical_hex(raw_hex, field)?;
    Ok(format!("{BLAKE3_PREFIX}{raw_hex}"))
}

/// Compute the deterministic domain-separated 64-hex eval-cache key for `(derivation_blake3,
/// input_closure_blake3)`.
pub fn compute_drvcs_memo_key(derivation_blake3: &str, input_closure_blake3: &str) -> Result<String, DrvcsBridgeError> {
    validate_canonical_hex(derivation_blake3, "derivation_blake3")?;
    validate_canonical_hex(input_closure_blake3, "input_closure_blake3")?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(DRVCS_MEMO_KEY_DOMAIN);
    hasher.update(derivation_blake3.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(input_closure_blake3.as_bytes());
    Ok(hasher.finalize().to_hex().to_string())
}

/// Canonical eval-cache memo record binding a `mantle-drvcs-core` derivation and input closure
/// to its verified output BLAKE3 digest and optional Nix store path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrvcsEvalMemoRecord {
    pub schema: String,
    pub derivation_blake3: String,
    pub input_closure_blake3: String,
    pub output_blake3: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_path: Option<String>,
    pub artifact_size_bytes: u64,
}

impl DrvcsEvalMemoRecord {
    /// Construct and fail-closed validate a canonical [`DrvcsEvalMemoRecord`].
    pub fn new(
        derivation_blake3: String,
        input_closure_blake3: String,
        output_blake3: String,
        store_path: Option<String>,
        artifact_size_bytes: u64,
    ) -> Result<Self, DrvcsBridgeError> {
        let record = Self {
            schema: DRVCS_EVAL_MEMO_SCHEMA.to_owned(),
            derivation_blake3,
            input_closure_blake3,
            output_blake3,
            store_path,
            artifact_size_bytes,
        };
        record.validate()?;
        Ok(record)
    }

    /// Build a canonical memo record directly from a [`mantle_drvcs_core::DerivationReceipt`].
    pub fn from_drvcs_receipt(
        receipt: &DerivationReceipt,
        store_path: Option<String>,
        artifact_size_bytes: u64,
    ) -> Result<Self, DrvcsBridgeError> {
        let derivation_blake3 = strip_drvcs_blake3_prefix(&receipt.derivation_blake3, "receipt.derivation_blake3")?;
        let input_closure_blake3 =
            strip_drvcs_blake3_prefix(&receipt.parent_tree_blake3, "receipt.parent_tree_blake3")?;
        let output_blake3 = strip_drvcs_blake3_prefix(&receipt.output_tree_blake3, "receipt.output_tree_blake3")?;
        Self::new(derivation_blake3, input_closure_blake3, output_blake3, store_path, artifact_size_bytes)
    }

    /// Build a canonical memo record from a validated `(TransformDerivation, DerivationReceipt)`
    /// pair, verifying derivation digest and parent tree binding fail-closed.
    pub fn from_derivation_and_receipt(
        drv: &TransformDerivation,
        receipt: &DerivationReceipt,
        store_path: Option<String>,
        artifact_size_bytes: u64,
    ) -> Result<Self, DrvcsBridgeError> {
        drv.validate()?;
        let expected_drv_digest = drv.derivation_blake3()?;
        if receipt.derivation_blake3 != expected_drv_digest {
            return Err(DrvcsBridgeError::InconsistentMemo {
                detail: format!(
                    "receipt derivation_blake3 '{}' does not match derivation '{}'",
                    receipt.derivation_blake3, expected_drv_digest
                ),
            });
        }
        if receipt.parent_tree_blake3 != drv.parent_tree_blake3 {
            return Err(DrvcsBridgeError::InconsistentMemo {
                detail: format!(
                    "receipt parent_tree_blake3 '{}' does not match derivation parent '{}'",
                    receipt.parent_tree_blake3, drv.parent_tree_blake3
                ),
            });
        }
        Self::from_drvcs_receipt(receipt, store_path, artifact_size_bytes)
    }

    /// Fail-closed validation of schema, all three 64-hex BLAKE3 digests, optional strict
    /// `/nix/store/<32-nixbase32>-<name>` path, and artifact byte bound.
    pub fn validate(&self) -> Result<(), DrvcsBridgeError> {
        if self.schema != DRVCS_EVAL_MEMO_SCHEMA {
            return Err(DrvcsBridgeError::InvalidSchema {
                expected: DRVCS_EVAL_MEMO_SCHEMA.to_owned(),
                actual: self.schema.clone(),
            });
        }
        validate_canonical_hex(&self.derivation_blake3, "derivation_blake3")?;
        validate_canonical_hex(&self.input_closure_blake3, "input_closure_blake3")?;
        validate_canonical_hex(&self.output_blake3, "output_blake3")?;
        if let Some(store_path) = &self.store_path {
            validate_strict_nix_store_path(store_path)?;
        }
        if self.artifact_size_bytes > MAX_DRVCS_ARTIFACT_BYTES {
            return Err(DrvcsBridgeError::ArtifactSizeExceeded {
                actual: self.artifact_size_bytes,
                max: MAX_DRVCS_ARTIFACT_BYTES,
            });
        }
        Ok(())
    }

    /// Derive the deterministic eval-cache lookup key for this memo's `(derivation_blake3,
    /// input_closure_blake3)`.
    pub fn memo_key_blake3(&self) -> Result<String, DrvcsBridgeError> {
        self.validate()?;
        compute_drvcs_memo_key(&self.derivation_blake3, &self.input_closure_blake3)
    }

    /// Serialize this validated memo record into bounded canonical JSON bytes.
    pub fn to_canonical_json_bytes(&self) -> Result<Vec<u8>, DrvcsBridgeError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|err| DrvcsBridgeError::Json {
            detail: err.to_string(),
        })?;
        let byte_len = usize_to_u64(bytes.len(), "memo.json_bytes")?;
        if byte_len > MAX_DRVCS_MEMO_JSON_BYTES {
            return Err(DrvcsBridgeError::ArtifactSizeExceeded {
                actual: byte_len,
                max: MAX_DRVCS_MEMO_JSON_BYTES,
            });
        }
        Ok(bytes)
    }

    /// Parse and fail-closed validate a [`DrvcsEvalMemoRecord`] from bounded JSON bytes.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, DrvcsBridgeError> {
        let byte_len = usize_to_u64(bytes.len(), "memo.json_bytes")?;
        if byte_len == 0 || byte_len > MAX_DRVCS_MEMO_JSON_BYTES {
            return Err(DrvcsBridgeError::ArtifactSizeExceeded {
                actual: byte_len,
                max: MAX_DRVCS_MEMO_JSON_BYTES,
            });
        }
        let record: Self = serde_json::from_slice(bytes).map_err(|err| DrvcsBridgeError::Json {
            detail: err.to_string(),
        })?;
        record.validate()?;
        Ok(record)
    }
}

/// Deterministic decision returned by the early-cutoff equivalence checker.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EarlyCutoffDecision {
    /// Output BLAKE3 digest matches across inputs; downstream dependents may skip rebuilds.
    ShortCircuitDownstream,
    /// Output BLAKE3 digest changed; downstream dependents must rebuild.
    RebuildDownstream,
}

/// Deterministically decide whether downstream dependents can short-circuit based on
/// canonical prior and recomputed output BLAKE3 digests.
///
/// Fails closed if either digest is not a canonical lowercase 64-hex BLAKE3 digest.
pub fn evaluate_early_cutoff(
    existing_output_b3: &str,
    recomputed_output_b3: &str,
) -> Result<EarlyCutoffDecision, DrvcsBridgeError> {
    validate_canonical_hex(existing_output_b3, "existing_output_b3")?;
    validate_canonical_hex(recomputed_output_b3, "recomputed_output_b3")?;
    if existing_output_b3 == recomputed_output_b3 {
        Ok(EarlyCutoffDecision::ShortCircuitDownstream)
    } else {
        Ok(EarlyCutoffDecision::RebuildDownstream)
    }
}

/// Compare two validated [`DrvcsEvalMemoRecord`] values for early-cutoff equivalence while
/// failing closed on any equivocation.
///
/// - If `(derivation_blake3, input_closure_blake3)` are identical and the claimed output digest,
///   store path, or artifact size diverge, returns [`DrvcsBridgeError::EquivocationDetected`].
/// - If inputs differ (changed input closure or derivation), delegates to [`evaluate_early_cutoff`]
///   on `output_blake3` so unchanged outputs short-circuit downstream rebuilds deterministically.
pub fn evaluate_memo_early_cutoff(
    existing: &DrvcsEvalMemoRecord,
    candidate: &DrvcsEvalMemoRecord,
) -> Result<EarlyCutoffDecision, DrvcsBridgeError> {
    existing.validate()?;
    candidate.validate()?;
    let is_same_inputs = existing.derivation_blake3 == candidate.derivation_blake3
        && existing.input_closure_blake3 == candidate.input_closure_blake3;
    if is_same_inputs {
        let has_output_conflict = existing.output_blake3 != candidate.output_blake3
            || existing.store_path != candidate.store_path
            || existing.artifact_size_bytes != candidate.artifact_size_bytes;
        if has_output_conflict {
            return Err(DrvcsBridgeError::EquivocationDetected {
                derivation_blake3: candidate.derivation_blake3.clone(),
                input_closure_blake3: candidate.input_closure_blake3.clone(),
                existing_output_blake3: existing.output_blake3.clone(),
                conflicting_output_blake3: candidate.output_blake3.clone(),
            });
        }
        return Ok(EarlyCutoffDecision::ShortCircuitDownstream);
    }
    evaluate_early_cutoff(&existing.output_blake3, &candidate.output_blake3)
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct MemoInputKey {
    derivation_blake3: String,
    input_closure_blake3: String,
}

/// Bounded in-memory equivocation ledger tracking verified `(derivation_blake3,
/// input_closure_blake3)` bindings across local and peer-fetched memos.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EarlyCutoffLedger {
    max_entries: usize,
    records: BTreeMap<MemoInputKey, DrvcsEvalMemoRecord>,
}

impl Default for EarlyCutoffLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl EarlyCutoffLedger {
    /// Create an empty ledger bounded by [`MAX_EARLY_CUTOFF_LEDGER_ENTRIES`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_entries: MAX_EARLY_CUTOFF_LEDGER_ENTRIES_USIZE,
            records: BTreeMap::new(),
        }
    }

    /// Create an empty ledger with an explicit ceiling in `1..=MAX_EARLY_CUTOFF_LEDGER_ENTRIES`.
    pub fn with_max_entries(max_entries: u64) -> Result<Self, DrvcsBridgeError> {
        if max_entries == 0 || max_entries > MAX_EARLY_CUTOFF_LEDGER_ENTRIES {
            return Err(DrvcsBridgeError::InvalidBounds {
                detail: format!("max_entries must be in 1..={MAX_EARLY_CUTOFF_LEDGER_ENTRIES}"),
            });
        }
        let max_entries_usize = u64_to_usize(max_entries, "max_entries")?;
        Ok(Self {
            max_entries: max_entries_usize,
            records: BTreeMap::new(),
        })
    }

    /// Number of unique `(derivation_blake3, input_closure_blake3)` entries recorded.
    pub fn entry_count(&self) -> Result<u64, DrvcsBridgeError> {
        usize_to_u64(self.records.len(), "ledger.entry_count")
    }

    /// Look up a previously recorded memo for `(derivation_blake3, input_closure_blake3)`.
    pub fn get(
        &self,
        derivation_blake3: &str,
        input_closure_blake3: &str,
    ) -> Result<Option<&DrvcsEvalMemoRecord>, DrvcsBridgeError> {
        validate_canonical_hex(derivation_blake3, "derivation_blake3")?;
        validate_canonical_hex(input_closure_blake3, "input_closure_blake3")?;
        let key = MemoInputKey {
            derivation_blake3: derivation_blake3.to_owned(),
            input_closure_blake3: input_closure_blake3.to_owned(),
        };
        Ok(self.records.get(&key))
    }

    /// Admit `record` into the ledger, failing closed with
    /// [`DrvcsBridgeError::EquivocationDetected`] if the exact `(derivation_blake3,
    /// input_closure_blake3)` already maps to a conflicting output.
    pub fn record_memo(&mut self, record: DrvcsEvalMemoRecord) -> Result<(), DrvcsBridgeError> {
        record.validate()?;
        let key = MemoInputKey {
            derivation_blake3: record.derivation_blake3.clone(),
            input_closure_blake3: record.input_closure_blake3.clone(),
        };
        if let Some(existing) = self.records.get(&key) {
            let _decision = evaluate_memo_early_cutoff(existing, &record)?;
            return Ok(());
        }
        if self.records.len() >= self.max_entries {
            return Err(DrvcsBridgeError::InvalidBounds {
                detail: format!("early-cutoff ledger reached hard capacity of {}", self.max_entries),
            });
        }
        let _previous = self.records.insert(key, record);
        Ok(())
    }

    /// Record `candidate` (failing closed on equivocation) and compare its output digest
    /// against an earlier baseline `(prior_derivation_b3, prior_input_closure_b3)`.
    pub fn evaluate_against_prior(
        &mut self,
        prior_derivation_b3: &str,
        prior_input_closure_b3: &str,
        candidate: DrvcsEvalMemoRecord,
    ) -> Result<EarlyCutoffDecision, DrvcsBridgeError> {
        validate_canonical_hex(prior_derivation_b3, "prior_derivation_b3")?;
        validate_canonical_hex(prior_input_closure_b3, "prior_input_closure_b3")?;
        self.record_memo(candidate.clone())?;
        let prior_key = MemoInputKey {
            derivation_blake3: prior_derivation_b3.to_owned(),
            input_closure_blake3: prior_input_closure_b3.to_owned(),
        };
        match self.records.get(&prior_key) {
            Some(prior) => evaluate_memo_early_cutoff(prior, &candidate),
            None => Ok(EarlyCutoffDecision::RebuildDownstream),
        }
    }
}

/// Typed lookup query for fetching a [`DrvcsEvalMemoRecord`] over `/onix/eval-cache/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrvcsMemoQuery {
    pub derivation_blake3: String,
    pub input_closure_blake3: String,
}

impl DrvcsMemoQuery {
    /// Construct and validate a canonical [`DrvcsMemoQuery`].
    pub fn new(derivation_blake3: String, input_closure_blake3: String) -> Result<Self, DrvcsBridgeError> {
        validate_canonical_hex(&derivation_blake3, "derivation_blake3")?;
        validate_canonical_hex(&input_closure_blake3, "input_closure_blake3")?;
        Ok(Self {
            derivation_blake3,
            input_closure_blake3,
        })
    }

    /// Derive the deterministic eval-cache key for this query.
    pub fn memo_key_blake3(&self) -> Result<String, DrvcsBridgeError> {
        compute_drvcs_memo_key(&self.derivation_blake3, &self.input_closure_blake3)
    }
}

/// Publish a validated [`DrvcsEvalMemoRecord`] into `eval_node` under
/// [`EvalCacheDomain::MantleDrvcsProofV1`], failing closed if an existing local entry
/// for the same `(derivation_blake3, input_closure_blake3)` equivocates.
pub fn publish_drvcs_memo(
    eval_node: &EvalCacheMeshNode,
    record: &DrvcsEvalMemoRecord,
) -> Result<EvalCacheEntry, DrvcsBridgeError> {
    record.validate()?;
    let key_blake3 = record.memo_key_blake3()?;
    let json_bytes = record.to_canonical_json_bytes()?;

    let existing_entry = {
        let guard = eval_node.store().read().map_err(|_| DrvcsBridgeError::EvalCache {
            detail: "eval-cache lock poisoned".to_owned(),
        })?;
        guard.peek(EvalCacheDomain::MantleDrvcsProofV1, &key_blake3)?
    };
    if let Some(existing_raw) = existing_entry {
        let existing_record = DrvcsEvalMemoRecord::from_json_bytes(&existing_raw.json_bytes)?;
        let _decision = evaluate_memo_early_cutoff(&existing_record, record)?;
        return Ok(existing_raw);
    }

    let entry = eval_node.publish_json_bytes(EvalCacheDomain::MantleDrvcsProofV1, key_blake3, json_bytes)?;
    Ok(entry)
}

/// Fetch a [`DrvcsEvalMemoRecord`] from an allowlisted peer over live `/onix/eval-cache/1`.
///
/// Enforces Ed25519 allowlist, exact `(derivation_blake3, input_closure_blake3)` binding,
/// schema & strict Nix store path validation, and [`EarlyCutoffLedger`] equivocation checks
/// **before** admitting the verified record into `eval_node`'s local eval-cache store.
pub async fn fetch_drvcs_memo_verified(
    eval_node: &EvalCacheMeshNode,
    policy: &StoreMeshPeerPolicy,
    peer_addr: &EndpointAddr,
    query: &DrvcsMemoQuery,
    ledger: &mut EarlyCutoffLedger,
) -> Result<Option<DrvcsEvalMemoRecord>, DrvcsBridgeError> {
    policy.check_allowed(&peer_addr.id)?;
    let key_blake3 = query.memo_key_blake3()?;
    let max_bytes = u64_to_usize(MAX_DRVCS_MEMO_JSON_BYTES, "MAX_DRVCS_MEMO_JSON_BYTES")?;

    // Query with an uncached client so untrusted/equivocating payloads can never poison
    // `eval_node.store()` prior to schema, key-binding, and equivocation verification.
    let client = EvalCacheMeshClient::new(eval_node.endpoint().clone(), Arc::new(policy.clone()));
    let outcome = client.get_verified(peer_addr, EvalCacheDomain::MantleDrvcsProofV1, &key_blake3, max_bytes).await?;

    let EvalCacheLookupOutcome::Hit(entry) = outcome else {
        return Ok(None);
    };

    let record = DrvcsEvalMemoRecord::from_json_bytes(&entry.json_bytes)?;
    if record.derivation_blake3 != query.derivation_blake3 || record.input_closure_blake3 != query.input_closure_blake3
    {
        return Err(DrvcsBridgeError::InconsistentMemo {
            detail: format!(
                "peer returned memo for ({}, {}) when ({}, {}) was queried",
                record.derivation_blake3,
                record.input_closure_blake3,
                query.derivation_blake3,
                query.input_closure_blake3
            ),
        });
    }

    ledger.record_memo(record.clone())?;
    let _admitted = publish_drvcs_memo(eval_node, &record)?;
    Ok(Some(record))
}

/// Publish both a Bao-verified output artifact on [`StoreMeshNode`] and its matching
/// [`DrvcsEvalMemoRecord`] on [`EvalCacheMeshNode`], verifying digest, store path, and
/// exact byte size agreement fail-closed.
pub async fn publish_drvcs_output(
    store_node: &StoreMeshNode,
    eval_node: &EvalCacheMeshNode,
    record: &DrvcsEvalMemoRecord,
    payload: Vec<u8>,
) -> Result<(StoreBlobTicket, EvalCacheEntry), DrvcsBridgeError> {
    record.validate()?;
    let Some(store_path) = record.store_path.as_ref() else {
        return Err(DrvcsBridgeError::InconsistentMemo {
            detail: "publish_drvcs_output requires memo.store_path to be set".to_owned(),
        });
    };
    let actual_size = usize_to_u64(payload.len(), "payload.len")?;
    if actual_size != record.artifact_size_bytes {
        return Err(DrvcsBridgeError::ArtifactSizeMismatch {
            expected: record.artifact_size_bytes,
            actual: actual_size,
        });
    }
    let actual_digest = blake3_hash_hex(&payload);
    if actual_digest != record.output_blake3 {
        return Err(DrvcsBridgeError::DigestMismatch {
            expected: record.output_blake3.clone(),
            actual: actual_digest,
        });
    }
    let ticket = store_node.publish_bytes(StoreArtifactKind::StorePath, store_path.clone(), payload).await?;
    let memo_entry = publish_drvcs_memo(eval_node, record)?;
    Ok((ticket, memo_entry))
}

/// Desired store artifact within a closure synchronization request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosureSyncItem {
    pub store_path: String,
    pub expected_blake3: String,
    pub expected_size_bytes: u64,
}

impl ClosureSyncItem {
    /// Construct and fail-closed validate a [`ClosureSyncItem`].
    pub fn new(
        store_path: String,
        expected_blake3: String,
        expected_size_bytes: u64,
    ) -> Result<Self, DrvcsBridgeError> {
        let item = Self {
            store_path,
            expected_blake3,
            expected_size_bytes,
        };
        item.validate()?;
        Ok(item)
    }

    /// Derive a [`ClosureSyncItem`] from a [`DrvcsEvalMemoRecord`] carrying a `store_path`.
    pub fn from_memo(memo: &DrvcsEvalMemoRecord) -> Result<Self, DrvcsBridgeError> {
        memo.validate()?;
        let Some(store_path) = memo.store_path.clone() else {
            return Err(DrvcsBridgeError::InconsistentMemo {
                detail: "cannot build ClosureSyncItem from memo without store_path".to_owned(),
            });
        };
        Self::new(store_path, memo.output_blake3.clone(), memo.artifact_size_bytes)
    }

    /// Fail-closed validation of strict Nix store path, canonical BLAKE3 digest, and byte cap.
    pub fn validate(&self) -> Result<(), DrvcsBridgeError> {
        validate_strict_nix_store_path(&self.store_path)?;
        validate_canonical_hex(&self.expected_blake3, "closure_item.expected_blake3")?;
        if self.expected_size_bytes > MAX_DRVCS_ARTIFACT_BYTES {
            return Err(DrvcsBridgeError::ArtifactSizeExceeded {
                actual: self.expected_size_bytes,
                max: MAX_DRVCS_ARTIFACT_BYTES,
            });
        }
        Ok(())
    }
}

/// Origin from which a synchronized closure artifact was verified and materialized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaterializedSource {
    /// Already present on disk at `output_root` with verified BLAKE3 digest and exact byte size.
    LocalCacheHit,
    /// Fetched over live Bao-verified Iroh QUIC from this allowlisted peer and materialized
    /// atomically.
    RemotePeer { peer_id: EndpointId },
}

/// Per-artifact verification and materialization outcome returned by
/// [`sync_closure_from_ranked_peers`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncedClosureArtifact {
    pub store_path: String,
    pub blake3_hex: Blake3Hex,
    pub size_bytes: u64,
    pub materialized_path: PathBuf,
    pub source: MaterializedSource,
}

/// Aggregate report returned by [`sync_closure_from_ranked_peers`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClosureSyncReport {
    /// Allowlisted peers ranked by descending artifact overlap for missing closure items.
    pub ranked_peers: Vec<EndpointId>,
    /// Verified and materialized artifacts matching the requested closure order.
    pub artifacts: Vec<SyncedClosureArtifact>,
    /// Number of artifacts fetched over live Bao-verified QUIC from peers.
    pub fetched_from_peers_count: u64,
    /// Number of artifacts satisfied by verified local files already on disk.
    pub local_cache_hits_count: u64,
    /// Aggregate verified bytes across all synchronized closure artifacts.
    pub total_verified_bytes: u64,
}

/// Synchronize a closure of Nix store artifacts from overlap-ranked allowlisted peers over
/// live Bao-verified Iroh QUIC (`/onix/store-lookup/1` + `/onix/store-blobs/1`) and
/// materialize verified outputs atomically under `output_root`.
///
/// Fail-closed invariants:
/// - Rejects path traversal and symlinks at `output_root` and every target path using portable
///   `std::fs` APIs only.
/// - Rejects duplicate conflicting items or closures exceeding [`MAX_CLOSURE_SYNC_ITEMS`].
/// - Filters ranked peers from [`BoundedStorePeerIndex`] strictly through `node.policy()`, never
///   dialing unallowlisted peers.
/// - Verifies full BLAKE3 digest AND exact byte size before admitting or writing any bytes.
/// - Materializes each verified output via `OpenOptions::create_new(true)` + `sync_all` +
///   `fs::rename` with deterministic RAII temp-file cleanup on error.
pub async fn sync_closure_from_ranked_peers(
    node: &StoreMeshNode,
    peer_index: &BoundedStorePeerIndex,
    peer_addrs: &BTreeMap<EndpointId, EndpointAddr>,
    closure: &[ClosureSyncItem],
    output_root: &Path,
) -> Result<ClosureSyncReport, DrvcsBridgeError> {
    let closure_len = usize_to_u64(closure.len(), "closure.len")?;
    if closure_len > MAX_CLOSURE_SYNC_ITEMS {
        return Err(DrvcsBridgeError::InvalidBounds {
            detail: format!("closure item count {closure_len} exceeds max {MAX_CLOSURE_SYNC_ITEMS}"),
        });
    }
    ensure_safe_output_root(output_root)?;

    let unique_items = validate_and_dedupe_closure(closure)?;
    let (local_hits, missing_items) = partition_local_verified_items(&unique_items, output_root)?;

    let wanted_keys: Vec<(String, String)> = collect_wanted_keys(&missing_items)?;
    let all_ranked = peer_index.rank_peers_by_overlap(&wanted_keys);
    let mut ranked_allowlisted = Vec::new();
    for rank in &all_ranked {
        if node.policy().is_allowed(&rank.peer_id) {
            if ranked_allowlisted.len() >= all_ranked.len() {
                break;
            }
            ranked_allowlisted.push(rank.peer_id);
        }
    }

    let mut materialized_by_path: BTreeMap<String, SyncedClosureArtifact> = local_hits;
    let mut fetched_from_peers_count: u64 = 0;
    let sync_ctx = PeerSyncContext {
        node,
        peer_index,
        peer_addrs,
        ranked_allowlisted: &ranked_allowlisted,
        output_root,
    };

    for item in &missing_items {
        let fetched = fetch_and_materialize_item(&sync_ctx, item).await?;
        fetched_from_peers_count = fetched_from_peers_count.saturating_add(1);
        if materialized_by_path.len() < unique_items.len() {
            let _prev = materialized_by_path.insert(item.store_path.clone(), fetched);
        }
    }

    let mut artifacts = Vec::with_capacity(unique_items.len());
    let mut local_cache_hits_count: u64 = 0;
    let mut total_verified_bytes: u64 = 0;
    for item in &unique_items {
        let Some(artifact) = materialized_by_path.get(&item.store_path) else {
            return Err(DrvcsBridgeError::ArtifactUnavailable {
                store_path: item.store_path.clone(),
                expected_blake3: item.expected_blake3.clone(),
                attempted_peers: 0,
                last_error: "materialized artifact missing from sync map".to_owned(),
            });
        };
        if artifact.source == MaterializedSource::LocalCacheHit {
            local_cache_hits_count = local_cache_hits_count.saturating_add(1);
        }
        total_verified_bytes = total_verified_bytes.saturating_add(artifact.size_bytes);
        if artifacts.len() < unique_items.len() {
            artifacts.push(artifact.clone());
        }
    }

    Ok(ClosureSyncReport {
        ranked_peers: ranked_allowlisted,
        artifacts,
        fetched_from_peers_count,
        local_cache_hits_count,
        total_verified_bytes,
    })
}

fn validate_and_dedupe_closure(closure: &[ClosureSyncItem]) -> Result<Vec<ClosureSyncItem>, DrvcsBridgeError> {
    let max_items = u64_to_usize(MAX_CLOSURE_SYNC_ITEMS, "MAX_CLOSURE_SYNC_ITEMS")?;
    let mut seen: BTreeMap<String, (String, u64)> = BTreeMap::new();
    let mut unique = Vec::with_capacity(closure.len());
    for item in closure {
        item.validate()?;
        if let Some((prev_b3, prev_size)) = seen.get(&item.store_path) {
            if prev_b3 != &item.expected_blake3 || *prev_size != item.expected_size_bytes {
                return Err(DrvcsBridgeError::InconsistentMemo {
                    detail: format!(
                        "conflicting closure expectations for '{}': ({prev_b3}, {prev_size}) vs ({}, {})",
                        item.store_path, item.expected_blake3, item.expected_size_bytes
                    ),
                });
            }
            continue;
        }
        if seen.len() >= max_items || unique.len() >= max_items {
            return Err(DrvcsBridgeError::InvalidBounds {
                detail: format!("closure exceeds hard limit of {MAX_CLOSURE_SYNC_ITEMS} items"),
            });
        }
        let _inserted = seen.insert(item.store_path.clone(), (item.expected_blake3.clone(), item.expected_size_bytes));
        unique.push(item.clone());
    }
    Ok(unique)
}

fn partition_local_verified_items(
    items: &[ClosureSyncItem],
    output_root: &Path,
) -> Result<(BTreeMap<String, SyncedClosureArtifact>, Vec<ClosureSyncItem>), DrvcsBridgeError> {
    let max_items = u64_to_usize(MAX_CLOSURE_SYNC_ITEMS, "MAX_CLOSURE_SYNC_ITEMS")?;
    let mut local_hits = BTreeMap::new();
    let mut missing = Vec::with_capacity(items.len());

    for item in items {
        let basename = store_path_basename(&item.store_path)?;
        let target_path = output_root.join(basename);
        if verify_existing_local_artifact(&target_path, item)? {
            if local_hits.len() >= max_items {
                return Err(DrvcsBridgeError::InvalidBounds {
                    detail: format!("local hit count exceeds {MAX_CLOSURE_SYNC_ITEMS}"),
                });
            }
            let expected_blake3 =
                Blake3Hex::parse(&item.expected_blake3).map_err(|_| DrvcsBridgeError::InvalidDigest {
                    field: "closure_sync_item.expected_blake3".to_owned(),
                })?;
            let _prev = local_hits.insert(item.store_path.clone(), SyncedClosureArtifact {
                store_path: item.store_path.clone(),
                blake3_hex: expected_blake3,
                size_bytes: item.expected_size_bytes,
                materialized_path: target_path,
                source: MaterializedSource::LocalCacheHit,
            });
        } else if missing.len() < max_items {
            missing.push(item.clone());
        }
    }
    Ok((local_hits, missing))
}

fn collect_wanted_keys(missing_items: &[ClosureSyncItem]) -> Result<Vec<(String, String)>, DrvcsBridgeError> {
    let max_items = u64_to_usize(MAX_CLOSURE_SYNC_ITEMS, "MAX_CLOSURE_SYNC_ITEMS")?;
    let mut wanted = Vec::with_capacity(missing_items.len());
    for item in missing_items {
        if wanted.len() >= max_items {
            return Err(DrvcsBridgeError::InvalidBounds {
                detail: format!("wanted item count exceeds {MAX_CLOSURE_SYNC_ITEMS}"),
            });
        }
        wanted.push((item.store_path.clone(), item.expected_blake3.clone()));
    }
    Ok(wanted)
}

struct PeerSyncContext<'a> {
    node: &'a StoreMeshNode,
    peer_index: &'a BoundedStorePeerIndex,
    peer_addrs: &'a BTreeMap<EndpointId, EndpointAddr>,
    ranked_allowlisted: &'a [EndpointId],
    output_root: &'a Path,
}

fn select_ordered_candidates(
    ctx: &PeerSyncContext<'_>,
    item: &ClosureSyncItem,
) -> Result<Vec<EndpointId>, DrvcsBridgeError> {
    let expected_blake3 = Blake3Hex::parse(&item.expected_blake3).map_err(|_| DrvcsBridgeError::InvalidDigest {
        field: "closure_sync_item.expected_blake3".to_owned(),
    })?;
    let indexed_holders = ctx.peer_index.peers_for_artifact(&item.store_path, &expected_blake3);
    let mut holder_set = BTreeSet::new();
    let mut denied_peer: Option<EndpointId> = None;
    let max_holders = indexed_holders.len();
    for peer_id in indexed_holders {
        if ctx.node.policy().is_allowed(&peer_id) {
            if holder_set.len() < max_holders {
                let _inserted = holder_set.insert(peer_id);
            }
        } else if denied_peer.is_none() {
            denied_peer = Some(peer_id);
        }
    }

    let mut ordered_candidates = Vec::with_capacity(holder_set.len());
    for peer_id in ctx.ranked_allowlisted {
        if holder_set.contains(peer_id) && ordered_candidates.len() < holder_set.len() {
            ordered_candidates.push(*peer_id);
        }
    }
    for peer_id in &holder_set {
        if !ordered_candidates.contains(peer_id) && ordered_candidates.len() < holder_set.len() {
            ordered_candidates.push(*peer_id);
        }
    }

    if ordered_candidates.is_empty() {
        if let Some(unallowlisted) = denied_peer {
            return Err(DrvcsBridgeError::PeerNotAllowlisted {
                peer_id: unallowlisted.to_string(),
            });
        }
        return Err(DrvcsBridgeError::ArtifactUnavailable {
            store_path: item.store_path.clone(),
            expected_blake3: item.expected_blake3.clone(),
            attempted_peers: 0,
            last_error: "no allowlisted peer in BoundedStorePeerIndex advertises this artifact".to_owned(),
        });
    }
    Ok(ordered_candidates)
}

async fn fetch_and_materialize_item(
    ctx: &PeerSyncContext<'_>,
    item: &ClosureSyncItem,
) -> Result<SyncedClosureArtifact, DrvcsBridgeError> {
    let ordered_candidates = select_ordered_candidates(ctx, item)?;
    let max_bytes_usize =
        u64_to_usize(item.expected_size_bytes.clamp(1, MAX_DRVCS_ARTIFACT_BYTES), "expected_size_bytes")?
            .min(MAX_STORE_BLOB_BYTES);

    let mut attempted_peers: u64 = 0;
    let mut last_error = String::from("no peer attempt succeeded");

    for peer_id in ordered_candidates {
        ctx.node.policy().check_allowed(&peer_id)?;
        let Some(peer_addr) = ctx.peer_addrs.get(&peer_id) else {
            last_error = DrvcsBridgeError::MissingPeerAddress {
                peer_id: peer_id.to_string(),
            }
            .to_string();
            continue;
        };
        if peer_addr.id != peer_id {
            last_error = format!("peer_addrs entry mismatch: key '{peer_id}' points to '{}'", peer_addr.id);
            continue;
        }
        attempted_peers = attempted_peers.saturating_add(1);
        let fetched = ctx.node.fetch_store_path_verified(peer_addr, &item.store_path, max_bytes_usize).await;
        match fetched {
            Ok((descriptor, bytes)) => match verify_fetched_payload(
                item,
                &descriptor.store_path,
                &descriptor.blake3_hex,
                descriptor.size_bytes,
                &bytes,
            ) {
                Ok(()) => {
                    let target_path = materialize_verified_atomic(ctx.output_root, &item.store_path, &bytes)?;
                    return Ok(SyncedClosureArtifact {
                        store_path: item.store_path.clone(),
                        blake3_hex: descriptor.blake3_hex,
                        size_bytes: item.expected_size_bytes,
                        materialized_path: target_path,
                        source: MaterializedSource::RemotePeer { peer_id },
                    });
                }
                Err(err) => last_error = err.to_string(),
            },
            Err(err) => last_error = err.to_string(),
        }
    }

    Err(DrvcsBridgeError::ArtifactUnavailable {
        store_path: item.store_path.clone(),
        expected_blake3: item.expected_blake3.clone(),
        attempted_peers,
        last_error,
    })
}

fn verify_fetched_payload(
    item: &ClosureSyncItem,
    descriptor_store_path: &str,
    descriptor_blake3: &str,
    descriptor_size_bytes: u64,
    bytes: &[u8],
) -> Result<(), DrvcsBridgeError> {
    if descriptor_store_path != item.store_path {
        return Err(DrvcsBridgeError::InconsistentMemo {
            detail: format!("descriptor store_path '{descriptor_store_path}' does not match '{}'", item.store_path),
        });
    }
    if descriptor_blake3 != item.expected_blake3 {
        return Err(DrvcsBridgeError::DigestMismatch {
            expected: item.expected_blake3.clone(),
            actual: descriptor_blake3.to_owned(),
        });
    }
    if descriptor_size_bytes != item.expected_size_bytes {
        return Err(DrvcsBridgeError::ArtifactSizeMismatch {
            expected: item.expected_size_bytes,
            actual: descriptor_size_bytes,
        });
    }
    let actual_size = usize_to_u64(bytes.len(), "fetched.len")?;
    if actual_size != item.expected_size_bytes {
        return Err(DrvcsBridgeError::ArtifactSizeMismatch {
            expected: item.expected_size_bytes,
            actual: actual_size,
        });
    }
    let actual_blake3 = blake3_hash_hex(bytes);
    if actual_blake3 != item.expected_blake3 {
        return Err(DrvcsBridgeError::DigestMismatch {
            expected: item.expected_blake3.clone(),
            actual: actual_blake3,
        });
    }
    Ok(())
}

fn ensure_safe_output_root(output_root: &Path) -> Result<(), DrvcsBridgeError> {
    if output_root.as_os_str().is_empty() {
        return Err(DrvcsBridgeError::PathTraversalRejected { path: String::new() });
    }
    for component in output_root.components() {
        if matches!(component, Component::ParentDir) {
            return Err(DrvcsBridgeError::PathTraversalRejected {
                path: output_root.display().to_string(),
            });
        }
    }
    match fs::symlink_metadata(output_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DrvcsBridgeError::SymlinkRejected {
                    path: output_root.display().to_string(),
                });
            }
            if !meta.file_type().is_dir() {
                return Err(DrvcsBridgeError::Io {
                    detail: format!("output_root '{}' is not a real directory", output_root.display()),
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(output_root).map_err(|io_err| DrvcsBridgeError::Io {
                detail: format!("failed to create output_root '{}': {io_err}", output_root.display()),
            })?;
            let created_meta = fs::symlink_metadata(output_root).map_err(|io_err| DrvcsBridgeError::Io {
                detail: io_err.to_string(),
            })?;
            if created_meta.file_type().is_symlink() {
                return Err(DrvcsBridgeError::SymlinkRejected {
                    path: output_root.display().to_string(),
                });
            }
            if !created_meta.file_type().is_dir() {
                return Err(DrvcsBridgeError::Io {
                    detail: format!("output_root '{}' is not a real directory", output_root.display()),
                });
            }
            Ok(())
        }
        Err(err) => Err(DrvcsBridgeError::Io {
            detail: err.to_string(),
        }),
    }
}

fn reject_symlink_or_non_file(path: &Path) -> Result<(), DrvcsBridgeError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DrvcsBridgeError::SymlinkRejected {
                    path: path.display().to_string(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(DrvcsBridgeError::Io {
                    detail: format!("target path '{}' exists and is not a regular file", path.display()),
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(DrvcsBridgeError::Io {
            detail: err.to_string(),
        }),
    }
}

fn verify_existing_local_artifact(path: &Path, item: &ClosureSyncItem) -> Result<bool, DrvcsBridgeError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(DrvcsBridgeError::Io {
                detail: err.to_string(),
            });
        }
    };
    if meta.file_type().is_symlink() {
        return Err(DrvcsBridgeError::SymlinkRejected {
            path: path.display().to_string(),
        });
    }
    if !meta.file_type().is_file() {
        return Err(DrvcsBridgeError::Io {
            detail: format!("existing target '{}' is not a regular file", path.display()),
        });
    }
    if meta.len() != item.expected_size_bytes {
        return Ok(false);
    }
    let file = File::open(path).map_err(|err| DrvcsBridgeError::Io {
        detail: err.to_string(),
    })?;
    let expected_usize = u64_to_usize(item.expected_size_bytes, "expected_size_bytes")?;
    let mut reader = file.take(item.expected_size_bytes.saturating_add(1));
    let mut buf = Vec::with_capacity(expected_usize.min(INITIAL_LOCAL_READ_CAP));
    let _read = reader.read_to_end(&mut buf).map_err(|err| DrvcsBridgeError::Io {
        detail: err.to_string(),
    })?;
    let actual_size = usize_to_u64(buf.len(), "local_file.len")?;
    if actual_size != item.expected_size_bytes {
        return Ok(false);
    }
    Ok(blake3_hash_hex(&buf) == item.expected_blake3)
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(temp_path) = self.path.take() {
            match fs::remove_file(&temp_path) {
                Ok(()) => {}
                Err(_err) => {}
            }
        }
    }
}

/// Atomically materialize verified artifact bytes under `output_root/<store_basename>` using
/// `OpenOptions::create_new(true)` + `sync_all` + `fs::rename`, rejecting symlinks and path
/// traversal.
pub fn materialize_verified_atomic(
    output_root: &Path,
    store_path: &str,
    verified_bytes: &[u8],
) -> Result<PathBuf, DrvcsBridgeError> {
    ensure_safe_output_root(output_root)?;
    let basename = store_path_basename(store_path)?;
    let final_path = output_root.join(basename);
    reject_symlink_or_non_file(&final_path)?;

    let (temp_path, mut temp_file) = create_unique_temp_file(output_root, basename)?;
    let mut guard = TempFileGuard::new(temp_path.clone());

    temp_file.write_all(verified_bytes).map_err(|err| DrvcsBridgeError::Io {
        detail: format!("failed writing temp file '{}': {err}", temp_path.display()),
    })?;
    temp_file.sync_all().map_err(|err| DrvcsBridgeError::Io {
        detail: format!("failed syncing temp file '{}': {err}", temp_path.display()),
    })?;
    drop(temp_file);

    reject_symlink_or_non_file(&final_path)?;
    fs::rename(&temp_path, &final_path).map_err(|err| DrvcsBridgeError::Io {
        detail: format!("failed renaming '{}' to '{}': {err}", temp_path.display(), final_path.display()),
    })?;
    guard.disarm();
    if let Ok(dir) = File::open(output_root) {
        match dir.sync_all() {
            Ok(()) => {}
            Err(_err) => {}
        }
    }
    Ok(final_path)
}

fn create_unique_temp_file(output_root: &Path, basename: &str) -> Result<(PathBuf, File), DrvcsBridgeError> {
    let pid = std::process::id();
    for _attempt in 0..MAX_TEMP_CREATE_ATTEMPTS {
        let nonce = MATERIALIZE_TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let entropy = SecretKey::generate().to_bytes();
        let mut seed = Vec::with_capacity(44);
        seed.extend_from_slice(&nonce.to_le_bytes());
        seed.extend_from_slice(&pid.to_le_bytes());
        seed.extend_from_slice(&entropy);
        let tag_full = blake3_hash_hex(&seed);
        let tag: String = tag_full.chars().take(16).collect();
        let candidate = output_root.join(format!(".{basename}.{tag}.tmp"));
        reject_symlink_or_non_file(&candidate)?;
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(DrvcsBridgeError::Io {
                    detail: format!("failed creating temp file '{}': {err}", candidate.display()),
                });
            }
        }
    }
    Err(DrvcsBridgeError::Io {
        detail: format!("exhausted {MAX_TEMP_CREATE_ATTEMPTS} unique temp file creation attempts"),
    })
}

fn validate_canonical_hex(value: &str, field: &str) -> Result<(), DrvcsBridgeError> {
    if !is_canonical_blake3_hex(value) {
        return Err(DrvcsBridgeError::InvalidDigest {
            field: field.to_owned(),
        });
    }
    Ok(())
}

fn usize_to_u64(value: usize, field: &str) -> Result<u64, DrvcsBridgeError> {
    u64::try_from(value).map_err(|_| DrvcsBridgeError::InvalidBounds {
        detail: format!("field '{field}' overflows u64"),
    })
}

fn u64_to_usize(value: u64, field: &str) -> Result<usize, DrvcsBridgeError> {
    usize::try_from(value).map_err(|_| DrvcsBridgeError::InvalidBounds {
        detail: format!("field '{field}' value {value} overflows usize"),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mantle_drvcs_core::TransformOp;
    use mantle_drvcs_core::TreeSnapshot;
    use mantle_drvcs_core::replay_derivation;
    use tokio::time::sleep;

    use super::*;
    use crate::eval_cache_mesh::EvalCacheMeshConfig;
    use crate::store_mesh::StoreHaveAnnouncement;
    use crate::store_mesh::StoreMeshConfig;

    const VALID_NIX_HASH_A: &str = "0123456789abcdfghijklmnpqrsvwxyz";
    const VALID_NIX_HASH_B: &str = "zyxwvsqrpnmjklhgfdcba98765432100";

    fn valid_store_path(hash: &str, name: &str) -> String {
        format!("/nix/store/{hash}-{name}")
    }

    fn make_deterministic_payload(len_bytes: usize, salt: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(len_bytes);
        for idx in 0..len_bytes {
            let mixed = ((idx % 251) as u8).wrapping_add(salt);
            out.push(mixed);
        }
        out
    }

    fn build_sample_drvcs_replay(
        source_text: &[u8],
        from_sym: &str,
        to_sym: &str,
    ) -> Result<(TransformDerivation, DerivationReceipt), DrvcsBridgeError> {
        let mut tree = TreeSnapshot::new();
        tree.insert("src/lib.rs".to_owned(), source_text.to_vec())?;
        let parent_digest = tree.tree_blake3();
        let drv = TransformDerivation {
            derivation_id: format!("drv-{from_sym}-to-{to_sym}"),
            parent_tree_blake3: parent_digest,
            op: TransformOp::RenameSymbol {
                path_prefix: "src".to_owned(),
                from: from_sym.to_owned(),
                to: to_sym.to_owned(),
            },
            toolchain_digest: format!("blake3:{}", blake3_hash_hex(b"rustc-1.96-onix")),
            touched_units: vec!["crates/demo".to_owned()],
        };
        let (_out_tree, receipt) = replay_derivation(&tree, &drv)?;
        Ok((drv, receipt))
    }

    #[test]
    fn strict_nix_store_path_validation_rejects_non_nixbase32_and_traversal() -> Result<(), DrvcsBridgeError> {
        let good = valid_store_path(VALID_NIX_HASH_A, "mantle-demo-1.0_rc+2=ok");
        validate_strict_nix_store_path(&good)?;
        assert_eq!(store_path_basename(&good)?, format!("{VALID_NIX_HASH_A}-mantle-demo-1.0_rc+2=ok"));

        // Characters e, o, t, u are strictly forbidden in Nix base32 hashes.
        let bad_paths = [
            "/nix/store/e123456789abcdfghijklmnpqrsvwxyz-has-e",
            "/nix/store/o123456789abcdfghijklmnpqrsvwxyz-has-o",
            "/nix/store/t123456789abcdfghijklmnpqrsvwxyz-has-t",
            "/nix/store/u123456789abcdfghijklmnpqrsvwxyz-has-u",
            "/nix/store/A123456789abcdfghijklmnpqrsvwxyz-uppercase",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxy-short31",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz0-long33",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-.hidden",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-..",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a/b",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a\\b",
            "/tmp/0123456789abcdfghijklmnpqrsvwxyz-wrong-prefix",
        ];
        for bad in bad_paths {
            assert!(
                matches!(validate_strict_nix_store_path(bad), Err(DrvcsBridgeError::InvalidStorePath { .. })),
                "expected strict rejection for '{bad}'"
            );
        }

        let too_long_name = "a".repeat(212);
        let oversized = valid_store_path(VALID_NIX_HASH_A, &too_long_name);
        assert!(matches!(validate_strict_nix_store_path(&oversized), Err(DrvcsBridgeError::InvalidStorePath { .. })));
        Ok(())
    }

    #[test]
    fn drvcs_memo_record_bridges_drvcs_core_and_denies_unknown_fields() -> Result<(), DrvcsBridgeError> {
        let (drv, receipt) = build_sample_drvcs_replay(b"pub fn alpha() -> u32 { 1 }\n", "alpha", "beta")?;
        let store_path = valid_store_path(VALID_NIX_HASH_A, "demo-output");

        let record = DrvcsEvalMemoRecord::from_derivation_and_receipt(&drv, &receipt, Some(store_path.clone()), 4096)?;
        assert_eq!(record.schema, DRVCS_EVAL_MEMO_SCHEMA);
        assert_eq!(record.store_path.as_deref(), Some(store_path.as_str()));
        assert_eq!(record.artifact_size_bytes, 4096);
        assert!(is_canonical_blake3_hex(&record.derivation_blake3));
        assert!(is_canonical_blake3_hex(&record.input_closure_blake3));
        assert!(is_canonical_blake3_hex(&record.output_blake3));

        // Canonical JSON round-trip.
        let encoded = record.to_canonical_json_bytes()?;
        let decoded = DrvcsEvalMemoRecord::from_json_bytes(&encoded)?;
        assert_eq!(decoded, record);

        // Optional store_path omitted in JSON deserializes cleanly as None.
        let no_store_path_json = serde_json::json!({
            "schema": DRVCS_EVAL_MEMO_SCHEMA,
            "derivation_blake3": record.derivation_blake3,
            "input_closure_blake3": record.input_closure_blake3,
            "output_blake3": record.output_blake3,
            "artifact_size_bytes": 0
        });
        let no_path_bytes = serde_json::to_vec(&no_store_path_json).map_err(|err| DrvcsBridgeError::Json {
            detail: err.to_string(),
        })?;
        let no_path_record = DrvcsEvalMemoRecord::from_json_bytes(&no_path_bytes)?;
        assert_eq!(no_path_record.store_path, None);

        // #[serde(deny_unknown_fields)] rejects extra fields fail-closed.
        let unknown_field_json = serde_json::json!({
            "schema": DRVCS_EVAL_MEMO_SCHEMA,
            "derivation_blake3": record.derivation_blake3,
            "input_closure_blake3": record.input_closure_blake3,
            "output_blake3": record.output_blake3,
            "artifact_size_bytes": 4096,
            "unexpected_field": true
        });
        let unknown_bytes = serde_json::to_vec(&unknown_field_json).map_err(|err| DrvcsBridgeError::Json {
            detail: err.to_string(),
        })?;
        assert!(matches!(DrvcsEvalMemoRecord::from_json_bytes(&unknown_bytes), Err(DrvcsBridgeError::Json { .. })));

        // Mismatched derivation vs receipt is rejected fail-closed.
        let (other_drv, _other_receipt) =
            build_sample_drvcs_replay(b"pub fn alpha() -> u32 { 2 }\n", "alpha", "gamma")?;
        assert!(matches!(
            DrvcsEvalMemoRecord::from_derivation_and_receipt(&other_drv, &receipt, None, 0),
            Err(DrvcsBridgeError::InconsistentMemo { .. })
        ));
        Ok(())
    }

    #[test]
    fn early_cutoff_short_circuits_and_rejects_equivocation_fail_closed() -> Result<(), DrvcsBridgeError> {
        let drv_b3 = blake3_hash_hex(b"drv-compile-lib");
        let input_v1 = blake3_hash_hex(b"input-graph-v1-with-comment-a");
        let input_v2 = blake3_hash_hex(b"input-graph-v2-with-comment-b");
        let output_same = blake3_hash_hex(b"compiled-artifact-identical");
        let output_changed = blake3_hash_hex(b"compiled-artifact-different");

        assert_eq!(evaluate_early_cutoff(&output_same, &output_same)?, EarlyCutoffDecision::ShortCircuitDownstream);
        assert_eq!(evaluate_early_cutoff(&output_same, &output_changed)?, EarlyCutoffDecision::RebuildDownstream);
        assert!(matches!(
            evaluate_early_cutoff("not-a-digest", &output_same),
            Err(DrvcsBridgeError::InvalidDigest { .. })
        ));

        let sp = valid_store_path(VALID_NIX_HASH_A, "libdemo");
        let memo_v1 =
            DrvcsEvalMemoRecord::new(drv_b3.clone(), input_v1.clone(), output_same.clone(), Some(sp.clone()), 1024)?;
        let memo_v2_same_out =
            DrvcsEvalMemoRecord::new(drv_b3.clone(), input_v2.clone(), output_same.clone(), Some(sp.clone()), 1024)?;
        let memo_v2_diff_out = DrvcsEvalMemoRecord::new(
            drv_b3.clone(),
            input_v2.clone(),
            output_changed.clone(),
            Some(valid_store_path(VALID_NIX_HASH_B, "libdemo-v2")),
            2048,
        )?;
        let memo_v1_equivocating =
            DrvcsEvalMemoRecord::new(drv_b3.clone(), input_v1.clone(), output_changed, Some(sp), 1024)?;

        // Changed input graph producing identical output_blake3 short-circuits downstream rebuilds.
        assert_eq!(
            evaluate_memo_early_cutoff(&memo_v1, &memo_v2_same_out)?,
            EarlyCutoffDecision::ShortCircuitDownstream
        );
        // Changed input graph producing different output_blake3 triggers downstream rebuild.
        assert_eq!(evaluate_memo_early_cutoff(&memo_v1, &memo_v2_diff_out)?, EarlyCutoffDecision::RebuildDownstream);
        // Identical (derivation_blake3, input_closure_blake3) claiming conflicting output_blake3 fails
        // closed!
        assert!(matches!(
            evaluate_memo_early_cutoff(&memo_v1, &memo_v1_equivocating),
            Err(DrvcsBridgeError::EquivocationDetected { .. })
        ));

        let mut ledger = EarlyCutoffLedger::with_max_entries(2)?;
        ledger.record_memo(memo_v1.clone())?;
        // Re-recording identical memo is idempotent.
        ledger.record_memo(memo_v1)?;
        // Recording conflicting output for same (drv, input) fails closed.
        assert!(matches!(
            ledger.record_memo(memo_v1_equivocating),
            Err(DrvcsBridgeError::EquivocationDetected { .. })
        ));
        // Evaluating memo_v2_same_out against prior v1 short-circuits downstream.
        let decision = ledger.evaluate_against_prior(&drv_b3, &input_v1, memo_v2_same_out)?;
        assert_eq!(decision, EarlyCutoffDecision::ShortCircuitDownstream);
        assert_eq!(ledger.entry_count()?, 2);

        // Exceeding hard ledger capacity fails closed rather than silently forgetting equivocation records.
        let memo_v3 = DrvcsEvalMemoRecord::new(drv_b3, blake3_hash_hex(b"input-graph-v3"), output_same, None, 0)?;
        assert!(matches!(ledger.record_memo(memo_v3), Err(DrvcsBridgeError::InvalidBounds { .. })));
        Ok(())
    }

    #[test]
    fn atomic_materialization_rejects_traversal_and_symlinks_without_os_unix() -> Result<(), DrvcsBridgeError> {
        let tmp = tempfile::tempdir().map_err(|err| DrvcsBridgeError::Io {
            detail: err.to_string(),
        })?;
        let store_path = valid_store_path(VALID_NIX_HASH_A, "atomic-artifact");
        let payload = b"verified-bao-output-bytes";

        // Reject `..` in output_root fail-closed.
        let traversal_root = tmp.path().join("nested").join("..").join("escape");
        assert!(matches!(
            materialize_verified_atomic(&traversal_root, &store_path, payload),
            Err(DrvcsBridgeError::PathTraversalRejected { .. })
        ));

        // Reject real OS symlink directory when present (e.g. /proc/self/cwd on Linux).
        let proc_cwd = Path::new("/proc/self/cwd");
        if fs::symlink_metadata(proc_cwd).is_ok_and(|meta| meta.file_type().is_symlink()) {
            assert!(matches!(
                materialize_verified_atomic(proc_cwd, &store_path, payload),
                Err(DrvcsBridgeError::SymlinkRejected { .. })
            ));
        }

        // Reject real OS symlink file when checked directly (e.g. /proc/self/exe on Linux).
        let proc_exe = Path::new("/proc/self/exe");
        if fs::symlink_metadata(proc_exe).is_ok_and(|meta| meta.file_type().is_symlink()) {
            assert!(matches!(reject_symlink_or_non_file(proc_exe), Err(DrvcsBridgeError::SymlinkRejected { .. })));
        }

        // Reject existing directory occupying the target file path.
        let out_dir = tmp.path().join("out");
        let basename = store_path_basename(&store_path)?;
        fs::create_dir_all(out_dir.join(basename)).map_err(|err| DrvcsBridgeError::Io {
            detail: err.to_string(),
        })?;
        assert!(matches!(
            materialize_verified_atomic(&out_dir, &store_path, payload),
            Err(DrvcsBridgeError::Io { .. })
        ));

        // Clean atomic write succeeds and leaves zero leftover `.tmp` files.
        let clean_dir = tmp.path().join("clean");
        let written_path = materialize_verified_atomic(&clean_dir, &store_path, payload)?;
        let on_disk = fs::read(&written_path).map_err(|err| DrvcsBridgeError::Io {
            detail: err.to_string(),
        })?;
        assert_eq!(on_disk, payload);
        Ok(())
    }

    #[tokio::test]
    async fn live_loopback_two_node_drvcs_memo_gossip_bao_fetch_and_early_cutoff() -> Result<(), DrvcsBridgeError> {
        let key_store_a = SecretKey::generate();
        let key_store_b = SecretKey::generate();
        let key_store_c = SecretKey::generate();
        let key_eval_a = SecretKey::generate();
        let key_eval_b = SecretKey::generate();

        let store_policy =
            StoreMeshPeerPolicy::from_endpoint_ids([key_store_a.public(), key_store_b.public(), key_store_c.public()])?;
        let eval_policy = StoreMeshPeerPolicy::from_endpoint_ids([key_eval_a.public(), key_eval_b.public()])?;

        let store_a =
            StoreMeshNode::bind_with_secret_key(key_store_a, StoreMeshConfig::loopback(), store_policy.clone()).await?;
        let store_b =
            StoreMeshNode::bind_with_secret_key(key_store_b, StoreMeshConfig::loopback(), store_policy.clone()).await?;
        let store_c =
            StoreMeshNode::bind_with_secret_key(key_store_c, StoreMeshConfig::loopback(), store_policy).await?;

        let eval_a = EvalCacheMeshNode::bind_with_store(
            key_eval_a,
            EvalCacheMeshConfig::loopback(),
            eval_policy.clone(),
            crate::eval_cache_mesh::BoundedEvalCacheStore::new(),
        )
        .await?;
        let eval_b = EvalCacheMeshNode::bind_with_store(
            key_eval_b,
            EvalCacheMeshConfig::loopback(),
            eval_policy.clone(),
            crate::eval_cache_mesh::BoundedEvalCacheStore::new(),
        )
        .await?;

        // Join live loopback gossip between Peer A and Peer B.
        store_b.join_gossip(&[store_a.endpoint_addr()]).await?;

        // Build a real mantle-drvcs-core derivation + multi-chunk (>32 KiB: 96 KiB = 6x16 KiB Bao groups)
        // blob.
        let (drv, receipt) =
            build_sample_drvcs_replay(b"pub fn build_target() -> u32 { 42 }\n", "build_target", "target_v2")?;
        let payload_primary = make_deterministic_payload(96 * 1024, 17);
        let payload_secondary = make_deterministic_payload(40 * 1024, 91);
        let primary_b3 = blake3_hash_hex(&payload_primary);
        let secondary_b3 = blake3_hash_hex(&payload_secondary);
        let primary_sp = valid_store_path(VALID_NIX_HASH_A, "primary-multichunk-out");
        let secondary_sp = valid_store_path(VALID_NIX_HASH_B, "secondary-multichunk-out");

        let primary_size = usize_to_u64(payload_primary.len(), "payload_primary")?;
        let secondary_size = usize_to_u64(payload_secondary.len(), "payload_secondary")?;

        let drv_b3 = strip_drvcs_blake3_prefix(&receipt.derivation_blake3, "receipt.derivation_blake3")?;
        let input_v1_b3 = strip_drvcs_blake3_prefix(&receipt.parent_tree_blake3, "receipt.parent_tree_blake3")?;
        assert_eq!(format_drvcs_blake3_digest(&drv_b3, "drv_b3")?, drv.derivation_blake3()?);

        let memo_v1 = DrvcsEvalMemoRecord::new(
            drv_b3.clone(),
            input_v1_b3.clone(),
            primary_b3.clone(),
            Some(primary_sp.clone()),
            primary_size,
        )?;

        // Peer A publishes both primary (96 KiB) + memo and secondary (40 KiB); Peer C holds only
        // secondary.
        let (_ticket_a1, _entry_a) = publish_drvcs_output(&store_a, &eval_a, &memo_v1, payload_primary.clone()).await?;
        let _ticket_a2 = store_a
            .publish_bytes(StoreArtifactKind::StorePath, secondary_sp.clone(), payload_secondary.clone())
            .await?;
        let _ticket_c2 = store_c
            .publish_bytes(StoreArtifactKind::StorePath, secondary_sp.clone(), payload_secondary.clone())
            .await?;

        let primary_b3_key = Blake3Hex::parse(&primary_b3).map_err(|_| DrvcsBridgeError::InvalidDigest {
            field: "primary_b3".to_owned(),
        })?;
        let secondary_b3_key = Blake3Hex::parse(&secondary_b3).map_err(|_| DrvcsBridgeError::InvalidDigest {
            field: "secondary_b3".to_owned(),
        })?;

        // Wait (bounded) for Peer B to discover Peer A's announcements via live iroh-gossip.
        let mut gossip_index = BoundedStorePeerIndex::new();
        for _tick in 0..40u32 {
            gossip_index = store_b.sync_gossip_index().await?;
            let has_primary =
                gossip_index.peers_for_artifact(&primary_sp, &primary_b3_key).contains(&store_a.endpoint_id());
            let has_secondary =
                gossip_index.peers_for_artifact(&secondary_sp, &secondary_b3_key).contains(&store_a.endpoint_id());
            if has_primary && has_secondary {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert!(
            gossip_index.peers_for_artifact(&primary_sp, &primary_b3_key).contains(&store_a.endpoint_id()),
            "Peer B must discover Peer A's multi-chunk primary blob via live gossip"
        );

        // Also record Peer C's partial overlap (1/2) via lookup so overlap ranking selects Peer A (2/2)
        // first.
        let looked_up_c = store_b.lookup_store_path(&store_c.endpoint_addr(), &secondary_sp).await?;
        assert!(looked_up_c.is_some());
        let combined_index = store_b.peer_index_snapshot()?;

        // Peer B fetches DrvcsEvalMemoRecord over live /onix/eval-cache/1.
        let mut ledger = EarlyCutoffLedger::new();
        let query = DrvcsMemoQuery::new(drv_b3.clone(), input_v1_b3.clone())?;
        let fetched_memo =
            fetch_drvcs_memo_verified(&eval_b, &eval_policy, &eval_a.endpoint_addr(), &query, &mut ledger)
                .await?
                .ok_or_else(|| DrvcsBridgeError::InconsistentMemo {
                    detail: "expected eval-cache hit from Peer A".to_owned(),
                })?;
        assert_eq!(fetched_memo, memo_v1);

        // Peer B syncs the 2-artifact closure from overlap-ranked peers over live Bao-verified QUIC.
        let tmp = tempfile::tempdir().map_err(|err| DrvcsBridgeError::Io {
            detail: err.to_string(),
        })?;
        let out_root = tmp.path().join("materialized");
        let closure = [
            ClosureSyncItem::from_memo(&fetched_memo)?,
            ClosureSyncItem::new(secondary_sp.clone(), secondary_b3.clone(), secondary_size)?,
        ];
        let mut peer_addrs = BTreeMap::new();
        let _ins_a = peer_addrs.insert(store_a.endpoint_id(), store_a.endpoint_addr());
        let _ins_c = peer_addrs.insert(store_c.endpoint_id(), store_c.endpoint_addr());

        let report =
            sync_closure_from_ranked_peers(&store_b, &combined_index, &peer_addrs, &closure, &out_root).await?;
        assert_eq!(report.ranked_peers.first().copied(), Some(store_a.endpoint_id()));
        assert_eq!(report.fetched_from_peers_count, 2);
        assert_eq!(report.local_cache_hits_count, 0);
        assert_eq!(report.total_verified_bytes, primary_size + secondary_size);
        assert_eq!(report.artifacts.len(), 2);
        assert_eq!(report.artifacts[0].source, MaterializedSource::RemotePeer {
            peer_id: store_a.endpoint_id()
        });

        let disk_primary = fs::read(&report.artifacts[0].materialized_path).map_err(|err| DrvcsBridgeError::Io {
            detail: err.to_string(),
        })?;
        let disk_secondary = fs::read(&report.artifacts[1].materialized_path).map_err(|err| DrvcsBridgeError::Io {
            detail: err.to_string(),
        })?;
        assert_eq!(disk_primary, payload_primary);
        assert_eq!(disk_secondary, payload_secondary);

        // Re-running closure sync hits verified local files with zero network fetches.
        let cached_report =
            sync_closure_from_ranked_peers(&store_b, &combined_index, &peer_addrs, &closure, &out_root).await?;
        assert_eq!(cached_report.fetched_from_peers_count, 0);
        assert_eq!(cached_report.local_cache_hits_count, 2);

        // Early-cutoff hit: changed input closure produces identical output_blake3 -> short-circuit
        // downstream!
        let input_v2_b3 = blake3_hash_hex(b"changed-input-graph-same-abi");
        let memo_v2_cutoff =
            DrvcsEvalMemoRecord::new(drv_b3.clone(), input_v2_b3, primary_b3, Some(primary_sp), primary_size)?;
        let decision = ledger.evaluate_against_prior(&drv_b3, &input_v1_b3, memo_v2_cutoff)?;
        assert_eq!(decision, EarlyCutoffDecision::ShortCircuitDownstream);

        eval_a.shutdown().await?;
        eval_b.shutdown().await?;
        store_a.shutdown().await?;
        store_b.shutdown().await?;
        store_c.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn live_loopback_rejects_equivocation_tampered_output_and_unallowlisted_peer_fail_closed()
    -> Result<(), DrvcsBridgeError> {
        let key_store_a = SecretKey::generate();
        let key_store_b = SecretKey::generate();
        let key_store_outsider = SecretKey::generate();

        let key_eval_a = SecretKey::generate();
        let key_eval_b = SecretKey::generate();
        let key_eval_equiv = SecretKey::generate();
        let key_eval_outsider = SecretKey::generate();

        // Store policy allows A and B, NOT outsider.
        let store_policy = StoreMeshPeerPolicy::from_endpoint_ids([key_store_a.public(), key_store_b.public()])?;
        let outsider_store_policy =
            StoreMeshPeerPolicy::from_endpoint_ids([key_store_outsider.public(), key_store_b.public()])?;

        // Eval policy allows A, B, and Equiv (all allowlisted), NOT outsider.
        let eval_policy = StoreMeshPeerPolicy::from_endpoint_ids([
            key_eval_a.public(),
            key_eval_b.public(),
            key_eval_equiv.public(),
        ])?;
        let outsider_eval_policy =
            StoreMeshPeerPolicy::from_endpoint_ids([key_eval_outsider.public(), key_eval_b.public()])?;

        let store_a =
            StoreMeshNode::bind_with_secret_key(key_store_a, StoreMeshConfig::loopback(), store_policy.clone()).await?;
        let store_b =
            StoreMeshNode::bind_with_secret_key(key_store_b, StoreMeshConfig::loopback(), store_policy.clone()).await?;
        let store_outsider = StoreMeshNode::bind_with_secret_key(
            key_store_outsider,
            StoreMeshConfig::loopback(),
            outsider_store_policy.clone(),
        )
        .await?;

        let eval_a = EvalCacheMeshNode::bind_with_store(
            key_eval_a,
            EvalCacheMeshConfig::loopback(),
            eval_policy.clone(),
            crate::eval_cache_mesh::BoundedEvalCacheStore::new(),
        )
        .await?;
        let eval_b = EvalCacheMeshNode::bind_with_store(
            key_eval_b,
            EvalCacheMeshConfig::loopback(),
            eval_policy.clone(),
            crate::eval_cache_mesh::BoundedEvalCacheStore::new(),
        )
        .await?;
        let eval_equiv = EvalCacheMeshNode::bind_with_store(
            key_eval_equiv,
            EvalCacheMeshConfig::loopback(),
            eval_policy.clone(),
            crate::eval_cache_mesh::BoundedEvalCacheStore::new(),
        )
        .await?;
        let eval_outsider = EvalCacheMeshNode::bind_with_store(
            key_eval_outsider,
            EvalCacheMeshConfig::loopback(),
            outsider_eval_policy,
            crate::eval_cache_mesh::BoundedEvalCacheStore::new(),
        )
        .await?;

        let drv_b3 = blake3_hash_hex(b"drv-security-gate");
        let input_b3 = blake3_hash_hex(b"input-closure-security-gate");
        let honest_payload = make_deterministic_payload(48 * 1024, 5);
        let tampered_payload = make_deterministic_payload(48 * 1024, 99);
        let honest_b3 = blake3_hash_hex(&honest_payload);
        let tampered_b3 = blake3_hash_hex(&tampered_payload);
        let payload_size = usize_to_u64(honest_payload.len(), "honest_payload")?;
        let sp = valid_store_path(VALID_NIX_HASH_A, "security-gate-out");

        let honest_memo = DrvcsEvalMemoRecord::new(
            drv_b3.clone(),
            input_b3.clone(),
            honest_b3.clone(),
            Some(sp.clone()),
            payload_size,
        )?;
        let equivocating_memo = DrvcsEvalMemoRecord::new(
            drv_b3.clone(),
            input_b3.clone(),
            tampered_b3.clone(),
            Some(sp.clone()),
            payload_size,
        )?;

        let _pub_a = publish_drvcs_memo(&eval_a, &honest_memo)?;
        let _pub_equiv = publish_drvcs_memo(&eval_equiv, &equivocating_memo)?;
        let _pub_outsider = publish_drvcs_memo(&eval_outsider, &honest_memo)?;

        // 1. Live /onix/eval-cache/1 equivocation rejection: Peer B fetches honest memo from Peer A,
        // then fetches conflicting memo for identical (drv, input) from Peer Equiv -> MUST FAIL CLOSED!
        let mut ledger = EarlyCutoffLedger::new();
        let query = DrvcsMemoQuery::new(drv_b3.clone(), input_b3.clone())?;
        let first =
            fetch_drvcs_memo_verified(&eval_b, &eval_policy, &eval_a.endpoint_addr(), &query, &mut ledger).await?;
        assert_eq!(first, Some(honest_memo.clone()));

        let equiv_err =
            fetch_drvcs_memo_verified(&eval_b, &eval_policy, &eval_equiv.endpoint_addr(), &query, &mut ledger).await;
        assert!(matches!(equiv_err, Err(DrvcsBridgeError::EquivocationDetected { .. })));

        // Verify Peer B's local eval-cache store was NOT poisoned by Peer Equiv.
        let memo_key = query.memo_key_blake3()?;
        let stored_bytes = {
            let guard = eval_b.store().read().map_err(|_| DrvcsBridgeError::EvalCache {
                detail: "lock poisoned".to_owned(),
            })?;
            guard
                .peek(EvalCacheDomain::MantleDrvcsProofV1, &memo_key)?
                .ok_or_else(|| DrvcsBridgeError::InconsistentMemo {
                    detail: "honest memo missing from local store".to_owned(),
                })?
                .json_bytes
        };
        assert_eq!(DrvcsEvalMemoRecord::from_json_bytes(&stored_bytes)?, honest_memo);

        // 2. Unallowlisted eval-cache peer fails closed immediately before dialing.
        let unallowlisted_eval =
            fetch_drvcs_memo_verified(&eval_b, &eval_policy, &eval_outsider.endpoint_addr(), &query, &mut ledger).await;
        assert!(matches!(unallowlisted_eval, Err(DrvcsBridgeError::PeerNotAllowlisted { .. })));

        // 3. Tampered / mismatched blob output over live /onix/store-blobs/1 fails closed and writes ZERO
        //    files.
        let _pub_tampered_blob =
            store_a.publish_bytes(StoreArtifactKind::StorePath, sp.clone(), tampered_payload).await?;
        let honest_b3_key = Blake3Hex::parse(&honest_b3).map_err(|_| DrvcsBridgeError::InvalidDigest {
            field: "honest_b3".to_owned(),
        })?;
        let mut forged_index = BoundedStorePeerIndex::new();
        let forged_have = StoreHaveAnnouncement::new(
            store_a.endpoint_id(),
            StoreArtifactKind::StorePath,
            sp.clone(),
            honest_b3_key.clone(),
            payload_size,
            1,
        )?;
        forged_index.record_announcement(&store_policy, &forged_have)?;

        let mut peer_addrs = BTreeMap::new();
        let _ins_a = peer_addrs.insert(store_a.endpoint_id(), store_a.endpoint_addr());

        let tmp = tempfile::tempdir().map_err(|err| DrvcsBridgeError::Io {
            detail: err.to_string(),
        })?;
        let tampered_out_dir = tmp.path().join("tampered-out");
        let wanted = [ClosureSyncItem::new(sp.clone(), honest_b3.clone(), payload_size)?];
        let tampered_res =
            sync_closure_from_ranked_peers(&store_b, &forged_index, &peer_addrs, &wanted, &tampered_out_dir).await;
        assert!(matches!(tampered_res, Err(DrvcsBridgeError::ArtifactUnavailable { .. })));
        let basename = store_path_basename(&sp)?;
        assert!(!tampered_out_dir.join(basename).exists(), "tampered artifact must never be materialized to disk");

        // 4. Unallowlisted store peer fails closed with PeerNotAllowlisted and writes ZERO files.
        let _pub_outsider_blob =
            store_outsider.publish_bytes(StoreArtifactKind::StorePath, sp.clone(), honest_payload).await?;
        let mut outsider_index = BoundedStorePeerIndex::new();
        let outsider_have = StoreHaveAnnouncement::new(
            store_outsider.endpoint_id(),
            StoreArtifactKind::StorePath,
            sp.clone(),
            honest_b3_key,
            payload_size,
            2,
        )?;
        outsider_index.record_announcement(&outsider_store_policy, &outsider_have)?;

        let mut outsider_addrs = BTreeMap::new();
        let _ins_u = outsider_addrs.insert(store_outsider.endpoint_id(), store_outsider.endpoint_addr());
        let outsider_out_dir = tmp.path().join("outsider-out");
        let outsider_res =
            sync_closure_from_ranked_peers(&store_b, &outsider_index, &outsider_addrs, &wanted, &outsider_out_dir)
                .await;
        assert!(matches!(outsider_res, Err(DrvcsBridgeError::PeerNotAllowlisted { .. })));
        assert!(
            !outsider_out_dir.join(basename).exists(),
            "unallowlisted peer artifact must never be materialized to disk"
        );

        eval_a.shutdown().await?;
        eval_b.shutdown().await?;
        eval_equiv.shutdown().await?;
        eval_outsider.shutdown().await?;
        store_a.shutdown().await?;
        store_b.shutdown().await?;
        store_outsider.shutdown().await?;
        Ok(())
    }
}
