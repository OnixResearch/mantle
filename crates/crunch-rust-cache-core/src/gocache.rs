//! Pure Go 1.24+ `GOCACHEPROG` JSON-lines wire protocol types, bounded
//! validation, and canonical Mantle cache key derivation.
//!
//! This module performs zero filesystem, environment, process, clock, or
//! network I/O. All I/O and storage orchestration lives in
//! `crunch-rustc-wrapper::gocache`.

use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use data_encoding::BASE64;
use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;

/// Exact Go 1.24+ `GOCACHEPROG` handshake line emitted immediately on startup.
pub const GOCACHEPROG_HANDSHAKE_JSON: &str = r#"{"KnownCommands":["get","put","close"]}"#;

/// Maximum byte length of a single JSON-lines request/response header frame (1 MiB).
pub const MAX_GOCACHE_LINE_BYTES: usize = 1024 * 1024;

/// Maximum decoded byte length of a Go `ActionID` or `OutputID` (64 bytes).
pub const MAX_GOCACHE_ID_BYTES: usize = 64;

/// Maximum decoded byte length of a Go cache object body (512 MiB).
pub const MAX_GOCACHE_BODY_BYTES: usize = 512 * 1024 * 1024;

/// Canonical Mantle cache key prefix for Go action entries.
pub const GO_ACTION_KEY_PREFIX: &str = "go/a/";

/// Canonical Mantle cache key prefix for Go output entries.
pub const GO_OUTPUT_KEY_PREFIX: &str = "go/o/";

/// Expected length of a lowercase hexadecimal BLAKE3 digest.
const BLAKE3_HEX_LEN: usize = 64;

/// Supported `GOCACHEPROG` commands advertised in [`GOCACHEPROG_HANDSHAKE_JSON`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgCommand {
    /// Look up an `ActionID` and return its cached `OutputID` and `DiskPath`.
    Get,
    /// Store an `(ActionID, OutputID, Body)` entry and return its `DiskPath`.
    Put,
    /// Flush pending work and terminate the `GOCACHEPROG` session cleanly.
    Close,
}

impl ProgCommand {
    /// Canonical lowercase wire command name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Put => "put",
            Self::Close => "close",
        }
    }

    /// Parses a wire command string into a [`ProgCommand`].
    pub fn parse(raw: &str) -> Result<Self, GoCacheCoreError> {
        match raw {
            "get" => Ok(Self::Get),
            "put" => Ok(Self::Put),
            "close" => Ok(Self::Close),
            other => Err(GoCacheCoreError::UnknownCommand(other.to_string())),
        }
    }
}

impl fmt::Display for ProgCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Go 1.24+ `GOCACHEPROG` JSON request message read from stdin.
///
/// Field names match Go's `encoding/json` serialization of `ProgRequest` where
/// `[]byte` fields (`ActionID`, `OutputID`/`ObjectID`) are encoded as standard
/// padded base64 strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgRequest {
    #[serde(rename = "ID")]
    pub id: i64,
    #[serde(rename = "Command")]
    pub command: String,
    #[serde(rename = "ActionID", default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(
        rename = "OutputID",
        alias = "ObjectID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub output_id: Option<String>,
    #[serde(rename = "Body", default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(rename = "BodySize", default, skip_serializing_if = "Option::is_none")]
    pub body_size: Option<i64>,
}

impl ProgRequest {
    /// Parses `self.command` into a supported [`ProgCommand`].
    pub fn parsed_command(&self) -> Result<ProgCommand, GoCacheCoreError> {
        ProgCommand::parse(&self.command)
    }

    /// Validates `self.body_size` against `max_body_bytes` and returns the
    /// expected decoded byte length (0 when omitted).
    pub fn validated_body_size(&self, max_body_bytes: usize) -> Result<usize, GoCacheCoreError> {
        let Some(raw) = self.body_size else {
            return Ok(0);
        };
        validate_body_size(raw, max_body_bytes)
    }
}

/// Go 1.24+ `GOCACHEPROG` JSON response message written to stdout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgResponse {
    #[serde(rename = "ID", default, skip_serializing_if = "is_zero_i64")]
    pub id: i64,
    #[serde(rename = "Err", default, skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
    #[serde(rename = "KnownCommands", default, skip_serializing_if = "Option::is_none")]
    pub known_commands: Option<Vec<String>>,
    #[serde(rename = "Miss", default, skip_serializing_if = "is_false")]
    pub miss: bool,
    #[serde(rename = "OutputID", default, skip_serializing_if = "Option::is_none")]
    pub output_id: Option<String>,
    #[serde(rename = "Size", default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    #[serde(rename = "Time", default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(rename = "DiskPath", default, skip_serializing_if = "Option::is_none")]
    pub disk_path: Option<String>,
}

