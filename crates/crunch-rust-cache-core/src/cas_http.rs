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
use core::time::Duration;

use data_encoding::BASE64;
use data_encoding::HEXLOWER;
use ed25519_dalek::Signature;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::build_singularity::MAX_INLINE_QUIC_PAYLOAD_BYTES;
use crate::fleet_peers::FleetCasPeerManifest;
use crate::fleet_peers::is_allowed_private_iroh_ipv4;
use crate::fleet_peers::is_allowed_tailscale_ipv4;
use crate::fleet_peers::rank_peers_for_host;
use crate::sealed_crate_name::SafeCrateName;

/// Default Tailscale-only HTTP CAS listener port.
pub const DEFAULT_CAS_HTTP_PORT: u16 = 7780;

/// Default private LAN / Tailscale / loopback UDP port for Iroh QUIC CAS (`/onix/mantle-cas/1`).
pub const DEFAULT_CAS_IROH_PORT: u16 = 7781;

/// Health endpoint path.
pub const CAS_HEALTH_PATH: &str = "/v1/cas/health";

/// Versioned Prometheus metrics endpoint path.
pub const CAS_METRICS_PATH: &str = "/v1/cas/metrics";

/// Standard Prometheus metrics endpoint path.
pub const PROMETHEUS_METRICS_PATH: &str = "/metrics";

/// Object endpoint path prefix.
pub const CAS_OBJECTS_PREFIX: &str = "/v1/cas/objects/";

/// 0-RTT inline QUIC remote `rustc` execution endpoint path (`POST /v1/exec/rustc`).
pub const EXEC_RUSTC_PATH: &str = "/v1/exec/rustc";

/// Canonical domain-separation prefix for Ed25519 remote execution attestations.
pub const REMOTE_EXEC_ATTESTATION_DOMAIN: &str = "mantle.remote-exec-attestation.v1";

/// Maximum number of inline source files permitted in a single [`RemoteRustcRequest`].
pub const MAX_REMOTE_RUSTC_SOURCE_FILES: usize = 256;

/// Maximum number of CAS-referenced dependency `.rlib` entries in a [`RemoteRustcRequest`].
pub const MAX_REMOTE_RUSTC_DEPS: usize = 128;

/// Shared P2P Rust cache canonical prefix.
pub const SHARED_RUST_V1_PREFIX: &str = "/mantle-rust-shared-v1/";

/// Shared Rust cache HTTP client protocol directory prefix (`HttpRustResultSource` default root).
pub const SHARED_RUST_UNIT_V1_PREFIX: &str = "/rust-unit-v1/";

/// Shared Rust cache combined prefix when `HttpRustResultSource` base URL ends with
/// `/mantle-rust-shared-v1`.
pub const SHARED_RUST_COMBINED_PREFIX: &str = "/mantle-rust-shared-v1/rust-unit-v1/";

/// Iroh ALPN identifier for Mantle peer CAS mesh transport.
pub const IROH_CAS_ALPN: &str = "/onix/mantle-cas/1";

/// Iroh ALPN identifier for Mantle peer FastCDC delta negotiation transport.
pub const IROH_DELTA_ALPN: &str = "/onix/mantle-delta/1";

/// Iroh URI scheme prefix (`iroh://<64-hex-lowercase>`).
pub const IROH_URI_SCHEME: &str = "iroh://";

/// Iroh Ed25519 endpoint ID length in bytes.
pub const IROH_ENDPOINT_ID_BYTES: usize = 32;

/// Iroh Ed25519 endpoint ID length in lowercase hex characters.
pub const IROH_ENDPOINT_ID_HEX_CHARS: usize = 64;

/// Prometheus text exposition `Content-Type` header value.
pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Maximum allowed CAS object payload size (64 MiB).
pub const MAX_CAS_OBJECT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum HTTP/1.1 request/response header block size.
pub const MAX_HTTP_HEADER_BYTES: usize = 8_192;

/// Maximum HTTP/1.1 request line length.
pub const MAX_HTTP_REQUEST_LINE_BYTES: usize = 1_024;

/// Number of leading hex characters used for directory sharding (`<aa>/<64-hex>`).
pub const CAS_OBJECT_SHARD_LEN: usize = 2;

/// Minimum permitted peer CAS connect / read-through timeout in milliseconds.
pub const MIN_PEER_CONNECT_TIMEOUT_MS: u64 = 100;

/// Maximum permitted peer CAS connect / read-through timeout in milliseconds.
pub const MAX_PEER_CONNECT_TIMEOUT_MS: u64 = 2_500;

/// Canonical default peer CAS connect / read-through timeout in milliseconds (`1500ms`).
pub const DEFAULT_PEER_CONNECT_TIMEOUT_MS: u64 = 1_500;

const DEFAULT_HTTP_PORT: u16 = 80;

/// Compile-time sealed witness guaranteeing a peer CAS connect / read-through timeout
/// is strictly bounded to `[100ms, 2500ms]`.
///
/// External callers cannot forge an unbounded timeout via struct literal construction,
/// `Default`, or `serde::Deserialize`:
///
/// ```compile_fail
/// use crunch_rust_cache_core::cas_http::BoundedPeerConnectTimeout;
/// let _forged = BoundedPeerConnectTimeout { millis: 60_000 };
/// ```
///
/// ```compile_fail
/// use crunch_rust_cache_core::cas_http::BoundedPeerConnectTimeout;
/// let _forged = BoundedPeerConnectTimeout::default();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct BoundedPeerConnectTimeout {
    millis: u64,
}

impl BoundedPeerConnectTimeout {
    /// Parse and admit a peer connect timeout in milliseconds, enforcing
    /// `100 <= millis <= 2500` fail-closed.
    pub fn parse_millis(millis: u64) -> Result<Self, CasHttpError> {
        if !(MIN_PEER_CONNECT_TIMEOUT_MS..=MAX_PEER_CONNECT_TIMEOUT_MS).contains(&millis) {
            return Err(CasHttpError::TransportPolicyRejected(format!(
                "peer-connect-timeout-out-of-bounds:{millis}:allowed={MIN_PEER_CONNECT_TIMEOUT_MS}..={MAX_PEER_CONNECT_TIMEOUT_MS}"
            )));
        }
        assert!(millis >= MIN_PEER_CONNECT_TIMEOUT_MS);
        assert!(millis <= MAX_PEER_CONNECT_TIMEOUT_MS);
        Ok(Self { millis })
    }

    /// Parse and admit a decimal millisecond string (e.g. from `MANTLE_CAS_PEER_TIMEOUT_MS`).
    pub fn parse_str(raw: &str) -> Result<Self, CasHttpError> {
        let trimmed = raw.trim();
        let millis = trimmed.parse::<u64>().map_err(|_| {
            CasHttpError::TransportPolicyRejected(format!("peer-connect-timeout-invalid-u64:{trimmed}"))
        })?;
        Self::parse_millis(millis)
    }

    /// Return the canonical bounded default peer connect timeout (`1500ms`).
    #[must_use]
    pub const fn canonical_default() -> Self {
        Self {
            millis: DEFAULT_PEER_CONNECT_TIMEOUT_MS,
        }
    }

    /// Return the validated timeout in milliseconds.
    #[must_use]
    pub const fn as_millis(&self) -> u64 {
        self.millis
    }

    /// Return the validated timeout as a [`Duration`].
    #[must_use]
    pub const fn as_duration(&self) -> Duration {
        Duration::from_millis(self.millis)
    }
}

/// Validated 64-character lowercase hexadecimal BLAKE3 object identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CasObjectId(String);

impl CasObjectId {
    /// Parse and strictly validate a 64-character lowercase hexadecimal BLAKE3 digest.
    pub fn parse(raw: &str) -> Result<Self, CasHttpError> {
        let is_valid = raw.len() == BLAKE3_HEX_CHARS
            && raw.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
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

/// Pure typed routes for shared P2P Rust compilation cache (`/mantle-rust-shared-v1/...`
/// and `/rust-unit-v1/...` spoken by `HttpRustResultSource`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedRustCasRoute {
    /// `GET .../actions/<action_digest>.json` -> `SharedSourceLookup` JSON.
    ActionLookup { action_id: CasObjectId },
    /// `GET|PUT .../actions/<action_digest>/<envelope_digest>.json` -> immutable candidate claim
    /// JSON.
    ActionCandidate {
        action_id: CasObjectId,
        envelope_id: CasObjectId,
    },
    /// `GET|PUT .../envelopes/<envelope_digest>.json` -> signed `SignedRustResultEnvelope` JSON.
    Envelope { envelope_id: CasObjectId },
    /// `GET|PUT .../objects/<object_digest>.nar` -> BLAKE3 content-addressed NAR bytes.
    Object { object_id: CasObjectId },
}

impl SharedRustCasRoute {
    /// Canonical wire path used for peer read-through over Iroh QUIC and HTTP.
    #[must_use]
    pub fn canonical_path(&self) -> String {
        match self {
            Self::ActionLookup { action_id } => format!("{SHARED_RUST_V1_PREFIX}actions/{action_id}.json"),
            Self::ActionCandidate { action_id, envelope_id } => {
                format!("{SHARED_RUST_V1_PREFIX}actions/{action_id}/{envelope_id}.json")
            }
            Self::Envelope { envelope_id } => format!("{SHARED_RUST_V1_PREFIX}envelopes/{envelope_id}.json"),
            Self::Object { object_id } => format!("{SHARED_RUST_V1_PREFIX}objects/{object_id}.nar"),
        }
    }

    /// HTTP `Content-Type` header for successful `GET` responses on this route.
    #[must_use]
    pub const fn content_type(&self) -> &'static str {
        match self {
            Self::ActionLookup { .. } | Self::ActionCandidate { .. } | Self::Envelope { .. } => "application/json",
            Self::Object { .. } => "application/octet-stream",
        }
    }
}

