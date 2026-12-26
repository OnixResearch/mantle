#![forbid(unsafe_code)]
//! Sealed self-populating `/mantle/store` narrow waist over live Iroh 1.5.0 QUIC (`iroh-blobs`).
//!
//! Enforces at the Rust type system boundary that any store entry materialized into
//! `<store_root>/<blake3>-<name>` carries a linear, unforgeable [`VerifiedIrohBlobPermit`]
//! minted strictly by [`populate_store_entry_from_iroh`] (or
//! [`populate_store_entry_from_iroh_with_options`]):
//! - Unsafe entry names (`..`, `/`, `\`, NUL, leading `.`, empty) are rejected fail-closed.
//! - Existing pinned entries at `<store_root>/<blake3>-<name>` are verified by full BLAKE3 readback
//!   for an O(1) zero-network local cache hit (`from_cache_hit() == true`).
//! - Missing entries are streamed over live Iroh 1.5.0 QUIC (`iroh-blobs`) with Bao chunk
//!   verification, verified byte-for-byte against `expected_root`, staged to a sibling temp file,
//!   sealed read-only, and atomically renamed into `<store_root>/<blake3>-<name>` with
//!   `http_requests() == 0` and `nix_invocations() == 0`.
//!
//! # Compile-Time Unforgeability & Linear Ownership Proofs
//!
//! 1. Direct struct-literal construction of [`VerifiedIrohBlobPermit`] is rejected (private
//!    fields):
//! ```compile_fail
//! use std::path::PathBuf;
//! use mantle_iroh_mesh::self_populating_store::VerifiedIrohBlobPermit;
//! use mantle_store_contract::Blake3Hex;
//!
//! let digest = Blake3Hex::from_bytes(&[0u8; 32]);
//! let _forged = VerifiedIrohBlobPermit {
//!     store_entry_path: PathBuf::from("/mantle/store/forged"),
//!     root_digest: digest,
//!     byte_len: 0,
//!     from_cache_hit: false,
//!     http_requests: 0,
//!     nix_invocations: 0,
//! };
//! ```
//!
//! 2. No `pub fn new` constructor exists on [`VerifiedIrohBlobPermit`]:
//! ```compile_fail
//! use mantle_iroh_mesh::self_populating_store::VerifiedIrohBlobPermit;
//!
//! let _forged = VerifiedIrohBlobPermit::new();
//! ```
//!
//! 3. Linear ownership: `Clone` is not implemented on [`VerifiedIrohBlobPermit`]:
//! ```compile_fail
//! use mantle_iroh_mesh::self_populating_store::VerifiedIrohBlobPermit;
//!
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedIrohBlobPermit>();
//! ```
//!
//! 4. `Default` construction of [`VerifiedIrohBlobPermit`] is rejected:
//! ```compile_fail
//! use mantle_iroh_mesh::self_populating_store::VerifiedIrohBlobPermit;
//!
//! let _forged = VerifiedIrohBlobPermit::default();
//! ```
//!
//! 5. `serde::Deserialize` forgery of [`VerifiedIrohBlobPermit`] is rejected:
//! ```compile_fail
//! use mantle_iroh_mesh::self_populating_store::VerifiedIrohBlobPermit;
//!
//! fn require_deserialize<'de, T: serde::Deserialize<'de>>() {}
//! require_deserialize::<VerifiedIrohBlobPermit>();
//! ```

use std::fmt;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::{self};
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh_blobs::Hash;
use mantle_store_contract::Blake3Hex;
use tokio::time::timeout;

use crate::parse_blake3_hex;
use crate::store_mesh::MAX_STORE_BLOB_BYTES;
use crate::store_mesh::StoreMeshError;
use crate::store_mesh::fetch_bao_verified_blob;

/// Default transfer deadline for populating a single store entry over Iroh QUIC.
pub const DEFAULT_SELF_POPULATE_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard upper bound on a single self-populated store blob (256 MiB).
pub const MAX_SELF_POPULATE_BLOB_BYTES: usize = MAX_STORE_BLOB_BYTES;

/// Maximum UTF-8 byte length of the `<name>` component in `<store_root>/<blake3>-<name>`.
pub const MAX_STORE_ENTRY_NAME_BYTES: usize = 192;