impl ProgResponse {
    /// Constructs the initial `GOCACHEPROG` handshake response advertising
    /// `["get", "put", "close"]`.
    #[must_use]
    pub fn handshake() -> Self {
        Self {
            known_commands: Some(vec![
                ProgCommand::Get.as_str().to_string(),
                ProgCommand::Put.as_str().to_string(),
                ProgCommand::Close.as_str().to_string(),
            ]),
            ..Self::default()
        }
    }

    /// Constructs a cache miss response for request `id`.
    #[must_use]
    pub fn miss(id: i64) -> Self {
        Self {
            id,
            miss: true,
            ..Self::default()
        }
    }

    /// Constructs a cache hit response for request `id`.
    #[must_use]
    pub fn hit(id: i64, output_id_b64: String, size: i64, time_rfc3339: Option<String>, disk_path: String) -> Self {
        Self {
            id,
            output_id: Some(output_id_b64),
            size: Some(size),
            time: time_rfc3339,
            disk_path: Some(disk_path),
            ..Self::default()
        }
    }

    /// Constructs a successful `put` response carrying the materialized `DiskPath`.
    #[must_use]
    pub fn put_ok(id: i64, disk_path: String) -> Self {
        Self {
            id,
            disk_path: Some(disk_path),
            ..Self::default()
        }
    }

    /// Constructs a successful `close` acknowledgement for request `id`.
    #[must_use]
    pub fn close_ok(id: i64) -> Self {
        Self { id, ..Self::default() }
    }

    /// Constructs an error response for request `id` while keeping the session alive.
    #[must_use]
    pub fn error(id: i64, message: impl Into<String>) -> Self {
        Self {
            id,
            err: Some(message.into()),
            ..Self::default()
        }
    }
}

/// Pure validation and wire-protocol error for `GOCACHEPROG` framing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoCacheCoreError {
    /// Input JSON line exceeded the configured frame limit.
    LineTooLarge { actual: usize, max: usize },
    /// Serialized response JSON line exceeded [`MAX_GOCACHE_LINE_BYTES`].
    ResponseTooLarge { actual: usize, max: usize },
    /// Malformed JSON syntax or schema mismatch.
    InvalidJson(String),
    /// Request named a `Command` outside `get`, `put`, `close`.
    UnknownCommand(String),
    /// Required request field was absent.
    MissingField(&'static str),
    /// Decoded `ActionID` or `OutputID` was empty.
    EmptyId,
    /// Decoded `ActionID` or `OutputID` exceeded [`MAX_GOCACHE_ID_BYTES`].
    IdTooLarge { actual: usize, max: usize },
    /// Standard base64 decoding failed.
    InvalidBase64(String),
    /// Negative `BodySize` value.
    NegativeBodySize(i64),
    /// Body exceeded the configured maximum byte size.
    BodyTooLarge { actual: u64, max: usize },
    /// Decoded body byte length did not match declared `BodySize`.
    BodySizeMismatch { expected: usize, actual: usize },
}

impl fmt::Display for GoCacheCoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLarge { actual, max } => {
                write!(formatter, "gocache line too large: {actual} bytes (max {max})")
            }
            Self::ResponseTooLarge { actual, max } => {
                write!(formatter, "gocache response too large: {actual} bytes (max {max})")
            }
            Self::InvalidJson(reason) => write!(formatter, "invalid gocache json: {reason}"),
            Self::UnknownCommand(cmd) => write!(formatter, "unknown gocache command: {cmd}"),
            Self::MissingField(field) => write!(formatter, "missing required gocache field: {field}"),
            Self::EmptyId => formatter.write_str("gocache id must not be empty"),
            Self::IdTooLarge { actual, max } => {
                write!(formatter, "gocache id too large: {actual} bytes (max {max})")
            }
            Self::InvalidBase64(reason) => write!(formatter, "invalid gocache base64: {reason}"),
            Self::NegativeBodySize(size) => write!(formatter, "negative gocache BodySize: {size}"),
            Self::BodyTooLarge { actual, max } => {
                write!(formatter, "gocache body too large: {actual} bytes (max {max})")
            }
            Self::BodySizeMismatch { expected, actual } => {
                write!(formatter, "gocache body size mismatch: expected {expected} bytes, got {actual}")
            }
        }
    }
}

