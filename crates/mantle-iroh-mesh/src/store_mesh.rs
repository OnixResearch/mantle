//! Fleet-wide Bao-verified `iroh-blobs` store & generation mesh.
//!
//! Provides:
//! - Canonical ALPN [`STORE_BLOBS_ALPN`] (`/onix/store-blobs/1`) backed by
//!   `iroh-blobs` Bao chunk-verified streaming over live Iroh QUIC, gated by
//!   an Ed25519 [`StoreMeshPeerPolicy`] allowlist loaded from
//!   `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`), with bounded
//!   concurrency and transfer timeouts.
//! - Companion framed store-path-to-blob lookup ALPN [`STORE_LOOKUP_ALPN`]
//!   (`/onix/store-lookup/1`) for discovering artifact hashes by validated
//!   `/nix/store/<32char>-<name>` store path.
//! - Allowlist-gated `iroh-gossip` (`iroh-smol-kv` with bounded expiry)
//!   [`StoreHaveAnnouncement`] (`onix.store-have.v1`) replication into a
//!   bounded in-memory [`BoundedStorePeerIndex`] that ranks peers by overlap.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bao_tree::io::BaoContentItem;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, VarInt, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, Watcher};
use iroh_blobs::api::TempTag;
use iroh_blobs::get::fsm;
use iroh_blobs::protocol::GetRequest;
use iroh_blobs::provider::events::EventSender;
use iroh_blobs::store::mem::MemStore;
use iroh_blobs::ticket::BlobTicket;
use iroh_blobs::{BlobFormat, Hash};
use iroh_gossip::{Gossip, TopicId};
use iroh_smol_kv::{Client as KvClient, Config as KvConfig, ExpiryConfig, WriteScope};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::{BLAKE3_HEX_LEN, blake3_hash_hex, is_canonical_blake3_hex, parse_blake3_hex};

/// Canonical ALPN for Bao-verified fleet store & generation blob transfers.
pub const STORE_BLOBS_ALPN: &[u8] = b"/onix/store-blobs/1";

/// Companion ALPN for framed store-path-to-blob lookup queries.
pub const STORE_LOOKUP_ALPN: &[u8] = b"/onix/store-lookup/1";

/// Canonical schema identifier for store-mesh gossip have announcements.
pub const STORE_HAVE_SCHEMA: &str = "onix.store-have.v1";

/// Default filesystem path for the fleet peer allowlist configuration.
pub const DEFAULT_IROH_FLEET_CONFIG_PATH: &str = "/etc/kiln/iroh-fleet.json";

/// Canonical gossip topic label derived into a 32-byte `TopicId` via BLAKE3.
pub const STORE_HAVE_GOSSIP_TOPIC_LABEL: &str = "onix.store-have.v1";

/// Maximum number of allowlisted fleet peers in one [`StoreMeshPeerPolicy`].
pub const MAX_ALLOWED_PEERS: usize = 64;

/// Maximum number of distinct `(store_path, blake3_hex)` artifacts tracked in [`BoundedStorePeerIndex`].
pub const MAX_INDEX_ARTIFACTS: usize = 4096;

/// Maximum number of peer holders tracked per artifact in [`BoundedStorePeerIndex`].
pub const MAX_PEERS_PER_ARTIFACT: usize = 32;

/// Maximum UTF-8 byte length of a validated `/nix/store/<32char>-<name>` path.
pub const MAX_STORE_PATH_BYTES: usize = 512;

/// Hard upper bound on a single published or fetched store blob (256 MiB).
pub const MAX_STORE_BLOB_BYTES: usize = 256 * 1024 * 1024;

/// Hard upper bound on aggregate locally published blob bytes pinned in one [`StoreMeshNode`] (256 MiB).
pub const MAX_LOCAL_PUBLISHED_BYTES: usize = 256 * 1024 * 1024;

/// Maximum framed lookup RPC payload size (64 KiB).
pub const MAX_STORE_LOOKUP_FRAME_BYTES: usize = 64 * 1024;

/// Maximum serialized byte size of one `StoreHaveAnnouncement` gossip message.
pub const STORE_HAVE_MAX_GOSSIP_BYTES: usize = 4096;

/// Maximum number of artifacts returned by a single `ListArtifacts` lookup.
pub const MAX_LIST_ARTIFACTS_LIMIT: usize = 256;

/// Maximum number of locally published artifacts pinned in one [`StoreMeshNode`].
pub const MAX_LOCAL_PUBLISHED_ARTIFACTS: usize = 4096;

/// Default network/RPC deadline for store-mesh operations.
pub const DEFAULT_STORE_MESH_TIMEOUT: Duration = Duration::from_secs(30);

/// Default concurrent bi-stream limit for lookup requests.
pub const DEFAULT_MAX_CONCURRENT_LOOKUP_STREAMS: usize = 32;

/// Default concurrent connection limit for `/onix/store-blobs/1` transfers.
pub const DEFAULT_MAX_CONCURRENT_BLOB_CONNECTIONS: usize = 32;

/// Default expiry horizon for `iroh-smol-kv` store-have gossip records (1 hour).
pub const DEFAULT_GOSSIP_EXPIRY_HORIZON: Duration = Duration::from_secs(3600);

/// Default expiry sweep interval for `iroh-smol-kv` store-have gossip records (60s).
pub const DEFAULT_GOSSIP_EXPIRY_CHECK_INTERVAL: Duration = Duration::from_secs(60);

const FRAME_HEADER_BYTES: usize = 4;
const INITIAL_STREAM_BUF_CAPACITY: usize = 64 * 1024;
const NIX_STORE_PREFIX: &str = "/nix/store/";
const NIX_STORE_HASH_LEN: usize = 32;
const ENDPOINT_ADDR_INIT_TIMEOUT: Duration = Duration::from_secs(10);
const STORE_MESH_DENIED_CODE: u32 = 403;
const STORE_MESH_DENIED_REASON: &[u8] = b"peer_not_allowlisted";
const STORE_MESH_BUSY_CODE: u32 = 429;
const STORE_MESH_BUSY_REASON: &[u8] = b"concurrency_limit_reached";
const STORE_MESH_TIMEOUT_CODE: u32 = 408;
const STORE_MESH_TIMEOUT_REASON: &[u8] = b"transfer_timeout";

/// Fail-closed error domain for the Bao-verified store & generation mesh.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreMeshError {
    InvalidFleetConfig {
        detail: String,
    },
    EmptyAllowlist,
    TooManyAllowedPeers {
        count: usize,
        max: usize,
    },
    InvalidEndpointId {
        value: String,
    },
    PeerNotAllowlisted {
        peer_id: String,
    },
    PeerIdentityMismatch {
        expected: String,
        actual: String,
    },
    InvalidSchema {
        expected: &'static str,
        actual: String,
    },
    InvalidStorePath {
        path: String,
    },
    InvalidDigest {
        field: &'static str,
    },
    InvalidBounds {
        detail: String,
    },
    MetadataConflict {
        store_path: String,
        blake3_hex: String,
        detail: String,
    },
    PayloadTooLarge {
        actual: u64,
        max: usize,
    },
    HashMismatch {
        expected: String,
        actual: String,
    },
    BaoVerificationFailed {
        detail: String,
    },
    NotFound {
        subject: String,
    },
    RemoteDenied {
        reason: String,
    },
    FrameTooLarge {
        len: usize,
        max: usize,
    },
    ProtocolError {
        detail: String,
    },
    Transport {
        detail: String,
    },
    Deadline,
    Io {
        detail: String,
    },
    Json {
        detail: String,
    },
}

impl fmt::Display for StoreMeshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFleetConfig { detail } => {
                write!(f, "invalid iroh-fleet configuration: {detail}")
            }
            Self::EmptyAllowlist => {
                write!(f, "iroh-fleet allowlist must contain at least one peer")
            }
            Self::TooManyAllowedPeers { count, max } => {
                write!(f, "allowed peer count {count} exceeds bound {max}")
            }
            Self::InvalidEndpointId { value } => {
                write!(f, "invalid canonical 64-hex Ed25519 EndpointId '{value}'")
            }
            Self::PeerNotAllowlisted { peer_id } => {
                write!(f, "remote peer '{peer_id}' is not in store-mesh allowlist")
            }
            Self::PeerIdentityMismatch { expected, actual } => write!(
                f,
                "peer identity mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::InvalidSchema { expected, actual } => {
                write!(f, "invalid schema '{actual}'; expected '{expected}'")
            }
            Self::InvalidStorePath { path } => {
                write!(
                    f,
                    "invalid Nix store path '{path}'; expected /nix/store/<32char>-<name>"
                )
            }
            Self::InvalidDigest { field } => write!(
                f,
                "field '{field}' must be a canonical lowercase {BLAKE3_HEX_LEN}-hex BLAKE3 digest"
            ),
            Self::InvalidBounds { detail } => write!(f, "invalid store-mesh bounds: {detail}"),
            Self::MetadataConflict {
                store_path,
                blake3_hex,
                detail,
            } => write!(
                f,
                "conflicting artifact metadata for ({store_path}, {blake3_hex}): {detail}"
            ),
            Self::PayloadTooLarge { actual, max } => {
                write!(f, "blob size {actual} exceeds max_bytes bound {max}")
            }
            Self::HashMismatch { expected, actual } => write!(
                f,
                "BLAKE3 digest mismatch: expected '{expected}', computed '{actual}'"
            ),
            Self::BaoVerificationFailed { detail } => {
                write!(f, "Bao verified streaming failed: {detail}")
            }
            Self::NotFound { subject } => write!(f, "store artifact not found: {subject}"),
            Self::RemoteDenied { reason } => {
                write!(f, "remote store peer denied request: {reason}")
            }
            Self::FrameTooLarge { len, max } => {
                write!(f, "store-lookup frame length {len} exceeds bound {max}")
            }
            Self::ProtocolError { detail } => write!(f, "store-mesh protocol error: {detail}"),
            Self::Transport { detail } => write!(f, "store-mesh transport error: {detail}"),
            Self::Deadline => write!(f, "store-mesh operation timed out"),
            Self::Io { detail } => write!(f, "store-mesh I/O error: {detail}"),
            Self::Json { detail } => write!(f, "store-mesh JSON error: {detail}"),
        }
    }
}

impl std::error::Error for StoreMeshError {}

/// Injectable millisecond clock port for deterministic store-mesh announcement timestamps.
#[derive(Clone)]
pub struct StoreMeshClock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl fmt::Debug for StoreMeshClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoreMeshClock(<fn>)")
    }
}

impl Default for StoreMeshClock {
    fn default() -> Self {
        Self::monotonic()
    }
}

impl StoreMeshClock {
    /// Deterministic monotonic counter starting at `1` (avoids ambient wall clocks).
    #[must_use]
    pub fn monotonic() -> Self {
        let counter = Arc::new(AtomicU64::new(0));
        Self(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst).saturating_add(1)
        }))
    }

    /// Construct a clock port from an explicit caller-supplied timestamp provider.
    #[must_use]
    pub fn from_fn(f: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Read the next timestamp in milliseconds.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        (self.0)()
    }
}

/// Compute the deterministic 32-byte `iroh-gossip` [`TopicId`] for a label.
#[must_use]
pub fn topic_id_for_label(label: &str) -> TopicId {
    TopicId::from_bytes(*blake3::hash(label.as_bytes()).as_bytes())
}

/// Validate a canonical `/nix/store/<32char>-<name>` store path.
pub fn validate_nix_store_path(path: &str) -> Result<(), StoreMeshError> {
    if path.len() > MAX_STORE_PATH_BYTES {
        return Err(StoreMeshError::InvalidStorePath {
            path: path.to_owned(),
        });
    }
    let Some(rest) = path.strip_prefix(NIX_STORE_PREFIX) else {
        return Err(StoreMeshError::InvalidStorePath {
            path: path.to_owned(),
        });
    };
    if rest.len() < NIX_STORE_HASH_LEN + 2 {
        return Err(StoreMeshError::InvalidStorePath {
            path: path.to_owned(),
        });
    }
    let Some((hash_part, tail)) = rest.split_at_checked(NIX_STORE_HASH_LEN) else {
        return Err(StoreMeshError::InvalidStorePath {
            path: path.to_owned(),
        });
    };
    if !hash_part
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z'))
    {
        return Err(StoreMeshError::InvalidStorePath {
            path: path.to_owned(),
        });
    }
    let Some(name) = tail.strip_prefix('-') else {
        return Err(StoreMeshError::InvalidStorePath {
            path: path.to_owned(),
        });
    };
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || !name.bytes().all(|b| {
            matches!(
                b,
                b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'+' | b'-' | b'.' | b'_' | b'?' | b'='
            )
        })
    {
        return Err(StoreMeshError::InvalidStorePath {
            path: path.to_owned(),
        });
    }
    Ok(())
}

