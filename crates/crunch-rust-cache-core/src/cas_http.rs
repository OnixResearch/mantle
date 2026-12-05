//! Pure FCIS wire protocol, Tailscale bind policy, BLAKE3 digest verification,
//! and peer lookup planning for the Mantle Tailscale-only HTTP CAS (`:7780`).
//!
//! This module is `#![no_std]` + `alloc` compatible and performs no filesystem,
//! clock, environment, or network I/O.

use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;
use core::net::Ipv4Addr;
use core::net::SocketAddr;
use core::net::SocketAddrV4;
use core::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::fleet_peers::FleetCasPeerManifest;
use crate::fleet_peers::is_allowed_tailscale_ipv4;
use crate::fleet_peers::rank_peers_for_host;

/// Default Tailscale-only HTTP CAS listener port.
pub const DEFAULT_CAS_HTTP_PORT: u16 = 7780;

/// Health endpoint path.
pub const CAS_HEALTH_PATH: &str = "/v1/cas/health";

/// Object endpoint path prefix.
pub const CAS_OBJECTS_PREFIX: &str = "/v1/cas/objects/";

/// Maximum allowed CAS object payload size (64 MiB).
pub const MAX_CAS_OBJECT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum HTTP/1.1 request/response header block size.
pub const MAX_HTTP_HEADER_BYTES: usize = 8_192;

/// Maximum HTTP/1.1 request line length.
pub const MAX_HTTP_REQUEST_LINE_BYTES: usize = 1_024;

/// Number of leading hex characters used for directory sharding (`<aa>/<64-hex>`).
pub const CAS_OBJECT_SHARD_LEN: usize = 2;

const DEFAULT_HTTP_PORT: u16 = 80;

/// Validated 64-character lowercase hexadecimal BLAKE3 object identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CasObjectId(String);

impl CasObjectId {
    /// Parse and strictly validate a 64-character lowercase hexadecimal BLAKE3 digest.
    pub fn parse(raw: &str) -> Result<Self, CasHttpError> {
        let is_valid = raw.len() == BLAKE3_HEX_CHARS
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
        if !is_valid {
            return Err(CasHttpError::InvalidObjectId(raw.to_string()));
        }
        assert_eq!(raw.len(), BLAKE3_HEX_CHARS);
        assert!(raw.bytes().all(|byte| !byte.is_ascii_uppercase()));
        Ok(Self(raw.to_string()))
    }

    /// Compute the canonical BLAKE3 `CasObjectId` for raw object bytes.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let hex = blake3::hash(bytes).to_hex().to_string();
        assert_eq!(hex.len(), BLAKE3_HEX_CHARS);
        assert!(hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
        Self(hex)
    }

    /// Return the validated 64-character lowercase hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        assert_eq!(self.0.len(), BLAKE3_HEX_CHARS);
        &self.0
    }

    /// Return the 2-character shard prefix (`<aa>`) for `<store>/objects/<aa>/<64-hex>`.
    #[must_use]
    pub fn shard_prefix(&self) -> &str {
        assert!(self.0.len() >= CAS_OBJECT_SHARD_LEN);
        &self.0[..CAS_OBJECT_SHARD_LEN]
    }

    /// Return the canonical HTTP object path (`/v1/cas/objects/<64-hex>`).
    #[must_use]
    pub fn object_path(&self) -> String {
        format!("{CAS_OBJECTS_PREFIX}{}", self.0)
    }
}

impl AsRef<str> for CasObjectId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for CasObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for CasObjectId {
    type Err = CasHttpError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for CasObjectId {
    type Error = CasHttpError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<CasObjectId> for String {
    fn from(id: CasObjectId) -> Self {
        id.0
    }
}

/// Pure parsed CAS HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasRequest {
    Health,
    GetObject(CasObjectId),
    PutObject(CasObjectId),
}

/// Pure CAS HTTP response model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasResponse {
    HealthOk,
    ObjectFound { id: CasObjectId, body: Vec<u8> },
    ObjectStored { id: CasObjectId, bytes_written: usize },
    Error(CasHttpError),
}

