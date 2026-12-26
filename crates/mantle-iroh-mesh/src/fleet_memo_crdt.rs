//! Fleet-wide zero-cold-eval and public-ABI memoization over Ed25519-signed
//! `iroh-smol-kv` CRDTs (`iroh 1.5.0` + `iroh-gossip`).
//!
//! Provides:
//! - [`VerifiedFleetMemoHit`]: a sealed linear witness (private fields, no `pub fn new`, no
//!   `Clone`, no `Copy`, no `Default`, no `Deserialize`, no `#[cfg(test)]` bypass) mintable
//!   exclusively by [`verify_signed_fleet_memo`] after verifying a canonical domain-separated
//!   Ed25519 signature against an explicit non-empty allowlist of trusted fleet [`VerifyingKey`]s.
//! - [`compute_fleet_memo_key`]: deterministic key derivation `BLAKE3("mantle.fleet-memo.v1" ||
//!   0x00 || kind || 0x00 || input_root || 0x00 || abi_digest)`.
//! - [`FleetMemoCrdtNode`]: allowlist-gated `iroh 1.5.0` + `iroh-gossip` + `iroh-smol-kv` CRDT node
//!   that publishes [`SignedFleetMemoEnvelope`] entries and serves sub-millisecond local
//!   [`FleetMemoCrdtNode::lookup_verified`] reads after gossip replication.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::RelayMode;
use iroh::SecretKey;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh_gossip::Gossip;
use iroh_gossip::TopicId;
use iroh_smol_kv::Client as KvClient;
use iroh_smol_kv::Config as KvConfig;
use iroh_smol_kv::ExpiryConfig;
use iroh_smol_kv::Filter;
use iroh_smol_kv::WriteScope;
use mantle_store_contract::Blake3Hex;
use serde::Deserialize;
use serde::Serialize;
use tokio::time::timeout;

use crate::fmt_mesh_node_debug;
use crate::register_allowlisted_peer_addr;
use crate::store_mesh::AllowlistedGossipProtocol;
use crate::store_mesh::StoreMeshError;
use crate::store_mesh::StoreMeshPeerPolicy;
use crate::store_mesh::high_throughput_transport_config;
use crate::store_mesh::wait_for_endpoint_addrs;

/// Canonical domain prefix for deterministic fleet-memo CRDT keys.
pub const FLEET_MEMO_KEY_DOMAIN_V1: &[u8] = b"mantle.fleet-memo.v1";

/// Canonical fixed-prefix domain separator for Ed25519 fleet-memo signatures.
pub const FLEET_MEMO_SIGNING_DOMAIN_V1: &[u8] = b"mantle.fleet-memo.sig.v1\0";

/// Domain string hashed to derive the default fleet-memo `iroh-gossip` topic ID.
pub const FLEET_MEMO_GOSSIP_TOPIC_DOMAIN_V1: &[u8] = b"mantle.fleet-memo-crdt.topic.v1";

/// Canonical schema version for [`SignedFleetMemoEnvelope`].
pub const FLEET_MEMO_SCHEMA_VERSION: u16 = 1;

/// Maximum serialized JSON byte size accepted for one [`SignedFleetMemoEnvelope`].
pub const MAX_FLEET_MEMO_ENVELOPE_BYTES: usize = 8 * 1024;

/// Default RPC deadline for fleet-memo CRDT operations.
pub const DEFAULT_FLEET_MEMO_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Default `iroh-smol-kv` expiry horizon for fleet-memo entries (1 hour).
pub const DEFAULT_FLEET_MEMO_EXPIRY_HORIZON: Duration = Duration::from_secs(3600);

/// Default `iroh-smol-kv` expiry sweep interval for fleet-memo entries (60 seconds).
pub const DEFAULT_FLEET_MEMO_EXPIRY_CHECK_INTERVAL: Duration = Duration::from_secs(60);

const ED25519_SIGNATURE_LEN: usize = 64;

/// Maximum pre-verified linear witnesses staged in local memory per [`FleetMemoCrdtNode`].
pub const MAX_STAGED_VERIFIED_MEMOS: usize = 4096;

/// Category of fleet-wide memoized result stored in the signed CRDT.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetMemoKind {
    /// Zero-cold-eval memo mapping normalized eval inputs + ABI to evaluated output root.
    HotEval,
    /// Public-ABI early-cutoff memo proving downstream targets can reuse cached outputs.
    AbiCutoff,
    /// Pure content-addressed artifact memo for deterministic fleet reuse.
    PureArtifact,
}

impl FleetMemoKind {
    /// Canonical lowercase wire label used in deterministic key derivation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HotEval => "hot_eval",
            Self::AbiCutoff => "abi_cutoff",
            Self::PureArtifact => "pure_artifact",
        }
    }

    /// Fixed 1-byte domain tag embedded in canonical Ed25519 signing preimages.
    #[must_use]
    pub const fn domain_tag(self) -> u8 {
        match self {
            Self::HotEval => 1,
            Self::AbiCutoff => 2,
            Self::PureArtifact => 3,
        }
    }
}

impl fmt::Display for FleetMemoKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fail-closed error domain for signed fleet-memo CRDT verification and replication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FleetMemoError {
    EmptyTrustedSigners,
    UnsupportedSchemaVersion { version: u16 },
    MalformedSignerKey,
    WeakSignerKey,
    UntrustedSigner,
    InvalidSignature,
    EnvelopeTooLarge { actual: usize, max: usize },
    MalformedEnvelope { detail: String },
    KeyMismatch { expected: Blake3Hex, actual: Blake3Hex },
    PeerNotAllowlisted { peer_id: EndpointId },
    InvalidConfig { detail: String },
    Deadline,
    Transport { detail: String },
}