/// Parse a canonical lowercase 64-hex Ed25519 [`EndpointId`].
pub fn parse_canonical_endpoint_id(value: &str) -> Result<EndpointId, StoreMeshError> {
    if !is_canonical_blake3_hex(value) {
        return Err(StoreMeshError::InvalidEndpointId {
            value: value.to_owned(),
        });
    }
    EndpointId::from_str(value).map_err(|_| StoreMeshError::InvalidEndpointId {
        value: value.to_owned(),
    })
}

/// Parse a canonical lowercase 64-hex BLAKE3 digest into an `iroh_blobs::Hash`.
pub fn parse_blob_hash_hex(hex: &str, field: &'static str) -> Result<Hash, StoreMeshError> {
    let bytes = parse_blake3_hex(hex).ok_or(StoreMeshError::InvalidDigest { field })?;
    Ok(Hash::from_bytes(bytes))
}

/// Selects which peer Ed25519 [`EndpointId`] identities to admit when building a
/// [`StoreMeshPeerPolicy`] from `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetEndpointSelector {
    /// Admit each peer's `kiln_endpoint_id` (falling back to `endpoint_id` when omitted).
    Kiln,
    /// Admit each peer's `mantle_endpoint_id` (falling back to `endpoint_id` when omitted).
    Mantle,
    /// Admit every validated Ed25519 identity present on each peer (`endpoint_id`,
    /// `kiln_endpoint_id`, `mantle_endpoint_id`) plus top-level `allowed_peers`.
    All,
}

/// ALPN port allocation entry from `onix.iroh-fleet.v1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IrohFleetAlpnEntry {
    pub alpn: String,
    pub udp_port: u16,
    pub service: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// Host capability block from `onix.iroh-fleet.v1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IrohFleetCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_kvm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_blobs_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_alpn: Option<String>,
}

/// Per-peer service endpoint URIs emitted in `onix.iroh-fleet.v1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IrohFleetPeerEndpoints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiln_rpc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiln_raft: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mantle_cas: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_blobs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_cache: Option<String>,
}

/// One fleet peer descriptor from `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IrohFleetPeerRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv4: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kiln_endpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mantle_endpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raft_voter: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_kvm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_blobs_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_alpn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<IrohFleetPeerEndpoints>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_addrs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

/// JSON configuration shape for `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IrohFleetConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_underlay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_subnet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<IrohFleetCapabilities>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alpns: Vec<IrohFleetAlpnEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<IrohFleetPeerRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_peers: Vec<String>,
}

/// Strict fail-closed Ed25519 [`EndpointId`] allowlist parsed from `/etc/kiln/iroh-fleet.json`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreMeshPeerPolicy {
    allowed: BTreeSet<EndpointId>,
    records: Vec<IrohFleetPeerRecord>,
}

impl StoreMeshPeerPolicy {
    /// Construct an explicit fail-closed policy that denies every peer.
    #[must_use]
    pub fn deny_all() -> Self {
        Self {
            allowed: BTreeSet::new(),
            records: Vec::new(),
        }
    }

    /// Construct a policy from an explicit set of allowlisted Ed25519 [`EndpointId`]s.
    pub fn from_endpoint_ids(
        ids: impl IntoIterator<Item = EndpointId>,
    ) -> Result<Self, StoreMeshError> {
        let mut allowed = BTreeSet::new();
        for id in ids {
            allowed.insert(id);
            if allowed.len() > MAX_ALLOWED_PEERS {
                return Err(StoreMeshError::TooManyAllowedPeers {
                    count: allowed.len(),
                    max: MAX_ALLOWED_PEERS,
                });
            }
        }
        if allowed.is_empty() {
            return Err(StoreMeshError::EmptyAllowlist);
        }
        Ok(Self {
            allowed,
            records: Vec::new(),
        })
    }

    /// Parse `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`), admitting all validated
    /// peer identities (`endpoint_id`, `kiln_endpoint_id`, `mantle_endpoint_id`, `allowed_peers`).
    pub fn from_fleet_json(raw_json: &str) -> Result<Self, StoreMeshError> {
        Self::from_fleet_json_with_selector(raw_json, FleetEndpointSelector::All)
    }

    /// Parse `/etc/kiln/iroh-fleet.json` admitting only `kiln_endpoint_id` (or `endpoint_id` fallback).
    pub fn from_fleet_json_for_kiln(raw_json: &str) -> Result<Self, StoreMeshError> {
        Self::from_fleet_json_with_selector(raw_json, FleetEndpointSelector::Kiln)
    }

    /// Parse `/etc/kiln/iroh-fleet.json` admitting only `mantle_endpoint_id` (or `endpoint_id` fallback).
    pub fn from_fleet_json_for_mantle(raw_json: &str) -> Result<Self, StoreMeshError> {
        Self::from_fleet_json_with_selector(raw_json, FleetEndpointSelector::Mantle)
    }

    /// Parse and fail-closed validate `/etc/kiln/iroh-fleet.json` using `selector`.
    ///
    /// Every present `endpoint_id`, `kiln_endpoint_id`, and `mantle_endpoint_id` on every
    /// peer is strictly validated as a canonical lowercase 64-hex Ed25519 key regardless
    /// of which selector is active.
    pub fn from_fleet_json_with_selector(
        raw_json: &str,
        selector: FleetEndpointSelector,
    ) -> Result<Self, StoreMeshError> {
        let config: IrohFleetConfig =
            serde_json::from_str(raw_json).map_err(|err| StoreMeshError::Json {
                detail: err.to_string(),
            })?;
        if let Some(schema) = &config.schema
            && (schema.is_empty() || !schema.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(StoreMeshError::InvalidFleetConfig {
                detail: "schema must be non-empty ASCII graphic text".to_owned(),
            });
        }

        let mut allowed = BTreeSet::new();
        for record in &config.peers {
            if let Some(host) = &record.host
                && (host.is_empty()
                    || host.len() > 128
                    || !host.bytes().all(|b| b.is_ascii_graphic()))
            {
                return Err(StoreMeshError::InvalidFleetConfig {
                    detail: format!("invalid host token '{host}'"),
                });
            }

            let generic_id = match &record.endpoint_id {
                Some(raw) => Some(parse_canonical_endpoint_id(raw)?),
                None => None,
            };
            let kiln_id = match &record.kiln_endpoint_id {
                Some(raw) => Some(parse_canonical_endpoint_id(raw)?),
                None => None,
            };
            let mantle_id = match &record.mantle_endpoint_id {
                Some(raw) => Some(parse_canonical_endpoint_id(raw)?),
                None => None,
            };

            if generic_id.is_none() && kiln_id.is_none() && mantle_id.is_none() {
                return Err(StoreMeshError::InvalidFleetConfig {
                    detail: format!(
                        "peer '{}' must specify endpoint_id, kiln_endpoint_id, or mantle_endpoint_id",
                        record.host.as_deref().unwrap_or("<unnamed>")
                    ),
                });
            }

            match selector {
                FleetEndpointSelector::Kiln => {
                    if let Some(id) = kiln_id.or(generic_id) {
                        insert_allowed_peer(&mut allowed, id)?;
                    }
                }
                FleetEndpointSelector::Mantle => {
                    if let Some(id) = mantle_id.or(generic_id) {
                        insert_allowed_peer(&mut allowed, id)?;
                    }
                }
                FleetEndpointSelector::All => {
                    if let Some(id) = generic_id {
                        insert_allowed_peer(&mut allowed, id)?;
                    }
                    if let Some(id) = kiln_id {
                        insert_allowed_peer(&mut allowed, id)?;
                    }
                    if let Some(id) = mantle_id {
                        insert_allowed_peer(&mut allowed, id)?;
                    }
                }
            }
        }

        for raw_id in &config.allowed_peers {
            let id = parse_canonical_endpoint_id(raw_id)?;
            if selector == FleetEndpointSelector::All || config.peers.is_empty() {
                insert_allowed_peer(&mut allowed, id)?;
            }
        }

        if allowed.is_empty() {
            return Err(StoreMeshError::EmptyAllowlist);
        }
        Ok(Self {
            allowed,
            records: config.peers,
        })
    }

    /// Load and validate a peer allowlist from `path` (admitting all validated fleet IDs).
    pub fn load_from_path(path: &Path) -> Result<Self, StoreMeshError> {
        Self::load_from_path_with_selector(path, FleetEndpointSelector::All)
    }

    /// Load and validate a peer allowlist from `path` with an explicit [`FleetEndpointSelector`].
    pub fn load_from_path_with_selector(
        path: &Path,
        selector: FleetEndpointSelector,
    ) -> Result<Self, StoreMeshError> {
        let raw = std::fs::read_to_string(path).map_err(|err| StoreMeshError::Io {
            detail: err.to_string(),
        })?;
        Self::from_fleet_json_with_selector(&raw, selector)
    }

    /// Load and validate the default fleet allowlist at `/etc/kiln/iroh-fleet.json`.
    pub fn load_default() -> Result<Self, StoreMeshError> {
        Self::load_from_path(Path::new(DEFAULT_IROH_FLEET_CONFIG_PATH))
    }

    /// Returns `true` iff `peer_id` is explicitly allowlisted.
    #[must_use]
    pub fn is_allowed(&self, peer_id: &EndpointId) -> bool {
        self.allowed.contains(peer_id)
    }

    /// Fail-closed allowlist check returning [`StoreMeshError::PeerNotAllowlisted`] on denial.
    pub fn check_allowed(&self, peer_id: &EndpointId) -> Result<(), StoreMeshError> {
        if !self.is_allowed(peer_id) {
            return Err(StoreMeshError::PeerNotAllowlisted {
                peer_id: peer_id.to_string(),
            });
        }
        Ok(())
    }

    /// Returns the canonical set of allowlisted Ed25519 [`EndpointId`]s.
    #[must_use]
    pub fn allowed_peers(&self) -> &BTreeSet<EndpointId> {
        &self.allowed
    }

    /// Returns parsed fleet peer metadata records (if loaded from JSON).
    #[must_use]
    pub fn peer_records(&self) -> &[IrohFleetPeerRecord] {
        &self.records
    }
}

fn insert_allowed_peer(
    allowed: &mut BTreeSet<EndpointId>,
    id: EndpointId,
) -> Result<(), StoreMeshError> {
    allowed.insert(id);
    if allowed.len() > MAX_ALLOWED_PEERS {
        return Err(StoreMeshError::TooManyAllowedPeers {
            count: allowed.len(),
            max: MAX_ALLOWED_PEERS,
        });
    }
    Ok(())
}

/// Typed artifact categories replicated over the fleet store mesh.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreArtifactKind {
    StorePath,
    Generation,
    GateReceipt,
}

/// Typed gossip announcement advertising that an allowlisted peer holds a verified artifact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreHaveAnnouncement {
    pub schema: String,
    pub peer_id: String,
    pub artifact_kind: StoreArtifactKind,
    pub store_path: String,
    pub blake3_hex: String,
    pub size_bytes: u64,
    pub announced_ms: u64,
}

impl StoreHaveAnnouncement {
    /// Construct and validate a canonical `onix.store-have.v1` announcement.
    pub fn new(
        peer_id: EndpointId,
        artifact_kind: StoreArtifactKind,
        store_path: String,
        blake3_hex: String,
        size_bytes: u64,
        announced_ms: u64,
    ) -> Result<Self, StoreMeshError> {
        let announcement = Self {
            schema: STORE_HAVE_SCHEMA.to_owned(),
            peer_id: peer_id.to_string(),
            artifact_kind,
            store_path,
            blake3_hex,
            size_bytes,
            announced_ms,
        };
        let _parsed_peer = announcement.validate()?;
        Ok(announcement)
    }

    /// Fail-closed validation of schema, Ed25519 peer id, `/nix/store/` path,
    /// canonical 64-hex BLAKE3 digest, and byte bound.
    pub fn validate(&self) -> Result<EndpointId, StoreMeshError> {
        if self.schema != STORE_HAVE_SCHEMA {
            return Err(StoreMeshError::InvalidSchema {
                expected: STORE_HAVE_SCHEMA,
                actual: self.schema.clone(),
            });
        }
        let peer_id = parse_canonical_endpoint_id(&self.peer_id)?;
        validate_nix_store_path(&self.store_path)?;
        if !is_canonical_blake3_hex(&self.blake3_hex) {
            return Err(StoreMeshError::InvalidDigest {
                field: "announcement.blake3_hex",
            });
        }
        if self.size_bytes > MAX_STORE_BLOB_BYTES as u64 {
            return Err(StoreMeshError::PayloadTooLarge {
                actual: self.size_bytes,
                max: MAX_STORE_BLOB_BYTES,
            });
        }
        Ok(peer_id)
    }

