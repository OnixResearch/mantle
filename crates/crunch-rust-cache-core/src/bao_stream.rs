//! Pure, deterministic Bao-tree (`bao-tree 0.16.1`, 16 KiB chunk group)
//! verified streaming, range encoding/decoding, and resumable transfer planning
//! for Mantle CAS objects.
//!
//! This module performs no filesystem, network, environment, or clock I/O.
//! Every 16 KiB chunk group (`BlockSize::from_chunk_log(4)`) is verified
//! incrementally against the object's canonical BLAKE3 Merkle root so any
//! single-bit corruption in any parent hash or leaf chunk fails closed
//! immediately mid-stream.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::io::Cursor;
use std::io::Read;

use bao_tree::BaoTree;
use bao_tree::BlockSize;
use bao_tree::ChunkNum;
use bao_tree::ChunkRanges;
use bao_tree::io::outboard::PostOrderMemOutboard;
use bao_tree::io::sync::Outboard;
use bao_tree::io::sync::encode_ranges_validated;
use bao_tree::io::sync::truncate_ranges;
use bao_tree::iter::BaoChunk;
use bao_tree::iter::ResponseIter;
use blake3::hazmat::ChainingValue;
use blake3::hazmat::HasherExt;
use blake3::hazmat::Mode;
use blake3::hazmat::merge_subtrees_non_root;
use blake3::hazmat::merge_subtrees_root;
use serde::Deserialize;
use serde::Serialize;

use crate::cas_http::CAS_OBJECTS_PREFIX;
use crate::cas_http::CasHttpError;
use crate::cas_http::CasObjectId;
use crate::cas_http::MAX_CAS_OBJECT_BYTES;
use crate::cas_http::MAX_HTTP_REQUEST_LINE_BYTES;

/// Log2 of BLAKE3 1 KiB chunks per Bao chunk group (`1 << 4 = 16` KiB).
pub const BAO_CHUNK_GROUP_LOG: u8 = 4;

/// Canonical Bao block size for Mantle CAS verified streaming (16 KiB).
pub const BAO_BLOCK_SIZE: BlockSize = BlockSize::from_chunk_log(BAO_CHUNK_GROUP_LOG);

/// Size of one Bao chunk group in bytes (16 KiB).
pub const BAO_CHUNK_GROUP_BYTES: u64 = 16_384;

/// Number of 1 KiB BLAKE3 chunks in one Bao chunk group.
pub const BAO_CHUNKS_PER_GROUP: u64 = 16;

/// Size of a single BLAKE3 chunk in bytes (1 KiB).
pub const BAO_BLAKE3_CHUNK_BYTES: u64 = 1_024;

/// Size of one serialized Bao Merkle parent hash pair in bytes (`32 + 32`).
pub const BAO_PARENT_NODE_BYTES: u64 = 64;

/// Size of the big-endian `total_len: u64` stream header in bytes.
pub const BAO_STREAM_HEADER_BYTES: u64 = 8;

/// Request method token for Bao-verified streaming over `/onix/mantle-cas/1`.
pub const BAO_GET_METHOD: &str = "GET_BAO";

/// Path segment separating an object ID from a chunk-group range specification.
pub const BAO_CHUNKS_SUBPATH: &str = "/chunks/";

/// Maximum CAS object size as `u64` (64 MiB).
#[must_use]
pub const fn max_cas_object_bytes_u64() -> u64 {
    MAX_CAS_OBJECT_BYTES as u64
}

/// Number of 16 KiB chunk groups required to cover `total_len` bytes.
///
/// Returns `0` for a 0-byte payload, and `ceil(total_len / 16_384)` otherwise.
#[must_use]
pub const fn total_chunk_groups(total_len: u64) -> u64 {
    if total_len == 0 {
        0
    } else {
        total_len.div_ceil(BAO_CHUNK_GROUP_BYTES)
    }
}

/// Expected byte length of the raw post-order Bao outboard for `total_len` bytes.
#[must_use]
pub fn expected_outboard_bytes(total_len: u64) -> u64 {
    BaoTree::new(total_len, BAO_BLOCK_SIZE).outboard_size()
}

/// Convert a validated `CasObjectId` (64 lowercase hex chars) into a `blake3::Hash`.
pub fn parse_object_id_hash(id: &CasObjectId) -> Result<blake3::Hash, BaoStreamError> {
    blake3::Hash::from_hex(id.as_str())
        .map_err(|err| BaoStreamError::MalformedRequest(format!("invalid-blake3-object-id:{err}")))
}

/// Fail-closed error type for pure Bao-tree encoding, verification, and resume planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaoStreamError {
    PayloadTooLarge { size: u64, max: u64 },
    InvalidRange { start_group: u64, end_group: Option<u64> },
    RangeOutOfBounds { start_group: u64, total_groups: u64 },
    OutboardLengthMismatch { expected: u64, actual: u64 },
    DataLengthMismatch { expected: u64, actual: u64 },
    RootMismatch { expected: String, actual: String },
    ParentHashMismatch { node_index: u64 },
    LeafHashMismatch { group_index: u64, byte_offset: u64 },
    UnexpectedFrameSize { expected: u64, actual: u64 },
    DecoderStateError(&'static str),
    TruncatedStream { detail: String },
    TrailingBytes { count: u64 },
    EncodeFailed(String),
    MalformedRequest(String),
    IncompleteReassembly { missing_count: u64 },
}

impl fmt::Display for BaoStreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { size, max } => {
                write!(formatter, "bao-payload-too-large:{size}>{max}")
            }
            Self::InvalidRange { start_group, end_group } => {
                write!(formatter, "bao-invalid-range:start={start_group}:end={end_group:?}")
            }
            Self::RangeOutOfBounds {
                start_group,
                total_groups,
            } => {
                write!(formatter, "bao-range-out-of-bounds:start={start_group}:total={total_groups}")
            }
            Self::OutboardLengthMismatch { expected, actual } => {
                write!(formatter, "bao-outboard-length-mismatch:expected={expected}:actual={actual}")
            }
            Self::DataLengthMismatch { expected, actual } => {
                write!(formatter, "bao-data-length-mismatch:expected={expected}:actual={actual}")
            }
            Self::RootMismatch { expected, actual } => {
                write!(formatter, "bao-root-mismatch:expected={expected}:actual={actual}")
            }
            Self::ParentHashMismatch { node_index } => {
                write!(formatter, "bao-parent-hash-mismatch:node={node_index}")
            }
            Self::LeafHashMismatch {
                group_index,
                byte_offset,
            } => {
                write!(formatter, "bao-leaf-hash-mismatch:group={group_index}:offset={byte_offset}")
            }
            Self::UnexpectedFrameSize { expected, actual } => {
                write!(formatter, "bao-unexpected-frame-size:expected={expected}:actual={actual}")
            }
            Self::DecoderStateError(detail) => {
                write!(formatter, "bao-decoder-state-error:{detail}")
            }
            Self::TruncatedStream { detail } => {
                write!(formatter, "bao-truncated-stream:{detail}")
            }
            Self::TrailingBytes { count } => {
                write!(formatter, "bao-trailing-bytes:{count}")
            }
            Self::EncodeFailed(detail) => write!(formatter, "bao-encode-failed:{detail}"),
            Self::MalformedRequest(detail) => write!(formatter, "bao-malformed-request:{detail}"),
            Self::IncompleteReassembly { missing_count } => {
                write!(formatter, "bao-incomplete-reassembly:missing_ranges={missing_count}")
            }
        }
    }
}

