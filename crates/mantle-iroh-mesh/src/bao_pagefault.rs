//! Zero-materialization Bao-verified page-fault witness and pure-Rust ELF64 prefetch planner.
//!
//! Provides:
//! - [`VerifiedBaoRangePage`]: a sealed linear cryptographic witness proving that a faulted byte
//!   page was verified against a `bao-tree` Merkle outboard proof matching `root_digest`. External
//!   callers cannot construct, mutate, `Clone`, `Copy`, `Default`, or `Deserialize` it.
//! - [`verify_bao_range_page`]: synchronous verification of an encoded `bao-tree` range slice
//!   against an expected [`Blake3Hex`] root digest.
//! - [`fetch_verified_bao_page`] / [`fetch_verified_bao_page_with_endpoint`]: live Iroh 1.5.0 QUIC
//!   range faulting that yields a sealed [`VerifiedBaoRangePage`].
//! - [`plan_elf_prefetch_ranges`] / [`inspect_elf_prefetch_plan`]: zero-`unsafe`, zero-subprocess
//!   bounded ELF64 `PT_LOAD` / `PT_DYNAMIC` / `DT_NEEDED` prefetch planner aligned to 16 KiB
//!   [`BAO_CHUNK_GROUP_BYTES`] boundaries.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fmt;
use std::io::Cursor;
use std::time::Duration;

use bao_tree::BaoTree;
use bao_tree::ChunkNum;
use bao_tree::ChunkRanges;
use bao_tree::io::BaoContentItem;
use bao_tree::io::sync::DecodeResponseIter;
use mantle_store_contract::Blake3Hex;

use crate::bao_outboard_cas::BAO_BLOCK_SIZE;
use crate::bao_range_stream::BAO_CHUNK_GROUP_BYTES;
use crate::bao_range_stream::BaoRangeError;
use crate::bao_range_stream::BlobTicket;
use crate::bao_range_stream::Endpoint;
use crate::bao_range_stream::MAX_RANGE_FETCH_BYTES;
use crate::bao_range_stream::RangeFetchResult;
use crate::bao_range_stream::fetch_bao_verified_byte_range;
use crate::bao_range_stream::fetch_bao_verified_byte_range_with_endpoint_timeout;
use crate::bao_range_stream::fetch_bao_verified_byte_range_with_options;
use crate::bao_range_stream::parse_raw_blob_ticket;
use crate::parse_blake3_hex;

/// ELF64 magic bytes (`\x7fELF`).
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];

/// `EI_CLASS` value for 64-bit ELF binaries (`ELFCLASS64`).
const ELFCLASS64: u8 = 2;

/// `EI_DATA` value for two's-complement little-endian (`ELFDATA2LSB`).
const ELFDATA2LSB: u8 = 1;

/// `EI_DATA` value for two's-complement big-endian (`ELFDATA2MSB`).
const ELFDATA2MSB: u8 = 2;

/// `EI_VERSION` value for current ELF format (`EV_CURRENT`).
const EV_CURRENT: u8 = 1;

/// Minimum byte length of an ELF64 file header (`Elf64_Ehdr`).
const ELF64_EHDR_BYTES: usize = 64;

/// Minimum byte length of an ELF64 program header entry (`Elf64_Phdr`).
const ELF64_PHDR_BYTES: usize = 56;

/// Byte length of an ELF64 dynamic table entry (`Elf64_Dyn`).
const ELF64_DYN_BYTES: usize = 16;

/// ELF program header type: loadable segment.
const PT_LOAD: u32 = 1;

/// ELF program header type: dynamic linking information.
const PT_DYNAMIC: u32 = 2;

/// ELF program header type: program interpreter path.
const PT_INTERP: u32 = 3;

/// ELF segment permission flag: executable.
const PF_X: u32 = 0x1;

/// ELF segment permission flag: writable.
const PF_W: u32 = 0x2;

/// ELF segment permission flag: readable.
const PF_R: u32 = 0x4;

/// ELF dynamic entry tag: marks end of `_DYNAMIC` array.
const DT_NULL: u64 = 0;

/// ELF dynamic entry tag: string-table offset of a needed shared library name.
const DT_NEEDED: u64 = 1;

/// ELF dynamic entry tag: virtual address of `.dynstr` string table.
const DT_STRTAB: u64 = 5;

/// ELF dynamic entry tag: size in bytes of `.dynstr` string table.
const DT_STRSZ: u64 = 10;

/// Maximum number of ELF64 program headers inspected from the initial faulted page.
pub const MAX_ELF_PHDRS: usize = 64;

/// Maximum number of `Elf64_Dyn` entries scanned when `PT_DYNAMIC` is in the header page.
pub const MAX_ELF_DYNAMIC_ENTRIES: usize = 256;

/// Maximum number of `DT_NEEDED` shared-library names extracted by [`inspect_elf_prefetch_plan`].
pub const MAX_ELF_DT_NEEDED: usize = 32;

/// Maximum length in bytes of a single extracted `DT_NEEDED` library name.
const MAX_DT_NEEDED_NAME_BYTES: usize = 256;

/// Maximum number of aligned prefetch windows emitted by [`plan_elf_prefetch_ranges`].
pub const MAX_ELF_PREFETCH_WINDOWS: usize = 16;

/// Maximum number of 16 KiB Bao chunk groups prefetched per ELF segment (32 KiB).
pub const MAX_ELF_PREFETCH_GROUPS_PER_SEGMENT: u64 = 2;

/// Hard upper bound on total bytes planned across all ELF prefetch windows (128 KiB).
pub const MAX_ELF_PREFETCH_TOTAL_BYTES: u64 = 8 * BAO_CHUNK_GROUP_BYTES;

/// Fail-closed error returned by Bao page-fault verification and Iroh QUIC range faulting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BaoPageFaultError {
    /// Root digest could not be decoded into a 32-byte BLAKE3 hash.
    InvalidRootDigest { detail: String },
    /// Peer ticket hash did not match the caller's expected root digest.
    RootDigestMismatch { expected: Blake3Hex, actual: Blake3Hex },
    /// Requested byte range overflowed 64-bit arithmetic.
    RangeOverflow { byte_offset: u64, requested_len: usize },
    /// Requested byte range exceeded [`MAX_RANGE_FETCH_BYTES`].
    RangeTooLarge { requested_len: usize, max_len: usize },
    /// Requested byte offset exceeded the declared blob size.
    OffsetOutOfBounds { byte_offset: u64, total_blob_bytes: u64 },
    /// Bao Merkle outboard proof verification failed (tampered payload, tampered proof, or
    /// truncation).
    ProofMismatch { detail: String },
    /// Underlying Iroh transport, ticket, protocol, or timeout failure.
    Transport(BaoRangeError),
}

