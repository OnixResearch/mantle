//! Pure health-ranked Iroh CAS peer selection, circuit-breaker filtering,
//! compact BLAKE3 Bloom filters, and gossip announcements.
//!
//! Zero filesystem, network, clock, or environment I/O: shell callers supply
//! live probe observations and timestamps; this module computes deterministic
//! peer rankings and sealed gossip envelopes.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::Serialize;

use crate::error::RustCacheError;
use crate::fleet_peers::FleetCasPeer;
use crate::fleet_peers::FleetCasPeerManifest;
use crate::fleet_peers::MAX_FLEET_CAS_PEERS;

pub const MESH_HEALTH_SCHEMA: &str = "mantle-iroh-mesh-health-v1";
pub const MESH_GOSSIP_SCHEMA: &str = "mantle-iroh-mesh-gossip-v1";
pub const BLOOM_FILTER_BYTES: usize = 256;
pub const MAX_GOSSIP_ARTIFACTS: usize = 512;
pub const MAX_GOSSIP_HOT_DIGESTS: usize = 4_096;
pub const DEFAULT_CIRCUIT_COOLDOWN_MS: u64 = 30_000;
const BLAKE3_HEX_LEN: usize = 64;
const GOSSIP_DOMAIN: &[u8] = b"mantle.iroh.mesh.gossip.v1\0";

/// Circuit-breaker classification for one remote Iroh peer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum PeerCircuitState {
    Healthy,
    Degraded,
    OpenCircuit { retry_after_epoch_ms: u64 },
}

/// Live probe observation for one remote peer in `kiln.mantle-cas-peers.v1`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeerHealthSample {
    pub host: String,
    pub address: String,
    pub iroh_port: u16,
    pub is_reachable: bool,
    pub rtt_ms: u64,
    pub consecutive_failures: u32,
    pub observed_epoch_ms: u64,
    pub circuit: PeerCircuitState,
    pub error_detail: Option<String>,
}

/// Complete mesh health probe snapshot (`mantle-iroh-mesh-health-v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshHealthSnapshot {
    pub schema: String,
    pub local_host: String,
    pub observed_epoch_ms: u64,
    pub healthy_peer_count: u32,
    pub open_circuit_peer_count: u32,
    pub samples: Vec<PeerHealthSample>,
}

/// Compact 2048-bit (256-byte) Bloom filter over BLAKE3 hex digests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DigestBloomFilter {
    bits: [u8; BLOOM_FILTER_BYTES],
}

impl Default for DigestBloomFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl DigestBloomFilter {
    /// Create an empty Bloom filter.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bits: [0u8; BLOOM_FILTER_BYTES],
        }
    }

    /// Insert a 64-char lowercase hex BLAKE3 digest using 3 independent bit positions.
    pub fn insert_blake3_hex(&mut self, digest_hex: &str) -> Result<(), RustCacheError> {
        if digest_hex.len() != BLAKE3_HEX_LEN {
            return Err(RustCacheError::new("mesh-bloom-digest-length-invalid"));
        }
        let positions = bloom_positions(digest_hex)?;
        for bit_index in positions {
            let byte_index = usize::from(bit_index / 8);
            let mask = 1u8 << (bit_index % 8);
            self.bits[byte_index] |= mask;
        }
        assert!(self.may_contain_blake3_hex(digest_hex));
        Ok(())
    }

    /// Return `true` if `digest_hex` may be present (zero false negatives).
    #[must_use]
    pub fn may_contain_blake3_hex(&self, digest_hex: &str) -> bool {
        let Ok(positions) = bloom_positions(digest_hex) else {
            return false;
        };
        for bit_index in positions {
            let byte_index = usize::from(bit_index / 8);
            let mask = 1u8 << (bit_index % 8);
            if (self.bits[byte_index] & mask) == 0 {
                return false;
            }
        }
        true
    }

    /// Encode the 256-byte Bloom filter as 512 lowercase hex characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(BLOOM_FILTER_BYTES * 2);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in self.bits {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        assert_eq!(out.len(), BLOOM_FILTER_BYTES * 2);
        out
    }

    /// Decode a 512-char hex string back into a [`DigestBloomFilter`].
    pub fn from_hex(hex: &str) -> Result<Self, RustCacheError> {
        if hex.len() != BLOOM_FILTER_BYTES * 2 {
            return Err(RustCacheError::new("mesh-bloom-hex-length-invalid"));
        }
        let mut bits = [0u8; BLOOM_FILTER_BYTES];
        let bytes = hex.as_bytes();
        for index in 0..BLOOM_FILTER_BYTES {
            let high = decode_hex_nibble(bytes[index * 2])?;
            let low = decode_hex_nibble(bytes[index * 2 + 1])?;
            bits[index] = (high << 4) | low;
        }
        assert_eq!(bits.len(), BLOOM_FILTER_BYTES);
        Ok(Self { bits })
    }
}