impl Error for GoCacheCoreError {}

/// Decodes a Go standard-base64 `ActionID` or `OutputID` and enforces
/// `1..=MAX_GOCACHE_ID_BYTES`.
pub fn decode_go_id_b64(b64: &str) -> Result<Vec<u8>, GoCacheCoreError> {
    if b64.is_empty() {
        return Err(GoCacheCoreError::EmptyId);
    }
    if b64.len() > MAX_GOCACHE_LINE_BYTES {
        return Err(GoCacheCoreError::IdTooLarge {
            actual: b64.len(),
            max: MAX_GOCACHE_ID_BYTES,
        });
    }
    let decoded = BASE64.decode(b64.as_bytes()).map_err(|err| GoCacheCoreError::InvalidBase64(err.to_string()))?;
    if decoded.is_empty() {
        return Err(GoCacheCoreError::EmptyId);
    }
    if decoded.len() > MAX_GOCACHE_ID_BYTES {
        return Err(GoCacheCoreError::IdTooLarge {
            actual: decoded.len(),
            max: MAX_GOCACHE_ID_BYTES,
        });
    }
    assert!(!decoded.is_empty());
    assert!(decoded.len() <= MAX_GOCACHE_ID_BYTES);
    Ok(decoded)
}

/// Encodes a Go `ActionID` or `OutputID` into standard padded base64 after
/// verifying `1..=MAX_GOCACHE_ID_BYTES`.
pub fn encode_go_id_b64(id: &[u8]) -> Result<String, GoCacheCoreError> {
    if id.is_empty() {
        return Err(GoCacheCoreError::EmptyId);
    }
    if id.len() > MAX_GOCACHE_ID_BYTES {
        return Err(GoCacheCoreError::IdTooLarge {
            actual: id.len(),
            max: MAX_GOCACHE_ID_BYTES,
        });
    }
    Ok(BASE64.encode(id))
}

/// Decodes a standard-base64 object body and enforces bounded length plus
/// exact `BodySize` verification when `expected_size` is provided.
pub fn decode_go_body_b64(
    b64: &str,
    expected_size: Option<i64>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, GoCacheCoreError> {
    let effective_max = max_body_bytes.min(MAX_GOCACHE_BODY_BYTES);
    let expected = match expected_size {
        Some(raw) => Some(validate_body_size(raw, effective_max)?),
        None => None,
    };
    let max_b64_chars = base64_encoded_len(effective_max);
    if b64.len() > max_b64_chars {
        return Err(GoCacheCoreError::BodyTooLarge {
            actual: b64.len() as u64,
            max: effective_max,
        });
    }
    let decoded = BASE64.decode(b64.as_bytes()).map_err(|err| GoCacheCoreError::InvalidBase64(err.to_string()))?;
    if decoded.len() > effective_max {
        return Err(GoCacheCoreError::BodyTooLarge {
            actual: decoded.len() as u64,
            max: effective_max,
        });
    }
    if let Some(expected_len) = expected
        && decoded.len() != expected_len
    {
        return Err(GoCacheCoreError::BodySizeMismatch {
            expected: expected_len,
            actual: decoded.len(),
        });
    }
    Ok(decoded)
}

/// Parses Go's streamed second JSON line for a `put` body (a JSON string
/// holding standard base64 bytes) and verifies its decoded byte length matches
/// `expected_size`.
pub fn decode_prog_body_json_line(
    line: &str,
    expected_size: i64,
    max_body_bytes: usize,
) -> Result<Vec<u8>, GoCacheCoreError> {
    let effective_max = max_body_bytes.min(MAX_GOCACHE_BODY_BYTES);
    let _ = validate_body_size(expected_size, effective_max)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(GoCacheCoreError::InvalidJson("empty body json line".to_string()));
    }
    let b64 = serde_json::from_str::<String>(trimmed).map_err(|err| GoCacheCoreError::InvalidJson(err.to_string()))?;
    decode_go_body_b64(&b64, Some(expected_size), effective_max)
}

/// Computes the bounded maximum byte length of a JSON-quoted base64 body line
/// for a given `expected_size` and `max_body_bytes`.
#[must_use]
pub fn max_body_json_line_bytes(expected_size: usize, max_body_bytes: usize) -> usize {
    let capped_max = max_body_bytes.min(MAX_GOCACHE_BODY_BYTES);
    let absolute_cap = base64_encoded_len(capped_max).saturating_add(64);
    let expected_cap = base64_encoded_len(expected_size.min(capped_max)).saturating_add(64);
    expected_cap.max(MAX_GOCACHE_LINE_BYTES.min(absolute_cap)).min(absolute_cap)
}

