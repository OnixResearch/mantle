//! Pure-core Ed25519 capability-addressed UCAN tokens (`mantle.ucan.v1`).
//!
//! This module performs zero filesystem, environment, clock, or network I/O.
//! Every capability admission passes through [`verify_ucan_token`] and returns
//! a sealed [`VerifiedUcan`] witness whose fields are private and unforgeable
//! outside this module.
//!
//! # Security Invariant
//! [`VerifiedUcan`] has private fields and implements neither `Default` nor
//! `serde::Deserialize`, so external callers cannot forge a verified token:
//!
//! ```compile_fail
//! use crunch_rust_cache_core::ucan::VerifiedUcan;
//! let _forged = VerifiedUcan::default();
//! ```
//!
//! ```compile_fail
//! use crunch_rust_cache_core::ucan::{UcanCapability, UcanPayload, VerifiedUcan};
//! let payload = UcanPayload {
//!     schema: "mantle.ucan.v1".to_string(),
//!     issuer_key_hex: "00".repeat(32),
//!     audience: "aspen2".to_string(),
//!     capabilities: vec![UcanCapability::CasPut],
//!     resource_prefix: "/v1/cas/".to_string(),
//!     issued_at_secs: 100,
//!     expires_at_secs: 200,
//!     nonce_hex: "11".repeat(16),
//! };
//! let _forged = VerifiedUcan {
//!     payload,
//!     verified_capability: UcanCapability::CasPut,
//!     verified_resource: "/v1/cas/objects/aa".to_string(),
//!     verified_at_secs: 150,
//!     token_blake3_hex: "22".repeat(32),
//! };
//! ```

use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;
use core::str::FromStr;

use data_encoding::BASE64URL_NOPAD;
use data_encoding::HEXLOWER;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;

/// Canonical schema identifier for Mantle Ed25519 UCAN capability tokens.
pub const UCAN_SCHEMA_V1: &str = "mantle.ucan.v1";

/// Domain-separation prefix prepended to payload bytes before Ed25519 signing/verification.
pub const UCAN_SIGNING_DOMAIN_V1: &[u8] = b"mantle.ucan.v1\0";

/// Ed25519 key size in bytes.
pub const UCAN_ED25519_KEY_BYTES: usize = 32;

/// Ed25519 key size in lowercase hexadecimal characters.
pub const UCAN_ED25519_KEY_HEX_CHARS: usize = 64;

/// Ed25519 signature size in bytes.
pub const UCAN_ED25519_SIG_BYTES: usize = 64;

/// Ed25519 signature size in lowercase hexadecimal characters.
pub const UCAN_ED25519_SIG_HEX_CHARS: usize = 128;

/// Maximum serialized token length in bytes.
pub const UCAN_MAX_TOKEN_BYTES: usize = 16_384;

/// Maximum number of capabilities allowed in one UCAN payload.
pub const UCAN_MAX_CAPABILITIES: usize = 16;

/// Maximum string length for audience or resource fields.
pub const UCAN_MAX_STRING_BYTES: usize = 512;

/// Minimum nonce hex length (8 bytes = 16 lowercase hex chars).
pub const UCAN_MIN_NONCE_HEX_CHARS: usize = 16;

/// Maximum nonce hex length (64 bytes = 128 lowercase hex chars).
pub const UCAN_MAX_NONCE_HEX_CHARS: usize = 128;

/// Cryptographically attenuated Mantle capability grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum UcanCapability {
    /// Permission to upload content-addressed objects/entries to Aspen CAS (`PUT`).
    #[serde(rename = "cas:put")]
    CasPut,
    /// Permission to promote CAS artifacts across trust tiers.
    #[serde(rename = "cas:promote")]
    CasPromote,
    /// Permission to advance replicated CA root pointers.
    #[serde(rename = "root:set")]
    RootSet,
    /// Permission to append signed entries to the CA Merkle receipt chain.
    #[serde(rename = "receipt:append")]
    ReceiptAppend,
}

impl UcanCapability {
    /// Canonical wire string for this capability.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CasPut => "cas:put",
            Self::CasPromote => "cas:promote",
            Self::RootSet => "root:set",
            Self::ReceiptAppend => "receipt:append",
        }
    }
}

impl fmt::Display for UcanCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for UcanCapability {
    type Err = UcanError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "cas:put" => Ok(Self::CasPut),
            "cas:promote" => Ok(Self::CasPromote),
            "root:set" => Ok(Self::RootSet),
            "receipt:append" => Ok(Self::ReceiptAppend),
            other => Err(UcanError::InvalidPayload(format!("unknown-capability:{other}"))),
        }
    }
}

