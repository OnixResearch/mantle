#![forbid(unsafe_code)]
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
    #[serde(rename = "ID", default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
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
            id: None,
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
            id: Some(id),
            miss: true,
            ..Self::default()
        }
    }

    /// Constructs a cache hit response for request `id`.
    #[must_use]
    pub fn hit(id: i64, output_id_b64: String, size: i64, time_rfc3339: Option<String>, disk_path: String) -> Self {
        Self {
            id: Some(id),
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
            id: Some(id),
            disk_path: Some(disk_path),
            ..Self::default()
        }
    }

    /// Constructs a successful `close` acknowledgement for request `id`.
    #[must_use]
    pub fn close_ok(id: i64) -> Self {
        Self {
            id: Some(id),
            ..Self::default()
        }
    }

    /// Constructs an error response for request `id` while keeping the session alive.
    #[must_use]
    pub fn error(id: i64, message: impl Into<String>) -> Self {
        Self {
            id: Some(id),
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

/// Fixed base64 batch size (multiple of 4) used by [`JsonBase64BodyDecoder`].
const STREAM_B64_BATCH_BYTES: usize = 16 * 1024;

/// Decoded byte capacity for one [`STREAM_B64_BATCH_BYTES`] batch (12 KiB).
const STREAM_DECODED_BATCH_BYTES: usize = (STREAM_B64_BATCH_BYTES / 4) * 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonB64State {
    BeforeQuote,
    InString,
    InEscape,
    AfterQuote,
}

/// Pure, bounded, constant-memory streaming decoder for Go 1.24's second JSON
/// body line (a JSON string containing standard padded base64 bytes).
///
/// Decodes arbitrary input chunks in fixed 16 KiB base64 batches without
/// buffering the entire line or decoded payload in memory.
#[derive(Debug, Clone)]
pub struct JsonBase64BodyDecoder {
    state: JsonB64State,
    quartet: [u8; 4],
    quartet_len: usize,
    saw_padding: bool,
    expected_size: usize,
    max_body_bytes: usize,
    decoded_bytes: usize,
}

impl JsonBase64BodyDecoder {
    /// Creates a new streaming decoder validating against `expected_size` and
    /// `max_body_bytes`.
    pub fn new(expected_size: usize, max_body_bytes: usize) -> Result<Self, GoCacheCoreError> {
        let effective_max = max_body_bytes.min(MAX_GOCACHE_BODY_BYTES);
        if expected_size > effective_max {
            return Err(GoCacheCoreError::BodyTooLarge {
                actual: expected_size as u64,
                max: effective_max,
            });
        }
        Ok(Self {
            state: JsonB64State::BeforeQuote,
            quartet: [0_u8; 4],
            quartet_len: 0,
            saw_padding: false,
            expected_size,
            max_body_bytes: effective_max,
            decoded_bytes: 0,
        })
    }

    /// Feeds the next chunk of the JSON body line (without `\n`) and invokes
    /// `on_decoded` with each decoded byte slice.
    pub fn push_chunk<E, F>(&mut self, input: &[u8], mut on_decoded: F) -> Result<(), E>
    where
        E: From<GoCacheCoreError>,
        F: FnMut(&[u8]) -> Result<(), E>,
    {
        let mut idx = 0;
        let mut batch_out = [0_u8; STREAM_DECODED_BATCH_BYTES];

        while idx < input.len() {
            match self.state {
                JsonB64State::BeforeQuote => {
                    let byte = input[idx];
                    idx += 1;
                    if matches!(byte, b' ' | b'\t' | b'\r') {
                        continue;
                    }
                    if byte == b'"' {
                        self.state = JsonB64State::InString;
                        continue;
                    }
                    return Err(GoCacheCoreError::InvalidJson(
                        "expected opening quote for gocache body string".to_string(),
                    )
                    .into());
                }
                JsonB64State::InString => {
                    if self.quartet_len == 0 && !self.saw_padding {
                        let rest = &input[idx..];
                        let stop =
                            rest.iter().position(|&byte| matches!(byte, b'"' | b'\\' | b'=')).unwrap_or(rest.len());
                        let full_quads = (stop / 4) * 4;
                        if full_quads > 0 {
                            let mut offset = 0;
                            while offset < full_quads {
                                let step = (full_quads - offset).min(STREAM_B64_BATCH_BYTES);
                                let slice = &rest[offset..offset + step];
                                let out_len = BASE64.decode_len(slice.len()).map_err(|_| {
                                    GoCacheCoreError::InvalidBase64("invalid base64 length".to_string())
                                })?;
                                let decoded_len = BASE64
                                    .decode_mut(slice, &mut batch_out[..out_len])
                                    .map_err(|err| GoCacheCoreError::InvalidBase64(err.error.to_string()))?;
                                self.account_decoded(decoded_len)?;
                                on_decoded(&batch_out[..decoded_len])?;
                                offset += step;
                            }
                            idx += full_quads;
                            continue;
                        }
                    }

                    let byte = input[idx];
                    idx += 1;
                    match byte {
                        b'"' => {
                            if self.quartet_len != 0 {
                                return Err(
                                    GoCacheCoreError::InvalidBase64("truncated base64 quartet".to_string()).into()
                                );
                            }
                            self.state = JsonB64State::AfterQuote;
                        }
                        b'\\' => {
                            self.state = JsonB64State::InEscape;
                        }
                        other => {
                            self.push_b64_byte(other, &mut on_decoded)?;
                        }
                    }
                }
                JsonB64State::InEscape => {
                    let byte = input[idx];
                    idx += 1;
                    if byte == b'/' {
                        self.state = JsonB64State::InString;
                        self.push_b64_byte(b'/', &mut on_decoded)?;
                    } else {
                        return Err(GoCacheCoreError::InvalidJson(
                            "unsupported JSON escape in gocache base64 body".to_string(),
                        )
                        .into());
                    }
                }
                JsonB64State::AfterQuote => {
                    let byte = input[idx];
                    idx += 1;
                    if matches!(byte, b' ' | b'\t' | b'\r') {
                        continue;
                    }
                    return Err(GoCacheCoreError::InvalidJson(
                        "unexpected trailing bytes after gocache body string".to_string(),
                    )
                    .into());
                }
            }
        }

        Ok(())
    }

    /// Finalizes decoding at end-of-line and verifies that the closing quote
    /// was seen and the exact `expected_size` bytes were decoded.
    pub fn finish(self) -> Result<usize, GoCacheCoreError> {
        match self.state {
            JsonB64State::BeforeQuote => Err(GoCacheCoreError::InvalidJson("empty body json line".to_string())),
            JsonB64State::InString | JsonB64State::InEscape => {
                Err(GoCacheCoreError::InvalidJson("unterminated gocache body json string".to_string()))
            }
            JsonB64State::AfterQuote => {
                if self.quartet_len != 0 {
                    return Err(GoCacheCoreError::InvalidBase64("truncated base64 quartet".to_string()));
                }
                if self.decoded_bytes != self.expected_size {
                    return Err(GoCacheCoreError::BodySizeMismatch {
                        expected: self.expected_size,
                        actual: self.decoded_bytes,
                    });
                }
                Ok(self.decoded_bytes)
            }
        }
    }

    fn push_b64_byte<E, F>(&mut self, byte: u8, on_decoded: &mut F) -> Result<(), E>
    where
        E: From<GoCacheCoreError>,
        F: FnMut(&[u8]) -> Result<(), E>,
    {
        if self.saw_padding {
            return Err(GoCacheCoreError::InvalidBase64("trailing base64 data after padding".to_string()).into());
        }
        self.quartet[self.quartet_len] = byte;
        self.quartet_len += 1;
        if self.quartet_len == 4 {
            if self.quartet.contains(&b'=') {
                self.saw_padding = true;
            }
            let mut decoded = [0_u8; 3];
            let decoded_len = BASE64
                .decode_mut(&self.quartet, &mut decoded)
                .map_err(|err| GoCacheCoreError::InvalidBase64(err.error.to_string()))?;
            self.quartet_len = 0;
            self.account_decoded(decoded_len)?;
            on_decoded(&decoded[..decoded_len])?;
        }
        Ok(())
    }

    fn account_decoded(&mut self, added: usize) -> Result<(), GoCacheCoreError> {
        let next = self.decoded_bytes.saturating_add(added);
        if next > self.max_body_bytes {
            return Err(GoCacheCoreError::BodyTooLarge {
                actual: next as u64,
                max: self.max_body_bytes,
            });
        }
        if next > self.expected_size {
            return Err(GoCacheCoreError::BodySizeMismatch {
                expected: self.expected_size,
                actual: next,
            });
        }
        self.decoded_bytes = next;
        Ok(())
    }
}

/// FIPS 180-4 SHA-256 initial state constants.
const SHA256_IV: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// FIPS 180-4 SHA-256 round constants.
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Zero-dependency streaming SHA-256 hasher (FIPS 180-4) used to verify Go
/// 1.24's `OutputID == sha256(body)` invariant while streaming bodies to disk.
#[derive(Debug, Clone)]
pub struct Sha256Hasher {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    /// Initializes a fresh SHA-256 state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: SHA256_IV,
            block: [0_u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    /// Absorbs `data` into the running SHA-256 digest.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let block = self.block;
                compress_sha256_block(&mut self.state, &block);
                self.block_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0_u8; 64];
            block.copy_from_slice(&data[..64]);
            compress_sha256_block(&mut self.state, &block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    /// Finalizes the SHA-256 digest and returns the 32-byte hash.
    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;

        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let block = self.block;
            compress_sha256_block(&mut self.state, &block);
            self.block_len = 0;
        }

        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.block;
        compress_sha256_block(&mut self.state, &block);

        let mut out = [0_u8; 32];
        for (idx, word) in self.state.iter().enumerate() {
            out[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn compress_sha256_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0_u32; 64];
    for (idx, chunk) in block.chunks_exact(4).enumerate() {
        w[idx] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    for idx in 16..64 {
        let s0 = w[idx - 15].rotate_right(7) ^ w[idx - 15].rotate_right(18) ^ (w[idx - 15] >> 3);
        let s1 = w[idx - 2].rotate_right(17) ^ w[idx - 2].rotate_right(19) ^ (w[idx - 2] >> 10);
        w[idx] = w[idx - 16].wrapping_add(s0).wrapping_add(w[idx - 7]).wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for idx in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[idx]).wrapping_add(w[idx]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the 32-byte SHA-256 digest of `body` (matching Go 1.24's `OutputID`).
#[must_use]
pub fn compute_output_sha256(body: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(body);
    hasher.finalize()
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
        assert!(!rendered.contains("\"ID\""));
    }

    #[test]
    fn response_id_zero_is_always_serialized_on_non_handshake_responses() {
        let miss = render_prog_response_line(&ProgResponse::miss(0)).unwrap();
        assert!(miss.contains("\"ID\":0"), "miss must serialize ID 0: {miss}");
        assert_eq!(serde_json::from_str::<ProgResponse>(&miss).unwrap().id, Some(0));

        let err = render_prog_response_line(&ProgResponse::error(0, "bad frame")).unwrap();
        assert!(err.contains("\"ID\":0"), "error must serialize ID 0: {err}");

        let put = render_prog_response_line(&ProgResponse::put_ok(0, "/cache/o/00/00".to_string())).unwrap();
        assert!(put.contains("\"ID\":0"), "put_ok must serialize ID 0: {put}");

        let close = render_prog_response_line(&ProgResponse::close_ok(0)).unwrap();
        assert!(close.contains("\"ID\":0"), "close_ok must serialize ID 0: {close}");

        let hit = render_prog_response_line(&ProgResponse::hit(
            0,
            "BAUG".to_string(),
            5,
            Some("2026-01-01T00:00:00Z".to_string()),
            "/cache/o/04/040506".to_string(),
        ))
        .unwrap();
        assert!(hit.contains("\"ID\":0"), "hit must serialize ID 0: {hit}");
    }

    #[test]
    fn sha256_matches_nist_vectors_and_streaming_chunks() {
        assert_eq!(
            HEXLOWER.encode(&compute_output_sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            HEXLOWER.encode(&compute_output_sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let expected = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";
        assert_eq!(HEXLOWER.encode(&compute_output_sha256(msg)), expected);

        let mut streaming = Sha256Hasher::new();
        for chunk in msg.chunks(3) {
            streaming.update(chunk);
        }
        assert_eq!(HEXLOWER.encode(&streaming.finalize()), expected);

        // Multi-block boundary check (55, 56, 64, 128 bytes).
        for len in [55_usize, 56, 63, 64, 65, 128] {
            let payload: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(31)).collect();
            let direct = compute_output_sha256(&payload);
            let mut byte_by_byte = Sha256Hasher::new();
            for &b in &payload {
                byte_by_byte.update(&[b]);
            }
            assert_eq!(byte_by_byte.finalize(), direct);
        }
    }

    #[test]
    fn streaming_json_base64_decoder_handles_arbitrary_chunking_and_rejects_bad_frames() {
        let payload: Vec<u8> = (0..4099).map(|i| (i % 251) as u8).collect();
        let line = format!("  \"{}\" \r", BASE64.encode(&payload));

        for chunk_size in [1_usize, 2, 3, 5, 17, 64, 1024] {
            let mut decoder = JsonBase64BodyDecoder::new(payload.len(), MAX_GOCACHE_BODY_BYTES).unwrap();
            let mut out = Vec::new();
            for chunk in line.as_bytes().chunks(chunk_size) {
                decoder
                    .push_chunk(chunk, |bytes| -> Result<(), GoCacheCoreError> {
                        out.extend_from_slice(bytes);
                        Ok(())
                    })
                    .unwrap();
            }
            let total = decoder.finish().unwrap();
            assert_eq!(total, payload.len());
            assert_eq!(out, payload);
        }

        // JSON-escaped slash (`\/`) inside base64 (e.g. [0xff, 0xff, 0xff] -> "////").
        let escaped = br#""\/\/\/\/""#;
        let mut esc_dec = JsonBase64BodyDecoder::new(3, MAX_GOCACHE_BODY_BYTES).unwrap();
        let mut esc_out = Vec::new();
        esc_dec
            .push_chunk(escaped, |bytes| -> Result<(), GoCacheCoreError> {
                esc_out.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap();
        assert_eq!(esc_dec.finish().unwrap(), 3);
        assert_eq!(esc_out, vec![0xff, 0xff, 0xff]);

        // Size mismatch (more decoded bytes than declared) fails during streaming.
        let mut mismatch_dec = JsonBase64BodyDecoder::new(4, MAX_GOCACHE_BODY_BYTES).unwrap();
        let err = mismatch_dec
            .push_chunk(br#""aGVsbG8=""#, |_| -> Result<(), GoCacheCoreError> { Ok(()) })
            .unwrap_err();
        assert!(matches!(err, GoCacheCoreError::BodySizeMismatch { expected: 4, .. }));

        // Trailing garbage after padding is rejected.
        let mut pad_dec = JsonBase64BodyDecoder::new(10, MAX_GOCACHE_BODY_BYTES).unwrap();
        let err = pad_dec.push_chunk(br#""YQ==AAAA""#, |_| -> Result<(), GoCacheCoreError> { Ok(()) }).unwrap_err();
        assert!(matches!(err, GoCacheCoreError::InvalidBase64(_)));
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
        assert_eq!(parsed.id, Some(7));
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
