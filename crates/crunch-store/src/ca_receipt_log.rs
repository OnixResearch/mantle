#![forbid(unsafe_code)]
//! Content-addressed BLAKE3 Merkle Receipt Log and Valence-compatible lineage export.
//!
//! Eliminates host-local `/var/lib/*/receipts` silos by chaining immutable receipt nodes
//! (`mantle.ca-receipt-node.v1`) by canonical BLAKE3 digest. Each node's canonical CAS byte
//! representation is `"mantle.ca-receipt-node.v1\0" || canonical_json_without_node_digest`, so
//! its raw BLAKE3 object ID in Aspen CAS (`/v1/cas/objects/<b3>`) equals `node_digest` and
//! `parent_digest` directly addresses the parent node in CAS.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

use crate::commit_tree::is_canonical_blake3_hex;

/// Canonical schema identifier and domain-separation prefix for CA receipt nodes.
pub const CA_RECEIPT_NODE_SCHEMA_V1: &str = "mantle.ca-receipt-node.v1";
/// Canonical schema identifier for local `--chain-file` persistence state.
pub const CA_RECEIPT_CHAIN_FILE_SCHEMA_V1: &str = "mantle.ca-receipt-chain.v1";
/// Canonical schema identifier for Valence-compatible lineage trace exports.
pub const VALENCE_LINEAGE_TRACE_SCHEMA_V1: &str = "valence.lineage-trace.v1";
/// Default maximum Merkle chain traversal depth for verification and lineage export.
pub const DEFAULT_RECEIPT_CHAIN_MAX_DEPTH: usize = 256;
/// Hard upper bound on Merkle chain traversal depth to prevent unbounded loops.
pub const MAX_RECEIPT_CHAIN_DEPTH: usize = 65_536;
/// Maximum allowed hostname length in bytes.
pub const MAX_RECEIPT_HOST_BYTES: usize = 255;
/// Maximum allowed summary length in bytes.
pub const MAX_RECEIPT_SUMMARY_BYTES: usize = 4_096;

const CANONICAL_NODE_PREFIX: &[u8] = b"mantle.ca-receipt-node.v1\0";

const _: () = assert!(DEFAULT_RECEIPT_CHAIN_MAX_DEPTH > 0);
const _: () = assert!(DEFAULT_RECEIPT_CHAIN_MAX_DEPTH <= MAX_RECEIPT_CHAIN_DEPTH);
const _: () = assert!(MAX_RECEIPT_HOST_BYTES > 0);
const _: () = assert!(MAX_RECEIPT_SUMMARY_BYTES > 0);

/// Event kind recorded by a content-addressed Merkle receipt node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaReceiptKind {
    Deploy,
    Ratchet,
    Quorum,
    Eval,
    Build,
    Sync,
}

impl CaReceiptKind {
    /// Return the canonical lowercase string label for this receipt kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deploy => "deploy",
            Self::Ratchet => "ratchet",
            Self::Quorum => "quorum",
            Self::Eval => "eval",
            Self::Build => "build",
            Self::Sync => "sync",
        }
    }
}

impl fmt::Display for CaReceiptKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CaReceiptKind {
    type Err = CaReceiptError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "deploy" => Ok(Self::Deploy),
            "ratchet" => Ok(Self::Ratchet),
            "quorum" => Ok(Self::Quorum),
            "eval" => Ok(Self::Eval),
            "build" => Ok(Self::Build),
            "sync" => Ok(Self::Sync),
            other => Err(CaReceiptError::InvalidKind {
                value: other.to_string(),
            }),
        }
    }
}

/// Fail-closed error variants for CA Merkle receipt construction, encoding, and verification.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaReceiptError {
    #[error("invalid receipt schema: expected '{expected}', observed '{actual}'")]
    InvalidSchema { expected: String, actual: String },

    #[error("invalid canonical 64-hex BLAKE3 digest for {field}: '{value}'")]
    InvalidDigest { field: &'static str, value: String },

    #[error("invalid receipt kind '{value}' (expected deploy|ratchet|quorum|eval|build|sync)")]
    InvalidKind { value: String },

    #[error("invalid receipt host: {reason}")]
    InvalidHost { reason: String },

    #[error("receipt summary length {len_bytes} exceeds maximum {max_bytes} bytes")]
    SummaryTooLong { len_bytes: usize, max_bytes: usize },

    #[error("genesis receipt node must have seq == 1, observed seq == {seq}")]
    InvalidGenesisSeq { seq: u64 },

    #[error("genesis receipt node with seq == {seq} must not have parent_digest '{parent_digest}'")]
    GenesisHasParent { seq: u64, parent_digest: String },

    #[error("non-genesis receipt node with seq == {seq} must declare parent_digest")]
    MissingParentDigest { seq: u64 },

    #[error("receipt node digest mismatch: expected '{expected}', declared '{declared}', computed '{computed}'")]
    NodeDigestMismatch {
        expected: String,
        declared: String,
        computed: String,
    },

    #[error(
        "receipt sequence discontinuity: child '{child_digest}' (seq {child_seq}) points to parent \
         '{parent_digest}' (seq {parent_seq}), expected parent seq {}",
        child_seq.saturating_sub(1)
    )]
    SeqDiscontinuity {
        child_digest: String,
        child_seq: u64,
        parent_digest: String,
        parent_seq: u64,
    },

    #[error("receipt chain cycle detected at digest '{digest}'")]
    CycleDetected { digest: String },

    #[error("receipt chain depth exceeded max_depth {max_depth} before reaching genesis")]
    MaxDepthExceeded { max_depth: usize },

    #[error("invalid max_depth {max_depth}: must be in 1..={MAX_RECEIPT_CHAIN_DEPTH}")]
    InvalidMaxDepth { max_depth: usize },

    #[error("missing receipt node '{digest}': {detail}")]
    MissingNode { digest: String, detail: String },

    #[error("payload verification failed for node '{node_digest}' (payload '{payload_digest}'): {detail}")]
    PayloadVerificationFailed {
        node_digest: String,
        payload_digest: String,
        detail: String,
    },

    #[error("invalid CAS receipt node encoding: {detail}")]
    InvalidCasNodeEncoding { detail: String },

    #[error("invalid receipt chain state: {detail}")]
    InvalidChainState { detail: String },

    #[error("receipt sequence number overflow at seq {seq}")]
    SeqOverflow { seq: u64 },
}

