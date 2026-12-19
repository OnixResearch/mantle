//! True 16 KiB Bao chunk-range streaming over `iroh-blobs` (`GetRequest::blob_ranges`).
//!
//! Fetches and cryptographically Bao-verifies **only** the minimal 16 KiB Bao chunk groups
//! covering a requested byte range `[offset .. offset + len)` from a live Iroh peer,
//! without transferring or materializing untouched parts of the blob.

use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::str::FromStr;
use std::time::Duration;

use bao_tree::io::BaoContentItem;
use bao_tree::{ChunkNum, ChunkRanges};
use iroh::endpoint::presets;
pub use iroh::Endpoint;
use iroh::RelayMode;
use iroh_blobs::get::fsm;
use iroh_blobs::protocol::GetRequest;
use iroh_blobs::store::IROH_BLOCK_SIZE;
pub use iroh_blobs::ticket::BlobTicket;
use iroh_blobs::BlobFormat;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::store_mesh::high_throughput_transport_config;

/// BLAKE3 / Bao leaf chunk size in bytes (1 KiB).
pub const BAO_CHUNK_BYTES: u64 = 1024;

/// Iroh Bao chunk-group alignment in bytes (`IROH_BLOCK_SIZE` = 2^4 * 1024 = 16 KiB).
pub const BAO_CHUNK_GROUP_BYTES: u64 = IROH_BLOCK_SIZE.bytes() as u64;

/// Default connection and transfer timeout for a Bao range fetch.
pub const DEFAULT_RANGE_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard upper bound on a single byte-range fetch (64 MiB).
pub const MAX_RANGE_FETCH_BYTES: usize = 64 * 1024 * 1024;

/// Error returned by Bao chunk-range streaming operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BaoRangeError {
    InvalidTicket { detail: String },
    UnsupportedFormat { format: String },
    RangeOverflow { offset: u64, len: usize },
    RangeTooLarge { requested: usize, max: usize },
    BaoVerificationFailed { detail: String },
    ProtocolError { detail: String },
    Transport { detail: String },
    Deadline,
}

impl fmt::Display for BaoRangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTicket { detail } => write!(f, "invalid BlobTicket: {detail}"),
            Self::UnsupportedFormat { format } => {
                write!(f, "unsupported BlobTicket format '{format}'; expected raw blob")
            }
            Self::RangeOverflow { offset, len } => {
                write!(f, "byte range overflow: offset={offset}, len={len}")
            }
            Self::RangeTooLarge { requested, max } => {
                write!(
                    f,
                    "requested range length {requested} exceeds max bound {max} bytes"
                )
            }
            Self::BaoVerificationFailed { detail } => {
                write!(f, "Bao verified range streaming failed: {detail}")
            }
            Self::ProtocolError { detail } => write!(f, "iroh-blobs protocol error: {detail}"),
            Self::Transport { detail } => write!(f, "iroh transport error: {detail}"),
            Self::Deadline => write!(f, "iroh Bao range fetch timed out"),
        }
    }
}

impl std::error::Error for BaoRangeError {}

/// Result of a Bao-verified byte-range fetch over `iroh-blobs`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RangeFetchResult {
    /// Exact verified bytes for `[requested_offset .. min(requested_offset + requested_len, total_blob_bytes))`.
    pub bytes: Vec<u8>,
    /// Byte offset originally requested by the caller.
    pub requested_offset: u64,
    /// Byte length originally requested by the caller.
    pub requested_len: usize,
    /// Inclusive start 1 KiB BLAKE3 chunk index requested.
    pub chunk_range_start: u64,
    /// Exclusive end 1 KiB BLAKE3 chunk index requested.
    pub chunk_range_end: u64,
    /// Exact Bao-verified bytes transferred over QUIC for this range request (payload + proofs).
    pub bao_verified_bytes_transferred: u64,
    /// Total blob size in bytes announced and Bao-verified by the peer.
    pub total_blob_bytes: u64,
}

/// Compute the minimal 1 KiB [`ChunkNum`] range and [`ChunkRanges`] covering `[offset .. offset + len)`.
pub fn byte_range_to_chunk_range(
    offset: u64,
    len: usize,
) -> Result<(ChunkNum, ChunkNum, ChunkRanges), BaoRangeError> {
    if len > MAX_RANGE_FETCH_BYTES {
        return Err(BaoRangeError::RangeTooLarge {
            requested: len,
            max: MAX_RANGE_FETCH_BYTES,
        });
    }
    let start_chunk = ChunkNum::full_chunks(offset);
    if len == 0 {
        return Ok((start_chunk, start_chunk, ChunkRanges::empty()));
    }
    let len_u64 = u64::try_from(len).map_err(|_| BaoRangeError::RangeOverflow { offset, len })?;
    let end = offset
        .checked_add(len_u64)
        .ok_or(BaoRangeError::RangeOverflow { offset, len })?;
    let end_chunk = ChunkNum::chunks(end);
    let ranges = ChunkRanges::from(start_chunk..end_chunk);
    Ok((start_chunk, end_chunk, ranges))
}