impl CasResponse {
    /// HTTP status code for this response.
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::HealthOk | Self::ObjectFound { .. } | Self::ObjectStored { .. } => 200,
            Self::Error(error) => error.status_code(),
        }
    }

    /// HTTP reason phrase for this response.
    #[must_use]
    pub const fn reason_phrase(&self) -> &'static str {
        match self {
            Self::HealthOk | Self::ObjectFound { .. } | Self::ObjectStored { .. } => "OK",
            Self::Error(error) => error.reason_phrase(),
        }
    }

    /// HTTP `Content-Type` header value for this response.
    #[must_use]
    pub const fn content_type(&self) -> &'static str {
        match self {
            Self::HealthOk | Self::ObjectStored { .. } | Self::Error(_) => "application/json",
            Self::ObjectFound { .. } => "application/octet-stream",
        }
    }
}

/// Fail-closed CAS HTTP protocol and policy errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasHttpError {
    InvalidObjectId(String),
    DigestMismatch { expected: String, actual: String },
    PayloadTooLarge { size: usize, max: usize },
    NonTailscaleBind(String),
    MethodNotAllowed(String),
    NotFound(String),
    MalformedRequest(String),
}

impl CasHttpError {
    /// HTTP status code corresponding to this error.
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::InvalidObjectId(_) | Self::DigestMismatch { .. } | Self::MalformedRequest(_) => 400,
            Self::NonTailscaleBind(_) => 403,
            Self::NotFound(_) => 404,
            Self::MethodNotAllowed(_) => 405,
            Self::PayloadTooLarge { .. } => 413,
        }
    }

    /// HTTP reason phrase corresponding to this error.
    #[must_use]
    pub const fn reason_phrase(&self) -> &'static str {
        match self {
            Self::InvalidObjectId(_) | Self::DigestMismatch { .. } | Self::MalformedRequest(_) => "Bad Request",
            Self::NonTailscaleBind(_) => "Forbidden",
            Self::NotFound(_) => "Not Found",
            Self::MethodNotAllowed(_) => "Method Not Allowed",
            Self::PayloadTooLarge { .. } => "Payload Too Large",
        }
    }

    /// Stable machine-readable error code.
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidObjectId(_) => "invalid-object-id",
            Self::DigestMismatch { .. } => "digest-mismatch",
            Self::PayloadTooLarge { .. } => "payload-too-large",
            Self::NonTailscaleBind(_) => "non-tailscale-bind",
            Self::MethodNotAllowed(_) => "method-not-allowed",
            Self::NotFound(_) => "not-found",
            Self::MalformedRequest(_) => "malformed-request",
        }
    }
}

impl fmt::Display for CasHttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidObjectId(raw) => write!(formatter, "cas-http-invalid-object-id:{raw}"),
            Self::DigestMismatch { expected, actual } => {
                write!(formatter, "cas-http-digest-mismatch:expected={expected}:actual={actual}")
            }
            Self::PayloadTooLarge { size, max } => {
                write!(formatter, "cas-http-payload-too-large:{size}>{max}")
            }
            Self::NonTailscaleBind(addr) => write!(formatter, "cas-http-non-tailscale-bind:{addr}"),
            Self::MethodNotAllowed(method) => write!(formatter, "cas-http-method-not-allowed:{method}"),
            Self::NotFound(target) => write!(formatter, "cas-http-not-found:{target}"),
            Self::MalformedRequest(detail) => write!(formatter, "cas-http-malformed-request:{detail}"),
        }
    }
}

impl Error for CasHttpError {}

/// Validate that a listener or peer bind address is strictly within Tailscale
/// CGNAT (`100.64.0.0/10`) or IPv4 loopback (`127.0.0.1`).
///
/// Refuses `0.0.0.0`, public IPs, RFC1918 LAN IPs, and IPv6 addresses fail-closed.
pub fn validate_cas_bind_addr(addr: SocketAddr) -> Result<SocketAddrV4, CasHttpError> {
    match addr {
        SocketAddr::V4(v4) => {
            if !is_allowed_tailscale_ipv4(*v4.ip()) {
                return Err(CasHttpError::NonTailscaleBind(addr.to_string()));
            }
            assert!(is_allowed_tailscale_ipv4(*v4.ip()));
            Ok(v4)
        }
        SocketAddr::V6(_) => Err(CasHttpError::NonTailscaleBind(addr.to_string())),
    }
}

/// Parse a socket address string and enforce `validate_cas_bind_addr`.
pub fn parse_cas_bind_addr(raw: &str) -> Result<SocketAddrV4, CasHttpError> {
    let addr = SocketAddr::from_str(raw).map_err(|_| CasHttpError::NonTailscaleBind(raw.to_string()))?;
    validate_cas_bind_addr(addr)
}