/// Borrowed canonical input fields (excluding `node_digest`) for constructing or hashing a
/// [`CaReceiptNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaReceiptNodeFields<'a> {
    pub seq: u64,
    pub kind: CaReceiptKind,
    pub host: &'a str,
    pub timestamp_ms: u64,
    pub parent_digest: Option<&'a str>,
    pub payload_digest: &'a str,
    pub payload_bytes: u64,
    pub summary: &'a str,
}

/// Immutable, parent-chained BLAKE3 Merkle receipt log node (`mantle.ca-receipt-node.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaReceiptNode {
    pub schema: String,
    pub seq: u64,
    pub kind: CaReceiptKind,
    pub host: String,
    pub timestamp_ms: u64,
    pub parent_digest: Option<String>,
    pub payload_digest: String,
    pub payload_bytes: u64,
    pub summary: String,
    pub node_digest: String,
}

impl CaReceiptNode {
    /// Validate invariants and construct a new canonical [`CaReceiptNode`] with computed
    /// `node_digest`.
    pub fn new(fields: CaReceiptNodeFields<'_>) -> Result<Self, CaReceiptError> {
        validate_node_fields(&fields)?;
        let node_digest = compute_receipt_node_digest(&fields);
        assert!(is_canonical_blake3_hex(&node_digest));
        Ok(Self {
            schema: CA_RECEIPT_NODE_SCHEMA_V1.to_string(),
            seq: fields.seq,
            kind: fields.kind,
            host: fields.host.to_string(),
            timestamp_ms: fields.timestamp_ms,
            parent_digest: fields.parent_digest.map(str::to_string),
            payload_digest: fields.payload_digest.to_string(),
            payload_bytes: fields.payload_bytes,
            summary: fields.summary.to_string(),
            node_digest,
        })
    }

    /// Borrow the canonical hashable fields of this node (excluding `node_digest`).
    #[must_use]
    pub fn fields(&self) -> CaReceiptNodeFields<'_> {
        CaReceiptNodeFields {
            seq: self.seq,
            kind: self.kind,
            host: &self.host,
            timestamp_ms: self.timestamp_ms,
            parent_digest: self.parent_digest.as_deref(),
            payload_digest: &self.payload_digest,
            payload_bytes: self.payload_bytes,
            summary: &self.summary,
        }
    }

    /// Recompute the canonical BLAKE3 digest for this node's fields.
    #[must_use]
    pub fn recompute_digest(&self) -> String {
        compute_receipt_node_digest(&self.fields())
    }

    /// Validate schema, field invariants, and self-consistent `node_digest`.
    pub fn validate(&self) -> Result<(), CaReceiptError> {
        if self.schema != CA_RECEIPT_NODE_SCHEMA_V1 {
            return Err(CaReceiptError::InvalidSchema {
                expected: CA_RECEIPT_NODE_SCHEMA_V1.to_string(),
                actual: self.schema.clone(),
            });
        }
        validate_node_fields(&self.fields())?;
        validate_digest("node_digest", &self.node_digest)?;
        let computed = self.recompute_digest();
        if self.node_digest != computed {
            return Err(CaReceiptError::NodeDigestMismatch {
                expected: self.node_digest.clone(),
                declared: self.node_digest.clone(),
                computed,
            });
        }
        Ok(())
    }
}

/// Owned representation of the canonical CAS JSON body (without `node_digest`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CanonicalReceiptNodeBodyOwned {
    schema: String,
    seq: u64,
    kind: CaReceiptKind,
    host: String,
    timestamp_ms: u64,
    parent_digest: Option<String>,
    payload_digest: String,
    payload_bytes: u64,
    summary: String,
}

/// Verification report returned by [`verify_receipt_chain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptChainVerification {
    pub verified: bool,
    pub head_digest: String,
    pub genesis_digest: String,
    pub chain_len: usize,
    pub head_seq: u64,
    /// Verified nodes ordered from head (`seq == head_seq`) down to genesis (`seq == 1`).
    pub nodes: Vec<CaReceiptNode>,
}