impl fmt::Display for FleetMemoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTrustedSigners => write!(f, "trusted fleet signer allowlist must not be empty"),
            Self::UnsupportedSchemaVersion { version } => {
                write!(f, "unsupported fleet-memo envelope schema version {version}")
            }
            Self::MalformedSignerKey => write!(f, "fleet-memo signer Ed25519 public key is malformed"),
            Self::WeakSignerKey => write!(f, "weak Ed25519 signer public key rejected fail-closed"),
            Self::UntrustedSigner => write!(f, "fleet-memo signer key is not in trusted allowlist"),
            Self::InvalidSignature => write!(f, "fleet-memo Ed25519 signature verification failed"),
            Self::EnvelopeTooLarge { actual, max } => {
                write!(f, "fleet-memo envelope size {actual} exceeds bound {max}")
            }
            Self::MalformedEnvelope { detail } => write!(f, "malformed fleet-memo envelope: {detail}"),
            Self::KeyMismatch { expected, actual } => {
                write!(f, "fleet-memo envelope key '{actual}' does not match requested key '{expected}'")
            }
            Self::PeerNotAllowlisted { peer_id } => {
                write!(f, "fleet-memo peer '{peer_id}' is not in gossip allowlist")
            }
            Self::InvalidConfig { detail } => write!(f, "invalid fleet-memo CRDT config: {detail}"),
            Self::Deadline => write!(f, "fleet-memo CRDT operation timed out"),
            Self::Transport { detail } => write!(f, "fleet-memo CRDT transport error: {detail}"),
        }
    }
}

impl std::error::Error for FleetMemoError {}

impl From<StoreMeshError> for FleetMemoError {
    fn from(err: StoreMeshError) -> Self {
        match err {
            StoreMeshError::Deadline => Self::Deadline,
            other => Self::Transport {
                detail: other.to_string(),
            },
        }
    }
}

/// Deterministically derive the CRDT lookup key for a fleet memo entry:
/// `BLAKE3("mantle.fleet-memo.v1" || 0x00 || kind || 0x00 || input_root || 0x00 || abi_digest)`.
#[must_use]
pub fn compute_fleet_memo_key(memo_kind: FleetMemoKind, input_root: &Blake3Hex, abi_digest: &Blake3Hex) -> Blake3Hex {
    let mut hasher = blake3::Hasher::new();
    hasher.update(FLEET_MEMO_KEY_DOMAIN_V1);
    hasher.update(b"\0");
    hasher.update(memo_kind.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(input_root.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(abi_digest.as_str().as_bytes());
    Blake3Hex::from_bytes(hasher.finalize().as_bytes())
}

/// Wire-serializable, Ed25519-signed fleet-memo envelope replicated through `iroh-smol-kv`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedFleetMemoEnvelope {
    pub schema_version: u16,
    pub memo_kind: FleetMemoKind,
    pub input_root: Blake3Hex,
    pub abi_digest: Blake3Hex,
    pub output_root: Blake3Hex,
    pub published_epoch_secs: u64,
    pub signer_key_bytes: [u8; 32],
    pub signature_bytes: Vec<u8>,
}

impl SignedFleetMemoEnvelope {
    /// Deterministically derive the CRDT key for this envelope.
    #[must_use]
    pub fn memo_key(&self) -> Blake3Hex {
        compute_fleet_memo_key(self.memo_kind, &self.input_root, &self.abi_digest)
    }

    /// Construct the fixed-layout, domain-separated Ed25519 signing preimage.
    #[must_use]
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        build_signing_preimage(
            self.schema_version,
            self.memo_kind,
            &self.input_root,
            &self.abi_digest,
            &self.output_root,
            self.published_epoch_secs,
            &self.signer_key_bytes,
        )
    }

    /// Encode this envelope into bounded canonical JSON wire bytes.
    pub fn encode_wire_bytes(&self, max_bytes: usize) -> Result<Vec<u8>, FleetMemoError> {
        let bytes = serde_json::to_vec(self).map_err(|err| FleetMemoError::MalformedEnvelope {
            detail: err.to_string(),
        })?;
        if bytes.len() > max_bytes {
            return Err(FleetMemoError::EnvelopeTooLarge {
                actual: bytes.len(),
                max: max_bytes,
            });
        }
        Ok(bytes)
    }

    /// Decode bounded JSON wire bytes into an unverified [`SignedFleetMemoEnvelope`].
    pub fn decode_wire_bytes(bytes: &[u8], max_bytes: usize) -> Result<Self, FleetMemoError> {
        if bytes.len() > max_bytes {
            return Err(FleetMemoError::EnvelopeTooLarge {
                actual: bytes.len(),
                max: max_bytes,
            });
        }
        serde_json::from_slice(bytes).map_err(|err| FleetMemoError::MalformedEnvelope {
            detail: err.to_string(),
        })
    }
}

fn build_signing_preimage(
    schema_version: u16,
    memo_kind: FleetMemoKind,
    input_root: &Blake3Hex,
    abi_digest: &Blake3Hex,
    output_root: &Blake3Hex,
    published_epoch_secs: u64,
    signer_key_bytes: &[u8; 32],
) -> Vec<u8> {
    let mut preimage = Vec::with_capacity(FLEET_MEMO_SIGNING_DOMAIN_V1.len() + 2 + 1 + 64 + 64 + 64 + 8 + 32);
    preimage.extend_from_slice(FLEET_MEMO_SIGNING_DOMAIN_V1);
    preimage.extend_from_slice(&schema_version.to_be_bytes());
    preimage.push(memo_kind.domain_tag());
    preimage.extend_from_slice(input_root.as_str().as_bytes());
    preimage.extend_from_slice(abi_digest.as_str().as_bytes());
    preimage.extend_from_slice(output_root.as_str().as_bytes());
    preimage.extend_from_slice(&published_epoch_secs.to_be_bytes());
    preimage.extend_from_slice(signer_key_bytes);
    preimage
}

/// Sign a fleet-memo payload with `signing_key` using canonical domain separation.
#[must_use]
pub fn sign_fleet_memo(
    memo_kind: FleetMemoKind,
    input_root: Blake3Hex,
    abi_digest: Blake3Hex,
    output_root: Blake3Hex,
    published_epoch_secs: u64,
    signing_key: &SigningKey,
) -> SignedFleetMemoEnvelope {
    let signer_key_bytes = signing_key.verifying_key().to_bytes();
    let preimage = build_signing_preimage(
        FLEET_MEMO_SCHEMA_VERSION,
        memo_kind,
        &input_root,
        &abi_digest,
        &output_root,
        published_epoch_secs,
        &signer_key_bytes,
    );
    let signature = signing_key.sign(&preimage);
    SignedFleetMemoEnvelope {
        schema_version: FLEET_MEMO_SCHEMA_VERSION,
        memo_kind,
        input_root,
        abi_digest,
        output_root,
        published_epoch_secs,
        signer_key_bytes,
        signature_bytes: signature.to_bytes().to_vec(),
    }
}