/// Enforce the bounded payload size limit (`MAX_CAS_OBJECT_BYTES`).
pub fn validate_payload_size(size: usize) -> Result<(), CasHttpError> {
    if size > MAX_CAS_OBJECT_BYTES {
        return Err(CasHttpError::PayloadTooLarge {
            size,
            max: MAX_CAS_OBJECT_BYTES,
        });
    }
    assert!(size <= MAX_CAS_OBJECT_BYTES);
    Ok(())
}

/// Verify that `bytes` hashes to `id` under BLAKE3, failing closed on any 1-bit mismatch.
pub fn verify_object_digest(id: &CasObjectId, bytes: &[u8]) -> Result<(), CasHttpError> {
    let actual = blake3::hash(bytes).to_hex().to_string();
    if actual != id.as_str() {
        return Err(CasHttpError::DigestMismatch {
            expected: id.as_str().to_string(),
            actual,
        });
    }
    assert_eq!(actual, id.as_str());
    Ok(())
}

/// Parse an HTTP/1.x request line (`METHOD PATH HTTP/1.1`) into a typed `CasRequest`.
pub fn parse_cas_request_line(line: &str) -> Result<CasRequest, CasHttpError> {
    if line.is_empty() || line.len() > MAX_HTTP_REQUEST_LINE_BYTES {
        return Err(CasHttpError::MalformedRequest("request-line-length".to_string()));
    }
    let mut parts = line.split(' ');
    let Some(method) = parts.next() else {
        return Err(CasHttpError::MalformedRequest("missing-method".to_string()));
    };
    let Some(path) = parts.next() else {
        return Err(CasHttpError::MalformedRequest("missing-path".to_string()));
    };
    let Some(version) = parts.next() else {
        return Err(CasHttpError::MalformedRequest("missing-http-version".to_string()));
    };
    if parts.next().is_some() {
        return Err(CasHttpError::MalformedRequest("extra-request-line-tokens".to_string()));
    }
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(CasHttpError::MalformedRequest(format!("unsupported-version:{version}")));
    }
    parse_cas_request(method, path)
}

/// Parse an HTTP method and target path into a typed `CasRequest`.
pub fn parse_cas_request(method: &str, path: &str) -> Result<CasRequest, CasHttpError> {
    if path.is_empty()
        || !path.starts_with('/')
        || path.contains('?')
        || path.contains('#')
        || path.contains('\\')
        || path.contains("..")
    {
        return Err(CasHttpError::MalformedRequest(format!("invalid-path:{path}")));
    }

    if path == CAS_HEALTH_PATH {
        return match method {
            "GET" => Ok(CasRequest::Health),
            other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
        };
    }

    if let Some(raw_id) = path.strip_prefix(CAS_OBJECTS_PREFIX) {
        if raw_id.contains('/') {
            return Err(CasHttpError::InvalidObjectId(raw_id.to_string()));
        }
        let id = CasObjectId::parse(raw_id)?;
        return match method {
            "GET" => Ok(CasRequest::GetObject(id)),
            "PUT" => Ok(CasRequest::PutObject(id)),
            other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
        };
    }

    Err(CasHttpError::NotFound(path.to_string()))
}

/// Parse a Tailscale HTTP peer endpoint (`http://<ip>[:port][/prefix]`) into a
/// validated `SocketAddrV4` and normalized path prefix (without trailing slash).
pub fn parse_peer_http_endpoint(endpoint: &str) -> Result<(SocketAddrV4, String), CasHttpError> {
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return Err(CasHttpError::MalformedRequest(format!("unsupported-peer-scheme:{endpoint}")));
    };
    let (authority, prefix) = match rest.split_once('/') {
        Some((authority, path)) => {
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() {
                (authority, String::new())
            } else {
                (authority, format!("/{trimmed}"))
            }
        }
        None => (rest, String::new()),
    };

    let (host_str, port) = match authority.split_once(':') {
        Some((host, port_str)) => {
            let parsed = port_str
                .parse::<u16>()
                .map_err(|_| CasHttpError::MalformedRequest(format!("invalid-peer-port:{endpoint}")))?;
            if parsed == 0 {
                return Err(CasHttpError::MalformedRequest(format!("zero-peer-port:{endpoint}")));
            }
            (host, parsed)
        }
        None => (authority, DEFAULT_HTTP_PORT),
    };

    let ip = Ipv4Addr::from_str(host_str)
        .map_err(|_| CasHttpError::NonTailscaleBind(host_str.to_string()))?;
    let addr = validate_cas_bind_addr(SocketAddr::V4(SocketAddrV4::new(ip, port)))?;
    assert!(addr.port() > 0);
    Ok((addr, prefix))
}