/// Persistent local chain head and node index stored in `--chain-file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaReceiptChainState {
    pub schema: String,
    pub head_digest: String,
    pub head_seq: u64,
    pub nodes: Vec<CaReceiptNode>,
}

impl CaReceiptChainState {
    /// Initialize a chain state from a verified genesis node (`seq == 1`, `parent_digest == None`).
    pub fn from_genesis(node: CaReceiptNode) -> Result<Self, CaReceiptError> {
        node.validate()?;
        if node.seq != 1 {
            return Err(CaReceiptError::InvalidGenesisSeq { seq: node.seq });
        }
        if let Some(parent_digest) = node.parent_digest {
            return Err(CaReceiptError::GenesisHasParent {
                seq: node.seq,
                parent_digest,
            });
        }
        Ok(Self {
            schema: CA_RECEIPT_CHAIN_FILE_SCHEMA_V1.to_string(),
            head_digest: node.node_digest.clone(),
            head_seq: node.seq,
            nodes: vec![node],
        })
    }

    /// Validate schema, head metadata, and internal chain linkage consistency.
    pub fn validate(&self) -> Result<(), CaReceiptError> {
        if self.schema != CA_RECEIPT_CHAIN_FILE_SCHEMA_V1 {
            return Err(CaReceiptError::InvalidSchema {
                expected: CA_RECEIPT_CHAIN_FILE_SCHEMA_V1.to_string(),
                actual: self.schema.clone(),
            });
        }
        validate_digest("head_digest", &self.head_digest)?;
        if self.head_seq == 0 {
            return Err(CaReceiptError::InvalidChainState {
                detail: "head_seq must be >= 1".to_string(),
            });
        }
        if let Some(last) = self.nodes.last() {
            last.validate()?;
            if last.node_digest != self.head_digest || last.seq != self.head_seq {
                return Err(CaReceiptError::InvalidChainState {
                    detail: format!(
                        "tail node ({}, seq {}) does not match head ({}, seq {})",
                        last.node_digest, last.seq, self.head_digest, self.head_seq
                    ),
                });
            }
        }
        Ok(())
    }

    /// Return `(next_seq, parent_digest)` for appending the next receipt node to this chain.
    pub fn next_link(&self) -> Result<(u64, String), CaReceiptError> {
        self.validate()?;
        let next_seq = self.head_seq.checked_add(1).ok_or(CaReceiptError::SeqOverflow { seq: self.head_seq })?;
        Ok((next_seq, self.head_digest.clone()))
    }

    /// Append a validated successor node onto this chain state.
    pub fn append_next(&mut self, node: CaReceiptNode) -> Result<(), CaReceiptError> {
        let (expected_seq, expected_parent) = self.next_link()?;
        node.validate()?;
        if node.seq != expected_seq {
            return Err(CaReceiptError::SeqDiscontinuity {
                child_digest: node.node_digest,
                child_seq: node.seq,
                parent_digest: expected_parent,
                parent_seq: self.head_seq,
            });
        }
        if node.parent_digest.as_deref() != Some(expected_parent.as_str()) {
            return Err(CaReceiptError::InvalidChainState {
                detail: format!(
                    "successor parent_digest {:?} does not match current head '{expected_parent}'",
                    node.parent_digest
                ),
            });
        }
        self.head_digest = node.node_digest.clone();
        self.head_seq = node.seq;
        self.nodes.push(node);
        Ok(())
    }
}

/// Write a UTF-8 string escaped as an RFC 8259 JSON string literal.
fn write_json_escaped_str(out: &mut Vec<u8>, value: &str) {
    out.push(b'"');
    for byte in value.bytes() {
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x00..=0x1f => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(b"\\u00");
                out.push(HEX[usize::from(byte >> 4)]);
                out.push(HEX[usize::from(byte & 0x0f)]);
            }
            other => out.push(other),
        }
    }
    out.push(b'"');
}

/// Build the canonical, domain-separated preimage bytes:
/// `"mantle.ca-receipt-node.v1\0" || canonical_json_without_node_digest`.
#[must_use]
pub fn encode_canonical_receipt_preimage(fields: &CaReceiptNodeFields<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + fields.host.len() + fields.summary.len());
    out.extend_from_slice(CANONICAL_NODE_PREFIX);
    out.extend_from_slice(b"{\"schema\":");
    write_json_escaped_str(&mut out, CA_RECEIPT_NODE_SCHEMA_V1);
    out.extend_from_slice(b",\"seq\":");
    out.extend_from_slice(fields.seq.to_string().as_bytes());
    out.extend_from_slice(b",\"kind\":");
    write_json_escaped_str(&mut out, fields.kind.as_str());
    out.extend_from_slice(b",\"host\":");
    write_json_escaped_str(&mut out, fields.host);
    out.extend_from_slice(b",\"timestamp_ms\":");
    out.extend_from_slice(fields.timestamp_ms.to_string().as_bytes());
    out.extend_from_slice(b",\"parent_digest\":");
    match fields.parent_digest {
        Some(parent) => write_json_escaped_str(&mut out, parent),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"payload_digest\":");
    write_json_escaped_str(&mut out, fields.payload_digest);
    out.extend_from_slice(b",\"payload_bytes\":");
    out.extend_from_slice(fields.payload_bytes.to_string().as_bytes());
    out.extend_from_slice(b",\"summary\":");
    write_json_escaped_str(&mut out, fields.summary);
    out.push(b'}');
    out
}