impl fmt::Display for BaoPageFaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRootDigest { detail } => {
                write!(f, "invalid BLAKE3 root digest: {detail}")
            }
            Self::RootDigestMismatch { expected, actual } => {
                write!(f, "Bao page-fault root digest mismatch: expected {expected}, ticket names {actual}")
            }
            Self::RangeOverflow {
                byte_offset,
                requested_len,
            } => {
                write!(f, "Bao page-fault range overflow: offset={byte_offset}, len={requested_len}")
            }
            Self::RangeTooLarge { requested_len, max_len } => {
                write!(f, "Bao page-fault length {requested_len} exceeds max bound {max_len} bytes")
            }
            Self::OffsetOutOfBounds {
                byte_offset,
                total_blob_bytes,
            } => {
                write!(f, "Bao page-fault offset {byte_offset} exceeds blob size {total_blob_bytes} bytes")
            }
            Self::ProofMismatch { detail } => {
                write!(f, "Bao Merkle proof verification failed: {detail}")
            }
            Self::Transport(err) => write!(f, "Iroh Bao page-fault transport error: {err}"),
        }
    }
}

impl std::error::Error for BaoPageFaultError {}

impl From<BaoRangeError> for BaoPageFaultError {
    fn from(err: BaoRangeError) -> Self {
        match err {
            BaoRangeError::BaoVerificationFailed { detail } => Self::ProofMismatch { detail },
            BaoRangeError::RangeOverflow { offset, len } => Self::RangeOverflow {
                byte_offset: offset,
                requested_len: len,
            },
            BaoRangeError::RangeTooLarge { requested, max } => Self::RangeTooLarge {
                requested_len: requested,
                max_len: max,
            },
            other => Self::Transport(other),
        }
    }
}

/// Sealed linear witness attesting that `bytes` at `byte_offset` were cryptographically
/// verified against a `bao-tree` Merkle outboard proof matching `root_digest`.
///
/// # Security Invariants
///
/// External code cannot construct a `VerifiedBaoRangePage` directly:
///
/// ```compile_fail
/// use mantle_iroh_mesh::Blake3Hex;
/// use mantle_iroh_mesh::bao_pagefault::VerifiedBaoRangePage;
///
/// let root = Blake3Hex::parse(&"0".repeat(64)).unwrap();
/// let _forged = VerifiedBaoRangePage {
///     root_digest: root,
///     byte_offset: 0,
///     bytes: Vec::new(),
///     chunk_group_index: 0,
///     proof_bytes_verified: 0,
///     total_blob_bytes: 0,
/// };
/// ```
///
/// External code cannot mutate any field of a `VerifiedBaoRangePage`:
///
/// ```compile_fail
/// use mantle_iroh_mesh::bao_pagefault::VerifiedBaoRangePage;
///
/// fn mutate_verified_page(page: &mut VerifiedBaoRangePage) {
///     page.bytes.push(0xff);
/// }
/// ```
///
/// `VerifiedBaoRangePage` is linear and does not implement `Clone`:
///
/// ```compile_fail
/// use mantle_iroh_mesh::bao_pagefault::VerifiedBaoRangePage;
///
/// fn require_clone<T: Clone>() {}
/// fn main() {
///     require_clone::<VerifiedBaoRangePage>();
/// }
/// ```
///
/// `VerifiedBaoRangePage` does not implement `Default`:
///
/// ```compile_fail
/// use mantle_iroh_mesh::bao_pagefault::VerifiedBaoRangePage;
///
/// fn require_default<T: Default>() {}
/// fn main() {
///     require_default::<VerifiedBaoRangePage>();
/// }
/// ```
///
/// `VerifiedBaoRangePage` cannot be forged via `serde::Deserialize`:
///
/// ```compile_fail
/// use mantle_iroh_mesh::bao_pagefault::VerifiedBaoRangePage;
///
/// fn require_deserialize<'de, T: serde::Deserialize<'de>>() {}
/// fn main() {
///     require_deserialize::<VerifiedBaoRangePage>();
/// }
/// ```
#[derive(Debug, Eq, PartialEq)]
pub struct VerifiedBaoRangePage {
    root_digest: Blake3Hex,
    byte_offset: u64,
    bytes: Vec<u8>,
    chunk_group_index: u64,
    proof_bytes_verified: u64,
    total_blob_bytes: u64,
}

impl VerifiedBaoRangePage {
    /// Canonical lowercase 64-hex BLAKE3 root digest verified for this page.
    #[must_use]
    pub fn root_digest(&self) -> &Blake3Hex {
        &self.root_digest
    }

    /// Byte offset within the blob where [`Self::bytes`] starts.
    #[must_use]
    pub fn byte_offset(&self) -> u64 {
        self.byte_offset
    }

    /// Cryptographically verified payload bytes for this faulted range.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// 16 KiB Bao chunk-group index (`byte_offset / BAO_CHUNK_GROUP_BYTES`).
    #[must_use]
    pub fn chunk_group_index(&self) -> u64 {
        self.chunk_group_index
    }

    /// Total Bao-verified wire/stream bytes (Merkle parent proofs + verified leaves) processed
    /// to establish this witness.
    #[must_use]
    pub fn proof_bytes_verified(&self) -> u64 {
        self.proof_bytes_verified
    }

    /// Total blob size in bytes attested by the verified Bao tree.
    #[must_use]
    pub fn total_blob_bytes(&self) -> u64 {
        self.total_blob_bytes
    }

    /// Consume this linear witness and take ownership of the verified bytes without cloning.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn from_verified_range_fetch(expected_root: &Blake3Hex, result: RangeFetchResult) -> Self {
        Self {
            root_digest: expected_root.clone(),
            byte_offset: result.requested_offset,
            bytes: result.bytes,
            chunk_group_index: result.requested_offset / BAO_CHUNK_GROUP_BYTES,
            proof_bytes_verified: result.bao_verified_bytes_transferred,
            total_blob_bytes: result.total_blob_bytes,
        }
    }
}