/// Sealed linear witness proving that a fleet memo hit passed fail-closed canonical
/// Ed25519 signature verification against an explicit non-empty trusted signer allowlist.
///
/// Security invariants enforced at compile time:
/// - All fields are strictly private (no struct literal construction outside this module).
/// - No `pub fn new` or `#[cfg(test)]` bypass constructor exists.
/// - Linear resource: does not implement `Clone`, `Copy`, `Default`, or `Deserialize`.
/// - Constructible exclusively by [`verify_signed_fleet_memo`].
///
/// ```compile_fail
/// use mantle_iroh_mesh::fleet_memo_crdt::FleetMemoKind;
/// use mantle_iroh_mesh::fleet_memo_crdt::VerifiedFleetMemoHit;
/// use mantle_store_contract::Blake3Hex;
///
/// let digest = Blake3Hex::from_bytes(&[0x11; 32]);
/// let _forged = VerifiedFleetMemoHit {
///     memo_kind: FleetMemoKind::HotEval,
///     input_root: digest.clone(),
///     abi_digest: digest.clone(),
///     output_root: digest,
///     signer_key_bytes: [0u8; 32],
///     published_epoch_secs: 0,
/// };
/// ```
///
/// ```compile_fail
/// use mantle_iroh_mesh::fleet_memo_crdt::FleetMemoKind;
/// use mantle_iroh_mesh::fleet_memo_crdt::VerifiedFleetMemoHit;
/// use mantle_store_contract::Blake3Hex;
///
/// let digest = Blake3Hex::from_bytes(&[0x22; 32]);
/// let _forged = VerifiedFleetMemoHit::new(
///     FleetMemoKind::AbiCutoff,
///     digest.clone(),
///     digest.clone(),
///     digest,
///     [0u8; 32],
///     1,
/// );
/// ```
///
/// ```compile_fail
/// use mantle_iroh_mesh::fleet_memo_crdt::VerifiedFleetMemoHit;
///
/// fn duplicate_witness(hit: &VerifiedFleetMemoHit) -> VerifiedFleetMemoHit {
///     hit.clone()
/// }
/// ```
///
/// ```compile_fail
/// use mantle_iroh_mesh::fleet_memo_crdt::VerifiedFleetMemoHit;
///
/// let _forged: VerifiedFleetMemoHit = Default::default();
/// ```
///
/// ```compile_fail
/// use mantle_iroh_mesh::fleet_memo_crdt::VerifiedFleetMemoHit;
///
/// let _forged: Result<VerifiedFleetMemoHit, _> = serde_json::from_str("{}");
/// ```
#[derive(Debug, Eq, PartialEq)]
pub struct VerifiedFleetMemoHit {
    memo_kind: FleetMemoKind,
    input_root: Blake3Hex,
    abi_digest: Blake3Hex,
    output_root: Blake3Hex,
    signer_key_bytes: [u8; 32],
    published_epoch_secs: u64,
}

impl VerifiedFleetMemoHit {
    /// Memo category attested by this verified witness.
    #[must_use]
    pub const fn memo_kind(&self) -> FleetMemoKind {
        self.memo_kind
    }

    /// Content-addressed BLAKE3 input root attested by this verified witness.
    #[must_use]
    pub fn input_root(&self) -> &Blake3Hex {
        &self.input_root
    }

    /// Content-addressed BLAKE3 public-ABI digest attested by this verified witness.
    #[must_use]
    pub fn abi_digest(&self) -> &Blake3Hex {
        &self.abi_digest
    }

    /// Content-addressed BLAKE3 output root attested by this verified witness.
    #[must_use]
    pub fn output_root(&self) -> &Blake3Hex {
        &self.output_root
    }

    /// Raw 32-byte Ed25519 verifying key of the trusted fleet signer.
    #[must_use]
    pub const fn signer_key_bytes(&self) -> &[u8; 32] {
        &self.signer_key_bytes
    }

    /// Unix epoch timestamp (seconds) committed under the signer's signature.
    #[must_use]
    pub const fn published_epoch_secs(&self) -> u64 {
        self.published_epoch_secs
    }

    /// Deterministic CRDT key corresponding to this verified hit.
    #[must_use]
    pub fn memo_key(&self) -> Blake3Hex {
        compute_fleet_memo_key(self.memo_kind, &self.input_root, &self.abi_digest)
    }
}

/// Sole constructor for [`VerifiedFleetMemoHit`].
///
/// Fails closed if `trusted_signers` is empty, `envelope.schema_version` is unsupported,
/// the signer key is malformed, weak, or absent from `trusted_signers`, or the strict
/// domain-separated Ed25519 signature verification fails.
pub fn verify_signed_fleet_memo(
    envelope: &SignedFleetMemoEnvelope,
    trusted_signers: &[VerifyingKey],
) -> Result<VerifiedFleetMemoHit, FleetMemoError> {
    if trusted_signers.is_empty() {
        return Err(FleetMemoError::EmptyTrustedSigners);
    }
    if envelope.schema_version != FLEET_MEMO_SCHEMA_VERSION {
        return Err(FleetMemoError::UnsupportedSchemaVersion {
            version: envelope.schema_version,
        });
    }
    let verifying_key =
        VerifyingKey::from_bytes(&envelope.signer_key_bytes).map_err(|_| FleetMemoError::MalformedSignerKey)?;
    if verifying_key.is_weak() {
        return Err(FleetMemoError::WeakSignerKey);
    }
    let signer_allowed = trusted_signers
        .iter()
        .any(|allowed| !allowed.is_weak() && allowed.to_bytes() == envelope.signer_key_bytes);
    if !signer_allowed {
        return Err(FleetMemoError::UntrustedSigner);
    }
    let sig_array: [u8; ED25519_SIGNATURE_LEN] =
        envelope.signature_bytes.as_slice().try_into().map_err(|_| FleetMemoError::InvalidSignature)?;
    let signature = Signature::from_bytes(&sig_array);
    let preimage = envelope.canonical_signing_bytes();
    verifying_key.verify_strict(&preimage, &signature).map_err(|_| FleetMemoError::InvalidSignature)?;

    Ok(VerifiedFleetMemoHit {
        memo_kind: envelope.memo_kind,
        input_root: envelope.input_root.clone(),
        abi_digest: envelope.abi_digest.clone(),
        output_root: envelope.output_root.clone(),
        signer_key_bytes: envelope.signer_key_bytes,
        published_epoch_secs: envelope.published_epoch_secs,
    })
}