    /// Serialize this validated announcement into a bounded gossip payload.
    pub fn encode_gossip_bytes(&self) -> Result<Vec<u8>, StoreMeshError> {
        let _peer = self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|err| StoreMeshError::Json {
            detail: err.to_string(),
        })?;
        if bytes.len() > STORE_HAVE_MAX_GOSSIP_BYTES {
            return Err(StoreMeshError::FrameTooLarge {
                len: bytes.len(),
                max: STORE_HAVE_MAX_GOSSIP_BYTES,
            });
        }
        Ok(bytes)
    }

    /// Decode and fail-closed validate an incoming gossip payload.
    pub fn decode_gossip_bytes(bytes: &[u8]) -> Result<Self, StoreMeshError> {
        if bytes.len() > STORE_HAVE_MAX_GOSSIP_BYTES {
            return Err(StoreMeshError::FrameTooLarge {
                len: bytes.len(),
                max: STORE_HAVE_MAX_GOSSIP_BYTES,
            });
        }
        let announcement: Self =
            serde_json::from_slice(bytes).map_err(|err| StoreMeshError::Json {
                detail: err.to_string(),
            })?;
        let _peer = announcement.validate()?;
        Ok(announcement)
    }
}

/// Composite key identifying a `(store_path, blake3_hex)` artifact in [`BoundedStorePeerIndex`].
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct StoreArtifactKey {
    pub store_path: String,
    pub blake3_hex: String,
}

/// Indexed peer-holder record for one `(store_path, blake3_hex)` artifact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexedStoreArtifact {
    pub artifact_kind: StoreArtifactKind,
    pub store_path: String,
    pub blake3_hex: String,
    pub size_bytes: u64,
    peers: BTreeMap<EndpointId, u64>,
    last_seen_seq: u64,
}

impl IndexedStoreArtifact {
    /// Returns the sorted list of allowlisted peers currently known to hold this artifact.
    #[must_use]
    pub fn peers(&self) -> Vec<EndpointId> {
        self.peers.keys().copied().collect()
    }
}

/// Peer ranking entry returned by [`BoundedStorePeerIndex::rank_peers_by_overlap`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerOverlapRank {
    pub peer_id: EndpointId,
    pub matched_artifacts: usize,
    pub matched_bytes: u64,
}

/// Bounded in-memory peer-to-artifact index tracking which allowlisted peers hold
/// which `(store_path, blake3_hex)` artifacts for overlap-aware peer selection.
#[derive(Clone, Debug)]
pub struct BoundedStorePeerIndex {
    max_artifacts: usize,
    max_peers_per_artifact: usize,
    next_seq: u64,
    artifacts: BTreeMap<StoreArtifactKey, IndexedStoreArtifact>,
}

impl Default for BoundedStorePeerIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundedStorePeerIndex {
    /// Create a new bounded index using default bounds ([`MAX_INDEX_ARTIFACTS`], [`MAX_PEERS_PER_ARTIFACT`]).
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_artifacts: MAX_INDEX_ARTIFACTS,
            max_peers_per_artifact: MAX_PEERS_PER_ARTIFACT,
            next_seq: 0,
            artifacts: BTreeMap::new(),
        }
    }

    /// Create a bounded index with custom explicit ceilings (`<=` hard crate caps).
    pub fn with_limits(
        max_artifacts: usize,
        max_peers_per_artifact: usize,
    ) -> Result<Self, StoreMeshError> {
        if max_artifacts == 0 || max_artifacts > MAX_INDEX_ARTIFACTS {
            return Err(StoreMeshError::InvalidBounds {
                detail: format!("max_artifacts must be in 1..={MAX_INDEX_ARTIFACTS}"),
            });
        }
        if max_peers_per_artifact == 0 || max_peers_per_artifact > MAX_PEERS_PER_ARTIFACT {
            return Err(StoreMeshError::InvalidBounds {
                detail: format!("max_peers_per_artifact must be in 1..={MAX_PEERS_PER_ARTIFACT}"),
            });
        }
        Ok(Self {
            max_artifacts,
            max_peers_per_artifact,
            next_seq: 0,
            artifacts: BTreeMap::new(),
        })
    }

    /// Number of distinct `(store_path, blake3_hex)` entries currently tracked.
    #[must_use]
    pub fn artifact_count(&self) -> usize {
        self.artifacts.len()
    }

    /// Validate and admit a [`StoreHaveAnnouncement`] if its peer is allowlisted by `policy`.
    ///
    /// Rejects conflicting `size_bytes` or `artifact_kind` if another peer already
    /// recorded immutable metadata for the exact `(store_path, blake3_hex)` key.
    pub fn record_announcement(
        &mut self,
        policy: &StoreMeshPeerPolicy,
        announcement: &StoreHaveAnnouncement,
    ) -> Result<(), StoreMeshError> {
        let peer_id = announcement.validate()?;
        policy.check_allowed(&peer_id)?;

        let key = StoreArtifactKey {
            store_path: announcement.store_path.clone(),
            blake3_hex: announcement.blake3_hex.clone(),
        };

        if let Some(existing) = self.artifacts.get(&key) {
            if existing.size_bytes != announcement.size_bytes {
                return Err(StoreMeshError::MetadataConflict {
                    store_path: announcement.store_path.clone(),
                    blake3_hex: announcement.blake3_hex.clone(),
                    detail: format!(
                        "size_bytes mismatch: existing {}, announced {}",
                        existing.size_bytes, announcement.size_bytes
                    ),
                });
            }
            if existing.artifact_kind != announcement.artifact_kind {
                return Err(StoreMeshError::MetadataConflict {
                    store_path: announcement.store_path.clone(),
                    blake3_hex: announcement.blake3_hex.clone(),
                    detail: format!(
                        "artifact_kind mismatch: existing {:?}, announced {:?}",
                        existing.artifact_kind, announcement.artifact_kind
                    ),
                });
            }
        }

        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;

        if !self.artifacts.contains_key(&key) && self.artifacts.len() >= self.max_artifacts {
            let oldest_key = self
                .artifacts
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen_seq)
                .map(|(k, _)| k.clone());
            if let Some(evict) = oldest_key {
                self.artifacts.remove(&evict);
            }
        }

        let entry = self
            .artifacts
            .entry(key)
            .or_insert_with(|| IndexedStoreArtifact {
                artifact_kind: announcement.artifact_kind,
                store_path: announcement.store_path.clone(),
                blake3_hex: announcement.blake3_hex.clone(),
                size_bytes: announcement.size_bytes,
                peers: BTreeMap::new(),
                last_seen_seq: seq,
            });
        entry.last_seen_seq = seq;

        if !entry.peers.contains_key(&peer_id) && entry.peers.len() >= self.max_peers_per_artifact {
            let oldest_peer = entry
                .peers
                .iter()
                .min_by_key(|(_, seen_seq)| **seen_seq)
                .map(|(p, _)| *p);
            if let Some(evict_peer) = oldest_peer {
                entry.peers.remove(&evict_peer);
            }
        }
        entry.peers.insert(peer_id, seq);
        Ok(())
    }

    /// Return all allowlisted peers known to hold the exact `(store_path, blake3_hex)` artifact.
    #[must_use]
    pub fn peers_for_artifact(&self, store_path: &str, blake3_hex: &str) -> Vec<EndpointId> {
        let key = StoreArtifactKey {
            store_path: store_path.to_owned(),
            blake3_hex: blake3_hex.to_owned(),
        };
        self.artifacts
            .get(&key)
            .map(IndexedStoreArtifact::peers)
            .unwrap_or_default()
    }

    /// Return all allowlisted peers known to hold any artifact matching `blake3_hex`.
    #[must_use]
    pub fn peers_for_blake3(&self, blake3_hex: &str) -> Vec<EndpointId> {
        let mut peers = BTreeSet::new();
        for (key, entry) in &self.artifacts {
            if key.blake3_hex == blake3_hex {
                for peer in entry.peers.keys() {
                    peers.insert(*peer);
                }
            }
        }
        peers.into_iter().collect()
    }

    /// Look up all indexed artifact records matching a `store_path`.
    #[must_use]
    pub fn lookup_by_store_path(&self, store_path: &str) -> Vec<&IndexedStoreArtifact> {
        self.artifacts
            .iter()
            .filter(|(key, _)| key.store_path == store_path)
            .map(|(_, entry)| entry)
            .collect()
    }

    /// Rank peers by highest overlap against a desired set of `(store_path, blake3_hex)` artifacts.
    ///
    /// Sorted by descending `matched_artifacts`, then descending `matched_bytes`,
    /// then ascending `EndpointId` for deterministic tie-breaking.
    #[must_use]
    pub fn rank_peers_by_overlap(&self, wanted: &[(String, String)]) -> Vec<PeerOverlapRank> {
        let mut tally: BTreeMap<EndpointId, (usize, u64)> = BTreeMap::new();
        let mut unique_wanted = BTreeSet::new();
        for (store_path, blake3_hex) in wanted {
            let key = StoreArtifactKey {
                store_path: store_path.clone(),
                blake3_hex: blake3_hex.clone(),
            };
            if !unique_wanted.insert(key.clone()) {
                continue;
            }
            if let Some(entry) = self.artifacts.get(&key) {
                for peer in entry.peers.keys() {
                    let slot = tally.entry(*peer).or_insert((0, 0));
                    slot.0 = slot.0.saturating_add(1);
                    slot.1 = slot.1.saturating_add(entry.size_bytes);
                }
            }
        }
        let mut ranked: Vec<PeerOverlapRank> = tally
            .into_iter()
            .map(
                |(peer_id, (matched_artifacts, matched_bytes))| PeerOverlapRank {
                    peer_id,
                    matched_artifacts,
                    matched_bytes,
                },
            )
            .collect();
        ranked.sort_by(|left, right| {
            right
                .matched_artifacts
                .cmp(&left.matched_artifacts)
                .then_with(|| right.matched_bytes.cmp(&left.matched_bytes))
                .then_with(|| left.peer_id.cmp(&right.peer_id))
        });
        ranked
    }
}

/// Canonical metadata descriptor for a store artifact published on a peer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreArtifactDescriptor {
    pub artifact_kind: StoreArtifactKind,
    pub store_path: String,
    pub blake3_hex: String,
    pub size_bytes: u64,
}

impl StoreArtifactDescriptor {
    /// Fail-closed validation of store path, canonical 64-hex BLAKE3 digest, and size bound.
    pub fn validate(&self) -> Result<(), StoreMeshError> {
        validate_nix_store_path(&self.store_path)?;
        if !is_canonical_blake3_hex(&self.blake3_hex) {
            return Err(StoreMeshError::InvalidDigest {
                field: "descriptor.blake3_hex",
            });
        }
        if self.size_bytes > MAX_STORE_BLOB_BYTES as u64 {
            return Err(StoreMeshError::PayloadTooLarge {
                actual: self.size_bytes,
                max: MAX_STORE_BLOB_BYTES,
            });
        }
        Ok(())
    }
}

/// Ticket returned when publishing a store artifact into a [`StoreMeshNode`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreBlobTicket {
    pub peer_addr: EndpointAddr,
    pub artifact_kind: StoreArtifactKind,
    pub store_path: String,
    pub blake3_hex: String,
    pub size_bytes: u64,
    pub blob_ticket: String,
}

impl StoreBlobTicket {
    /// Build a canonical [`StoreHaveAnnouncement`] for this published artifact.
    pub fn to_announcement(
        &self,
        announced_ms: u64,
    ) -> Result<StoreHaveAnnouncement, StoreMeshError> {
        StoreHaveAnnouncement::new(
            self.peer_addr.id,
            self.artifact_kind,
            self.store_path.clone(),
            self.blake3_hex.clone(),
            self.size_bytes,
            announced_ms,
        )
    }
}

/// Framed RPC request exchanged over [`STORE_LOOKUP_ALPN`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreLookupRequest {
    ByStorePath { store_path: String },
    ByBlake3 { blake3_hex: String },
    ListArtifacts { limit: usize },
}

/// Framed RPC response returned over [`STORE_LOOKUP_ALPN`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreLookupResponse {
    Found { descriptor: StoreArtifactDescriptor },
    NotFound,
    Artifacts { items: Vec<StoreArtifactDescriptor> },
    Denied { reason: String },
}

/// Configuration for binding a live [`StoreMeshNode`].
#[derive(Clone, Debug)]
pub struct StoreMeshConfig {
    pub bind_loopback_only: bool,
    pub relay_enabled: bool,
    pub rpc_timeout: Duration,
    pub max_concurrent_lookup_streams: usize,
    pub max_concurrent_blob_connections: usize,
    pub max_local_published_artifacts: usize,
    pub max_local_published_bytes: usize,
    pub gossip_topic_id: TopicId,
    pub gossip_expiry_horizon: Duration,
    pub gossip_expiry_check_interval: Duration,
    pub clock: StoreMeshClock,
}

