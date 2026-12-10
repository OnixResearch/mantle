//! Pure fleet Tailscale CAS peer manifest parsing, fail-closed policy validation,
//! and deterministic peer ranking.
//!
//! This module performs no filesystem, environment, clock, or network I/O.
//! Shell callers read manifest bytes and pass them here for strict validation
//! before any peer endpoint is contacted.

use std::collections::BTreeSet;
use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

use crate::MAX_STRING_BYTES;
use crate::cas_http::IROH_URI_SCHEME;
use crate::cas_http::parse_iroh_endpoint_id;

pub const FLEET_CAS_PEERS_SCHEMA: &str = "kiln.mantle-cas-peers.v1";
pub const FLEET_CAS_STORE_PREFIX: &str = "/mantle/store";
pub const FLEET_CAS_TRANSPORT_TAILSCALE_ONLY: &str = "tailscale-only";
pub const FLEET_CAS_TRANSPORT_DUAL_STACK: &str = "dual-stack";
pub const FLEET_CAS_TRANSPORT_IROH_ONLY: &str = "iroh-only";
pub const MAX_FLEET_CAS_PEERS: usize = 64;
pub const MAX_FLEET_CAS_CAPABILITIES: usize = 32;
pub const MAX_FLEET_CAS_MANIFEST_BYTES: usize = 262_144;

const TAILSCALE_CGNAT_FIRST_OCTET: u8 = 100;
const TAILSCALE_CGNAT_SECOND_OCTET_MIN: u8 = 64;
const TAILSCALE_CGNAT_SECOND_OCTET_MAX: u8 = 127;
const LOOPBACK_IPV4: Ipv4Addr = Ipv4Addr::LOCALHOST;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FleetCasPeerManifest {
    pub schema: String,
    pub store_prefix: String,
    pub transport: String,
    pub peers: Vec<FleetCasPeer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FleetCasPeer {
    pub host: String,
    pub address: String,
    pub cache_endpoint: String,
    pub role: String,
    pub capabilities: Vec<String>,
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetPeerError {
    InvalidSchema(String),
    InvalidStorePrefix(String),
    NonTailscaleAddress(String),
    InvalidEndpointUrl(String),
    EmptyPeerList,
    DuplicateHost(String),
    OverBound { count: usize, max: usize },
    UnsupportedTransport(String),
    InvalidJson(String),
}

impl fmt::Display for FleetPeerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchema(schema) => {
                write!(formatter, "fleet-cas-peers-invalid-schema:{schema}")
            }
            Self::InvalidStorePrefix(prefix) => {
                write!(formatter, "fleet-cas-peers-invalid-store-prefix:{prefix}")
            }
            Self::NonTailscaleAddress(address) => {
                write!(formatter, "fleet-cas-peers-non-tailscale-address:{address}")
            }
            Self::InvalidEndpointUrl(endpoint) => {
                write!(formatter, "fleet-cas-peers-invalid-endpoint-url:{endpoint}")
            }
            Self::EmptyPeerList => formatter.write_str("fleet-cas-peers-empty-peer-list"),
            Self::DuplicateHost(host) => {
                write!(formatter, "fleet-cas-peers-duplicate-host:{host}")
            }
            Self::OverBound { count, max } => {
                write!(formatter, "fleet-cas-peers-over-bound:{count}>{max}")
            }
            Self::UnsupportedTransport(transport) => {
                write!(formatter, "fleet-cas-peers-unsupported-transport:{transport}")
            }
            Self::InvalidJson(detail) => {
                write!(formatter, "fleet-cas-peers-invalid-json:{detail}")
            }
        }
    }
}

impl std::error::Error for FleetPeerError {}

