#![forbid(unsafe_code)]

//! Pure `#![no_std]` RFC-6962-style **Append-Only Merkle Reproducibility Transparency Log**
//! (`mantle.merkle-repro-ledger.v1`).
//!
//! Uses BLAKE3 with strict cryptographic domain separation to eliminate all
//! second-preimage ambiguity between leaves, interior nodes, and empty trees:
//!
//! - Leaf digest:     `BLAKE3(0x00 || canonical_entry_bytes)`
//! - Interior digest: `BLAKE3(0x01 || left_digest || right_digest)`
//! - Empty root:      `BLAKE3(0x02 || b"mantle.merkle-repro-ledger.empty.v1")`
//!
//! Every inclusion proof (`O(log N)`) and append-only consistency proof (`O(log N)`)
//! mints a linear, non-forgeable witness ([`VerifiedLedgerInclusion`] or
//! [`VerifiedLedgerConsistency`]) ONLY after all structural, length, and
//! constant-time cryptographic digest invariants pass fail-closed.
//!
//! # Unforgeability Invariants (`VerifiedLedgerInclusion` & `VerifiedLedgerConsistency`)
//!
//! 1. Direct struct-literal forgery of `VerifiedLedgerInclusion` is rejected (private fields):
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerInclusion;
//! let _forged = VerifiedLedgerInclusion {
//!     schema: "mantle.merkle-repro-ledger.v1",
//!     leaf_index: 0,
//!     tree_size: 1,
//!     leaf_digest: [0u8; 32],
//!     root_digest: [0u8; 32],
//!     proof_depth: 0,
//! };
//! ```
//!
//! 2. `Default` construction of `VerifiedLedgerInclusion` is rejected:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerInclusion;
//! let _forged = VerifiedLedgerInclusion::default();
//! ```
//!
//! 3. Linear ownership: `Clone` is not implemented for `VerifiedLedgerInclusion`:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerInclusion;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedLedgerInclusion>();
//! ```
//!
//! 4. Linear ownership: `Copy` is not implemented for `VerifiedLedgerInclusion`:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerInclusion;
//! fn require_copy<T: Copy>() {}
//! require_copy::<VerifiedLedgerInclusion>();
//! ```
//!
//! 5. Deserialization forgery of `VerifiedLedgerInclusion` is rejected:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerInclusion;
//! let _forged: VerifiedLedgerInclusion = serde_json::from_str("{}").unwrap();
//! ```
//!
//! 6. No forgeable `pub fn new` constructor exists on `VerifiedLedgerInclusion`:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerInclusion;
//! let _forged = VerifiedLedgerInclusion::new();
//! ```
//!
//! 7. Direct struct-literal forgery of `VerifiedLedgerConsistency` is rejected (private fields):
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerConsistency;
//! let _forged = VerifiedLedgerConsistency {
//!     schema: "mantle.merkle-repro-ledger.v1",
//!     old_size: 1,
//!     new_size: 2,
//!     old_root: [0u8; 32],
//!     new_root: [0u8; 32],
//!     proof_nodes: 1,
//! };
//! ```
//!
//! 8. Linear ownership: `Clone` is not implemented for `VerifiedLedgerConsistency`:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerConsistency;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedLedgerConsistency>();
//! ```
//!
//! 9. Linear ownership: `Copy` is not implemented for `VerifiedLedgerConsistency`:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerConsistency;
//! fn require_copy<T: Copy>() {}
//! require_copy::<VerifiedLedgerConsistency>();
//! ```
//!
//! 10. Deserialization and `Default` forgery of `VerifiedLedgerConsistency` are rejected:
//! ```compile_fail
//! use crunch_attestation_core::merkle_repro_ledger::VerifiedLedgerConsistency;
//! let _forged: VerifiedLedgerConsistency = serde_json::from_str("{}").unwrap();
//! ```

use alloc::string::String;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

/// Canonical schema identifier for Mantle's append-only Merkle reproducibility ledger.
pub const MERKLE_REPRO_LEDGER_SCHEMA_V1: &str = "mantle.merkle-repro-ledger.v1";

/// RFC-6962 domain separation prefix byte for leaf preimages (`0x00 || entry`).
pub const LEAF_DOMAIN_PREFIX: u8 = 0x00;

/// RFC-6962 domain separation prefix byte for interior node preimages (`0x01 || left || right`).
pub const NODE_DOMAIN_PREFIX: u8 = 0x01;

/// Domain separation prefix byte for the empty tree root (`0x02 || domain`).
pub const EMPTY_TREE_DOMAIN_PREFIX: u8 = 0x02;

/// Canonical entry-encoding domain header embedded inside every leaf payload.
pub const MERKLE_ENTRY_DOMAIN_V1: &[u8] = b"mantle.merkle-repro-ledger.entry.v1\0";

/// Domain label for the canonical empty-tree root.
pub const MERKLE_EMPTY_ROOT_DOMAIN_V1: &[u8] = b"mantle.merkle-repro-ledger.empty.v1";

/// Byte width of every BLAKE3 digest stored in the ledger.
pub const MERKLE_DIGEST_BYTES: usize = 32;

/// Maximum number of proof sibling hashes accepted in any 64-bit Merkle tree proof.
pub const MAX_MERKLE_PROOF_NODES: usize = 64;

/// Maximum number of entries supported by an in-memory [`MerkleReproLedger`].
pub const MAX_MERKLE_LEDGER_ENTRIES: u64 = 1 << 30;