/// Fleet-wide keyed metadata namespaces backed by Verus-verified path-safe keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasKeyedNamespace {
    /// `/v1/cas/narinfo/<32-nixbase32>.json` — signed `cache.nixos.org` -> Aspen pull-through
    /// index.
    Narinfo,
    /// `/v1/cas/eval-cache/<64-hex>.json` — BLAKE3-verified Nix-eval cache envelope.
    EvalCache,
    /// `/v1/cas/rustc-cache/<64-hex>.json` — BLAKE3-verified `rustc-wrap` action -> object
    /// manifest.
    RustcCache,
    /// `/v1/cas/abi-meta/<64-hex>.json` — BLAKE3-verified Rust crate ABI early-cutoff digest
    /// record.
    AbiMeta,
    /// `/v1/cas/cdc-manifest/<64-hex>.json` — BLAKE3-verified FastCDC chunk manifest.
    CdcManifest,
    /// `/v1/cas/rmeta/<64-hex>.json` — BLAKE3-verified `.rmeta` pipeline metadata manifest.
    Rmeta,
}

impl CasKeyedNamespace {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Narinfo => "narinfo",
            Self::EvalCache => "eval-cache",
            Self::RustcCache => "rustc-cache",
            Self::AbiMeta => "abi-meta",
            Self::CdcManifest => "cdc-manifest",
            Self::Rmeta => "rmeta",
        }
    }

    #[must_use]
    pub const fn dir_name(self) -> &'static str {
        self.as_str()
    }

    #[must_use]
    pub fn validate_key(self, key: &str) -> bool {
        match self {
            Self::Narinfo => crate::sealed_store_hash::NixStoreHash32::parse(key).is_some(),
            Self::EvalCache | Self::RustcCache | Self::AbiMeta | Self::CdcManifest | Self::Rmeta => {
                crate::rising_tide::validate_hex_digest_64(key.as_bytes())
            }
        }
    }

    #[must_use]
    pub fn canonical_path(self, key: &str) -> String {
        format!("/v1/cas/{}/{key}.json", self.as_str())
    }
}

impl FromStr for CasKeyedNamespace {
    type Err = CasHttpError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "narinfo" => Ok(Self::Narinfo),
            "eval-cache" => Ok(Self::EvalCache),
            "rustc-cache" => Ok(Self::RustcCache),
            "abi-meta" => Ok(Self::AbiMeta),
            "cdc-manifest" => Ok(Self::CdcManifest),
            "rmeta" => Ok(Self::Rmeta),
            other => Err(CasHttpError::NotFound(format!("unknown-keyed-namespace:{other}"))),
        }
    }
}

/// Pure parsed CAS HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasRequest {
    Health,
    Metrics,
    GetObject(CasObjectId),
    PutObject(CasObjectId),
    GetSharedRust(SharedRustCasRoute),
    PutSharedRust(SharedRustCasRoute),
    GetKeyed { namespace: CasKeyedNamespace, key: String },
    PutKeyed { namespace: CasKeyedNamespace, key: String },
    ExecRustcAction,
}

/// Pure CAS HTTP response model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasResponse {
    HealthOk,
    MetricsText(String),
    ObjectFound { id: CasObjectId, body: Vec<u8> },
    ObjectStored { id: CasObjectId, bytes_written: usize },
    Error(CasHttpError),
}

impl CasResponse {
    /// HTTP status code for this response.
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::HealthOk | Self::MetricsText(_) | Self::ObjectFound { .. } | Self::ObjectStored { .. } => 200,
            Self::Error(error) => error.status_code(),
        }
    }

    /// HTTP reason phrase for this response.
    #[must_use]
    pub const fn reason_phrase(&self) -> &'static str {
        match self {
            Self::HealthOk | Self::MetricsText(_) | Self::ObjectFound { .. } | Self::ObjectStored { .. } => "OK",
            Self::Error(error) => error.reason_phrase(),
        }
    }

    /// HTTP `Content-Type` header value for this response.
    #[must_use]
    pub const fn content_type(&self) -> &'static str {
        match self {
            Self::HealthOk | Self::ObjectStored { .. } | Self::Error(_) => "application/json",
            Self::MetricsText(_) => PROMETHEUS_CONTENT_TYPE,
            Self::ObjectFound { .. } => "application/octet-stream",
        }
    }
}

/// Fail-closed CAS HTTP protocol and policy errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasHttpError {
    InvalidObjectId(String),
    InvalidIrohEndpoint(String),
    TransportPolicyRejected(String),
    DigestMismatch { expected: String, actual: String },
    PayloadTooLarge { size: usize, max: usize },
    NonTailscaleBind(String),
    MethodNotAllowed(String),
    NotFound(String),
    PreconditionFailed(String),
    MalformedRequest(String),
}

impl CasHttpError {
    /// HTTP status code corresponding to this error.
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::InvalidObjectId(_)
            | Self::InvalidIrohEndpoint(_)
            | Self::DigestMismatch { .. }
            | Self::MalformedRequest(_) => 400,
            Self::NonTailscaleBind(_) | Self::TransportPolicyRejected(_) => 403,
            Self::NotFound(_) => 404,
            Self::MethodNotAllowed(_) => 405,
            Self::PreconditionFailed(_) => 412,
            Self::PayloadTooLarge { .. } => 413,
        }
    }

    /// HTTP reason phrase corresponding to this error.
    #[must_use]
    pub const fn reason_phrase(&self) -> &'static str {
        match self {
            Self::InvalidObjectId(_)
            | Self::InvalidIrohEndpoint(_)
            | Self::DigestMismatch { .. }
            | Self::MalformedRequest(_) => "Bad Request",
            Self::NonTailscaleBind(_) | Self::TransportPolicyRejected(_) => "Forbidden",
            Self::NotFound(_) => "Not Found",
            Self::MethodNotAllowed(_) => "Method Not Allowed",
            Self::PreconditionFailed(_) => "Precondition Failed",
            Self::PayloadTooLarge { .. } => "Payload Too Large",
        }
    }

    /// Stable machine-readable error code.
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidObjectId(_) => "invalid-object-id",
            Self::InvalidIrohEndpoint(_) => "invalid-iroh-endpoint",
            Self::TransportPolicyRejected(_) => "transport-policy-rejected",
            Self::DigestMismatch { .. } => "digest-mismatch",
            Self::PayloadTooLarge { .. } => "payload-too-large",
            Self::NonTailscaleBind(_) => "non-tailscale-bind",
            Self::MethodNotAllowed(_) => "method-not-allowed",
            Self::NotFound(_) => "not-found",
            Self::PreconditionFailed(_) => "precondition-failed",
            Self::MalformedRequest(_) => "malformed-request",
        }
    }
}

impl fmt::Display for CasHttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidObjectId(raw) => write!(formatter, "cas-http-invalid-object-id:{raw}"),
            Self::InvalidIrohEndpoint(raw) => {
                write!(formatter, "cas-http-invalid-iroh-endpoint:{raw}")
            }
            Self::TransportPolicyRejected(detail) => {
                write!(formatter, "cas-http-transport-policy-rejected:{detail}")
            }
            Self::DigestMismatch { expected, actual } => {
                write!(formatter, "cas-http-digest-mismatch:expected={expected}:actual={actual}")
            }
            Self::PayloadTooLarge { size, max } => {
                write!(formatter, "cas-http-payload-too-large:{size}>{max}")
            }
            Self::NonTailscaleBind(addr) => write!(formatter, "cas-http-non-tailscale-bind:{addr}"),
            Self::MethodNotAllowed(method) => write!(formatter, "cas-http-method-not-allowed:{method}"),
            Self::NotFound(target) => write!(formatter, "cas-http-not-found:{target}"),
            Self::PreconditionFailed(target) => write!(formatter, "cas-http-precondition-failed:{target}"),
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

/// Validate that an Ed25519-pinned Iroh QUIC CAS listener or peer socket address
/// is strictly within IPv4 loopback (`127.0.0.1`), Tailscale CGNAT (`100.64.0.0/10`),
/// or RFC 1918 private LAN (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`).
///
/// Refuses `0.0.0.0`, public IPs, link-local, multicast, broadcast, and IPv6
/// addresses fail-closed.
pub fn validate_iroh_cas_bind_addr(addr: SocketAddr) -> Result<SocketAddrV4, CasHttpError> {
    match addr {
        SocketAddr::V4(v4) => {
            if !is_allowed_private_iroh_ipv4(*v4.ip()) {
                return Err(CasHttpError::NonTailscaleBind(addr.to_string()));
            }
            assert!(is_allowed_private_iroh_ipv4(*v4.ip()));
            Ok(v4)
        }
        SocketAddr::V6(_) => Err(CasHttpError::NonTailscaleBind(addr.to_string())),
    }
}