impl Error for BaoStreamError {}

/// Half-open range of 16 KiB Bao chunk groups (`[start_group, end_group)`).
///
/// When `end_group` is `None`, the range extends through EOF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BaoChunkRange {
    /// Inclusive 0-based start 16 KiB chunk-group index.
    pub start_group: u64,
    /// Optional exclusive 0-based end 16 KiB chunk-group index (`None` = EOF).
    pub end_group: Option<u64>,
}

impl BaoChunkRange {
    /// Full-blob range covering all chunk groups from `0` to EOF.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            start_group: 0,
            end_group: None,
        }
    }

    /// Construct and validate a half-open 16 KiB chunk-group range.
    pub fn new(start_group: u64, end_group: Option<u64>) -> Result<Self, BaoStreamError> {
        if let Some(end) = end_group
            && end <= start_group
        {
            return Err(BaoStreamError::InvalidRange { start_group, end_group });
        }
        Ok(Self { start_group, end_group })
    }

    /// Convert a byte range `[start_byte, end_byte)` into the covering 16 KiB
    /// chunk-group range (rounding start down and end up to 16 KiB boundaries).
    pub fn from_byte_range(start_byte: u64, end_byte: Option<u64>) -> Result<Self, BaoStreamError> {
        if let Some(end) = end_byte
            && end <= start_byte
        {
            return Err(BaoStreamError::InvalidRange {
                start_group: start_byte / BAO_CHUNK_GROUP_BYTES,
                end_group: Some(end.div_ceil(BAO_CHUNK_GROUP_BYTES)),
            });
        }
        let start_group = start_byte / BAO_CHUNK_GROUP_BYTES;
        let end_group = end_byte.map(|end| end.div_ceil(BAO_CHUNK_GROUP_BYTES));
        Self::new(start_group, end_group)
    }

    /// Validate this range against a blob of `total_len` bytes and return its
    /// clamped canonical form.
    pub fn validate_for_len(&self, total_len: u64) -> Result<Self, BaoStreamError> {
        validate_bao_payload_len(total_len)?;
        if let Some(end) = self.end_group
            && end <= self.start_group
        {
            return Err(BaoStreamError::InvalidRange {
                start_group: self.start_group,
                end_group: self.end_group,
            });
        }
        if total_len == 0 {
            if self.start_group != 0 {
                return Err(BaoStreamError::RangeOutOfBounds {
                    start_group: self.start_group,
                    total_groups: 0,
                });
            }
            return Ok(Self::all());
        }
        let groups = total_chunk_groups(total_len);
        if self.start_group >= groups {
            return Err(BaoStreamError::RangeOutOfBounds {
                start_group: self.start_group,
                total_groups: groups,
            });
        }
        let clamped_end = self.end_group.map(|end| end.min(groups));
        Ok(Self {
            start_group: self.start_group,
            end_group: clamped_end,
        })
    }

    /// Compute the exact clamped `[start_byte, end_byte)` byte bounds covered by
    /// this chunk-group range for a blob of `total_len` bytes.
    pub fn byte_bounds(&self, total_len: u64) -> Result<(u64, u64), BaoStreamError> {
        let canonical = self.validate_for_len(total_len)?;
        if total_len == 0 {
            return Ok((0, 0));
        }
        let start_byte =
            canonical.start_group.checked_mul(BAO_CHUNK_GROUP_BYTES).ok_or(BaoStreamError::InvalidRange {
                start_group: self.start_group,
                end_group: self.end_group,
            })?;
        let end_byte = match canonical.end_group {
            None => total_len,
            Some(end_group) => {
                let raw_end = end_group.checked_mul(BAO_CHUNK_GROUP_BYTES).ok_or(BaoStreamError::InvalidRange {
                    start_group: self.start_group,
                    end_group: self.end_group,
                })?;
                raw_end.min(total_len)
            }
        };
        assert!(start_byte <= end_byte);
        assert!(end_byte <= total_len);
        Ok((start_byte, end_byte))
    }

    /// Convert this 16 KiB chunk-group range into a truncated `bao_tree::ChunkRanges`
    /// for a blob of `total_len` bytes.
    pub fn to_bao_chunk_ranges(&self, total_len: u64) -> Result<ChunkRanges, BaoStreamError> {
        let canonical = self.validate_for_len(total_len)?;
        if total_len == 0 {
            return Ok(ChunkRanges::all());
        }
        let start_chunk =
            canonical.start_group.checked_mul(BAO_CHUNKS_PER_GROUP).ok_or(BaoStreamError::InvalidRange {
                start_group: self.start_group,
                end_group: self.end_group,
            })?;
        let groups = total_chunk_groups(total_len);
        let raw_ranges = match canonical.end_group {
            None => ChunkRanges::from(ChunkNum(start_chunk)..),
            Some(end_group) if end_group >= groups => ChunkRanges::from(ChunkNum(start_chunk)..),
            Some(end_group) => {
                let end_chunk = end_group.checked_mul(BAO_CHUNKS_PER_GROUP).ok_or(BaoStreamError::InvalidRange {
                    start_group: self.start_group,
                    end_group: self.end_group,
                })?;
                ChunkRanges::from(ChunkNum(start_chunk)..ChunkNum(end_chunk))
            }
        };
        let truncated_len = truncate_ranges(&raw_ranges, total_len).boundaries().len();
        let mut boundaries = raw_ranges.into_inner();
        boundaries.truncate(truncated_len);
        Ok(ChunkRanges::new_unchecked(boundaries))
    }
}

/// Lightweight post-order BLAKE3 Bao Merkle outboard (16 KiB chunk groups).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaoOutboard {
    root: blake3::Hash,
    total_len: u64,
    post_order_data: Vec<u8>,
}