const _: () = assert!(LEAF_DOMAIN_PREFIX != NODE_DOMAIN_PREFIX);
const _: () = assert!(LEAF_DOMAIN_PREFIX != EMPTY_TREE_DOMAIN_PREFIX);
const _: () = assert!(NODE_DOMAIN_PREFIX != EMPTY_TREE_DOMAIN_PREFIX);
const _: () = assert!(MERKLE_DIGEST_BYTES == 32);
const _: () = assert!(MAX_MERKLE_PROOF_NODES == 64);

/// Raw 32-byte BLAKE3 digest in the reproducibility ledger.
pub type LedgerDigest = [u8; MERKLE_DIGEST_BYTES];

/// Classification of the reproducibility witness recorded in a ledger leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LedgerWitnessKind {
    CanonicalTree,
    PureArtifact,
    BitReproducibleBuild,
    CrossOsQuorum,
    DeterministicWasi,
    SelfHostedDdc,
}

impl LedgerWitnessKind {
    /// Stable lowercase identifier for diagnostics and telemetry.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CanonicalTree => "canonical-tree",
            Self::PureArtifact => "pure-artifact",
            Self::BitReproducibleBuild => "bit-reproducible-build",
            Self::CrossOsQuorum => "cross-os-quorum",
            Self::DeterministicWasi => "deterministic-wasi",
            Self::SelfHostedDdc => "self-hosted-ddc",
        }
    }

    /// Stable domain-encoding tag byte committed into the leaf payload.
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::CanonicalTree => 0x01,
            Self::PureArtifact => 0x02,
            Self::BitReproducibleBuild => 0x03,
            Self::CrossOsQuorum => 0x04,
            Self::DeterministicWasi => 0x05,
            Self::SelfHostedDdc => 0x06,
        }
    }
}

impl fmt::Display for LedgerWitnessKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical reproducibility entry appended as a leaf to [`MerkleReproLedger`].
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReproLedgerEntry {
    #[serde(with = "bytes_32_hex")]
    pub artifact_digest: LedgerDigest,
    #[serde(with = "bytes_32_hex")]
    pub input_tree_digest: LedgerDigest,
    #[serde(with = "bytes_32_hex")]
    pub build_policy_digest: LedgerDigest,
    #[serde(with = "bytes_32_hex")]
    pub os_quorum_digest: LedgerDigest,
    pub witness_kind: LedgerWitnessKind,
}

impl ReproLedgerEntry {
    /// Validate that no cryptographic digest field is all-zero.
    pub fn validate(&self) -> Result<(), LedgerError> {
        let zero = [0u8; MERKLE_DIGEST_BYTES];
        if ct_eq_32(&self.artifact_digest, &zero) {
            return Err(LedgerError::AllZeroDigestRejected {
                field: "artifact_digest",
            });
        }
        if ct_eq_32(&self.input_tree_digest, &zero) {
            return Err(LedgerError::AllZeroDigestRejected {
                field: "input_tree_digest",
            });
        }
        if ct_eq_32(&self.build_policy_digest, &zero) {
            return Err(LedgerError::AllZeroDigestRejected {
                field: "build_policy_digest",
            });
        }
        if ct_eq_32(&self.os_quorum_digest, &zero) {
            return Err(LedgerError::AllZeroDigestRejected {
                field: "os_quorum_digest",
            });
        }
        Ok(())
    }

    /// Deterministically serialize this entry into fixed-width canonical bytes.
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let capacity = MERKLE_ENTRY_DOMAIN_V1.len() + (MERKLE_DIGEST_BYTES * 4) + 1;
        let mut out = Vec::with_capacity(capacity);
        out.extend_from_slice(MERKLE_ENTRY_DOMAIN_V1);
        out.extend_from_slice(&self.artifact_digest);
        out.extend_from_slice(&self.input_tree_digest);
        out.extend_from_slice(&self.build_policy_digest);
        out.extend_from_slice(&self.os_quorum_digest);
        out.push(self.witness_kind.tag_byte());
        out
    }

    /// Compute the domain-separated leaf digest `BLAKE3(0x00 || canonical_bytes)`.
    #[must_use]
    pub fn leaf_digest(&self) -> LedgerDigest {
        hash_leaf(self)
    }
}

/// Signed/auditable Merkle tree head snapshot (`tree_size`, `root_digest`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeHead {
    pub schema: String,
    pub tree_size: u64,
    #[serde(with = "bytes_32_hex")]
    pub root_digest: LedgerDigest,
}

/// `O(log N)` RFC-6962 Merkle inclusion (audit) proof for a leaf at `leaf_index`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MerkleInclusionProof {
    pub leaf_index: u64,
    pub tree_size: u64,
    #[serde(with = "vec_bytes_32_hex")]
    pub audit_path: Vec<LedgerDigest>,
}

/// `O(log N)` RFC-6962 append-only prefix consistency proof from `old_size` to `new_size`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MerkleConsistencyProof {
    pub old_size: u64,
    pub new_size: u64,
    #[serde(with = "vec_bytes_32_hex")]
    pub consistency_path: Vec<LedgerDigest>,
}