impl Default for StoreMeshConfig {
    fn default() -> Self {
        Self {
            bind_loopback_only: false,
            relay_enabled: false,
            rpc_timeout: DEFAULT_STORE_MESH_TIMEOUT,
            max_concurrent_lookup_streams: DEFAULT_MAX_CONCURRENT_LOOKUP_STREAMS,
            max_concurrent_blob_connections: DEFAULT_MAX_CONCURRENT_BLOB_CONNECTIONS,
            max_local_published_artifacts: MAX_LOCAL_PUBLISHED_ARTIFACTS,
            max_local_published_bytes: MAX_LOCAL_PUBLISHED_BYTES,
            gossip_topic_id: topic_id_for_label(STORE_HAVE_GOSSIP_TOPIC_LABEL),
            gossip_expiry_horizon: DEFAULT_GOSSIP_EXPIRY_HORIZON,
            gossip_expiry_check_interval: DEFAULT_GOSSIP_EXPIRY_CHECK_INTERVAL,
            clock: StoreMeshClock::monotonic(),
        }
    }
}

impl StoreMeshConfig {
    /// Loopback-only, relay-disabled configuration for deterministic local tests.
    #[must_use]
    pub fn loopback() -> Self {
        Self {
            bind_loopback_only: true,
            relay_enabled: false,
            ..Self::default()
        }
    }

    /// Validate configuration bounds fail-closed.
    pub fn validate(&self) -> Result<(), StoreMeshError> {
        if self.rpc_timeout.is_zero() || self.rpc_timeout > Duration::from_secs(300) {
            return Err(StoreMeshError::InvalidBounds {
                detail: "rpc_timeout must be in 1ms..=300s".to_owned(),
            });
        }
        if self.max_concurrent_lookup_streams == 0 || self.max_concurrent_lookup_streams > 1024 {
            return Err(StoreMeshError::InvalidBounds {
                detail: "max_concurrent_lookup_streams must be in 1..=1024".to_owned(),
            });
        }
        if self.max_concurrent_blob_connections == 0 || self.max_concurrent_blob_connections > 1024
        {
            return Err(StoreMeshError::InvalidBounds {
                detail: "max_concurrent_blob_connections must be in 1..=1024".to_owned(),
            });
        }
        if self.max_local_published_artifacts == 0
            || self.max_local_published_artifacts > MAX_LOCAL_PUBLISHED_ARTIFACTS
        {
            return Err(StoreMeshError::InvalidBounds {
                detail: format!(
                    "max_local_published_artifacts must be in 1..={MAX_LOCAL_PUBLISHED_ARTIFACTS}"
                ),
            });
        }
        if self.max_local_published_bytes == 0
            || self.max_local_published_bytes > MAX_LOCAL_PUBLISHED_BYTES
        {
            return Err(StoreMeshError::InvalidBounds {
                detail: format!(
                    "max_local_published_bytes must be in 1..={MAX_LOCAL_PUBLISHED_BYTES}"
                ),
            });
        }
        if self.gossip_expiry_horizon.is_zero()
            || self.gossip_expiry_horizon > Duration::from_secs(86_400)
        {
            return Err(StoreMeshError::InvalidBounds {
                detail: "gossip_expiry_horizon must be in 1ms..=86400s".to_owned(),
            });
        }
        if self.gossip_expiry_check_interval.is_zero()
            || self.gossip_expiry_check_interval > self.gossip_expiry_horizon
        {
            return Err(StoreMeshError::InvalidBounds {
                detail: "gossip_expiry_check_interval must be in 1ms..=gossip_expiry_horizon"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Allowlist-gated `iroh-blobs` [`ProtocolHandler`] served on [`STORE_BLOBS_ALPN`]
/// with explicit connection concurrency limits and transfer timeout.
#[derive(Clone, Debug)]
pub(crate) struct AllowlistedBlobsProtocol {
    pub(crate) store: iroh_blobs::api::Store,
    pub(crate) policy: Arc<StoreMeshPeerPolicy>,
    pub(crate) concurrency: Arc<Semaphore>,
    pub(crate) transfer_timeout: Duration,
}

impl ProtocolHandler for AllowlistedBlobsProtocol {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote_id = conn.remote_id();
        if !self.policy.is_allowed(&remote_id) {
            conn.close(
                VarInt::from_u32(STORE_MESH_DENIED_CODE),
                STORE_MESH_DENIED_REASON,
            );
            return Ok(());
        }
        let Ok(_permit) = self.concurrency.clone().try_acquire_owned() else {
            conn.close(
                VarInt::from_u32(STORE_MESH_BUSY_CODE),
                STORE_MESH_BUSY_REASON,
            );
            return Ok(());
        };
        if timeout(
            self.transfer_timeout,
            iroh_blobs::provider::handle_connection(
                conn.clone(),
                self.store.clone(),
                EventSender::DEFAULT,
            ),
        )
        .await
        .is_err()
        {
            conn.close(
                VarInt::from_u32(STORE_MESH_TIMEOUT_CODE),
                STORE_MESH_TIMEOUT_REASON,
            );
        }
        Ok(())
    }

    async fn shutdown(&self) {
        let _ = self.store.shutdown().await;
    }
}

/// Allowlist-gated `iroh-gossip` [`ProtocolHandler`] served on `iroh_gossip::ALPN`.
#[derive(Clone, Debug)]
pub(crate) struct AllowlistedGossipProtocol {
    pub(crate) gossip: Gossip,
    pub(crate) policy: Arc<StoreMeshPeerPolicy>,
}

impl ProtocolHandler for AllowlistedGossipProtocol {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote_id = conn.remote_id();
        if !self.policy.is_allowed(&remote_id) {
            conn.close(
                VarInt::from_u32(STORE_MESH_DENIED_CODE),
                STORE_MESH_DENIED_REASON,
            );
            return Ok(());
        }
        self.gossip.accept(conn).await
    }

    async fn shutdown(&self) {
        let _ = self.gossip.shutdown().await;
    }
}

#[derive(Clone, Debug)]
struct PublishedCatalogEntry {
    descriptor: StoreArtifactDescriptor,
    last_used_seq: u64,
}

#[derive(Debug)]
pub(crate) struct LocalStoreCatalog {
    max_artifacts: usize,
    max_bytes: usize,
    total_bytes: usize,
    access_seq: u64,
    by_store_path: BTreeMap<String, PublishedCatalogEntry>,
    by_blake3: BTreeMap<String, StoreArtifactDescriptor>,
    hash_ref_counts: BTreeMap<String, usize>,
    pinned_tags: BTreeMap<String, TempTag>,
}

impl LocalStoreCatalog {
    pub(crate) fn new(max_artifacts: usize, max_bytes: usize) -> Self {
        Self {
            max_artifacts,
            max_bytes,
            total_bytes: 0,
            access_seq: 0,
            by_store_path: BTreeMap::new(),
            by_blake3: BTreeMap::new(),
            hash_ref_counts: BTreeMap::new(),
            pinned_tags: BTreeMap::new(),
        }
    }

    /// Insert or replace `descriptor` with its pinned `TempTag`, evicting LRU entries
    /// as needed so count and aggregate bytes remain strictly bounded and unreferenced
    /// `TempTag`s are dropped cleanly.
    fn insert_or_replace(
        &mut self,
        descriptor: StoreArtifactDescriptor,
        tag: TempTag,
    ) -> Result<(), StoreMeshError> {
        let new_bytes = usize::try_from(descriptor.size_bytes).map_err(|_| {
            StoreMeshError::PayloadTooLarge {
                actual: descriptor.size_bytes,
                max: self.max_bytes,
            }
        })?;
        if new_bytes > self.max_bytes {
            return Err(StoreMeshError::PayloadTooLarge {
                actual: descriptor.size_bytes,
                max: self.max_bytes,
            });
        }

        // Remove any prior publication at the same store_path so its old hash refcount drops cleanly.
        if let Some(previous) = self.by_store_path.remove(&descriptor.store_path) {
            self.release_entry_accounting(&previous.descriptor);
        }

        // Evict LRU store_path entries until both count and aggregate byte caps fit.
        while self.by_store_path.len() >= self.max_artifacts
            || self.total_bytes.saturating_add(new_bytes) > self.max_bytes
        {
            let Some(oldest_path) = self
                .by_store_path
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            if let Some(removed) = self.by_store_path.remove(&oldest_path) {
                self.release_entry_accounting(&removed.descriptor);
            }
        }

        self.access_seq = self.access_seq.saturating_add(1);
        let seq = self.access_seq;
        let hash = descriptor.blake3_hex.clone();
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
        *self.hash_ref_counts.entry(hash.clone()).or_insert(0) += 1;
        self.by_blake3.insert(hash.clone(), descriptor.clone());
        self.pinned_tags.entry(hash).or_insert(tag);
        self.by_store_path.insert(
            descriptor.store_path.clone(),
            PublishedCatalogEntry {
                descriptor,
                last_used_seq: seq,
            },
        );
        Ok(())
    }

    fn release_entry_accounting(&mut self, old: &StoreArtifactDescriptor) {
        let old_bytes = usize::try_from(old.size_bytes).unwrap_or(0);
        self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        let remove_hash = match self.hash_ref_counts.get_mut(&old.blake3_hex) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => true,
        };
        if remove_hash {
            self.hash_ref_counts.remove(&old.blake3_hex);
            self.by_blake3.remove(&old.blake3_hex);
            self.pinned_tags.remove(&old.blake3_hex);
        } else {
            // Re-point `by_blake3` to a surviving store_path sharing this hash if needed.
            if self
                .by_blake3
                .get(&old.blake3_hex)
                .is_some_and(|d| d.store_path == old.store_path)
                && let Some(other) = self
                    .by_store_path
                    .values()
                    .find(|entry| entry.descriptor.blake3_hex == old.blake3_hex)
            {
                self.by_blake3
                    .insert(old.blake3_hex.clone(), other.descriptor.clone());
            }
        }
    }

    fn list_bounded(&self, limit: usize) -> Vec<StoreArtifactDescriptor> {
        let bounded_limit = limit.min(MAX_LIST_ARTIFACTS_LIMIT);
        let mut items = Vec::new();
        // Reserve overhead for `{"kind":"artifacts","items":[]}` + commas.
        let mut estimated_bytes: usize = 64;
        for entry in self.by_store_path.values().take(bounded_limit) {
            let item_len = serde_json::to_vec(&entry.descriptor)
                .map_or(usize::MAX, |encoded| encoded.len().saturating_add(1));
            if estimated_bytes.saturating_add(item_len) > MAX_STORE_LOOKUP_FRAME_BYTES {
                break;
            }
            estimated_bytes = estimated_bytes.saturating_add(item_len);
            items.push(entry.descriptor.clone());
        }
        items
    }
}

/// Allowlist-gated framed lookup [`ProtocolHandler`] served on [`STORE_LOOKUP_ALPN`].
#[derive(Clone, Debug)]
pub(crate) struct StoreLookupProtocolHandler {
    pub(crate) policy: Arc<StoreMeshPeerPolicy>,
    pub(crate) catalog: Arc<RwLock<LocalStoreCatalog>>,
    pub(crate) concurrency: Arc<Semaphore>,
    pub(crate) rpc_timeout: Duration,
}

impl StoreLookupProtocolHandler {
    fn handle_request(&self, request: StoreLookupRequest) -> StoreLookupResponse {
        let Ok(guard) = self.catalog.read() else {
            return StoreLookupResponse::Denied {
                reason: "catalog_lock_poisoned".to_owned(),
            };
        };
        match request {
            StoreLookupRequest::ByStorePath { store_path } => {
                if validate_nix_store_path(&store_path).is_err() {
                    return StoreLookupResponse::Denied {
                        reason: "invalid_store_path".to_owned(),
                    };
                }
                match guard.by_store_path.get(&store_path) {
                    Some(entry) => StoreLookupResponse::Found {
                        descriptor: entry.descriptor.clone(),
                    },
                    None => StoreLookupResponse::NotFound,
                }
            }
            StoreLookupRequest::ByBlake3 { blake3_hex } => {
                if !is_canonical_blake3_hex(&blake3_hex) {
                    return StoreLookupResponse::Denied {
                        reason: "invalid_blake3_hex".to_owned(),
                    };
                }
                match guard.by_blake3.get(&blake3_hex) {
                    Some(descriptor) => StoreLookupResponse::Found {
                        descriptor: descriptor.clone(),
                    },
                    None => StoreLookupResponse::NotFound,
                }
            }
            StoreLookupRequest::ListArtifacts { limit } => StoreLookupResponse::Artifacts {
                items: guard.list_bounded(limit),
            },
        }
    }
}

impl ProtocolHandler for StoreLookupProtocolHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote_id = conn.remote_id();
        if !self.policy.is_allowed(&remote_id) {
            conn.close(
                VarInt::from_u32(STORE_MESH_DENIED_CODE),
                STORE_MESH_DENIED_REASON,
            );
            return Ok(());
        }

        let mut tasks = JoinSet::new();
        let closed = conn.closed();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                _ = &mut closed => break,
                _ = tasks.join_next(), if !tasks.is_empty() => {}
                accepted = conn.accept_bi() => {
                    let Ok((mut send, mut recv)) = accepted else {
                        break;
                    };
                    let Ok(permit) = self.concurrency.clone().try_acquire_owned() else {
                        let _ = send.reset(0u32.into());
                        let _ = recv.stop(0u32.into());
                        continue;
                    };
                    let handler = self.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        let outcome = timeout(handler.rpc_timeout, async {
                            let response = match read_store_frame::<StoreLookupRequest>(
                                &mut recv,
                                MAX_STORE_LOOKUP_FRAME_BYTES,
                            )
                            .await
                            {
                                Ok(req) => handler.handle_request(req),
                                Err(err) => StoreLookupResponse::Denied {
                                    reason: err.to_string(),
                                },
                            };
                            write_store_frame(
                                &mut send,
                                &response,
                                MAX_STORE_LOOKUP_FRAME_BYTES,
                            )
                            .await?;
                            send.finish().map_err(|err| StoreMeshError::Transport {
                                detail: err.to_string(),
                            })?;
                            let _ = send.stopped().await;
                            Ok::<(), StoreMeshError>(())
                        })
                        .await;
                        if !matches!(outcome, Ok(Ok(()))) {
                            let _ = send.reset(0u32.into());
                            let _ = recv.stop(0u32.into());
                        }
                    });
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        Ok(())
    }
}