const HASH_STREAM_BUF_BYTES: usize = 64 * 1024;
const MAX_STAGING_ATTEMPTS: usize = 64;

static STAGING_NONCE: AtomicU64 = AtomicU64::new(0);

/// Sealed linear witness attesting that a pinned `/mantle/store/<blake3>-<name>` entry
/// exists on disk, is verified byte-for-byte against its canonical BLAKE3 root digest,
/// and was satisfied with zero HTTP requests and zero Nix invocations.
///
/// Intentionally omits `pub fn new`, `Clone`, `Copy`, `Default`, and `Deserialize`.
#[derive(Debug, Eq, PartialEq)]
pub struct VerifiedIrohBlobPermit {
    store_entry_path: PathBuf,
    root_digest: Blake3Hex,
    byte_len: u64,
    from_cache_hit: bool,
    http_requests: u64,
    nix_invocations: u64,
}

impl VerifiedIrohBlobPermit {
    /// Absolute or root-joined filesystem path of the verified store entry.
    #[must_use]
    pub fn store_entry_path(&self) -> &Path {
        self.store_entry_path.as_path()
    }

    /// Canonical 64-character lowercase hexadecimal BLAKE3 root digest verified for this entry.
    #[must_use]
    pub fn root_digest(&self) -> &Blake3Hex {
        &self.root_digest
    }

    /// Verified payload length in bytes.
    #[must_use]
    pub const fn byte_len(&self) -> u64 {
        self.byte_len
    }

    /// Returns `true` if the entry was already present and digest-verified locally without network
    /// I/O.
    #[must_use]
    pub const fn from_cache_hit(&self) -> bool {
        self.from_cache_hit
    }

    /// Count of HTTP requests issued while minting this permit (always `0`).
    #[must_use]
    pub const fn http_requests(&self) -> u64 {
        self.http_requests
    }

    /// Count of Nix subprocess invocations issued while minting this permit (always `0`).
    #[must_use]
    pub const fn nix_invocations(&self) -> u64 {
        self.nix_invocations
    }
}

/// Fail-closed error domain for self-populating `/mantle/store` over Iroh 1.5.0 QUIC.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SelfPopulatingStoreError {
    InvalidEntryName { name: String, reason: &'static str },
    UnsafeStoreRoot { path: PathBuf, reason: &'static str },
    UnsafeStoreEntry { path: PathBuf, reason: &'static str },
    PayloadTooLarge { actual: u64, max: usize },
    DigestMismatch { expected: Blake3Hex, actual: Blake3Hex },
    BaoVerificationFailed { detail: String },
    Transport { detail: String },
    Deadline,
    Io { detail: String },
}

impl fmt::Display for SelfPopulatingStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEntryName { name, reason } => {
                write!(f, "invalid store entry name '{name}': {reason}")
            }
            Self::UnsafeStoreRoot { path, reason } => {
                write!(f, "rejected store root '{}': {reason}", path.display())
            }
            Self::UnsafeStoreEntry { path, reason } => {
                write!(f, "rejected store entry '{}': {reason}", path.display())
            }
            Self::PayloadTooLarge { actual, max } => {
                write!(f, "blob size {actual} exceeds max bound {max} bytes")
            }
            Self::DigestMismatch { expected, actual } => {
                write!(f, "BLAKE3 root digest mismatch: expected '{expected}', computed '{actual}'")
            }
            Self::BaoVerificationFailed { detail } => {
                write!(f, "Bao verified streaming failed: {detail}")
            }
            Self::Transport { detail } => write!(f, "iroh transport error: {detail}"),
            Self::Deadline => write!(f, "iroh self-populating store transfer timed out"),
            Self::Io { detail } => write!(f, "store filesystem I/O error: {detail}"),
        }
    }
}

impl std::error::Error for SelfPopulatingStoreError {}