/// Fail-closed error taxonomy for Merkle transparency log construction and proof verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LedgerError {
    EmptyTree,
    LeafIndexOutOfBounds {
        leaf_index: u64,
        tree_size: u64,
    },
    InvalidTreeSizeRange {
        old_size: u64,
        new_size: u64,
    },
    ProofMetadataMismatch {
        expected_old_size: u64,
        expected_new_size: u64,
        proof_old_size: u64,
        proof_new_size: u64,
    },
    ProofTooLong {
        len: usize,
        max: usize,
    },
    ProofLengthMismatch {
        reason: &'static str,
    },
    InclusionRootMismatch {
        computed: LedgerDigest,
        expected: LedgerDigest,
    },
    ConsistencyOldRootMismatch {
        computed: LedgerDigest,
        expected: LedgerDigest,
    },
    ConsistencyNewRootMismatch {
        computed: LedgerDigest,
        expected: LedgerDigest,
    },
    LedgerCapacityExceeded {
        max_entries: u64,
    },
    AllZeroDigestRejected {
        field: &'static str,
    },
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTree => f.write_str("merkle ledger is empty"),
            Self::LeafIndexOutOfBounds { leaf_index, tree_size } => {
                write!(f, "leaf index {leaf_index} out of bounds for tree size {tree_size}")
            }
            Self::InvalidTreeSizeRange { old_size, new_size } => {
                write!(f, "invalid consistency tree size range: old_size={old_size}, new_size={new_size}")
            }
            Self::ProofMetadataMismatch {
                expected_old_size,
                expected_new_size,
                proof_old_size,
                proof_new_size,
            } => write!(
                f,
                "consistency proof sizes ({proof_old_size}..{proof_new_size}) do not match expected ({expected_old_size}..{expected_new_size})"
            ),
            Self::ProofTooLong { len, max } => {
                write!(f, "merkle proof contains {len} nodes, exceeding maximum {max}")
            }
            Self::ProofLengthMismatch { reason } => write!(f, "merkle proof length mismatch: {reason}"),
            Self::InclusionRootMismatch { .. } => {
                f.write_str("inclusion proof root digest does not match expected tree root")
            }
            Self::ConsistencyOldRootMismatch { .. } => {
                f.write_str("consistency proof old root digest does not match expected historical root")
            }
            Self::ConsistencyNewRootMismatch { .. } => {
                f.write_str("consistency proof new root digest does not match expected target root")
            }
            Self::LedgerCapacityExceeded { max_entries } => {
                write!(f, "merkle ledger capacity exceeded (max {max_entries} entries)")
            }
            Self::AllZeroDigestRejected { field } => {
                write!(f, "ledger entry digest field '{field}' must not be all-zero")
            }
        }
    }
}

impl Error for LedgerError {}

/// Linear, non-forgeable witness proving that a specific [`ReproLedgerEntry`] is
/// cryptographically included at `leaf_index` under `root_digest` in a tree of `tree_size`.
///
/// All fields are strictly private. Neither `Clone`, `Copy`, `Default`, `Deserialize`,
/// nor any `pub fn new` constructor exists; the sole minting path is
/// [`verify_inclusion_proof`].
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedLedgerInclusion {
    schema: &'static str,
    leaf_index: u64,
    tree_size: u64,
    #[serde(with = "bytes_32_hex")]
    leaf_digest: LedgerDigest,
    #[serde(with = "bytes_32_hex")]
    root_digest: LedgerDigest,
    proof_depth: usize,
}

impl VerifiedLedgerInclusion {
    #[must_use]
    pub const fn schema(&self) -> &'static str {
        self.schema
    }

    #[must_use]
    pub const fn leaf_index(&self) -> u64 {
        self.leaf_index
    }

    #[must_use]
    pub const fn tree_size(&self) -> u64 {
        self.tree_size
    }

    #[must_use]
    pub const fn leaf_digest(&self) -> &LedgerDigest {
        &self.leaf_digest
    }

    #[must_use]
    pub const fn root_digest(&self) -> &LedgerDigest {
        &self.root_digest
    }

    #[must_use]
    pub const fn proof_depth(&self) -> usize {
        self.proof_depth
    }
}

/// Linear, non-forgeable witness proving that `(old_size, old_root)` is an exact,
/// unrewritten append-only prefix of `(new_size, new_root)`.
///
/// All fields are strictly private. Neither `Clone`, `Copy`, `Default`, `Deserialize`,
/// nor any `pub fn new` constructor exists; the sole minting path is
/// [`verify_consistency_proof`].
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedLedgerConsistency {
    schema: &'static str,
    old_size: u64,
    new_size: u64,
    #[serde(with = "bytes_32_hex")]
    old_root: LedgerDigest,
    #[serde(with = "bytes_32_hex")]
    new_root: LedgerDigest,
    proof_nodes: usize,
}

impl VerifiedLedgerConsistency {
    #[must_use]
    pub const fn schema(&self) -> &'static str {
        self.schema
    }

    #[must_use]
    pub const fn old_size(&self) -> u64 {
        self.old_size
    }

    #[must_use]
    pub const fn new_size(&self) -> u64 {
        self.new_size
    }

    #[must_use]
    pub const fn old_root(&self) -> &LedgerDigest {
        &self.old_root
    }

    #[must_use]
    pub const fn new_root(&self) -> &LedgerDigest {
        &self.new_root
    }

    #[must_use]
    pub const fn proof_nodes(&self) -> usize {
        self.proof_nodes
    }
}