/// Verify an encoded `bao-tree` range proof slice against `root_digest` and return a sealed
/// [`VerifiedBaoRangePage`] covering `[byte_offset .. min(byte_offset + requested_len,
/// total_blob_bytes))`.
///
/// Fails closed with [`BaoPageFaultError::ProofMismatch`] on any 1-bit tamper in either the
/// Merkle proof nodes or leaf payload bytes, short/truncated responses, or trailing bytes.
pub fn verify_bao_range_page(
    root_digest: &Blake3Hex,
    total_blob_bytes: u64,
    byte_offset: u64,
    requested_len: usize,
    encoded_bao_slice: &[u8],
) -> Result<VerifiedBaoRangePage, BaoPageFaultError> {
    if requested_len > MAX_RANGE_FETCH_BYTES {
        return Err(BaoPageFaultError::RangeTooLarge {
            requested_len,
            max_len: MAX_RANGE_FETCH_BYTES,
        });
    }
    let root_bytes = parse_blake3_hex(root_digest.as_str()).ok_or_else(|| BaoPageFaultError::InvalidRootDigest {
        detail: format!("non-canonical root digest '{}'", root_digest.as_str()),
    })?;
    let root_hash = blake3::Hash::from(root_bytes);

    let len_u64 = u64::try_from(requested_len).map_err(|_| BaoPageFaultError::RangeOverflow {
        byte_offset,
        requested_len,
    })?;
    let requested_end = byte_offset.checked_add(len_u64).ok_or(BaoPageFaultError::RangeOverflow {
        byte_offset,
        requested_len,
    })?;
    if byte_offset > total_blob_bytes {
        return Err(BaoPageFaultError::OffsetOutOfBounds {
            byte_offset,
            total_blob_bytes,
        });
    }

    let clamped_end = requested_end.min(total_blob_bytes);
    let expected_len = usize::try_from(clamped_end - byte_offset).map_err(|_| BaoPageFaultError::RangeOverflow {
        byte_offset,
        requested_len,
    })?;

    if expected_len == 0 {
        if !encoded_bao_slice.is_empty() {
            return Err(BaoPageFaultError::ProofMismatch {
                detail: format!("unexpected {} trailing bytes for empty range verification", encoded_bao_slice.len()),
            });
        }
        return Ok(VerifiedBaoRangePage {
            root_digest: root_digest.clone(),
            byte_offset,
            bytes: Vec::new(),
            chunk_group_index: byte_offset / BAO_CHUNK_GROUP_BYTES,
            proof_bytes_verified: 0,
            total_blob_bytes,
        });
    }

    let start_chunk = ChunkNum::full_chunks(byte_offset);
    let end_chunk = ChunkNum::chunks(clamped_end);
    let ranges = ChunkRanges::from(start_chunk..end_chunk);
    let tree = BaoTree::new(total_blob_bytes, BAO_BLOCK_SIZE);

    let mut cursor = Cursor::new(encoded_bao_slice);
    let mut verified_bytes = Vec::with_capacity(expected_len);
    let mut next_expected_offset = byte_offset;

    for decoded in DecodeResponseIter::new(root_hash, tree, &mut cursor, &ranges) {
        let item = decoded.map_err(|err| BaoPageFaultError::ProofMismatch {
            detail: err.to_string(),
        })?;
        if let BaoContentItem::Leaf(leaf) = item {
            let leaf_len = u64::try_from(leaf.data.len()).map_err(|_| BaoPageFaultError::ProofMismatch {
                detail: "Bao leaf length overflow".to_owned(),
            })?;
            let leaf_end = leaf.offset.checked_add(leaf_len).ok_or_else(|| BaoPageFaultError::ProofMismatch {
                detail: "Bao leaf end offset overflow".to_owned(),
            })?;
            let overlap_start = leaf.offset.max(byte_offset);
            let overlap_end = leaf_end.min(clamped_end);
            if overlap_start < overlap_end {
                if overlap_start != next_expected_offset {
                    return Err(BaoPageFaultError::ProofMismatch {
                        detail: format!("non-contiguous Bao leaf at {overlap_start} (expected {next_expected_offset})"),
                    });
                }
                let slice_start =
                    usize::try_from(overlap_start - leaf.offset).map_err(|_| BaoPageFaultError::ProofMismatch {
                        detail: "Bao leaf start offset overflow".to_owned(),
                    })?;
                let slice_end =
                    usize::try_from(overlap_end - leaf.offset).map_err(|_| BaoPageFaultError::ProofMismatch {
                        detail: "Bao leaf end offset overflow".to_owned(),
                    })?;
                verified_bytes.extend_from_slice(&leaf.data[slice_start..slice_end]);
                next_expected_offset = overlap_end;
            }
        }
    }

    let consumed = cursor.position();
    if consumed != encoded_bao_slice.len() as u64 {
        return Err(BaoPageFaultError::ProofMismatch {
            detail: format!(
                "unconsumed trailing bytes in Bao slice: consumed {consumed} of {}",
                encoded_bao_slice.len()
            ),
        });
    }
    if verified_bytes.len() != expected_len || next_expected_offset != clamped_end {
        return Err(BaoPageFaultError::ProofMismatch {
            detail: format!(
                "short Bao proof stream: expected {expected_len} verified bytes, got {}",
                verified_bytes.len()
            ),
        });
    }

    Ok(VerifiedBaoRangePage {
        root_digest: root_digest.clone(),
        byte_offset,
        bytes: verified_bytes,
        chunk_group_index: byte_offset / BAO_CHUNK_GROUP_BYTES,
        proof_bytes_verified: consumed,
        total_blob_bytes,
    })
}

fn verify_ticket_root(ticket: &BlobTicket, expected_root: &Blake3Hex) -> Result<(), BaoPageFaultError> {
    let actual = Blake3Hex::from_bytes(ticket.hash().as_bytes());
    if &actual != expected_root {
        return Err(BaoPageFaultError::RootDigestMismatch {
            expected: expected_root.clone(),
            actual,
        });
    }
    Ok(())
}

/// Fault a single Bao-verified page over live Iroh 1.5.0 QUIC using a raw-blob `ticket` string
/// and return a sealed [`VerifiedBaoRangePage`] bound to `expected_root`.
pub async fn fetch_verified_bao_page(
    ticket: &str,
    expected_root: &Blake3Hex,
    byte_offset: u64,
    requested_len: usize,
) -> Result<VerifiedBaoRangePage, BaoPageFaultError> {
    let parsed = parse_raw_blob_ticket(ticket)?;
    verify_ticket_root(&parsed, expected_root)?;
    let result = fetch_bao_verified_byte_range(ticket, byte_offset, requested_len).await?;
    Ok(VerifiedBaoRangePage::from_verified_range_fetch(expected_root, result))
}

/// Same as [`fetch_verified_bao_page`], with explicit relay, loopback, and timeout controls.
pub async fn fetch_verified_bao_page_with_options(
    ticket: &str,
    expected_root: &Blake3Hex,
    byte_offset: u64,
    requested_len: usize,
    relay_enabled: bool,
    loopback_only: bool,
    transfer_timeout: Duration,
) -> Result<VerifiedBaoRangePage, BaoPageFaultError> {
    let parsed = parse_raw_blob_ticket(ticket)?;
    verify_ticket_root(&parsed, expected_root)?;
    let result = fetch_bao_verified_byte_range_with_options(
        ticket,
        byte_offset,
        requested_len,
        relay_enabled,
        loopback_only,
        transfer_timeout,
    )
    .await?;
    Ok(VerifiedBaoRangePage::from_verified_range_fetch(expected_root, result))
}