fn decode_hex_nibble(byte: u8) -> Result<u8, RustCacheError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(RustCacheError::new("mesh-bloom-hex-char-invalid")),
    }
}

fn bloom_positions(digest_hex: &str) -> Result<[u16; 3], RustCacheError> {
    if digest_hex.len() != BLAKE3_HEX_LEN {
        return Err(RustCacheError::new("mesh-bloom-digest-length-invalid"));
    }
    let raw = digest_hex.as_bytes();
    let mut positions = [0u16; 3];
    for (slot, pos) in positions.iter_mut().enumerate() {
        let base = slot * 4;
        let b0 = u16::from(decode_hex_nibble(raw[base])?);
        let b1 = u16::from(decode_hex_nibble(raw[base + 1])?);
        let b2 = u16::from(decode_hex_nibble(raw[base + 2])?);
        let b3 = u16::from(decode_hex_nibble(raw[base + 3])?);
        let word = (b0 << 12) | (b1 << 8) | (b2 << 4) | b3;
        *pos = word % 2048;
    }
    assert!(positions.iter().all(|&pos| pos < 2048));
    Ok(positions)
}

/// Summary notice of a newly sealed artifact broadcast over Iroh gossip.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GossipArtifactNotice {
    pub kind: String,
    pub label: String,
    pub digest_blake3: String,
}

/// Sealed gossip announcement for peer liveness + cache warming (`mantle-iroh-mesh-gossip-v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshGossipAnnouncement {
    pub schema: String,
    pub announcement_digest_blake3: String,
    pub node_host: String,
    pub iroh_endpoint_id: String,
    pub direct_lan_addr: String,
    pub capabilities: Vec<String>,
    pub is_healthy: bool,
    pub free_disk_gib: u64,
    pub hot_digest_bloom_hex: String,
    pub sealed_artifacts: Vec<GossipArtifactNotice>,
    pub announced_epoch_ms: u64,
}

/// Input to [`seal_gossip_announcement`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GossipAnnouncementInput {
    pub node_host: String,
    pub iroh_endpoint_id: String,
    pub direct_lan_addr: String,
    pub capabilities: Vec<String>,
    pub is_healthy: bool,
    pub free_disk_gib: u64,
    pub hot_digests: Vec<String>,
    pub sealed_artifacts: Vec<GossipArtifactNotice>,
    pub announced_epoch_ms: u64,
}

/// Reachability observation from a single peer probe.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerReachability {
    Reachable,
    Unreachable,
}

/// Classify a probe observation into a [`PeerCircuitState`].
#[must_use]
pub fn classify_peer_circuit(
    reachability: PeerReachability,
    rtt_ms: u64,
    consecutive_failures: u32,
    observed_epoch_ms: u64,
    cooldown_ms: u64,
) -> PeerCircuitState {
    assert!(cooldown_ms > 0, "circuit cooldown must be positive");
    if reachability == PeerReachability::Unreachable || consecutive_failures > 0 {
        let retry_after = observed_epoch_ms.saturating_add(cooldown_ms);
        assert!(retry_after >= observed_epoch_ms);
        return PeerCircuitState::OpenCircuit {
            retry_after_epoch_ms: retry_after,
        };
    }
    if rtt_ms > 250 {
        PeerCircuitState::Degraded
    } else {
        PeerCircuitState::Healthy
    }
}

