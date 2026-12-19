//! Live `BlobTicket` P2P file sharing and Bao-verified pulling over Iroh 1.5.0.
//!
//! Provides:
//! - [`start_sharing_file_ticket`]: imports a local file into an in-memory `iroh-blobs`
//!   [`MemStore`], mounts [`BlobsProtocol`] on a live [`iroh::Endpoint`] + [`Router`],
//!   and mints a standard `iroh-blobs` [`BlobTicket`] ready for `mantle pull`.
//! - [`pull_blob_ticket_to_file`]: parses a [`BlobTicket`], connects over live Iroh QUIC,
//!   streams Bao-verified chunks, verifies the full BLAKE3 digest, and atomically writes
//!   the verified bytes to the destination path.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr, Watcher};
use iroh_blobs::api::TempTag;
use iroh_blobs::store::mem::MemStore;
use iroh_blobs::ticket::BlobTicket;
use iroh_blobs::{BlobFormat, BlobsProtocol};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::blake3_hash_hex;
use crate::store_mesh::{
    MAX_STORE_BLOB_BYTES, StoreMeshError, fetch_bao_verified_blob,
    high_throughput_transport_config, wait_for_endpoint_addrs,
};

/// Hard upper bound on a single file shared or pulled via `BlobTicket` (256 MiB).
pub const MAX_TICKET_BLOB_BYTES: usize = MAX_STORE_BLOB_BYTES;

/// Default connection and transfer timeout for `BlobTicket` pulls.
pub const DEFAULT_TICKET_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum wait for local interface IP discovery before falling back to bound sockets.
const DIRECT_ADDR_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(200);

/// Cap on optional sender relay discovery wait when no non-loopback direct IP is bound.
const SENDER_RELAY_WAIT_CAP: Duration = Duration::from_millis(100);

/// Connect timeout for direct-first receiver attempts before falling back to relay.
const DIRECT_FIRST_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

static TEMP_PULL_NONCE: AtomicU64 = AtomicU64::new(0);

/// Error returned by [`start_sharing_file_ticket`] and [`pull_blob_ticket_to_file`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TicketShareError {
    InvalidTicket { detail: String },
    UnsupportedFormat { format: String },
    PayloadTooLarge { actual: u64, max: usize },
    HashMismatch { expected: String, actual: String },
    BaoVerificationFailed { detail: String },
    Transport { detail: String },
    Deadline,
    Io { detail: String },
}

impl fmt::Display for TicketShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTicket { detail } => write!(f, "invalid BlobTicket: {detail}"),
            Self::UnsupportedFormat { format } => {
                write!(f, "unsupported BlobTicket format '{format}'; expected raw blob")
            }
            Self::PayloadTooLarge { actual, max } => {
                write!(f, "blob size {actual} exceeds max bound {max} bytes")
            }
            Self::HashMismatch { expected, actual } => {
                write!(f, "BLAKE3 mismatch: expected '{expected}', computed '{actual}'")
            }
            Self::BaoVerificationFailed { detail } => {
                write!(f, "Bao verified streaming failed: {detail}")
            }
            Self::Transport { detail } => write!(f, "iroh transport error: {detail}"),
            Self::Deadline => write!(f, "iroh blob transfer timed out"),
            Self::Io { detail } => write!(f, "filesystem I/O error: {detail}"),
        }
    }
}

impl std::error::Error for TicketShareError {}

impl From<StoreMeshError> for TicketShareError {
    fn from(err: StoreMeshError) -> Self {
        match err {
            StoreMeshError::PayloadTooLarge { actual, max } => {
                Self::PayloadTooLarge { actual, max }
            }
            StoreMeshError::HashMismatch { expected, actual } => {
                Self::HashMismatch { expected, actual }
            }
            StoreMeshError::BaoVerificationFailed { detail } => {
                Self::BaoVerificationFailed { detail }
            }
            StoreMeshError::Deadline => Self::Deadline,
            StoreMeshError::Io { detail } => Self::Io { detail },
            other => Self::Transport {
                detail: other.to_string(),
            },
        }
    }
}