/// Constant-time 32-byte digest comparison (zero early-exit branches).
#[must_use]
pub fn ct_eq_32(left: &LedgerDigest, right: &LedgerDigest) -> bool {
    let mut diff = 0u8;
    let mut i = 0usize;
    while i < MERKLE_DIGEST_BYTES {
        diff |= left[i] ^ right[i];
        i += 1;
    }
    diff == 0
}

/// Construct the domain-separated leaf preimage (`0x00 || payload`).
#[must_use]
pub fn leaf_preimage(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + payload.len());
    out.push(LEAF_DOMAIN_PREFIX);
    out.extend_from_slice(payload);
    out
}

/// Construct the domain-separated interior node preimage (`0x01 || left || right`).
#[must_use]
pub fn interior_preimage(left: &LedgerDigest, right: &LedgerDigest) -> [u8; 1 + MERKLE_DIGEST_BYTES * 2] {
    let mut out = [0u8; 1 + MERKLE_DIGEST_BYTES * 2];
    out[0] = NODE_DOMAIN_PREFIX;
    out[1..33].copy_from_slice(left);
    out[33..65].copy_from_slice(right);
    out
}

/// Hash raw leaf bytes with strict leaf domain prefix: `BLAKE3(0x00 || entry_bytes)`.
#[must_use]
pub fn hash_leaf_bytes(entry_bytes: &[u8]) -> LedgerDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&[LEAF_DOMAIN_PREFIX]);
    hasher.update(entry_bytes);
    *hasher.finalize().as_bytes()
}

/// Hash a [`ReproLedgerEntry`] with strict leaf domain prefix: `BLAKE3(0x00 || canonical_bytes)`.
#[must_use]
pub fn hash_leaf(entry: &ReproLedgerEntry) -> LedgerDigest {
    hash_leaf_bytes(&entry.canonical_bytes())
}

/// Hash two child digests with strict interior domain prefix: `BLAKE3(0x01 || left || right)`.
#[must_use]
pub fn hash_interior(left: &LedgerDigest, right: &LedgerDigest) -> LedgerDigest {
    let preimage = interior_preimage(left, right);
    *blake3::hash(&preimage).as_bytes()
}

/// Canonical domain-separated digest for an empty Merkle ledger (`tree_size == 0`).
#[must_use]
pub fn empty_tree_root() -> LedgerDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&[EMPTY_TREE_DOMAIN_PREFIX]);
    hasher.update(MERKLE_EMPTY_ROOT_DOMAIN_V1);
    *hasher.finalize().as_bytes()
}

/// Compute the largest power of two strictly less than `n` (requires `n >= 2`).
#[must_use]
pub const fn largest_power_of_two_less_than(n: u64) -> u64 {
    if n <= 1 {
        return 0;
    }
    1u64 << (63 - (n - 1).leading_zeros())
}

/// Compute RFC-6962 `MTH(leaves)` deterministically over a slice of leaf digests.
#[must_use]
pub fn compute_merkle_root_from_leaves(leaves: &[LedgerDigest]) -> LedgerDigest {
    match leaves {
        [] => empty_tree_root(),
        [only] => *only,
        many => {
            let n = many.len() as u64;
            let k_u64 = largest_power_of_two_less_than(n);
            let Ok(k) = usize::try_from(k_u64) else {
                return empty_tree_root();
            };
            let (left_slice, right_slice) = many.split_at(k);
            let left = compute_merkle_root_from_leaves(left_slice);
            let right = compute_merkle_root_from_leaves(right_slice);
            hash_interior(&left, &right)
        }
    }
}

fn build_audit_path(leaf_index: usize, leaves: &[LedgerDigest], out: &mut Vec<LedgerDigest>) {
    if leaves.len() <= 1 {
        return;
    }
    let k_u64 = largest_power_of_two_less_than(leaves.len() as u64);
    let Ok(k) = usize::try_from(k_u64) else {
        return;
    };
    let (left_slice, right_slice) = leaves.split_at(k);
    if leaf_index < k {
        build_audit_path(leaf_index, left_slice, out);
        out.push(compute_merkle_root_from_leaves(right_slice));
    } else {
        build_audit_path(leaf_index - k, right_slice, out);
        out.push(compute_merkle_root_from_leaves(left_slice));
    }
}

fn build_consistency_subproof(
    old_size: usize,
    leaves: &[LedgerDigest],
    complete_subtree: bool,
    out: &mut Vec<LedgerDigest>,
) {
    let new_size = leaves.len();
    if old_size == new_size {
        if !complete_subtree {
            out.push(compute_merkle_root_from_leaves(leaves));
        }
        return;
    }
    let k_u64 = largest_power_of_two_less_than(new_size as u64);
    let Ok(k) = usize::try_from(k_u64) else {
        return;
    };
    let (left_slice, right_slice) = leaves.split_at(k);
    if old_size <= k {
        build_consistency_subproof(old_size, left_slice, complete_subtree, out);
        out.push(compute_merkle_root_from_leaves(right_slice));
    } else {
        build_consistency_subproof(old_size - k, right_slice, false, out);
        out.push(compute_merkle_root_from_leaves(left_slice));
    }
}

/// Append-only RFC-6962-style Merkle transparency log of [`ReproLedgerEntry`] records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MerkleReproLedger {
    entries: Vec<ReproLedgerEntry>,
    leaf_digests: Vec<LedgerDigest>,
}