/// Fault a Bao-verified page reusing an existing persistent Iroh [`Endpoint`], returning a
/// sealed [`VerifiedBaoRangePage`] bound to `expected_root`.
pub async fn fetch_verified_bao_page_with_endpoint(
    endpoint: &Endpoint,
    ticket: &BlobTicket,
    expected_root: &Blake3Hex,
    byte_offset: u64,
    requested_len: usize,
    transfer_timeout: Duration,
) -> Result<VerifiedBaoRangePage, BaoPageFaultError> {
    verify_ticket_root(ticket, expected_root)?;
    let result = fetch_bao_verified_byte_range_with_endpoint_timeout(
        endpoint,
        ticket,
        byte_offset,
        requested_len,
        transfer_timeout,
    )
    .await?;
    Ok(VerifiedBaoRangePage::from_verified_range_fetch(expected_root, result))
}

/// Detailed result of pure-Rust bounded ELF64 prefetch analysis on an initial faulted page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ElfPrefetchPlan {
    /// Bounded, deduplicated `(offset, len)` prefetch windows aligned to [`BAO_CHUNK_GROUP_BYTES`],
    /// ordered by priority (executable `.text` first, `.rodata` next, dynamic metadata next,
    /// `.data` last).
    pub windows: Vec<(u64, u64)>,
    /// Shared library sonames extracted from `DT_NEEDED` when `PT_DYNAMIC` and `.dynstr` reside
    /// inside the initial faulted header page.
    pub dt_needed: Vec<String>,
    /// File offset of `e_entry` resolved through `PT_LOAD`, if present.
    pub entry_file_offset: Option<u64>,
    /// `true` if a `PT_DYNAMIC` program header was observed.
    pub has_dynamic_segment: bool,
    /// Number of valid `PT_LOAD` program headers observed (capped at [`MAX_ELF_PHDRS`]).
    pub load_segment_count: usize,
}

fn read_elf_u16(buf: &[u8], off: usize, little_endian: bool) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(if little_endian {
        u16::from_le_bytes(bytes)
    } else {
        u16::from_be_bytes(bytes)
    })
}

fn read_elf_u32(buf: &[u8], off: usize, little_endian: bool) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(if little_endian {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    })
}

fn read_elf_u64(buf: &[u8], off: usize, little_endian: bool) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(off..off.checked_add(8)?)?.try_into().ok()?;
    Some(if little_endian {
        u64::from_le_bytes(bytes)
    } else {
        u64::from_be_bytes(bytes)
    })
}

fn vaddr_to_file_offset(load_segments: &[(u32, u64, u64, u64)], vaddr: u64) -> Option<u64> {
    for &(_flags, p_offset, p_vaddr, p_filesz) in load_segments {
        let vaddr_end = p_vaddr.checked_add(p_filesz)?;
        if vaddr >= p_vaddr && vaddr < vaddr_end {
            return p_offset.checked_add(vaddr - p_vaddr);
        }
    }
    None
}

fn read_cstr_bounded(buf: &[u8], start: usize) -> Option<String> {
    let tail = buf.get(start..)?;
    let limit = tail.len().min(MAX_DT_NEEDED_NAME_BYTES);
    let nul_pos = tail[..limit].iter().position(|&b| b == 0)?;
    if nul_pos == 0 {
        return None;
    }
    std::str::from_utf8(&tail[..nul_pos]).ok().map(str::to_owned)
}

fn parse_dynamic_section(
    header_page: &[u8],
    little_endian: bool,
    dyn_offset: u64,
    dyn_filesz: u64,
    load_segments: &[(u32, u64, u64, u64)],
) -> (Vec<String>, Option<(u64, u64)>) {
    let Ok(start) = usize::try_from(dyn_offset) else {
        return (Vec::new(), None);
    };
    let Ok(len) = usize::try_from(dyn_filesz) else {
        return (Vec::new(), None);
    };
    let Some(end) = start.checked_add(len) else {
        return (Vec::new(), None);
    };
    let Some(dyn_slice) = header_page.get(start..end) else {
        return (Vec::new(), None);
    };

    let entry_count = (dyn_slice.len() / ELF64_DYN_BYTES).min(MAX_ELF_DYNAMIC_ENTRIES);
    let mut strtab_vaddr: Option<u64> = None;
    let mut strtab_size: Option<u64> = None;
    let mut needed_offsets: Vec<u64> = Vec::new();

    for idx in 0..entry_count {
        let off = idx * ELF64_DYN_BYTES;
        let Some(d_tag) = read_elf_u64(dyn_slice, off, little_endian) else {
            break;
        };
        let Some(d_val) = read_elf_u64(dyn_slice, off + 8, little_endian) else {
            break;
        };
        match d_tag {
            DT_NULL => break,
            DT_NEEDED if needed_offsets.len() < MAX_ELF_DT_NEEDED => {
                needed_offsets.push(d_val);
            }
            DT_STRTAB => strtab_vaddr = Some(d_val),
            DT_STRSZ => strtab_size = Some(d_val),
            _ => {}
        }
    }

    let Some(strtab_va) = strtab_vaddr else {
        return (Vec::new(), None);
    };
    let Some(strtab_file_off) = vaddr_to_file_offset(load_segments, strtab_va) else {
        return (Vec::new(), None);
    };
    let strsz = strtab_size.unwrap_or(BAO_CHUNK_GROUP_BYTES);

    let in_header = usize::try_from(strtab_file_off)
        .ok()
        .zip(usize::try_from(strsz).ok())
        .and_then(|(s, l)| header_page.get(s..s.checked_add(l)?));

    if let Some(strtab_bytes) = in_header {
        let mut dt_needed = Vec::new();
        for name_off in needed_offsets {
            if let Ok(rel) = usize::try_from(name_off)
                && let Some(name) = read_cstr_bounded(strtab_bytes, rel)
            {
                dt_needed.push(name);
            }
        }
        (dt_needed, None)
    } else {
        (Vec::new(), Some((strtab_file_off, strsz)))
    }
}