/// Live fleet store & generation mesh node backed by `iroh::Endpoint` + `iroh-blobs`
/// (`MemStore`) + allowlist-gated `iroh-gossip` (`iroh-smol-kv`) + `iroh::protocol::Router`.
pub struct StoreMeshNode {
    endpoint: Endpoint,
    router: Router,
    store: MemStore,
    kv: KvClient,
    write_scope: WriteScope,
    policy: Arc<StoreMeshPeerPolicy>,
    catalog: Arc<RwLock<LocalStoreCatalog>>,
    peer_index: Arc<RwLock<BoundedStorePeerIndex>>,
    address_lookup: MemoryLookup,
    config: StoreMeshConfig,
}

impl fmt::Debug for StoreMeshNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreMeshNode")
            .field("endpoint_id", &self.endpoint.id().to_string())
            .field("allowed_peers", &self.policy.allowed_peers().len())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl StoreMeshNode {
    /// Bind a new [`StoreMeshNode`] with a fresh Ed25519 keypair.
    pub async fn bind(
        config: StoreMeshConfig,
        policy: StoreMeshPeerPolicy,
    ) -> Result<Self, StoreMeshError> {
        let secret_key = SecretKey::generate();
        Self::bind_with_secret_key(secret_key, config, policy).await
    }

    /// Bind a new [`StoreMeshNode`] using an explicit Ed25519 [`SecretKey`].
    pub async fn bind_with_secret_key(
        secret_key: SecretKey,
        config: StoreMeshConfig,
        policy: StoreMeshPeerPolicy,
    ) -> Result<Self, StoreMeshError> {
        config.validate()?;

        let address_lookup = MemoryLookup::new();
        let mut builder = if config.relay_enabled {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
        };
        builder = builder
            .secret_key(secret_key.clone())
            .address_lookup(address_lookup.clone())
            .transport_config(high_throughput_transport_config());

        if config.bind_loopback_only {
            let loopback_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
            builder = builder
                .bind_addr(loopback_v4)
                .map_err(|err| StoreMeshError::Transport {
                    detail: format!("bind_addr failed: {err}"),
                })?;
        }

        let endpoint = builder
            .bind()
            .await
            .map_err(|err| StoreMeshError::Transport {
                detail: format!("endpoint bind failed: {err}"),
            })?;

        wait_for_endpoint_addrs(&endpoint).await?;

        let store = MemStore::new();
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let policy = Arc::new(policy);
        let catalog = Arc::new(RwLock::new(LocalStoreCatalog::new(
            config.max_local_published_artifacts,
            config.max_local_published_bytes,
        )));
        let peer_index = Arc::new(RwLock::new(BoundedStorePeerIndex::new()));

        let blobs_handler = AllowlistedBlobsProtocol {
            store: store.clone().into(),
            policy: Arc::clone(&policy),
            concurrency: Arc::new(Semaphore::new(config.max_concurrent_blob_connections)),
            transfer_timeout: config.rpc_timeout,
        };
        let lookup_handler = StoreLookupProtocolHandler {
            policy: Arc::clone(&policy),
            catalog: Arc::clone(&catalog),
            concurrency: Arc::new(Semaphore::new(config.max_concurrent_lookup_streams)),
            rpc_timeout: config.rpc_timeout,
        };
        let gossip_handler = AllowlistedGossipProtocol {
            gossip: gossip.clone(),
            policy: Arc::clone(&policy),
        };

        let router = Router::builder(endpoint.clone())
            .accept(STORE_BLOBS_ALPN, blobs_handler)
            .accept(STORE_LOOKUP_ALPN, lookup_handler)
            .accept(iroh_gossip::ALPN, gossip_handler)
            .spawn();

        let topic = timeout(
            config.rpc_timeout,
            gossip.subscribe(config.gossip_topic_id, Vec::new()),
        )
        .await
        .map_err(|_| StoreMeshError::Deadline)?
        .map_err(|err| StoreMeshError::Transport {
            detail: format!("gossip subscribe failed: {err}"),
        })?;
        let kv_config = KvConfig {
            anti_entropy_interval: Duration::from_secs(5),
            fast_anti_entropy_interval: Duration::from_millis(250),
            expiry: Some(ExpiryConfig {
                horizon: config.gossip_expiry_horizon,
                check_interval: config.gossip_expiry_check_interval,
            }),
        };
        let kv = KvClient::local(topic, kv_config);
        let write_scope = kv.write(secret_key);

        Ok(Self {
            endpoint,
            router,
            store,
            kv,
            write_scope,
            policy,
            catalog,
            peer_index,
            address_lookup,
            config,
        })
    }

    /// Return this node's Ed25519 [`EndpointId`].
    #[must_use]
    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Return this node's current [`EndpointAddr`].
    #[must_use]
    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Return the underlying [`Endpoint`].
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Return this node's active peer allowlist policy.
    #[must_use]
    pub fn policy(&self) -> &StoreMeshPeerPolicy {
        &self.policy
    }

    /// Register an allowlisted peer's [`EndpointAddr`] into local address lookup.
    pub fn register_peer_addr(&self, addr: &EndpointAddr) -> Result<(), StoreMeshError> {
        self.policy.check_allowed(&addr.id)?;
        self.address_lookup.add_endpoint_info(addr.clone());
        Ok(())
    }

    /// Join allowlisted bootstrap peers on the `iroh-gossip` store-have topic so
    /// Ed25519-signed [`StoreHaveAnnouncement`] records replicate automatically.
    pub async fn join_gossip(
        &self,
        bootstrap_peers: &[EndpointAddr],
    ) -> Result<(), StoreMeshError> {
        let mut bootstrap_ids = Vec::with_capacity(bootstrap_peers.len());
        for addr in bootstrap_peers {
            self.register_peer_addr(addr)?;
            bootstrap_ids.push(addr.id);
        }
        if !bootstrap_ids.is_empty() {
            timeout(self.config.rpc_timeout, self.kv.join_peers(bootstrap_ids))
                .await
                .map_err(|_| StoreMeshError::Deadline)?
                .map_err(|err| StoreMeshError::Transport {
                    detail: format!("gossip join_peers failed: {err}"),
                })?;
        }
        Ok(())
    }

    /// Sign and broadcast a validated [`StoreHaveAnnouncement`] over `iroh-gossip`
    /// (`iroh-smol-kv`) and record it in the local peer index when allowlisted.
    ///
    /// Fails closed if `announcement.peer_id` does not match this node's [`EndpointId`].
    pub async fn broadcast_have(
        &self,
        announcement: &StoreHaveAnnouncement,
    ) -> Result<(), StoreMeshError> {
        let local_id = self.endpoint.id().to_string();
        if announcement.peer_id != local_id {
            return Err(StoreMeshError::PeerIdentityMismatch {
                expected: local_id,
                actual: announcement.peer_id.clone(),
            });
        }
        let payload = announcement.encode_gossip_bytes()?;
        if let Ok(mut idx) = self.peer_index.write() {
            let _ = idx.record_announcement(&self.policy, announcement);
        }
        let path_hash = blake3_hash_hex(announcement.store_path.as_bytes());
        let kv_key = format!("have/{}/{path_hash}", announcement.blake3_hex);
        timeout(
            self.config.rpc_timeout,
            self.write_scope.put(kv_key, payload),
        )
        .await
        .map_err(|_| StoreMeshError::Deadline)?
        .map_err(|err| StoreMeshError::Transport {
            detail: format!("gossip kv put failed: {err}"),
        })?;
        Ok(())
    }

    /// Pull all Ed25519-signed `iroh-gossip` announcements into [`BoundedStorePeerIndex`],
    /// rejecting any unallowlisted, malformed, or peer-id-mismatched entry fail-closed.
    pub async fn sync_gossip_index(&self) -> Result<BoundedStorePeerIndex, StoreMeshError> {
        let raw_entries: Vec<_> = timeout(self.config.rpc_timeout, self.kv.iter().collect())
            .await
            .map_err(|_| StoreMeshError::Deadline)?
            .map_err(|err| StoreMeshError::Transport {
                detail: format!("gossip kv iter failed: {err}"),
            })?;
        let mut guard = self
            .peer_index
            .write()
            .map_err(|_| StoreMeshError::ProtocolError {
                detail: "peer_index lock poisoned".to_owned(),
            })?;
        for (signed_peer_id, _key_bytes, val_bytes) in raw_entries {
            if !self.policy.is_allowed(&signed_peer_id) {
                continue;
            }
            let Ok(announcement) = StoreHaveAnnouncement::decode_gossip_bytes(&val_bytes) else {
                continue;
            };
            let Ok(announced_peer_id) = parse_canonical_endpoint_id(&announcement.peer_id) else {
                continue;
            };
            if announced_peer_id != signed_peer_id {
                continue;
            }
            let _ = guard.record_announcement(&self.policy, &announcement);
        }
        Ok(guard.clone())
    }

    /// Snapshot the current [`BoundedStorePeerIndex`].
    pub fn peer_index_snapshot(&self) -> Result<BoundedStorePeerIndex, StoreMeshError> {
        self.peer_index
            .read()
            .map(|guard| guard.clone())
            .map_err(|_| StoreMeshError::ProtocolError {
                detail: "peer_index lock poisoned".to_owned(),
            })
    }

    /// Publish bytes for a validated Nix store path into the local Bao-verified `iroh-blobs`
    /// store and lookup catalog using the configured [`StoreMeshClock`].
    pub async fn publish_bytes(
        &self,
        kind: StoreArtifactKind,
        store_path: impl Into<String>,
        bytes: Vec<u8>,
    ) -> Result<StoreBlobTicket, StoreMeshError> {
        self.publish_bytes_at(kind, store_path, bytes, self.config.clock.now_ms())
            .await
    }

    /// Publish bytes for a validated Nix store path with an explicit `announced_ms` timestamp.
    pub async fn publish_bytes_at(
        &self,
        kind: StoreArtifactKind,
        store_path: impl Into<String>,
        bytes: Vec<u8>,
        announced_ms: u64,
    ) -> Result<StoreBlobTicket, StoreMeshError> {
        let store_path = store_path.into();
        validate_nix_store_path(&store_path)?;
        let effective_max = MAX_STORE_BLOB_BYTES.min(self.config.max_local_published_bytes);
        if bytes.len() > effective_max {
            return Err(StoreMeshError::PayloadTooLarge {
                actual: bytes.len() as u64,
                max: effective_max,
            });
        }
        let size_bytes = bytes.len() as u64;
        let expected_hash = Hash::new(&bytes);
        let blake3_hex = expected_hash.to_hex();

        let tag = self
            .store
            .blobs()
            .add_bytes(bytes)
            .temp_tag()
            .await
            .map_err(|err| StoreMeshError::Transport {
                detail: format!("iroh-blobs import failed: {err}"),
            })?;
        if tag.hash() != expected_hash {
            return Err(StoreMeshError::HashMismatch {
                expected: blake3_hex,
                actual: tag.hash().to_hex(),
            });
        }

        let descriptor = StoreArtifactDescriptor {
            artifact_kind: kind,
            store_path: store_path.clone(),
            blake3_hex: blake3_hex.clone(),
            size_bytes,
        };
        {
            let mut guard = self
                .catalog
                .write()
                .map_err(|_| StoreMeshError::ProtocolError {
                    detail: "catalog lock poisoned".to_owned(),
                })?;
            guard.insert_or_replace(descriptor, tag)?;
        }

        let peer_addr = self.endpoint.addr();
        let blob_ticket = BlobTicket::new(peer_addr.clone(), expected_hash, BlobFormat::Raw);
        let ticket = StoreBlobTicket {
            peer_addr,
            artifact_kind: kind,
            store_path,
            blake3_hex,
            size_bytes,
            blob_ticket: blob_ticket.to_string(),
        };

        if let Ok(announcement) = ticket.to_announcement(announced_ms)
            && self.policy.is_allowed(&self.endpoint.id())
        {
            let _ = self.broadcast_have(&announcement).await;
        }

        Ok(ticket)
    }

    /// Query an allowlisted peer over live Iroh QUIC ([`STORE_LOOKUP_ALPN`]) for the
    /// BLAKE3 artifact descriptor corresponding to `store_path`.
    pub async fn lookup_store_path(
        &self,
        peer_addr: &EndpointAddr,
        store_path: &str,
    ) -> Result<Option<StoreArtifactDescriptor>, StoreMeshError> {
        validate_nix_store_path(store_path)?;
        self.policy.check_allowed(&peer_addr.id)?;
        self.address_lookup.add_endpoint_info(peer_addr.clone());

        let conn = timeout(
            self.config.rpc_timeout,
            self.endpoint.connect(peer_addr.clone(), STORE_LOOKUP_ALPN),
        )
        .await
        .map_err(|_| StoreMeshError::Deadline)?
        .map_err(|err| StoreMeshError::Transport {
            detail: err.to_string(),
        })?;

        let remote_id = conn.remote_id();
        self.policy.check_allowed(&remote_id)?;
        if remote_id != peer_addr.id {
            return Err(StoreMeshError::PeerNotAllowlisted {
                peer_id: remote_id.to_string(),
            });
        }

        let response = timeout(self.config.rpc_timeout, async {
            let (mut send, mut recv) =
                conn.open_bi()
                    .await
                    .map_err(|err| StoreMeshError::Transport {
                        detail: err.to_string(),
                    })?;
            let request = StoreLookupRequest::ByStorePath {
                store_path: store_path.to_owned(),
            };
            write_store_frame(&mut send, &request, MAX_STORE_LOOKUP_FRAME_BYTES).await?;
            send.finish().map_err(|err| StoreMeshError::Transport {
                detail: err.to_string(),
            })?;
            read_store_frame::<StoreLookupResponse>(&mut recv, MAX_STORE_LOOKUP_FRAME_BYTES).await
        })
        .await
        .map_err(|_| StoreMeshError::Deadline)??;

        match response {
            StoreLookupResponse::Found { descriptor } => {
                descriptor.validate()?;
                if descriptor.store_path != store_path {
                    return Err(StoreMeshError::ProtocolError {
                        detail: format!(
                            "lookup returned store_path '{}' for requested '{store_path}'",
                            descriptor.store_path
                        ),
                    });
                }
                if let Ok(announcement) = StoreHaveAnnouncement::new(
                    remote_id,
                    descriptor.artifact_kind,
                    descriptor.store_path.clone(),
                    descriptor.blake3_hex.clone(),
                    descriptor.size_bytes,
                    self.config.clock.now_ms(),
                ) && let Ok(mut idx) = self.peer_index.write()
                {
                    let _ = idx.record_announcement(&self.policy, &announcement);
                }
                Ok(Some(descriptor))
            }
            StoreLookupResponse::NotFound => Ok(None),
            StoreLookupResponse::Denied { reason } => Err(StoreMeshError::RemoteDenied { reason }),
            StoreLookupResponse::Artifacts { .. } => Err(StoreMeshError::ProtocolError {
                detail: "unexpected Artifacts response to ByStorePath request".to_owned(),
            }),
        }
    }

    /// Connect to an allowlisted peer over live Iroh QUIC ([`STORE_BLOBS_ALPN`]), stream
    /// the blob through Bao chunk-level verification bounded by `max_bytes`, and verify
    /// exact full-payload BLAKE3 match before returning bytes.
    pub async fn fetch_verified(
        &self,
        peer_addr: &EndpointAddr,
        expected_blake3_hex: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, StoreMeshError> {
        let expected_hash = parse_blob_hash_hex(expected_blake3_hex, "expected_blake3_hex")?;
        if max_bytes == 0 || max_bytes > MAX_STORE_BLOB_BYTES {
            return Err(StoreMeshError::InvalidBounds {
                detail: format!("max_bytes must be in 1..={MAX_STORE_BLOB_BYTES}"),
            });
        }
        self.policy.check_allowed(&peer_addr.id)?;
        self.address_lookup.add_endpoint_info(peer_addr.clone());

        let conn = timeout(
            self.config.rpc_timeout,
            self.endpoint.connect(peer_addr.clone(), STORE_BLOBS_ALPN),
        )
        .await
        .map_err(|_| StoreMeshError::Deadline)?
        .map_err(|err| StoreMeshError::Transport {
            detail: err.to_string(),
        })?;

        let remote_id = conn.remote_id();
        self.policy.check_allowed(&remote_id)?;
        if remote_id != peer_addr.id {
            return Err(StoreMeshError::PeerNotAllowlisted {
                peer_id: remote_id.to_string(),
            });
        }

        let bytes = timeout(
            self.config.rpc_timeout,
            fetch_bao_verified_blob(conn, expected_hash, max_bytes),
        )
        .await
        .map_err(|_| StoreMeshError::Deadline)??;

        let actual_hex = blake3_hash_hex(&bytes);
        if actual_hex != expected_blake3_hex {
            return Err(StoreMeshError::HashMismatch {
                expected: expected_blake3_hex.to_owned(),
                actual: actual_hex,
            });
        }
        Ok(bytes)
    }

    /// Discover an artifact by `store_path` from an allowlisted peer and fetch its
    /// Bao+BLAKE3-verified bytes in one fail-closed flow.
    pub async fn fetch_store_path_verified(
        &self,
        peer_addr: &EndpointAddr,
        store_path: &str,
        max_bytes: usize,
    ) -> Result<(StoreArtifactDescriptor, Vec<u8>), StoreMeshError> {
        if max_bytes == 0 || max_bytes > MAX_STORE_BLOB_BYTES {
            return Err(StoreMeshError::InvalidBounds {
                detail: format!("max_bytes must be in 1..={MAX_STORE_BLOB_BYTES}"),
            });
        }
        let Some(descriptor) = self.lookup_store_path(peer_addr, store_path).await? else {
            return Err(StoreMeshError::NotFound {
                subject: store_path.to_owned(),
            });
        };
        if descriptor.size_bytes > max_bytes as u64 {
            return Err(StoreMeshError::PayloadTooLarge {
                actual: descriptor.size_bytes,
                max: max_bytes,
            });
        }
        let bytes = self
            .fetch_verified(peer_addr, &descriptor.blake3_hex, max_bytes)
            .await?;
        if bytes.len() as u64 != descriptor.size_bytes {
            return Err(StoreMeshError::ProtocolError {
                detail: format!(
                    "fetched blob size {} does not match announced descriptor size {}",
                    bytes.len(),
                    descriptor.size_bytes
                ),
            });
        }
        Ok((descriptor, bytes))
    }

    /// Gracefully shut down the gossip KV actor, the Iroh router, and the local blob store.
    pub async fn shutdown(self) -> Result<(), StoreMeshError> {
        let _ = self.kv.shutdown().await;
        let _ = self.store.shutdown().await;
        self.router
            .shutdown()
            .await
            .map_err(|err| StoreMeshError::Transport {
                detail: err.to_string(),
            })
    }
}

pub(crate) async fn fetch_bao_verified_blob(
    conn: Connection,
    expected_hash: Hash,
    max_bytes: usize,
) -> Result<Vec<u8>, StoreMeshError> {
    let request = GetRequest::blob(expected_hash);
    let initial = fsm::start(conn, request, Default::default());
    let connected = initial
        .next()
        .await
        .map_err(|err| StoreMeshError::Transport {
            detail: err.to_string(),
        })?;
    let fsm::ConnectedNext::StartRoot(start) =
        connected
            .next()
            .await
            .map_err(|err| StoreMeshError::BaoVerificationFailed {
                detail: err.to_string(),
            })?
    else {
        return Err(StoreMeshError::ProtocolError {
            detail: "expected StartRoot state in iroh-blobs FSM".to_owned(),
        });
    };

    let header = start.next();
    let (mut curr, announced_size) =
        header
            .next()
            .await
            .map_err(|err| StoreMeshError::BaoVerificationFailed {
                detail: err.to_string(),
            })?;

    if announced_size > max_bytes as u64 {
        return Err(StoreMeshError::PayloadTooLarge {
            actual: announced_size,
            max: max_bytes,
        });
    }

    // Never allocate eagerly from an unverified wire size header; cap initial capacity at 64 KiB.
    let initial_cap = usize::try_from(announced_size)
        .unwrap_or(0)
        .min(max_bytes)
        .min(INITIAL_STREAM_BUF_CAPACITY);
    let mut output = Vec::with_capacity(initial_cap);
    let end = loop {
        match curr.next().await {
            fsm::BlobContentNext::More((next, item_res)) => {
                let item = item_res.map_err(|err| StoreMeshError::BaoVerificationFailed {
                    detail: err.to_string(),
                })?;
                if let BaoContentItem::Leaf(leaf) = item {
                    let expected_offset = u64::try_from(output.len()).map_err(|_| {
                        StoreMeshError::PayloadTooLarge {
                            actual: u64::MAX,
                            max: max_bytes,
                        }
                    })?;
                    if leaf.offset != expected_offset {
                        return Err(StoreMeshError::BaoVerificationFailed {
                            detail: format!(
                                "non-contiguous Bao leaf offset {}: expected {expected_offset}",
                                leaf.offset
                            ),
                        });
                    }
                    let next_len = output.len().checked_add(leaf.data.len()).ok_or(
                        StoreMeshError::PayloadTooLarge {
                            actual: u64::MAX,
                            max: max_bytes,
                        },
                    )?;
                    if next_len > max_bytes {
                        return Err(StoreMeshError::PayloadTooLarge {
                            actual: next_len as u64,
                            max: max_bytes,
                        });
                    }
                    output.extend_from_slice(&leaf.data);
                }
                curr = next;
            }
            fsm::BlobContentNext::Done(end) => break end,
        }
    };

    let fsm::EndBlobNext::Closing(closing) = end.next() else {
        return Err(StoreMeshError::ProtocolError {
            detail: "expected Closing state after single blob transfer".to_owned(),
        });
    };
    let _stats = closing
        .next()
        .await
        .map_err(|err| StoreMeshError::BaoVerificationFailed {
            detail: err.to_string(),
        })?;

    Ok(output)
}

/// Tuned QUIC transport windows for high-throughput LAN, Tailscale, and loopback transfers.
pub(crate) fn high_throughput_transport_config() -> QuicTransportConfig {
    const STREAM_RECEIVE_WINDOW_BYTES: u32 = 32 * 1024 * 1024;
    const CONNECTION_RECEIVE_WINDOW_BYTES: u32 = 64 * 1024 * 1024;
    const SEND_WINDOW_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_CONCURRENT_STREAMS: u32 = 256;

    QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW_BYTES))
        .receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW_BYTES))
        .send_window(SEND_WINDOW_BYTES)
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_STREAMS))
        .max_concurrent_uni_streams(VarInt::from_u32(MAX_CONCURRENT_STREAMS))
        .build()
}