impl BaoOutboard {
    /// Compute the canonical Bao-tree post-order outboard for `data`.
    ///
    /// Guarantees `outboard.root() == blake3::hash(data)`.
    pub fn compute(data: &[u8]) -> Result<Self, BaoStreamError> {
        let total_len = u64::try_from(data.len()).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: u64::MAX,
            max: max_cas_object_bytes_u64(),
        })?;
        validate_bao_payload_len(total_len)?;
        let mem = PostOrderMemOutboard::create(data, BAO_BLOCK_SIZE);
        let expected_hash = blake3::hash(data);
        if mem.root != expected_hash {
            return Err(BaoStreamError::RootMismatch {
                expected: expected_hash.to_hex().to_string(),
                actual: mem.root.to_hex().to_string(),
            });
        }
        assert_eq!(mem.root, expected_hash);
        Ok(Self {
            root: mem.root,
            total_len,
            post_order_data: mem.data,
        })
    }

    /// Reconstruct an outboard from persisted post-order hash bytes after
    /// verifying length bounds.
    pub fn from_parts(root: blake3::Hash, total_len: u64, post_order_data: Vec<u8>) -> Result<Self, BaoStreamError> {
        validate_bao_payload_len(total_len)?;
        let expected = expected_outboard_bytes(total_len);
        let actual = u64::try_from(post_order_data.len()).unwrap_or(u64::MAX);
        if actual != expected {
            return Err(BaoStreamError::OutboardLengthMismatch { expected, actual });
        }
        Ok(Self {
            root,
            total_len,
            post_order_data,
        })
    }

    /// Canonical BLAKE3 root hash of the blob.
    #[must_use]
    pub const fn root(&self) -> blake3::Hash {
        self.root
    }

    /// Canonical `CasObjectId` matching `self.root()`.
    pub fn object_id(&self) -> Result<CasObjectId, BaoStreamError> {
        CasObjectId::parse(self.root.to_hex().as_str()).map_err(|err| BaoStreamError::MalformedRequest(err.to_string()))
    }

    /// Total uncompressed blob byte length.
    #[must_use]
    pub const fn total_len(&self) -> u64 {
        self.total_len
    }

    /// Total number of 16 KiB chunk groups in the blob.
    #[must_use]
    pub const fn chunk_group_count(&self) -> u64 {
        total_chunk_groups(self.total_len)
    }

    /// Raw post-order parent hash pair bytes (no length suffix).
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.post_order_data
    }

    /// Bao tree geometry for this blob.
    #[must_use]
    pub fn tree(&self) -> BaoTree {
        BaoTree::new(self.total_len, BAO_BLOCK_SIZE)
    }

    fn as_mem_outboard(&self) -> PostOrderMemOutboard<&[u8]> {
        PostOrderMemOutboard {
            root: self.root,
            tree: self.tree(),
            data: self.post_order_data.as_slice(),
        }
    }
}

/// One cryptographically verified 16 KiB Bao chunk group yielded mid-stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaoVerifiedChunk {
    /// 0-based 16 KiB chunk-group index.
    pub group_index: u64,
    /// Starting byte offset in the original blob (`group_index * 16_384`).
    pub byte_offset: u64,
    /// Verified plaintext bytes for this chunk group (`<= 16_384` bytes).
    pub data: Vec<u8>,
}

/// Decoded and cryptographically verified contiguous chunk-group slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaoVerifiedSlice {
    /// Total uncompressed blob size declared and verified by the Merkle root.
    pub total_len: u64,
    /// Canonical chunk-group range covered by this slice.
    pub range: BaoChunkRange,
    /// Starting byte offset in the original blob.
    pub byte_offset: u64,
    /// Verified plaintext bytes for the requested range.
    pub data: Vec<u8>,
    /// Verified 16 KiB chunk-group indices contained in `data`.
    pub verified_groups: Vec<u64>,
}

/// One validated wire frame produced by [`BaoStreamEncoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaoEncodedFrame<'a> {
    /// Verified 64-byte Merkle parent hash pair (`left_cv || right_cv`).
    Parent([u8; 64]),
    /// Verified leaf chunk-group plaintext bytes (`<= 16_384` bytes).
    Leaf(&'a [u8]),
}

/// Sans-I/O validated Bao-tree encoder streaming 64-byte parent pairs and
/// 16 KiB leaf chunk groups without double-buffering the encoded stream.
pub struct BaoStreamEncoder<'a> {
    data: &'a [u8],
    outboard: PostOrderMemOutboard<&'a [u8]>,
    iter: ResponseIter,
    stack: Vec<blake3::Hash>,
    total_len: u64,
}

impl<'a> BaoStreamEncoder<'a> {
    /// Create a validated streaming encoder for `chunk_range` over `data` and `outboard`.
    pub fn new(data: &'a [u8], outboard: &'a BaoOutboard, chunk_range: BaoChunkRange) -> Result<Self, BaoStreamError> {
        let data_len = u64::try_from(data.len()).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: u64::MAX,
            max: max_cas_object_bytes_u64(),
        })?;
        if data_len != outboard.total_len() {
            return Err(BaoStreamError::DataLengthMismatch {
                expected: outboard.total_len(),
                actual: data_len,
            });
        }
        let ranges = chunk_range.to_bao_chunk_ranges(data_len)?;
        let tree = outboard.tree();
        let iter = ResponseIter::new(tree, ranges);
        let mut stack = Vec::with_capacity(16);
        stack.push(outboard.root());
        Ok(Self {
            data,
            outboard: outboard.as_mem_outboard(),
            iter,
            stack,
            total_len: data_len,
        })
    }

    /// Total uncompressed blob size in bytes.
    #[must_use]
    pub const fn total_len(&self) -> u64 {
        self.total_len
    }

    /// Produce and validate the next wire frame, returning `Ok(None)` at EOF.
    pub fn next_frame(&mut self) -> Result<Option<BaoEncodedFrame<'a>>, BaoStreamError> {
        let Some(item) = self.iter.next() else {
            return Ok(None);
        };
        match item {
            BaoChunk::Parent {
                is_root,
                left,
                right,
                node,
                ..
            } => self.encode_parent(node, is_root, left, right),
            BaoChunk::Leaf {
                start_chunk,
                size,
                is_root,
                ..
            } => self.encode_leaf(start_chunk, size, is_root),
        }
    }

    fn encode_parent(
        &mut self,
        node: bao_tree::TreeNode,
        is_root: bool,
        left: bool,
        right: bool,
    ) -> Result<Option<BaoEncodedFrame<'a>>, BaoStreamError> {
        let loaded = self.outboard.load(node).map_err(|err| BaoStreamError::EncodeFailed(err.to_string()))?;
        let node_index = node.mid().0.saturating_sub(1);
        let Some((left_hash, right_hash)) = loaded else {
            return Err(BaoStreamError::EncodeFailed(format!("missing-outboard-node:{node_index}")));
        };
        let expected = self.stack.pop().ok_or(BaoStreamError::DecoderStateError("encoder-stack-underflow"))?;
        let actual = compute_parent_cv(&left_hash, &right_hash, is_root);
        if actual != expected {
            return Err(BaoStreamError::ParentHashMismatch { node_index });
        }
        if right {
            self.stack.push(right_hash);
        }
        if left {
            self.stack.push(left_hash);
        }
        let mut pair = [0_u8; 64];
        pair[..32].copy_from_slice(left_hash.as_bytes());
        pair[32..].copy_from_slice(right_hash.as_bytes());
        Ok(Some(BaoEncodedFrame::Parent(pair)))
    }

    fn encode_leaf(
        &mut self,
        start_chunk: ChunkNum,
        size: usize,
        is_root: bool,
    ) -> Result<Option<BaoEncodedFrame<'a>>, BaoStreamError> {
        let expected = self.stack.pop().ok_or(BaoStreamError::DecoderStateError("encoder-leaf-stack-underflow"))?;
        let start_byte = start_chunk.to_bytes();
        let start_idx = usize::try_from(start_byte)
            .map_err(|_| BaoStreamError::EncodeFailed(format!("leaf-offset-overflow:{start_byte}")))?;
        let end_idx = start_idx
            .checked_add(size)
            .ok_or_else(|| BaoStreamError::EncodeFailed("leaf-end-overflow".to_string()))?;
        let slice = self.data.get(start_idx..end_idx).ok_or_else(|| BaoStreamError::DataLengthMismatch {
            expected: u64::try_from(end_idx).unwrap_or(u64::MAX),
            actual: self.total_len,
        })?;
        let actual = compute_subtree_hash(start_chunk.0, slice, is_root);
        if actual != expected {
            return Err(BaoStreamError::LeafHashMismatch {
                group_index: start_chunk.0 / BAO_CHUNKS_PER_GROUP,
                byte_offset: start_byte,
            });
        }
        Ok(Some(BaoEncodedFrame::Leaf(slice)))
    }
}