/// Live handle returned by [`start_sharing_file_ticket`].
///
/// The endpoint continues serving the shared blob over Iroh QUIC until [`Self::shutdown`]
/// is called (or the handle is dropped).
pub struct SharedBlobHandle {
    pub ticket: String,
    pub hash_hex: String,
    pub bytes: u64,
    pub endpoint_id: String,
    endpoint: Endpoint,
    router: Router,
    store: MemStore,
    _pinned_tag: TempTag,
}

impl fmt::Debug for SharedBlobHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBlobHandle")
            .field("hash_hex", &self.hash_hex)
            .field("bytes", &self.bytes)
            .field("endpoint_id", &self.endpoint_id)
            .finish_non_exhaustive()
    }
}

impl SharedBlobHandle {
    /// Return the live [`EndpointAddr`] serving this blob.
    #[must_use]
    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Gracefully shut down the router, store, and underlying Iroh endpoint.
    pub async fn shutdown(self) {
        let _ = self.router.shutdown().await;
        let _ = self.store.shutdown().await;
        self.endpoint.close().await;
    }
}

/// Verified download summary returned by [`pull_blob_ticket_to_file`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PullBlobReport {
    pub hash_hex: String,
    pub bytes: u64,
    pub endpoint_id: String,
    pub out_path: PathBuf,
}

/// Import `path` into an in-memory `iroh-blobs` store, spawn a live Iroh endpoint +
/// [`BlobsProtocol`] router, and mint a [`BlobTicket`] for P2P sharing.
pub async fn start_sharing_file_ticket(path: &Path) -> Result<SharedBlobHandle, TicketShareError> {
    start_sharing_file_ticket_with_options(path, true, false).await
}

/// Same as [`start_sharing_file_ticket`], with explicit relay and loopback controls
/// (used by deterministic offline loopback tests).
pub async fn start_sharing_file_ticket_with_options(
    path: &Path,
    relay_enabled: bool,
    loopback_only: bool,
) -> Result<SharedBlobHandle, TicketShareError> {
    let data = read_bounded_file(path, MAX_TICKET_BLOB_BYTES)?;
    let bytes = u64::try_from(data.len()).map_err(|_| TicketShareError::PayloadTooLarge {
        actual: u64::MAX,
        max: MAX_TICKET_BLOB_BYTES,
    })?;
    let expected_hash_hex = blake3_hash_hex(&data);

    let endpoint = bind_ticket_endpoint(relay_enabled, loopback_only).await?;
    let addr = collect_direct_first_endpoint_addr(&endpoint, relay_enabled).await?;

    let store = MemStore::new();
    let tag = store
        .blobs()
        .add_bytes(data)
        .temp_tag()
        .await
        .map_err(|err| TicketShareError::Transport {
            detail: format!("failed to import blob into MemStore: {err}"),
        })?;
    let hash = tag.hash();
    let hash_hex = hash.to_hex().to_string();
    if hash_hex != expected_hash_hex {
        return Err(TicketShareError::HashMismatch {
            expected: expected_hash_hex,
            actual: hash_hex,
        });
    }

    let blobs_protocol = BlobsProtocol::new(&store, None);
    let router = Router::builder(endpoint.clone())
        .accept(iroh_blobs::ALPN, blobs_protocol)
        .spawn();

    let endpoint_id = endpoint.id().to_string();
    let blob_ticket = BlobTicket::new(addr, hash, BlobFormat::Raw);

    Ok(SharedBlobHandle {
        ticket: blob_ticket.to_string(),
        hash_hex,
        bytes,
        endpoint_id,
        endpoint,
        router,
        store,
        _pinned_tag: tag,
    })
}