/// Parse and strictly validate a fleet CAS peer manifest from raw JSON bytes.
pub fn parse_fleet_cas_peers_json(bytes: &[u8]) -> Result<FleetCasPeerManifest, FleetPeerError> {
    if bytes.len() > MAX_FLEET_CAS_MANIFEST_BYTES {
        return Err(FleetPeerError::OverBound {
            count: bytes.len(),
            max: MAX_FLEET_CAS_MANIFEST_BYTES,
        });
    }
    let manifest = serde_json::from_slice::<FleetCasPeerManifest>(bytes)
        .map_err(|error| FleetPeerError::InvalidJson(error.to_string()))?;
    validate_fleet_cas_peer_manifest(&manifest)?;
    assert_eq!(manifest.schema, FLEET_CAS_PEERS_SCHEMA);
    assert!(!manifest.peers.is_empty());
    assert!(manifest.peers.len() <= MAX_FLEET_CAS_PEERS);
    Ok(manifest)
}

/// Fail-closed validation of a fleet CAS peer manifest.
pub fn validate_fleet_cas_peer_manifest(manifest: &FleetCasPeerManifest) -> Result<(), FleetPeerError> {
    if manifest.schema != FLEET_CAS_PEERS_SCHEMA {
        return Err(FleetPeerError::InvalidSchema(manifest.schema.clone()));
    }
    if manifest.store_prefix != FLEET_CAS_STORE_PREFIX {
        return Err(FleetPeerError::InvalidStorePrefix(manifest.store_prefix.clone()));
    }
    if !is_supported_transport(&manifest.transport) {
        return Err(FleetPeerError::UnsupportedTransport(manifest.transport.clone()));
    }
    if manifest.peers.is_empty() {
        return Err(FleetPeerError::EmptyPeerList);
    }
    if manifest.peers.len() > MAX_FLEET_CAS_PEERS {
        return Err(FleetPeerError::OverBound {
            count: manifest.peers.len(),
            max: MAX_FLEET_CAS_PEERS,
        });
    }

    let mut seen_hosts = BTreeSet::new();
    for peer in &manifest.peers {
        validate_peer(peer, &manifest.transport, &mut seen_hosts)?;
    }

    assert_eq!(seen_hosts.len(), manifest.peers.len());
    assert!(manifest.peers.len() <= MAX_FLEET_CAS_PEERS);
    Ok(())
}

/// Deterministically rank eligible remote CAS peers for `local_host`.
///
/// Excludes `local_host`, prefers peers advertising `required_capability` (when
/// provided), and breaks ties lexicographically by `host`.
#[must_use]
pub fn rank_peers_for_host<'a>(
    manifest: &'a FleetCasPeerManifest,
    local_host: &str,
    required_capability: Option<&str>,
) -> Vec<&'a FleetCasPeer> {
    let mut ranked: Vec<&'a FleetCasPeer> = manifest.peers.iter().filter(|peer| peer.host != local_host).collect();

    ranked.sort_by(|left, right| {
        let left_matches =
            required_capability.is_some_and(|capability| left.capabilities.iter().any(|cap| cap == capability));
        let right_matches =
            required_capability.is_some_and(|capability| right.capabilities.iter().any(|cap| cap == capability));
        right_matches.cmp(&left_matches).then_with(|| left.host.cmp(&right.host))
    });

    assert!(ranked.iter().all(|peer| peer.host != local_host));
    assert!(ranked.len() <= manifest.peers.len());
    ranked
}

/// Return true if and only if `ip` is in the Tailscale CGNAT range
/// `100.64.0.0/10` (`100.64.0.0..=100.127.255.255`) or IPv4 loopback `127.0.0.1`.
#[must_use]
pub fn is_allowed_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_tailscale_cgnat = octets[0] == TAILSCALE_CGNAT_FIRST_OCTET
        && (TAILSCALE_CGNAT_SECOND_OCTET_MIN..=TAILSCALE_CGNAT_SECOND_OCTET_MAX).contains(&octets[1]);
    is_tailscale_cgnat || ip == LOOPBACK_IPV4
}

/// Return true if and only if `ip` is permitted for Ed25519-pinned Iroh QUIC CAS:
/// IPv4 loopback (`127.0.0.1`), Tailscale CGNAT (`100.64.0.0/10`), or RFC 1918
/// private LAN (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`).
///
/// Rejects `0.0.0.0`, public IPs, link-local (`169.254.0.0/16`), multicast,
/// broadcast, and non-`127.0.0.1` loopback addresses fail-closed.
#[must_use]
pub fn is_allowed_private_iroh_ipv4(ip: Ipv4Addr) -> bool {
    let is_rfc1918 = matches!(ip.octets(), [10, ..] | [172, 16..=31, ..] | [192, 168, ..]);
    is_allowed_tailscale_ipv4(ip) || is_rfc1918
}