/// Signed UCAN payload (`mantle.ucan.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UcanPayload {
    pub schema: String,
    pub issuer_key_hex: String,
    pub audience: String,
    pub capabilities: Vec<UcanCapability>,
    pub resource_prefix: String,
    pub issued_at_secs: u64,
    pub expires_at_secs: u64,
    pub nonce_hex: String,
}

/// Fail-closed UCAN minting and verification errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UcanError {
    TokenTooLarge { size_bytes: usize, max_bytes: usize },
    MalformedToken(&'static str),
    InvalidKey(&'static str),
    InvalidPayload(String),
    InvalidSignature,
    IssuerMismatch,
    Expired { now_secs: u64, expires_at_secs: u64 },
    NotYetValid { now_secs: u64, issued_at_secs: u64 },
    MissingCapability { required: UcanCapability },
    ResourceDenied { requested: String, allowed_prefix: String },
    InvalidResource(String),
}

impl UcanError {
    /// Stable machine-readable error code for JSON/HTTP diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TokenTooLarge { .. } => "ucan-token-too-large",
            Self::MalformedToken(_) => "ucan-malformed-token",
            Self::InvalidKey(_) => "ucan-invalid-key",
            Self::InvalidPayload(_) => "ucan-invalid-payload",
            Self::InvalidSignature => "ucan-invalid-signature",
            Self::IssuerMismatch => "ucan-issuer-mismatch",
            Self::Expired { .. } => "ucan-expired",
            Self::NotYetValid { .. } => "ucan-not-yet-valid",
            Self::MissingCapability { .. } => "ucan-missing-capability",
            Self::ResourceDenied { .. } => "ucan-resource-denied",
            Self::InvalidResource(_) => "ucan-invalid-resource",
        }
    }

    /// HTTP status code (`401 Unauthorized` for credential/time/sig failure,
    /// `403 Forbidden` for insufficient capability or attenuated resource scope).
    #[must_use]
    pub const fn http_status_code(&self) -> u16 {
        match self {
            Self::MissingCapability { .. } | Self::ResourceDenied { .. } | Self::InvalidResource(_) => 403,
            Self::TokenTooLarge { .. }
            | Self::MalformedToken(_)
            | Self::InvalidKey(_)
            | Self::InvalidPayload(_)
            | Self::InvalidSignature
            | Self::IssuerMismatch
            | Self::Expired { .. }
            | Self::NotYetValid { .. } => 401,
        }
    }

    /// HTTP reason phrase corresponding to [`Self::http_status_code`].
    #[must_use]
    pub const fn http_reason_phrase(&self) -> &'static str {
        match self.http_status_code() {
            403 => "Forbidden",
            _ => "Unauthorized",
        }
    }
}

impl fmt::Display for UcanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TokenTooLarge { size_bytes, max_bytes } => {
                write!(formatter, "ucan-token-too-large:{size_bytes}>{max_bytes}")
            }
            Self::MalformedToken(detail) => write!(formatter, "ucan-malformed-token:{detail}"),
            Self::InvalidKey(detail) => write!(formatter, "ucan-invalid-key:{detail}"),
            Self::InvalidPayload(detail) => write!(formatter, "ucan-invalid-payload:{detail}"),
            Self::InvalidSignature => write!(formatter, "ucan-invalid-signature"),
            Self::IssuerMismatch => write!(formatter, "ucan-issuer-mismatch"),
            Self::Expired {
                now_secs,
                expires_at_secs,
            } => {
                write!(formatter, "ucan-expired:now={now_secs}>=exp={expires_at_secs}")
            }
            Self::NotYetValid {
                now_secs,
                issued_at_secs,
            } => {
                write!(formatter, "ucan-not-yet-valid:now={now_secs}<iat={issued_at_secs}")
            }
            Self::MissingCapability { required } => {
                write!(formatter, "ucan-missing-capability:{required}")
            }
            Self::ResourceDenied {
                requested,
                allowed_prefix,
            } => {
                write!(formatter, "ucan-resource-denied:requested={requested}:allowed={allowed_prefix}")
            }
            Self::InvalidResource(resource) => write!(formatter, "ucan-invalid-resource:{resource}"),
        }
    }
}

impl Error for UcanError {}

/// Sealed, unforgeable witness proving that an Ed25519 UCAN token passed
/// cryptographic signature verification, temporal validity checks, capability
/// presence checks, and path-attenuation checks.
///
/// All fields are private; this type can only be constructed inside this module
/// by [`verify_ucan_token`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUcan {
    payload: UcanPayload,
    verified_capability: UcanCapability,
    verified_resource: String,
    verified_at_secs: u64,
    token_blake3_hex: String,
}