/// Rank eligible remote peers by live health, capability match, and lowest RTT ms.
///
/// Peers whose circuit breaker is open (`retry_after_epoch_ms > now_epoch_ms`) are
/// skipped unless every remote peer is open (fail-over fallback).
#[must_use]
pub fn rank_peers_with_health<'a>(
    manifest: &'a FleetCasPeerManifest,
    local_host: &str,
    required_capability: Option<&str>,
    samples: &[PeerHealthSample],
    now_epoch_ms: u64,
) -> Vec<&'a FleetCasPeer> {
    assert!(!local_host.is_empty(), "local_host must not be empty");
    assert!(manifest.peers.len() <= MAX_FLEET_CAS_PEERS, "peer manifest exceeds bound");

    let by_host: BTreeMap<&str, &PeerHealthSample> = samples.iter().map(|s| (s.host.as_str(), s)).collect();
    let mut eligible: Vec<&'a FleetCasPeer> = Vec::new();
    let mut open_fallback: Vec<&'a FleetCasPeer> = Vec::new();

    for peer in &manifest.peers {
        if peer.host == local_host {
            continue;
        }
        let is_open = by_host.get(peer.host.as_str()).is_some_and(|sample| match sample.circuit {
            PeerCircuitState::OpenCircuit { retry_after_epoch_ms } => retry_after_epoch_ms > now_epoch_ms,
            PeerCircuitState::Healthy | PeerCircuitState::Degraded => false,
        });
        if is_open {
            open_fallback.push(peer);
        } else {
            eligible.push(peer);
        }
    }

    let mut ranked = if eligible.is_empty() { open_fallback } else { eligible };
    ranked.sort_by(|left, right| {
        let left_cap = required_capability.is_some_and(|cap| left.capabilities.iter().any(|c| c == cap));
        let right_cap = required_capability.is_some_and(|cap| right.capabilities.iter().any(|c| c == cap));
        let left_rtt = by_host
            .get(left.host.as_str())
            .map_or(u64::MAX, |s| if s.is_reachable { s.rtt_ms } else { u64::MAX });
        let right_rtt = by_host
            .get(right.host.as_str())
            .map_or(u64::MAX, |s| if s.is_reachable { s.rtt_ms } else { u64::MAX });
        right_cap
            .cmp(&left_cap)
            .then_with(|| left_rtt.cmp(&right_rtt))
            .then_with(|| left.host.cmp(&right.host))
    });
    assert!(ranked.iter().all(|peer| peer.host != local_host));
    ranked
}