/// Bind a reusable high-throughput client [`Endpoint`] for `BlobTicket` pulls.
///
/// When `allow_relay_fallback` is `false`, binds a minimal direct-only endpoint
/// (`RelayMode::Disabled`, no DNS/Pkarr overhead) in a few milliseconds for LAN,
/// Tailscale, and loopback peers. When `true`, enables `presets::N0` relay/discovery
/// fallback for NAT-traversed peers.
pub async fn bind_fast_pull_endpoint(
    allow_relay_fallback: bool,
) -> Result<Endpoint, TicketShareError> {
    let builder = if allow_relay_fallback {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    }
    .transport_config(high_throughput_transport_config());

    builder
        .bind()
        .await
        .map_err(|err| TicketShareError::Transport {
            detail: format!("endpoint bind failed: {err}"),
        })
}

/// Pull a [`BlobTicket`] reusing an already-bound [`Endpoint`], verify its Bao stream
/// and full BLAKE3 hash, and atomically write the verified bytes to `out_path`.
pub async fn pull_file_with_endpoint(
    endpoint: &Endpoint,
    ticket: &BlobTicket,
    out_path: &Path,
) -> Result<PullBlobReport, TicketShareError> {
    pull_file_with_endpoint_timeout(endpoint, ticket, out_path, DEFAULT_TICKET_TRANSFER_TIMEOUT)
        .await
}

/// Same as [`pull_file_with_endpoint`], with an explicit transfer timeout.
pub async fn pull_file_with_endpoint_timeout(
    endpoint: &Endpoint,
    ticket: &BlobTicket,
    out_path: &Path,
    transfer_timeout: Duration,
) -> Result<PullBlobReport, TicketShareError> {
    pull_file_with_endpoint_inner(endpoint, ticket, out_path, transfer_timeout, transfer_timeout)
        .await
}

async fn pull_file_with_endpoint_inner(
    endpoint: &Endpoint,
    ticket: &BlobTicket,
    out_path: &Path,
    connect_timeout: Duration,
    transfer_timeout: Duration,
) -> Result<PullBlobReport, TicketShareError> {
    if ticket.format() != BlobFormat::Raw {
        return Err(TicketShareError::UnsupportedFormat {
            format: format!("{:?}", ticket.format()),
        });
    }

    let expected_hash = ticket.hash();
    let expected_hex = expected_hash.to_hex().to_string();
    let remote_addr = ticket.addr().clone();
    let remote_id = remote_addr.id.to_string();

    let data = timeout(transfer_timeout, async {
        let conn = timeout(
            connect_timeout,
            endpoint.connect(remote_addr, iroh_blobs::ALPN),
        )
        .await
        .map_err(|_| TicketShareError::Deadline)?
        .map_err(|err| TicketShareError::Transport {
            detail: format!("failed to connect to peer {remote_id}: {err}"),
        })?;
        let data = fetch_bao_verified_blob(conn, expected_hash, MAX_TICKET_BLOB_BYTES).await?;
        Ok::<Vec<u8>, TicketShareError>(data)
    })
    .await
    .map_err(|_| TicketShareError::Deadline)??;

    let actual_hex = blake3_hash_hex(&data);
    if actual_hex != expected_hex {
        return Err(TicketShareError::HashMismatch {
            expected: expected_hex,
            actual: actual_hex,
        });
    }

    let bytes = u64::try_from(data.len()).map_err(|_| TicketShareError::PayloadTooLarge {
        actual: u64::MAX,
        max: MAX_TICKET_BLOB_BYTES,
    })?;

    write_atomic_file(out_path, &data)?;

    Ok(PullBlobReport {
        hash_hex: actual_hex,
        bytes,
        endpoint_id: remote_id,
        out_path: out_path.to_path_buf(),
    })
}

/// Parse a `BlobTicket`, connect over live Iroh QUIC, stream Bao-verified bytes,
/// verify the BLAKE3 hash, and atomically write the output to `out_path`.
///
/// Uses direct-first fast connect when the ticket advertises direct IP addresses,
/// falling back to a relay-enabled endpoint only if direct connect fails or no direct
/// IP addresses are present.
pub async fn pull_blob_ticket_to_file(
    ticket: &str,
    out_path: &Path,
) -> Result<PullBlobReport, TicketShareError> {
    pull_blob_ticket_to_file_with_options(
        ticket,
        out_path,
        true,
        false,
        DEFAULT_TICKET_TRANSFER_TIMEOUT,
    )
    .await
}