impl MerkleReproLedger {
    /// Construct an empty append-only transparency log.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            entries: Vec::new(),
            leaf_digests: Vec::new(),
        }
    }

    /// Number of entries currently committed in the log (`tree_size`).
    #[must_use]
    pub fn tree_size(&self) -> u64 {
        self.leaf_digests.len() as u64
    }

    /// Returns `true` when the log contains zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.leaf_digests.is_empty()
    }

    /// Borrow all committed entries in append order.
    #[must_use]
    pub fn entries(&self) -> &[ReproLedgerEntry] {
        &self.entries
    }

    /// Borrow all precomputed domain-separated leaf digests in append order.
    #[must_use]
    pub fn leaf_digests(&self) -> &[LedgerDigest] {
        &self.leaf_digests
    }

    /// Append a validated [`ReproLedgerEntry`] and return its assigned 0-based leaf index.
    pub fn append(&mut self, entry: ReproLedgerEntry) -> Result<u64, LedgerError> {
        entry.validate()?;
        let current_len = self.tree_size();
        if current_len >= MAX_MERKLE_LEDGER_ENTRIES {
            return Err(LedgerError::LedgerCapacityExceeded {
                max_entries: MAX_MERKLE_LEDGER_ENTRIES,
            });
        }
        let leaf_digest = hash_leaf(&entry);
        self.entries.push(entry);
        self.leaf_digests.push(leaf_digest);
        Ok(current_len)
    }

    /// Compute the deterministic root digest for the current log state.
    #[must_use]
    pub fn root_digest(&self) -> LedgerDigest {
        compute_merkle_root_from_leaves(&self.leaf_digests)
    }

    /// Compute the deterministic root digest for an arbitrary historical prefix `0..prefix_size`.
    pub fn root_digest_at(&self, prefix_size: u64) -> Result<LedgerDigest, LedgerError> {
        if prefix_size > self.tree_size() {
            return Err(LedgerError::InvalidTreeSizeRange {
                old_size: prefix_size,
                new_size: self.tree_size(),
            });
        }
        let Ok(prefix_usize) = usize::try_from(prefix_size) else {
            return Err(LedgerError::InvalidTreeSizeRange {
                old_size: prefix_size,
                new_size: self.tree_size(),
            });
        };
        Ok(compute_merkle_root_from_leaves(&self.leaf_digests[..prefix_usize]))
    }

    /// Snapshot the current [`TreeHead`] (`schema`, `tree_size`, `root_digest`).
    #[must_use]
    pub fn tree_head(&self) -> TreeHead {
        TreeHead {
            schema: String::from(MERKLE_REPRO_LEDGER_SCHEMA_V1),
            tree_size: self.tree_size(),
            root_digest: self.root_digest(),
        }
    }

    /// Generate an `O(log N)` inclusion proof for the entry at `index`.
    pub fn generate_inclusion_proof(&self, index: u64) -> Result<MerkleInclusionProof, LedgerError> {
        let size = self.tree_size();
        if size == 0 {
            return Err(LedgerError::EmptyTree);
        }
        if index >= size {
            return Err(LedgerError::LeafIndexOutOfBounds {
                leaf_index: index,
                tree_size: size,
            });
        }
        let Ok(index_usize) = usize::try_from(index) else {
            return Err(LedgerError::LeafIndexOutOfBounds {
                leaf_index: index,
                tree_size: size,
            });
        };
        let mut audit_path = Vec::new();
        build_audit_path(index_usize, &self.leaf_digests, &mut audit_path);
        Ok(MerkleInclusionProof {
            leaf_index: index,
            tree_size: size,
            audit_path,
        })
    }

    /// Generate an `O(log N)` append-only consistency proof from historical `old_size` to current
    /// `tree_size`.
    pub fn generate_consistency_proof(&self, old_size: u64) -> Result<MerkleConsistencyProof, LedgerError> {
        let new_size = self.tree_size();
        if old_size == 0 || old_size > new_size {
            return Err(LedgerError::InvalidTreeSizeRange { old_size, new_size });
        }
        let Ok(old_usize) = usize::try_from(old_size) else {
            return Err(LedgerError::InvalidTreeSizeRange { old_size, new_size });
        };
        let mut consistency_path = Vec::new();
        build_consistency_subproof(old_usize, &self.leaf_digests, true, &mut consistency_path);
        Ok(MerkleConsistencyProof {
            old_size,
            new_size,
            consistency_path,
        })
    }

    /// Generate an `O(log N)` consistency proof between any two committed prefix sizes `1 <=
    /// old_size <= new_size <= tree_size`.
    pub fn generate_consistency_proof_between(
        &self,
        old_size: u64,
        new_size: u64,
    ) -> Result<MerkleConsistencyProof, LedgerError> {
        if old_size == 0 || old_size > new_size || new_size > self.tree_size() {
            return Err(LedgerError::InvalidTreeSizeRange { old_size, new_size });
        }
        let (Ok(old_usize), Ok(new_usize)) = (usize::try_from(old_size), usize::try_from(new_size)) else {
            return Err(LedgerError::InvalidTreeSizeRange { old_size, new_size });
        };
        let mut consistency_path = Vec::new();
        build_consistency_subproof(old_usize, &self.leaf_digests[..new_usize], true, &mut consistency_path);
        Ok(MerkleConsistencyProof {
            old_size,
            new_size,
            consistency_path,
        })
    }
}