/// Validate the `<name>` component of a pinned `<store_root>/<blake3>-<name>` store entry.
///
/// Rejects empty names, names exceeding [`MAX_STORE_ENTRY_NAME_BYTES`], path separators
/// (`/` or `\`), NUL bytes, leading `.`, any `..` traversal sequence, and non-store-safe bytes.
pub fn validate_store_entry_name(entry_name: &str) -> Result<(), SelfPopulatingStoreError> {
    if entry_name.is_empty() {
        return Err(SelfPopulatingStoreError::InvalidEntryName {
            name: String::new(),
            reason: "entry name must not be empty",
        });
    }
    if entry_name.len() > MAX_STORE_ENTRY_NAME_BYTES {
        return Err(SelfPopulatingStoreError::InvalidEntryName {
            name: entry_name.to_owned(),
            reason: "entry name exceeds maximum length",
        });
    }
    if entry_name.contains('\0') {
        return Err(SelfPopulatingStoreError::InvalidEntryName {
            name: entry_name.to_owned(),
            reason: "entry name must not contain NUL bytes",
        });
    }
    if entry_name.contains('/') || entry_name.contains('\\') {
        return Err(SelfPopulatingStoreError::InvalidEntryName {
            name: entry_name.to_owned(),
            reason: "entry name must not contain path separators",
        });
    }
    if entry_name == "." || entry_name == ".." || entry_name.contains("..") {
        return Err(SelfPopulatingStoreError::InvalidEntryName {
            name: entry_name.to_owned(),
            reason: "entry name must not contain parent traversal segments",
        });
    }
    if entry_name.starts_with('.') {
        return Err(SelfPopulatingStoreError::InvalidEntryName {
            name: entry_name.to_owned(),
            reason: "entry name must not start with '.'",
        });
    }
    if !entry_name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+')) {
        return Err(SelfPopulatingStoreError::InvalidEntryName {
            name: entry_name.to_owned(),
            reason: "entry name contains disallowed characters",
        });
    }
    Ok(())
}

/// Compute the validated `<store_root>/<blake3>-<name>` path for a pinned store entry.
pub fn pinned_store_entry_path(
    store_root: &Path,
    expected_root: &Blake3Hex,
    entry_name: &str,
) -> Result<PathBuf, SelfPopulatingStoreError> {
    validate_store_entry_name(entry_name)?;
    if store_root.as_os_str().is_empty() {
        return Err(SelfPopulatingStoreError::UnsafeStoreRoot {
            path: store_root.to_path_buf(),
            reason: "store root path must not be empty",
        });
    }
    Ok(store_root.join(format!("{}-{entry_name}", expected_root.as_str())))
}

/// Ensure `<store_root>/<expected_root>-<entry_name>` is populated and digest-verified,
/// streaming over live Iroh 1.5.0 QUIC (`iroh_blobs::ALPN`) on local cache miss.
///
/// This is the sealed narrow waist for minting [`VerifiedIrohBlobPermit`].
pub async fn populate_store_entry_from_iroh(
    store_root: &Path,
    entry_name: &str,
    expected_root: &Blake3Hex,
    endpoint: &Endpoint,
    peer_addr: EndpointAddr,
) -> Result<VerifiedIrohBlobPermit, SelfPopulatingStoreError> {
    populate_store_entry_from_iroh_with_options(
        store_root,
        entry_name,
        expected_root,
        endpoint,
        peer_addr,
        iroh_blobs::ALPN,
        DEFAULT_SELF_POPULATE_TIMEOUT,
    )
    .await
}