/// Compute the canonical BLAKE3 digest for a receipt node:
/// `blake3("mantle.ca-receipt-node.v1\0" || canonical_fields_without_node_digest)`.
#[must_use]
pub fn compute_receipt_node_digest(fields: &CaReceiptNodeFields<'_>) -> String {
    let preimage = encode_canonical_receipt_preimage(fields);
    let digest = blake3::hash(&preimage).to_hex().to_string();
    assert!(is_canonical_blake3_hex(&digest));
    digest
}

/// Encode a validated [`CaReceiptNode`] into canonical Aspen CAS object bytes whose raw BLAKE3
/// digest equals `node.node_digest`.
pub fn encode_receipt_node_cas_bytes(node: &CaReceiptNode) -> Result<Vec<u8>, CaReceiptError> {
    node.validate()?;
    let bytes = encode_canonical_receipt_preimage(&node.fields());
    let actual_digest = blake3::hash(&bytes).to_hex().to_string();
    assert_eq!(actual_digest, node.node_digest);
    Ok(bytes)
}

/// Decode and fail-closed verify canonical Aspen CAS object bytes into a [`CaReceiptNode`].
pub fn decode_receipt_node_cas_bytes(bytes: &[u8]) -> Result<CaReceiptNode, CaReceiptError> {
    let Some(json_slice) = bytes.strip_prefix(CANONICAL_NODE_PREFIX) else {
        return Err(CaReceiptError::InvalidCasNodeEncoding {
            detail: format!("missing canonical prefix '{CA_RECEIPT_NODE_SCHEMA_V1}\\0'"),
        });
    };
    let body: CanonicalReceiptNodeBodyOwned =
        serde_json::from_slice(json_slice).map_err(|err| CaReceiptError::InvalidCasNodeEncoding {
            detail: format!("malformed receipt node JSON: {err}"),
        })?;
    if body.schema != CA_RECEIPT_NODE_SCHEMA_V1 {
        return Err(CaReceiptError::InvalidSchema {
            expected: CA_RECEIPT_NODE_SCHEMA_V1.to_string(),
            actual: body.schema,
        });
    }
    let fields = CaReceiptNodeFields {
        seq: body.seq,
        kind: body.kind,
        host: &body.host,
        timestamp_ms: body.timestamp_ms,
        parent_digest: body.parent_digest.as_deref(),
        payload_digest: &body.payload_digest,
        payload_bytes: body.payload_bytes,
        summary: &body.summary,
    };
    validate_node_fields(&fields)?;
    let observed_digest = blake3::hash(bytes).to_hex().to_string();
    let canonical_bytes = encode_canonical_receipt_preimage(&fields);
    let canonical_digest = blake3::hash(&canonical_bytes).to_hex().to_string();
    if bytes != canonical_bytes.as_slice() || observed_digest != canonical_digest {
        return Err(CaReceiptError::NodeDigestMismatch {
            expected: observed_digest.clone(),
            declared: observed_digest,
            computed: canonical_digest,
        });
    }
    Ok(CaReceiptNode {
        schema: body.schema,
        seq: body.seq,
        kind: body.kind,
        host: body.host,
        timestamp_ms: body.timestamp_ms,
        parent_digest: body.parent_digest,
        payload_digest: body.payload_digest,
        payload_bytes: body.payload_bytes,
        summary: body.summary,
        node_digest: canonical_digest,
    })
}