fn is_supported_transport(transport: &str) -> bool {
    matches!(
        transport,
        FLEET_CAS_TRANSPORT_TAILSCALE_ONLY | FLEET_CAS_TRANSPORT_DUAL_STACK | FLEET_CAS_TRANSPORT_IROH_ONLY
    )
}

fn validate_peer<'a>(
    peer: &'a FleetCasPeer,
    manifest_transport: &str,
    seen_hosts: &mut BTreeSet<&'a str>,
) -> Result<(), FleetPeerError> {
    if !is_valid_token(&peer.host) {
        return Err(FleetPeerError::InvalidEndpointUrl(format!("invalid-host:{}", peer.host)));
    }
    if !seen_hosts.insert(peer.host.as_str()) {
        return Err(FleetPeerError::DuplicateHost(peer.host.clone()));
    }
    if !is_valid_token(&peer.role) {
        return Err(FleetPeerError::InvalidEndpointUrl(format!("invalid-role:{}", peer.role)));
    }
    if !is_supported_transport(&peer.transport) {
        return Err(FleetPeerError::UnsupportedTransport(peer.transport.clone()));
    }
    if manifest_transport == FLEET_CAS_TRANSPORT_TAILSCALE_ONLY && peer.transport != FLEET_CAS_TRANSPORT_TAILSCALE_ONLY
    {
        return Err(FleetPeerError::UnsupportedTransport(peer.transport.clone()));
    }
    if manifest_transport == FLEET_CAS_TRANSPORT_IROH_ONLY && peer.transport != FLEET_CAS_TRANSPORT_IROH_ONLY {
        return Err(FleetPeerError::UnsupportedTransport(peer.transport.clone()));
    }
    if peer.capabilities.len() > MAX_FLEET_CAS_CAPABILITIES {
        return Err(FleetPeerError::OverBound {
            count: peer.capabilities.len(),
            max: MAX_FLEET_CAS_CAPABILITIES,
        });
    }
    for capability in &peer.capabilities {
        if !is_valid_token(capability) {
            return Err(FleetPeerError::InvalidEndpointUrl(format!("invalid-capability:{capability}")));
        }
    }

    if let Some(0) = peer.iroh_port {
        return Err(FleetPeerError::InvalidEndpointUrl("invalid-iroh-port:0".to_string()));
    }

    if peer.cache_endpoint.starts_with(IROH_URI_SCHEME) {
        if manifest_transport == FLEET_CAS_TRANSPORT_TAILSCALE_ONLY
            || peer.transport == FLEET_CAS_TRANSPORT_TAILSCALE_ONLY
        {
            return Err(FleetPeerError::UnsupportedTransport(peer.transport.clone()));
        }
        parse_iroh_endpoint_id(&peer.cache_endpoint)
            .map_err(|_| FleetPeerError::InvalidEndpointUrl(peer.cache_endpoint.clone()))?;
        let iroh_hex = peer.cache_endpoint.trim_start_matches(IROH_URI_SCHEME);
        if peer.address != iroh_hex {
            let _ = parse_private_iroh_ipv4(&peer.address)?;
        }
        return Ok(());
    }

    if manifest_transport == FLEET_CAS_TRANSPORT_IROH_ONLY || peer.transport == FLEET_CAS_TRANSPORT_IROH_ONLY {
        return Err(FleetPeerError::InvalidEndpointUrl(peer.cache_endpoint.clone()));
    }

    let peer_ip = parse_tailscale_ipv4(&peer.address)?;
    validate_cache_endpoint(&peer.cache_endpoint, peer_ip)?;
    Ok(())
}

fn parse_tailscale_ipv4(raw: &str) -> Result<Ipv4Addr, FleetPeerError> {
    let ip = Ipv4Addr::from_str(raw).map_err(|_| FleetPeerError::NonTailscaleAddress(raw.to_string()))?;
    if !is_allowed_tailscale_ipv4(ip) {
        return Err(FleetPeerError::NonTailscaleAddress(raw.to_string()));
    }
    assert!(is_allowed_tailscale_ipv4(ip));
    Ok(ip)
}