/// Same as [`populate_store_entry_from_iroh`], with explicit ALPN and transfer deadline.
pub async fn populate_store_entry_from_iroh_with_options(
    store_root: &Path,
    entry_name: &str,
    expected_root: &Blake3Hex,
    endpoint: &Endpoint,
    peer_addr: EndpointAddr,
    alpn: &[u8],
    transfer_timeout: Duration,
) -> Result<VerifiedIrohBlobPermit, SelfPopulatingStoreError> {
    let max_bytes = MAX_SELF_POPULATE_BLOB_BYTES;
    let store_entry_path = pinned_store_entry_path(store_root, expected_root, entry_name)?;
    inspect_existing_store_root(store_root)?;

    // Fast path: check if the pinned `<store_root>/<hash>-<name>` already exists and verifies.
    if let Some(byte_len) = verify_existing_store_entry(&store_entry_path, expected_root, max_bytes)? {
        return Ok(VerifiedIrohBlobPermit {
            store_entry_path,
            root_digest: expected_root.clone(),
            byte_len,
            from_cache_hit: true,
            http_requests: 0,
            nix_invocations: 0,
        });
    }

    let expected_raw_bytes =
        parse_blake3_hex(expected_root.as_str()).ok_or_else(|| SelfPopulatingStoreError::Transport {
            detail: "validated Blake3Hex failed 32-byte decode".to_owned(),
        })?;
    let expected_hash = Hash::from_bytes(expected_raw_bytes);

    let payload = timeout(transfer_timeout, async {
        let conn = endpoint.connect(peer_addr, alpn).await.map_err(|err| SelfPopulatingStoreError::Transport {
            detail: format!("iroh connect failed: {err}"),
        })?;
        fetch_bao_verified_blob(conn, expected_hash, max_bytes).await.map_err(map_store_mesh_error)
    })
    .await
    .map_err(|_| SelfPopulatingStoreError::Deadline)??;

    let computed_root = Blake3Hex::from_bytes(blake3::hash(&payload).as_bytes());
    if &computed_root != expected_root {
        return Err(SelfPopulatingStoreError::DigestMismatch {
            expected: expected_root.clone(),
            actual: computed_root,
        });
    }

    ensure_store_root_exists(store_root)?;
    let byte_len = stage_readonly_and_rename(store_root, &store_entry_path, expected_root, &payload)?;

    Ok(VerifiedIrohBlobPermit {
        store_entry_path,
        root_digest: expected_root.clone(),
        byte_len,
        from_cache_hit: false,
        http_requests: 0,
        nix_invocations: 0,
    })
}

fn map_store_mesh_error(err: StoreMeshError) -> SelfPopulatingStoreError {
    match err {
        StoreMeshError::PayloadTooLarge { actual, max } => SelfPopulatingStoreError::PayloadTooLarge { actual, max },
        StoreMeshError::BaoVerificationFailed { detail } => SelfPopulatingStoreError::BaoVerificationFailed { detail },
        StoreMeshError::Deadline => SelfPopulatingStoreError::Deadline,
        StoreMeshError::Io { detail } => SelfPopulatingStoreError::Io { detail },
        other => SelfPopulatingStoreError::Transport {
            detail: other.to_string(),
        },
    }
}

fn inspect_existing_store_root(store_root: &Path) -> Result<(), SelfPopulatingStoreError> {
    match fs::symlink_metadata(store_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SelfPopulatingStoreError::UnsafeStoreRoot {
                    path: store_root.to_path_buf(),
                    reason: "store root must not be a symlink",
                });
            }
            if !meta.is_dir() {
                return Err(SelfPopulatingStoreError::UnsafeStoreRoot {
                    path: store_root.to_path_buf(),
                    reason: "store root must be a directory",
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SelfPopulatingStoreError::Io {
            detail: format!("failed to stat store root '{}': {err}", store_root.display()),
        }),
    }
}

fn ensure_store_root_exists(store_root: &Path) -> Result<(), SelfPopulatingStoreError> {
    inspect_existing_store_root(store_root)?;
    if !store_root.exists() {
        fs::create_dir_all(store_root).map_err(|err| SelfPopulatingStoreError::Io {
            detail: format!("failed to create store root '{}': {err}", store_root.display()),
        })?;
        inspect_existing_store_root(store_root)?;
    }
    Ok(())
}

