//! Authentication and S3/R2 SigV4 transport signing for Nix binary caches.
//!
//! Supports:
//! - `.netrc` credential files (`machine <host> login <user> password <pass>` and `default`),
//!   emitting HTTP Basic Auth when a login is present or Bearer tokens for token-only entries.
//! - Explicit per-host or URL-prefix Bearer tokens (Cachix, Attic, private Harmonia).
//! - `s3://bucket[/prefix]?endpoint=<url>&region=<region>&scheme=<http|https>` URL resolution
//!   and pure-Rust AWS Signature Version 4 (SigV4) request signing over RFC 2104 HMAC-SHA256
//!   for AWS S3, Cloudflare R2, MinIO, and Niks3.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use data_encoding::BASE64;
use data_encoding::HEXLOWER;
use sha2::Digest;
use sha2::Sha256;
use url::Url;

use crate::Error;

/// SHA-256 hex digest of an empty payload (`""`), required for SigV4 GET requests.
pub const EMPTY_SHA256_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// Default AWS region when neither the S3 URL nor credentials specify one.
pub const DEFAULT_S3_REGION: &str = "us-east-1";
/// AWS SigV4 service identifier for S3-compatible object storage.
pub const AWS_S3_SERVICE: &str = "s3";

const HMAC_SHA256_BLOCK_BYTES: usize = 64;
const SHA256_DIGEST_BYTES: usize = 32;
const HMAC_IPAD_BYTE: u8 = 0x36;
const HMAC_OPAD_BYTE: u8 = 0x5c;
const SECONDS_PER_DAY: u64 = 86_400;
const SECONDS_PER_HOUR: u64 = 3_600;
const SECONDS_PER_MINUTE: u64 = 60;

/// Pure-Rust RFC 2104 HMAC-SHA256 over [`sha2::Sha256`].
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; SHA256_DIGEST_BYTES] {
    let mut key_block = [0u8; HMAC_SHA256_BLOCK_BYTES];
    if key.len() > HMAC_SHA256_BLOCK_BYTES {
        let hashed_key = Sha256::digest(key);
        key_block[..SHA256_DIGEST_BYTES].copy_from_slice(&hashed_key);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [HMAC_IPAD_BYTE; HMAC_SHA256_BLOCK_BYTES];
    let mut opad = [HMAC_OPAD_BYTE; HMAC_SHA256_BLOCK_BYTES];
    for idx in 0..HMAC_SHA256_BLOCK_BYTES {
        ipad[idx] ^= key_block[idx];
        opad[idx] ^= key_block[idx];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Format a UNIX timestamp (seconds since 1970-01-01T00:00:00Z) as AWS SigV4 `YYYYMMDDTHHMMSSZ`.
pub fn format_amz_date(unix_secs: u64) -> String {
    let days = (unix_secs / SECONDS_PER_DAY) as i64;
    let rem = unix_secs % SECONDS_PER_DAY;
    let hour = rem / SECONDS_PER_HOUR;
    let minute = (rem % SECONDS_PER_HOUR) / SECONDS_PER_MINUTE;
    let second = rem % SECONDS_PER_MINUTE;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Current UTC timestamp formatted for `x-amz-date` (`YYYYMMDDTHHMMSSZ`).
fn current_amz_date() -> Result<String, Error> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::Store(format!("system clock before UNIX epoch while signing S3 request: {error}")))?;
    Ok(format_amz_date(elapsed.as_secs()))
}

/// Howard Hinnant's exact civil-from-days algorithm (days since 1970-01-01 -> `(year, month, day)`).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

/// One parsed entry from a `.netrc` file.
#[derive(Clone, PartialEq, Eq)]
pub struct NetrcEntry {
    /// Host matched by `machine <host>`, or `None` for a `default` stanza.
    pub machine: Option<String>,
    /// Optional login name (`login <user>`).
    pub login: Option<String>,
    /// Optional password or token (`password <secret>`).
    pub password: Option<String>,
}

impl fmt::Debug for NetrcEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetrcEntry")
            .field("machine", &self.machine)
            .field("login", &self.login)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Resolved HTTP `Authorization` credential for a target URL.
#[derive(Clone, PartialEq, Eq)]
pub enum HttpAuthHeader {
    Basic { username: String, password: String },
    Bearer(String),
}

impl fmt::Debug for HttpAuthHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Basic { username, .. } => {
                f.debug_struct("Basic").field("username", username).field("password", &"[REDACTED]").finish()
            }
            Self::Bearer(_) => f.write_str("Bearer([REDACTED])"),
        }
    }
}