/// Fail-closed cryptographic verification of a Merkle receipt chain from `head_digest` back to
/// genesis (`parent_digest == None`, `seq == 1`).
///
/// Enforces:
/// - Canonical 64-hex BLAKE3 digests on head, every node, every parent link, and every payload,
/// - Recomputed `node_digest` matches both the requested digest and the node's declared digest,
/// - Strictly decreasing sequence numbers (`child.seq == parent.seq + 1`, genesis `seq == 1`),
/// - Cycle detection across all visited digests and strict `max_depth` upper bound,
/// - Payload existence and digest integrity via `fetch_payload_digest_ok`.
pub fn verify_receipt_chain(
    head_digest: &str,
    max_depth: usize,
    fetch_node: impl Fn(&str) -> Result<CaReceiptNode, CaReceiptError>,
    fetch_payload_digest_ok: impl Fn(&str) -> Result<bool, CaReceiptError>,
) -> Result<ReceiptChainVerification, CaReceiptError> {
    if max_depth == 0 || max_depth > MAX_RECEIPT_CHAIN_DEPTH {
        return Err(CaReceiptError::InvalidMaxDepth { max_depth });
    }
    validate_digest("head_digest", head_digest)?;

    let mut visited: HashSet<String> = HashSet::new();
    let mut nodes: Vec<CaReceiptNode> = Vec::new();
    let mut current_digest = head_digest.to_string();
    let mut expected_seq: Option<u64> = None;
    let mut previous_child: Option<(String, u64)> = None;
    let mut is_genesis_reached = false;

    for _step in 0..max_depth {
        if !visited.insert(current_digest.clone()) {
            return Err(CaReceiptError::CycleDetected { digest: current_digest });
        }

        let node = fetch_node(&current_digest)?;
        if let Some(parent_digest) = node.parent_digest.as_deref()
            && visited.contains(parent_digest)
        {
            return Err(CaReceiptError::CycleDetected {
                digest: parent_digest.to_string(),
            });
        }
        verify_single_node_for_chain(&node, &current_digest)?;

        if let Some(want_seq) = expected_seq
            && node.seq != want_seq
        {
            let (child_digest, child_seq) = previous_child.unwrap_or_else(|| (String::new(), want_seq + 1));
            return Err(CaReceiptError::SeqDiscontinuity {
                child_digest,
                child_seq,
                parent_digest: current_digest,
                parent_seq: node.seq,
            });
        }

        let is_payload_ok = fetch_payload_digest_ok(&node.payload_digest)?;
        if !is_payload_ok {
            return Err(CaReceiptError::PayloadVerificationFailed {
                node_digest: node.node_digest.clone(),
                payload_digest: node.payload_digest.clone(),
                detail: "payload blob missing or digest verification returned false".to_string(),
            });
        }

        match node.parent_digest.clone() {
            None => {
                if node.seq != 1 {
                    return Err(CaReceiptError::InvalidGenesisSeq { seq: node.seq });
                }
                nodes.push(node);
                is_genesis_reached = true;
                break;
            }
            Some(parent_digest) => {
                if node.seq == 1 {
                    return Err(CaReceiptError::GenesisHasParent {
                        seq: node.seq,
                        parent_digest,
                    });
                }
                if visited.contains(&parent_digest) {
                    return Err(CaReceiptError::CycleDetected { digest: parent_digest });
                }
                expected_seq = Some(node.seq - 1);
                previous_child = Some((node.node_digest.clone(), node.seq));
                nodes.push(node);
                current_digest = parent_digest;
            }
        }
    }

    if !is_genesis_reached {
        return Err(CaReceiptError::MaxDepthExceeded { max_depth });
    }

    let head_seq = nodes.first().map_or(0, |node| node.seq);
    let genesis_digest = nodes.last().map_or_else(String::new, |node| node.node_digest.clone());
    assert!(!nodes.is_empty());
    assert_eq!(nodes.len() as u64, head_seq);

    Ok(ReceiptChainVerification {
        verified: true,
        head_digest: head_digest.to_string(),
        genesis_digest,
        chain_len: nodes.len(),
        head_seq,
        nodes,
    })
}

/// Export a verified receipt node chain as a Valence-compatible lineage trace JSON document
/// (`schema = "valence.lineage-trace.v1"`).
///
/// Accepts nodes in either head-to-genesis or genesis-to-head order and emits edges
/// deterministically ordered from head (`seq` descending) down to genesis (`parent: null`).
#[must_use]
pub fn export_valence_lineage(nodes: &[CaReceiptNode]) -> serde_json::Value {
    let mut ordered: Vec<&CaReceiptNode> = nodes.iter().collect();
    ordered.sort_by(|lhs, rhs| rhs.seq.cmp(&lhs.seq).then_with(|| lhs.node_digest.cmp(&rhs.node_digest)));

    let head_digest = ordered
        .first()
        .map(|node| serde_json::Value::String(node.node_digest.clone()))
        .unwrap_or(serde_json::Value::Null);

    let edges: Vec<serde_json::Value> = ordered
        .iter()
        .map(|node| {
            serde_json::json!({
                "child": node.node_digest,
                "parent": node.parent_digest,
                "seq": node.seq,
                "kind": node.kind,
                "host": node.host,
                "payload_digest": node.payload_digest,
                "timestamp_ms": node.timestamp_ms,
            })
        })
        .collect();

    serde_json::json!({
        "schema": VALENCE_LINEAGE_TRACE_SCHEMA_V1,
        "head_digest": head_digest,
        "chain_len": ordered.len(),
        "edges": edges,
    })
}

fn verify_single_node_for_chain(node: &CaReceiptNode, expected_digest: &str) -> Result<(), CaReceiptError> {
    if node.schema != CA_RECEIPT_NODE_SCHEMA_V1 {
        return Err(CaReceiptError::InvalidSchema {
            expected: CA_RECEIPT_NODE_SCHEMA_V1.to_string(),
            actual: node.schema.clone(),
        });
    }
    validate_host(&node.host)?;
    validate_summary(&node.summary)?;
    validate_digest("payload_digest", &node.payload_digest)?;
    validate_digest("node_digest", &node.node_digest)?;
    if let Some(parent) = node.parent_digest.as_deref() {
        validate_digest("parent_digest", parent)?;
    }
    if node.seq == 0 {
        return Err(CaReceiptError::InvalidGenesisSeq { seq: 0 });
    }
    let computed = node.recompute_digest();
    if node.node_digest != expected_digest || computed != expected_digest {
        return Err(CaReceiptError::NodeDigestMismatch {
            expected: expected_digest.to_string(),
            declared: node.node_digest.clone(),
            computed,
        });
    }
    Ok(())
}