/// Parse a socket address string and enforce `validate_iroh_cas_bind_addr`.
pub fn parse_iroh_cas_bind_addr(raw: &str) -> Result<SocketAddrV4, CasHttpError> {
    let addr = SocketAddr::from_str(raw).map_err(|_| CasHttpError::NonTailscaleBind(raw.to_string()))?;
    validate_iroh_cas_bind_addr(addr)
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

    if path == CAS_METRICS_PATH || path == PROMETHEUS_METRICS_PATH {
        return match method {
            "GET" => Ok(CasRequest::Metrics),
            other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
        };
    }

    if path == EXEC_RUSTC_PATH {
        return match method {
            "POST" => Ok(CasRequest::ExecRustcAction),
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

    if let Some(shared_rest) = path
        .strip_prefix(SHARED_RUST_COMBINED_PREFIX)
        .or_else(|| path.strip_prefix(SHARED_RUST_V1_PREFIX))
        .or_else(|| path.strip_prefix(SHARED_RUST_UNIT_V1_PREFIX))
    {
        return parse_shared_rust_request(method, shared_rest);
    }

    if let Some(keyed) = parse_keyed_fleet_request(method, path) {
        return keyed;
    }

    Err(CasHttpError::NotFound(path.to_string()))
}

fn parse_keyed_fleet_request(method: &str, path: &str) -> Option<Result<CasRequest, CasHttpError>> {
    let rest = path.strip_prefix("/v1/cas/")?;
    let (ns_raw, key_with_ext) = rest.split_once('/')?;
    let namespace = CasKeyedNamespace::from_str(ns_raw).ok()?;
    let Some(raw_key) = key_with_ext.strip_suffix(".json") else {
        return Some(Err(CasHttpError::MalformedRequest(format!("invalid-{}-key:{key_with_ext}", namespace.as_str()))));
    };

    if !namespace.validate_key(raw_key) {
        return Some(Err(CasHttpError::InvalidObjectId(raw_key.to_string())));
    }
    let key = raw_key.to_string();
    Some(match method {
        "GET" => Ok(CasRequest::GetKeyed { namespace, key }),
        "PUT" => Ok(CasRequest::PutKeyed { namespace, key }),
        other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
    })
}

fn parse_shared_rust_request(method: &str, rest: &str) -> Result<CasRequest, CasHttpError> {
    if let Some(actions_rest) = rest.strip_prefix("actions/") {
        if let Some((action_raw, candidate_file)) = actions_rest.split_once('/') {
            if candidate_file.contains('/') {
                return Err(CasHttpError::InvalidObjectId(actions_rest.to_string()));
            }
            let Some(envelope_raw) = candidate_file.strip_suffix(".json") else {
                return Err(CasHttpError::NotFound(actions_rest.to_string()));
            };
            let action_id = CasObjectId::parse(action_raw)?;
            let envelope_id = CasObjectId::parse(envelope_raw)?;
            let route = SharedRustCasRoute::ActionCandidate { action_id, envelope_id };
            return match method {
                "GET" => Ok(CasRequest::GetSharedRust(route)),
                "PUT" => Ok(CasRequest::PutSharedRust(route)),
                other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
            };
        }
        let Some(action_raw) = actions_rest.strip_suffix(".json") else {
            return Err(CasHttpError::NotFound(actions_rest.to_string()));
        };
        let action_id = CasObjectId::parse(action_raw)?;
        let route = SharedRustCasRoute::ActionLookup { action_id };
        return match method {
            "GET" => Ok(CasRequest::GetSharedRust(route)),
            other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
        };
    }

    if let Some(envelopes_rest) = rest.strip_prefix("envelopes/") {
        if envelopes_rest.contains('/') {
            return Err(CasHttpError::InvalidObjectId(envelopes_rest.to_string()));
        }
        let Some(envelope_raw) = envelopes_rest.strip_suffix(".json") else {
            return Err(CasHttpError::NotFound(envelopes_rest.to_string()));
        };
        let envelope_id = CasObjectId::parse(envelope_raw)?;
        let route = SharedRustCasRoute::Envelope { envelope_id };
        return match method {
            "GET" => Ok(CasRequest::GetSharedRust(route)),
            "PUT" => Ok(CasRequest::PutSharedRust(route)),
            other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
        };
    }

    if let Some(objects_rest) = rest.strip_prefix("objects/") {
        if objects_rest.contains('/') {
            return Err(CasHttpError::InvalidObjectId(objects_rest.to_string()));
        }
        let Some(object_raw) = objects_rest.strip_suffix(".nar") else {
            return Err(CasHttpError::NotFound(objects_rest.to_string()));
        };
        let object_id = CasObjectId::parse(object_raw)?;
        let route = SharedRustCasRoute::Object { object_id };
        return match method {
            "GET" => Ok(CasRequest::GetSharedRust(route)),
            "PUT" => Ok(CasRequest::PutSharedRust(route)),
            other => Err(CasHttpError::MethodNotAllowed(other.to_string())),
        };
    }

    Err(CasHttpError::NotFound(rest.to_string()))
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

    let ip = Ipv4Addr::from_str(host_str).map_err(|_| CasHttpError::NonTailscaleBind(host_str.to_string()))?;
    let addr = validate_cas_bind_addr(SocketAddr::V4(SocketAddrV4::new(ip, port)))?;
    assert!(addr.port() > 0);
    Ok((addr, prefix))
}

/// Pure point-in-time snapshot of Mantle CAS mesh telemetry counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasMetricsSnapshot {
    pub local_hits: u64,
    pub peer_hits: u64,
    pub misses: u64,
    pub blake3_rejections: u64,
    pub bytes_served: u64,
}

impl CasMetricsSnapshot {
    /// Total cache hits across local store and peer CAS mesh.
    #[must_use]
    pub const fn total_hits(&self) -> u64 {
        self.local_hits.saturating_add(self.peer_hits)
    }

    /// Total lookups observed (`local_hits + peer_hits + misses`).
    #[must_use]
    pub const fn total_lookups(&self) -> u64 {
        self.total_hits().saturating_add(self.misses)
    }

    /// Peer hit rate in permille (`0..=1000`), computed over peer-eligible
    /// lookups (`peer_hits / (peer_hits + misses)`). Returns `0` when no
    /// peer-eligible lookups have occurred.
    #[must_use]
    pub const fn peer_hit_rate_permille(&self) -> u64 {
        let denom = (self.peer_hits as u128) + (self.misses as u128);
        if denom == 0 {
            return 0;
        }
        (((self.peer_hits as u128) * 1_000) / denom) as u64
    }

    /// Peer hit rate as a ratio in `[0.0, 1.0]`. Returns `0.0` when no
    /// peer-eligible lookups have occurred.
    #[must_use]
    pub fn peer_hit_rate_ratio(&self) -> f64 {
        let denom = (self.peer_hits as u128) + (self.misses as u128);
        if denom == 0 {
            return 0.0;
        }
        (self.peer_hits as f64) / (denom as f64)
    }

    /// Render this snapshot in Prometheus text exposition format (0.0.4).
    #[must_use]
    pub fn render_prometheus(&self) -> String {
        let hits = self.total_hits();
        let peer_hits = self.peer_hits;
        let misses = self.misses;
        let blake3_rejections = self.blake3_rejections;
        let bytes_served = self.bytes_served;
        let peer_hit_rate_permille = self.peer_hit_rate_permille();
        format!(
            "# HELP mantle_cas_hits_total Total CAS object hits (local + peer).\n\
             # TYPE mantle_cas_hits_total counter\n\
             mantle_cas_hits_total {hits}\n\
             # HELP mantle_cas_peer_hits_total Total CAS object hits served from remote peers.\n\
             # TYPE mantle_cas_peer_hits_total counter\n\
             mantle_cas_peer_hits_total {peer_hits}\n\
             # HELP mantle_cas_misses_total Total CAS object lookup misses.\n\
             # TYPE mantle_cas_misses_total counter\n\
             mantle_cas_misses_total {misses}\n\
             # HELP mantle_cas_blake3_rejections_total Total CAS payloads rejected due to BLAKE3 digest mismatch.\n\
             # TYPE mantle_cas_blake3_rejections_total counter\n\
             mantle_cas_blake3_rejections_total {blake3_rejections}\n\
             # HELP mantle_cas_bytes_served_total Total verified CAS object bytes served.\n\
             # TYPE mantle_cas_bytes_served_total counter\n\
             mantle_cas_bytes_served_total {bytes_served}\n\
             # HELP mantle_cas_peer_hit_rate_permille Peer CAS hit rate in permille (0..=1000).\n\
             # TYPE mantle_cas_peer_hit_rate_permille gauge\n\
             mantle_cas_peer_hit_rate_permille {peer_hit_rate_permille}\n"
        )
    }
}

/// Transport admission policy for peer CAS lookups.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CasTransportMode {
    /// Allow both Iroh (`iroh://<64-hex>`) and Tailscale HTTP (`http://<tailnet-ip>:port`) peers.
    #[default]
    DualStack,
    /// Fail closed on any non-Iroh peer (rejects HTTP/Tailscale peers).
    IrohOnly,
}

impl CasTransportMode {
    /// Stable kebab-case identifier for JSON health and config surfaces.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::DualStack => "dual-stack",
            Self::IrohOnly => "iroh-only",
        }
    }
}

impl fmt::Display for CasTransportMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for CasTransportMode {
    type Err = CasHttpError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "dual-stack" => Ok(Self::DualStack),
            "iroh-only" => Ok(Self::IrohOnly),
            other => Err(CasHttpError::TransportPolicyRejected(format!("unsupported-transport-mode:{other}"))),
        }
    }
}

/// Validated peer CAS transport endpoint supporting both Tailscale HTTP and Iroh QUIC.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CasPeerEndpoint {
    HttpTailnet {
        url: String,
    },
    Iroh {
        endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
        alpn: &'static str,
    },
}

impl CasPeerEndpoint {
    /// Parse and strictly validate either an `iroh://<64-lowercase-hex>` or
    /// `http://<tailscale-ip>[:port][/prefix]` peer endpoint.
    pub fn parse(raw: &str) -> Result<Self, CasHttpError> {
        if raw.starts_with(IROH_URI_SCHEME) {
            let endpoint_id = parse_iroh_endpoint_id(raw)?;
            return Ok(Self::Iroh {
                endpoint_id,
                alpn: IROH_CAS_ALPN,
            });
        }
        if raw.starts_with("http://") {
            let _ = parse_peer_http_endpoint(raw)?;
            return Ok(Self::HttpTailnet { url: raw.to_string() });
        }
        Err(CasHttpError::MalformedRequest(format!("unsupported-peer-scheme:{raw}")))
    }

    /// Return `true` if this endpoint uses Iroh transport.
    #[must_use]
    pub const fn is_iroh(&self) -> bool {
        matches!(self, Self::Iroh { .. })
    }