/// Returns the canonical namespaced Mantle cache key for a Go `ActionID`:
/// `go/a/<lowercase_hex>`.
#[must_use]
pub fn go_action_key(action_id: &[u8]) -> String {
    format!("{GO_ACTION_KEY_PREFIX}{}", HEXLOWER.encode(action_id))
}

/// Returns the canonical namespaced Mantle cache key for a Go `OutputID`:
/// `go/o/<lowercase_hex>`.
#[must_use]
pub fn go_output_key(output_id: &[u8]) -> String {
    format!("{GO_OUTPUT_KEY_PREFIX}{}", HEXLOWER.encode(output_id))
}

/// Computes the deterministic lowercase hexadecimal BLAKE3 digest of `body`.
#[must_use]
pub fn compute_output_blake3_hex(body: &[u8]) -> String {
    blake3::hash(body).to_hex().to_string()
}

/// Returns `true` when `hex` is a valid 64-character lowercase hexadecimal
/// BLAKE3 digest.
#[must_use]
pub fn is_valid_blake3_hex(hex: &str) -> bool {
    hex.len() == BLAKE3_HEX_LEN && hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Parses one bounded `GOCACHEPROG` request JSON line into a [`ProgRequest`].
///
/// Unknown `Command` strings are preserved on the returned [`ProgRequest`] so
/// the session loop can emit a correlated `ProgResponse` error carrying `ID`
/// without terminating the Go build session.
pub fn parse_prog_request_line(line: &str) -> Result<ProgRequest, GoCacheCoreError> {
    if line.len() > MAX_GOCACHE_LINE_BYTES {
        return Err(GoCacheCoreError::LineTooLarge {
            actual: line.len(),
            max: MAX_GOCACHE_LINE_BYTES,
        });
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(GoCacheCoreError::InvalidJson("empty request line".to_string()));
    }
    serde_json::from_str::<ProgRequest>(trimmed).map_err(|err| GoCacheCoreError::InvalidJson(err.to_string()))
}

/// Serializes a [`ProgResponse`] as a single compact JSON line (without a
/// trailing newline) and enforces [`MAX_GOCACHE_LINE_BYTES`].
pub fn render_prog_response_line(resp: &ProgResponse) -> Result<String, GoCacheCoreError> {
    let rendered = serde_json::to_string(resp).map_err(|err| GoCacheCoreError::InvalidJson(err.to_string()))?;
    if rendered.len() > MAX_GOCACHE_LINE_BYTES {
        return Err(GoCacheCoreError::ResponseTooLarge {
            actual: rendered.len(),
            max: MAX_GOCACHE_LINE_BYTES,
        });
    }
    assert!(!rendered.contains('\n'));
    Ok(rendered)
}

/// Converts a UTC Unix timestamp in seconds into an RFC 3339 string
/// (`YYYY-MM-DDTHH:MM:SSZ`) without any clock or external crate dependency.
#[must_use]
pub fn unix_secs_to_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (exact for proleptic Gregorian).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn validate_body_size(raw: i64, max_body_bytes: usize) -> Result<usize, GoCacheCoreError> {
    if raw < 0 {
        return Err(GoCacheCoreError::NegativeBodySize(raw));
    }
    let as_u64 = raw as u64;
    let effective_max = max_body_bytes.min(MAX_GOCACHE_BODY_BYTES);
    if as_u64 > effective_max as u64 {
        return Err(GoCacheCoreError::BodyTooLarge {
            actual: as_u64,
            max: effective_max,
        });
    }
    usize::try_from(as_u64).map_err(|_| GoCacheCoreError::BodyTooLarge {
        actual: as_u64,
        max: effective_max,
    })
}

const fn base64_encoded_len(raw_bytes: usize) -> usize {
    raw_bytes.div_ceil(3).saturating_mul(4)
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_renders_exact_go_wire_constant() {
        let rendered = render_prog_response_line(&ProgResponse::handshake()).unwrap();
        assert_eq!(rendered, GOCACHEPROG_HANDSHAKE_JSON);
    }

    #[test]
    fn decode_and_encode_go_id_bounds() {
        let raw = vec![0xab_u8; 32];
        let b64 = encode_go_id_b64(&raw).unwrap();
        assert_eq!(decode_go_id_b64(&b64).unwrap(), raw);

        assert_eq!(decode_go_id_b64(""), Err(GoCacheCoreError::EmptyId));
        assert_eq!(encode_go_id_b64(&[]), Err(GoCacheCoreError::EmptyId));

        let max_id = vec![0x11_u8; MAX_GOCACHE_ID_BYTES];
        let max_b64 = encode_go_id_b64(&max_id).unwrap();
        assert_eq!(decode_go_id_b64(&max_b64).unwrap(), max_id);

        let oversized_b64 = BASE64.encode(&vec![0x22_u8; MAX_GOCACHE_ID_BYTES + 1]);
        assert_eq!(
            decode_go_id_b64(&oversized_b64),
            Err(GoCacheCoreError::IdTooLarge {
                actual: MAX_GOCACHE_ID_BYTES + 1,
                max: MAX_GOCACHE_ID_BYTES,
            })
        );

        assert!(matches!(decode_go_id_b64("not@valid!base64"), Err(GoCacheCoreError::InvalidBase64(_))));
    }

    #[test]
    fn canonical_keys_and_blake3_digest() {
        let id = [0x01_u8, 0x23, 0xab, 0xef];
        assert_eq!(go_action_key(&id), "go/a/0123abef");
        assert_eq!(go_output_key(&id), "go/o/0123abef");

        let digest = compute_output_blake3_hex(b"mantle-gocache");
        assert!(is_valid_blake3_hex(&digest));
        assert_eq!(digest, compute_output_blake3_hex(b"mantle-gocache"));
        assert!(!is_valid_blake3_hex(&digest.to_uppercase()));
        assert!(!is_valid_blake3_hex("short"));
    }

    #[test]
    fn parse_request_and_render_response_roundtrip() {
        let line = r#"{"ID":7,"Command":"put","ActionID":"AQID","OutputID":"BAUG","BodySize":5}"#;
        let req = parse_prog_request_line(line).unwrap();
        assert_eq!(req.id, 7);
        assert_eq!(req.parsed_command().unwrap(), ProgCommand::Put);
        assert_eq!(decode_go_id_b64(req.action_id.as_deref().unwrap()).unwrap(), vec![1, 2, 3]);
        assert_eq!(decode_go_id_b64(req.output_id.as_deref().unwrap()).unwrap(), vec![4, 5, 6]);
        assert_eq!(req.validated_body_size(MAX_GOCACHE_BODY_BYTES).unwrap(), 5);

        // Also accepts Go 1.24 ObjectID alias for OutputID.
        let alias_line = r#"{"ID":8,"Command":"put","ActionID":"AQID","ObjectID":"BAUG","BodySize":0}"#;
        let alias_req = parse_prog_request_line(alias_line).unwrap();
        assert_eq!(decode_go_id_b64(alias_req.output_id.as_deref().unwrap()).unwrap(), vec![4, 5, 6]);

        let body = decode_prog_body_json_line(r#""aGVsbG8=""#, 5, MAX_GOCACHE_BODY_BYTES).unwrap();
        assert_eq!(body, b"hello");

        let mismatch = decode_prog_body_json_line(r#""aGVsbG8=""#, 6, MAX_GOCACHE_BODY_BYTES);
        assert_eq!(mismatch, Err(GoCacheCoreError::BodySizeMismatch { expected: 6, actual: 5 }));

        let hit_json = render_prog_response_line(&ProgResponse::hit(
            7,
            "BAUG".to_string(),
            5,
            Some("2026-01-01T00:00:00Z".to_string()),
            "/tmp/o/04/040506".to_string(),
        ))
        .unwrap();
        let parsed: ProgResponse = serde_json::from_str(&hit_json).unwrap();
        assert_eq!(parsed.id, 7);
        assert!(!parsed.miss);
        assert_eq!(parsed.size, Some(5));
        assert_eq!(parsed.disk_path.as_deref(), Some("/tmp/o/04/040506"));
    }

    #[test]
    fn oversized_request_line_is_rejected() {
        let huge = "a".repeat(MAX_GOCACHE_LINE_BYTES + 1);
        assert_eq!(
            parse_prog_request_line(&huge),
            Err(GoCacheCoreError::LineTooLarge {
                actual: MAX_GOCACHE_LINE_BYTES + 1,
                max: MAX_GOCACHE_LINE_BYTES,
            })
        );
    }

    #[test]
    fn unix_secs_to_rfc3339_matches_reference_dates() {
        assert_eq!(unix_secs_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_secs_to_rfc3339(1_709_210_096), "2024-02-29T12:34:56Z");
        assert_eq!(unix_secs_to_rfc3339(1_767_225_600), "2026-01-01T00:00:00Z");
    }
}