/// Same as [`pull_blob_ticket_to_file`], with explicit relay, loopback, and timeout controls.
pub async fn pull_blob_ticket_to_file_with_options(
    ticket: &str,
    out_path: &Path,
    relay_enabled: bool,
    loopback_only: bool,
    transfer_timeout: Duration,
) -> Result<PullBlobReport, TicketShareError> {
    let parsed = BlobTicket::from_str(ticket.trim()).map_err(|err| {
        TicketShareError::InvalidTicket {
            detail: err.to_string(),
        }
    })?;
    if parsed.format() != BlobFormat::Raw {
        return Err(TicketShareError::UnsupportedFormat {
            format: format!("{:?}", parsed.format()),
        });
    }

    if loopback_only {
        let endpoint = bind_ticket_endpoint(false, true).await?;
        let res =
            pull_file_with_endpoint_timeout(&endpoint, &parsed, out_path, transfer_timeout).await;
        endpoint.close().await;
        return res;
    }

    let has_direct_addrs = parsed.addr().ip_addrs().next().is_some();
    if has_direct_addrs {
        let direct_addr = EndpointAddr::from_parts(
            parsed.addr().id,
            parsed.addr().ip_addrs().copied().map(TransportAddr::Ip),
        );
        let direct_ticket = BlobTicket::new(direct_addr, parsed.hash(), parsed.format());
        let direct_endpoint = bind_fast_pull_endpoint(false).await?;
        let connect_timeout = if relay_enabled {
            DIRECT_FIRST_CONNECT_TIMEOUT.min(transfer_timeout)
        } else {
            transfer_timeout
        };
        let direct_res = pull_file_with_endpoint_inner(
            &direct_endpoint,
            &direct_ticket,
            out_path,
            connect_timeout,
            transfer_timeout,
        )
        .await;
        direct_endpoint.close().await;

        match direct_res {
            Ok(report) => return Ok(report),
            Err(TicketShareError::Transport { .. } | TicketShareError::Deadline)
                if relay_enabled =>
            {
                // Direct path failed; fall back to relay-enabled endpoint below.
            }
            Err(err) => return Err(err),
        }
    } else if !relay_enabled {
        return Err(TicketShareError::Transport {
            detail: "BlobTicket contains no direct IP addresses and relay fallback is disabled"
                .to_owned(),
        });
    }

    let relay_endpoint = bind_fast_pull_endpoint(true).await?;
    let res =
        pull_file_with_endpoint_timeout(&relay_endpoint, &parsed, out_path, transfer_timeout).await;
    relay_endpoint.close().await;
    res
}

async fn collect_direct_first_endpoint_addr(
    endpoint: &Endpoint,
    relay_enabled: bool,
) -> Result<EndpointAddr, TicketShareError> {
    let mut addr_watcher = endpoint.watch_addr();
    let _ = timeout(DIRECT_ADDR_DISCOVERY_TIMEOUT, async {
        loop {
            if addr_watcher.get().ip_addrs().next().is_some() {
                break;
            }
            if addr_watcher.updated().await.is_err() {
                break;
            }
        }
    })
    .await;

    let mut addr = merge_bound_direct_sockets(endpoint, addr_watcher.get());

    // Only wait briefly for a relay URL if relay is enabled AND we have no non-loopback IP.
    let has_non_loopback_ip = addr.ip_addrs().any(|sock| !sock.ip().is_loopback());
    if relay_enabled && !has_non_loopback_ip && addr.relay_urls().next().is_none() {
        let _ = timeout(SENDER_RELAY_WAIT_CAP, async {
            loop {
                if addr_watcher.get().relay_urls().next().is_some() {
                    break;
                }
                if addr_watcher.updated().await.is_err() {
                    break;
                }
            }
        })
        .await;
        addr = merge_bound_direct_sockets(endpoint, addr_watcher.get());
    }

    if addr.addrs.is_empty() {
        wait_for_endpoint_addrs(endpoint).await?;
        addr = merge_bound_direct_sockets(endpoint, endpoint.addr());
    }

    Ok(addr)
}