    /// Return `true` if this endpoint is permitted under `mode`.
    #[must_use]
    pub const fn is_allowed_in(&self, mode: CasTransportMode) -> bool {
        match mode {
            CasTransportMode::DualStack => true,
            CasTransportMode::IrohOnly => self.is_iroh(),
        }
    }

    /// Fail closed if this endpoint violates `mode` (e.g., HTTP/Tailscale peer under `IrohOnly`).
    pub fn validate_for_mode(&self, mode: CasTransportMode) -> Result<(), CasHttpError> {
        if !self.is_allowed_in(mode) {
            return Err(CasHttpError::TransportPolicyRejected(format!("mode={mode}:endpoint={self}")));
        }
        Ok(())
    }

    /// Canonical URI string for this endpoint.
    #[must_use]
    pub fn to_uri(&self) -> String {
        match self {
            Self::HttpTailnet { url } => url.clone(),
            Self::Iroh { endpoint_id, .. } => {
                format!("{IROH_URI_SCHEME}{}", encode_hex_lower(endpoint_id))
            }
        }
    }
}

impl fmt::Display for CasPeerEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_uri())
    }
}

impl FromStr for CasPeerEndpoint {
    type Err = CasHttpError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

/// Strictly parse a bare 64-character lowercase hex Ed25519 endpoint ID into 32 bytes.
pub fn parse_iroh_endpoint_hex(raw: &str) -> Result<[u8; IROH_ENDPOINT_ID_BYTES], CasHttpError> {
    decode_strict_lower_hex_32(raw).ok_or_else(|| CasHttpError::InvalidIrohEndpoint(raw.to_string()))
}

/// Strictly parse an `iroh://<64-lowercase-hex>` URI into its 32-byte Ed25519 endpoint ID.
pub fn parse_iroh_endpoint_id(uri: &str) -> Result<[u8; IROH_ENDPOINT_ID_BYTES], CasHttpError> {
    let Some(hex_id) = uri.strip_prefix(IROH_URI_SCHEME) else {
        return Err(CasHttpError::InvalidIrohEndpoint(uri.to_string()));
    };
    decode_strict_lower_hex_32(hex_id).ok_or_else(|| CasHttpError::InvalidIrohEndpoint(uri.to_string()))
}

/// Return `true` if `raw` is strictly 64 lowercase ASCII hex characters.
#[must_use]
pub fn is_valid_iroh_endpoint_hex(raw: &str) -> bool {
    raw.len() == IROH_ENDPOINT_ID_HEX_CHARS && raw.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn decode_strict_lower_hex_32(hex: &str) -> Option<[u8; IROH_ENDPOINT_ID_BYTES]> {
    if !is_valid_iroh_endpoint_hex(hex) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0_u8; IROH_ENDPOINT_ID_BYTES];
    for (index, slot) in out.iter_mut().enumerate() {
        let hi = decode_lower_hex_nibble(bytes[index * 2])?;
        let lo = decode_lower_hex_nibble(bytes[index * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

const fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn encode_hex_lower(bytes: &[u8; IROH_ENDPOINT_ID_BYTES]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(IROH_ENDPOINT_ID_HEX_CHARS);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    assert_eq!(out.len(), IROH_ENDPOINT_ID_HEX_CHARS);
    out
}

/// Fail-closed peer endpoint selection under `mode`.
///
/// Validates every endpoint against `mode`; in `CasTransportMode::IrohOnly`,
/// any HTTP/Tailscale peer fails closed with `CasHttpError::TransportPolicyRejected`.
pub fn select_peer_endpoints_for_mode(
    endpoints: &[CasPeerEndpoint],
    mode: CasTransportMode,
) -> Result<Vec<CasPeerEndpoint>, CasHttpError> {
    let mut selected = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        endpoint.validate_for_mode(mode)?;
        selected.push(endpoint.clone());
    }
    Ok(selected)
}

/// Resolve the peer lookup `CasTransportMode` implied by a `FleetCasPeerManifest`.
#[must_use]
pub fn transport_mode_for_manifest(manifest: &FleetCasPeerManifest) -> CasTransportMode {
    if manifest.transport == crate::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY {
        CasTransportMode::IrohOnly
    } else {
        CasTransportMode::DualStack
    }
}

/// Purely resolve remote `iroh://<64-hex>` peer entries in `manifest` (excluding `local_host`)
/// into validated `(endpoint_id, SocketAddrV4)` pairs using `peer.address` and
/// `peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT)`.
///
/// Peers whose `address` equals their 64-hex endpoint ID (no direct IPv4 address) are
/// skipped cleanly. Loopback (`127.0.0.1`), Tailscale CGNAT (`100.64.0.0/10`), and
/// RFC 1918 private LAN (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`) IPv4
/// addresses are accepted via `validate_iroh_cas_bind_addr`; public, wildcard,
/// link-local, multicast, broadcast, or IPv6 addresses and zero `iroh_port` fail closed.
pub fn resolve_iroh_peer_endpoints(
    manifest: &FleetCasPeerManifest,
    local_host: &str,
) -> Result<Vec<([u8; IROH_ENDPOINT_ID_BYTES], SocketAddrV4)>, CasHttpError> {
    let mut resolved = Vec::new();
    for peer in &manifest.peers {
        if peer.host == local_host {
            continue;
        }
        if !peer.cache_endpoint.starts_with(IROH_URI_SCHEME) {
            continue;
        }
        let endpoint_id = parse_iroh_endpoint_id(&peer.cache_endpoint)?;
        let port = peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT);
        if port == 0 {
            return Err(CasHttpError::InvalidIrohEndpoint(format!("zero-iroh-port:{}", peer.host)));
        }
        let iroh_hex = peer.cache_endpoint.trim_start_matches(IROH_URI_SCHEME);
        if peer.address == iroh_hex {
            continue;
        }
        let ip = Ipv4Addr::from_str(&peer.address).map_err(|_| CasHttpError::NonTailscaleBind(peer.address.clone()))?;
        let validated = validate_iroh_cas_bind_addr(SocketAddr::V4(SocketAddrV4::new(ip, port)))?;
        resolved.push((endpoint_id, validated));
    }
    Ok(resolved)
}

/// Parse a direct Ed25519-pinned Iroh QUIC peer URI of the form
/// `iroh://<64-lowercase-hex-endpoint-id>@<ipv4>[:<port>]`.
///
/// The port defaults to [`DEFAULT_CAS_IROH_PORT`] (`7781`) when omitted and must
/// be non-zero. The IPv4 host is validated against private LAN (RFC 1918),
/// Tailscale CGNAT (`100.64.0.0/10`), or loopback (`127.0.0.1`) policy via
/// [`validate_iroh_cas_bind_addr`]; public, wildcard, link-local, or IPv6 hosts
/// fail closed.
pub fn parse_direct_iroh_peer_uri(raw: &str) -> Result<([u8; IROH_ENDPOINT_ID_BYTES], SocketAddrV4), CasHttpError> {
    let Some(rest) = raw.strip_prefix(IROH_URI_SCHEME) else {
        return Err(CasHttpError::InvalidIrohEndpoint(raw.to_string()));
    };
    let Some((id_hex, host_port)) = rest.split_once('@') else {
        return Err(CasHttpError::InvalidIrohEndpoint(format!("missing-peer-address:{raw}")));
    };
    if host_port.is_empty()
        || host_port.contains('@')
        || host_port.contains('/')
        || host_port.contains('?')
        || host_port.contains('#')
    {
        return Err(CasHttpError::InvalidIrohEndpoint(raw.to_string()));
    }
    let endpoint_id = parse_iroh_endpoint_id(&format!("{IROH_URI_SCHEME}{id_hex}"))?;
    if host_port.starts_with('[') {
        return Err(CasHttpError::NonTailscaleBind(host_port.to_string()));
    }
    let (host_str, port) = match host_port.split_once(':') {
        Some((host, port_str)) => {
            let parsed_port = port_str
                .parse::<u16>()
                .map_err(|_| CasHttpError::InvalidIrohEndpoint(format!("invalid-port:{raw}")))?;
            if parsed_port == 0 {
                return Err(CasHttpError::InvalidIrohEndpoint(format!("zero-iroh-port:{raw}")));
            }
            (host, parsed_port)
        }
        None => (host_port, DEFAULT_CAS_IROH_PORT),
    };
    let ip = Ipv4Addr::from_str(host_str).map_err(|_| CasHttpError::NonTailscaleBind(host_str.to_string()))?;
    let validated = validate_iroh_cas_bind_addr(SocketAddr::V4(SocketAddrV4::new(ip, port)))?;
    assert!(validated.port() > 0);
    assert!(is_allowed_private_iroh_ipv4(*validated.ip()));
    Ok((endpoint_id, validated))
}

/// Outcome of a single peer CAS fetch attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasPeerAttemptOutcome {
    Hit { bytes_len: usize },
    NotFound,
    DigestMismatch { expected: String, actual: String },
    TransportError(String),
    TransportPolicyRejected(String),
}

/// Pure failover decision for a peer CAS fetch loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasFailoverDecision {
    /// Accept the verified payload and stop querying further peers.
    AcceptHit,
    /// Do not accept this peer's response; advance to the next peer.
    FailoverToNextPeer { record_blake3_rejection: bool },
    /// No peers remain; record a miss (and BLAKE3 rejection if applicable).
    ExhaustedMiss { record_blake3_rejection: bool },
}

/// Pure fail-closed failover decision logic for peer CAS lookups.
///
/// On BLAKE3 `DigestMismatch`, the corrupted payload is never accepted,
/// `record_blake3_rejection` is always `true`, and lookup fails over to the
/// next peer when one remains.
#[must_use]
pub const fn decide_peer_failover(outcome: &CasPeerAttemptOutcome, has_remaining_peers: bool) -> CasFailoverDecision {
    match outcome {
        CasPeerAttemptOutcome::Hit { .. } => CasFailoverDecision::AcceptHit,
        CasPeerAttemptOutcome::DigestMismatch { .. } => {
            if has_remaining_peers {
                CasFailoverDecision::FailoverToNextPeer {
                    record_blake3_rejection: true,
                }
            } else {
                CasFailoverDecision::ExhaustedMiss {
                    record_blake3_rejection: true,
                }
            }
        }
        CasPeerAttemptOutcome::NotFound
        | CasPeerAttemptOutcome::TransportError(_)
        | CasPeerAttemptOutcome::TransportPolicyRejected(_) => {
            if has_remaining_peers {
                CasFailoverDecision::FailoverToNextPeer {
                    record_blake3_rejection: false,
                }
            } else {
                CasFailoverDecision::ExhaustedMiss {
                    record_blake3_rejection: false,
                }
            }
        }
    }
}

/// One ranked remote peer target in a `CasPeerLookupPlan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasPeerTarget {
    pub host: String,
    pub address: String,
    pub cache_endpoint: String,
    pub object_url: String,
}