impl HttpAuthHeader {
    /// Render the wire HTTP `Authorization` header value.
    pub fn to_header_value(&self) -> String {
        match self {
            Self::Basic { username, password } => {
                let raw = format!("{username}:{password}");
                format!("Basic {}", BASE64.encode(raw.as_bytes()))
            }
            Self::Bearer(token) => format!("Bearer {token}"),
        }
    }
}

/// AWS / Cloudflare R2 / S3-compatible credentials for SigV4 request signing.
#[derive(Clone, PartialEq, Eq)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub region: Option<String>,
    pub endpoint_url: Option<String>,
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"[REDACTED]")
            .field("session_token", &self.session_token.as_ref().map(|_| "[REDACTED]"))
            .field("region", &self.region)
            .field("endpoint_url", &self.endpoint_url)
            .finish()
    }
}

impl S3Credentials {
    /// Load S3 credentials from standard AWS environment variables:
    /// `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`,
    /// `AWS_REGION` (or `AWS_DEFAULT_REGION`), and `AWS_ENDPOINT_URL`.
    pub fn from_env() -> Option<Self> {
        let access_key_id = non_empty_env("AWS_ACCESS_KEY_ID")?;
        let secret_access_key = non_empty_env("AWS_SECRET_ACCESS_KEY")?;
        let session_token = non_empty_env("AWS_SESSION_TOKEN");
        let region = non_empty_env("AWS_REGION").or_else(|| non_empty_env("AWS_DEFAULT_REGION"));
        let endpoint_url = non_empty_env("AWS_ENDPOINT_URL");
        Some(Self {
            access_key_id,
            secret_access_key,
            session_token,
            region,
            endpoint_url,
        })
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
}

/// Parsed Nix `s3://` binary cache URL.
///
/// Format: `s3://bucket[/prefix]?endpoint=<url>&region=<region>&scheme=<http|https>`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3CacheUrl {
    pub bucket: String,
    pub prefix: String,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub scheme: Option<String>,
}

impl S3CacheUrl {
    /// Parse an `s3://` cache URL.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let trimmed = raw.trim();
        let parsed = Url::parse(trimmed).map_err(|error| Error::Store(format!("invalid S3 cache URL {raw:?}: {error}")))?;
        if parsed.scheme() != "s3" {
            return Err(Error::Store(format!("expected s3:// cache URL, got scheme {:?}", parsed.scheme())));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Error::Store(format!("S3 cache URL must not contain userinfo credentials: {raw}")));
        }
        let bucket = parsed
            .host_str()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .ok_or_else(|| Error::Store(format!("S3 cache URL is missing bucket name: {raw}")))?
            .to_string();
        let prefix = parsed.path().trim_matches('/').to_string();

        let mut endpoint: Option<String> = None;
        let mut region: Option<String> = None;
        let mut scheme: Option<String> = None;

        for (key, value) in parsed.query_pairs() {
            let value_trimmed = value.trim();
            if value_trimmed.is_empty() {
                continue;
            }
            match key.as_ref() {
                "endpoint" => endpoint = Some(value_trimmed.to_string()),
                "region" => region = Some(value_trimmed.to_string()),
                "scheme" => {
                    let normalized = value_trimmed.to_ascii_lowercase();
                    if !matches!(normalized.as_str(), "http" | "https") {
                        return Err(Error::Store(format!(
                            "S3 cache URL scheme query parameter must be http or https, got {value_trimmed:?}"
                        )));
                    }
                    scheme = Some(normalized);
                }
                _ => {}
            }
        }

        Ok(Self {
            bucket,
            prefix,
            endpoint,
            region,
            scheme,
        })
    }

    /// Resolve this `s3://` URL to a normalized HTTP(S) base URL (with trailing `/`) and effective region.
    ///
    /// - When an explicit `endpoint` (URL query or `creds.endpoint_url`) is configured, resolves to
    ///   path-style `<endpoint>/<bucket>[/<prefix>]/` (compatible with Cloudflare R2, MinIO, Niks3,
    ///   and local S3 mock servers).
    /// - Otherwise resolves to standard AWS virtual-hosted `<scheme>://<bucket>.s3.<region>.amazonaws.com/[<prefix>/]`.
    pub fn resolve_base_http_url(&self, creds: Option<&S3Credentials>) -> Result<(Url, String), Error> {
        let region = self
            .region
            .clone()
            .or_else(|| creds.and_then(|c| c.region.clone()))
            .unwrap_or_else(|| DEFAULT_S3_REGION.to_string());
        let endpoint = self.endpoint.clone().or_else(|| creds.and_then(|c| c.endpoint_url.clone()));

        let base_url = if let Some(raw_endpoint) = endpoint {
            let has_scheme = raw_endpoint.contains("://");
            let full_endpoint = if has_scheme {
                raw_endpoint.clone()
            } else {
                let effective_scheme = self.scheme.as_deref().unwrap_or("https");
                format!("{effective_scheme}://{raw_endpoint}")
            };
            let mut url = Url::parse(&full_endpoint)
                .map_err(|error| Error::Store(format!("invalid S3 endpoint {raw_endpoint:?}: {error}")))?;
            if let Some(explicit_scheme) = &self.scheme
                && url.scheme() != explicit_scheme
            {
                url.set_scheme(explicit_scheme).map_err(|_| {
                    Error::Store(format!("failed applying S3 scheme {explicit_scheme:?} to endpoint {raw_endpoint:?}"))
                })?;
            }
            if !matches!(url.scheme(), "http" | "https") {
                return Err(Error::Store(format!(
                    "S3 endpoint must use http:// or https://, got {:?}",
                    url.scheme()
                )));
            }
            url.set_query(None);
            url.set_fragment(None);

            let endpoint_path = url.path().trim_matches('/');
            let mut segments = Vec::new();
            if !endpoint_path.is_empty() {
                segments.push(endpoint_path);
            }
            segments.push(self.bucket.as_str());
            if !self.prefix.is_empty() {
                segments.push(self.prefix.as_str());
            }
            url.set_path(&format!("/{}/", segments.join("/")));
            url
        } else {
            let effective_scheme = self.scheme.as_deref().unwrap_or("https");
            let path = if self.prefix.is_empty() {
                "/".to_string()
            } else {
                format!("/{}/", self.prefix)
            };
            let raw = format!("{effective_scheme}://{}.s3.{region}.amazonaws.com{path}", self.bucket);
            Url::parse(&raw).map_err(|error| Error::Store(format!("constructing AWS S3 URL {raw:?}: {error}")))?
        };

        Ok((base_url, region))
    }
}