/// Inspect an initial faulted ELF64 header page (zero `unsafe`, zero subprocesses) and return
/// a bounded, prioritized [`ElfPrefetchPlan`] covering executable `.text`, `.rodata`, and
/// `PT_DYNAMIC` / `DT_NEEDED` metadata.
///
/// Returns `None` if `header_page` is not a valid ELF64 header or `total_blob_bytes == 0`.
#[must_use]
pub fn inspect_elf_prefetch_plan(header_page: &[u8], total_blob_bytes: u64) -> Option<ElfPrefetchPlan> {
    if total_blob_bytes == 0 || header_page.len() < ELF64_EHDR_BYTES {
        return None;
    }
    if header_page[0..4] != ELF_MAGIC || header_page[4] != ELFCLASS64 || header_page[6] != EV_CURRENT {
        return None;
    }
    let little_endian = match header_page[5] {
        ELFDATA2LSB => true,
        ELFDATA2MSB => false,
        _ => return None,
    };

    let e_entry = read_elf_u64(header_page, 24, little_endian)?;
    let e_phoff = read_elf_u64(header_page, 32, little_endian)?;
    let e_phentsize = usize::from(read_elf_u16(header_page, 54, little_endian)?);
    let e_phnum = usize::from(read_elf_u16(header_page, 56, little_endian)?);
    if e_phentsize < ELF64_PHDR_BYTES || e_phnum == 0 {
        return None;
    }

    let ph_limit = e_phnum.min(MAX_ELF_PHDRS);
    // Store `(p_flags, p_offset, p_vaddr, p_filesz)` for each PT_LOAD.
    let mut load_segments: Vec<(u32, u64, u64, u64)> = Vec::new();
    let mut dynamic_span: Option<(u64, u64)> = None;
    let mut interp_span: Option<(u64, u64)> = None;

    for idx in 0..ph_limit {
        let Some(ph_off_u64) =
            (idx as u64).checked_mul(e_phentsize as u64).and_then(|delta| e_phoff.checked_add(delta))
        else {
            break;
        };
        let Ok(ph_off) = usize::try_from(ph_off_u64) else {
            break;
        };
        let Some(ph_end) = ph_off.checked_add(ELF64_PHDR_BYTES) else {
            break;
        };
        if ph_end > header_page.len() {
            break;
        }

        let p_type = read_elf_u32(header_page, ph_off, little_endian)?;
        let p_flags = read_elf_u32(header_page, ph_off + 4, little_endian)?;
        let p_offset = read_elf_u64(header_page, ph_off + 8, little_endian)?;
        let p_vaddr = read_elf_u64(header_page, ph_off + 16, little_endian)?;
        let p_filesz = read_elf_u64(header_page, ph_off + 32, little_endian)?;

        match p_type {
            PT_LOAD if p_filesz > 0 && p_offset < total_blob_bytes => {
                load_segments.push((p_flags, p_offset, p_vaddr, p_filesz));
            }
            PT_DYNAMIC if p_filesz > 0 && p_offset < total_blob_bytes => {
                dynamic_span = Some((p_offset, p_filesz));
            }
            PT_INTERP if p_filesz > 0 && p_offset < total_blob_bytes => {
                interp_span = Some((p_offset, p_filesz));
            }
            _ => {}
        }
    }

    let entry_file_offset = vaddr_to_file_offset(&load_segments, e_entry).filter(|&off| off < total_blob_bytes);

    let (dt_needed, external_strtab) = match dynamic_span {
        Some((dyn_off, dyn_sz)) => parse_dynamic_section(header_page, little_endian, dyn_off, dyn_sz, &load_segments),
        None => (Vec::new(), None),
    };

    // Build prioritized `(priority, raw_offset, raw_len)` candidates:
    // 0 = entry point & executable PT_LOAD (.text)
    // 1 = read-only PT_LOAD (.rodata) & PT_INTERP
    // 2 = PT_DYNAMIC & external .dynstr
    // 3 = writable PT_LOAD (.data/.got)
    let mut candidates: Vec<(u8, u64, u64)> = Vec::new();
    if let Some(entry_off) = entry_file_offset {
        candidates.push((0, entry_off, BAO_CHUNK_GROUP_BYTES));
    }
    for &(p_flags, p_offset, _p_vaddr, p_filesz) in &load_segments {
        let priority = if (p_flags & PF_X) != 0 {
            0
        } else if (p_flags & PF_W) == 0 && (p_flags & PF_R) != 0 {
            1
        } else {
            3
        };
        candidates.push((priority, p_offset, p_filesz));
    }
    if let Some((off, len)) = interp_span {
        candidates.push((1, off, len));
    }
    if let Some((off, len)) = dynamic_span {
        candidates.push((2, off, len));
    }
    if let Some((off, len)) = external_strtab {
        candidates.push((2, off, len));
    }

    candidates.sort_by_key(|&(priority, offset, _)| (priority, offset));

    // Chunk group 0 is the already-faulted ELF header page; never schedule it again.
    let mut seen_groups: BTreeSet<u64> = BTreeSet::new();
    seen_groups.insert(0);

    let max_per_candidate = MAX_ELF_PREFETCH_GROUPS_PER_SEGMENT * BAO_CHUNK_GROUP_BYTES;
    let mut windows: Vec<(u64, u64)> = Vec::new();
    let mut total_planned_bytes: u64 = 0;

    for (_priority, raw_offset, raw_len) in candidates {
        if windows.len() >= MAX_ELF_PREFETCH_WINDOWS || total_planned_bytes >= MAX_ELF_PREFETCH_TOTAL_BYTES {
            break;
        }
        if raw_offset >= total_blob_bytes || raw_len == 0 {
            continue;
        }

        // Advance past chunk group 0 if this segment starts in the already-faulted header page.
        let effective_start = if raw_offset < BAO_CHUNK_GROUP_BYTES {
            let seg_end = raw_offset.saturating_add(raw_len).min(total_blob_bytes);
            if seg_end <= BAO_CHUNK_GROUP_BYTES {
                continue;
            }
            BAO_CHUNK_GROUP_BYTES
        } else {
            raw_offset
        };

        let aligned_start = (effective_start / BAO_CHUNK_GROUP_BYTES) * BAO_CHUNK_GROUP_BYTES;
        let remaining_seg_len = raw_offset.saturating_add(raw_len).min(total_blob_bytes).saturating_sub(aligned_start);
        let bounded_len = remaining_seg_len.min(max_per_candidate);
        if bounded_len == 0 {
            continue;
        }

        let first_group = aligned_start / BAO_CHUNK_GROUP_BYTES;
        let last_group = aligned_start.saturating_add(bounded_len - 1) / BAO_CHUNK_GROUP_BYTES;

        let mut run_start: Option<u64> = None;
        let mut run_end: u64 = 0;

        for group in first_group..=last_group {
            if seen_groups.contains(&group) {
                if let Some(start_g) = run_start.take() {
                    push_aligned_window(start_g, run_end, total_blob_bytes, &mut windows, &mut total_planned_bytes);
                }
                continue;
            }
            let group_bytes = group_byte_len(group, total_blob_bytes);
            if group_bytes == 0 || total_planned_bytes.saturating_add(group_bytes) > MAX_ELF_PREFETCH_TOTAL_BYTES {
                break;
            }
            seen_groups.insert(group);
            if run_start.is_none() {
                run_start = Some(group);
            }
            run_end = group;
        }

        if let Some(start_g) = run_start {
            push_aligned_window(start_g, run_end, total_blob_bytes, &mut windows, &mut total_planned_bytes);
        }
    }

    Some(ElfPrefetchPlan {
        windows,
        dt_needed,
        entry_file_offset,
        has_dynamic_segment: dynamic_span.is_some(),
        load_segment_count: load_segments.len(),
    })
}