pub(crate) async fn wait_for_endpoint_addrs(endpoint: &Endpoint) -> Result<(), StoreMeshError> {
    let mut addr_watcher = endpoint.watch_addr();
    timeout(ENDPOINT_ADDR_INIT_TIMEOUT, async {
        loop {
            if !addr_watcher.get().addrs.is_empty() {
                return Ok::<(), StoreMeshError>(());
            }
            if addr_watcher.updated().await.is_err() {
                return Err(StoreMeshError::Transport {
                    detail: "endpoint address watcher closed before initialization".to_owned(),
                });
            }
        }
    })
    .await
    .map_err(|_| StoreMeshError::Deadline)?
}

async fn write_store_frame<T: Serialize>(
    send: &mut SendStream,
    message: &T,
    max_frame_bytes: usize,
) -> Result<(), StoreMeshError> {
    let payload = serde_json::to_vec(message).map_err(|err| StoreMeshError::Json {
        detail: err.to_string(),
    })?;
    if payload.len() > max_frame_bytes {
        return Err(StoreMeshError::FrameTooLarge {
            len: payload.len(),
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| StoreMeshError::FrameTooLarge {
        len: payload.len(),
        max: max_frame_bytes,
    })?;
    send.write_all(&len_u32.to_be_bytes())
        .await
        .map_err(|err| StoreMeshError::Transport {
            detail: err.to_string(),
        })?;
    send.write_all(&payload)
        .await
        .map_err(|err| StoreMeshError::Transport {
            detail: err.to_string(),
        })?;
    Ok(())
}

async fn read_store_frame<T: DeserializeOwned>(
    recv: &mut RecvStream,
    max_frame_bytes: usize,
) -> Result<T, StoreMeshError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    recv.read_exact(&mut header)
        .await
        .map_err(|err| StoreMeshError::Transport {
            detail: err.to_string(),
        })?;
    let payload_len =
        usize::try_from(u32::from_be_bytes(header)).map_err(|_| StoreMeshError::FrameTooLarge {
            len: usize::MAX,
            max: max_frame_bytes,
        })?;
    if payload_len == 0 || payload_len > max_frame_bytes {
        return Err(StoreMeshError::FrameTooLarge {
            len: payload_len,
            max: max_frame_bytes,
        });
    }
    let body = read_exact_incremental(recv, payload_len).await?;
    serde_json::from_slice(&body).map_err(|err| StoreMeshError::Json {
        detail: err.to_string(),
    })
}

async fn read_exact_incremental(
    recv: &mut RecvStream,
    expected_len: usize,
) -> Result<Vec<u8>, StoreMeshError> {
    let mut out = Vec::with_capacity(expected_len.min(INITIAL_STREAM_BUF_CAPACITY));
    let mut chunk = [0u8; 8192];
    while out.len() < expected_len {
        let remaining = expected_len.saturating_sub(out.len());
        let to_read = remaining.min(chunk.len());
        let Some(slice) = chunk.get_mut(..to_read) else {
            return Err(StoreMeshError::ProtocolError {
                detail: "chunk slice calculation failed".to_owned(),
            });
        };
        let Some(n) = recv
            .read(slice)
            .await
            .map_err(|err| StoreMeshError::Transport {
                detail: err.to_string(),
            })?
        else {
            return Err(StoreMeshError::Transport {
                detail: format!(
                    "unexpected EOF after {} of {expected_len} frame bytes",
                    out.len()
                ),
            });
        };
        if n == 0 {
            return Err(StoreMeshError::Transport {
                detail: "zero-byte read before frame completion".to_owned(),
            });
        }
        let Some(filled) = slice.get(..n) else {
            return Err(StoreMeshError::ProtocolError {
                detail: "read length exceeded chunk buffer".to_owned(),
            });
        };
        out.extend_from_slice(filled);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_store_path(tag: &str) -> String {
        format!("/nix/store/0123456789abcdef0123456789abcdef-{tag}")
    }

    #[test]
    fn parses_real_onix_iroh_fleet_v1_schema_and_selectors_fail_closed()
    -> Result<(), StoreMeshError> {
        let kiln_a = SecretKey::generate().public();
        let mantle_a = SecretKey::generate().public();
        let kiln_b = SecretKey::generate().public();
        let mantle_b = SecretKey::generate().public();
        let outsider = SecretKey::generate().public();

        // Real `onix.iroh-fleet.v1` JSON structure emitted by `onixos/services/iroh-fleet.ncl`.
        let real_fleet_json = serde_json::json!({
            "schema": "onix.iroh-fleet.v1",
            "transport_underlay": "direct-lan-iroh",
            "tailscale_required": false,
            "host": "aspen2",
            "lan_subnet": "192.168.1.0/24",
            "capabilities": {
                "verify_kvm": true,
                "store_blobs_port": 7781,
                "vault_alpn": "/onix/vault/1"
            },
            "alpns": [
                {
                    "alpn": "/onix/store-blobs/1",
                    "udp_port": 7782,
                    "service": "mantle-cas-http",
                    "description": "Mantle direct-LAN Iroh QUIC store blob and NAR chunk transfer"
                },
                {
                    "alpn": "/onix/eval-cache/1",
                    "udp_port": 9427,
                    "service": "onix-eval-cache",
                    "description": "Distributed OnixOS Nickel/eval cache exchange over Iroh QUIC"
                }
            ],
            "peers": [
                {
                    "host": "britton-desktop",
                    "lan_ipv4": "192.168.1.252",
                    "endpoint_id": kiln_a.to_string(),
                    "kiln_endpoint_id": kiln_a.to_string(),
                    "mantle_endpoint_id": mantle_a.to_string(),
                    "role": "coordinator+builder",
                    "raft_voter": true,
                    "verify_kvm": true,
                    "store_blobs_port": 7781,
                    "vault_alpn": "/onix/vault/1",
                    "endpoints": {
                        "kiln_rpc": format!("iroh://{kiln_a}@192.168.1.252:9421"),
                        "kiln_raft": "192.168.1.252:9420",
                        "mantle_cas": format!("iroh://{mantle_a}@192.168.1.252:7781"),
                        "vault": format!("iroh://{kiln_a}@192.168.1.252:8444"),
                        "store_blobs": format!("iroh://{mantle_a}@192.168.1.252:7782"),
                        "fleet_state": format!("iroh://{kiln_a}@192.168.1.252:9425"),
                        "verify": format!("iroh://{kiln_a}@192.168.1.252:9426"),
                        "eval_cache": format!("iroh://{kiln_a}@192.168.1.252:9427")
                    }
                },
                {
                    "host": "aspen3",
                    "lan_ipv4": "192.168.1.132",
                    "endpoint_id": kiln_b.to_string(),
                    "kiln_endpoint_id": kiln_b.to_string(),
                    "mantle_endpoint_id": mantle_b.to_string(),
                    "role": "voter+builder",
                    "raft_voter": true,
                    "verify_kvm": true,
                    "store_blobs_port": 7781,
                    "vault_alpn": "/onix/vault/1",
                    "endpoints": {
                        "store_blobs": format!("iroh://{mantle_b}@192.168.1.132:7782"),
                        "eval_cache": format!("iroh://{kiln_b}@192.168.1.132:9427")
                    }
                }
            ]
        })
        .to_string();

        // Combined selector admits both kiln and mantle IDs and rejects outsider.
        let all_policy = StoreMeshPeerPolicy::from_fleet_json(&real_fleet_json)?;
        assert!(all_policy.is_allowed(&kiln_a));
        assert!(all_policy.is_allowed(&mantle_a));
        assert!(all_policy.is_allowed(&kiln_b));
        assert!(all_policy.is_allowed(&mantle_b));
        assert!(!all_policy.is_allowed(&outsider));
        assert_eq!(all_policy.peer_records().len(), 2);

        // Kiln selector admits only kiln_endpoint_ids.
        let kiln_policy = StoreMeshPeerPolicy::from_fleet_json_for_kiln(&real_fleet_json)?;
        assert!(kiln_policy.is_allowed(&kiln_a));
        assert!(kiln_policy.is_allowed(&kiln_b));
        assert!(!kiln_policy.is_allowed(&mantle_a));
        assert!(!kiln_policy.is_allowed(&mantle_b));

        // Mantle selector admits only mantle_endpoint_ids.
        let mantle_policy = StoreMeshPeerPolicy::from_fleet_json_for_mantle(&real_fleet_json)?;
        assert!(mantle_policy.is_allowed(&mantle_a));
        assert!(mantle_policy.is_allowed(&mantle_b));
        assert!(!mantle_policy.is_allowed(&kiln_a));
        assert!(!mantle_policy.is_allowed(&kiln_b));

        // Malformed mantle_endpoint_id fails closed EVEN when selecting Kiln IDs.
        let bad_mantle_json = serde_json::json!({
            "schema": "onix.iroh-fleet.v1",
            "peers": [
                {
                    "host": "bad-peer",
                    "kiln_endpoint_id": kiln_a.to_string(),
                    "mantle_endpoint_id": "NOT-A-VALID-64-HEX-KEY"
                }
            ]
        })
        .to_string();
        assert!(matches!(
            StoreMeshPeerPolicy::from_fleet_json_for_kiln(&bad_mantle_json),
            Err(StoreMeshError::InvalidEndpointId { .. })
        ));

        // Empty allowlist fails closed.
        let empty_json = r#"{"schema":"onix.iroh-fleet.v1","peers":[],"allowed_peers":[]}"#;
        assert_eq!(
            StoreMeshPeerPolicy::from_fleet_json(empty_json),
            Err(StoreMeshError::EmptyAllowlist)
        );
        Ok(())
    }

    #[test]
    fn store_path_validation_overlap_ranking_and_metadata_conflict_rejection()
    -> Result<(), StoreMeshError> {
        assert!(validate_nix_store_path(&sample_store_path("onix-gen-42")).is_ok());
        assert!(validate_nix_store_path("/etc/passwd").is_err());
        assert!(validate_nix_store_path("/nix/store/short-name").is_err());
        assert!(
            validate_nix_store_path("/nix/store/0123456789abcdef0123456789abcdef-../escape")
                .is_err()
        );
        assert!(
            validate_nix_store_path("/nix/store/0123456789abcdef0123456789abcdef-bad/slash")
                .is_err()
        );

        let peer_a = SecretKey::generate().public();
        let peer_b = SecretKey::generate().public();
        let rogue = SecretKey::generate().public();
        let policy = StoreMeshPeerPolicy::from_endpoint_ids([peer_a, peer_b])?;

        let mut index = BoundedStorePeerIndex::with_limits(2, 2)?;
        let path1 = sample_store_path("pkg-alpha");
        let path2 = sample_store_path("pkg-beta");
        let path3 = sample_store_path("pkg-gamma");
        let hash1 = blake3_hash_hex(b"alpha-nar");
        let hash2 = blake3_hash_hex(b"beta-nar");
        let hash3 = blake3_hash_hex(b"gamma-nar");

        // Unallowlisted peer announcement is rejected fail-closed.
        let rogue_ann = StoreHaveAnnouncement::new(
            rogue,
            StoreArtifactKind::StorePath,
            path1.clone(),
            hash1.clone(),
            9,
            1000,
        )?;
        assert!(matches!(
            index.record_announcement(&policy, &rogue_ann),
            Err(StoreMeshError::PeerNotAllowlisted { .. })
        ));

        // Peer A has path1 + path2; Peer B has only path1.
        index.record_announcement(
            &policy,
            &StoreHaveAnnouncement::new(
                peer_a,
                StoreArtifactKind::StorePath,
                path1.clone(),
                hash1.clone(),
                100,
                1001,
            )?,
        )?;
        // Second peer attempting to overwrite size_bytes or artifact_kind fails closed.
        let conflicting_size = StoreHaveAnnouncement::new(
            peer_b,
            StoreArtifactKind::StorePath,
            path1.clone(),
            hash1.clone(),
            999,
            1002,
        )?;
        assert!(matches!(
            index.record_announcement(&policy, &conflicting_size),
            Err(StoreMeshError::MetadataConflict { .. })
        ));
        let conflicting_kind = StoreHaveAnnouncement::new(
            peer_b,
            StoreArtifactKind::GateReceipt,
            path1.clone(),
            hash1.clone(),
            100,
            1002,
        )?;
        assert!(matches!(
            index.record_announcement(&policy, &conflicting_kind),
            Err(StoreMeshError::MetadataConflict { .. })
        ));

        // Consistent metadata from Peer B is admitted.
        index.record_announcement(
            &policy,
            &StoreHaveAnnouncement::new(
                peer_b,
                StoreArtifactKind::StorePath,
                path1.clone(),
                hash1.clone(),
                100,
                1002,
            )?,
        )?;
        index.record_announcement(
            &policy,
            &StoreHaveAnnouncement::new(
                peer_a,
                StoreArtifactKind::Generation,
                path2.clone(),
                hash2.clone(),
                500,
                1003,
            )?,
        )?;

        let ranked = index.rank_peers_by_overlap(&[
            (path1.clone(), hash1.clone()),
            (path2.clone(), hash2.clone()),
        ]);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked.first().map(|r| r.peer_id), Some(peer_a));
        assert_eq!(ranked.first().map(|r| r.matched_artifacts), Some(2));
        assert_eq!(ranked.get(1).map(|r| r.peer_id), Some(peer_b));
        assert_eq!(ranked.get(1).map(|r| r.matched_artifacts), Some(1));

        // Bounded eviction keeps artifact count <= 2 when inserting path3.
        index.record_announcement(
            &policy,
            &StoreHaveAnnouncement::new(
                peer_b,
                StoreArtifactKind::GateReceipt,
                path3.clone(),
                hash3.clone(),
                42,
                1004,
            )?,
        )?;
        assert_eq!(index.artifact_count(), 2);
        assert!(index.peers_for_artifact(&path3, &hash3).contains(&peer_b));
        Ok(())
    }

    #[tokio::test]
    async fn local_catalog_evicts_lru_and_drops_replaced_temp_tags() -> Result<(), StoreMeshError> {
        let key_a = SecretKey::generate();
        let id_a = key_a.public();
        let policy = StoreMeshPeerPolicy::from_endpoint_ids([id_a])?;
        let mut cfg = StoreMeshConfig::loopback();
        cfg.max_local_published_artifacts = 2;
        cfg.max_local_published_bytes = 64;

        let node = StoreMeshNode::bind_with_secret_key(key_a, cfg, policy).await?;
        let p1 = sample_store_path("republish-target");
        let p2 = sample_store_path("second-entry");
        let p3 = sample_store_path("evictor-entry");

        // Single blob exceeding local byte budget fails closed before MemStore import.
        let too_big = node
            .publish_bytes(StoreArtifactKind::StorePath, p1.clone(), vec![0xaa; 65])
            .await;
        assert!(matches!(
            too_big,
            Err(StoreMeshError::PayloadTooLarge { .. })
        ));

        // Publish p1 (v1), then republish p1 (v2): old v1 hash must be removed from pinned_tags & by_blake3.
        let t1_v1 = node
            .publish_bytes(StoreArtifactKind::StorePath, p1.clone(), vec![1u8; 32])
            .await?;
        let t1_v2 = node
            .publish_bytes(StoreArtifactKind::StorePath, p1.clone(), vec![2u8; 32])
            .await?;
        assert_ne!(t1_v1.blake3_hex, t1_v2.blake3_hex);
        {
            let guard = node
                .catalog
                .read()
                .map_err(|_| StoreMeshError::ProtocolError {
                    detail: "lock poisoned".to_owned(),
                })?;
            assert!(!guard.pinned_tags.contains_key(&t1_v1.blake3_hex));
            assert!(!guard.by_blake3.contains_key(&t1_v1.blake3_hex));
            assert!(guard.pinned_tags.contains_key(&t1_v2.blake3_hex));
            assert_eq!(guard.total_bytes, 32);
        }

        // Publish p2 (32 bytes -> total 64), then p3 (40 bytes -> must evict oldest entries so total <= 64).
        let _t2 = node
            .publish_bytes(StoreArtifactKind::StorePath, p2, vec![3u8; 32])
            .await?;
        let t3 = node
            .publish_bytes(StoreArtifactKind::StorePath, p3, vec![4u8; 40])
            .await?;
        {
            let guard = node
                .catalog
                .read()
                .map_err(|_| StoreMeshError::ProtocolError {
                    detail: "lock poisoned".to_owned(),
                })?;
            assert!(guard.total_bytes <= 64);
            assert!(guard.by_store_path.len() <= 2);
            assert!(guard.pinned_tags.contains_key(&t3.blake3_hex));
            assert!(!guard.pinned_tags.contains_key(&t1_v2.blake3_hex));
        }

        // Broadcasting an announcement claiming another peer's ID fails closed.
        let other_peer = SecretKey::generate().public();
        let spoofed = StoreHaveAnnouncement::new(
            other_peer,
            StoreArtifactKind::StorePath,
            p1,
            t3.blake3_hex,
            40,
            999,
        )?;
        assert!(matches!(
            node.broadcast_have(&spoofed).await,
            Err(StoreMeshError::PeerIdentityMismatch { .. })
        ));

        node.shutdown().await?;
        Ok(())
    }

    #[derive(Clone, Debug)]
    struct CorruptBaoServer;

    impl ProtocolHandler for CorruptBaoServer {
        async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
            if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let mut discard = [0u8; 256];
                let _ = recv.read(&mut discard).await;
                let _ = send.write_all(&32u64.to_le_bytes()).await;
                let _ = send.write_all(&[0xde; 32]).await;
                let _ = send.finish();
                let _ = send.stopped().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn loopback_store_mesh_bao_fetch_gossip_slowloris_and_fail_closed_gates()
    -> Result<(), StoreMeshError> {
        let key_a = SecretKey::generate();
        let key_b = SecretKey::generate();
        let key_c = SecretKey::generate();
        let id_a = key_a.public();
        let id_b = key_b.public();
        let id_c = key_c.public();

        let fleet_policy = StoreMeshPeerPolicy::from_endpoint_ids([id_a, id_b])?;
        let peer_c_policy = StoreMeshPeerPolicy::from_endpoint_ids([id_a, id_b, id_c])?;

        let mut cfg_a = StoreMeshConfig::loopback();
        cfg_a.rpc_timeout = Duration::from_secs(2);
        cfg_a.max_concurrent_lookup_streams = 1;

        let node_a =
            StoreMeshNode::bind_with_secret_key(key_a, cfg_a, fleet_policy.clone()).await?;
        let node_b = StoreMeshNode::bind_with_secret_key(
            key_b,
            StoreMeshConfig::loopback(),
            fleet_policy.clone(),
        )
        .await?;
        let node_c =
            StoreMeshNode::bind_with_secret_key(key_c, StoreMeshConfig::loopback(), peer_c_policy)
                .await?;

        // Publish a multi-chunk store artifact (> 16 KiB) plus two distinct store paths
        // sharing identical content (proving KV keys do not collide on identical blake3).
        let nar_path = sample_store_path("onixos-system-closure");
        let mut nar_payload = Vec::with_capacity(48 * 1024);
        for idx in 0u32..(48 * 1024) {
            nar_payload.push((idx.wrapping_mul(31) & 0xff) as u8);
        }
        let nar_ticket = node_a
            .publish_bytes(
                StoreArtifactKind::Generation,
                nar_path.clone(),
                nar_payload.clone(),
            )
            .await?;

        let receipt_path_1 = sample_store_path("gate-receipt-v1");
        let receipt_path_2 = sample_store_path("gate-receipt-v1-alias");
        let receipt_payload = br#"{"schema":"onix.gate-receipt.v1","verdict":"pass"}"#.to_vec();
        let receipt_ticket = node_a
            .publish_bytes(
                StoreArtifactKind::GateReceipt,
                receipt_path_1.clone(),
                receipt_payload.clone(),
            )
            .await?;
        let receipt_ticket_2 = node_a
            .publish_bytes(
                StoreArtifactKind::GateReceipt,
                receipt_path_2.clone(),
                receipt_payload.clone(),
            )
            .await?;
        assert_eq!(receipt_ticket.blake3_hex, receipt_ticket_2.blake3_hex);

        // Join live iroh-gossip between Peer A and Peer B and verify BOTH store paths
        // with identical content hash replicate cleanly without overwriting each other!
        node_b.join_gossip(&[node_a.endpoint_addr()]).await?;
        let mut gossip_discovered_both = false;
        for _ in 0..40 {
            let synced = node_b.sync_gossip_index().await?;
            let has_1 = synced
                .peers_for_artifact(&receipt_path_1, &receipt_ticket.blake3_hex)
                .contains(&id_a);
            let has_2 = synced
                .peers_for_artifact(&receipt_path_2, &receipt_ticket_2.blake3_hex)
                .contains(&id_a);
            if has_1 && has_2 {
                gossip_discovered_both = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(gossip_discovered_both);

        // Peer B discovers generation via live QUIC lookup & fetches via Bao-verified iroh-blobs.
        let (fetched_desc, fetched_nar) = node_b
            .fetch_store_path_verified(&node_a.endpoint_addr(), &nar_path, 128 * 1024)
            .await?;
        assert_eq!(fetched_desc.artifact_kind, StoreArtifactKind::Generation);
        assert_eq!(fetched_desc.blake3_hex, nar_ticket.blake3_hex);
        assert_eq!(fetched_nar, nar_payload);

        // Invalid max_bytes = 0 fails closed BEFORE lookup.
        let invalid_bound = node_b
            .fetch_store_path_verified(&node_a.endpoint_addr(), &nar_path, 0)
            .await;
        assert!(matches!(
            invalid_bound,
            Err(StoreMeshError::InvalidBounds { .. })
        ));

        let fetched_receipt = node_b
            .fetch_verified(
                &node_a.endpoint_addr(),
                &receipt_ticket.blake3_hex,
                64 * 1024,
            )
            .await?;
        assert_eq!(fetched_receipt, receipt_payload);

        // Slowloris regression test: Peer B opens a lookup stream with max_concurrent_lookup_streams = 1,
        // sends a valid request, and stalls without reading the response. Peer A must time out
        // `send.stopped().await` within `rpc_timeout` (2s) and release the semaphore permit so a
        // subsequent lookup succeeds!
        let slow_conn = node_b
            .endpoint()
            .connect(node_a.endpoint_addr(), STORE_LOOKUP_ALPN)
            .await
            .map_err(|err| StoreMeshError::Transport {
                detail: err.to_string(),
            })?;
        let (mut slow_send, _slow_recv_held_unpolled) =
            slow_conn
                .open_bi()
                .await
                .map_err(|err| StoreMeshError::Transport {
                    detail: err.to_string(),
                })?;
        write_store_frame(
            &mut slow_send,
            &StoreLookupRequest::ByStorePath {
                store_path: nar_path.clone(),
            },
            MAX_STORE_LOOKUP_FRAME_BYTES,
        )
        .await?;
        slow_send
            .finish()
            .map_err(|err| StoreMeshError::Transport {
                detail: err.to_string(),
            })?;
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let recovered = node_b
            .lookup_store_path(&node_a.endpoint_addr(), &nar_path)
            .await?;
        assert!(recovered.is_some());

        // Oversized fetch bound fails closed BEFORE buffering full blob.
        let oversized = node_b
            .fetch_verified(&node_a.endpoint_addr(), &nar_ticket.blake3_hex, 1024)
            .await;
        assert!(matches!(
            oversized,
            Err(StoreMeshError::PayloadTooLarge { .. })
        ));

        // Wrong / nonexistent hash request fails closed.
        let wrong_hash = blake3_hash_hex(b"definitely-not-published");
        let wrong_res = node_b
            .fetch_verified(&node_a.endpoint_addr(), &wrong_hash, 64 * 1024)
            .await;
        assert!(wrong_res.is_err());

        // Unallowlisted Peer C is rejected fail-closed by Peer A on BOTH blob & lookup ALPNs.
        let c_blob_res = node_c
            .fetch_verified(
                &node_a.endpoint_addr(),
                &receipt_ticket.blake3_hex,
                64 * 1024,
            )
            .await;
        assert!(c_blob_res.is_err());

        let c_lookup_res = node_c
            .lookup_store_path(&node_a.endpoint_addr(), &nar_path)
            .await;
        assert!(c_lookup_res.is_err());

        // Peer B refuses to dial unallowlisted Peer C fail-closed before connecting.
        let b_to_c = node_b
            .fetch_verified(
                &node_c.endpoint_addr(),
                &receipt_ticket.blake3_hex,
                64 * 1024,
            )
            .await;
        assert!(matches!(
            b_to_c,
            Err(StoreMeshError::PeerNotAllowlisted { .. })
        ));

        // Tampered Bao response from a rogue server fails closed on Bao verification.
        let key_rogue = SecretKey::generate();
        let id_rogue = key_rogue.public();
        let rogue_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .secret_key(key_rogue)
            .bind_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .map_err(|err| StoreMeshError::Transport {
                detail: err.to_string(),
            })?
            .bind()
            .await
            .map_err(|err| StoreMeshError::Transport {
                detail: err.to_string(),
            })?;
        wait_for_endpoint_addrs(&rogue_ep).await?;
        let rogue_addr = rogue_ep.addr();
        let rogue_router = Router::builder(rogue_ep)
            .accept(STORE_BLOBS_ALPN, CorruptBaoServer)
            .spawn();

        let client_vs_rogue = StoreMeshNode::bind(
            StoreMeshConfig::loopback(),
            StoreMeshPeerPolicy::from_endpoint_ids([id_rogue])?,
        )
        .await?;
        let tampered_res = client_vs_rogue
            .fetch_verified(&rogue_addr, &receipt_ticket.blake3_hex, 64 * 1024)
            .await;
        assert!(matches!(
            tampered_res,
            Err(StoreMeshError::BaoVerificationFailed { .. })
        ));

        let _ = rogue_router.shutdown().await;
        client_vs_rogue.shutdown().await?;
        node_c.shutdown().await?;
        node_b.shutdown().await?;
        node_a.shutdown().await?;
        Ok(())
    }
}