impl VerifiedUcan {
    /// Borrow the verified UCAN payload.
    #[must_use]
    pub const fn payload(&self) -> &UcanPayload {
        &self.payload
    }

    /// Borrow the verified 64-hex lowercase Ed25519 issuer public key.
    #[must_use]
    pub fn issuer_key_hex(&self) -> &str {
        &self.payload.issuer_key_hex
    }

    /// Borrow the verified audience identifier.
    #[must_use]
    pub fn audience(&self) -> &str {
        &self.payload.audience
    }

    /// Borrow all capabilities granted by this verified token.
    #[must_use]
    pub fn capabilities(&self) -> &[UcanCapability] {
        &self.payload.capabilities
    }

    /// Borrow the verified resource prefix attenuation rule.
    #[must_use]
    pub fn resource_prefix(&self) -> &str {
        &self.payload.resource_prefix
    }

    /// Return the token issue timestamp in Unix seconds.
    #[must_use]
    pub const fn issued_at_secs(&self) -> u64 {
        self.payload.issued_at_secs
    }

    /// Return the token expiration timestamp in Unix seconds.
    #[must_use]
    pub const fn expires_at_secs(&self) -> u64 {
        self.payload.expires_at_secs
    }

    /// Return the specific capability verified by [`verify_ucan_token`].
    #[must_use]
    pub const fn verified_capability(&self) -> UcanCapability {
        self.verified_capability
    }

    /// Borrow the specific resource path verified by [`verify_ucan_token`].
    #[must_use]
    pub fn verified_resource(&self) -> &str {
        &self.verified_resource
    }

    /// Return the timestamp in Unix seconds at which this witness was verified.
    #[must_use]
    pub const fn verified_at_secs(&self) -> u64 {
        self.verified_at_secs
    }

    /// Borrow the 64-hex BLAKE3 digest of the verified token string.
    #[must_use]
    pub fn token_blake3_hex(&self) -> &str {
        &self.token_blake3_hex
    }
}

/// Encode a 32-byte Ed25519 key as a 64-character lowercase hexadecimal string.
#[must_use]
pub fn encode_ed25519_key_hex(bytes: &[u8; UCAN_ED25519_KEY_BYTES]) -> String {
    let encoded = HEXLOWER.encode(bytes);
    assert_eq!(encoded.len(), UCAN_ED25519_KEY_HEX_CHARS);
    assert!(encoded.bytes().all(|byte| !byte.is_ascii_uppercase()));
    encoded
}

/// Decode a strict 64-character lowercase hexadecimal Ed25519 key into 32 bytes.
pub fn decode_ed25519_key_hex(raw: &str) -> Result<[u8; UCAN_ED25519_KEY_BYTES], UcanError> {
    let trimmed = raw.trim();
    if trimmed.len() != UCAN_ED25519_KEY_HEX_CHARS {
        return Err(UcanError::InvalidKey("expected-64-hex-chars"));
    }
    if !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()) {
        return Err(UcanError::InvalidKey("expected-lowercase-hex"));
    }
    let decoded = HEXLOWER.decode(trimmed.as_bytes()).map_err(|_| UcanError::InvalidKey("invalid-hex"))?;
    let key_bytes: [u8; UCAN_ED25519_KEY_BYTES] =
        decoded.try_into().map_err(|_| UcanError::InvalidKey("invalid-key-length"))?;
    assert_eq!(key_bytes.len(), UCAN_ED25519_KEY_BYTES);
    assert_eq!(HEXLOWER.encode(&key_bytes), trimmed);
    Ok(key_bytes)
}