/// Configuration for [`FleetMemoCrdtNode`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetMemoCrdtConfig {
    pub gossip_topic_id: TopicId,
    pub bind_loopback_only: bool,
    pub relay_enabled: bool,
    pub rpc_timeout: Duration,
    pub anti_entropy_interval: Duration,
    pub fast_anti_entropy_interval: Duration,
    pub expiry_horizon: Duration,
    pub expiry_check_interval: Duration,
    pub max_envelope_bytes: usize,
}

impl FleetMemoCrdtConfig {
    /// Deterministic default `iroh-gossip` [`TopicId`] for fleet-memo CRDT replication.
    #[must_use]
    pub fn default_topic_id() -> TopicId {
        TopicId::from_bytes(*blake3::hash(FLEET_MEMO_GOSSIP_TOPIC_DOMAIN_V1).as_bytes())
    }

    /// Loopback configuration with relays disabled and fast anti-entropy convergence.
    #[must_use]
    pub fn loopback() -> Self {
        Self {
            gossip_topic_id: Self::default_topic_id(),
            bind_loopback_only: true,
            relay_enabled: false,
            rpc_timeout: DEFAULT_FLEET_MEMO_RPC_TIMEOUT,
            anti_entropy_interval: Duration::from_secs(2),
            fast_anti_entropy_interval: Duration::from_millis(100),
            expiry_horizon: DEFAULT_FLEET_MEMO_EXPIRY_HORIZON,
            expiry_check_interval: DEFAULT_FLEET_MEMO_EXPIRY_CHECK_INTERVAL,
            max_envelope_bytes: MAX_FLEET_MEMO_ENVELOPE_BYTES,
        }
    }

    /// Validate all timing and payload bounds fail-closed.
    pub fn validate(&self) -> Result<(), FleetMemoError> {
        if self.rpc_timeout.is_zero() {
            return Err(FleetMemoError::InvalidConfig {
                detail: "rpc_timeout must be non-zero".to_owned(),
            });
        }
        if self.anti_entropy_interval.is_zero() || self.fast_anti_entropy_interval.is_zero() {
            return Err(FleetMemoError::InvalidConfig {
                detail: "anti-entropy intervals must be non-zero".to_owned(),
            });
        }
        if self.expiry_horizon.is_zero() || self.expiry_check_interval.is_zero() {
            return Err(FleetMemoError::InvalidConfig {
                detail: "expiry horizon and check interval must be non-zero".to_owned(),
            });
        }
        if self.max_envelope_bytes == 0 || self.max_envelope_bytes > MAX_FLEET_MEMO_ENVELOPE_BYTES {
            return Err(FleetMemoError::InvalidConfig {
                detail: format!(
                    "max_envelope_bytes {} must be in 1..={MAX_FLEET_MEMO_ENVELOPE_BYTES}",
                    self.max_envelope_bytes
                ),
            });
        }
        Ok(())
    }
}

/// Live fleet-memo CRDT node backed by `iroh 1.5.0` + allowlist-gated `iroh-gossip`
/// + `iroh-smol-kv`.
pub struct FleetMemoCrdtNode {
    endpoint: Endpoint,
    router: Router,
    kv: KvClient,
    write_scope: WriteScope,
    policy: Arc<StoreMeshPeerPolicy>,
    address_lookup: MemoryLookup,
    verified_hits: RwLock<BTreeMap<Blake3Hex, VerifiedFleetMemoHit>>,
    config: FleetMemoCrdtConfig,
}

impl fmt::Debug for FleetMemoCrdtNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_mesh_node_debug("FleetMemoCrdtNode", &self.endpoint, &self.policy, f)
    }
}

impl FleetMemoCrdtNode {
    /// Bind a new [`FleetMemoCrdtNode`] with a freshly generated Ed25519 transport key.
    pub async fn bind(config: FleetMemoCrdtConfig, policy: StoreMeshPeerPolicy) -> Result<Self, FleetMemoError> {
        Self::bind_with_secret_key(SecretKey::generate(), config, policy).await
    }

    /// Bind a new [`FleetMemoCrdtNode`] with an explicit Ed25519 transport [`SecretKey`].
    pub async fn bind_with_secret_key(
        secret_key: SecretKey,
        config: FleetMemoCrdtConfig,
        policy: StoreMeshPeerPolicy,
    ) -> Result<Self, FleetMemoError> {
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
            builder = builder.bind_addr(loopback_v4).map_err(|err| FleetMemoError::Transport {
                detail: format!("bind_addr failed: {err}"),
            })?;
        }

        let endpoint = builder.bind().await.map_err(|err| FleetMemoError::Transport {
            detail: format!("endpoint bind failed: {err}"),
        })?;
        wait_for_endpoint_addrs(&endpoint).await?;

        let gossip = Gossip::builder().spawn(endpoint.clone());
        let policy = Arc::new(policy);
        let gossip_handler = AllowlistedGossipProtocol {
            gossip: gossip.clone(),
            policy: Arc::clone(&policy),
        };
        let router = Router::builder(endpoint.clone()).accept(iroh_gossip::ALPN, gossip_handler).spawn();

        let topic = timeout(config.rpc_timeout, gossip.subscribe(config.gossip_topic_id, Vec::new()))
            .await
            .map_err(|_| FleetMemoError::Deadline)?
            .map_err(|err| FleetMemoError::Transport {
                detail: format!("gossip subscribe failed: {err}"),
            })?;
        let kv_config = KvConfig {
            anti_entropy_interval: config.anti_entropy_interval,
            fast_anti_entropy_interval: config.fast_anti_entropy_interval,
            expiry: Some(ExpiryConfig {
                horizon: config.expiry_horizon,
                check_interval: config.expiry_check_interval,
            }),
        };
        let kv = KvClient::local(topic, kv_config);
        let write_scope = kv.write(secret_key);