/// Parse and validate a raw-blob [`BlobTicket`] string.
pub fn parse_raw_blob_ticket(ticket: &str) -> Result<BlobTicket, BaoRangeError> {
    let parsed = BlobTicket::from_str(ticket.trim()).map_err(|err| BaoRangeError::InvalidTicket {
        detail: err.to_string(),
    })?;
    if parsed.format() != BlobFormat::Raw {
        return Err(BaoRangeError::UnsupportedFormat {
            format: format!("{:?}", parsed.format()),
        });
    }
    Ok(parsed)
}

/// Bind a client [`Endpoint`] for Bao chunk-range fetches.
///
/// Pass `relay_enabled = false, loopback_only = true` for deterministic offline loopback tests,
/// or `relay_enabled = true, loopback_only = false` for general P2P / WAN + LAN connectivity.
pub async fn bind_range_client_endpoint(
    relay_enabled: bool,
    loopback_only: bool,
) -> Result<Endpoint, BaoRangeError> {
    let mut builder = if relay_enabled {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    }
    .transport_config(high_throughput_transport_config());
    if loopback_only {
        let loopback_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        builder = builder
            .bind_addr(loopback_v4)
            .map_err(|err| BaoRangeError::Transport {
                detail: format!("bind_addr failed: {err}"),
            })?;
    }
    builder
        .bind()
        .await
        .map_err(|err| BaoRangeError::Transport {
            detail: format!("endpoint bind failed: {err}"),
        })
}

/// Fetch and cryptographically Bao-verify ONLY the minimal chunk range covering
/// `[offset .. offset + len)` from the peer named in `ticket`.
pub async fn fetch_bao_verified_byte_range(
    ticket: &str,
    offset: u64,
    len: usize,
) -> Result<RangeFetchResult, BaoRangeError> {
    fetch_bao_verified_byte_range_with_options(
        ticket,
        offset,
        len,
        false,
        false,
        DEFAULT_RANGE_FETCH_TIMEOUT,
    )
    .await
}

/// Same as [`fetch_bao_verified_byte_range`], with explicit relay, loopback, and timeout controls.
pub async fn fetch_bao_verified_byte_range_with_options(
    ticket: &str,
    offset: u64,
    len: usize,
    relay_enabled: bool,
    loopback_only: bool,
    transfer_timeout: Duration,
) -> Result<RangeFetchResult, BaoRangeError> {
    let parsed = parse_raw_blob_ticket(ticket)?;
    let endpoint = bind_range_client_endpoint(relay_enabled, loopback_only).await?;
    let result = fetch_bao_verified_byte_range_with_endpoint_timeout(
        &endpoint,
        &parsed,
        offset,
        len,
        transfer_timeout,
    )
    .await;
    endpoint.close().await;
    result
}

/// Fetch and Bao-verify `[offset .. offset + len)` reusing an existing persistent [`Endpoint`].
///
/// Designed for FUSE 3 page-fault handlers so UDP sockets and QUIC transport state are reused
/// across reads without re-binding per fault.
pub async fn fetch_bao_verified_byte_range_with_endpoint(
    endpoint: &Endpoint,
    ticket: &BlobTicket,
    offset: u64,
    len: usize,
) -> Result<RangeFetchResult, BaoRangeError> {
    fetch_bao_verified_byte_range_with_endpoint_timeout(
        endpoint,
        ticket,
        offset,
        len,
        DEFAULT_RANGE_FETCH_TIMEOUT,
    )
    .await
}