/// Mint a signed Ed25519 UCAN token (`<base64url_nopad_payload>.<128_hex_sig>`).
///
/// Domain-separates the signature over `"mantle.ucan.v1\0" || payload_json_bytes`.
/// Fails closed if `payload` has an invalid schema, zero/negative TTL, empty
/// capabilities, invalid resource prefix, or `issuer_key_hex` mismatching
/// `signing_key_bytes`.
pub fn mint_ucan_token(
    signing_key_bytes: &[u8; UCAN_ED25519_KEY_BYTES],
    payload: &UcanPayload,
) -> Result<String, UcanError> {
    validate_ucan_payload(payload)?;
    let signing_key = SigningKey::from_bytes(signing_key_bytes);
    let expected_issuer_hex = encode_ed25519_key_hex(&signing_key.verifying_key().to_bytes());
    if payload.issuer_key_hex != expected_issuer_hex {
        return Err(UcanError::IssuerMismatch);
    }

    let payload_bytes =
        serde_json::to_vec(payload).map_err(|err| UcanError::InvalidPayload(format!("json-encode:{err}")))?;
    let message = build_signing_message(&payload_bytes)?;
    let signature = signing_key.sign(&message);
    let sig_hex = HEXLOWER.encode(&signature.to_bytes());
    let payload_b64 = BASE64URL_NOPAD.encode(&payload_bytes);
    let token = format!("{payload_b64}.{sig_hex}");
    if token.len() > UCAN_MAX_TOKEN_BYTES {
        return Err(UcanError::TokenTooLarge {
            size_bytes: token.len(),
            max_bytes: UCAN_MAX_TOKEN_BYTES,
        });
    }

    assert_eq!(sig_hex.len(), UCAN_ED25519_SIG_HEX_CHARS);
    assert!(token.len() <= UCAN_MAX_TOKEN_BYTES);
    Ok(token)
}

/// Verify an Ed25519 UCAN token fail-closed and return a sealed [`VerifiedUcan`] witness.
///
/// Enforces:
/// 1. Strict `<payload_b64url>.<128_hex_sig>` structure and bounded size.
/// 2. Strict Ed25519 signature verification over `"mantle.ucan.v1\0" || payload_bytes`.
/// 3. Payload schema (`"mantle.ucan.v1"`), issuer public key match, and non-zero TTL.
/// 4. Temporal window: `now_secs >= issued_at_secs && now_secs < expires_at_secs`.
/// 5. Capability attenuation: `required_cap` is present in `payload.capabilities`.
/// 6. Resource attenuation: `requested_resource` is path-safe (rejects `..`) and matches
///    `payload.resource_prefix`.
pub fn verify_ucan_token(
    token: &str,
    verifying_key_bytes: &[u8; UCAN_ED25519_KEY_BYTES],
    required_cap: UcanCapability,
    requested_resource: &str,
    now_secs: u64,
) -> Result<VerifiedUcan, UcanError> {
    if token.is_empty() {
        return Err(UcanError::MalformedToken("empty-token"));
    }
    if token.len() > UCAN_MAX_TOKEN_BYTES {
        return Err(UcanError::TokenTooLarge {
            size_bytes: token.len(),
            max_bytes: UCAN_MAX_TOKEN_BYTES,
        });
    }

    let (payload_b64, sig_hex) = split_token_segments(token)?;
    let sig_bytes = decode_signature_hex(sig_hex)?;
    let payload_bytes = decode_canonical_payload(payload_b64)?;

    let verifying_key =
        VerifyingKey::from_bytes(verifying_key_bytes).map_err(|_| UcanError::InvalidKey("invalid-ed25519-point"))?;
    let signature = Signature::from_bytes(&sig_bytes);
    let message = build_signing_message(&payload_bytes)?;
    verifying_key.verify_strict(&message, &signature).map_err(|_| UcanError::InvalidSignature)?;

    let payload: UcanPayload = serde_json::from_slice(&payload_bytes)
        .map_err(|err| UcanError::InvalidPayload(format!("json-decode:{err}")))?;
    validate_ucan_payload(&payload)?;

    let trusted_key_hex = encode_ed25519_key_hex(verifying_key_bytes);
    if payload.issuer_key_hex != trusted_key_hex {
        return Err(UcanError::IssuerMismatch);
    }

    if now_secs < payload.issued_at_secs {
        return Err(UcanError::NotYetValid {
            now_secs,
            issued_at_secs: payload.issued_at_secs,
        });
    }
    if now_secs >= payload.expires_at_secs {
        return Err(UcanError::Expired {
            now_secs,
            expires_at_secs: payload.expires_at_secs,
        });
    }

    validate_requested_resource(requested_resource)?;

    if !payload.capabilities.contains(&required_cap) {
        return Err(UcanError::MissingCapability { required: required_cap });
    }
    if !resource_matches_prefix(requested_resource, &payload.resource_prefix) {
        return Err(UcanError::ResourceDenied {
            requested: requested_resource.to_string(),
            allowed_prefix: payload.resource_prefix,
        });
    }

    let token_blake3_hex = blake3::hash(token.as_bytes()).to_hex().to_string();
    assert!(now_secs >= payload.issued_at_secs);
    assert!(now_secs < payload.expires_at_secs);
    Ok(VerifiedUcan {
        payload,
        verified_capability: required_cap,
        verified_resource: requested_resource.to_string(),
        verified_at_secs: now_secs,
        token_blake3_hex,
    })
}