impl CasPeerTarget {
    /// Parse `cache_endpoint` into a typed `CasPeerEndpoint`.
    pub fn parsed_endpoint(&self) -> Result<CasPeerEndpoint, CasHttpError> {
        CasPeerEndpoint::parse(&self.cache_endpoint)
    }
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
        Self::from_manifest_with_mode(manifest, local_host, required_capability, object_id, CasTransportMode::DualStack)
    }

    /// Build a deterministic ordered read-through lookup plan filtered by `mode`.
    ///
    /// In `CasTransportMode::IrohOnly`, HTTP/Tailscale peers are excluded fail-closed.
    #[must_use]
    pub fn from_manifest_with_mode(
        manifest: &FleetCasPeerManifest,
        local_host: &str,
        required_capability: Option<&str>,
        object_id: CasObjectId,
        mode: CasTransportMode,
    ) -> Self {
        let ranked = rank_peers_for_host(manifest, local_host, required_capability);
        let mut targets = Vec::with_capacity(ranked.len());
        let object_path = object_id.object_path();
        for peer in ranked {
            let Ok(endpoint) = CasPeerEndpoint::parse(&peer.cache_endpoint) else {
                continue;
            };
            if !endpoint.is_allowed_in(mode) {
                continue;
            }
            let base = peer.cache_endpoint.trim_end_matches('/');
            let object_url = match endpoint {
                CasPeerEndpoint::HttpTailnet { .. } => format!("{base}{object_path}"),
                CasPeerEndpoint::Iroh { .. } => format!("{base}/{object_id}"),
            };
            targets.push(CasPeerTarget {
                host: peer.host.clone(),
                address: peer.address.clone(),
                cache_endpoint: peer.cache_endpoint.clone(),
                object_url,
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

/// Inline source file payload carried in a [`RemoteRustcRequest`] (Base64-encoded bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRustcFile {
    pub rel_path: String,
    pub content_b64: String,
}

impl RemoteRustcFile {
    /// Construct a wire source file entry by Base64-encoding raw source bytes.
    #[must_use]
    pub fn from_bytes(rel_path: String, bytes: &[u8]) -> Self {
        Self {
            rel_path,
            content_b64: BASE64.encode(bytes),
        }
    }

    /// Decode the Base64 source bytes, failing closed on malformed encoding.
    pub fn decode_content(&self) -> Result<Vec<u8>, CasHttpError> {
        BASE64
            .decode(self.content_b64.as_bytes())
            .map_err(|_| CasHttpError::MalformedRequest(format!("invalid-source-base64:{}", self.rel_path)))
    }
}

/// Dependency `.rlib` reference resolved directly from the remote peer's local CAS by BLAKE3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRustcDep {
    pub extern_name: String,
    pub rlib_name: String,
    pub blake3_hex: String,
}

/// 0-RTT inline QUIC remote `rustc` compilation request (`POST /v1/exec/rustc`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRustcRequest {
    pub crate_name: String,
    pub edition: String,
    pub is_lib: bool,
    pub metadata_tag: String,
    pub entry_rel_path: String,
    pub source_files: Vec<RemoteRustcFile>,
    pub dep_rlibs: Vec<RemoteRustcDep>,
}

/// Validated, decoded components of a [`RemoteRustcRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedRemoteRustcRequest {
    pub crate_name: SafeCrateName,
    pub source_files: Vec<(String, Vec<u8>)>,
    pub dep_rlibs: Vec<(SafeCrateName, String, CasObjectId)>,
}

impl RemoteRustcRequest {
    /// Strictly validate every path, identifier, edition, metadata tag, dependency digest,
    /// and cumulative inline source payload bound (`<= MAX_INLINE_QUIC_PAYLOAD_BYTES`).
    pub fn validate_and_decode(&self) -> Result<ValidatedRemoteRustcRequest, CasHttpError> {
        let crate_name = SafeCrateName::parse(&self.crate_name)
            .ok_or_else(|| CasHttpError::MalformedRequest(format!("invalid-crate-name:{}", self.crate_name)))?;
        validate_remote_edition(&self.edition)?;
        validate_remote_metadata_tag(&self.metadata_tag)?;
        validate_remote_rel_path(&self.entry_rel_path)?;

        if self.source_files.is_empty() || self.source_files.len() > MAX_REMOTE_RUSTC_SOURCE_FILES {
            return Err(CasHttpError::MalformedRequest(format!(
                "invalid-source-file-count:{}",
                self.source_files.len()
            )));
        }
        if self.dep_rlibs.len() > MAX_REMOTE_RUSTC_DEPS {
            return Err(CasHttpError::MalformedRequest(format!("invalid-dep-count:{}", self.dep_rlibs.len())));
        }

        let mut total_source_bytes: usize = 0;
        let mut decoded_sources = Vec::with_capacity(self.source_files.len());
        let mut seen_paths = alloc::collections::BTreeSet::new();
        let mut has_entry = false;
        for file in &self.source_files {
            validate_remote_rel_path(&file.rel_path)?;
            if !seen_paths.insert(file.rel_path.as_str()) {
                return Err(CasHttpError::MalformedRequest(format!("duplicate-source-path:{}", file.rel_path)));
            }
            if file.rel_path == self.entry_rel_path {
                has_entry = true;
            }
            let bytes = file.decode_content()?;
            total_source_bytes = total_source_bytes.saturating_add(bytes.len());
            if total_source_bytes > MAX_INLINE_QUIC_PAYLOAD_BYTES {
                return Err(CasHttpError::PayloadTooLarge {
                    size: total_source_bytes,
                    max: MAX_INLINE_QUIC_PAYLOAD_BYTES,
                });
            }
            decoded_sources.push((file.rel_path.clone(), bytes));
        }
        if !has_entry {
            return Err(CasHttpError::MalformedRequest(format!("entry-source-missing:{}", self.entry_rel_path)));
        }

        let mut validated_deps = Vec::with_capacity(self.dep_rlibs.len());
        let mut seen_rlib_names = alloc::collections::BTreeSet::new();
        for dep in &self.dep_rlibs {
            let extern_name = SafeCrateName::parse(&dep.extern_name).ok_or_else(|| {
                CasHttpError::MalformedRequest(format!("invalid-dep-extern-name:{}", dep.extern_name))
            })?;
            validate_remote_rlib_name(&dep.rlib_name)?;
            if !seen_rlib_names.insert(dep.rlib_name.as_str()) {
                return Err(CasHttpError::MalformedRequest(format!("duplicate-dep-rlib:{}", dep.rlib_name)));
            }
            let object_id = CasObjectId::parse(&dep.blake3_hex)?;
            validated_deps.push((extern_name, dep.rlib_name.clone(), object_id));
        }

        Ok(ValidatedRemoteRustcRequest {
            crate_name,
            source_files: decoded_sources,
            dep_rlibs: validated_deps,
        })
    }
}

/// Signed remote `rustc` compilation response attested by the peer's persistent Ed25519 key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteRustcResponse {
    pub status: String,
    pub crate_name: String,
    pub artifact_blake3: String,
    pub peer_node_id: String,
    pub ed25519_sig_hex: String,
    pub artifact_bytes_hex: String,
    pub elapsed_ms: f64,
}

impl RemoteRustcResponse {
    /// Decode the lowercase hex-encoded compiled artifact bytes.
    pub fn decode_artifact_bytes(&self) -> Result<Vec<u8>, CasHttpError> {
        let max_hex_len = MAX_CAS_OBJECT_BYTES.saturating_mul(2);
        if self.artifact_bytes_hex.len() > max_hex_len {
            return Err(CasHttpError::PayloadTooLarge {
                size: self.artifact_bytes_hex.len() / 2,
                max: MAX_CAS_OBJECT_BYTES,
            });
        }
        HEXLOWER
            .decode(self.artifact_bytes_hex.as_bytes())
            .map_err(|_| CasHttpError::MalformedRequest("invalid-artifact-bytes-hex".to_string()))
    }
}

/// Canonical domain-separated message signed by a remote execution peer's persistent Ed25519 key.
#[must_use]
pub fn remote_exec_attestation_message(crate_name: &str, artifact_blake3: &str, peer_node_id: &str) -> String {
    format!("{REMOTE_EXEC_ATTESTATION_DOMAIN}|{crate_name}|{artifact_blake3}|{peer_node_id}")
}

/// Strictly validate a relative source path for remote execution: rejects empty paths,
/// leading/trailing `/`, backslashes, NUL bytes, `.` / `..` segments, and oversized paths.
pub fn validate_remote_rel_path(rel_path: &str) -> Result<(), CasHttpError> {
    if rel_path.is_empty()
        || rel_path.len() > 512
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.contains("..")
        || rel_path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(CasHttpError::MalformedRequest(format!("invalid-remote-rel-path:{rel_path}")));
    }
    Ok(())
}