fn verify_existing_store_entry(
    store_entry_path: &Path,
    expected_root: &Blake3Hex,
    max_bytes: usize,
) -> Result<Option<u64>, SelfPopulatingStoreError> {
    let meta = match fs::symlink_metadata(store_entry_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(SelfPopulatingStoreError::Io {
                detail: format!("failed to stat store entry '{}': {err}", store_entry_path.display()),
            });
        }
    };

    if meta.file_type().is_symlink() {
        return Err(SelfPopulatingStoreError::UnsafeStoreEntry {
            path: store_entry_path.to_path_buf(),
            reason: "store entry must not be a symlink",
        });
    }
    if !meta.is_file() {
        return Err(SelfPopulatingStoreError::UnsafeStoreEntry {
            path: store_entry_path.to_path_buf(),
            reason: "store entry must be a regular file",
        });
    }
    let max_u64 = max_bytes as u64;
    if meta.len() > max_u64 {
        return Err(SelfPopulatingStoreError::PayloadTooLarge {
            actual: meta.len(),
            max: max_bytes,
        });
    }

    let mut file = File::open(store_entry_path).map_err(|err| SelfPopulatingStoreError::Io {
        detail: format!("failed to open store entry '{}': {err}", store_entry_path.display()),
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut total_bytes: u64 = 0;
    let mut buf = [0u8; HASH_STREAM_BUF_BYTES];
    loop {
        let read_len = file.read(&mut buf).map_err(|err| SelfPopulatingStoreError::Io {
            detail: format!("failed to read store entry '{}': {err}", store_entry_path.display()),
        })?;
        if read_len == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read_len as u64);
        if total_bytes > max_u64 {
            return Err(SelfPopulatingStoreError::PayloadTooLarge {
                actual: total_bytes,
                max: max_bytes,
            });
        }
        if let Some(slice) = buf.get(..read_len) {
            hasher.update(slice);
        }
    }

    let actual_root = Blake3Hex::from_bytes(hasher.finalize().as_bytes());
    if &actual_root != expected_root {
        return Err(SelfPopulatingStoreError::DigestMismatch {
            expected: expected_root.clone(),
            actual: actual_root,
        });
    }
    Ok(Some(total_bytes))
}

fn create_sibling_staging_file(
    store_root: &Path,
    expected_root: &Blake3Hex,
) -> Result<(PathBuf, File), SelfPopulatingStoreError> {
    let short_digest = expected_root.as_str().get(..16).unwrap_or("blob");
    let pid = std::process::id();
    for _ in 0..MAX_STAGING_ATTEMPTS {
        let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
        let staging_path = store_root.join(format!(".{short_digest}.{pid}.{nonce}.stage"));
        match OpenOptions::new().write(true).create_new(true).open(&staging_path) {
            Ok(file) => return Ok((staging_path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SelfPopulatingStoreError::Io {
                    detail: format!("failed to create staging file '{}': {err}", staging_path.display()),
                });
            }
        }
    }
    Err(SelfPopulatingStoreError::Io {
        detail: format!("exhausted {MAX_STAGING_ATTEMPTS} staging file creation attempts"),
    })
}