/// Parse an HTTP `Authorization` header value of the form `"Ucan <token>"`.
///
/// Returns `Some(token)` only when the scheme is `"Ucan"` (ASCII case-insensitive)
/// and `<token>` is non-empty with no internal whitespace or control bytes.
#[must_use]
pub fn parse_ucan_authorization_header(header_value: &str) -> Option<&str> {
    let trimmed = header_value.trim();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let scheme = parts.next()?;
    let rest = parts.next()?.trim();
    if !scheme.eq_ignore_ascii_case("ucan") {
        return None;
    }
    if rest.is_empty() || rest.bytes().any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control()) {
        return None;
    }
    assert!(!rest.is_empty());
    assert!(!rest.bytes().any(|byte| byte.is_ascii_whitespace()));
    Some(rest)
}

fn split_token_segments(token: &str) -> Result<(&str, &str), UcanError> {
    let Some((payload_b64, sig_hex)) = token.split_once('.') else {
        return Err(UcanError::MalformedToken("missing-separator"));
    };
    if payload_b64.is_empty() || sig_hex.is_empty() {
        return Err(UcanError::MalformedToken("empty-segment"));
    }
    if sig_hex.contains('.') {
        return Err(UcanError::MalformedToken("extra-separator"));
    }
    assert!(!payload_b64.is_empty());
    assert!(!sig_hex.is_empty());
    Ok((payload_b64, sig_hex))
}

fn decode_signature_hex(sig_hex: &str) -> Result<[u8; UCAN_ED25519_SIG_BYTES], UcanError> {
    if sig_hex.len() != UCAN_ED25519_SIG_HEX_CHARS {
        return Err(UcanError::MalformedToken("invalid-signature-length"));
    }
    if !sig_hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()) {
        return Err(UcanError::MalformedToken("signature-must-be-lowercase-hex"));
    }
    let decoded = HEXLOWER
        .decode(sig_hex.as_bytes())
        .map_err(|_| UcanError::MalformedToken("invalid-signature-hex"))?;
    let sig_bytes: [u8; UCAN_ED25519_SIG_BYTES] =
        decoded.try_into().map_err(|_| UcanError::MalformedToken("invalid-signature-length"))?;
    assert_eq!(sig_bytes.len(), UCAN_ED25519_SIG_BYTES);
    assert_eq!(HEXLOWER.encode(&sig_bytes), sig_hex);
    Ok(sig_bytes)
}

fn decode_canonical_payload(payload_b64: &str) -> Result<Vec<u8>, UcanError> {
    let payload_bytes = BASE64URL_NOPAD
        .decode(payload_b64.as_bytes())
        .map_err(|_| UcanError::MalformedToken("invalid-payload-encoding"))?;
    if payload_bytes.is_empty() {
        return Err(UcanError::MalformedToken("empty-payload"));
    }
    if BASE64URL_NOPAD.encode(&payload_bytes) != payload_b64 {
        return Err(UcanError::MalformedToken("non-canonical-payload-encoding"));
    }
    assert!(!payload_bytes.is_empty());
    assert_eq!(BASE64URL_NOPAD.encode(&payload_bytes), payload_b64);
    Ok(payload_bytes)
}

fn build_signing_message(payload_bytes: &[u8]) -> Result<Vec<u8>, UcanError> {
    let total_len = UCAN_SIGNING_DOMAIN_V1
        .len()
        .checked_add(payload_bytes.len())
        .ok_or(UcanError::MalformedToken("signing-message-overflow"))?;
    if total_len > UCAN_MAX_TOKEN_BYTES {
        return Err(UcanError::TokenTooLarge {
            size_bytes: total_len,
            max_bytes: UCAN_MAX_TOKEN_BYTES,
        });
    }
    let mut message = Vec::with_capacity(total_len);
    message.extend_from_slice(UCAN_SIGNING_DOMAIN_V1);
    message.extend_from_slice(payload_bytes);
    assert_eq!(message.len(), total_len);
    assert!(message.starts_with(UCAN_SIGNING_DOMAIN_V1));
    Ok(message)
}