/// Sans-I/O incremental Bao-tree verifier for chunk-by-chunk streaming decode.
///
/// Callers loop:
/// 1. `let Some(len) = decoder.next_frame_len() else { break; };`
/// 2. Read exactly `len` bytes from the underlying transport.
/// 3. `if let Some(chunk) = decoder.verify_next_frame(&buf)? { ... }`
///
/// Any 1-bit flip in any parent hash pair or 16 KiB leaf chunk fails closed
/// immediately before any subsequent bytes are requested.
pub struct BaoStreamDecoder {
    iter: ResponseIter,
    stack: Vec<blake3::Hash>,
    pending: Option<BaoChunk>,
    total_len: u64,
    canonical_range: BaoChunkRange,
}

impl BaoStreamDecoder {
    /// Construct a fail-closed incremental Bao decoder anchored at `expected_root`.
    pub fn new(
        expected_root: blake3::Hash,
        total_len: u64,
        chunk_range: BaoChunkRange,
    ) -> Result<Self, BaoStreamError> {
        let canonical_range = chunk_range.validate_for_len(total_len)?;
        let ranges = canonical_range.to_bao_chunk_ranges(total_len)?;
        let tree = BaoTree::new(total_len, BAO_BLOCK_SIZE);
        let iter = ResponseIter::new(tree, ranges);
        let mut stack = Vec::with_capacity(16);
        stack.push(expected_root);
        Ok(Self {
            iter,
            stack,
            pending: None,
            total_len,
            canonical_range,
        })
    }

    /// Total uncompressed blob byte length for this stream.
    #[must_use]
    pub const fn total_len(&self) -> u64 {
        self.total_len
    }

    /// Canonical clamped chunk-group range for this stream.
    #[must_use]
    pub const fn canonical_range(&self) -> BaoChunkRange {
        self.canonical_range
    }

    /// Return the exact byte length of the next expected wire frame, or `None`
    /// when all expected Merkle parents and leaf chunk groups have been verified.
    pub fn next_frame_len(&mut self) -> Option<u64> {
        if self.pending.is_none() {
            self.pending = self.iter.next();
        }
        match self.pending {
            Some(BaoChunk::Parent { .. }) => Some(BAO_PARENT_NODE_BYTES),
            Some(BaoChunk::Leaf { size, .. }) => Some(u64::try_from(size).unwrap_or(u64::MAX)),
            None => None,
        }
    }

    /// Return `true` when no further frames remain to be verified.
    pub fn is_finished(&mut self) -> bool {
        self.next_frame_len().is_none()
    }

    /// Verify the next wire frame immediately against the BLAKE3 Merkle stack.
    ///
    /// Returns `Ok(None)` for a verified 64-byte Merkle parent pair, or
    /// `Ok(Some(BaoVerifiedChunk))` for a verified 16 KiB leaf chunk group.
    pub fn verify_next_frame(&mut self, frame: &[u8]) -> Result<Option<BaoVerifiedChunk>, BaoStreamError> {
        if self.pending.is_none() {
            self.pending = self.iter.next();
        }
        let item = self.pending.take().ok_or(BaoStreamError::DecoderStateError("decoder-already-finished"))?;
        match item {
            BaoChunk::Parent {
                is_root,
                left,
                right,
                node,
                ..
            } => self.verify_parent(frame, node.mid().0.saturating_sub(1), is_root, left, right),
            BaoChunk::Leaf {
                start_chunk,
                size,
                is_root,
                ..
            } => self.verify_leaf(frame, start_chunk, size, is_root),
        }
    }

    fn verify_parent(
        &mut self,
        frame: &[u8],
        node_index: u64,
        is_root: bool,
        left: bool,
        right: bool,
    ) -> Result<Option<BaoVerifiedChunk>, BaoStreamError> {
        let actual_len = u64::try_from(frame.len()).unwrap_or(u64::MAX);
        if actual_len != BAO_PARENT_NODE_BYTES {
            return Err(BaoStreamError::UnexpectedFrameSize {
                expected: BAO_PARENT_NODE_BYTES,
                actual: actual_len,
            });
        }
        let mut left_bytes = [0_u8; 32];
        let mut right_bytes = [0_u8; 32];
        left_bytes.copy_from_slice(&frame[..32]);
        right_bytes.copy_from_slice(&frame[32..64]);
        let left_hash = blake3::Hash::from_bytes(left_bytes);
        let right_hash = blake3::Hash::from_bytes(right_bytes);

        let expected = self.stack.pop().ok_or(BaoStreamError::DecoderStateError("decoder-parent-stack-underflow"))?;
        let actual = compute_parent_cv(&left_hash, &right_hash, is_root);
        if actual != expected {
            return Err(BaoStreamError::ParentHashMismatch { node_index });
        }
        if right {
            self.stack.push(right_hash);
        }
        if left {
            self.stack.push(left_hash);
        }
        Ok(None)
    }

    fn verify_leaf(
        &mut self,
        frame: &[u8],
        start_chunk: ChunkNum,
        size: usize,
        is_root: bool,
    ) -> Result<Option<BaoVerifiedChunk>, BaoStreamError> {
        let expected_len = u64::try_from(size).unwrap_or(u64::MAX);
        let actual_len = u64::try_from(frame.len()).unwrap_or(u64::MAX);
        if actual_len != expected_len {
            return Err(BaoStreamError::UnexpectedFrameSize {
                expected: expected_len,
                actual: actual_len,
            });
        }
        let expected = self.stack.pop().ok_or(BaoStreamError::DecoderStateError("decoder-leaf-stack-underflow"))?;
        let actual = compute_subtree_hash(start_chunk.0, frame, is_root);
        let byte_offset = start_chunk.to_bytes();
        let group_index = start_chunk.0 / BAO_CHUNKS_PER_GROUP;
        if actual != expected {
            return Err(BaoStreamError::LeafHashMismatch {
                group_index,
                byte_offset,
            });
        }
        Ok(Some(BaoVerifiedChunk {
            group_index,
            byte_offset,
            data: frame.to_vec(),
        }))
    }
}

/// Compute the canonical Bao-tree outboard for `data`.
pub fn compute_outboard(data: &[u8]) -> Result<BaoOutboard, BaoStreamError> {
    BaoOutboard::compute(data)
}