/// Validate that a Rust edition string is one of the known canonical editions.
pub fn validate_remote_edition(edition: &str) -> Result<(), CasHttpError> {
    match edition {
        "2015" | "2018" | "2021" | "2024" => Ok(()),
        other => Err(CasHttpError::MalformedRequest(format!("invalid-remote-edition:{other}"))),
    }
}

/// Validate a deterministic `-C metadata=<tag>` value against flag-injection characters.
pub fn validate_remote_metadata_tag(tag: &str) -> Result<(), CasHttpError> {
    if tag.is_empty() || tag.len() > 64 || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err(CasHttpError::MalformedRequest(format!("invalid-remote-metadata-tag:{tag}")));
    }
    Ok(())
}

/// Validate a dependency `.rlib` file name (flat basename only, no path separators or traversal).
pub fn validate_remote_rlib_name(name: &str) -> Result<(), CasHttpError> {
    if name.is_empty()
        || name.len() > 128
        || !name.ends_with(".rlib")
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(CasHttpError::MalformedRequest(format!("invalid-remote-rlib-name:{name}")));
    }
    Ok(())
}

/// Cryptographically verify a [`RemoteRustcResponse`] against a pinned 32-byte Ed25519 peer
/// public key (`expected_endpoint_id`):
/// 1. Verifies `resp.status == "ok"`, valid `crate_name`, and `resp.peer_node_id` matches the
///    pinned endpoint ID.
/// 2. Decodes `resp.artifact_bytes_hex` and verifies `blake3::hash(&bytes) ==
///    resp.artifact_blake3`.
/// 3. Strictly verifies the Ed25519 signature (`resp.ed25519_sig_hex`) over
///    [`remote_exec_attestation_message`] using `VerifyingKey::verify_strict`.
///
/// Fails closed on any single-bit digest, peer ID, or Ed25519 signature mismatch.
pub fn verify_remote_rustc_attestation(
    expected_endpoint_id: &[u8; IROH_ENDPOINT_ID_BYTES],
    resp: &RemoteRustcResponse,
) -> Result<Vec<u8>, CasHttpError> {
    if resp.status != "ok" {
        return Err(CasHttpError::MalformedRequest(format!("remote-exec-status:{}", resp.status)));
    }
    if SafeCrateName::parse(&resp.crate_name).is_none() {
        return Err(CasHttpError::MalformedRequest(format!("invalid-remote-response-crate:{}", resp.crate_name)));
    }
    let expected_peer_hex = encode_hex_lower(expected_endpoint_id);
    if resp.peer_node_id != expected_peer_hex {
        return Err(CasHttpError::TransportPolicyRejected(format!(
            "remote-exec-peer-id-mismatch:expected={expected_peer_hex}:actual={}",
            resp.peer_node_id
        )));
    }

    let artifact_bytes = resp.decode_artifact_bytes()?;
    validate_payload_size(artifact_bytes.len())?;
    let expected_id = CasObjectId::parse(&resp.artifact_blake3)?;
    verify_object_digest(&expected_id, &artifact_bytes)?;

    let sig_raw = HEXLOWER
        .decode(resp.ed25519_sig_hex.as_bytes())
        .map_err(|_| CasHttpError::TransportPolicyRejected("remote-exec-invalid-signature-hex".to_string()))?;
    let sig_bytes: [u8; 64] = sig_raw
        .try_into()
        .map_err(|_| CasHttpError::TransportPolicyRejected("remote-exec-invalid-signature-length".to_string()))?;
    let signature = Signature::from_bytes(&sig_bytes);

    let verifying_key = VerifyingKey::from_bytes(expected_endpoint_id)
        .map_err(|_| CasHttpError::InvalidIrohEndpoint(expected_peer_hex.clone()))?;
    let message = remote_exec_attestation_message(&resp.crate_name, &resp.artifact_blake3, &resp.peer_node_id);
    verifying_key
        .verify_strict(message.as_bytes(), &signature)
        .map_err(|_| CasHttpError::TransportPolicyRejected("remote-exec-ed25519-signature-invalid".to_string()))?;

    Ok(artifact_bytes)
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
        for good in [
            "127.0.0.1:0",
            "127.0.0.1:7780",
            "100.64.0.1:7780",
            "100.110.43.11:7780",
            "100.127.255.254:7780",
        ] {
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
        assert_eq!(parse_cas_request_line("GET /v1/cas/health HTTP/1.1").expect("health request"), CasRequest::Health);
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
        assert_eq!(err, CasHttpError::PayloadTooLarge {
            size: MAX_CAS_OBJECT_BYTES + 1,
            max: MAX_CAS_OBJECT_BYTES,
        });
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
        assert_eq!(plan.targets[0].object_url, format!("http://100.108.13.4:7780/v1/cas/objects/{id}"));
    }

    #[test]
    fn positive_and_negative_metrics_request_parsing() {
        assert_eq!(
            parse_cas_request_line("GET /v1/cas/metrics HTTP/1.1").expect("v1 metrics request"),
            CasRequest::Metrics
        );
        assert_eq!(parse_cas_request_line("GET /metrics HTTP/1.1").expect("root metrics request"), CasRequest::Metrics);
        assert_eq!(
            parse_cas_request_line("POST /v1/cas/metrics HTTP/1.1").expect_err("POST v1 metrics rejected"),
            CasHttpError::MethodNotAllowed("POST".to_string())
        );
        assert_eq!(
            parse_cas_request_line("PUT /metrics HTTP/1.1").expect_err("PUT metrics rejected"),
            CasHttpError::MethodNotAllowed("PUT".to_string())
        );
        let resp = CasResponse::MetricsText("mantle_cas_hits_total 0\n".to_string());
        assert_eq!(resp.status_code(), 200);
        assert_eq!(resp.content_type(), PROMETHEUS_CONTENT_TYPE);
    }

    #[test]
    fn golden_prometheus_metrics_exposition_and_peer_hit_rate() {
        let empty = CasMetricsSnapshot::default();
        assert_eq!(empty.total_hits(), 0);
        assert_eq!(empty.total_lookups(), 0);
        assert_eq!(empty.peer_hit_rate_permille(), 0);
        assert_eq!(empty.peer_hit_rate_ratio(), 0.0);

        let snap = CasMetricsSnapshot {
            local_hits: 10,
            peer_hits: 3,
            misses: 1,
            blake3_rejections: 2,
            bytes_served: 65_536,
        };
        assert_eq!(snap.total_hits(), 13);
        assert_eq!(snap.total_lookups(), 14);
        assert_eq!(snap.peer_hit_rate_permille(), 750);
        assert!((snap.peer_hit_rate_ratio() - 0.75).abs() < 1e-12);

        let expected = "\
# HELP mantle_cas_hits_total Total CAS object hits (local + peer).\n\
# TYPE mantle_cas_hits_total counter\n\
mantle_cas_hits_total 13\n\
# HELP mantle_cas_peer_hits_total Total CAS object hits served from remote peers.\n\
# TYPE mantle_cas_peer_hits_total counter\n\
mantle_cas_peer_hits_total 3\n\
# HELP mantle_cas_misses_total Total CAS object lookup misses.\n\
# TYPE mantle_cas_misses_total counter\n\
mantle_cas_misses_total 1\n\
# HELP mantle_cas_blake3_rejections_total Total CAS payloads rejected due to BLAKE3 digest mismatch.\n\
# TYPE mantle_cas_blake3_rejections_total counter\n\
mantle_cas_blake3_rejections_total 2\n\
# HELP mantle_cas_bytes_served_total Total verified CAS object bytes served.\n\
# TYPE mantle_cas_bytes_served_total counter\n\
mantle_cas_bytes_served_total 65536\n\
# HELP mantle_cas_peer_hit_rate_permille Peer CAS hit rate in permille (0..=1000).\n\
# TYPE mantle_cas_peer_hit_rate_permille gauge\n\
mantle_cas_peer_hit_rate_permille 750\n";

        assert_eq!(snap.render_prometheus(), expected);
    }

    #[test]
    fn positive_and_negative_iroh_peer_endpoint_parsing() {
        let valid_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let valid_uri = format!("iroh://{valid_hex}");
        let parsed = CasPeerEndpoint::parse(&valid_uri).expect("valid iroh URI must parse");
        assert!(parsed.is_iroh());
        assert_eq!(parsed.to_uri(), valid_uri);
        match parsed {
            CasPeerEndpoint::Iroh { endpoint_id, alpn } => {
                assert_eq!(alpn, IROH_CAS_ALPN);
                assert_eq!(endpoint_id[0], 0x01);
                assert_eq!(endpoint_id[1], 0x23);
                assert_eq!(endpoint_id[31], 0xef);
            }
            CasPeerEndpoint::HttpTailnet { .. } => panic!("expected Iroh variant"),
        }

        let http_peer =
            CasPeerEndpoint::parse("http://100.110.43.11:7780").expect("valid Tailscale HTTP peer must parse");
        assert!(!http_peer.is_iroh());
        assert_eq!(http_peer.to_uri(), "http://100.110.43.11:7780");

        let upper_uri = format!("iroh://{}", valid_hex.to_ascii_uppercase());
        let short_uri = format!("iroh://{}", &valid_hex[..63]);
        let long_uri = format!("iroh://{valid_hex}0");
        let trailing_slash = format!("iroh://{valid_hex}/");
        let with_query = format!("iroh://{valid_hex}?alpn=foo");
        let non_hex = format!("iroh://g{}", &valid_hex[1..]);

        for bad in [
            "iroh://",
            &upper_uri,
            &short_uri,
            &long_uri,
            &trailing_slash,
            &with_query,
            &non_hex,
        ] {
            let err = CasPeerEndpoint::parse(bad).expect_err("invalid iroh URI must fail closed");
            assert_eq!(err, CasHttpError::InvalidIrohEndpoint(bad.to_string()));
            assert_eq!(err.status_code(), 400);
            assert_eq!(err.error_code(), "invalid-iroh-endpoint");
        }
    }

    #[test]
    fn negative_iroh_only_mode_rejects_http_tailnet_peers() {
        let valid_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let iroh_peer = CasPeerEndpoint::parse(&format!("iroh://{valid_hex}")).expect("iroh peer");
        let http_peer = CasPeerEndpoint::parse("http://100.110.43.11:7780").expect("http peer");

        // DualStack admits both.
        let both = select_peer_endpoints_for_mode(&[iroh_peer.clone(), http_peer.clone()], CasTransportMode::DualStack)
            .expect("dual-stack must allow both");
        assert_eq!(both.len(), 2);

        // IrohOnly admits Iroh peers.
        let iroh_only = select_peer_endpoints_for_mode(core::slice::from_ref(&iroh_peer), CasTransportMode::IrohOnly)
            .expect("iroh-only must allow iroh peer");
        assert_eq!(iroh_only, vec![iroh_peer]);

        // IrohOnly rejects HTTP/Tailscale peers fail-closed.
        let err = select_peer_endpoints_for_mode(&[http_peer], CasTransportMode::IrohOnly)
            .expect_err("iroh-only must reject HTTP peer");
        assert!(matches!(err, CasHttpError::TransportPolicyRejected(_)));
        assert_eq!(err.status_code(), 403);
        assert_eq!(err.error_code(), "transport-policy-rejected");
    }

    #[test]
    fn blake3_mismatch_triggers_peer_failover_and_rejection_counter() {
        let mismatch = CasPeerAttemptOutcome::DigestMismatch {
            expected: "a".repeat(64),
            actual: "b".repeat(64),
        };
        assert_eq!(decide_peer_failover(&mismatch, true), CasFailoverDecision::FailoverToNextPeer {
            record_blake3_rejection: true,
        });
        assert_eq!(decide_peer_failover(&mismatch, false), CasFailoverDecision::ExhaustedMiss {
            record_blake3_rejection: true,
        });
        assert_eq!(
            decide_peer_failover(&CasPeerAttemptOutcome::Hit { bytes_len: 128 }, true),
            CasFailoverDecision::AcceptHit
        );
        assert_eq!(
            decide_peer_failover(&CasPeerAttemptOutcome::NotFound, true),
            CasFailoverDecision::FailoverToNextPeer {
                record_blake3_rejection: false,
            }
        );
        assert_eq!(
            decide_peer_failover(&CasPeerAttemptOutcome::TransportError("timeout".to_string()), false),
            CasFailoverDecision::ExhaustedMiss {
                record_blake3_rejection: false,
            }
        );
    }

    #[test]
    fn peer_lookup_plan_respects_iroh_only_mode_in_dual_stack_manifest() {
        let iroh_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let json = format!(
            r#"{{
                "schema": "kiln.mantle-cas-peers.v1",
                "store_prefix": "/mantle/store",
                "transport": "dual-stack",
                "peers": [
                    {{
                        "host": "local-node",
                        "address": "100.110.43.11",
                        "cache_endpoint": "http://100.110.43.11:7780",
                        "role": "coordinator",
                        "capabilities": ["cas-read"],
                        "transport": "tailscale-only"
                    }},
                    {{
                        "host": "aspen-http",
                        "address": "100.108.13.4",
                        "cache_endpoint": "http://100.108.13.4:7780",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "tailscale-only"
                    }},
                    {{
                        "host": "aspen-iroh",
                        "address": "{iroh_hex}",
                        "cache_endpoint": "iroh://{iroh_hex}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only"
                    }}
                ]
            }}"#
        );
        let manifest = parse_fleet_cas_peers_json(json.as_bytes()).expect("dual-stack manifest");
        let id = CasObjectId::from_bytes(b"dual-stack-artifact");

        let dual = CasPeerLookupPlan::from_manifest_with_mode(
            &manifest,
            "local-node",
            None,
            id.clone(),
            CasTransportMode::DualStack,
        );
        let dual_hosts: Vec<&str> = dual.targets.iter().map(|t| t.host.as_str()).collect();
        assert_eq!(dual_hosts, vec!["aspen-http", "aspen-iroh"]);

        let iroh_only =
            CasPeerLookupPlan::from_manifest_with_mode(&manifest, "local-node", None, id, CasTransportMode::IrohOnly);
        let iroh_hosts: Vec<&str> = iroh_only.targets.iter().map(|t| t.host.as_str()).collect();
        assert_eq!(iroh_hosts, vec!["aspen-iroh"]);
    }

    #[test]
    fn resolve_iroh_peer_endpoints_uses_default_and_explicit_ports_and_skips_local_host() {
        let hex_local = "1111111111111111111111111111111111111111111111111111111111111111";
        let hex_remote_a = "2222222222222222222222222222222222222222222222222222222222222222";
        let hex_remote_b = "3333333333333333333333333333333333333333333333333333333333333333";
        let hex_remote_hex = "4444444444444444444444444444444444444444444444444444444444444444";
        let json = format!(
            r#"{{
                "schema": "kiln.mantle-cas-peers.v1",
                "store_prefix": "/mantle/store",
                "transport": "iroh-only",
                "peers": [
                    {{
                        "host": "local-node",
                        "address": "127.0.0.1",
                        "cache_endpoint": "iroh://{hex_local}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }},
                    {{
                        "host": "remote-default-port",
                        "address": "100.110.43.11",
                        "cache_endpoint": "iroh://{hex_remote_a}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only"
                    }},
                    {{
                        "host": "remote-custom-port",
                        "address": "127.0.0.1",
                        "cache_endpoint": "iroh://{hex_remote_b}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 17781
                    }},
                    {{
                        "host": "remote-hex-only",
                        "address": "{hex_remote_hex}",
                        "cache_endpoint": "iroh://{hex_remote_hex}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only"
                    }}
                ]
            }}"#
        );
        let manifest = parse_fleet_cas_peers_json(json.as_bytes()).expect("valid iroh-only manifest");
        assert_eq!(transport_mode_for_manifest(&manifest), CasTransportMode::IrohOnly);

        let resolved = resolve_iroh_peer_endpoints(&manifest, "local-node").expect("remote iroh peers must resolve");
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].0, [0x22_u8; IROH_ENDPOINT_ID_BYTES]);
        assert_eq!(resolved[0].1, SocketAddrV4::new(Ipv4Addr::new(100, 110, 43, 11), DEFAULT_CAS_IROH_PORT));
        assert_eq!(resolved[1].0, [0x33_u8; IROH_ENDPOINT_ID_BYTES]);
        assert_eq!(resolved[1].1, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 17781));
    }

    #[test]
    fn positive_and_negative_iroh_bind_addr_validation_allows_rfc1918_while_http_rejects_lan() {
        for good_iroh in [
            "127.0.0.1:0",
            "127.0.0.1:7781",
            "100.64.0.1:7781",
            "100.110.43.11:7781",
            "192.168.1.252:7781",
            "10.10.10.1:7781",
            "172.16.0.1:7781",
            "172.31.255.254:7781",
        ] {
            let parsed = parse_iroh_cas_bind_addr(good_iroh)
                .expect("private LAN, Tailscale CGNAT, or loopback must be allowed for Iroh QUIC");
            assert_eq!(parsed.to_string(), good_iroh);
        }

        // Plain HTTP bind validation must STILL reject RFC1918 LAN addresses fail-closed.
        for lan_http in ["192.168.1.252:7780", "10.10.10.1:7780", "172.16.0.1:7780"] {
            let err = parse_cas_bind_addr(lan_http).expect_err("plain HTTP bind must reject RFC1918 LAN");
            assert!(matches!(err, CasHttpError::NonTailscaleBind(_)));
            assert_eq!(err.status_code(), 403);
        }

        for bad_iroh in [
            "0.0.0.0:7781",
            "8.8.8.8:7781",
            "1.1.1.1:7781",
            "169.254.1.1:7781",
            "224.0.0.1:7781",
            "255.255.255.255:7781",
            "127.0.0.2:7781",
            "172.32.0.1:7781",
            "[::]:7781",
            "[::1]:7781",
            "[fd00::1]:7781",
            "not-an-addr",
        ] {
            let err = parse_iroh_cas_bind_addr(bad_iroh)
                .expect_err("wildcard/public/link-local/multicast/broadcast/IPv6 must fail closed for Iroh");
            assert!(matches!(err, CasHttpError::NonTailscaleBind(_)));
            assert_eq!(err.status_code(), 403);
        }
    }

    #[test]
    fn resolve_iroh_peer_endpoints_accepts_rfc1918_lan_and_rejects_public_wildcard_link_local() {
        let hex_local = "1111111111111111111111111111111111111111111111111111111111111111";
        let hex_lan_a = "2222222222222222222222222222222222222222222222222222222222222222";
        let hex_lan_b = "3333333333333333333333333333333333333333333333333333333333333333";
        let hex_lan_c = "4444444444444444444444444444444444444444444444444444444444444444";
        let json = format!(
            r#"{{
                "schema": "kiln.mantle-cas-peers.v1",
                "store_prefix": "/mantle/store",
                "transport": "iroh-only",
                "peers": [
                    {{
                        "host": "local-node",
                        "address": "192.168.1.100",
                        "cache_endpoint": "iroh://{hex_local}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }},
                    {{
                        "host": "lan-192",
                        "address": "192.168.1.252",
                        "cache_endpoint": "iroh://{hex_lan_a}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 7781
                    }},
                    {{
                        "host": "lan-10",
                        "address": "10.10.10.1",
                        "cache_endpoint": "iroh://{hex_lan_b}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only"
                    }},
                    {{
                        "host": "lan-172",
                        "address": "172.16.0.1",
                        "cache_endpoint": "iroh://{hex_lan_c}",
                        "role": "builder",
                        "capabilities": ["cas-read"],
                        "transport": "iroh-only",
                        "iroh_port": 17781
                    }}
                ]
            }}"#
        );
        let manifest = parse_fleet_cas_peers_json(json.as_bytes()).expect("RFC1918 LAN iroh-only manifest must parse");
        let resolved = resolve_iroh_peer_endpoints(&manifest, "local-node").expect("RFC1918 LAN peers must resolve");
        assert_eq!(resolved.len(), 3);
        assert_eq!(
            resolved[0],
            ([0x22_u8; IROH_ENDPOINT_ID_BYTES], SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 252), 7781),)
        );
        assert_eq!(
            resolved[1],
            (
                [0x33_u8; IROH_ENDPOINT_ID_BYTES],
                SocketAddrV4::new(Ipv4Addr::new(10, 10, 10, 1), DEFAULT_CAS_IROH_PORT),
            )
        );
        assert_eq!(
            resolved[2],
            ([0x44_u8; IROH_ENDPOINT_ID_BYTES], SocketAddrV4::new(Ipv4Addr::new(172, 16, 0, 1), 17781),)
        );

        // Unvalidated struct with disallowed peer addresses must still fail closed in
        // resolve_iroh_peer_endpoints.
        for bad_ip in ["0.0.0.0", "8.8.8.8", "169.254.1.1"] {
            let mut bad_manifest = manifest.clone();
            bad_manifest.peers[1].address = bad_ip.to_string();
            let err = resolve_iroh_peer_endpoints(&bad_manifest, "local-node")
                .expect_err("non-private peer IP must fail closed");
            assert!(matches!(err, CasHttpError::NonTailscaleBind(_)));
        }
    }

    #[test]
    fn parse_direct_iroh_peer_uri_accepts_private_lan_and_rejects_public_or_malformed() {
        let id_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let expected_id = parse_iroh_endpoint_id(&format!("iroh://{id_hex}")).expect("valid endpoint id");

        let (id_lan, addr_lan) =
            parse_direct_iroh_peer_uri(&format!("iroh://{id_hex}@192.168.1.252:7781")).expect("RFC1918 with port");
        assert_eq!(id_lan, expected_id);
        assert_eq!(addr_lan, SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 252), 7781));

        let (id_default_port, addr_default_port) =
            parse_direct_iroh_peer_uri(&format!("iroh://{id_hex}@10.0.0.5")).expect("RFC1918 default port");
        assert_eq!(id_default_port, expected_id);
        assert_eq!(addr_default_port, SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 5), DEFAULT_CAS_IROH_PORT));

        let (id_loopback, addr_loopback) =
            parse_direct_iroh_peer_uri(&format!("iroh://{id_hex}@127.0.0.1:41234")).expect("loopback with port");
        assert_eq!(id_loopback, expected_id);
        assert_eq!(addr_loopback, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 41234));

        for bad_ip in ["8.8.8.8:7781", "0.0.0.0:7781", "169.254.1.1:7781", "[::1]:7781"] {
            let err = parse_direct_iroh_peer_uri(&format!("iroh://{id_hex}@{bad_ip}"))
                .expect_err("disallowed host must fail closed");
            assert!(matches!(err, CasHttpError::NonTailscaleBind(_)), "unexpected error for {bad_ip}: {err:?}");
        }

        for malformed in [
            format!("http://{id_hex}@127.0.0.1:7781"),
            format!("iroh://{id_hex}"),
            "iroh://deadbeef@127.0.0.1:7781".to_string(),
            format!("iroh://{id_hex}@127.0.0.1:0"),
            format!("iroh://{id_hex}@127.0.0.1:7781/extra"),
            format!("iroh://{id_hex}@user@127.0.0.1:7781"),
        ] {
            let err = parse_direct_iroh_peer_uri(&malformed).expect_err("malformed direct Iroh URI must fail closed");
            assert!(matches!(err, CasHttpError::InvalidIrohEndpoint(_)), "unexpected error for {malformed}: {err:?}");
        }
    }

    #[test]
    fn iroh_delta_alpn_and_endpoint_hex_parser_enforce_strict_invariants() {
        assert_eq!(IROH_DELTA_ALPN, "/onix/mantle-delta/1");
        assert_ne!(IROH_DELTA_ALPN, IROH_CAS_ALPN);

        let valid_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let decoded = parse_iroh_endpoint_hex(valid_hex).expect("valid 64-hex endpoint id");
        assert_eq!(decoded[0], 0x01);
        assert_eq!(decoded[1], 0x23);
        assert_eq!(decoded[31], 0xef);

        for invalid in [
            "",
            "deadbeef",
            "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
            "iroh://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg",
        ] {
            let err = parse_iroh_endpoint_hex(invalid).expect_err("invalid endpoint hex must fail closed");
            assert!(matches!(err, CasHttpError::InvalidIrohEndpoint(_)), "unexpected error for {invalid}: {err:?}");
        }
    }

    #[test]
    fn parse_shared_rust_cache_routes_for_all_prefixes_and_methods() {
        let action = CasObjectId::parse(&"a".repeat(64)).unwrap();
        let envelope = CasObjectId::parse(&"b".repeat(64)).unwrap();
        let object = CasObjectId::parse(&"c".repeat(64)).unwrap();

        for prefix in [
            SHARED_RUST_V1_PREFIX,
            SHARED_RUST_UNIT_V1_PREFIX,
            SHARED_RUST_COMBINED_PREFIX,
        ] {
            assert_eq!(
                parse_cas_request("GET", &format!("{prefix}actions/{action}.json")).unwrap(),
                CasRequest::GetSharedRust(SharedRustCasRoute::ActionLookup {
                    action_id: action.clone(),
                })
            );
            assert!(matches!(
                parse_cas_request("PUT", &format!("{prefix}actions/{action}.json")),
                Err(CasHttpError::MethodNotAllowed(_))
            ));
            assert_eq!(
                parse_cas_request("GET", &format!("{prefix}actions/{action}/{envelope}.json")).unwrap(),
                CasRequest::GetSharedRust(SharedRustCasRoute::ActionCandidate {
                    action_id: action.clone(),
                    envelope_id: envelope.clone(),
                })
            );
            assert_eq!(
                parse_cas_request("PUT", &format!("{prefix}actions/{action}/{envelope}.json")).unwrap(),
                CasRequest::PutSharedRust(SharedRustCasRoute::ActionCandidate {
                    action_id: action.clone(),
                    envelope_id: envelope.clone(),
                })
            );
            assert_eq!(
                parse_cas_request("GET", &format!("{prefix}envelopes/{envelope}.json")).unwrap(),
                CasRequest::GetSharedRust(SharedRustCasRoute::Envelope {
                    envelope_id: envelope.clone(),
                })
            );
            assert_eq!(
                parse_cas_request("PUT", &format!("{prefix}envelopes/{envelope}.json")).unwrap(),
                CasRequest::PutSharedRust(SharedRustCasRoute::Envelope {
                    envelope_id: envelope.clone(),
                })
            );
            assert_eq!(
                parse_cas_request("GET", &format!("{prefix}objects/{object}.nar")).unwrap(),
                CasRequest::GetSharedRust(SharedRustCasRoute::Object {
                    object_id: object.clone(),
                })
            );
            assert_eq!(
                parse_cas_request("PUT", &format!("{prefix}objects/{object}.nar")).unwrap(),
                CasRequest::PutSharedRust(SharedRustCasRoute::Object {
                    object_id: object.clone(),
                })
            );
        }

        // Invalid digest fails closed
        assert!(matches!(
            parse_cas_request("GET", "/mantle-rust-shared-v1/objects/not-a-hex-digest.nar"),
            Err(CasHttpError::InvalidObjectId(_))
        ));
        assert!(matches!(
            parse_cas_request("GET", "/mantle-rust-shared-v1/actions/../evil.json"),
            Err(CasHttpError::MalformedRequest(_))
        ));
        assert_eq!(CasHttpError::PreconditionFailed("exists".to_string()).status_code(), 412);
    }

    #[test]
    fn bounded_peer_connect_timeout_enforces_strict_bounds() {
        let default_timeout = BoundedPeerConnectTimeout::canonical_default();
        assert_eq!(default_timeout.as_millis(), 1_500);
        assert_eq!(default_timeout.as_duration(), Duration::from_millis(1_500));

        let min_ok = BoundedPeerConnectTimeout::parse_millis(100).expect("100ms must be admitted");
        assert_eq!(min_ok.as_millis(), 100);
        assert_eq!(min_ok.as_duration(), Duration::from_millis(100));

        let max_ok = BoundedPeerConnectTimeout::parse_millis(2_500).expect("2500ms must be admitted");
        assert_eq!(max_ok.as_millis(), 2_500);
        assert_eq!(max_ok.as_duration(), Duration::from_millis(2_500));

        assert_eq!(BoundedPeerConnectTimeout::parse_str(" 1250 ").expect("trimmed valid str").as_millis(), 1_250);

        for invalid in [0_u64, 1, 99, 2_501, 10_000, u64::MAX] {
            let err = BoundedPeerConnectTimeout::parse_millis(invalid).expect_err("out-of-bounds must reject");
            assert!(
                matches!(err, CasHttpError::TransportPolicyRejected(_)),
                "expected TransportPolicyRejected for {invalid}, got {err:?}"
            );
        }

        for bad_str in ["", "abc", "-100", "99", "2501", "10000"] {
            let err = BoundedPeerConnectTimeout::parse_str(bad_str).expect_err("invalid string must reject");
            assert!(
                matches!(err, CasHttpError::TransportPolicyRejected(_)),
                "expected TransportPolicyRejected for '{bad_str}', got {err:?}"
            );
        }
    }
}
