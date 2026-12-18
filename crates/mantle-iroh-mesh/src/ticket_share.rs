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
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, RelayMode};
use iroh_blobs::api::TempTag;
use iroh_blobs::store::mem::MemStore;
use iroh_blobs::ticket::BlobTicket;
use iroh_blobs::{BlobFormat, BlobsProtocol};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::blake3_hash_hex;
use crate::store_mesh::{
    MAX_STORE_BLOB_BYTES, StoreMeshError, fetch_bao_verified_blob, wait_for_endpoint_addrs,
};

/// Hard upper bound on a single file shared or pulled via `BlobTicket` (256 MiB).
pub const MAX_TICKET_BLOB_BYTES: usize = MAX_STORE_BLOB_BYTES;

/// Default connection and transfer timeout for `BlobTicket` pulls.
pub const DEFAULT_TICKET_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);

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
    wait_for_endpoint_addrs(&endpoint).await?;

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

    let addr = endpoint.addr();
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

/// Parse a `BlobTicket`, connect over live Iroh QUIC, stream Bao-verified bytes,
/// verify the BLAKE3 hash, and atomically write the output to `out_path`.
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

    let expected_hash = parsed.hash();
    let expected_hex = expected_hash.to_hex().to_string();
    let remote_addr = parsed.addr().clone();
    let remote_id = remote_addr.id.to_string();

    let endpoint = bind_ticket_endpoint(relay_enabled, loopback_only).await?;

    let fetch_result = timeout(transfer_timeout, async {
        let conn = endpoint
            .connect(remote_addr, iroh_blobs::ALPN)
            .await
            .map_err(|err| TicketShareError::Transport {
                detail: format!("failed to connect to peer {remote_id}: {err}"),
            })?;
        let data = fetch_bao_verified_blob(conn, expected_hash, MAX_TICKET_BLOB_BYTES).await?;
        Ok::<Vec<u8>, TicketShareError>(data)
    })
    .await;

    endpoint.close().await;

    let data = match fetch_result {
        Ok(res) => res?,
        Err(_) => return Err(TicketShareError::Deadline),
    };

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

async fn bind_ticket_endpoint(
    relay_enabled: bool,
    loopback_only: bool,
) -> Result<Endpoint, TicketShareError> {
    let mut builder = if relay_enabled {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    };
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