/// Encode a validated Bao-tree chunk-group range slice prefixed with an 8-byte
/// big-endian `total_len: u64` header.
pub fn encode_verified_range(
    data: &[u8],
    outboard: &BaoOutboard,
    chunk_range: BaoChunkRange,
) -> Result<Vec<u8>, BaoStreamError> {
    let data_len = u64::try_from(data.len()).map_err(|_| BaoStreamError::PayloadTooLarge {
        size: u64::MAX,
        max: max_cas_object_bytes_u64(),
    })?;
    if data_len != outboard.total_len() {
        return Err(BaoStreamError::DataLengthMismatch {
            expected: outboard.total_len(),
            actual: data_len,
        });
    }
    let ranges = chunk_range.to_bao_chunk_ranges(data_len)?;
    let mut encoded = Vec::with_capacity(usize::try_from(BAO_STREAM_HEADER_BYTES).unwrap_or(8));
    encoded.extend_from_slice(&data_len.to_be_bytes());
    encode_ranges_validated(data, outboard.as_mem_outboard(), &ranges, &mut encoded)
        .map_err(|err| BaoStreamError::EncodeFailed(err.to_string()))?;
    Ok(encoded)
}

/// Stream-verify and decode a Bao-encoded slice from any `std::io::Read`,
/// invoking `on_chunk` as soon as each 16 KiB chunk group passes BLAKE3
/// Merkle verification.
///
/// Any 1-bit flip fails closed immediately mid-stream before reading the
/// remaining bytes from `reader`.
pub fn decode_verified_range_from_reader<R, F>(
    expected_root: blake3::Hash,
    chunk_range: BaoChunkRange,
    mut reader: R,
    mut on_chunk: F,
) -> Result<u64, BaoStreamError>
where
    R: Read,
    F: FnMut(BaoVerifiedChunk) -> Result<(), BaoStreamError>,
{
    let mut len_buf = [0_u8; 8];
    reader.read_exact(&mut len_buf).map_err(|err| BaoStreamError::TruncatedStream {
        detail: format!("read-total-len-header:{err}"),
    })?;
    let total_len = u64::from_be_bytes(len_buf);
    let mut decoder = BaoStreamDecoder::new(expected_root, total_len, chunk_range)?;
    let mut frame_buf = Vec::with_capacity(usize::try_from(BAO_CHUNK_GROUP_BYTES).unwrap_or(16_384));

    while let Some(frame_len) = decoder.next_frame_len() {
        let frame_usize = usize::try_from(frame_len).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: frame_len,
            max: max_cas_object_bytes_u64(),
        })?;
        frame_buf.resize(frame_usize, 0);
        if frame_usize > 0 {
            reader.read_exact(&mut frame_buf).map_err(|err| BaoStreamError::TruncatedStream {
                detail: format!("read-bao-frame:{frame_usize}:{err}"),
            })?;
        }
        if let Some(chunk) = decoder.verify_next_frame(&frame_buf)? {
            on_chunk(chunk)?;
        }
    }

    let mut trailing = [0_u8; 1];
    let extra = reader.read(&mut trailing).map_err(|err| BaoStreamError::TruncatedStream {
        detail: format!("check-trailing-eof:{err}"),
    })?;
    if extra > 0 {
        return Err(BaoStreamError::TrailingBytes {
            count: u64::try_from(extra).unwrap_or(1),
        });
    }

    Ok(total_len)
}

/// Verify and decode an in-memory Bao-encoded range slice chunk-by-chunk.
pub fn decode_verified_range(
    expected_root: blake3::Hash,
    chunk_range: BaoChunkRange,
    encoded: &[u8],
) -> Result<BaoVerifiedSlice, BaoStreamError> {
    let mut data = Vec::new();
    let mut verified_groups = Vec::new();
    let mut first_offset: Option<u64> = None;

    let total_len = decode_verified_range_from_reader(expected_root, chunk_range, Cursor::new(encoded), |chunk| {
        if first_offset.is_none() {
            first_offset = Some(chunk.byte_offset);
        }
        if total_chunk_groups_present_data(&chunk) {
            verified_groups.push(chunk.group_index);
            data.extend_from_slice(&chunk.data);
        }
        Ok(())
    })?;

    let canonical_range = chunk_range.validate_for_len(total_len)?;
    let (expected_start, expected_end) = canonical_range.byte_bounds(total_len)?;
    let expected_slice_len = expected_end.saturating_sub(expected_start);
    let actual_slice_len = u64::try_from(data.len()).unwrap_or(u64::MAX);
    if actual_slice_len != expected_slice_len {
        return Err(BaoStreamError::DataLengthMismatch {
            expected: expected_slice_len,
            actual: actual_slice_len,
        });
    }

    Ok(BaoVerifiedSlice {
        total_len,
        range: canonical_range,
        byte_offset: first_offset.unwrap_or(expected_start),
        data,
        verified_groups,
    })
}

fn total_chunk_groups_present_data(chunk: &BaoVerifiedChunk) -> bool {
    !chunk.data.is_empty()
}

/// Compute the minimal, sorted, disjoint list of missing 16 KiB chunk-group
/// ranges for a blob of `total_len` bytes given `received_chunks`.
///
/// Duplicate or out-of-bounds indices in `received_chunks` are safely ignored.
/// Interrupted transfers can request each returned `BaoChunkRange` to resume
/// cleanly with zero redundant re-transfer.
#[must_use]
pub fn compute_missing_chunk_ranges(total_len: u64, received_chunks: &[u64]) -> Vec<BaoChunkRange> {
    let total_groups = total_chunk_groups(total_len);
    if total_groups == 0 {
        return Vec::new();
    }

    let mut received = BTreeSet::new();
    for &group in received_chunks {
        if group < total_groups {
            received.insert(group);
        }
    }

    let mut missing = Vec::new();
    let mut cursor = 0_u64;
    for group in received {
        if cursor < group {
            missing.push(BaoChunkRange {
                start_group: cursor,
                end_group: Some(group),
            });
        }
        cursor = group.saturating_add(1);
    }
    if cursor < total_groups {
        missing.push(BaoChunkRange {
            start_group: cursor,
            end_group: Some(total_groups),
        });
    }
    missing
}

/// Pure in-memory accumulator for reassembling multi-part resumed Bao range
/// transfers and verifying completeness against the canonical BLAKE3 root.
#[derive(Debug, Clone)]
pub struct BaoResumeAccumulator {
    expected_root: blake3::Hash,
    total_len: u64,
    buffer: Vec<u8>,
    received_groups: BTreeSet<u64>,
}