fn merge_bound_direct_sockets(endpoint: &Endpoint, mut addr: EndpointAddr) -> EndpointAddr {
    let bound = endpoint.bound_sockets();
    for sock in &bound {
        if !sock.ip().is_unspecified() {
            addr = addr.with_ip_addr(*sock);
        }
    }
    if addr.ip_addrs().next().is_none() {
        for sock in &bound {
            let loopback_ip = match sock.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            addr = addr.with_ip_addr(SocketAddr::new(loopback_ip, sock.port()));
        }
    }
    addr
}

async fn bind_ticket_endpoint(
    relay_enabled: bool,
    loopback_only: bool,
) -> Result<Endpoint, TicketShareError> {
    let mut builder = if relay_enabled {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Default)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    }
    .transport_config(high_throughput_transport_config());
    if loopback_only {
        let loopback_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        builder = builder
            .bind_addr(loopback_v4)
            .map_err(|err| TicketShareError::Transport {
                detail: format!("bind_addr failed: {err}"),
            })?;
    }
    builder
        .bind()
        .await
        .map_err(|err| TicketShareError::Transport {
            detail: format!("endpoint bind failed: {err}"),
        })
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, TicketShareError> {
    let meta = fs::metadata(path).map_err(|err| TicketShareError::Io {
        detail: format!("failed to stat {}: {err}", path.display()),
    })?;
    if !meta.is_file() {
        return Err(TicketShareError::Io {
            detail: format!("{} is not a regular file", path.display()),
        });
    }
    let max_u64 = max_bytes as u64;
    if meta.len() > max_u64 {
        return Err(TicketShareError::PayloadTooLarge {
            actual: meta.len(),
            max: max_bytes,
        });
    }

    let file = File::open(path).map_err(|err| TicketShareError::Io {
        detail: format!("failed to open {}: {err}", path.display()),
    })?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(64 * 1024));
    let mut limited = file.take(max_u64.saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .map_err(|err| TicketShareError::Io {
            detail: format!("failed to read {}: {err}", path.display()),
        })?;
    if buf.len() > max_bytes {
        return Err(TicketShareError::PayloadTooLarge {
            actual: buf.len() as u64,
            max: max_bytes,
        });
    }
    Ok(buf)
}