/// Output of AWS Signature Version 4 signing for one HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigV4Headers {
    pub authorization: String,
    pub amz_date: String,
    pub content_sha256: String,
    pub security_token: Option<String>,
    pub signed_headers: String,
    pub canonical_request: String,
}

/// Sign an HTTP request with AWS Signature Version 4 at an explicit `amz_date` (`YYYYMMDDTHHMMSSZ`).
pub fn sign_aws_sigv4_at(
    method: &str,
    url: &Url,
    region: &str,
    service: &str,
    creds: &S3Credentials,
    payload_sha256_hex: &str,
    amz_date: &str,
) -> Result<SigV4Headers, Error> {
    if amz_date.len() != 16 || !amz_date.ends_with('Z') || amz_date.as_bytes()[8] != b'T' {
        return Err(Error::Store(format!(
            "invalid AWS SigV4 amz_date {amz_date:?}: expected YYYYMMDDTHHMMSSZ"
        )));
    }
    let date_stamp = &amz_date[..8];
    let host_header = sigv4_host_header(url)?;
    let canonical_uri = sigv4_canonical_uri(url.path());
    let canonical_query = sigv4_canonical_query_string(url);

    let mut headers: Vec<(&str, String)> = vec![
        ("host", host_header),
        ("x-amz-content-sha256", payload_sha256_hex.to_string()),
        ("x-amz-date", amz_date.to_string()),
    ];
    if let Some(token) = &creds.session_token {
        headers.push(("x-amz-security-token", token.trim().to_string()));
    }
    headers.sort_by(|left, right| left.0.cmp(right.0));

    let mut canonical_headers = String::new();
    let mut signed_headers_parts = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(value.trim());
        canonical_headers.push('\n');
        signed_headers_parts.push(*name);
    }
    let signed_headers = signed_headers_parts.join(";");

    let method_upper = method.to_ascii_uppercase();
    let canonical_request = format!(
        "{method_upper}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256_hex}"
    );
    let canonical_request_hash = HEXLOWER.encode(&Sha256::digest(canonical_request.as_bytes()));
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let mut secret_key_material = Vec::with_capacity(4 + creds.secret_access_key.len());
    secret_key_material.extend_from_slice(b"AWS4");
    secret_key_material.extend_from_slice(creds.secret_access_key.as_bytes());

    let k_date = hmac_sha256(&secret_key_material, date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = HEXLOWER.encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    );

    Ok(SigV4Headers {
        authorization,
        amz_date: amz_date.to_string(),
        content_sha256: payload_sha256_hex.to_string(),
        security_token: creds.session_token.clone(),
        signed_headers,
        canonical_request,
    })
}

/// Sign an HTTP request with AWS Signature Version 4 using the current UTC clock.
pub fn sign_aws_sigv4(
    method: &str,
    url: &Url,
    region: &str,
    service: &str,
    creds: &S3Credentials,
    payload_sha256_hex: &str,
) -> Result<SigV4Headers, Error> {
    let amz_date = current_amz_date()?;
    sign_aws_sigv4_at(method, url, region, service, creds, payload_sha256_hex, &amz_date)
}