impl BaoResumeAccumulator {
    /// Allocate a bounded reassembly buffer for a blob of `total_len` bytes.
    pub fn new(expected_root: blake3::Hash, total_len: u64) -> Result<Self, BaoStreamError> {
        validate_bao_payload_len(total_len)?;
        let len_usize = usize::try_from(total_len).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: total_len,
            max: max_cas_object_bytes_u64(),
        })?;
        Ok(Self {
            expected_root,
            total_len,
            buffer: vec![0_u8; len_usize],
            received_groups: BTreeSet::new(),
        })
    }

    /// Total expected uncompressed blob length in bytes.
    #[must_use]
    pub const fn total_len(&self) -> u64 {
        self.total_len
    }

    /// Sorted list of 16 KiB chunk-group indices already verified and stored.
    #[must_use]
    pub fn received_groups(&self) -> Vec<u64> {
        self.received_groups.iter().copied().collect()
    }

    /// Insert one verified 16 KiB chunk group at its canonical byte offset.
    pub fn insert_verified_chunk(&mut self, chunk: &BaoVerifiedChunk) -> Result<(), BaoStreamError> {
        if self.total_len == 0 {
            if !chunk.data.is_empty() || chunk.byte_offset != 0 {
                return Err(BaoStreamError::DataLengthMismatch {
                    expected: 0,
                    actual: u64::try_from(chunk.data.len()).unwrap_or(u64::MAX),
                });
            }
            return Ok(());
        }
        let total_groups = total_chunk_groups(self.total_len);
        if chunk.group_index >= total_groups {
            return Err(BaoStreamError::RangeOutOfBounds {
                start_group: chunk.group_index,
                total_groups,
            });
        }
        let expected_offset =
            chunk.group_index.checked_mul(BAO_CHUNK_GROUP_BYTES).ok_or(BaoStreamError::RangeOutOfBounds {
                start_group: chunk.group_index,
                total_groups,
            })?;
        if chunk.byte_offset != expected_offset {
            return Err(BaoStreamError::DataLengthMismatch {
                expected: expected_offset,
                actual: chunk.byte_offset,
            });
        }
        let expected_end = expected_offset.saturating_add(BAO_CHUNK_GROUP_BYTES).min(self.total_len);
        let expected_len = expected_end.saturating_sub(expected_offset);
        let actual_len = u64::try_from(chunk.data.len()).unwrap_or(u64::MAX);
        if actual_len != expected_len {
            return Err(BaoStreamError::DataLengthMismatch {
                expected: expected_len,
                actual: actual_len,
            });
        }
        let start = usize::try_from(expected_offset).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: expected_offset,
            max: max_cas_object_bytes_u64(),
        })?;
        let end = usize::try_from(expected_end).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: expected_end,
            max: max_cas_object_bytes_u64(),
        })?;
        self.buffer[start..end].copy_from_slice(&chunk.data);
        self.received_groups.insert(chunk.group_index);
        Ok(())
    }

    /// Insert an entire verified contiguous chunk-group slice.
    pub fn insert_verified_slice(&mut self, slice: &BaoVerifiedSlice) -> Result<(), BaoStreamError> {
        if slice.total_len != self.total_len {
            return Err(BaoStreamError::DataLengthMismatch {
                expected: self.total_len,
                actual: slice.total_len,
            });
        }
        if self.total_len == 0 {
            if !slice.data.is_empty() {
                return Err(BaoStreamError::DataLengthMismatch {
                    expected: 0,
                    actual: u64::try_from(slice.data.len()).unwrap_or(u64::MAX),
                });
            }
            return Ok(());
        }
        let (expected_start, expected_end) = slice.range.byte_bounds(self.total_len)?;
        let expected_len = expected_end.saturating_sub(expected_start);
        let actual_len = u64::try_from(slice.data.len()).unwrap_or(u64::MAX);
        if slice.byte_offset != expected_start || actual_len != expected_len {
            return Err(BaoStreamError::DataLengthMismatch {
                expected: expected_len,
                actual: actual_len,
            });
        }
        let start = usize::try_from(expected_start).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: expected_start,
            max: max_cas_object_bytes_u64(),
        })?;
        let end = usize::try_from(expected_end).map_err(|_| BaoStreamError::PayloadTooLarge {
            size: expected_end,
            max: max_cas_object_bytes_u64(),
        })?;
        self.buffer[start..end].copy_from_slice(&slice.data);
        for &group in &slice.verified_groups {
            if group < total_chunk_groups(self.total_len) {
                self.received_groups.insert(group);
            }
        }
        Ok(())
    }

    /// Compute the remaining missing 16 KiB chunk-group ranges needed to finish.
    #[must_use]
    pub fn missing_ranges(&self) -> Vec<BaoChunkRange> {
        let received = self.received_groups();
        compute_missing_chunk_ranges(self.total_len, &received)
    }

    /// Return `true` when every 16 KiB chunk group of the blob has been verified.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.missing_ranges().is_empty()
    }

    /// Finalize reassembly, verifying completeness and whole-blob BLAKE3 root hash.
    pub fn finish(self) -> Result<Vec<u8>, BaoStreamError> {
        let missing = self.missing_ranges();
        if !missing.is_empty() {
            return Err(BaoStreamError::IncompleteReassembly {
                missing_count: u64::try_from(missing.len()).unwrap_or(u64::MAX),
            });
        }
        let actual_root = blake3::hash(&self.buffer);
        if actual_root != self.expected_root {
            return Err(BaoStreamError::RootMismatch {
                expected: self.expected_root.to_hex().to_string(),
                actual: actual_root.to_hex().to_string(),
            });
        }
        assert_eq!(actual_root, self.expected_root);
        Ok(self.buffer)
    }
}

/// Parsed `GET_BAO` wire request on `/onix/mantle-cas/1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaoGetRequest {
    pub object_id: CasObjectId,
    pub range: BaoChunkRange,
}

/// Format a `GET_BAO` wire request line for `/onix/mantle-cas/1`.
///
/// - Full stream: `GET_BAO /v1/cas/objects/<64-hex> HTTP/1.1\r\n`
/// - Bounded range: `GET_BAO /v1/cas/objects/<64-hex>/chunks/<start>..<end> HTTP/1.1\r\n`
/// - Open range: `GET_BAO /v1/cas/objects/<64-hex>/chunks/<start>.. HTTP/1.1\r\n`
#[must_use]
pub fn format_bao_request_line(object_id: &CasObjectId, range: BaoChunkRange) -> String {
    if range == BaoChunkRange::all() {
        format!("{BAO_GET_METHOD} {} HTTP/1.1\r\n", object_id.object_path())
    } else {
        match range.end_group {
            Some(end) => format!(
                "{BAO_GET_METHOD} {}{BAO_CHUNKS_SUBPATH}{}..{end} HTTP/1.1\r\n",
                object_id.object_path(),
                range.start_group
            ),
            None => format!(
                "{BAO_GET_METHOD} {}{BAO_CHUNKS_SUBPATH}{}.. HTTP/1.1\r\n",
                object_id.object_path(),
                range.start_group
            ),
        }
    }
}

/// Parse a `GET_BAO` request line on `/onix/mantle-cas/1`.
///
/// Returns `Ok(None)` when the request line does not use the `GET_BAO` method
/// so existing `GET`/`PUT`/`HEALTH`/`METRICS` handling remains 100% untouched.
pub fn parse_bao_request_line(line: &str) -> Result<Option<BaoGetRequest>, CasHttpError> {
    if !line.starts_with(BAO_GET_METHOD) {
        return Ok(None);
    }
    if line.len() > MAX_HTTP_REQUEST_LINE_BYTES {
        return Err(CasHttpError::MalformedRequest("bao-request-line-length".to_string()));
    }
    let mut parts = line.split(' ');
    let Some(method) = parts.next() else {
        return Ok(None);
    };
    if method != BAO_GET_METHOD {
        return Ok(None);
    }
    let Some(path) = parts.next() else {
        return Err(CasHttpError::MalformedRequest("bao-missing-path".to_string()));
    };
    let Some(version) = parts.next() else {
        return Err(CasHttpError::MalformedRequest("bao-missing-http-version".to_string()));
    };
    if parts.next().is_some() {
        return Err(CasHttpError::MalformedRequest("bao-extra-request-line-tokens".to_string()));
    }
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(CasHttpError::MalformedRequest(format!("bao-unsupported-version:{version}")));
    }
    parse_bao_request_path(path).map(Some)
}