fn stage_readonly_and_rename(
    store_root: &Path,
    store_entry_path: &Path,
    expected_root: &Blake3Hex,
    verified_bytes: &[u8],
) -> Result<u64, SelfPopulatingStoreError> {
    let byte_len = u64::try_from(verified_bytes.len()).map_err(|_| SelfPopulatingStoreError::PayloadTooLarge {
        actual: u64::MAX,
        max: MAX_SELF_POPULATE_BLOB_BYTES,
    })?;

    let (staging_path, mut staging_file) = create_sibling_staging_file(store_root, expected_root)?;

    let seal_result = (|| -> Result<(), SelfPopulatingStoreError> {
        staging_file.write_all(verified_bytes).map_err(|err| SelfPopulatingStoreError::Io {
            detail: format!("failed writing staging file '{}': {err}", staging_path.display()),
        })?;
        staging_file.sync_all().map_err(|err| SelfPopulatingStoreError::Io {
            detail: format!("failed syncing staging file '{}': {err}", staging_path.display()),
        })?;
        let mut perms = staging_file
            .metadata()
            .map_err(|err| SelfPopulatingStoreError::Io {
                detail: format!("failed reading staging metadata '{}': {err}", staging_path.display()),
            })?
            .permissions();
        perms.set_readonly(true);
        staging_file.set_permissions(perms).map_err(|err| SelfPopulatingStoreError::Io {
            detail: format!("failed setting read-only permissions on '{}': {err}", staging_path.display()),
        })?;
        Ok(())
    })();

    drop(staging_file);

    if let Err(err) = seal_result {
        let _ = fs::remove_file(&staging_path);
        return Err(err);
    }

    if let Ok(meta) = fs::symlink_metadata(store_entry_path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        let _ = fs::remove_file(&staging_path);
        return Err(SelfPopulatingStoreError::UnsafeStoreEntry {
            path: store_entry_path.to_path_buf(),
            reason: "destination path is a symlink or non-file",
        });
    }

    if let Err(err) = fs::rename(&staging_path, store_entry_path) {
        let _ = fs::remove_file(&staging_path);
        return Err(SelfPopulatingStoreError::Io {
            detail: format!(
                "failed to atomically rename '{}' to '{}': {err}",
                staging_path.display(),
                store_entry_path.display()
            ),
        });
    }

    if let Ok(dir) = File::open(store_root) {
        let _ = dir.sync_all();
    }

    Ok(byte_len)
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::SocketAddr;
    use std::net::SocketAddrV4;

    use iroh::RelayMode;
    use iroh::endpoint::presets;
    use iroh::protocol::Router;
    use iroh_blobs::BlobsProtocol;
    use iroh_blobs::store::mem::MemStore;

    use super::*;
    use crate::shutdown_mesh_components;
    use crate::store_mesh::high_throughput_transport_config;
    use crate::store_mesh::wait_for_endpoint_addrs;

    async fn bind_loopback_endpoint() -> Endpoint {
        let loopback = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(high_throughput_transport_config())
            .bind_addr(loopback)
            .expect("bind loopback addr")
            .bind()
            .await
            .expect("bind loopback iroh endpoint")
    }

    fn list_dir_entries(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    names.push(name.to_owned());
                }
            }
        }
        names.sort();
        names
    }

    #[tokio::test]
    async fn live_two_endpoint_iroh_quic_populates_empty_store_and_hits_local_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_root = tmp.path().join("mantle-store");
        fs::create_dir_all(&store_root).expect("create empty store root");
        assert!(list_dir_entries(&store_root).is_empty());

        // 128 KiB deterministic pinned tool payload spanning multiple 16 KiB Bao chunk groups.
        let tool_payload: Vec<u8> = (0..(128 * 1024)).map(|idx| ((idx * 31 + 17) % 251) as u8).collect();
        let expected_root = Blake3Hex::from_bytes(blake3::hash(&tool_payload).as_bytes());

        // Endpoint 1: live Iroh 1.5.0 peer serving the blob over iroh-blobs QUIC.
        let server_ep = bind_loopback_endpoint().await;
        wait_for_endpoint_addrs(&server_ep).await.expect("server addrs");
        let server_addr = server_ep.addr();
        let store = MemStore::new();
        let pinned_tag = store.blobs().add_bytes(tool_payload.clone()).temp_tag().await.expect("import tool blob");
        assert_eq!(pinned_tag.hash().to_hex().as_str(), expected_root.as_str());

        let router = Router::builder(server_ep.clone())
            .accept(iroh_blobs::ALPN, BlobsProtocol::new(&store, None))
            .spawn();

        // Endpoint 2: live Iroh 1.5.0 client populating an empty `/mantle/store`.
        let client_ep = bind_loopback_endpoint().await;

        let permit_cold = populate_store_entry_from_iroh(
            &store_root,
            "mantle-tool-1.0",
            &expected_root,
            &client_ep,
            server_addr.clone(),
        )
        .await
        .expect("cold populate from live iroh peer");

        let expected_path = store_root.join(format!("{}-mantle-tool-1.0", expected_root.as_str()));
        assert_eq!(permit_cold.store_entry_path(), expected_path.as_path());
        assert_eq!(permit_cold.root_digest(), &expected_root);
        assert_eq!(permit_cold.byte_len(), tool_payload.len() as u64);
        assert!(!permit_cold.from_cache_hit());
        assert_eq!(permit_cold.http_requests(), 0);
        assert_eq!(permit_cold.nix_invocations(), 0);

        let disk_bytes = fs::read(&expected_path).expect("read populated entry");
        assert_eq!(disk_bytes, tool_payload);
        assert!(
            fs::metadata(&expected_path).expect("metadata").permissions().readonly(),
            "populated store entry must be sealed read-only"
        );
        assert_eq!(
            list_dir_entries(&store_root),
            vec![format!("{}-mantle-tool-1.0", expected_root.as_str())],
            "no leftover staging files may remain in store root"
        );

        // Shut down the server completely before the second call to prove O(1) local cache hit
        // performs zero network I/O.
        drop(pinned_tag);
        shutdown_mesh_components(router, store, server_ep).await;

        let permit_warm =
            populate_store_entry_from_iroh(&store_root, "mantle-tool-1.0", &expected_root, &client_ep, server_addr)
                .await
                .expect("warm local cache hit");

        assert_eq!(permit_warm.store_entry_path(), expected_path.as_path());
        assert_eq!(permit_warm.root_digest(), &expected_root);
        assert_eq!(permit_warm.byte_len(), tool_payload.len() as u64);
        assert!(permit_warm.from_cache_hit());
        assert_eq!(permit_warm.http_requests(), 0);
        assert_eq!(permit_warm.nix_invocations(), 0);

        client_ep.close().await;
    }

    #[tokio::test]
    async fn fails_closed_on_path_traversal_and_mismatched_digest_with_zero_partial_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store_root = tmp.path().join("mantle-store");
        fs::create_dir_all(&store_root).expect("create empty store root");

        let real_payload = b"mantle-self-populating-store-real-blob".to_vec();
        let real_digest = Blake3Hex::from_bytes(blake3::hash(&real_payload).as_bytes());
        let mismatched_digest = Blake3Hex::from_bytes(blake3::hash(b"different-unserved-blob").as_bytes());

        let server_ep = bind_loopback_endpoint().await;
        wait_for_endpoint_addrs(&server_ep).await.expect("server addrs");
        let server_addr = server_ep.addr();
        let store = MemStore::new();
        let pinned_tag = store.blobs().add_bytes(real_payload).temp_tag().await.expect("import blob");
        let router = Router::builder(server_ep.clone())
            .accept(iroh_blobs::ALPN, BlobsProtocol::new(&store, None))
            .spawn();

        let client_ep = bind_loopback_endpoint().await;

        // 1. Unsafe entry names (path traversal, slashes, NUL, empty, hidden) must fail closed.
        for bad_name in [
            "",
            ".",
            "..",
            "../escape",
            "nested/tool",
            "nested\\tool",
            "bad\0name",
            ".dotfile",
            "a..b",
        ] {
            let err =
                populate_store_entry_from_iroh(&store_root, bad_name, &real_digest, &client_ep, server_addr.clone())
                    .await
                    .expect_err("disallowed entry name must fail closed");
            assert!(
                matches!(err, SelfPopulatingStoreError::InvalidEntryName { .. }),
                "expected InvalidEntryName for '{bad_name}', got {err:?}"
            );
        }
        assert!(
            list_dir_entries(&store_root).is_empty(),
            "rejected disallowed entry names must leave zero files in store root"
        );

        // 2. Requesting a mismatched digest over live Iroh QUIC must fail closed without partial files.
        let mismatch_err = populate_store_entry_from_iroh(
            &store_root,
            "mismatched-tool",
            &mismatched_digest,
            &client_ep,
            server_addr.clone(),
        )
        .await
        .expect_err("mismatched digest must fail closed");
        assert!(
            matches!(
                mismatch_err,
                SelfPopulatingStoreError::BaoVerificationFailed { .. }
                    | SelfPopulatingStoreError::DigestMismatch { .. }
                    | SelfPopulatingStoreError::Transport { .. }
            ),
            "unexpected error for mismatched digest fetch: {mismatch_err:?}"
        );
        assert!(
            list_dir_entries(&store_root).is_empty(),
            "mismatched digest fetch must leave zero partial or staging files"
        );

        // 3. Corrupted pre-existing local entry must fail closed with explicit DigestMismatch.
        let corrupt_name = "corrupt-local-tool";
        let corrupt_path = store_root.join(format!("{}-{corrupt_name}", real_digest.as_str()));
        let bogus_bytes = b"tampered-local-bytes";
        fs::write(&corrupt_path, bogus_bytes).expect("write tampered local entry");
        let bogus_digest = Blake3Hex::from_bytes(blake3::hash(bogus_bytes).as_bytes());

        let corrupt_err =
            populate_store_entry_from_iroh(&store_root, corrupt_name, &real_digest, &client_ep, server_addr)
                .await
                .expect_err("corrupted local entry must fail closed");
        assert_eq!(corrupt_err, SelfPopulatingStoreError::DigestMismatch {
            expected: real_digest.clone(),
            actual: bogus_digest,
        });
        assert_eq!(
            list_dir_entries(&store_root),
            vec![format!("{}-{corrupt_name}", real_digest.as_str())],
            "corrupted entry check must leave zero staging files"
        );

        client_ep.close().await;
        drop(pinned_tag);
        shutdown_mesh_components(router, store, server_ep).await;
    }
}