/// One ranked remote peer target in a `CasPeerLookupPlan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasPeerTarget {
    pub host: String,
    pub address: String,
    pub cache_endpoint: String,
    pub object_url: String,
}

/// Ordered read-through peer lookup plan for a single `CasObjectId`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasPeerLookupPlan {
    pub object_id: CasObjectId,
    pub local_host: String,
    pub targets: Vec<CasPeerTarget>,
}

impl CasPeerLookupPlan {
    /// Build a deterministic ordered read-through lookup plan from a validated
    /// `FleetCasPeerManifest` via `fleet_peers::rank_peers_for_host`.
    #[must_use]
    pub fn from_manifest(
        manifest: &FleetCasPeerManifest,
        local_host: &str,
        required_capability: Option<&str>,
        object_id: CasObjectId,
    ) -> Self {
        let ranked = rank_peers_for_host(manifest, local_host, required_capability);
        let mut targets = Vec::with_capacity(ranked.len());
        let object_path = object_id.object_path();
        for peer in ranked {
            let base = peer.cache_endpoint.trim_end_matches('/');
            targets.push(CasPeerTarget {
                host: peer.host.clone(),
                address: peer.address.clone(),
                cache_endpoint: peer.cache_endpoint.clone(),
                object_url: format!("{base}{object_path}"),
            });
        }
        assert!(targets.iter().all(|target| target.host != local_host));
        assert!(targets.len() <= manifest.peers.len());
        Self {
            object_id,
            local_host: local_host.to_string(),
            targets,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_peers::parse_fleet_cas_peers_json;

    #[test]
    fn positive_object_id_and_digest_verification() {
        let payload = b"mantle-cas-http-pure-core-test-payload";
        let id = CasObjectId::from_bytes(payload);
        assert_eq!(id.as_str().len(), BLAKE3_HEX_CHARS);
        assert_eq!(id.shard_prefix().len(), CAS_OBJECT_SHARD_LEN);
        assert_eq!(id.object_path(), format!("/v1/cas/objects/{id}"));
        verify_object_digest(&id, payload).expect("matching payload must verify");
    }

    #[test]
    fn negative_object_id_rejects_invalid_formats() {
        let valid = CasObjectId::from_bytes(b"ok");
        for bad in [
            "",
            "abc",
            &valid.as_str().to_ascii_uppercase(),
            &format!("{}0", valid.as_str()),
            &valid.as_str().replacen(|_: char| true, "g", 1),
        ] {
            let err = CasObjectId::parse(bad).expect_err("invalid object id must fail");
            assert_eq!(err, CasHttpError::InvalidObjectId(bad.to_string()));
            assert_eq!(err.status_code(), 400);
        }
    }

    #[test]
    fn negative_digest_mismatch_fails_closed_on_single_bit_flip() {
        let mut payload = b"mantle-cas-deterministic-bytes".to_vec();
        let id = CasObjectId::from_bytes(&payload);
        payload[0] ^= 0x01;
        let err = verify_object_digest(&id, &payload).expect_err("1-bit flip must fail closed");
        assert!(matches!(err, CasHttpError::DigestMismatch { .. }));
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.error_code(), "digest-mismatch");
    }

    #[test]
    fn positive_and_negative_bind_addr_validation() {
        for good in ["127.0.0.1:0", "127.0.0.1:7780", "100.64.0.1:7780", "100.110.43.11:7780", "100.127.255.254:7780"] {
            let parsed = parse_cas_bind_addr(good).expect("Tailscale CGNAT or loopback must be allowed");
            assert_eq!(parsed.to_string(), good);
        }

        for bad in [
            "0.0.0.0:7780",
            "8.8.8.8:7780",
            "192.168.1.10:7780",
            "10.0.0.5:7780",
            "100.63.255.255:7780",
            "100.128.0.0:7780",
            "127.0.0.2:7780",
            "[::]:7780",
            "[::1]:7780",
            "not-an-addr",
        ] {
            let err = parse_cas_bind_addr(bad).expect_err("non-Tailscale bind addr must fail closed");
            assert!(matches!(err, CasHttpError::NonTailscaleBind(_)));
            assert_eq!(err.status_code(), 403);
        }
    }

    #[test]
    fn positive_and_negative_request_line_parsing() {
        let id = CasObjectId::from_bytes(b"hello-cas");
        assert_eq!(
            parse_cas_request_line("GET /v1/cas/health HTTP/1.1").expect("health request"),
            CasRequest::Health
        );
        assert_eq!(
            parse_cas_request_line(&format!("GET /v1/cas/objects/{id} HTTP/1.1")).expect("get object"),
            CasRequest::GetObject(id.clone())
        );
        assert_eq!(
            parse_cas_request_line(&format!("PUT /v1/cas/objects/{id} HTTP/1.1")).expect("put object"),
            CasRequest::PutObject(id.clone())
        );

        assert_eq!(
            parse_cas_request_line("POST /v1/cas/health HTTP/1.1").expect_err("POST health rejected"),
            CasHttpError::MethodNotAllowed("POST".to_string())
        );
        assert_eq!(
            parse_cas_request_line(&format!("DELETE /v1/cas/objects/{id} HTTP/1.1")).expect_err("DELETE rejected"),
            CasHttpError::MethodNotAllowed("DELETE".to_string())
        );
        assert_eq!(
            parse_cas_request_line("GET /v1/cas/unknown HTTP/1.1").expect_err("unknown path rejected"),
            CasHttpError::NotFound("/v1/cas/unknown".to_string())
        );
        assert!(matches!(
            parse_cas_request_line("GET /v1/cas/objects/../secret HTTP/1.1").expect_err("traversal rejected"),
            CasHttpError::MalformedRequest(_)
        ));
        assert!(matches!(
            parse_cas_request_line("GET /v1/cas/health HTTP/2.0").expect_err("HTTP/2 rejected"),
            CasHttpError::MalformedRequest(_)
        ));
    }

    #[test]
    fn negative_payload_too_large_rejected() {
        validate_payload_size(MAX_CAS_OBJECT_BYTES).expect("exact limit must pass");
        let err = validate_payload_size(MAX_CAS_OBJECT_BYTES + 1).expect_err("over limit must fail");
        assert_eq!(
            err,
            CasHttpError::PayloadTooLarge {
                size: MAX_CAS_OBJECT_BYTES + 1,
                max: MAX_CAS_OBJECT_BYTES,
            }
        );
        assert_eq!(err.status_code(), 413);
    }

    #[test]
    fn positive_peer_lookup_plan_follows_deterministic_ranking() {
        let json = r#"{
            "schema": "kiln.mantle-cas-peers.v1",
            "store_prefix": "/mantle/store",
            "transport": "tailscale-only",
            "peers": [
                {
                    "host": "britton-desktop",
                    "address": "100.110.43.11",
                    "cache_endpoint": "http://100.110.43.11:7780",
                    "role": "coordinator",
                    "capabilities": ["x86_64-linux", "cas-read", "cas-write"],
                    "transport": "tailscale-only"
                },
                {
                    "host": "aspen3",
                    "address": "100.108.13.4",
                    "cache_endpoint": "http://100.108.13.4:7780",
                    "role": "builder",
                    "capabilities": ["x86_64-linux", "gpu", "cas-read"],
                    "transport": "tailscale-only"
                },
                {
                    "host": "aspen1",
                    "address": "100.100.103.95",
                    "cache_endpoint": "http://100.100.103.95:7780",
                    "role": "builder",
                    "capabilities": ["x86_64-linux", "cas-read"],
                    "transport": "tailscale-only"
                }
            ]
        }"#;
        let manifest = parse_fleet_cas_peers_json(json.as_bytes()).expect("valid manifest");
        let id = CasObjectId::from_bytes(b"rlib-artifact");
        let plan = CasPeerLookupPlan::from_manifest(&manifest, "britton-desktop", Some("gpu"), id.clone());

        assert_eq!(plan.local_host, "britton-desktop");
        assert_eq!(plan.object_id, id);
        let hosts: Vec<&str> = plan.targets.iter().map(|target| target.host.as_str()).collect();
        assert_eq!(hosts, vec!["aspen3", "aspen1"]);
        assert_eq!(
            plan.targets[0].object_url,
            format!("http://100.108.13.4:7780/v1/cas/objects/{id}")
        );
    }
}