fn parse_bao_request_path(path: &str) -> Result<BaoGetRequest, CasHttpError> {
    if path.is_empty()
        || !path.starts_with(CAS_OBJECTS_PREFIX)
        || path.contains('?')
        || path.contains('#')
        || path.contains('\\')
        || path.contains("..") && !path.contains(BAO_CHUNKS_SUBPATH)
    {
        return Err(CasHttpError::MalformedRequest(format!("bao-invalid-path:{path}")));
    }
    let rest = &path[CAS_OBJECTS_PREFIX.len()..];
    match rest.split_once(BAO_CHUNKS_SUBPATH) {
        None => {
            if rest.contains('/') {
                return Err(CasHttpError::InvalidObjectId(rest.to_string()));
            }
            let object_id = CasObjectId::parse(rest)?;
            Ok(BaoGetRequest {
                object_id,
                range: BaoChunkRange::all(),
            })
        }
        Some((raw_id, raw_range)) => {
            if raw_id.contains('/') || raw_range.contains('/') {
                return Err(CasHttpError::MalformedRequest(format!("bao-invalid-range-path:{path}")));
            }
            let object_id = CasObjectId::parse(raw_id)?;
            let range = parse_chunk_range_spec(raw_range)?;
            Ok(BaoGetRequest { object_id, range })
        }
    }
}

fn parse_chunk_range_spec(raw: &str) -> Result<BaoChunkRange, CasHttpError> {
    let Some((start_str, end_str)) = raw.split_once("..") else {
        return Err(CasHttpError::MalformedRequest(format!("bao-invalid-chunk-range:{raw}")));
    };
    if start_str.is_empty() || end_str.contains("..") {
        return Err(CasHttpError::MalformedRequest(format!("bao-invalid-chunk-range:{raw}")));
    }
    let start_group = start_str
        .parse::<u64>()
        .map_err(|_| CasHttpError::MalformedRequest(format!("bao-invalid-chunk-start:{start_str}")))?;
    let end_group = if end_str.is_empty() {
        None
    } else {
        let parsed = end_str
            .parse::<u64>()
            .map_err(|_| CasHttpError::MalformedRequest(format!("bao-invalid-chunk-end:{end_str}")))?;
        Some(parsed)
    };
    BaoChunkRange::new(start_group, end_group).map_err(|err| CasHttpError::MalformedRequest(err.to_string()))
}

fn validate_bao_payload_len(size: u64) -> Result<(), BaoStreamError> {
    let max = max_cas_object_bytes_u64();
    if size > max {
        return Err(BaoStreamError::PayloadTooLarge { size, max });
    }
    assert!(size <= max);
    Ok(())
}

fn compute_parent_cv(left_child: &blake3::Hash, right_child: &blake3::Hash, is_root: bool) -> blake3::Hash {
    let left_cv: ChainingValue = *left_child.as_bytes();
    let right_cv: ChainingValue = *right_child.as_bytes();
    if is_root {
        merge_subtrees_root(&left_cv, &right_cv, Mode::Hash)
    } else {
        blake3::Hash::from(merge_subtrees_non_root(&left_cv, &right_cv, Mode::Hash))
    }
}