fn compute_gossip_digest(announcement: &MeshGossipAnnouncement) -> Result<String, RustCacheError> {
    assert!(!announcement.schema.is_empty(), "gossip schema must not be empty");
    let mut zeroed = announcement.clone();
    zeroed.announcement_digest_blake3.clear();
    let canonical = serde_json::to_vec(&zeroed).map_err(|_| RustCacheError::new("mesh-gossip-encode-failed"))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(GOSSIP_DOMAIN);
    hasher.update(&canonical);
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

/// Seal a deterministic [`MeshGossipAnnouncement`] with a BLAKE3 Bloom filter of hot digests.
pub fn seal_gossip_announcement(input: GossipAnnouncementInput) -> Result<MeshGossipAnnouncement, RustCacheError> {
    if input.node_host.is_empty() {
        return Err(RustCacheError::new("mesh-gossip-node-host-empty"));
    }
    if input.iroh_endpoint_id.is_empty() {
        return Err(RustCacheError::new("mesh-gossip-endpoint-id-empty"));
    }
    if input.hot_digests.len() > MAX_GOSSIP_HOT_DIGESTS {
        return Err(RustCacheError::new("mesh-gossip-hot-digest-limit-exceeded"));
    }
    if input.sealed_artifacts.len() > MAX_GOSSIP_ARTIFACTS {
        return Err(RustCacheError::new("mesh-gossip-artifact-limit-exceeded"));
    }
    let mut bloom = DigestBloomFilter::new();
    for digest in &input.hot_digests {
        bloom.insert_blake3_hex(digest)?;
    }
    for notice in &input.sealed_artifacts {
        bloom.insert_blake3_hex(&notice.digest_blake3)?;
    }
    let mut capabilities = input.capabilities;
    capabilities.sort();
    capabilities.dedup();
    let mut artifacts = input.sealed_artifacts;
    artifacts.sort();
    artifacts.dedup();

    let mut announcement = MeshGossipAnnouncement {
        schema: String::from(MESH_GOSSIP_SCHEMA),
        announcement_digest_blake3: String::new(),
        node_host: input.node_host,
        iroh_endpoint_id: input.iroh_endpoint_id,
        direct_lan_addr: input.direct_lan_addr,
        capabilities,
        is_healthy: input.is_healthy,
        free_disk_gib: input.free_disk_gib,
        hot_digest_bloom_hex: bloom.to_hex(),
        sealed_artifacts: artifacts,
        announced_epoch_ms: input.announced_epoch_ms,
    };
    announcement.announcement_digest_blake3 = compute_gossip_digest(&announcement)?;
    assert_eq!(announcement.announcement_digest_blake3.len(), BLAKE3_HEX_LEN);
    Ok(announcement)
}

/// Fail-closed verification of a received [`MeshGossipAnnouncement`].
pub fn verify_gossip_announcement(announcement: &MeshGossipAnnouncement) -> Result<(), RustCacheError> {
    if announcement.schema != MESH_GOSSIP_SCHEMA {
        return Err(RustCacheError::new("mesh-gossip-schema-unsupported"));
    }
    if announcement.node_host.is_empty() || announcement.iroh_endpoint_id.is_empty() {
        return Err(RustCacheError::new("mesh-gossip-identity-empty"));
    }
    if announcement.sealed_artifacts.len() > MAX_GOSSIP_ARTIFACTS {
        return Err(RustCacheError::new("mesh-gossip-artifact-limit-exceeded"));
    }
    let bloom = DigestBloomFilter::from_hex(&announcement.hot_digest_bloom_hex)?;
    for notice in &announcement.sealed_artifacts {
        if !bloom.may_contain_blake3_hex(&notice.digest_blake3) {
            return Err(RustCacheError::new("mesh-gossip-bloom-artifact-missing"));
        }
    }
    let recomputed = compute_gossip_digest(announcement)?;
    if recomputed != announcement.announcement_digest_blake3 {
        return Err(RustCacheError::new("mesh-gossip-digest-tampered"));
    }
    assert_eq!(recomputed.len(), BLAKE3_HEX_LEN);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_peers::FLEET_CAS_PEERS_SCHEMA;
    use crate::fleet_peers::FLEET_CAS_STORE_PREFIX;
    use crate::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;

    fn hex(ch: char) -> String {
        std::iter::repeat_n(ch, BLAKE3_HEX_LEN).collect()
    }

    fn peer(host: &str, ip: &str, cap: &str) -> FleetCasPeer {
        FleetCasPeer {
            host: String::from(host),
            address: String::from(ip),
            cache_endpoint: format!("iroh://{}", hex('a')),
            role: String::from("builder"),
            capabilities: vec![String::from(cap), String::from("rust-cache")],
            transport: String::from(FLEET_CAS_TRANSPORT_IROH_ONLY),
            iroh_port: Some(7781),
        }
    }

    #[test]
    fn skips_open_circuit_peers_and_ranks_by_lowest_rtt() {
        let manifest = FleetCasPeerManifest {
            schema: String::from(FLEET_CAS_PEERS_SCHEMA),
            store_prefix: String::from(FLEET_CAS_STORE_PREFIX),
            transport: String::from(FLEET_CAS_TRANSPORT_IROH_ONLY),
            peers: vec![
                peer("britton-desktop", "192.168.1.252", "x86_64-linux"),
                peer("aspen1", "192.168.1.239", "x86_64-linux"),
                peer("aspen2", "192.168.1.130", "x86_64-linux"),
                peer("britton-mac-pro", "192.168.1.52", "aarch64-linux"),
            ],
        };
        let now = 1_000_000;
        let samples = vec![
            PeerHealthSample {
                host: String::from("aspen1"),
                address: String::from("192.168.1.239"),
                iroh_port: 7781,
                is_reachable: false,
                rtt_ms: 800,
                consecutive_failures: 1,
                observed_epoch_ms: now,
                circuit: classify_peer_circuit(PeerReachability::Unreachable, 800, 1, now, DEFAULT_CIRCUIT_COOLDOWN_MS),
                error_detail: Some(String::from("timeout")),
            },
            PeerHealthSample {
                host: String::from("aspen2"),
                address: String::from("192.168.1.130"),
                iroh_port: 7781,
                is_reachable: true,
                rtt_ms: 12,
                consecutive_failures: 0,
                observed_epoch_ms: now,
                circuit: classify_peer_circuit(PeerReachability::Reachable, 12, 0, now, DEFAULT_CIRCUIT_COOLDOWN_MS),
                error_detail: None,
            },
            PeerHealthSample {
                host: String::from("britton-mac-pro"),
                address: String::from("192.168.1.52"),
                iroh_port: 7781,
                is_reachable: true,
                rtt_ms: 4,
                consecutive_failures: 0,
                observed_epoch_ms: now,
                circuit: classify_peer_circuit(PeerReachability::Reachable, 4, 0, now, DEFAULT_CIRCUIT_COOLDOWN_MS),
                error_detail: None,
            },
        ];

        let ranked = rank_peers_with_health(&manifest, "britton-desktop", Some("rust-cache"), &samples, now + 100);
        let hosts: Vec<&str> = ranked.iter().map(|p| p.host.as_str()).collect();
        // aspen1 is OpenCircuit -> excluded! britton-mac-pro (4ms) beats aspen2 (12ms).
        assert_eq!(hosts, vec!["britton-mac-pro", "aspen2"]);
    }

    #[test]
    fn bloom_filter_and_gossip_announcement_roundtrip() {
        let d1 = String::from("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        let d2 = String::from("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210");
        let announcement = seal_gossip_announcement(GossipAnnouncementInput {
            node_host: String::from("britton-desktop"),
            iroh_endpoint_id: hex('2'),
            direct_lan_addr: String::from("192.168.1.252:7781"),
            capabilities: vec![String::from("rust-cache"), String::from("x86_64-linux")],
            is_healthy: true,
            free_disk_gib: 680,
            hot_digests: vec![d1.clone()],
            sealed_artifacts: vec![GossipArtifactNotice {
                kind: String::from("build-script-pe"),
                label: String::from("pe-native-probe"),
                digest_blake3: d2.clone(),
            }],
            announced_epoch_ms: 1_797_970_000_000,
        })
        .expect("gossip announcement should seal");

        let decoded = DigestBloomFilter::from_hex(&announcement.hot_digest_bloom_hex).expect("bloom decode");
        assert!(decoded.may_contain_blake3_hex(&d1));
        assert!(decoded.may_contain_blake3_hex(&d2));
        verify_gossip_announcement(&announcement).expect("sealed gossip announcement verifies");

        let mut tampered = announcement.clone();
        tampered.free_disk_gib = 9_999;
        assert!(verify_gossip_announcement(&tampered).is_err());

        let mut bad_bloom = DigestBloomFilter::new();
        assert!(bad_bloom.insert_blake3_hex("ZZZZ").is_err());
        assert!(DigestBloomFilter::from_hex("abcd").is_err());
    }

    #[test]
    fn circuit_cooldown_expiry_and_all_open_fallback() {
        let manifest = FleetCasPeerManifest {
            schema: String::from(FLEET_CAS_PEERS_SCHEMA),
            store_prefix: String::from(FLEET_CAS_STORE_PREFIX),
            transport: String::from(FLEET_CAS_TRANSPORT_IROH_ONLY),
            peers: vec![
                peer("britton-desktop", "192.168.1.252", "x86_64-linux"),
                peer("aspen1", "192.168.1.239", "x86_64-linux"),
                peer("aspen2", "192.168.1.130", "x86_64-linux"),
            ],
        };
        let t0 = 1_000_000;
        let samples = vec![
            PeerHealthSample {
                host: String::from("aspen1"),
                address: String::from("192.168.1.239"),
                iroh_port: 7781,
                is_reachable: false,
                rtt_ms: 1200,
                consecutive_failures: 1,
                observed_epoch_ms: t0,
                circuit: classify_peer_circuit(PeerReachability::Unreachable, 1200, 1, t0, 5_000),
                error_detail: Some(String::from("timeout")),
            },
            PeerHealthSample {
                host: String::from("aspen2"),
                address: String::from("192.168.1.130"),
                iroh_port: 7781,
                is_reachable: false,
                rtt_ms: 1200,
                consecutive_failures: 1,
                observed_epoch_ms: t0,
                circuit: classify_peer_circuit(PeerReachability::Unreachable, 1200, 1, t0, 5_000),
                error_detail: Some(String::from("timeout")),
            },
        ];

        // When ALL remote peers have open circuits, fallback still returns them deterministically.
        let fallback = rank_peers_with_health(&manifest, "britton-desktop", Some("rust-cache"), &samples, t0 + 100);
        let fallback_hosts: Vec<&str> = fallback.iter().map(|p| p.host.as_str()).collect();
        assert_eq!(fallback_hosts, vec!["aspen1", "aspen2"]);

        // Once cooldown expires (t0 + 5_000), peers are re-admitted as eligible probes.
        let after_cooldown =
            rank_peers_with_health(&manifest, "britton-desktop", Some("rust-cache"), &samples, t0 + 5_000);
        assert_eq!(after_cooldown.len(), 2);
    }
}