/// Same as [`fetch_bao_verified_byte_range_with_endpoint`], with an explicit transfer timeout.
pub async fn fetch_bao_verified_byte_range_with_endpoint_timeout(
    endpoint: &Endpoint,
    ticket: &BlobTicket,
    offset: u64,
    len: usize,
    transfer_timeout: Duration,
) -> Result<RangeFetchResult, BaoRangeError> {
    if ticket.format() != BlobFormat::Raw {
        return Err(BaoRangeError::UnsupportedFormat {
            format: format!("{:?}", ticket.format()),
        });
    }

    let (start_chunk, end_chunk, ranges) = byte_range_to_chunk_range(offset, len)?;
    if len == 0 {
        return Ok(RangeFetchResult {
            bytes: Vec::new(),
            requested_offset: offset,
            requested_len: 0,
            chunk_range_start: start_chunk.0,
            chunk_range_end: end_chunk.0,
            bao_verified_bytes_transferred: 0,
            total_blob_bytes: 0,
        });
    }

    let hash = ticket.hash();
    let remote_addr = ticket.addr().clone();
    let remote_id = remote_addr.id.to_string();

    let requested_end = offset
        .checked_add(len as u64)
        .ok_or(BaoRangeError::RangeOverflow { offset, len })?;

    timeout(transfer_timeout, async move {
        let conn = endpoint
            .connect(remote_addr, iroh_blobs::ALPN)
            .await
            .map_err(|err| BaoRangeError::Transport {
                detail: format!("failed to connect to peer {remote_id}: {err}"),
            })?;

        let request = GetRequest::blob_ranges(hash, ranges);
        let initial = fsm::start(conn, request, Default::default());
        let connected = initial
            .next()
            .await
            .map_err(|err| BaoRangeError::Transport {
                detail: err.to_string(),
            })?;

        let fsm::ConnectedNext::StartRoot(start) =
            connected
                .next()
                .await
                .map_err(|err| BaoRangeError::BaoVerificationFailed {
                    detail: err.to_string(),
                })?
        else {
            return Err(BaoRangeError::ProtocolError {
                detail: "expected StartRoot state in iroh-blobs FSM".to_owned(),
            });
        };

        let header = start.next();
        let (mut curr, announced_size) =
            header
                .next()
                .await
                .map_err(|err| BaoRangeError::BaoVerificationFailed {
                    detail: err.to_string(),
                })?;

        let clamped_end = requested_end.min(announced_size);
        let expected_out_len = if offset < clamped_end {
            usize::try_from(clamped_end - offset).map_err(|_| BaoRangeError::RangeOverflow {
                offset,
                len,
            })?
        } else {
            0
        };

        let mut output = Vec::with_capacity(expected_out_len);
        let mut next_needed_offset = offset;

        let end = loop {
            match curr.next().await {
                fsm::BlobContentNext::More((next, item_res)) => {
                    let item = item_res.map_err(|err| BaoRangeError::BaoVerificationFailed {
                        detail: err.to_string(),
                    })?;
                    if let BaoContentItem::Leaf(leaf) = item {
                        let leaf_start = leaf.offset;
                        let leaf_len = u64::try_from(leaf.data.len()).map_err(|_| {
                            BaoRangeError::BaoVerificationFailed {
                                detail: "Bao leaf length overflow".to_owned(),
                            }
                        })?;
                        let leaf_end = leaf_start.checked_add(leaf_len).ok_or_else(|| {
                            BaoRangeError::BaoVerificationFailed {
                                detail: "Bao leaf end offset overflow".to_owned(),
                            }
                        })?;

                        if offset < clamped_end {
                            let overlap_start = leaf_start.max(offset);
                            let overlap_end = leaf_end.min(clamped_end);
                            if overlap_start < overlap_end {
                                if overlap_start != next_needed_offset {
                                    return Err(BaoRangeError::BaoVerificationFailed {
                                        detail: format!(
                                            "non-contiguous Bao leaf slice at {overlap_start}: expected {next_needed_offset}"
                                        ),
                                    });
                                }
                                let rel_start = usize::try_from(overlap_start - leaf_start)
                                    .map_err(|_| BaoRangeError::BaoVerificationFailed {
                                        detail: "Bao leaf relative start overflow".to_owned(),
                                    })?;
                                let rel_end = usize::try_from(overlap_end - leaf_start).map_err(
                                    |_| BaoRangeError::BaoVerificationFailed {
                                        detail: "Bao leaf relative end overflow".to_owned(),
                                    },
                                )?;
                                output.extend_from_slice(&leaf.data[rel_start..rel_end]);
                                next_needed_offset = overlap_end;
                            }
                        }
                    }
                    curr = next;
                }
                fsm::BlobContentNext::Done(end) => break end,
            }
        };

        let fsm::EndBlobNext::Closing(closing) = end.next() else {
            return Err(BaoRangeError::ProtocolError {
                detail: "expected Closing state after single blob range transfer".to_owned(),
            });
        };
        let stats = closing
            .next()
            .await
            .map_err(|err| BaoRangeError::BaoVerificationFailed {
                detail: err.to_string(),
            })?;

        if output.len() != expected_out_len {
            return Err(BaoRangeError::BaoVerificationFailed {
                detail: format!(
                    "short Bao range response: expected {expected_out_len} bytes, received {}",
                    output.len()
                ),
            });
        }

        Ok(RangeFetchResult {
            bytes: output,
            requested_offset: offset,
            requested_len: len,
            chunk_range_start: start_chunk.0,
            chunk_range_end: end_chunk.0,
            bao_verified_bytes_transferred: stats.total_bytes_read(),
            total_blob_bytes: announced_size,
        })
    })
    .await
    .map_err(|_| BaoRangeError::Deadline)?
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::ticket_share::start_sharing_file_ticket_with_options;

    fn patterned_256k() -> Vec<u8> {
        (0usize..(256 * 1024))
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8)
            .collect()
    }

    #[test]
    fn bao_chunk_group_alignment_is_16_kib() {
        assert_eq!(BAO_CHUNK_BYTES, 1024);
        assert_eq!(BAO_CHUNK_GROUP_BYTES, 16 * 1024);
        assert_eq!(IROH_BLOCK_SIZE.bytes(), 16 * 1024);

        let (s, e, _) = byte_range_to_chunk_range(196_608, 4096).expect("aligned range");
        assert_eq!(s.0, 192);
        assert_eq!(e.0, 196);

        let (s2, e2, _) = byte_range_to_chunk_range(500, 2000).expect("unaligned range");
        assert_eq!(s2.0, 0);
        assert_eq!(e2.0, 3);

        let (s0, e0, r0) = byte_range_to_chunk_range(1024, 0).expect("zero len");
        assert_eq!(s0.0, 1);
        assert_eq!(e0.0, 1);
        assert!(r0.is_empty());
    }

    #[tokio::test]
    async fn live_bao_range_fetch_256k_transfers_only_requested_chunk_group() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_path = tmp.path().join("blob256k.bin");
        let payload = patterned_256k();
        fs::write(&src_path, &payload).expect("write 256k payload");

        let handle = start_sharing_file_ticket_with_options(&src_path, false, true)
            .await
            .expect("share 256k file");

        let offset: u64 = 196_608;
        let len: usize = 4096;
        let result = fetch_bao_verified_byte_range(&handle.ticket, offset, len)
            .await
            .expect("fetch bao verified range");

        assert_eq!(result.requested_offset, offset);
        assert_eq!(result.requested_len, len);
        assert_eq!(result.chunk_range_start, 192);
        assert_eq!(result.chunk_range_end, 196);
        assert_eq!(result.total_blob_bytes, payload.len() as u64);
        assert_eq!(
            result.bytes,
            &payload[offset as usize..(offset as usize + len)]
        );
        assert!(
            result.bao_verified_bytes_transferred > 0,
            "must transfer verified Bao bytes"
        );
        assert!(
            result.bao_verified_bytes_transferred <= 32_768,
            "expected <= 32768 bytes transferred (<< 262144), got {}",
            result.bao_verified_bytes_transferred
        );

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn live_bao_range_fetch_handles_eof_and_past_end_and_persistent_endpoint() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_path = tmp.path().join("blob256k.bin");
        let payload = patterned_256k();
        fs::write(&src_path, &payload).expect("write 256k payload");

        let handle = start_sharing_file_ticket_with_options(&src_path, false, true)
            .await
            .expect("share 256k file");
        let ticket = parse_raw_blob_ticket(&handle.ticket).expect("parse ticket");
        let endpoint = bind_range_client_endpoint(false, true)
            .await
            .expect("bind persistent endpoint");

        // 1. Straddling EOF: last 1500 bytes requested with len=4096.
        let tail_offset = payload.len() as u64 - 1500;
        let tail = fetch_bao_verified_byte_range_with_endpoint(&endpoint, &ticket, tail_offset, 4096)
            .await
            .expect("fetch tail straddling EOF");
        assert_eq!(tail.total_blob_bytes, payload.len() as u64);
        assert_eq!(tail.bytes, &payload[tail_offset as usize..]);
        assert!(tail.bao_verified_bytes_transferred <= 32_768);

        // 2. Unaligned range crossing a 16 KiB boundary (16384 - 100 .. 16384 + 200).
        let cross_offset = BAO_CHUNK_GROUP_BYTES - 100;
        let cross_len = 300;
        let cross =
            fetch_bao_verified_byte_range_with_endpoint(&endpoint, &ticket, cross_offset, cross_len)
                .await
                .expect("fetch cross-boundary range");
        assert_eq!(
            cross.bytes,
            &payload[cross_offset as usize..(cross_offset as usize + cross_len)]
        );
        assert!(cross.bao_verified_bytes_transferred <= 49_152);

        // 3. Past EOF: returns empty bytes cleanly.
        let past = fetch_bao_verified_byte_range_with_endpoint(
            &endpoint,
            &ticket,
            payload.len() as u64 + 8192,
            4096,
        )
        .await
        .expect("fetch past EOF");
        assert!(past.bytes.is_empty());
        assert_eq!(past.total_blob_bytes, payload.len() as u64);

        // 4. Zero-length request: returns empty bytes with 0 transfer.
        let zero = fetch_bao_verified_byte_range_with_endpoint(&endpoint, &ticket, 1024, 0)
            .await
            .expect("fetch zero length");
        assert!(zero.bytes.is_empty());
        assert_eq!(zero.bao_verified_bytes_transferred, 0);

        endpoint.close().await;
        handle.shutdown().await;
    }
}