fn compute_subtree_hash(start_chunk: u64, data: &[u8], is_root: bool) -> blake3::Hash {
    if is_root {
        debug_assert_eq!(start_chunk, 0);
        blake3::hash(data)
    } else {
        let mut hasher = blake3::Hasher::new();
        hasher.set_input_offset(start_chunk.saturating_mul(BAO_BLAKE3_CHUNK_BYTES));
        hasher.update(data);
        let cv: ChainingValue = hasher.finalize_non_root();
        blake3::Hash::from(cv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deterministic_payload(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..len {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    #[test]
    fn roundtrip_bao_encode_decode_across_payload_sizes_matches_blake3_root() {
        let sizes = [
            0_usize, 1, 513, 1_024, 16_384, 16_385, 32_768, 100_000, 131_072, 180_225,
        ];
        for size in sizes {
            let payload = deterministic_payload(size);
            let expected_root = blake3::hash(&payload);
            let outboard = compute_outboard(&payload).expect("compute outboard");
            assert_eq!(outboard.root(), expected_root, "root mismatch for size={size}");
            assert_eq!(outboard.total_len(), size as u64);

            let encoded = encode_verified_range(&payload, &outboard, BaoChunkRange::all()).expect("encode full range");
            let decoded =
                decode_verified_range(expected_root, BaoChunkRange::all(), &encoded).expect("decode full range");
            assert_eq!(decoded.total_len, size as u64);
            assert_eq!(decoded.byte_offset, 0);
            assert_eq!(decoded.data, payload);
            assert_eq!(blake3::hash(&decoded.data), expected_root);

            // Cross-check BaoStreamEncoder produces bit-identical bytes to encode_ranges_validated.
            let mut streamed = Vec::with_capacity(encoded.len());
            streamed.extend_from_slice(&(size as u64).to_be_bytes());
            let mut encoder = BaoStreamEncoder::new(&payload, &outboard, BaoChunkRange::all()).expect("encoder");
            while let Some(frame) = encoder.next_frame().expect("next frame") {
                match frame {
                    BaoEncodedFrame::Parent(pair) => streamed.extend_from_slice(&pair),
                    BaoEncodedFrame::Leaf(bytes) => streamed.extend_from_slice(bytes),
                }
            }
            assert_eq!(streamed, encoded, "streaming encoder must match encode_verified_range for size={size}");
        }
    }

    #[test]
    fn bit_flip_tamper_on_first_middle_and_last_chunk_fails_closed_mid_stream() {
        // 8 chunk groups = 128 KiB
        let payload = deterministic_payload(8 * 16_384);
        let expected_root = blake3::hash(&payload);
        let outboard = compute_outboard(&payload).expect("outboard");
        let encoded = encode_verified_range(&payload, &outboard, BaoChunkRange::all()).expect("encode");

        // Locate each leaf chunk offset in the encoded stream by tracking frame boundaries.
        let mut leaf_positions: Vec<(u64, usize)> = Vec::new();
        let mut cursor = 8_usize;
        let mut encoder = BaoStreamEncoder::new(&payload, &outboard, BaoChunkRange::all()).expect("encoder");
        let mut group = 0_u64;
        while let Some(frame) = encoder.next_frame().expect("frame") {
            match frame {
                BaoEncodedFrame::Parent(_) => cursor += 64,
                BaoEncodedFrame::Leaf(bytes) => {
                    leaf_positions.push((group, cursor));
                    cursor += bytes.len();
                    group += 1;
                }
            }
        }
        assert_eq!(leaf_positions.len(), 8);

        for &(target_group, wire_offset) in &[leaf_positions[0], leaf_positions[4], leaf_positions[7]] {
            let mut tampered = encoded.clone();
            tampered[wire_offset + 17] ^= 0x01;

            let mut verified_before_failure = Vec::new();
            let err = decode_verified_range_from_reader(
                expected_root,
                BaoChunkRange::all(),
                Cursor::new(&tampered),
                |chunk| {
                    verified_before_failure.push(chunk.group_index);
                    Ok(())
                },
            )
            .expect_err("tampered chunk must fail closed");

            assert_eq!(err, BaoStreamError::LeafHashMismatch {
                group_index: target_group,
                byte_offset: target_group * BAO_CHUNK_GROUP_BYTES,
            });
            // Only chunks strictly before target_group should have been yielded before mid-stream abort!
            let expected_prefix: Vec<u64> = (0..target_group).collect();
            assert_eq!(verified_before_failure, expected_prefix);
        }

        // Also test flipping 1 bit in the root Merkle parent hash pair (offset 8): fails immediately with 0
        // chunks!
        let mut tampered_parent = encoded.clone();
        tampered_parent[8] ^= 0x80;
        let mut chunks_seen = 0_u64;
        let parent_err = decode_verified_range_from_reader(
            expected_root,
            BaoChunkRange::all(),
            Cursor::new(&tampered_parent),
            |_| {
                chunks_seen += 1;
                Ok(())
            },
        )
        .expect_err("tampered parent must fail immediately");
        assert!(matches!(parent_err, BaoStreamError::ParentHashMismatch { .. }));
        assert_eq!(chunks_seen, 0);
    }

    #[test]
    fn interrupted_transfer_resume_plans_missing_ranges_and_reassembles_bit_identically() {
        // 115_000 bytes -> 8 chunk groups (7 full 16 KiB + 1 partial 312-byte group)
        let payload = deterministic_payload(115_000);
        let expected_root = blake3::hash(&payload);
        let outboard = compute_outboard(&payload).expect("outboard");

        let mut acc = BaoResumeAccumulator::new(expected_root, payload.len() as u64).expect("acc");
        assert_eq!(acc.missing_ranges(), vec![BaoChunkRange {
            start_group: 0,
            end_group: Some(8),
        }]);

        // Simulate initial transfer interrupted after receiving groups 0..3.
        let part1_range = BaoChunkRange::new(0, Some(3)).expect("range 0..3");
        let part1_wire = encode_verified_range(&payload, &outboard, part1_range).expect("encode part1");
        let part1_slice = decode_verified_range(expected_root, part1_range, &part1_wire).expect("decode part1");
        assert_eq!(part1_slice.verified_groups, vec![0, 1, 2]);
        acc.insert_verified_slice(&part1_slice).expect("insert part1");

        // Also simulate an out-of-order range 5..6 already present, leaving gaps 3..5 and 6..8.
        let part2_range = BaoChunkRange::new(5, Some(6)).expect("range 5..6");
        let part2_wire = encode_verified_range(&payload, &outboard, part2_range).expect("encode part2");
        let part2_slice = decode_verified_range(expected_root, part2_range, &part2_wire).expect("decode part2");
        acc.insert_verified_slice(&part2_slice).expect("insert part2");

        let missing = acc.missing_ranges();
        assert_eq!(missing, vec![
            BaoChunkRange {
                start_group: 3,
                end_group: Some(5),
            },
            BaoChunkRange {
                start_group: 6,
                end_group: Some(8),
            },
        ]);
        assert!(!acc.is_complete());

        // Resume by fetching ONLY the missing ranges — zero redundant re-transfer.
        for range in missing {
            let wire = encode_verified_range(&payload, &outboard, range).expect("encode resume range");
            let slice = decode_verified_range(expected_root, range, &wire).expect("decode resume range");
            acc.insert_verified_slice(&slice).expect("insert resume slice");
        }

        assert!(acc.is_complete());
        let reassembled = acc.finish().expect("finish reassembly");
        assert_eq!(reassembled, payload);
        assert_eq!(blake3::hash(&reassembled), expected_root);
    }

    #[test]
    fn compute_missing_chunk_ranges_handles_empty_duplicates_and_out_of_bounds() {
        assert!(compute_missing_chunk_ranges(0, &[]).is_empty());
        assert_eq!(compute_missing_chunk_ranges(16_384, &[]), vec![BaoChunkRange {
            start_group: 0,
            end_group: Some(1),
        }]);
        assert!(compute_missing_chunk_ranges(16_384, &[0, 0, 99]).is_empty());
        assert_eq!(compute_missing_chunk_ranges(6 * 16_384, &[4, 1, 1, 999]), vec![
            BaoChunkRange {
                start_group: 0,
                end_group: Some(1),
            },
            BaoChunkRange {
                start_group: 2,
                end_group: Some(4),
            },
            BaoChunkRange {
                start_group: 5,
                end_group: Some(6),
            },
        ]);
    }

    #[test]
    fn bao_request_line_roundtrips_and_leaves_legacy_requests_untouched() {
        let id = CasObjectId::from_bytes(b"mantle-bao-wire-test");

        let full_line = format_bao_request_line(&id, BaoChunkRange::all());
        let parsed_full = parse_bao_request_line(full_line.trim_end_matches("\r\n"))
            .expect("parse full")
            .expect("some bao request");
        assert_eq!(parsed_full.object_id, id);
        assert_eq!(parsed_full.range, BaoChunkRange::all());

        let bounded = BaoChunkRange::new(2, Some(7)).expect("range 2..7");
        let bounded_line = format_bao_request_line(&id, bounded);
        let parsed_bounded = parse_bao_request_line(bounded_line.trim_end_matches("\r\n"))
            .expect("parse bounded")
            .expect("some bounded request");
        assert_eq!(parsed_bounded.range, bounded);

        let open = BaoChunkRange::new(4, None).expect("range 4..");
        let open_line = format_bao_request_line(&id, open);
        let parsed_open = parse_bao_request_line(open_line.trim_end_matches("\r\n"))
            .expect("parse open")
            .expect("some open request");
        assert_eq!(parsed_open.range, open);

        // Legacy GET/PUT/HEALTH lines return Ok(None).
        assert_eq!(parse_bao_request_line("GET /v1/cas/health HTTP/1.1").expect("legacy get"), None);
        assert_eq!(parse_bao_request_line(&format!("PUT /v1/cas/objects/{id} HTTP/1.1")).expect("legacy put"), None);

        // Malformed GET_BAO ranges fail closed.
        assert!(parse_bao_request_line(&format!("GET_BAO /v1/cas/objects/{id}/chunks/5..2 HTTP/1.1")).is_err());
        assert!(parse_bao_request_line(&format!("GET_BAO /v1/cas/objects/{id}/chunks/abc..3 HTTP/1.1")).is_err());
        assert!(parse_bao_request_line("GET_BAO /v1/cas/objects/not-a-hash HTTP/1.1").is_err());
    }
}