fn group_byte_len(group: u64, total_blob_bytes: u64) -> u64 {
    let Some(start) = group.checked_mul(BAO_CHUNK_GROUP_BYTES) else {
        return 0;
    };
    total_blob_bytes.saturating_sub(start).min(BAO_CHUNK_GROUP_BYTES)
}

fn push_aligned_window(
    start_group: u64,
    end_group: u64,
    total_blob_bytes: u64,
    windows: &mut Vec<(u64, u64)>,
    total_planned_bytes: &mut u64,
) {
    let Some(offset) = start_group.checked_mul(BAO_CHUNK_GROUP_BYTES) else {
        return;
    };
    let end = end_group.saturating_add(1).saturating_mul(BAO_CHUNK_GROUP_BYTES).min(total_blob_bytes);
    let len = end.saturating_sub(offset);
    if len == 0 {
        return;
    }
    if let Some((prev_off, prev_len)) = windows.last_mut()
        && prev_off.saturating_add(*prev_len) == offset
    {
        *prev_len = prev_len.saturating_add(len);
        *total_planned_bytes = total_planned_bytes.saturating_add(len);
        return;
    }
    if windows.len() >= MAX_ELF_PREFETCH_WINDOWS {
        return;
    }
    *total_planned_bytes = total_planned_bytes.saturating_add(len);
    windows.push((offset, len));
}