/// Fail-closed RFC-9162 §2.1.3.2 inclusion proof verifier.
///
/// Recomputes the Merkle root from `hash_leaf(entry)` and `proof.audit_path`,
/// verifying exact path length and constant-time equality with `expected_root`
/// before minting the linear [`VerifiedLedgerInclusion`] witness.
pub fn verify_inclusion_proof(
    entry: &ReproLedgerEntry,
    proof: &MerkleInclusionProof,
    expected_root: &LedgerDigest,
) -> Result<VerifiedLedgerInclusion, LedgerError> {
    entry.validate()?;
    let leaf_digest = hash_leaf(entry);
    verify_inclusion_proof_for_leaf_digest(&leaf_digest, proof, expected_root)
}

/// Internal/low-level inclusion verifier over a pre-hashed leaf digest.
///
/// Exposed for cryptographic adversarial testing (e.g., verifying that leaf-as-interior
/// second-preimage spoofing cannot verify against a domain-separated root).
pub fn verify_inclusion_proof_for_leaf_digest(
    leaf_digest: &LedgerDigest,
    proof: &MerkleInclusionProof,
    expected_root: &LedgerDigest,
) -> Result<VerifiedLedgerInclusion, LedgerError> {
    if proof.tree_size == 0 {
        return Err(LedgerError::EmptyTree);
    }
    if proof.leaf_index >= proof.tree_size {
        return Err(LedgerError::LeafIndexOutOfBounds {
            leaf_index: proof.leaf_index,
            tree_size: proof.tree_size,
        });
    }
    if proof.audit_path.len() > MAX_MERKLE_PROOF_NODES {
        return Err(LedgerError::ProofTooLong {
            len: proof.audit_path.len(),
            max: MAX_MERKLE_PROOF_NODES,
        });
    }

    let mut fn_idx = proof.leaf_index;
    let mut sn_idx = proof.tree_size - 1;
    let mut current = *leaf_digest;

    for sibling in &proof.audit_path {
        if sn_idx == 0 {
            return Err(LedgerError::ProofLengthMismatch {
                reason: "inclusion proof contains trailing sibling nodes after reaching root",
            });
        }
        if (fn_idx & 1) == 1 || fn_idx == sn_idx {
            current = hash_interior(sibling, &current);
            while fn_idx != 0 && (fn_idx & 1) == 0 {
                fn_idx >>= 1;
                sn_idx >>= 1;
            }
        } else {
            current = hash_interior(&current, sibling);
        }
        fn_idx >>= 1;
        sn_idx >>= 1;
    }

    if sn_idx != 0 {
        return Err(LedgerError::ProofLengthMismatch {
            reason: "inclusion proof terminated before reaching tree root",
        });
    }

    if !ct_eq_32(&current, expected_root) {
        return Err(LedgerError::InclusionRootMismatch {
            computed: current,
            expected: *expected_root,
        });
    }

    Ok(VerifiedLedgerInclusion {
        schema: MERKLE_REPRO_LEDGER_SCHEMA_V1,
        leaf_index: proof.leaf_index,
        tree_size: proof.tree_size,
        leaf_digest: *leaf_digest,
        root_digest: current,
        proof_depth: proof.audit_path.len(),
    })
}

/// Fail-closed RFC-9162 §2.1.4.2 append-only prefix consistency proof verifier.
///
/// Cryptographically proves that `(old_size, old_root)` is an exact historical prefix
/// of `(new_size, new_root)`, rejecting rollbacks, history rewrites, truncated/overlong
/// proofs, and split-view root forgeries before minting [`VerifiedLedgerConsistency`].
pub fn verify_consistency_proof(
    old_root: &LedgerDigest,
    old_size: u64,
    new_root: &LedgerDigest,
    new_size: u64,
    proof: &MerkleConsistencyProof,
) -> Result<VerifiedLedgerConsistency, LedgerError> {
    if old_size == 0 || old_size > new_size {
        return Err(LedgerError::InvalidTreeSizeRange { old_size, new_size });
    }
    if proof.old_size != old_size || proof.new_size != new_size {
        return Err(LedgerError::ProofMetadataMismatch {
            expected_old_size: old_size,
            expected_new_size: new_size,
            proof_old_size: proof.old_size,
            proof_new_size: proof.new_size,
        });
    }
    if proof.consistency_path.len() > MAX_MERKLE_PROOF_NODES {
        return Err(LedgerError::ProofTooLong {
            len: proof.consistency_path.len(),
            max: MAX_MERKLE_PROOF_NODES,
        });
    }

    if old_size == new_size {
        if !proof.consistency_path.is_empty() {
            return Err(LedgerError::ProofLengthMismatch {
                reason: "identity consistency proof (old_size == new_size) must be empty",
            });
        }
        if !ct_eq_32(old_root, new_root) {
            return Err(LedgerError::ConsistencyNewRootMismatch {
                computed: *old_root,
                expected: *new_root,
            });
        }
        return Ok(VerifiedLedgerConsistency {
            schema: MERKLE_REPRO_LEDGER_SCHEMA_V1,
            old_size,
            new_size,
            old_root: *old_root,
            new_root: *new_root,
            proof_nodes: 0,
        });
    }

    let Some((first_node, tail_nodes)) = proof.consistency_path.split_first() else {
        return Err(LedgerError::ProofLengthMismatch {
            reason: "strictly growing consistency proof cannot be empty",
        });
    };

    let mut fn_idx = old_size - 1;
    let mut sn_idx = new_size - 1;
    while (fn_idx & 1) == 1 {
        fn_idx >>= 1;
        sn_idx >>= 1;
    }

    let (mut fr, mut sr, remaining_nodes): (LedgerDigest, LedgerDigest, &[LedgerDigest]) = if old_size.is_power_of_two()
    {
        (*old_root, *old_root, proof.consistency_path.as_slice())
    } else {
        (*first_node, *first_node, tail_nodes)
    };

    for node in remaining_nodes {
        if sn_idx == 0 {
            return Err(LedgerError::ProofLengthMismatch {
                reason: "consistency proof contains trailing nodes after reaching root",
            });
        }
        if (fn_idx & 1) == 1 || fn_idx == sn_idx {
            fr = hash_interior(node, &fr);
            sr = hash_interior(node, &sr);
            while fn_idx != 0 && (fn_idx & 1) == 0 {
                fn_idx >>= 1;
                sn_idx >>= 1;
            }
        } else {
            sr = hash_interior(&sr, node);
        }
        fn_idx >>= 1;
        sn_idx >>= 1;
    }

    if sn_idx != 0 {
        return Err(LedgerError::ProofLengthMismatch {
            reason: "consistency proof terminated before reaching target tree root",
        });
    }

    if !ct_eq_32(&fr, old_root) {
        return Err(LedgerError::ConsistencyOldRootMismatch {
            computed: fr,
            expected: *old_root,
        });
    }
    if !ct_eq_32(&sr, new_root) {
        return Err(LedgerError::ConsistencyNewRootMismatch {
            computed: sr,
            expected: *new_root,
        });
    }

    Ok(VerifiedLedgerConsistency {
        schema: MERKLE_REPRO_LEDGER_SCHEMA_V1,
        old_size,
        new_size,
        old_root: fr,
        new_root: sr,
        proof_nodes: proof.consistency_path.len(),
    })
}