fn validate_ucan_payload(payload: &UcanPayload) -> Result<(), UcanError> {
    if payload.schema != UCAN_SCHEMA_V1 {
        return Err(UcanError::InvalidPayload(format!("unsupported-schema:{}", payload.schema)));
    }
    let issuer_bytes = decode_ed25519_key_hex(&payload.issuer_key_hex)?;
    VerifyingKey::from_bytes(&issuer_bytes).map_err(|_| UcanError::InvalidKey("invalid-issuer-ed25519-point"))?;

    if payload.audience.is_empty()
        || payload.audience.len() > UCAN_MAX_STRING_BYTES
        || payload.audience.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(UcanError::InvalidPayload("invalid-audience".to_string()));
    }
    if payload.capabilities.is_empty() || payload.capabilities.len() > UCAN_MAX_CAPABILITIES {
        return Err(UcanError::InvalidPayload("invalid-capabilities-count".to_string()));
    }
    validate_resource_prefix(&payload.resource_prefix)?;
    if payload.expires_at_secs <= payload.issued_at_secs {
        return Err(UcanError::InvalidPayload("non-positive-ttl".to_string()));
    }
    validate_nonce_hex(&payload.nonce_hex)?;

    assert_eq!(payload.schema, UCAN_SCHEMA_V1);
    assert!(payload.expires_at_secs > payload.issued_at_secs);
    Ok(())
}

fn validate_nonce_hex(nonce_hex: &str) -> Result<(), UcanError> {
    let is_even = nonce_hex.len().is_multiple_of(2);
    let is_in_bounds = nonce_hex.len() >= UCAN_MIN_NONCE_HEX_CHARS && nonce_hex.len() <= UCAN_MAX_NONCE_HEX_CHARS;
    let is_lower_hex = nonce_hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !is_even || !is_in_bounds || !is_lower_hex {
        return Err(UcanError::InvalidPayload("invalid-nonce-hex".to_string()));
    }
    assert!(nonce_hex.len() >= UCAN_MIN_NONCE_HEX_CHARS);
    assert!(nonce_hex.len() <= UCAN_MAX_NONCE_HEX_CHARS);
    Ok(())
}

fn validate_resource_prefix(prefix: &str) -> Result<(), UcanError> {
    if prefix == "*" {
        return Ok(());
    }
    validate_path_string(prefix, false)
}

fn validate_requested_resource(resource: &str) -> Result<(), UcanError> {
    validate_path_string(resource, true)
}

fn validate_path_string(path: &str, is_requested_resource: bool) -> Result<(), UcanError> {
    let reject = |reason: &str| {
        if is_requested_resource {
            UcanError::InvalidResource(format!("{reason}:{path}"))
        } else {
            UcanError::InvalidPayload(format!("invalid-resource-prefix:{reason}"))
        }
    };
    if path.is_empty() || path.len() > UCAN_MAX_STRING_BYTES {
        return Err(reject("length"));
    }
    if !path.starts_with('/') {
        return Err(reject("must-be-absolute"));
    }
    if path.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()) {
        return Err(reject("forbidden-whitespace-or-control"));
    }
    if path.contains('\\') || path.contains('?') || path.contains('#') || path.contains("..") {
        return Err(reject("forbidden-path-sequence"));
    }
    if path.split('/').any(|segment| segment == "." || segment == "..") {
        return Err(reject("dot-segment"));
    }
    assert!(path.starts_with('/'));
    assert!(!path.contains(".."));
    Ok(())
}