/// Pure-Rust ELF64 `PT_LOAD` / `PT_DYNAMIC` page-prefetch planner.
///
/// Parses the ELF64 header and program headers from the initial faulted 16 KiB `header_page`
/// (zero `unsafe`, zero external processes) and returns bounded, deduplicated `(offset, len)`
/// prefetch windows aligned to [`BAO_CHUNK_GROUP_BYTES`] (16 KiB), prioritized for executable
/// `.text` and `.rodata` segments.
///
/// Returns an empty `Vec` if `header_page` is not a valid ELF64 binary.
#[must_use]
pub fn plan_elf_prefetch_ranges(header_page: &[u8], total_blob_bytes: u64) -> Vec<(u64, u64)> {
    inspect_elf_prefetch_plan(header_page, total_blob_bytes).map_or_else(Vec::new, |plan| plan.windows)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use bao_tree::io::outboard::PreOrderMemOutboard;
    use bao_tree::io::sync::encode_ranges_validated;

    use super::*;
    use crate::bao_range_stream::bind_range_client_endpoint;
    use crate::bao_range_stream::parse_raw_blob_ticket;
    use crate::ticket_share::start_sharing_file_ticket_with_options;

    /// Synthesize a valid little-endian ELF64 binary of `total_size` bytes with:
    /// - `PT_LOAD` #0: header + dynamic metadata at offset `0` (`PF_R`)
    /// - `PT_LOAD` #1: executable `.text` at `text_offset` (`PF_R | PF_X`), `e_entry` inside
    ///   `.text`
    /// - `PT_LOAD` #2: read-only `.rodata` at `rodata_offset` (`PF_R`)
    /// - `PT_DYNAMIC`: inside header page with `DT_STRTAB`, `DT_STRSZ`, and `DT_NEEDED` entries
    fn synthesize_elf64_blob(
        total_size: usize,
        text_offset: u64,
        text_len: u64,
        rodata_offset: u64,
        rodata_len: u64,
    ) -> Vec<u8> {
        let mut img = vec![0u8; total_size];

        // Fill non-header regions with deterministic non-zero patterns so bit flips are unambiguous.
        for (idx, slot) in img.iter_mut().enumerate().skip(4096) {
            *slot = ((idx.wrapping_mul(29) ^ (idx >> 9) ^ 0xa5) & 0xff) as u8;
        }

        // ELF64 Header (64 bytes).
        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS64;
        img[5] = ELFDATA2LSB;
        img[6] = EV_CURRENT;
        img[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        img[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        img[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        let text_vaddr: u64 = 0x0041_0000;
        let rodata_vaddr: u64 = 0x0080_0000;
        let hdr_vaddr: u64 = 0x0040_0000;
        img[24..32].copy_from_slice(&text_vaddr.to_le_bytes()); // e_entry
        img[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        img[52..54].copy_from_slice(&(ELF64_EHDR_BYTES as u16).to_le_bytes()); // e_ehsize
        img[54..56].copy_from_slice(&(ELF64_PHDR_BYTES as u16).to_le_bytes()); // e_phentsize
        img[56..58].copy_from_slice(&4u16.to_le_bytes()); // e_phnum

        let write_phdr =
            |buf: &mut [u8], slot: usize, p_type: u32, p_flags: u32, p_offset: u64, p_vaddr: u64, p_filesz: u64| {
                let base = 64 + slot * ELF64_PHDR_BYTES;
                buf[base..base + 4].copy_from_slice(&p_type.to_le_bytes());
                buf[base + 4..base + 8].copy_from_slice(&p_flags.to_le_bytes());
                buf[base + 8..base + 16].copy_from_slice(&p_offset.to_le_bytes());
                buf[base + 16..base + 24].copy_from_slice(&p_vaddr.to_le_bytes());
                buf[base + 24..base + 32].copy_from_slice(&p_vaddr.to_le_bytes());
                buf[base + 32..base + 40].copy_from_slice(&p_filesz.to_le_bytes());
                buf[base + 40..base + 48].copy_from_slice(&p_filesz.to_le_bytes());
                buf[base + 48..base + 56].copy_from_slice(&4096u64.to_le_bytes());
            };

        // 0: Header PT_LOAD (read-only, first 4 KiB).
        write_phdr(&mut img, 0, PT_LOAD, PF_R, 0, hdr_vaddr, 4096);
        // 1: Executable .text PT_LOAD.
        write_phdr(&mut img, 1, PT_LOAD, PF_R | PF_X, text_offset, text_vaddr, text_len);
        // 2: Read-only .rodata PT_LOAD.
        write_phdr(&mut img, 2, PT_LOAD, PF_R, rodata_offset, rodata_vaddr, rodata_len);
        // 3: PT_DYNAMIC inside header page at offset 512.
        let dyn_off: u64 = 512;
        let dyn_entries: [(u64, u64); 5] = [
            (DT_STRTAB, hdr_vaddr + 768),
            (DT_STRSZ, 64),
            (DT_NEEDED, 1),
            (DT_NEEDED, 11),
            (DT_NULL, 0),
        ];
        write_phdr(
            &mut img,
            3,
            PT_DYNAMIC,
            PF_R | PF_W,
            dyn_off,
            hdr_vaddr + dyn_off,
            (dyn_entries.len() * ELF64_DYN_BYTES) as u64,
        );

        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let off = dyn_off as usize + idx * ELF64_DYN_BYTES;
            img[off..off + 8].copy_from_slice(&tag.to_le_bytes());
            img[off + 8..off + 16].copy_from_slice(&val.to_le_bytes());
        }

        // .dynstr at offset 768: "\0libc.so.6\0libm.so.6\0"
        let dynstr = b"\0libc.so.6\0libm.so.6\0";
        img[768..768 + dynstr.len()].copy_from_slice(dynstr);

        img
    }

    #[test]
    fn elf_prefetch_planner_prioritizes_text_then_rodata_and_extracts_dt_needed() {
        let total = 16 * 1024 * 1024;
        let text_off = 1024 * 1024; // 1 MiB
        let rodata_off = 4 * 1024 * 1024; // 4 MiB
        let elf = synthesize_elf64_blob(total, text_off, 2 * 1024 * 1024, rodata_off, 4 * 1024 * 1024);

        let header_page = &elf[..BAO_CHUNK_GROUP_BYTES as usize];
        let plan = inspect_elf_prefetch_plan(header_page, total as u64)
            .expect("valid ELF64 header must produce prefetch plan");

        assert_eq!(plan.load_segment_count, 3);
        assert!(plan.has_dynamic_segment);
        assert_eq!(plan.entry_file_offset, Some(text_off));
        assert_eq!(plan.dt_needed, vec!["libc.so.6", "libm.so.6"]);

        let windows = plan_elf_prefetch_ranges(header_page, total as u64);
        assert_eq!(windows, plan.windows);
        assert!(windows.len() >= 2, "expected executable .text and .rodata prefetch windows, got {windows:?}");
        // Priority 0: executable .text window first.
        assert_eq!(windows[0].0, text_off);
        // Priority 1: .rodata window next.
        assert_eq!(windows[1].0, rodata_off);

        // Every window must be 16 KiB aligned, skip chunk group 0, and stay bounded.
        let mut seen_groups = BTreeSet::new();
        let mut total_bytes = 0u64;
        for &(off, len) in &windows {
            assert_eq!(off % BAO_CHUNK_GROUP_BYTES, 0);
            assert!(off >= BAO_CHUNK_GROUP_BYTES);
            assert!(len > 0);
            assert_eq!(len % BAO_CHUNK_GROUP_BYTES, 0);
            total_bytes += len;
            let start_g = off / BAO_CHUNK_GROUP_BYTES;
            let end_g = (off + len - 1) / BAO_CHUNK_GROUP_BYTES;
            for g in start_g..=end_g {
                assert!(seen_groups.insert(g), "duplicate chunk group {g} in plan");
            }
        }
        assert!(total_bytes <= MAX_ELF_PREFETCH_TOTAL_BYTES);
    }

    #[test]
    fn elf_prefetch_planner_returns_empty_for_non_elf_and_truncated_headers() {
        assert!(plan_elf_prefetch_ranges(b"not an elf binary", 65_536).is_empty());
        assert!(plan_elf_prefetch_ranges(&ELF_MAGIC, 65_536).is_empty());
        assert!(plan_elf_prefetch_ranges(&[0u8; 64], 65_536).is_empty());
    }

    #[test]
    fn verify_bao_range_page_succeeds_and_fails_closed_on_1_bit_tamper() {
        let blob: Vec<u8> = (0usize..(128 * 1024)).map(|i| ((i.wrapping_mul(41) ^ (i >> 6)) & 0xff) as u8).collect();
        let outboard = PreOrderMemOutboard::create(&blob, BAO_BLOCK_SIZE);
        let root_digest = Blake3Hex::from_bytes(outboard.root.as_bytes());

        let offset: u64 = 4 * BAO_CHUNK_GROUP_BYTES; // 64 KiB
        let len: usize = BAO_CHUNK_GROUP_BYTES as usize;
        let ranges = ChunkRanges::from(ChunkNum::full_chunks(offset)..ChunkNum::chunks(offset + len as u64));
        let mut encoded = Vec::new();
        encode_ranges_validated(blob.as_slice(), &outboard, &ranges, &mut encoded).expect("encode validated Bao range");

        let page = verify_bao_range_page(&root_digest, blob.len() as u64, offset, len, &encoded)
            .expect("valid Bao slice must verify");
        assert_eq!(page.root_digest(), &root_digest);
        assert_eq!(page.byte_offset(), offset);
        assert_eq!(page.chunk_group_index(), 4);
        assert_eq!(page.total_blob_bytes(), blob.len() as u64);
        assert_eq!(page.proof_bytes_verified(), encoded.len() as u64);
        assert_eq!(page.bytes(), &blob[offset as usize..offset as usize + len]);

        // 1-bit flip in the last payload byte must fail closed with ProofMismatch.
        let mut tampered_leaf = encoded.clone();
        let last_idx = tampered_leaf.len() - 1;
        tampered_leaf[last_idx] ^= 0x01;
        let err = verify_bao_range_page(&root_digest, blob.len() as u64, offset, len, &tampered_leaf)
            .expect_err("1-bit leaf tamper must fail closed");
        assert!(
            matches!(err, BaoPageFaultError::ProofMismatch { .. }),
            "expected ProofMismatch on leaf tamper, got {err:?}"
        );

        // 1-bit flip in the first Merkle parent hash byte must fail closed with ProofMismatch.
        let mut tampered_parent = encoded.clone();
        tampered_parent[0] ^= 0x01;
        let err = verify_bao_range_page(&root_digest, blob.len() as u64, offset, len, &tampered_parent)
            .expect_err("1-bit Merkle proof tamper must fail closed");
        assert!(
            matches!(err, BaoPageFaultError::ProofMismatch { .. }),
            "expected ProofMismatch on parent hash tamper, got {err:?}"
        );

        // Trailing garbage byte must fail closed with ProofMismatch.
        let mut trailing = encoded;
        trailing.push(0x42);
        let err = verify_bao_range_page(&root_digest, blob.len() as u64, offset, len, &trailing)
            .expect_err("trailing garbage must fail closed");
        assert!(
            matches!(err, BaoPageFaultError::ProofMismatch { .. }),
            "expected ProofMismatch on trailing bytes, got {err:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_loopback_iroh_16mib_elf_pagefault_achieves_100x_reduction_and_rejects_tamper() {
        let total_size: usize = 16 * 1024 * 1024; // 16 MiB
        let text_offset: u64 = 1024 * 1024; // 1 MiB (chunk group 64)
        let rodata_offset: u64 = 4 * 1024 * 1024; // 4 MiB (chunk group 256)
        let elf_blob = synthesize_elf64_blob(total_size, text_offset, 2 * 1024 * 1024, rodata_offset, 4 * 1024 * 1024);

        let tmp = tempfile::tempdir().expect("tempdir");
        let elf_path = tmp.path().join("synthetic_16mib.elf");
        fs::write(&elf_path, &elf_blob).expect("write 16 MiB ELF blob");

        let share = start_sharing_file_ticket_with_options(&elf_path, false, true)
            .await
            .expect("share 16 MiB ELF blob over live loopback Iroh QUIC");
        let root_digest = Blake3Hex::parse(&share.hash_hex).expect("canonical BLAKE3 root");
        let ticket = parse_raw_blob_ticket(&share.ticket).expect("parse raw blob ticket");
        let endpoint = bind_range_client_endpoint(false, true).await.expect("bind persistent loopback client endpoint");

        let page_len = BAO_CHUNK_GROUP_BYTES as usize; // 16 KiB

        // 1. Fault ONLY the initial 16 KiB ELF header page over live loopback Iroh QUIC.
        let header_page = fetch_verified_bao_page_with_endpoint(
            &endpoint,
            &ticket,
            &root_digest,
            0,
            page_len,
            Duration::from_secs(30),
        )
        .await
        .expect("fault verified ELF header page");
        assert_eq!(header_page.root_digest(), &root_digest);
        assert_eq!(header_page.byte_offset(), 0);
        assert_eq!(header_page.chunk_group_index(), 0);
        assert_eq!(header_page.total_blob_bytes(), total_size as u64);
        assert_eq!(header_page.bytes(), &elf_blob[..page_len]);

        // 2. Plan ELF prefetch windows from the verified header page (zero unsafe, zero readelf).
        let plan = inspect_elf_prefetch_plan(header_page.bytes(), header_page.total_blob_bytes())
            .expect("ELF64 prefetch plan");
        assert_eq!(plan.dt_needed, vec!["libc.so.6", "libm.so.6"]);
        assert_eq!(plan.windows[0].0, text_offset);
        assert!(plan.windows[0].1 >= 2 * BAO_CHUNK_GROUP_BYTES, "expected at least 2 .text pages planned");

        // 3. Fault ONLY 2 executable .text pages guided by the ELF prefetch plan.
        let text_page_1 = fetch_verified_bao_page_with_endpoint(
            &endpoint,
            &ticket,
            &root_digest,
            text_offset,
            page_len,
            Duration::from_secs(30),
        )
        .await
        .expect("fault verified .text page 1");
        assert_eq!(text_page_1.chunk_group_index(), text_offset / BAO_CHUNK_GROUP_BYTES);
        assert_eq!(text_page_1.bytes(), &elf_blob[text_offset as usize..text_offset as usize + page_len]);

        let text_offset_2 = text_offset + BAO_CHUNK_GROUP_BYTES;
        let text_page_2 = fetch_verified_bao_page_with_endpoint(
            &endpoint,
            &ticket,
            &root_digest,
            text_offset_2,
            page_len,
            Duration::from_secs(30),
        )
        .await
        .expect("fault verified .text page 2");
        assert_eq!(text_page_2.chunk_group_index(), text_offset_2 / BAO_CHUNK_GROUP_BYTES);
        assert_eq!(text_page_2.bytes(), &elf_blob[text_offset_2 as usize..text_offset_2 as usize + page_len]);

        // 4. Assert < 0.5% of total bytes transferred and > 100x wire reduction vs full blob fetch.
        let total_wire_bytes = header_page.proof_bytes_verified()
            + text_page_1.proof_bytes_verified()
            + text_page_2.proof_bytes_verified();
        let pct_transferred = (total_wire_bytes as f64 / total_size as f64) * 100.0;
        let wire_reduction = total_size as f64 / total_wire_bytes as f64;
        eprintln!(
            "[bao_pagefault e2e] blob={}B wire={}B ({:.3}% of blob, {:.1}x wire reduction)",
            total_size, total_wire_bytes, pct_transferred, wire_reduction
        );
        assert!(
            pct_transferred < 0.5,
            "expected < 0.5% of 16 MiB blob transferred, got {pct_transferred:.3}% ({total_wire_bytes} bytes)"
        );
        assert!(
            wire_reduction > 100.0,
            "expected > 100x wire reduction vs full 16 MiB fetch, got {wire_reduction:.1}x"
        );

        // 5. Prove 1-bit tamper against the same 16 MiB ELF Bao outboard fails closed with ProofMismatch.
        let outboard = PreOrderMemOutboard::create(&elf_blob, BAO_BLOCK_SIZE);
        assert_eq!(
            Blake3Hex::from_bytes(outboard.root.as_bytes()),
            root_digest,
            "iroh-blobs root hash must match bao-tree PreOrderMemOutboard root"
        );
        let text_ranges = ChunkRanges::from(
            ChunkNum::full_chunks(text_offset)..ChunkNum::chunks(text_offset + BAO_CHUNK_GROUP_BYTES),
        );
        let mut encoded_text_page = Vec::new();
        encode_ranges_validated(elf_blob.as_slice(), &outboard, &text_ranges, &mut encoded_text_page)
            .expect("encode 16 MiB .text Bao proof slice");

        // Untampered slice verifies identically to the live QUIC page.
        let local_verified =
            verify_bao_range_page(&root_digest, total_size as u64, text_offset, page_len, &encoded_text_page)
                .expect("untampered 16 MiB Bao slice verifies");
        assert_eq!(local_verified.bytes(), text_page_1.bytes());

        // Flip 1 bit in the verified .text payload inside the encoded Bao slice.
        let flip_idx = encoded_text_page.len() - 17;
        encoded_text_page[flip_idx] ^= 0x01;
        let tamper_err =
            verify_bao_range_page(&root_digest, total_size as u64, text_offset, page_len, &encoded_text_page)
                .expect_err("1-bit tampered byte must fail closed");
        assert!(
            matches!(tamper_err, BaoPageFaultError::ProofMismatch { .. }),
            "expected BaoPageFaultError::ProofMismatch, got {tamper_err:?}"
        );

        // 6. Prove mismatched expected_root fails closed before trusting any peer bytes.
        let wrong_root = Blake3Hex::parse(&"f".repeat(64)).expect("valid dummy digest");
        let root_err = fetch_verified_bao_page_with_endpoint(
            &endpoint,
            &ticket,
            &wrong_root,
            0,
            page_len,
            Duration::from_secs(10),
        )
        .await
        .expect_err("mismatched root digest must fail closed");
        assert!(
            matches!(root_err, BaoPageFaultError::RootDigestMismatch { .. }),
            "expected RootDigestMismatch, got {root_err:?}"
        );

        endpoint.close().await;
        share.shutdown().await;
    }
}