/// Format a 32-byte digest as lowercase hex.
#[must_use]
pub fn digest_to_hex(digest: &LedgerDigest) -> String {
    HEXLOWER.encode(digest)
}

mod bytes_32_hex {
    use super::*;

    pub fn serialize<S>(bytes: &LedgerDigest, serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        let encoded = HEXLOWER.encode(bytes);
        serializer.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<LedgerDigest, D::Error>
    where D: Deserializer<'de> {
        let hex_str = String::deserialize(deserializer)?;
        let raw = HEXLOWER.decode(hex_str.as_bytes()).map_err(serde::de::Error::custom)?;
        let array: LedgerDigest = raw
            .try_into()
            .map_err(|_| serde::de::Error::custom("expected 64 lowercase hex characters (32 bytes)"))?;
        Ok(array)
    }
}

mod vec_bytes_32_hex {
    use super::*;

    pub fn serialize<S>(items: &[LedgerDigest], serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        let encoded: Vec<String> = items.iter().map(|digest| HEXLOWER.encode(digest)).collect();
        encoded.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<LedgerDigest>, D::Error>
    where D: Deserializer<'de> {
        let hex_items = Vec::<String>::deserialize(deserializer)?;
        let mut out = Vec::with_capacity(hex_items.len());
        for hex_str in hex_items {
            let raw = HEXLOWER.decode(hex_str.as_bytes()).map_err(serde::de::Error::custom)?;
            let array: LedgerDigest = raw
                .try_into()
                .map_err(|_| serde::de::Error::custom("expected 64 lowercase hex characters (32 bytes)"))?;
            out.push(array);
        }
        Ok(out)
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_domain_separation_disjoint() {
        let entry_bytes: [u8; 8] = kani::any();
        let left: LedgerDigest = kani::any();
        let right: LedgerDigest = kani::any();

        let leaf_pre = leaf_preimage(&entry_bytes);
        let node_pre = interior_preimage(&left, &right);

        assert_eq!(leaf_pre[0], LEAF_DOMAIN_PREFIX);
        assert_eq!(node_pre[0], NODE_DOMAIN_PREFIX);
        assert_ne!(leaf_pre[0], node_pre[0]);
        assert_ne!(leaf_pre.as_slice(), node_pre.as_slice());
    }

    #[kani::proof]
    fn kani_largest_power_of_two_less_than_bounds() {
        let n: u64 = kani::any();
        kani::assume(n >= 2);
        kani::assume(n <= MAX_MERKLE_LEDGER_ENTRIES);

        let k = largest_power_of_two_less_than(n);
        assert!(k >= 1);
        assert!(k < n);
        assert!(k.is_power_of_two());
        assert!((k << 1) >= n);
    }

    #[kani::proof]
    fn kani_constant_time_eq_sound() {
        let a: LedgerDigest = kani::any();
        let b: LedgerDigest = kani::any();
        assert_eq!(ct_eq_32(&a, &b), a == b);
    }

    #[kani::proof]
    fn kani_inclusion_rejects_empty_and_oob() {
        let leaf_index: u64 = kani::any();
        let tree_size: u64 = kani::any();
        let leaf: LedgerDigest = kani::any();
        let root: LedgerDigest = kani::any();

        let proof = MerkleInclusionProof {
            leaf_index,
            tree_size,
            audit_path: Vec::new(),
        };

        if tree_size == 0 {
            assert_eq!(verify_inclusion_proof_for_leaf_digest(&leaf, &proof, &root), Err(LedgerError::EmptyTree));
        } else if leaf_index >= tree_size {
            assert_eq!(
                verify_inclusion_proof_for_leaf_digest(&leaf, &proof, &root),
                Err(LedgerError::LeafIndexOutOfBounds { leaf_index, tree_size })
            );
        }
    }

    #[kani::proof]
    fn kani_consistency_rejects_rollback_and_empty_prefix() {
        let old_size: u64 = kani::any();
        let new_size: u64 = kani::any();
        kani::assume(old_size == 0 || old_size > new_size);

        let old_root: LedgerDigest = kani::any();
        let new_root: LedgerDigest = kani::any();
        let proof = MerkleConsistencyProof {
            old_size,
            new_size,
            consistency_path: Vec::new(),
        };

        assert_eq!(
            verify_consistency_proof(&old_root, old_size, &new_root, new_size, &proof),
            Err(LedgerError::InvalidTreeSizeRange { old_size, new_size })
        );
    }

    #[kani::proof]
    fn kani_single_leaf_inclusion_rejects_any_1bit_root_flip() {
        let leaf: LedgerDigest = kani::any();
        let byte_idx: usize = kani::any();
        let bit_idx: u8 = kani::any();
        kani::assume(byte_idx < MERKLE_DIGEST_BYTES);
        kani::assume(bit_idx < 8);

        let proof = MerkleInclusionProof {
            leaf_index: 0,
            tree_size: 1,
            audit_path: Vec::new(),
        };
        assert!(verify_inclusion_proof_for_leaf_digest(&leaf, &proof, &leaf).is_ok());

        let mut tampered_root = leaf;
        tampered_root[byte_idx] ^= 1u8 << bit_idx;
        assert!(verify_inclusion_proof_for_leaf_digest(&leaf, &proof, &tampered_root).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(seq: u64) -> ReproLedgerEntry {
        let tag = seq.to_le_bytes();
        let mut h1 = blake3::Hasher::new();
        h1.update(b"artifact");
        h1.update(&tag);
        let mut h2 = blake3::Hasher::new();
        h2.update(b"input");
        h2.update(&tag);
        let mut h3 = blake3::Hasher::new();
        h3.update(b"policy");
        h3.update(&tag);
        let mut h4 = blake3::Hasher::new();
        h4.update(b"quorum");
        h4.update(&tag);

        let witness_kind = match seq % 6 {
            0 => LedgerWitnessKind::CanonicalTree,
            1 => LedgerWitnessKind::PureArtifact,
            2 => LedgerWitnessKind::BitReproducibleBuild,
            3 => LedgerWitnessKind::CrossOsQuorum,
            4 => LedgerWitnessKind::DeterministicWasi,
            _ => LedgerWitnessKind::SelfHostedDdc,
        };

        ReproLedgerEntry {
            artifact_digest: *h1.finalize().as_bytes(),
            input_tree_digest: *h2.finalize().as_bytes(),
            build_policy_digest: *h3.finalize().as_bytes(),
            os_quorum_digest: *h4.finalize().as_bytes(),
            witness_kind,
        }
    }

    #[test]
    fn empty_ledger_and_all_zero_entry_rejected() {
        let mut ledger = MerkleReproLedger::empty();
        assert!(ledger.is_empty());
        assert_eq!(ledger.tree_size(), 0);
        assert_eq!(ledger.root_digest(), empty_tree_root());
        assert_eq!(ledger.generate_inclusion_proof(0), Err(LedgerError::EmptyTree));
        assert_eq!(
            ledger.generate_consistency_proof(0),
            Err(LedgerError::InvalidTreeSizeRange {
                old_size: 0,
                new_size: 0,
            })
        );

        let mut bad = sample_entry(1);
        bad.artifact_digest = [0u8; 32];
        assert_eq!(
            ledger.append(bad),
            Err(LedgerError::AllZeroDigestRejected {
                field: "artifact_digest",
            })
        );
    }

    #[test]
    fn exhaustive_small_tree_inclusion_and_consistency_up_to_16() {
        let mut ledger = MerkleReproLedger::empty();
        let mut roots = Vec::new();
        for n in 1u64..=16 {
            let entry = sample_entry(n);
            let idx = ledger.append(entry).expect("valid entry");
            assert_eq!(idx, n - 1);
            let root = ledger.root_digest();
            roots.push(root);

            for leaf_idx in 0..n {
                let proof = ledger.generate_inclusion_proof(leaf_idx).expect("inclusion proof");
                let entry_ref = &ledger.entries()[usize::try_from(leaf_idx).expect("fits")];
                let witness = verify_inclusion_proof(entry_ref, &proof, &root).expect("valid inclusion");
                assert_eq!(witness.leaf_index(), leaf_idx);
                assert_eq!(witness.tree_size(), n);
                assert_eq!(witness.root_digest(), &root);
            }

            for old_size in 1..=n {
                let proof = ledger.generate_consistency_proof(old_size).expect("consistency proof");
                let old_root = roots[usize::try_from(old_size - 1).expect("fits")];
                let witness =
                    verify_consistency_proof(&old_root, old_size, &root, n, &proof).expect("valid consistency");
                assert_eq!(witness.old_size(), old_size);
                assert_eq!(witness.new_size(), n);
            }
        }
    }
}