fn parse_private_iroh_ipv4(raw: &str) -> Result<Ipv4Addr, FleetPeerError> {
    let ip = Ipv4Addr::from_str(raw).map_err(|_| FleetPeerError::NonTailscaleAddress(raw.to_string()))?;
    if !is_allowed_private_iroh_ipv4(ip) {
        return Err(FleetPeerError::NonTailscaleAddress(raw.to_string()));
    }
    assert!(is_allowed_private_iroh_ipv4(ip));
    Ok(ip)
}

fn validate_cache_endpoint(endpoint: &str, expected_ip: Ipv4Addr) -> Result<(), FleetPeerError> {
    if endpoint.is_empty() || endpoint.len() > MAX_STRING_BYTES {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }
    if endpoint.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()) {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }

    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .ok_or_else(|| FleetPeerError::InvalidEndpointUrl(endpoint.to_string()))?;

    if rest.contains('@') || rest.contains('\\') || rest.contains('?') || rest.contains('#') {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }

    let (authority, path_opt) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    if authority.is_empty() {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }

    let host_str = match authority.split_once(':') {
        Some((host, port_str)) => {
            validate_port(port_str, endpoint)?;
            host
        }
        None => authority,
    };

    let endpoint_ip =
        Ipv4Addr::from_str(host_str).map_err(|_| FleetPeerError::InvalidEndpointUrl(endpoint.to_string()))?;
    if !is_allowed_tailscale_ipv4(endpoint_ip) {
        return Err(FleetPeerError::NonTailscaleAddress(host_str.to_string()));
    }
    if endpoint_ip != expected_ip {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }

    if let Some(path) = path_opt {
        validate_endpoint_path(path, endpoint)?;
    }

    assert_eq!(endpoint_ip, expected_ip);
    Ok(())
}

fn validate_port(port_str: &str, endpoint: &str) -> Result<(), FleetPeerError> {
    if port_str.is_empty() || !port_str.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }
    let port = port_str.parse::<u16>().map_err(|_| FleetPeerError::InvalidEndpointUrl(endpoint.to_string()))?;
    if port == 0 {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }
    assert!(port > 0);
    Ok(())
}

fn validate_endpoint_path(path: &str, endpoint: &str) -> Result<(), FleetPeerError> {
    if path.is_empty() {
        return Ok(());
    }
    if path.contains('%') || path.contains('\\') {
        return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
    }
    for segment in path.split('/') {
        if segment.is_empty() || matches!(segment, "." | "..") {
            return Err(FleetPeerError::InvalidEndpointUrl(endpoint.to_string()));
        }
    }
    assert!(!path.contains(".."));
    Ok(())
}