fn sigv4_host_header(url: &Url) -> Result<String, Error> {
    let host = url
        .host_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Store(format!("cannot sign URL without host: {url}")))?;
    match (url.scheme(), url.port()) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => Ok(host.to_string()),
        (_, Some(port)) => Ok(format!("{host}:{port}")),
    }
}

fn sigv4_canonical_uri(raw_path: &str) -> String {
    if raw_path.is_empty() {
        return "/".to_string();
    }
    let mut out = String::with_capacity(raw_path.len());
    for (idx, segment) in raw_path.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        let decoded = percent_decode_segment(segment);
        aws_uri_encode_into(&decoded, &mut out);
    }
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    out
}

fn sigv4_canonical_query_string(url: &Url) -> String {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (aws_uri_encode(key.as_bytes()), aws_uri_encode(value.as_bytes())))
        .collect();
    pairs.sort();
    pairs.into_iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>().join("&")
}

fn aws_uri_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    aws_uri_encode_into(bytes, &mut out);
    out
}

fn aws_uri_encode_into(bytes: &[u8], out: &mut String) {
    const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(UPPER_HEX[(byte >> 4) as usize]));
            out.push(char::from(UPPER_HEX[(byte & 0x0f) as usize]));
        }
    }
}

fn percent_decode_segment(segment: &str) -> Vec<u8> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[idx + 1]), hex_nibble(bytes[idx + 2]))
        {
            out.push((hi << 4) | lo);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parse a `.netrc` document into ordered [`NetrcEntry`] stanzas.
///
/// Supports `machine <host>`, `default`, `login <user>`, `password <pass>`,
/// `account <acct>` (ignored), `macdef <name>` blocks (skipped until a blank line),
/// `#` comments, and double-quoted token values.
pub fn parse_netrc(input: &str) -> Vec<NetrcEntry> {
    let tokens = tokenize_netrc(input);
    let mut entries = Vec::new();
    let mut current: Option<NetrcEntry> = None;
    let mut idx = 0;

    while idx < tokens.len() {
        match tokens[idx].as_str() {
            "machine" => {
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
                if idx + 1 < tokens.len() {
                    current = Some(NetrcEntry {
                        machine: Some(tokens[idx + 1].clone()),
                        login: None,
                        password: None,
                    });
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            "default" => {
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
                current = Some(NetrcEntry {
                    machine: None,
                    login: None,
                    password: None,
                });
                idx += 1;
            }
            "login" => {
                if idx + 1 < tokens.len() {
                    if let Some(entry) = current.as_mut() {
                        entry.login = Some(tokens[idx + 1].clone());
                    }
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            "password" => {
                if idx + 1 < tokens.len() {
                    if let Some(entry) = current.as_mut() {
                        entry.password = Some(tokens[idx + 1].clone());
                    }
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            "account" => {
                idx += if idx + 1 < tokens.len() { 2 } else { 1 };
            }
            _ => {
                idx += 1;
            }
        }
    }

    if let Some(entry) = current {
        entries.push(entry);
    }

    entries
}

fn tokenize_netrc(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut in_macdef = false;

    for raw_line in input.lines() {
        if in_macdef {
            if raw_line.trim().is_empty() {
                in_macdef = false;
            }
            continue;
        }
        let line_tokens = tokenize_netrc_line(raw_line);
        let mut idx = 0;
        while idx < line_tokens.len() {
            if line_tokens[idx] == "macdef" {
                in_macdef = true;
                break;
            }
            tokens.push(line_tokens[idx].clone());
            idx += 1;
        }
    }

    tokens
}

fn tokenize_netrc_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '#' {
            break;
        }
        if ch == '"' {
            chars.next();
            let mut value = String::new();
            while let Some(inner) = chars.next() {
                if inner == '"' {
                    break;
                }
                if inner == '\\'
                    && let Some(escaped) = chars.next()
                {
                    value.push(escaped);
                    continue;
                }
                value.push(inner);
            }
            tokens.push(value);
        } else {
            let mut value = String::new();
            while let Some(&inner) = chars.peek() {
                if inner.is_whitespace() || inner == '#' {
                    break;
                }
                value.push(inner);
                chars.next();
            }
            if !value.is_empty() {
                tokens.push(value);
            }
        }
    }
    tokens
}

/// Authentication configuration for binary cache HTTP and S3/R2 transports.
///
/// Precedence for HTTP(S) requests:
/// 1. Explicit `bearer_tokens` (longest matching URL prefix, then `host:port`, then `host`).
/// 2. `.netrc` exact `machine` match (`host:port`, then `host`).
/// 3. `.netrc` `default` stanza.
#[derive(Clone, Default)]
pub struct CacheAuthConfig {
    /// Explicit Bearer token map keyed by host (`mycache.cachix.org`), `host:port`,
    /// or URL prefix (`https://attic.example.com/my-cache`).
    pub bearer_tokens: BTreeMap<String, String>,
    /// Parsed `.netrc` entries in declaration order.
    pub netrc_entries: Vec<NetrcEntry>,
    /// Explicit S3/R2 credentials. When `None`, S3 signing falls back to standard `AWS_*` env vars.
    pub s3_credentials: Option<S3Credentials>,
}

impl fmt::Debug for CacheAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_targets: Vec<&String> = self.bearer_tokens.keys().collect();
        f.debug_struct("CacheAuthConfig")
            .field("bearer_token_targets", &token_targets)
            .field("netrc_entries", &self.netrc_entries)
            .field("s3_credentials", &self.s3_credentials)
            .finish()
    }
}

impl CacheAuthConfig {
    /// Create an empty authentication config (no tokens, no netrc entries, no explicit S3 creds).
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a [`CacheAuthConfig`] from process environment (`AWS_*` credentials and optional `NETRC` file).
    pub fn from_env() -> Result<Self, Error> {
        let mut config = Self {
            bearer_tokens: BTreeMap::new(),
            netrc_entries: Vec::new(),
            s3_credentials: S3Credentials::from_env(),
        };
        if let Some(netrc_path) = non_empty_env("NETRC") {
            let path = Path::new(&netrc_path);
            if path.exists() {
                config.load_netrc_file(path)?;
            }
        }
        Ok(config)
    }

    /// Add an explicit Bearer token for a host, `host:port`, or URL prefix.
    pub fn with_bearer_token(mut self, target: impl Into<String>, token: impl Into<String>) -> Self {
        self.bearer_tokens.insert(target.into(), token.into());
        self
    }

    /// Parse `.netrc` text and append its entries.
    pub fn with_netrc_str(mut self, netrc_text: &str) -> Self {
        self.netrc_entries.extend(parse_netrc(netrc_text));
        self
    }

    /// Read and parse a `.netrc` file on disk, appending its entries.
    pub fn load_netrc_file(&mut self, path: &Path) -> Result<(), Error> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| Error::Store(format!("reading netrc file {}: {error}", path.display())))?;
        self.netrc_entries.extend(parse_netrc(&text));
        Ok(())
    }

    /// Builder-style helper to load a `.netrc` file from disk.
    pub fn with_netrc_file(mut self, path: &Path) -> Result<Self, Error> {
        self.load_netrc_file(path)?;
        Ok(self)
    }

    /// Set explicit S3/R2 credentials.
    pub fn with_s3_credentials(mut self, credentials: S3Credentials) -> Self {
        self.s3_credentials = Some(credentials);
        self
    }

    /// Resolve effective S3 credentials (explicit config first, then `AWS_*` environment).
    pub fn effective_s3_credentials(&self) -> Option<S3Credentials> {
        self.s3_credentials.clone().or_else(S3Credentials::from_env)
    }

    /// Resolve an HTTP `Authorization` header for `url` using explicit Bearer tokens and `.netrc`.
    pub fn resolve_http_auth(&self, url: &Url) -> Option<HttpAuthHeader> {
        if let Some(token) = self.match_bearer_token(url) {
            return Some(HttpAuthHeader::Bearer(token.to_string()));
        }
        self.match_netrc(url).and_then(netrc_entry_to_auth_header)
    }

    /// Apply resolved HTTP authentication (Bearer or Basic) to a `reqwest::RequestBuilder`.
    pub fn apply_to_http_request(&self, builder: reqwest::RequestBuilder, url: &Url) -> reqwest::RequestBuilder {
        match self.resolve_http_auth(url) {
            Some(auth) => builder.header(reqwest::header::AUTHORIZATION, auth.to_header_value()),
            None => builder,
        }
    }

    /// Apply AWS SigV4 signing headers for an S3/R2 HTTP request when credentials are available.
    ///
    /// If neither explicit `s3_credentials` nor `AWS_*` environment credentials are set, the
    /// request is returned unmodified so public S3 buckets continue to work.
    pub fn apply_s3_sigv4(
        &self,
        builder: reqwest::RequestBuilder,
        method: &str,
        url: &Url,
        region: &str,
    ) -> Result<reqwest::RequestBuilder, Error> {
        let Some(creds) = self.effective_s3_credentials() else {
            return Ok(builder);
        };
        let signed = sign_aws_sigv4(method, url, region, AWS_S3_SERVICE, &creds, EMPTY_SHA256_HEX)?;
        let mut req = builder
            .header(reqwest::header::AUTHORIZATION, signed.authorization)
            .header("x-amz-date", signed.amz_date)
            .header("x-amz-content-sha256", signed.content_sha256);
        if let Some(token) = signed.security_token {
            req = req.header("x-amz-security-token", token);
        }
        Ok(req)
    }

    fn match_bearer_token(&self, url: &Url) -> Option<&str> {
        let url_str = url.as_str();
        let host_lower = url.host_str().map(|host| host.to_ascii_lowercase());
        let host_port_lower = match (host_lower.as_deref(), url.port()) {
            (Some(host), Some(port)) => Some(format!("{host}:{port}")),
            _ => None,
        };

        // 1. Longest matching URL prefix (keys containing "://").
        let mut best_prefix: Option<(usize, &str)> = None;
        for (key, token) in &self.bearer_tokens {
            if !key.contains("://") {
                continue;
            }
            let trimmed_key = key.trim_end_matches('/');
            if url_prefix_matches(url_str, trimmed_key) {
                let len = trimmed_key.len();
                if best_prefix.is_none_or(|(best_len, _)| len > best_len) {
                    best_prefix = Some((len, token.as_str()));
                }
            }
        }
        if let Some((_, token)) = best_prefix {
            return Some(token);
        }

        // 2. Exact `host:port` match (case-insensitive).
        if let Some(host_port) = &host_port_lower {
            for (key, token) in &self.bearer_tokens {
                if !key.contains("://") && key.eq_ignore_ascii_case(host_port) {
                    return Some(token.as_str());
                }
            }
        }

        // 3. Exact `host` match (case-insensitive).
        if let Some(host) = &host_lower {
            for (key, token) in &self.bearer_tokens {
                if !key.contains("://") && key.eq_ignore_ascii_case(host) {
                    return Some(token.as_str());
                }
            }
        }

        None
    }

    fn match_netrc(&self, url: &Url) -> Option<&NetrcEntry> {
        let host = url.host_str()?;
        let host_port = url.port().map(|port| format!("{host}:{port}"));

        if let Some(host_port) = &host_port
            && let Some(entry) = self
                .netrc_entries
                .iter()
                .find(|entry| entry.machine.as_deref().is_some_and(|machine| machine.eq_ignore_ascii_case(host_port)))
        {
            return Some(entry);
        }

        if let Some(entry) = self
            .netrc_entries
            .iter()
            .find(|entry| entry.machine.as_deref().is_some_and(|machine| machine.eq_ignore_ascii_case(host)))
        {
            return Some(entry);
        }

        self.netrc_entries.iter().find(|entry| entry.machine.is_none())
    }
}

fn url_prefix_matches(url_str: &str, prefix_without_trailing_slash: &str) -> bool {
    let Some(rest) = url_str.strip_prefix(prefix_without_trailing_slash) else {
        return false;
    };
    rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#')
}

fn netrc_entry_to_auth_header(entry: &NetrcEntry) -> Option<HttpAuthHeader> {
    let login = entry.login.as_deref().filter(|value| !value.is_empty());
    let password = entry.password.as_deref().unwrap_or("");
    match (login, password) {
        (Some(username), pass) => Some(HttpAuthHeader::Basic {
            username: username.to_string(),
            password: pass.to_string(),
        }),
        (None, token) if !token.is_empty() => Some(HttpAuthHeader::Bearer(token.to_string())),
        (None, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::Duration;

    use super::*;

    // --- RFC 4231 HMAC-SHA256 Official Test Vectors ---

    #[test]
    fn hmac_sha256_matches_rfc_4231_vectors() {
        // Test Case 1: 20-byte key 0x0b..., data "Hi There"
        let key1 = [0x0bu8; 20];
        let mac1 = HEXLOWER.encode(&hmac_sha256(&key1, b"Hi There"));
        assert_eq!(mac1, "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");

        // Test Case 2: key "Jefe", data "what do ya want for nothing?"
        let mac2 = HEXLOWER.encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?"));
        assert_eq!(mac2, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");

        // Test Case 3: 20-byte key 0xaa..., 50-byte data 0xdd...
        let key3 = [0xaau8; 20];
        let data3 = [0xddu8; 50];
        let mac3 = HEXLOWER.encode(&hmac_sha256(&key3, &data3));
        assert_eq!(mac3, "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe");

        // Test Case 4: 25-byte key 0x01..0x19, 50-byte data 0xcd...
        let key4: Vec<u8> = (0x01u8..=0x19u8).collect();
        let data4 = [0xcdu8; 50];
        let mac4 = HEXLOWER.encode(&hmac_sha256(&key4, &data4));
        assert_eq!(mac4, "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b");

        // Test Case 6: 131-byte key 0xaa... (> 64-byte block size)
        let key6 = [0xaau8; 131];
        let data6 = b"Test Using Larger Than Block-Size Key - Hash Key First";
        let mac6 = HEXLOWER.encode(&hmac_sha256(&key6, data6));
        assert_eq!(mac6, "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");

        // Test Case 7: 131-byte key 0xaa..., long data
        let data7 = b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.";
        let mac7 = HEXLOWER.encode(&hmac_sha256(&key6, data7));
        assert_eq!(mac7, "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2");
    }

    // --- AWS SigV4 Official Test Vector ---

    #[test]
    fn aws_sigv4_matches_official_s3_get_vector() {
        // Official AWS S3 SigV4 "Example: GET Bucket (List Objects)" vector:
        // https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html
        // Query parameters are passed out-of-order (`prefix=J&max-keys=2`) to also verify
        // canonical query sorting (`max-keys=2&prefix=J`).
        let creds = S3Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            session_token: None,
            region: Some("us-east-1".to_string()),
            endpoint_url: None,
        };
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/?prefix=J&max-keys=2").unwrap();
        let signed = sign_aws_sigv4_at("GET", &url, "us-east-1", "s3", &creds, EMPTY_SHA256_HEX, "20130524T000000Z")
            .unwrap();

        let expected_canonical = concat!(
            "GET\n",
            "/\n",
            "max-keys=2&prefix=J\n",
            "host:examplebucket.s3.amazonaws.com\n",
            "x-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n",
            "x-amz-date:20130524T000000Z\n",
            "\n",
            "host;x-amz-content-sha256;x-amz-date\n",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(signed.canonical_request, expected_canonical);
        assert_eq!(signed.signed_headers, "host;x-amz-content-sha256;x-amz-date");
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );
    }

    #[test]
    fn aws_sigv4_includes_session_token_and_sorted_query_and_non_default_port() {
        let creds = S3Credentials {
            access_key_id: "TESTKEY".to_string(),
            secret_access_key: "TESTSECRET".to_string(),
            session_token: Some("SESSION-TOK-123".to_string()),
            region: Some("auto".to_string()),
            endpoint_url: None,
        };
        let url = Url::parse("http://127.0.0.1:9000/my-bucket/nar/abc.nar.zst?z=2&a=hello%20world").unwrap();
        let signed =
            sign_aws_sigv4_at("GET", &url, "auto", "s3", &creds, EMPTY_SHA256_HEX, "20261218T022508Z").unwrap();

        assert!(signed.canonical_request.contains("a=hello%20world&z=2\n"));
        assert!(signed.canonical_request.contains("host:127.0.0.1:9000\n"));
        assert!(signed.canonical_request.contains("x-amz-security-token:SESSION-TOK-123\n"));
        assert_eq!(signed.signed_headers, "host;x-amz-content-sha256;x-amz-date;x-amz-security-token");
        assert!(signed.authorization.starts_with("AWS4-HMAC-SHA256 Credential=TESTKEY/20261218/auto/s3/aws4_request, "));
    }

    #[test]
    fn format_amz_date_handles_epoch_leap_year_and_modern_dates() {
        assert_eq!(format_amz_date(0), "19700101T000000Z");
        assert_eq!(format_amz_date(1_369_353_600), "20130524T000000Z");
        assert_eq!(format_amz_date(1_709_251_199), "20240229T235959Z");
        assert_eq!(format_amz_date(1_709_251_200), "20240301T000000Z");
    }

    // --- S3 URL Parsing & Resolution ---

    #[test]
    fn s3_cache_url_parses_r2_and_aws_and_local_endpoints() {
        let r2 = S3CacheUrl::parse(
            "s3://nix-cache/prod/x86_64?endpoint=https://acct.r2.cloudflarestorage.com&region=auto&scheme=https",
        )
        .unwrap();
        assert_eq!(r2.bucket, "nix-cache");
        assert_eq!(r2.prefix, "prod/x86_64");
        let (r2_url, r2_region) = r2.resolve_base_http_url(None).unwrap();
        assert_eq!(r2_url.as_str(), "https://acct.r2.cloudflarestorage.com/nix-cache/prod/x86_64/");
        assert_eq!(r2_region, "auto");

        let aws = S3CacheUrl::parse("s3://my-aws-cache/sub").unwrap();
        let (aws_url, aws_region) = aws.resolve_base_http_url(None).unwrap();
        assert_eq!(aws_url.as_str(), "https://my-aws-cache.s3.us-east-1.amazonaws.com/sub/");
        assert_eq!(aws_region, "us-east-1");

        let local = S3CacheUrl::parse("s3://local-bucket?endpoint=127.0.0.1:9000&region=us-west-2&scheme=http").unwrap();
        let (local_url, local_region) = local.resolve_base_http_url(None).unwrap();
        assert_eq!(local_url.as_str(), "http://127.0.0.1:9000/local-bucket/");
        assert_eq!(local_region, "us-west-2");
    }

    // --- .netrc Parsing & Precedence ---

    #[test]
    fn netrc_parses_machine_basic_bearer_and_default_and_skips_macdef() {
        let netrc = r#"
# Private caches
machine basic.example.com
  login alice
  password "s3cr3t pass"

machine token-only.cachix.org password cachix-jwt-token

macdef init
  ignored line inside macro
  still ignored

default login fallback-user password fallback-pass
"#;
        let auth = CacheAuthConfig::new()
            .with_netrc_str(netrc)
            .with_bearer_token("https://basic.example.com/override", "prefix-bearer");

        let basic_url = Url::parse("https://basic.example.com/abc.narinfo").unwrap();
        assert_eq!(
            auth.resolve_http_auth(&basic_url),
            Some(HttpAuthHeader::Basic {
                username: "alice".to_string(),
                password: "s3cr3t pass".to_string(),
            })
        );

        let override_url = Url::parse("https://basic.example.com/override/abc.narinfo").unwrap();
        assert_eq!(
            auth.resolve_http_auth(&override_url),
            Some(HttpAuthHeader::Bearer("prefix-bearer".to_string()))
        );

        let cachix_url = Url::parse("https://token-only.cachix.org/abc.narinfo").unwrap();
        assert_eq!(
            auth.resolve_http_auth(&cachix_url),
            Some(HttpAuthHeader::Bearer("cachix-jwt-token".to_string()))
        );

        let default_url = Url::parse("https://unknown.example.org/nix-cache-info").unwrap();
        assert_eq!(
            auth.resolve_http_auth(&default_url),
            Some(HttpAuthHeader::Basic {
                username: "fallback-user".to_string(),
                password: "fallback-pass".to_string(),
            })
        );
    }

    #[test]
    fn debug_redacts_secrets_in_auth_config() {
        let auth = CacheAuthConfig::new()
            .with_bearer_token("private.example.com", "super-secret-bearer")
            .with_netrc_str("machine host.example.com login bob password super-secret-pass")
            .with_s3_credentials(S3Credentials {
                access_key_id: "AKIA123".to_string(),
                secret_access_key: "super-secret-aws-key".to_string(),
                session_token: Some("super-secret-session".to_string()),
                region: Some("us-east-1".to_string()),
                endpoint_url: None,
            });
        let rendered = format!("{auth:?}");
        assert!(!rendered.contains("super-secret-bearer"));
        assert!(!rendered.contains("super-secret-pass"));
        assert!(!rendered.contains("super-secret-aws-key"));
        assert!(!rendered.contains("super-secret-session"));
        assert!(rendered.contains("[REDACTED]"));
    }

    // --- Live Loopback HTTP Auth Verification (401 -> 200) ---

    #[tokio::test]
    async fn loopback_http_server_enforces_bearer_and_netrc_basic_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);

        let expected_bearer = "Authorization: Bearer live-secret-token";
        let expected_basic = format!("Authorization: Basic {}", BASE64.encode(b"nixuser:nixpass"));

        let server = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let authorized = req
                            .lines()
                            .any(|line| line.eq_ignore_ascii_case(expected_bearer) || line.eq_ignore_ascii_case(&expected_basic));
                        let response = if authorized {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        } else {
                            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized"
                        };
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("accept failed: {err}"),
                }
            }
        });

        let client = reqwest::Client::new();
        let url = Url::parse(&format!("http://{addr}/nix-cache-info")).unwrap();

        // 1. Without auth -> 401 Unauthorized.
        let unauth_resp = CacheAuthConfig::new().apply_to_http_request(client.get(url.clone()), &url).send().await.unwrap();
        assert_eq!(unauth_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2. With Bearer token -> 200 OK.
        let bearer_auth = CacheAuthConfig::new().with_bearer_token(format!("http://{addr}"), "live-secret-token");
        let bearer_resp = bearer_auth.apply_to_http_request(client.get(url.clone()), &url).send().await.unwrap();
        assert_eq!(bearer_resp.status(), reqwest::StatusCode::OK);

        // 3. With .netrc Basic Auth -> 200 OK.
        let netrc_auth = CacheAuthConfig::new().with_netrc_str(&format!(
            "machine 127.0.0.1:{} login nixuser password nixpass\n",
            addr.port()
        ));
        let basic_resp = netrc_auth.apply_to_http_request(client.get(url.clone()), &url).send().await.unwrap();
        assert_eq!(basic_resp.status(), reqwest::StatusCode::OK);

        stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(addr);
        server.join().unwrap();
    }
}