fn write_atomic_file(dest: &Path, data: &[u8]) -> Result<(), TicketShareError> {
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| TicketShareError::Io {
        detail: format!("failed to create directory {}: {err}", parent.display()),
    })?;

    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mantle-pull");
    let pid = std::process::id();

    let (temp_path, mut temp_file) = loop {
        let nonce = TEMP_PULL_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.mantle-pull.{pid}.{nonce}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(TicketShareError::Io {
                    detail: format!("failed to create temp file {}: {err}", candidate.display()),
                });
            }
        }
    };

    if let Err(err) = temp_file
        .write_all(data)
        .and_then(|()| temp_file.sync_all())
    {
        drop(temp_file);
        let _ = fs::remove_file(&temp_path);
        return Err(TicketShareError::Io {
            detail: format!("failed to write temp file {}: {err}", temp_path.display()),
        });
    }
    drop(temp_file);

    if let Err(err) = fs::rename(&temp_path, dest) {
        let _ = fs::remove_file(&temp_path);
        return Err(TicketShareError::Io {
            detail: format!(
                "failed to atomically move {} to {}: {err}",
                temp_path.display(),
                dest.display()
            ),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[tokio::test]
    async fn fast_direct_share_and_pull_16mib_exceeds_high_throughput() {
        const PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_path = tmp.path().join("payload-16mib.bin");
        let cold_out = tmp.path().join("pulled-cold-16mib.bin");
        let warm_out = tmp.path().join("pulled-warm-16mib.bin");

        let mut payload = vec![0u8; PAYLOAD_BYTES];
        for (idx, chunk) in payload.chunks_exact_mut(8).enumerate() {
            let word = (idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        let expected_hash = blake3_hash_hex(&payload);
        fs::write(&src_path, &payload).expect("write 16 MiB source payload");

        let share_start = Instant::now();
        let handle = start_sharing_file_ticket(&src_path)
            .await
            .expect("start sharing 16 MiB ticket");
        let share_elapsed = share_start.elapsed();
        assert_eq!(handle.hash_hex, expected_hash);
        assert_eq!(handle.bytes, PAYLOAD_BYTES as u64);

        let parsed_ticket = BlobTicket::from_str(&handle.ticket).expect("parse minted BlobTicket");
        assert!(
            parsed_ticket.addr().ip_addrs().next().is_some(),
            "minted BlobTicket must include direct IP addresses"
        );

        // 1. Cold pull via default `pull_blob_ticket_to_file` (direct-first fast connect).
        let cold_start = Instant::now();
        let cold_report = pull_blob_ticket_to_file(&handle.ticket, &cold_out)
            .await
            .expect("cold pull 16 MiB blob");
        let cold_elapsed = cold_start.elapsed();
        assert_eq!(cold_report.hash_hex, expected_hash);
        assert_eq!(cold_report.bytes, PAYLOAD_BYTES as u64);
        assert_eq!(fs::read(&cold_out).expect("read cold output"), payload);

        // 2. Warm pull via reusable direct-first endpoint (`bind_fast_pull_endpoint` + `pull_file_with_endpoint`).
        let bind_start = Instant::now();
        let warm_endpoint = bind_fast_pull_endpoint(false)
            .await
            .expect("bind fast pull endpoint");
        let bind_elapsed = bind_start.elapsed();

        let warm_start = Instant::now();
        let warm_report = pull_file_with_endpoint(&warm_endpoint, &parsed_ticket, &warm_out)
            .await
            .expect("warm pull 16 MiB blob");
        let warm_elapsed = warm_start.elapsed();
        assert_eq!(warm_report.hash_hex, expected_hash);
        assert_eq!(warm_report.bytes, PAYLOAD_BYTES as u64);
        assert_eq!(fs::read(&warm_out).expect("read warm output"), payload);

        let mib = (PAYLOAD_BYTES as f64) / (1024.0 * 1024.0);
        let cold_mib_s = mib / cold_elapsed.as_secs_f64();
        let warm_mib_s = mib / warm_elapsed.as_secs_f64();
        eprintln!(
            "[fast_direct_share_and_pull_16mib] share={:.2}ms bind={:.2}ms cold={:.2}ms ({:.1} MiB/s) warm={:.2}ms ({:.1} MiB/s)",
            share_elapsed.as_secs_f64() * 1000.0,
            bind_elapsed.as_secs_f64() * 1000.0,
            cold_elapsed.as_secs_f64() * 1000.0,
            cold_mib_s,
            warm_elapsed.as_secs_f64() * 1000.0,
            warm_mib_s,
        );

        let (warm_budget, cold_budget) = if cfg!(debug_assertions) {
            (Duration::from_millis(800), Duration::from_millis(900))
        } else {
            (Duration::from_millis(150), Duration::from_millis(300))
        };
        assert!(
            warm_elapsed < warm_budget,
            "16 MiB warm pull took {:.2}ms (target < {}ms)",
            warm_elapsed.as_secs_f64() * 1000.0,
            warm_budget.as_millis()
        );
        assert!(
            cold_elapsed < cold_budget,
            "16 MiB cold pull took {:.2}ms (target < {}ms)",
            cold_elapsed.as_secs_f64() * 1000.0,
            cold_budget.as_millis()
        );

        warm_endpoint.close().await;
        handle.shutdown().await;
    }
}