fn is_valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_STRING_BYTES
        && !value.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fleet_json() -> &'static str {
        r#"{
            "schema": "kiln.mantle-cas-peers.v1",
            "store_prefix": "/mantle/store",
            "transport": "tailscale-only",
            "peers": [
                {
                    "host": "britton-desktop",
                    "address": "100.110.43.11",
                    "cache_endpoint": "http://100.110.43.11:8788",
                    "role": "coordinator",
                    "capabilities": ["x86_64-linux", "cas-read", "cas-write"],
                    "transport": "tailscale-only"
                },
                {
                    "host": "aspen3",
                    "address": "100.108.13.4",
                    "cache_endpoint": "http://100.108.13.4:8788/cas",
                    "role": "builder",
                    "capabilities": ["x86_64-linux", "gpu", "cas-read"],
                    "transport": "tailscale-only"
                },
                {
                    "host": "aspen1",
                    "address": "100.100.103.95",
                    "cache_endpoint": "https://100.100.103.95:8443",
                    "role": "builder",
                    "capabilities": ["x86_64-linux", "cas-read"],
                    "transport": "tailscale-only"
                }
            ]
        }"#
    }

    #[test]
    fn positive_parse_and_deterministic_ranking() {
        let manifest = parse_fleet_cas_peers_json(sample_fleet_json().as_bytes())
            .expect("valid fleet CAS peer manifest must parse");
        assert_eq!(manifest.schema, FLEET_CAS_PEERS_SCHEMA);
        assert_eq!(manifest.store_prefix, FLEET_CAS_STORE_PREFIX);
        assert_eq!(manifest.peers.len(), 3);

        // From britton-desktop without capability preference: alphabetical tie-breaking.
        let ranked_default = rank_peers_for_host(&manifest, "britton-desktop", None);
        let hosts_default: Vec<&str> = ranked_default.iter().map(|p| p.host.as_str()).collect();
        assert_eq!(hosts_default, vec!["aspen1", "aspen3"]);

        // From britton-desktop requiring "gpu": aspen3 ranks ahead of aspen1.
        let ranked_gpu = rank_peers_for_host(&manifest, "britton-desktop", Some("gpu"));
        let hosts_gpu: Vec<&str> = ranked_gpu.iter().map(|p| p.host.as_str()).collect();
        assert_eq!(hosts_gpu, vec!["aspen3", "aspen1"]);

        // From aspen3 requiring "cas-write": britton-desktop ranks ahead of aspen1.
        let ranked_write = rank_peers_for_host(&manifest, "aspen3", Some("cas-write"));
        let hosts_write: Vec<&str> = ranked_write.iter().map(|p| p.host.as_str()).collect();
        assert_eq!(hosts_write, vec!["britton-desktop", "aspen1"]);
    }

    #[test]
    fn positive_loopback_peer_allowed_in_tailscale_only_mode() {
        let json = r#"{
            "schema": "kiln.mantle-cas-peers.v1",
            "store_prefix": "/mantle/store",
            "transport": "tailscale-only",
            "peers": [
                {
                    "host": "local-dev",
                    "address": "127.0.0.1",
                    "cache_endpoint": "http://127.0.0.1:8788",
                    "role": "local",
                    "capabilities": ["cas-read"],
                    "transport": "tailscale-only"
                }
            ]
        }"#;
        let manifest = parse_fleet_cas_peers_json(json.as_bytes()).expect("127.0.0.1 loopback must be allowed");
        assert_eq!(manifest.peers.len(), 1);
    }

    #[test]
    fn negative_rejects_public_and_lan_addresses() {
        for bad_ip in [
            "8.8.8.8",
            "192.168.1.10",
            "10.0.0.5",
            "172.16.0.2",
            "100.63.255.255",
            "100.128.0.0",
            "127.0.0.2",
        ] {
            let json = format!(
                r#"{{
                    "schema": "kiln.mantle-cas-peers.v1",
                    "store_prefix": "/mantle/store",
                    "transport": "tailscale-only",
                    "peers": [{{
                        "host": "rogue",
                        "address": "{bad_ip}",
                        "cache_endpoint": "http://{bad_ip}:8788",
                        "role": "builder",
                        "capabilities": [],
                        "transport": "tailscale-only"
                    }}]
                }}"#
            );
            let err = parse_fleet_cas_peers_json(json.as_bytes()).expect_err("non-Tailscale IP must be rejected");
            assert_eq!(err, FleetPeerError::NonTailscaleAddress(bad_ip.to_string()));
        }
    }

    #[test]
    fn negative_rejects_bad_schema() {
        let json = sample_fleet_json().replace("kiln.mantle-cas-peers.v1", "kiln.mantle-cas-peers.v2");
        let err = parse_fleet_cas_peers_json(json.as_bytes()).expect_err("bad schema must fail");
        assert_eq!(err, FleetPeerError::InvalidSchema("kiln.mantle-cas-peers.v2".to_string()));
    }

    #[test]
    fn negative_rejects_nix_store_prefix() {
        let json = sample_fleet_json().replace("/mantle/store", "/nix/store");
        let err = parse_fleet_cas_peers_json(json.as_bytes()).expect_err("nix store prefix must fail");
        assert_eq!(err, FleetPeerError::InvalidStorePrefix("/nix/store".to_string()));
    }

    #[test]
    fn negative_rejects_empty_peer_list() {
        let json = r#"{
            "schema": "kiln.mantle-cas-peers.v1",
            "store_prefix": "/mantle/store",
            "transport": "tailscale-only",
            "peers": []
        }"#;
        let err = parse_fleet_cas_peers_json(json.as_bytes()).expect_err("empty peer list must fail");
        assert_eq!(err, FleetPeerError::EmptyPeerList);
    }

    #[test]
    fn negative_rejects_duplicate_host() {
        let json = r#"{
            "schema": "kiln.mantle-cas-peers.v1",
            "store_prefix": "/mantle/store",
            "transport": "tailscale-only",
            "peers": [
                {
                    "host": "aspen3",
                    "address": "100.108.13.4",
                    "cache_endpoint": "http://100.108.13.4:8788",
                    "role": "builder",
                    "capabilities": [],
                    "transport": "tailscale-only"
                },
                {
                    "host": "aspen3",
                    "address": "100.108.13.5",
                    "cache_endpoint": "http://100.108.13.5:8788",
                    "role": "builder",
                    "capabilities": [],
                    "transport": "tailscale-only"
                }
            ]
        }"#;
        let err = parse_fleet_cas_peers_json(json.as_bytes()).expect_err("duplicate host must fail");
        assert_eq!(err, FleetPeerError::DuplicateHost("aspen3".to_string()));
    }

    #[test]
    fn negative_rejects_invalid_endpoint_urls_and_path_traversal() {
        for bad_endpoint in [
            "ftp://100.110.43.11:8788",
            "http://100.110.43.11:0",
            "http://100.110.43.11:99999",
            "http://100.110.43.11:abc",
            "http://100.110.43.11:8788/cas/../etc/passwd",
            "http://100.110.43.11:8788/%2e%2e/secret",
            "http://100.110.43.11:8788//double-slash",
            "http://user@100.110.43.11:8788",
            "http://100.108.13.4:8788", // IP mismatch with peer.address 100.110.43.11
            "http://britton-desktop:8788",
        ] {
            let json = format!(
                r#"{{
                    "schema": "kiln.mantle-cas-peers.v1",
                    "store_prefix": "/mantle/store",
                    "transport": "tailscale-only",
                    "peers": [{{
                        "host": "britton-desktop",
                        "address": "100.110.43.11",
                        "cache_endpoint": "{bad_endpoint}",
                        "role": "coordinator",
                        "capabilities": [],
                        "transport": "tailscale-only"
                    }}]
                }}"#
            );
            let err = parse_fleet_cas_peers_json(json.as_bytes()).expect_err("malformed endpoint URL must be rejected");
            assert_eq!(err, FleetPeerError::InvalidEndpointUrl(bad_endpoint.to_string()));
        }
    }

    #[test]
    fn negative_rejects_over_bound_peer_list() {
        let mut peers = Vec::with_capacity(MAX_FLEET_CAS_PEERS + 1);
        for index in 0..=MAX_FLEET_CAS_PEERS {
            let third_octet = (index / 254) as u8;
            let fourth_octet = ((index % 254) + 1) as u8;
            let ip = format!("100.64.{third_octet}.{fourth_octet}");
            peers.push(FleetCasPeer {
                host: format!("peer-{index:03}"),
                address: ip.clone(),
                cache_endpoint: format!("http://{ip}:8788"),
                role: "builder".to_string(),
                capabilities: Vec::new(),
                transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                iroh_port: None,
            });
        }
        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
            peers,
        };
        let bytes = serde_json::to_vec(&manifest).expect("serialize over-bound manifest");
        let err = parse_fleet_cas_peers_json(&bytes).expect_err("over-bound peer list must fail");
        assert_eq!(err, FleetPeerError::OverBound {
            count: MAX_FLEET_CAS_PEERS + 1,
            max: MAX_FLEET_CAS_PEERS,
        });
    }

    #[test]
    fn negative_rejects_unsupported_transport() {
        let json = sample_fleet_json().replace("\"tailscale-only\"", "\"public-internet\"");
        let err = parse_fleet_cas_peers_json(json.as_bytes()).expect_err("non-tailscale transport must fail");
        assert_eq!(err, FleetPeerError::UnsupportedTransport("public-internet".to_string()));
    }

    #[test]
    fn positive_iroh_only_accepts_tailscale_loopback_and_hex_addresses_with_optional_port() {
        let iroh_hex_a = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let iroh_hex_b = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let iroh_hex_c = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let json = format!(
            r#"{{
                "schema": "kiln.mantle-cas-peers.v1",
                "store_prefix": "/mantle/store",
                "transport": "iroh-only",
                "peers": [
                    {{
                        "host": "aspen-tailscale",
                        "address": "100.110.43.11",
                        "cache_endpoint": "iroh://{iroh_hex_a}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }},
                    {{
                        "host": "local-loopback",
                        "address": "127.0.0.1",
                        "cache_endpoint": "iroh://{iroh_hex_b}",
                        "role": "local",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only"
                    }},
                    {{
                        "host": "legacy-hex",
                        "address": "{iroh_hex_c}",
                        "cache_endpoint": "iroh://{iroh_hex_c}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only"
                    }}
                ]
            }}"#
        );
        let manifest = parse_fleet_cas_peers_json(json.as_bytes())
            .expect("iroh-only manifest with Tailscale IPv4, loopback, and hex addresses must parse");
        assert_eq!(manifest.peers.len(), 3);
        assert_eq!(manifest.peers[0].iroh_port, Some(7781));
        assert_eq!(manifest.peers[1].iroh_port, None);
        assert_eq!(manifest.peers[2].iroh_port, None);
    }

    #[test]
    fn positive_and_negative_private_iroh_ipv4_predicate() {
        for allowed in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(100, 110, 43, 11),
            Ipv4Addr::new(100, 127, 255, 254),
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(10, 10, 10, 1),
            Ipv4Addr::new(10, 255, 255, 254),
            Ipv4Addr::new(172, 16, 0, 1),
            Ipv4Addr::new(172, 31, 255, 254),
            Ipv4Addr::new(192, 168, 0, 1),
            Ipv4Addr::new(192, 168, 1, 252),
            Ipv4Addr::new(192, 168, 255, 254),
        ] {
            assert!(is_allowed_private_iroh_ipv4(allowed), "expected {allowed} to be allowed for Iroh");
        }

        // RFC 1918 LAN IPs must remain rejected for plain HTTP Tailscale-only predicate.
        for lan_ip in [
            Ipv4Addr::new(10, 10, 10, 1),
            Ipv4Addr::new(172, 16, 0, 1),
            Ipv4Addr::new(192, 168, 1, 252),
        ] {
            assert!(
                !is_allowed_tailscale_ipv4(lan_ip),
                "plain HTTP Tailscale predicate must still reject RFC1918 LAN IP {lan_ip}"
            );
        }

        for rejected in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(1, 1, 1, 1),
            Ipv4Addr::new(169, 254, 1, 1),
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(127, 0, 0, 2),
            Ipv4Addr::new(100, 63, 255, 255),
            Ipv4Addr::new(100, 128, 0, 0),
            Ipv4Addr::new(172, 15, 255, 255),
            Ipv4Addr::new(172, 32, 0, 0),
            Ipv4Addr::new(192, 167, 255, 255),
            Ipv4Addr::new(192, 169, 0, 1),
        ] {
            assert!(!is_allowed_private_iroh_ipv4(rejected), "expected {rejected} to be rejected for Iroh");
            assert!(!is_allowed_tailscale_ipv4(rejected), "expected {rejected} to be rejected for Tailscale");
        }
    }

    #[test]
    fn positive_iroh_only_and_dual_stack_accept_rfc1918_lan_addresses() {
        let iroh_hex_a = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let iroh_hex_b = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let iroh_hex_c = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let iroh_only_json = format!(
            r#"{{
                "schema": "kiln.mantle-cas-peers.v1",
                "store_prefix": "/mantle/store",
                "transport": "iroh-only",
                "peers": [
                    {{
                        "host": "lan-192",
                        "address": "192.168.1.252",
                        "cache_endpoint": "iroh://{iroh_hex_a}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }},
                    {{
                        "host": "lan-10",
                        "address": "10.10.10.1",
                        "cache_endpoint": "iroh://{iroh_hex_b}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }},
                    {{
                        "host": "lan-172",
                        "address": "172.16.0.1",
                        "cache_endpoint": "iroh://{iroh_hex_c}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only"
                    }}
                ]
            }}"#
        );
        let manifest = parse_fleet_cas_peers_json(iroh_only_json.as_bytes())
            .expect("iroh-only manifest with RFC1918 LAN IPv4 peers must parse");
        assert_eq!(manifest.peers.len(), 3);

        // Dual-stack manifest accepts RFC1918 LAN for iroh:// peer while http:// peer uses Tailscale.
        let dual_stack_json = format!(
            r#"{{
                "schema": "kiln.mantle-cas-peers.v1",
                "store_prefix": "/mantle/store",
                "transport": "dual-stack",
                "peers": [
                    {{
                        "host": "lan-iroh",
                        "address": "192.168.1.252",
                        "cache_endpoint": "iroh://{iroh_hex_a}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }},
                    {{
                        "host": "tailnet-http",
                        "address": "100.110.43.11",
                        "cache_endpoint": "http://100.110.43.11:7780",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "tailscale-only"
                    }}
                ]
            }}"#
        );
        let dual_manifest = parse_fleet_cas_peers_json(dual_stack_json.as_bytes())
            .expect("dual-stack manifest with RFC1918 iroh:// peer must parse");
        assert_eq!(dual_manifest.peers.len(), 2);

        // Dual-stack manifest STILL rejects RFC1918 LAN for plain http:// peer.
        let bad_dual_http = r#"{
            "schema": "kiln.mantle-cas-peers.v1",
            "store_prefix": "/mantle/store",
            "transport": "dual-stack",
            "peers": [{
                "host": "lan-http-rogue",
                "address": "192.168.1.252",
                "cache_endpoint": "http://192.168.1.252:7780",
                "role": "builder",
                "capabilities": ["cas-read"],
                "transport": "dual-stack"
            }]
        }"#;
        let err = parse_fleet_cas_peers_json(bad_dual_http.as_bytes())
            .expect_err("dual-stack http:// peer must still reject RFC1918 LAN IP");
        assert_eq!(err, FleetPeerError::NonTailscaleAddress("192.168.1.252".to_string()));
    }

    #[test]
    fn negative_iroh_only_rejects_non_private_addresses_and_zero_iroh_port() {
        let iroh_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        for bad_addr in [
            "0.0.0.0",
            "8.8.8.8",
            "1.1.1.1",
            "169.254.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "127.0.0.2",
            "172.32.0.1",
        ] {
            let json = format!(
                r#"{{
                    "schema": "kiln.mantle-cas-peers.v1",
                    "store_prefix": "/mantle/store",
                    "transport": "iroh-only",
                    "peers": [{{
                        "host": "rogue-iroh",
                        "address": "{bad_addr}",
                        "cache_endpoint": "iroh://{iroh_hex}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }}]
                }}"#
            );
            let err = parse_fleet_cas_peers_json(json.as_bytes())
                .expect_err("iroh-only peer must reject non-private/public/link-local/wildcard address");
            assert_eq!(err, FleetPeerError::NonTailscaleAddress(bad_addr.to_string()));
        }

        let zero_port_json = format!(
            r#"{{
                "schema": "kiln.mantle-cas-peers.v1",
                "store_prefix": "/mantle/store",
                "transport": "iroh-only",
                "peers": [{{
                    "host": "zero-port-iroh",
                    "address": "100.110.43.11",
                    "cache_endpoint": "iroh://{iroh_hex}",
                    "role": "builder",
                    "capabilities": ["cas-read"],
                    "transport": "iroh-only",
                    "iroh_port": 0
                }}]
            }}"#
        );
        let err = parse_fleet_cas_peers_json(zero_port_json.as_bytes()).expect_err("iroh_port=0 must be rejected");
        assert_eq!(err, FleetPeerError::InvalidEndpointUrl("invalid-iroh-port:0".to_string()));
    }
}