fn validate_node_fields(fields: &CaReceiptNodeFields<'_>) -> Result<(), CaReceiptError> {
    validate_host(fields.host)?;
    validate_summary(fields.summary)?;
    validate_digest("payload_digest", fields.payload_digest)?;
    if fields.seq == 0 {
        return Err(CaReceiptError::InvalidGenesisSeq { seq: 0 });
    }
    match fields.parent_digest {
        None => {
            if fields.seq != 1 {
                return Err(CaReceiptError::MissingParentDigest { seq: fields.seq });
            }
        }
        Some(parent) => {
            validate_digest("parent_digest", parent)?;
            if fields.seq == 1 {
                return Err(CaReceiptError::GenesisHasParent {
                    seq: 1,
                    parent_digest: parent.to_string(),
                });
            }
        }
    }
    Ok(())
}

fn validate_digest(field: &'static str, value: &str) -> Result<(), CaReceiptError> {
    if !is_canonical_blake3_hex(value) {
        return Err(CaReceiptError::InvalidDigest {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn validate_host(host: &str) -> Result<(), CaReceiptError> {
    if host.is_empty() {
        return Err(CaReceiptError::InvalidHost {
            reason: "host must not be empty".to_string(),
        });
    }
    if host.len() > MAX_RECEIPT_HOST_BYTES {
        return Err(CaReceiptError::InvalidHost {
            reason: format!("host length {} exceeds maximum {MAX_RECEIPT_HOST_BYTES} bytes", host.len()),
        });
    }
    if host.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err(CaReceiptError::InvalidHost {
            reason: format!("host '{host}' contains whitespace or control characters"),
        });
    }
    Ok(())
}

fn validate_summary(summary: &str) -> Result<(), CaReceiptError> {
    if summary.len() > MAX_RECEIPT_SUMMARY_BYTES {
        return Err(CaReceiptError::SummaryTooLong {
            len_bytes: summary.len(),
            max_bytes: MAX_RECEIPT_SUMMARY_BYTES,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn blake3_hex(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    fn build_three_node_chain() -> (Vec<CaReceiptNode>, HashMap<String, Vec<u8>>) {
        let p1 = br#"{"event":"deploy","gen":1}"#.to_vec();
        let p2 = br#"{"event":"ratchet","passed":6}"#.to_vec();
        let p3 = br#"{"event":"sync","peers":2}"#.to_vec();

        let d1 = blake3_hex(&p1);
        let d2 = blake3_hex(&p2);
        let d3 = blake3_hex(&p3);

        let n1 = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 1,
            kind: CaReceiptKind::Deploy,
            host: "aspen2",
            timestamp_ms: 1_700_000_001_000,
            parent_digest: None,
            payload_digest: &d1,
            payload_bytes: p1.len() as u64,
            summary: "genesis deploy receipt",
        })
        .expect("genesis node");

        let n2 = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 2,
            kind: CaReceiptKind::Ratchet,
            host: "aspen2",
            timestamp_ms: 1_700_000_002_000,
            parent_digest: Some(&n1.node_digest),
            payload_digest: &d2,
            payload_bytes: p2.len() as u64,
            summary: "ratchet 6/6 pass",
        })
        .expect("node 2");

        let n3 = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 3,
            kind: CaReceiptKind::Sync,
            host: "aspen3",
            timestamp_ms: 1_700_000_003_000,
            parent_digest: Some(&n2.node_digest),
            payload_digest: &d3,
            payload_bytes: p3.len() as u64,
            summary: "failover sync complete",
        })
        .expect("node 3");

        let mut payloads = HashMap::new();
        payloads.insert(d1, p1);
        payloads.insert(d2, p2);
        payloads.insert(d3, p3);
        (vec![n1, n2, n3], payloads)
    }

    #[test]
    fn canonical_preimage_matches_serde_json_and_cas_roundtrip() {
        let (nodes, _) = build_three_node_chain();
        for node in &nodes {
            let cas_bytes = encode_receipt_node_cas_bytes(node).expect("encode CAS bytes");
            assert_eq!(blake3_hex(&cas_bytes), node.node_digest);
            let decoded = decode_receipt_node_cas_bytes(&cas_bytes).expect("decode CAS bytes");
            assert_eq!(&decoded, node);
        }

        // Also test special characters in summary for JSON escaping roundtrip.
        let payload_digest = blake3_hex(b"escape-test");
        let special = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 1,
            kind: CaReceiptKind::Eval,
            host: "aspen2",
            timestamp_ms: 42,
            parent_digest: None,
            payload_digest: &payload_digest,
            payload_bytes: 11,
            summary: "quote\"slash\\nl\ntab\tctrl\x07",
        })
        .expect("special chars node");
        let cas_bytes = encode_receipt_node_cas_bytes(&special).expect("encode special");
        let decoded = decode_receipt_node_cas_bytes(&cas_bytes).expect("decode special");
        assert_eq!(decoded, special);
    }

    #[test]
    fn three_node_chain_verifies_and_exports_valence_lineage() {
        let (nodes, payloads) = build_three_node_chain();
        let by_digest: HashMap<String, CaReceiptNode> =
            nodes.iter().cloned().map(|n| (n.node_digest.clone(), n)).collect();
        let head = &nodes[2].node_digest;

        let report = verify_receipt_chain(
            head,
            DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
            |digest| {
                by_digest.get(digest).cloned().ok_or_else(|| CaReceiptError::MissingNode {
                    digest: digest.to_string(),
                    detail: "not found".to_string(),
                })
            },
            |payload_digest| Ok(payloads.get(payload_digest).is_some_and(|bytes| blake3_hex(bytes) == payload_digest)),
        )
        .expect("3-node chain verifies");

        assert!(report.verified);
        assert_eq!(report.head_digest, nodes[2].node_digest);
        assert_eq!(report.genesis_digest, nodes[0].node_digest);
        assert_eq!(report.chain_len, 3);
        assert_eq!(report.head_seq, 3);
        assert_eq!(report.nodes.len(), 3);

        let lineage = export_valence_lineage(&report.nodes);
        assert_eq!(lineage["schema"], VALENCE_LINEAGE_TRACE_SCHEMA_V1);
        assert_eq!(lineage["head_digest"], nodes[2].node_digest);
        assert_eq!(lineage["chain_len"], 3);
        let edges = lineage["edges"].as_array().expect("edges array");
        assert_eq!(edges.len(), 3);
        assert_eq!(edges[0]["child"], nodes[2].node_digest);
        assert_eq!(edges[0]["parent"], nodes[1].node_digest);
        assert_eq!(edges[0]["kind"], "sync");
        assert_eq!(edges[0]["host"], "aspen3");
        assert_eq!(edges[1]["child"], nodes[1].node_digest);
        assert_eq!(edges[1]["parent"], nodes[0].node_digest);
        assert_eq!(edges[1]["kind"], "ratchet");
        assert_eq!(edges[2]["child"], nodes[0].node_digest);
        assert!(edges[2]["parent"].is_null());
        assert_eq!(edges[2]["kind"], "deploy");
    }

    #[test]
    fn tampered_node_digest_rejected_fail_closed() {
        let (mut nodes, payloads) = build_three_node_chain();
        nodes[1].summary = "tampered summary".to_string();
        let by_digest: HashMap<String, CaReceiptNode> =
            nodes.iter().cloned().map(|n| (n.node_digest.clone(), n)).collect();
        let head = nodes[2].node_digest.clone();

        let err = verify_receipt_chain(
            &head,
            DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
            |digest| {
                by_digest.get(digest).cloned().ok_or_else(|| CaReceiptError::MissingNode {
                    digest: digest.to_string(),
                    detail: "missing".to_string(),
                })
            },
            |payload_digest| Ok(payloads.contains_key(payload_digest)),
        )
        .expect_err("tampered node must be rejected");

        assert!(matches!(err, CaReceiptError::NodeDigestMismatch { .. }));
    }

    #[test]
    fn broken_parent_link_rejected_fail_closed() {
        let (nodes, payloads) = build_three_node_chain();
        let mut by_digest: HashMap<String, CaReceiptNode> =
            nodes.iter().cloned().map(|n| (n.node_digest.clone(), n)).collect();
        by_digest.remove(&nodes[1].node_digest);
        let head = nodes[2].node_digest.clone();

        let err = verify_receipt_chain(
            &head,
            DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
            |digest| {
                by_digest.get(digest).cloned().ok_or_else(|| CaReceiptError::MissingNode {
                    digest: digest.to_string(),
                    detail: "missing parent".to_string(),
                })
            },
            |payload_digest| Ok(payloads.contains_key(payload_digest)),
        )
        .expect_err("broken parent link must fail");

        assert!(matches!(err, CaReceiptError::MissingNode { .. }));
    }

    #[test]
    fn seq_regression_rejected_fail_closed() {
        let p1 = b"p1";
        let p2 = b"p2";
        let d1 = blake3_hex(p1);
        let d2 = blake3_hex(p2);

        // Build genesis with seq=1, then child with seq=3 (skipping seq=2).
        let n1 = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 1,
            kind: CaReceiptKind::Build,
            host: "aspen2",
            timestamp_ms: 100,
            parent_digest: None,
            payload_digest: &d1,
            payload_bytes: p1.len() as u64,
            summary: "genesis",
        })
        .expect("n1");
        let n_skip = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 3,
            kind: CaReceiptKind::Quorum,
            host: "aspen2",
            timestamp_ms: 200,
            parent_digest: Some(&n1.node_digest),
            payload_digest: &d2,
            payload_bytes: p2.len() as u64,
            summary: "skipped seq 2",
        })
        .expect("n_skip");

        let mut by_digest = HashMap::new();
        by_digest.insert(n1.node_digest.clone(), n1);
        by_digest.insert(n_skip.node_digest.clone(), n_skip.clone());

        let err = verify_receipt_chain(
            &n_skip.node_digest,
            DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
            |digest| {
                by_digest.get(digest).cloned().ok_or_else(|| CaReceiptError::MissingNode {
                    digest: digest.to_string(),
                    detail: "missing".to_string(),
                })
            },
            |_| Ok(true),
        )
        .expect_err("seq discontinuity must be rejected");

        assert!(matches!(err, CaReceiptError::SeqDiscontinuity { .. }));
    }

    #[test]
    fn cycle_and_max_depth_rejected_fail_closed() {
        let d1 = blake3_hex(b"cycle-payload");
        let placeholder_b = blake3_hex(b"node-b-slot");

        // 2-node cycle: node_a (seq=3, valid digest, parent=placeholder_b) -> node_b (seq=2,
        // parent=node_a).
        let node_a = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 3,
            kind: CaReceiptKind::Sync,
            host: "aspen2",
            timestamp_ms: 20,
            parent_digest: Some(&placeholder_b),
            payload_digest: &d1,
            payload_bytes: 13,
            summary: "cycle-a",
        })
        .expect("node_a");

        let node_b = CaReceiptNode::new(CaReceiptNodeFields {
            seq: 2,
            kind: CaReceiptKind::Sync,
            host: "aspen2",
            timestamp_ms: 10,
            parent_digest: Some(&node_a.node_digest),
            payload_digest: &d1,
            payload_bytes: 13,
            summary: "cycle-b",
        })
        .expect("node_b");

        let mut cycle_map = HashMap::new();
        cycle_map.insert(node_a.node_digest.clone(), node_a.clone());
        cycle_map.insert(placeholder_b, node_b);

        let err = verify_receipt_chain(
            &node_a.node_digest,
            DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
            |digest| {
                cycle_map.get(digest).cloned().ok_or_else(|| CaReceiptError::MissingNode {
                    digest: digest.to_string(),
                    detail: "missing".to_string(),
                })
            },
            |_| Ok(true),
        )
        .expect_err("2-node cycle must be rejected");
        assert!(matches!(err, CaReceiptError::CycleDetected { ref digest } if digest == &node_a.node_digest));

        // Self-cycle (A -> A) must also be rejected as CycleDetected.
        let mut self_loop = node_a.clone();
        self_loop.parent_digest = Some(node_a.node_digest.clone());
        let self_err = verify_receipt_chain(
            &node_a.node_digest,
            DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
            |_| Ok(self_loop.clone()),
            |_| Ok(true),
        )
        .expect_err("self-cycle must be rejected");
        assert!(matches!(self_err, CaReceiptError::CycleDetected { ref digest } if digest == &node_a.node_digest));

        // MaxDepthExceeded with valid 3-node chain and max_depth = 2.
        let (nodes, payloads) = build_three_node_chain();
        let by_digest: HashMap<String, CaReceiptNode> =
            nodes.iter().cloned().map(|n| (n.node_digest.clone(), n)).collect();
        let depth_err = verify_receipt_chain(
            &nodes[2].node_digest,
            2,
            |digest| {
                by_digest.get(digest).cloned().ok_or_else(|| CaReceiptError::MissingNode {
                    digest: digest.to_string(),
                    detail: "missing".to_string(),
                })
            },
            |payload_digest| Ok(payloads.contains_key(payload_digest)),
        )
        .expect_err("max_depth 2 must reject 3-node chain");
        assert!(matches!(depth_err, CaReceiptError::MaxDepthExceeded { max_depth: 2 }));
    }

    #[test]
    fn missing_payload_rejected_fail_closed() {
        let (nodes, mut payloads) = build_three_node_chain();
        payloads.remove(&nodes[1].payload_digest);
        let by_digest: HashMap<String, CaReceiptNode> =
            nodes.iter().cloned().map(|n| (n.node_digest.clone(), n)).collect();

        let err = verify_receipt_chain(
            &nodes[2].node_digest,
            DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
            |digest| {
                by_digest.get(digest).cloned().ok_or_else(|| CaReceiptError::MissingNode {
                    digest: digest.to_string(),
                    detail: "missing".to_string(),
                })
            },
            |payload_digest| Ok(payloads.contains_key(payload_digest)),
        )
        .expect_err("missing payload must be rejected");

        assert!(matches!(err, CaReceiptError::PayloadVerificationFailed { .. }));
    }

    #[test]
    fn chain_state_appends_and_rejects_bad_links() {
        let (nodes, _) = build_three_node_chain();
        let mut state = CaReceiptChainState::from_genesis(nodes[0].clone()).expect("genesis state");
        state.append_next(nodes[1].clone()).expect("append node 2");
        state.append_next(nodes[2].clone()).expect("append node 3");
        assert_eq!(state.head_seq, 3);
        assert_eq!(state.head_digest, nodes[2].node_digest);
        assert_eq!(state.nodes.len(), 3);

        // Re-appending node 2 must fail closed.
        let err = state.append_next(nodes[1].clone()).expect_err("duplicate seq rejected");
        assert!(matches!(err, CaReceiptError::SeqDiscontinuity { .. }));
    }
}