        Ok(Self {
            endpoint,
            router,
            kv,
            write_scope,
            policy,
            address_lookup,
            verified_hits: RwLock::new(BTreeMap::new()),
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

    /// Return this node's active peer allowlist policy.
    #[must_use]
    pub fn policy(&self) -> &StoreMeshPeerPolicy {
        &self.policy
    }

    /// Register an allowlisted peer's [`EndpointAddr`] in local address lookup.
    pub fn register_peer_addr(&self, addr: &EndpointAddr) -> Result<(), FleetMemoError> {
        register_allowlisted_peer_addr(&self.policy, &self.address_lookup, addr).map_err(|err| match err {
            StoreMeshError::PeerNotAllowlisted { .. } => FleetMemoError::PeerNotAllowlisted { peer_id: addr.id },
            other => FleetMemoError::from(other),
        })
    }

    /// Join allowlisted bootstrap peers on the fleet-memo `iroh-gossip` topic.
    pub async fn join_gossip(&self, bootstrap_peers: &[EndpointAddr]) -> Result<(), FleetMemoError> {
        let mut peer_ids = Vec::with_capacity(bootstrap_peers.len());
        for addr in bootstrap_peers {
            self.register_peer_addr(addr)?;
            peer_ids.push(addr.id);
        }
        if !peer_ids.is_empty() {
            timeout(self.config.rpc_timeout, self.kv.join_peers(peer_ids))
                .await
                .map_err(|_| FleetMemoError::Deadline)?
                .map_err(|err| FleetMemoError::Transport {
                    detail: format!("gossip join_peers failed: {err}"),
                })?;
        }
        Ok(())
    }

    /// Sign a fleet memo with `signing_key` and publish it into the `iroh-smol-kv` CRDT.
    pub async fn publish_memo(
        &self,
        memo_kind: FleetMemoKind,
        input_root: Blake3Hex,
        abi_digest: Blake3Hex,
        output_root: Blake3Hex,
        published_epoch_secs: u64,
        signing_key: &SigningKey,
    ) -> Result<(Blake3Hex, SignedFleetMemoEnvelope), FleetMemoError> {
        let envelope =
            sign_fleet_memo(memo_kind, input_root, abi_digest, output_root, published_epoch_secs, signing_key);
        let key = self.publish_envelope(&envelope).await?;
        Ok((key, envelope))
    }

    /// Publish a [`SignedFleetMemoEnvelope`] under its deterministic CRDT key.
    pub async fn publish_envelope(&self, envelope: &SignedFleetMemoEnvelope) -> Result<Blake3Hex, FleetMemoError> {
        let key = envelope.memo_key();
        let payload = envelope.encode_wire_bytes(self.config.max_envelope_bytes)?;
        self.publish_raw_for_key(&key, payload).await?;
        Ok(key)
    }

    /// Publish raw bounded bytes under `key` into this node's `iroh-smol-kv` write scope.
    pub async fn publish_raw_for_key(&self, key: &Blake3Hex, raw_bytes: Vec<u8>) -> Result<(), FleetMemoError> {
        if raw_bytes.len() > self.config.max_envelope_bytes {
            return Err(FleetMemoError::EnvelopeTooLarge {
                actual: raw_bytes.len(),
                max: self.config.max_envelope_bytes,
            });
        }
        timeout(self.config.rpc_timeout, self.write_scope.put(key.as_str().as_bytes().to_vec(), raw_bytes))
            .await
            .map_err(|_| FleetMemoError::Deadline)?
            .map_err(|err| FleetMemoError::Transport {
                detail: format!("iroh-smol-kv put failed: {err}"),
            })?;
        Ok(())
    }

    /// Pull replicated entries from the local `iroh-smol-kv` CRDT, verify each
    /// [`SignedFleetMemoEnvelope`] fail-closed via [`verify_signed_fleet_memo`], and stage
    /// the resulting linear [`VerifiedFleetMemoHit`] witnesses in bounded local memory for
    /// sub-millisecond [`Self::lookup_verified`] reads.
    ///
    /// Invalid, unallowlisted, key-mismatched, or untrusted entries are rejected and never
    /// staged. Returns the number of staged verified witnesses currently held locally.
    pub async fn sync_verified(&self, trusted_signers: &[VerifyingKey]) -> Result<usize, FleetMemoError> {
        if trusted_signers.is_empty() {
            return Err(FleetMemoError::EmptyTrustedSigners);
        }
        let entries: Vec<_> = timeout(self.config.rpc_timeout, self.kv.iter().collect())
            .await
            .map_err(|_| FleetMemoError::Deadline)?
            .map_err(|err| FleetMemoError::Transport {
                detail: format!("iroh-smol-kv iter failed: {err}"),
            })?;

        let mut verified_batch: Vec<(Blake3Hex, VerifiedFleetMemoHit)> = Vec::new();
        for (peer_id, kv_key_bytes, raw_bytes) in entries {
            if !self.policy.is_allowed(&peer_id) {
                continue;
            }
            let Ok(kv_key_str) = std::str::from_utf8(&kv_key_bytes) else {
                continue;
            };
            let Ok(kv_key) = Blake3Hex::parse(kv_key_str) else {
                continue;
            };
            let Ok(envelope) = SignedFleetMemoEnvelope::decode_wire_bytes(&raw_bytes, self.config.max_envelope_bytes)
            else {
                continue;
            };
            if envelope.memo_key() != kv_key {
                continue;
            }
            let Ok(hit) = verify_signed_fleet_memo(&envelope, trusted_signers) else {
                continue;
            };
            verified_batch.push((kv_key, hit));
        }

        let mut staged = self.verified_hits.write().map_err(|_| FleetMemoError::Transport {
            detail: "verified_hits lock poisoned".to_owned(),
        })?;
        for (key, hit) in verified_batch {
            let should_insert = match staged.get(&key) {
                None => true,
                Some(existing) => is_newer_verified_hit(&hit, existing),
            };
            if should_insert {
                if !staged.contains_key(&key)
                    && staged.len() >= MAX_STAGED_VERIFIED_MEMOS
                    && let Some(oldest_key) =
                        staged.iter().min_by_key(|(_, v)| v.published_epoch_secs).map(|(k, _)| k.clone())
                {
                    let _ = staged.remove(&oldest_key);
                }
                let _ = staged.insert(key, hit);
            }
        }
        Ok(staged.len())
    }

    /// Read the local `iroh-smol-kv` CRDT state for `key` and verify the replicated
    /// [`SignedFleetMemoEnvelope`] against `trusted_signers`, minting or returning a linear
    /// [`VerifiedFleetMemoHit`] on success.
    ///
    /// Serves pre-verified linear witnesses staged by [`Self::sync_verified`] in
    /// sub-millisecond local memory time (re-checking `trusted_signers` membership), and
    /// falls back to live `iroh-smol-kv` CRDT query + [`verify_signed_fleet_memo`] on miss.
    ///
    /// Fails closed if `trusted_signers` is empty or if CRDT entries exist for `key`
    /// but none pass key-binding, allowlist, and strict Ed25519 signature checks.
    pub async fn lookup_verified(
        &self,
        key: &Blake3Hex,
        trusted_signers: &[VerifyingKey],
    ) -> Result<Option<VerifiedFleetMemoHit>, FleetMemoError> {
        if trusted_signers.is_empty() {
            return Err(FleetMemoError::EmptyTrustedSigners);
        }
        {
            let mut staged = self.verified_hits.write().map_err(|_| FleetMemoError::Transport {
                detail: "verified_hits lock poisoned".to_owned(),
            })?;
            let signer_matches = staged.get(key).is_some_and(|hit| {
                trusted_signers
                    .iter()
                    .any(|allowed| !allowed.is_weak() && allowed.to_bytes() == hit.signer_key_bytes)
            });
            if signer_matches && let Some(hit) = staged.remove(key) {
                return Ok(Some(hit));
            }
        }

        let filter = Filter::ALL.key(key.as_str().as_bytes().to_vec());
        let entries: Vec<_> = timeout(self.config.rpc_timeout, self.kv.iter_with_opts(filter).collect())
            .await
            .map_err(|_| FleetMemoError::Deadline)?
            .map_err(|err| FleetMemoError::Transport {
                detail: format!("iroh-smol-kv iter_with_opts failed: {err}"),
            })?;

        if entries.is_empty() {
            return Ok(None);
        }

        let mut best_hit: Option<VerifiedFleetMemoHit> = None;
        let mut first_err: Option<FleetMemoError> = None;

        for (peer_id, _kv_key, raw_bytes) in entries {
            if !self.policy.is_allowed(&peer_id) {
                if first_err.is_none() {
                    first_err = Some(FleetMemoError::PeerNotAllowlisted { peer_id });
                }
                continue;
            }
            let envelope = match SignedFleetMemoEnvelope::decode_wire_bytes(&raw_bytes, self.config.max_envelope_bytes)
            {
                Ok(env) => env,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            };
            let actual_key = envelope.memo_key();
            if actual_key != *key {
                if first_err.is_none() {
                    first_err = Some(FleetMemoError::KeyMismatch {
                        expected: key.clone(),
                        actual: actual_key,
                    });
                }
                continue;
            }
            match verify_signed_fleet_memo(&envelope, trusted_signers) {
                Ok(hit) => {
                    let replace = match &best_hit {
                        None => true,
                        Some(current) => is_newer_verified_hit(&hit, current),
                    };
                    if replace {
                        best_hit = Some(hit);
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if let Some(hit) = best_hit {
            return Ok(Some(hit));
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(None),
        }
    }

    /// Gracefully shut down the `iroh-smol-kv` actor, protocol router, and QUIC endpoint.
    pub async fn shutdown(self) -> Result<(), FleetMemoError> {
        let _ = self.kv.shutdown().await;
        let _ = self.router.shutdown().await;
        self.endpoint.close().await;
        Ok(())
    }
}

fn is_newer_verified_hit(candidate: &VerifiedFleetMemoHit, current: &VerifiedFleetMemoHit) -> bool {
    (candidate.published_epoch_secs, candidate.output_root.as_str(), candidate.signer_key_bytes)
        > (current.published_epoch_secs, current.output_root.as_str(), current.signer_key_bytes)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn sample_digest(tag: &[u8]) -> Blake3Hex {
        Blake3Hex::from_bytes(blake3::hash(tag).as_bytes())
    }

    #[test]
    fn deterministic_key_separates_kind_input_and_abi() {
        let input_a = sample_digest(b"eval-input-a");
        let input_b = sample_digest(b"eval-input-b");
        let abi_1 = sample_digest(b"public-abi-1");
        let abi_2 = sample_digest(b"public-abi-2");

        let k_hot_1 = compute_fleet_memo_key(FleetMemoKind::HotEval, &input_a, &abi_1);
        let k_hot_1_again = compute_fleet_memo_key(FleetMemoKind::HotEval, &input_a, &abi_1);
        let k_abi_1 = compute_fleet_memo_key(FleetMemoKind::AbiCutoff, &input_a, &abi_1);
        let k_pure_1 = compute_fleet_memo_key(FleetMemoKind::PureArtifact, &input_a, &abi_1);
        let k_hot_input_b = compute_fleet_memo_key(FleetMemoKind::HotEval, &input_b, &abi_1);
        let k_hot_abi_2 = compute_fleet_memo_key(FleetMemoKind::HotEval, &input_a, &abi_2);

        assert_eq!(k_hot_1, k_hot_1_again);
        assert_ne!(k_hot_1, k_abi_1);
        assert_ne!(k_hot_1, k_pure_1);
        assert_ne!(k_abi_1, k_pure_1);
        assert_ne!(k_hot_1, k_hot_input_b);
        assert_ne!(k_hot_1, k_hot_abi_2);
    }

    #[test]
    fn verify_signed_fleet_memo_enforces_allowlist_weak_key_and_integrity() -> Result<(), FleetMemoError> {
        let trusted_sk = SigningKey::from_bytes(&[0x41; 32]);
        let trusted_vk = trusted_sk.verifying_key();
        let untrusted_sk = SigningKey::from_bytes(&[0x42; 32]);

        let input_root = sample_digest(b"nix-eval-graph-v1");
        let abi_digest = sample_digest(b"glibc-public-abi-v1");
        let output_root = sample_digest(b"drv-output-v1");

        let env = sign_fleet_memo(
            FleetMemoKind::HotEval,
            input_root.clone(),
            abi_digest.clone(),
            output_root.clone(),
            1_760_000_001,
            &trusted_sk,
        );

        // Empty trusted signer allowlist fails closed.
        assert_eq!(verify_signed_fleet_memo(&env, &[]), Err(FleetMemoError::EmptyTrustedSigners));

        // Valid signature + trusted signer mints sealed witness.
        let hit = verify_signed_fleet_memo(&env, &[trusted_vk])?;
        assert_eq!(hit.memo_kind(), FleetMemoKind::HotEval);
        assert_eq!(hit.input_root(), &input_root);
        assert_eq!(hit.abi_digest(), &abi_digest);
        assert_eq!(hit.output_root(), &output_root);
        assert_eq!(hit.signer_key_bytes(), &trusted_vk.to_bytes());
        assert_eq!(hit.published_epoch_secs(), 1_760_000_001);
        assert_eq!(hit.memo_key(), env.memo_key());

        // Untrusted signer fails closed.
        let untrusted_env = sign_fleet_memo(
            FleetMemoKind::AbiCutoff,
            input_root.clone(),
            abi_digest.clone(),
            output_root.clone(),
            1_760_000_002,
            &untrusted_sk,
        );
        assert_eq!(verify_signed_fleet_memo(&untrusted_env, &[trusted_vk]), Err(FleetMemoError::UntrustedSigner));

        // 1-byte tamper of signed payload fails closed.
        let mut tampered = env.clone();
        tampered.published_epoch_secs = tampered.published_epoch_secs.wrapping_add(1);
        assert_eq!(verify_signed_fleet_memo(&tampered, &[trusted_vk]), Err(FleetMemoError::InvalidSignature));

        // 1-byte tamper of signature fails closed.
        let mut bad_sig = env.clone();
        if let Some(first) = bad_sig.signature_bytes.first_mut() {
            *first ^= 0x01;
        }
        assert_eq!(verify_signed_fleet_memo(&bad_sig, &[trusted_vk]), Err(FleetMemoError::InvalidSignature));

        // Unsupported schema version fails closed.
        let mut bad_schema = env;
        bad_schema.schema_version = 99;
        assert_eq!(
            verify_signed_fleet_memo(&bad_schema, &[trusted_vk]),
            Err(FleetMemoError::UnsupportedSchemaVersion { version: 99 })
        );

        // Small-order (weak) Ed25519 identity point fails closed even if placed in allowlist.
        let mut identity_point = [0u8; 32];
        identity_point[0] = 1;
        let weak_vk = VerifyingKey::from_bytes(&identity_point).map_err(|_| FleetMemoError::MalformedSignerKey)?;
        assert!(weak_vk.is_weak());
        let weak_env = SignedFleetMemoEnvelope {
            schema_version: FLEET_MEMO_SCHEMA_VERSION,
            memo_kind: FleetMemoKind::PureArtifact,
            input_root,
            abi_digest,
            output_root,
            published_epoch_secs: 1,
            signer_key_bytes: identity_point,
            signature_bytes: vec![0u8; ED25519_SIGNATURE_LEN],
        };
        assert_eq!(verify_signed_fleet_memo(&weak_env, &[weak_vk]), Err(FleetMemoError::WeakSignerKey));
        Ok(())
    }

    #[tokio::test]
    async fn live_two_node_iroh_smol_kv_crdt_replication_and_adversarial_rejection() -> Result<(), FleetMemoError> {
        let transport_key_a = SecretKey::generate();
        let transport_key_b = SecretKey::generate();
        let id_a = transport_key_a.public();
        let id_b = transport_key_b.public();
        let policy = StoreMeshPeerPolicy::from_endpoint_ids([id_a, id_b])?;

        let node_a =
            FleetMemoCrdtNode::bind_with_secret_key(transport_key_a, FleetMemoCrdtConfig::loopback(), policy.clone())
                .await?;
        let node_b =
            FleetMemoCrdtNode::bind_with_secret_key(transport_key_b, FleetMemoCrdtConfig::loopback(), policy).await?;

        // Establish live loopback iroh-gossip mesh between Node A and Node B.
        node_a.register_peer_addr(&node_b.endpoint_addr())?;
        node_b.join_gossip(&[node_a.endpoint_addr()]).await?;

        let trusted_signer = SigningKey::from_bytes(&[0x77; 32]);
        let trusted_vk = trusted_signer.verifying_key();
        let trusted_signers = [trusted_vk];

        let hot_input = sample_digest(b"hot-eval-closure-root");
        let hot_abi = sample_digest(b"hot-eval-abi-root");
        let hot_output = sample_digest(b"hot-eval-evaluated-graph");

        let abi_input = sample_digest(b"abi-cutoff-crate-src");
        let abi_digest = sample_digest(b"abi-cutoff-public-symbols");
        let abi_output = sample_digest(b"abi-cutoff-rlib-output");

        let (hot_key, _) = node_a
            .publish_memo(
                FleetMemoKind::HotEval,
                hot_input.clone(),
                hot_abi.clone(),
                hot_output.clone(),
                1_760_100_001,
                &trusted_signer,
            )
            .await?;
        let (abi_key, _) = node_a
            .publish_memo(
                FleetMemoKind::AbiCutoff,
                abi_input.clone(),
                abi_digest.clone(),
                abi_output.clone(),
                1_760_100_002,
                &trusted_signer,
            )
            .await?;

        // Wait for live iroh-smol-kv gossip replication and CRDT verification to converge on Node B.
        let gossip_start = Instant::now();
        let mut replicated = false;
        for _ in 0..80 {
            if node_b.sync_verified(&trusted_signers).await? >= 2 {
                replicated = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let gossip_converge_elapsed = gossip_start.elapsed();
        assert!(replicated, "Node B did not replicate HotEval + AbiCutoff memos via iroh-smol-kv gossip");

        // Measure post-replication local verified lookup latency: must be < 1 ms!
        let lookup_start = Instant::now();
        let measured_hot = node_b.lookup_verified(&hot_key, &trusted_signers).await?;
        let hot_lookup_elapsed = lookup_start.elapsed();
        let Some(hot_hit) = measured_hot else {
            return Err(FleetMemoError::Transport {
                detail: "expected verified HotEval hit on Node B".to_owned(),
            });
        };
        assert_eq!(hot_hit.memo_kind(), FleetMemoKind::HotEval);
        assert_eq!(hot_hit.input_root(), &hot_input);
        assert_eq!(hot_hit.abi_digest(), &hot_abi);
        assert_eq!(hot_hit.output_root(), &hot_output);
        assert_eq!(hot_hit.signer_key_bytes(), &trusted_vk.to_bytes());
        assert_eq!(hot_hit.published_epoch_secs(), 1_760_100_001);

        let abi_start = Instant::now();
        let measured_abi = node_b.lookup_verified(&abi_key, &trusted_signers).await?;
        let abi_lookup_elapsed = abi_start.elapsed();
        let Some(abi_hit) = measured_abi else {
            return Err(FleetMemoError::Transport {
                detail: "expected verified AbiCutoff hit on Node B".to_owned(),
            });
        };
        assert_eq!(abi_hit.memo_kind(), FleetMemoKind::AbiCutoff);
        assert_eq!(abi_hit.input_root(), &abi_input);
        assert_eq!(abi_hit.abi_digest(), &abi_digest);
        assert_eq!(abi_hit.output_root(), &abi_output);
        assert_eq!(abi_hit.signer_key_bytes(), &trusted_vk.to_bytes());
        assert_eq!(abi_hit.published_epoch_secs(), 1_760_100_002);

        eprintln!(
            "fleet_memo_crdt 2-node live metrics: gossip_converge={gossip_converge_elapsed:?} hot_lookup={hot_lookup_elapsed:?} abi_lookup={abi_lookup_elapsed:?}"
        );

        assert!(
            hot_lookup_elapsed < Duration::from_millis(1),
            "expected < 1 ms local verified HotEval lookup, got {hot_lookup_elapsed:?}"
        );
        assert!(
            abi_lookup_elapsed < Duration::from_millis(1),
            "expected < 1 ms local verified AbiCutoff lookup, got {abi_lookup_elapsed:?}"
        );

        // Second lookup after linear witness consumption seamlessly re-verifies directly from iroh-smol-kv.
        let re_verified_hot = node_b.lookup_verified(&hot_key, &trusted_signers).await?;
        assert!(re_verified_hot.is_some());

        // Adversarial Case 1: Node A publishes an envelope signed by an UNTRUSTED key.
        // Node B replicates it over iroh-smol-kv gossip and MUST reject it fail-closed.
        let untrusted_signer = SigningKey::from_bytes(&[0x99; 32]);
        let (untrusted_key, _) = node_a
            .publish_memo(
                FleetMemoKind::HotEval,
                sample_digest(b"adversarial-untrusted-input"),
                sample_digest(b"adversarial-untrusted-abi"),
                sample_digest(b"adversarial-untrusted-output"),
                1_760_100_003,
                &untrusted_signer,
            )
            .await?;

        let mut untrusted_rejected = false;
        for _ in 0..80 {
            match node_b.lookup_verified(&untrusted_key, &trusted_signers).await {
                Ok(None) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(FleetMemoError::UntrustedSigner) => {
                    untrusted_rejected = true;
                    break;
                }
                other => {
                    return Err(FleetMemoError::Transport {
                        detail: format!("unexpected result for untrusted signer: {other:?}"),
                    });
                }
            }
        }
        assert!(untrusted_rejected, "Node B failed to reject untrusted-signer CRDT envelope fail-closed");

        // Adversarial Case 2: Node A publishes a 1-byte payload-tampered envelope signed by
        // the trusted key. Node B replicates it and MUST reject it fail-closed with InvalidSignature.
        let mut tampered_env = sign_fleet_memo(
            FleetMemoKind::AbiCutoff,
            sample_digest(b"adversarial-tampered-input"),
            sample_digest(b"adversarial-tampered-abi"),
            sample_digest(b"adversarial-tampered-output"),
            1_760_100_004,
            &trusted_signer,
        );
        // Flip 1 hex byte in output_root (remains valid canonical lowercase Blake3Hex!).
        let mut tampered_output_bytes = tampered_env.output_root.as_str().as_bytes().to_vec();
        tampered_output_bytes[0] = if tampered_output_bytes[0] == b'0' { b'1' } else { b'0' };
        let tampered_output_str =
            String::from_utf8(tampered_output_bytes).map_err(|err| FleetMemoError::MalformedEnvelope {
                detail: err.to_string(),
            })?;
        tampered_env.output_root =
            Blake3Hex::parse_owned(tampered_output_str).map_err(|err| FleetMemoError::MalformedEnvelope {
                detail: err.to_string(),
            })?;
        let tampered_key = node_a.publish_envelope(&tampered_env).await?;

        let mut tamper_rejected = false;
        for _ in 0..80 {
            match node_b.lookup_verified(&tampered_key, &trusted_signers).await {
                Ok(None) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(FleetMemoError::InvalidSignature) => {
                    tamper_rejected = true;
                    break;
                }
                other => {
                    return Err(FleetMemoError::Transport {
                        detail: format!("unexpected result for 1-byte tampered envelope: {other:?}"),
                    });
                }
            }
        }
        assert!(tamper_rejected, "Node B failed to reject 1-byte payload tamper fail-closed");

        // Adversarial Case 3: Raw 1-byte wire corruption replicated via iroh-smol-kv fails closed.
        let wire_env = sign_fleet_memo(
            FleetMemoKind::PureArtifact,
            sample_digest(b"adversarial-wire-input"),
            sample_digest(b"adversarial-wire-abi"),
            sample_digest(b"adversarial-wire-output"),
            1_760_100_005,
            &trusted_signer,
        );
        let wire_key = wire_env.memo_key();
        let mut raw_wire = wire_env.encode_wire_bytes(MAX_FLEET_MEMO_ENVELOPE_BYTES)?;
        if let Some(first) = raw_wire.first_mut() {
            *first ^= 0x01;
        }
        node_a.publish_raw_for_key(&wire_key, raw_wire).await?;

        let mut wire_tamper_rejected = false;
        for _ in 0..80 {
            match node_b.lookup_verified(&wire_key, &trusted_signers).await {
                Ok(None) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(FleetMemoError::MalformedEnvelope { .. }) => {
                    wire_tamper_rejected = true;
                    break;
                }
                other => {
                    return Err(FleetMemoError::Transport {
                        detail: format!("unexpected result for raw wire corruption: {other:?}"),
                    });
                }
            }
        }
        assert!(wire_tamper_rejected, "Node B failed to reject corrupted wire bytes fail-closed");

        node_b.shutdown().await?;
        node_a.shutdown().await?;
        Ok(())
    }
}