fn resource_matches_prefix(requested_resource: &str, allowed_prefix: &str) -> bool {
    assert!(requested_resource.starts_with('/'));
    assert!(!requested_resource.contains(".."));
    if allowed_prefix == "*" {
        return true;
    }
    if requested_resource == allowed_prefix {
        return true;
    }
    if allowed_prefix.ends_with('/') {
        return requested_resource.starts_with(allowed_prefix);
    }
    requested_resource.starts_with(allowed_prefix)
        && requested_resource.as_bytes().get(allowed_prefix.len()) == Some(&b'/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_signing_key(seed_byte: u8) -> [u8; UCAN_ED25519_KEY_BYTES] {
        [seed_byte; UCAN_ED25519_KEY_BYTES]
    }

    fn verifying_key_bytes_for(seed: &[u8; UCAN_ED25519_KEY_BYTES]) -> [u8; UCAN_ED25519_KEY_BYTES] {
        SigningKey::from_bytes(seed).verifying_key().to_bytes()
    }

    fn sample_payload(
        seed: &[u8; UCAN_ED25519_KEY_BYTES],
        capabilities: Vec<UcanCapability>,
        resource_prefix: &str,
        issued_at_secs: u64,
        expires_at_secs: u64,
    ) -> UcanPayload {
        let vk = verifying_key_bytes_for(seed);
        UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: encode_ed25519_key_hex(&vk),
            audience: "aspen2".to_string(),
            capabilities,
            resource_prefix: resource_prefix.to_string(),
            issued_at_secs,
            expires_at_secs,
            nonce_hex: "a1b2c3d4e5f60718293a4b5c6d7e8f90".to_string(),
        }
    }

    #[test]
    fn mint_and_verify_roundtrip_all_capabilities() {
        let seed = test_signing_key(7);
        let vk = verifying_key_bytes_for(&seed);
        let caps = vec![
            UcanCapability::CasPut,
            UcanCapability::CasPromote,
            UcanCapability::RootSet,
            UcanCapability::ReceiptAppend,
        ];
        let payload = sample_payload(&seed, caps.clone(), "/v1/cas/", 1_700_000_000, 1_700_003_600);
        let token = mint_ucan_token(&seed, &payload).expect("mint valid ucan");

        let (b64_part, sig_part) = token.split_once('.').expect("dot separated token");
        assert!(!b64_part.is_empty());
        assert_eq!(sig_part.len(), UCAN_ED25519_SIG_HEX_CHARS);

        for cap in caps {
            let verified = verify_ucan_token(
                &token,
                &vk,
                cap,
                "/v1/cas/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1_700_000_100,
            )
            .expect("verify minted ucan");
            assert_eq!(verified.verified_capability(), cap);
            assert_eq!(verified.audience(), "aspen2");
            assert_eq!(verified.issuer_key_hex(), encode_ed25519_key_hex(&vk));
            assert_eq!(verified.resource_prefix(), "/v1/cas/");
            assert_eq!(verified.issued_at_secs(), 1_700_000_000);
            assert_eq!(verified.expires_at_secs(), 1_700_003_600);
            assert_eq!(verified.verified_at_secs(), 1_700_000_100);
            assert_eq!(verified.token_blake3_hex().len(), 64);
        }
    }

    #[test]
    fn rejects_expired_future_and_zero_ttl_tokens() {
        let seed = test_signing_key(11);
        let vk = verifying_key_bytes_for(&seed);

        let zero_ttl = sample_payload(&seed, vec![UcanCapability::CasPut], "*", 1000, 1000);
        assert!(matches!(mint_ucan_token(&seed, &zero_ttl), Err(UcanError::InvalidPayload(_))));

        let inverted_ttl = sample_payload(&seed, vec![UcanCapability::CasPut], "*", 1000, 999);
        assert!(matches!(mint_ucan_token(&seed, &inverted_ttl), Err(UcanError::InvalidPayload(_))));

        let payload = sample_payload(&seed, vec![UcanCapability::CasPut], "*", 1000, 2000);
        let token = mint_ucan_token(&seed, &payload).expect("mint");

        // Exact lower bound is valid.
        verify_ucan_token(&token, &vk, UcanCapability::CasPut, "/v1/cas/objects/aa", 1000)
            .expect("issued_at boundary valid");
        // One second before expires_at is valid.
        verify_ucan_token(&token, &vk, UcanCapability::CasPut, "/v1/cas/objects/aa", 1999)
            .expect("before expires_at valid");
        // Exact expires_at is expired (half-open interval [iat, exp)).
        let err_at_exp = verify_ucan_token(&token, &vk, UcanCapability::CasPut, "/v1/cas/objects/aa", 2000)
            .expect_err("expires_at must reject");
        assert!(matches!(err_at_exp, UcanError::Expired { .. }));
        assert_eq!(err_at_exp.http_status_code(), 401);

        // Before issued_at is rejected.
        let err_future = verify_ucan_token(&token, &vk, UcanCapability::CasPut, "/v1/cas/objects/aa", 999)
            .expect_err("future token must reject");
        assert!(matches!(err_future, UcanError::NotYetValid { .. }));
        assert_eq!(err_future.http_status_code(), 401);
    }

    #[test]
    fn rejects_wrong_key_tampered_signature_and_tampered_payload() {
        let seed = test_signing_key(21);
        let wrong_seed = test_signing_key(22);
        let vk = verifying_key_bytes_for(&seed);
        let wrong_vk = verifying_key_bytes_for(&wrong_seed);

        let payload = sample_payload(&seed, vec![UcanCapability::CasPut], "/v1/cas/", 100, 500);
        let token = mint_ucan_token(&seed, &payload).expect("mint");

        let wrong_key_err = verify_ucan_token(&token, &wrong_vk, UcanCapability::CasPut, "/v1/cas/objects/aa", 200)
            .expect_err("wrong key must reject");
        assert_eq!(wrong_key_err, UcanError::InvalidSignature);

        // Flip a nibble in signature.
        let (p, s) = token.split_once('.').unwrap();
        let flipped_first = if s.starts_with('0') { '1' } else { '0' };
        let bad_sig_token = format!("{p}.{flipped_first}{}", &s[1..]);
        let bad_sig_err = verify_ucan_token(&bad_sig_token, &vk, UcanCapability::CasPut, "/v1/cas/objects/aa", 200)
            .expect_err("tampered sig must reject");
        assert_eq!(bad_sig_err, UcanError::InvalidSignature);

        // Swap payload for another valid payload while keeping old signature.
        let payload2 = sample_payload(&seed, vec![UcanCapability::CasPut], "*", 100, 9999);
        let p2 = BASE64URL_NOPAD.encode(&serde_json::to_vec(&payload2).unwrap());
        let swapped = format!("{p2}.{s}");
        let swapped_err = verify_ucan_token(&swapped, &vk, UcanCapability::CasPut, "/v1/cas/objects/aa", 200)
            .expect_err("tampered payload must reject");
        assert_eq!(swapped_err, UcanError::InvalidSignature);
    }

    #[test]
    fn enforces_capability_and_resource_attenuation_and_rejects_traversal() {
        let seed = test_signing_key(33);
        let vk = verifying_key_bytes_for(&seed);

        let payload = sample_payload(&seed, vec![UcanCapability::ReceiptAppend], "/v1/cas/eval-cache/", 100, 500);
        let token = mint_ucan_token(&seed, &payload).expect("mint");

        let missing_cap = verify_ucan_token(&token, &vk, UcanCapability::CasPut, "/v1/cas/eval-cache/aa.json", 200)
            .expect_err("missing cas:put must reject");
        assert_eq!(missing_cap, UcanError::MissingCapability {
            required: UcanCapability::CasPut
        });
        assert_eq!(missing_cap.http_status_code(), 403);

        let scope_err = verify_ucan_token(&token, &vk, UcanCapability::ReceiptAppend, "/v1/cas/objects/aa", 200)
            .expect_err("narrowed prefix must reject objects path");
        assert!(matches!(scope_err, UcanError::ResourceDenied { .. }));
        assert_eq!(scope_err.http_status_code(), 403);

        // Prefix without trailing slash enforces segment boundary.
        let no_slash_payload = sample_payload(&seed, vec![UcanCapability::CasPut], "/v1/cas/eval-cache", 100, 500);
        let no_slash_token = mint_ucan_token(&seed, &no_slash_payload).expect("mint");
        verify_ucan_token(&no_slash_token, &vk, UcanCapability::CasPut, "/v1/cas/eval-cache/item.json", 200)
            .expect("child path matches segment boundary");
        let sibling_err =
            verify_ucan_token(&no_slash_token, &vk, UcanCapability::CasPut, "/v1/cas/eval-cache-evil/item.json", 200)
                .expect_err("sibling prefix confusion must be rejected");
        assert!(matches!(sibling_err, UcanError::ResourceDenied { .. }));

        // Path traversal rejected even under wildcard "*".
        let wildcard_payload = sample_payload(&seed, vec![UcanCapability::CasPut], "*", 100, 500);
        let wildcard_token = mint_ucan_token(&seed, &wildcard_payload).expect("mint");
        for bad_resource in [
            "/v1/cas/../etc/passwd",
            "/v1/cas/objects/..",
            "relative/path",
            "/v1/cas/./objects/aa",
            "/v1/cas/objects/aa?x=1",
            "/v1/cas/objects/aa\\bb",
        ] {
            let err = verify_ucan_token(&wildcard_token, &vk, UcanCapability::CasPut, bad_resource, 200)
                .expect_err("path traversal must be rejected");
            assert!(matches!(err, UcanError::InvalidResource(_)), "expected InvalidResource for {bad_resource}");
            assert_eq!(err.http_status_code(), 403);
        }
    }

    #[test]
    fn parses_ucan_authorization_header_strictly() {
        assert_eq!(parse_ucan_authorization_header("Ucan abc.123"), Some("abc.123"));
        assert_eq!(parse_ucan_authorization_header("  ucan   abc.123  "), Some("abc.123"));
        assert_eq!(parse_ucan_authorization_header("UCAN tok.sig"), Some("tok.sig"));
        assert_eq!(parse_ucan_authorization_header("Bearer secret"), None);
        assert_eq!(parse_ucan_authorization_header("Ucan "), None);
        assert_eq!(parse_ucan_authorization_header("Ucan"), None);
        assert_eq!(parse_ucan_authorization_header("Ucan two tokens"), None);
        assert_eq!(parse_ucan_authorization_header(""), None);
    }
}
