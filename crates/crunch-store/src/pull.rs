//! Binary cache pull: import narinfo + NAR files into the local store.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use crunch_nar::CaseHackPolicy;
use crunch_nar::FilesystemNarRequest;
use futures::StreamExt;
use futures::TryStreamExt;
use nix_compat::narinfo::NarInfo;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use reqwest::StatusCode;
use reqwest::redirect::Policy;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use snix_castore::Node;
use snix_castore::refscan::ReferencePattern;
use snix_castore::refscan::ReferenceReader;
use snix_castore::refscan::ReferenceScanner;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;
use tokio_util::io::StreamReader;
use url::Url;

use crate::Error;
use crate::cache_auth::CacheAuthConfig;
use crate::export::export_castore_to_disk;
use crate::handle::StoreHandle;
use crate::http_closure::HttpClosureLimits;
use crate::http_closure::HttpClosureObservation;
use crate::http_closure::HttpClosurePlan;
use crate::http_closure::HttpClosurePlanBuilder;
use crate::http_closure::HttpClosurePlanMember;
use crate::http_closure::MAX_HTTP_CLOSURE_NARINFO_BYTES;
use crate::http_closure::verify_http_closure_plan_identity;

/// Maximum number of requested/importable paths in one pull.
const MAX_PULL_PATHS: usize = 1_000_000;
/// Maximum directory entries to scan while enumerating local narinfo files.
const MAX_PULL_DIR_SCAN_ENTRIES: usize = 2_000_000;
/// HTTP connect timeout for remote cache pulls.
const HTTP_PULL_CONNECT_TIMEOUT_SECS: u64 = 30;
/// HTTP read timeout for remote cache pulls.
const HTTP_PULL_READ_TIMEOUT_SECS: u64 = 300;
/// Maximum redirect hops for HTTP pull requests.
const HTTP_PULL_MAX_REDIRECT_HOPS: usize = 10;
/// Default user-agent prefix for HTTP pull requests.
const HTTP_PULL_USER_AGENT_PREFIX: &str = "crunch";
/// Cache metadata file name.
pub(crate) const NIX_CACHE_INFO_FILE_NAME: &str = "nix-cache-info";
/// Default binary cache priority per the Nix binary cache specification (lower = higher priority).
pub const DEFAULT_NIX_CACHE_PRIORITY: u32 = 40;
/// Bound the physical NAR observation to the same 16 TiB limit as `store verify`.
const MAX_PULL_NAR_OBSERVATION_BYTES: u64 = 17_592_186_044_416;
/// Sane policy upper bound on compressed HTTP transport bytes for a single NAR pull (16 GiB).
const MAX_SINGLE_PULL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Fixed framing overhead allowance for compressed NAR streams beyond signed `NarSize`.
const MAX_COMPRESSED_TRANSPORT_OVERHEAD_BYTES: u64 = 64 * 1024;
/// Maximum bytes of a NAR refusal detail carried into an operator-visible error.
const MAX_NAR_REFUSAL_DETAIL_BYTES: usize = 512;
/// Bytes appended to a truncation message at the end of a bounded refusal detail.
const NAR_REFUSAL_TRUNCATION_MARKER: &str = "...";

/// Parsed metadata from a binary cache's `nix-cache-info` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixCacheInfo {
    /// Declared `StoreDir:` prefix (e.g. `/nix/store` or `/mantle/store`).
    pub store_dir: Option<String>,
    /// Declared `Priority:` value (defaults to [`DEFAULT_NIX_CACHE_PRIORITY`] = 40; lower is
    /// preferred).
    pub priority: u32,
    /// Declared `WantMassQuery:` flag, if present.
    pub want_mass_query: Option<bool>,
}

/// Typed integrity error raised when compressed transport bytes disagree with
/// `.narinfo` `FileSize` or `FileHash` before or during decompression.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportIntegrityError {
    #[error("file-size-mismatch: expected {expected} bytes, got {actual} bytes")]
    FileSizeMismatch { expected: u64, actual: u64 },
    #[error("file-hash-mismatch: expected sha256:{expected}, got sha256:{actual}")]
    FileHashMismatch { expected: String, actual: String },
}

/// Losslessly extracted `.narinfo` metadata fields (`Deriver`, `CA`, and `System`).
///
/// `snix_store::path_info::PathInfo` stores `deriver` and `ca` directly; `system` is
/// preserved here alongside them for callers and reports that retain full `.narinfo` fidelity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarinfoMetadata {
    pub deriver: Option<StorePath<String>>,
    pub ca: Option<CAHash>,
    pub system: Option<String>,
}

/// Extract `Deriver`, `CA`, and `System` from a parsed [`NarInfo`].
pub fn extract_narinfo_metadata(narinfo: &NarInfo<'_>) -> NarinfoMetadata {
    NarinfoMetadata {
        deriver: narinfo.deriver.as_ref().map(StorePath::to_owned),
        ca: narinfo.ca.clone(),
        system: narinfo.system.map(ToString::to_string),
    }
}

/// Construct a [`PathInfo`] from a verified [`NarInfo`] and ingested NAR facts,
/// preserving `references`, `signatures`, `deriver`, and `ca` losslessly.
pub(crate) fn path_info_from_narinfo(
    store_path: StorePath<String>,
    node: Node,
    nar_sha256: [u8; 32],
    nar_size: u64,
    narinfo: &NarInfo<'_>,
) -> PathInfo {
    let metadata = extract_narinfo_metadata(narinfo);
    PathInfo {
        store_path,
        node,
        references: narinfo.references.iter().map(StorePath::to_owned).collect(),
        nar_sha256,
        nar_size,
        signatures: narinfo.signatures.iter().map(|signature| signature.to_owned()).collect(),
        deriver: metadata.deriver,
        ca: metadata.ca,
    }
}

/// Parse `StoreDir`, `Priority` (default 40), and `WantMassQuery` from a `nix-cache-info` document.
pub fn parse_nix_cache_info(cache_info_text: &str) -> NixCacheInfo {
    let mut store_dir = None;
    let mut priority = DEFAULT_NIX_CACHE_PRIORITY;
    let mut want_mass_query = None;

    for raw_line in cache_info_text.lines() {
        let trimmed = raw_line.trim();
        if let Some(value) = trimmed.strip_prefix("StoreDir:") {
            let parsed = value.trim();
            if !parsed.is_empty() {
                store_dir = Some(parsed.to_string());
            }
        } else if let Some(value) = trimmed.strip_prefix("Priority:") {
            if let Ok(parsed) = value.trim().parse::<u32>() {
                priority = parsed;
            }
        } else if let Some(value) = trimmed.strip_prefix("WantMassQuery:") {
            match value.trim() {
                "1" | "true" | "yes" => want_mass_query = Some(true),
                "0" | "false" | "no" => want_mass_query = Some(false),
                _ => {}
            }
        }
    }

    NixCacheInfo {
        store_dir,
        priority,
        want_mass_query,
    }
}

/// Enforce `StoreDir` compatibility between a cache's `nix-cache-info` and the active store prefix.
///
/// Fails closed with an actionable error naming both prefixes and suggesting `--nix-compat`
/// whenever pulling `/nix/store` paths into a non-`/nix/store` prefix (such as `/mantle/store`).
pub fn validate_store_dir_compatibility(
    cache_label: &str,
    remote_store_dir: &str,
    local_store_dir: &str,
) -> Result<(), Error> {
    if remote_store_dir == local_store_dir {
        return Ok(());
    }
    if remote_store_dir == nix_compat::store_path::STORE_DIR {
        return Err(Error::Store(format!(
            "remote cache {cache_label} uses StoreDir {remote_store_dir}, expected {local_store_dir}; \
             pass --nix-compat (or configure store_dir={remote_store_dir}) to pull {remote_store_dir} paths"
        )));
    }
    Err(Error::Store(format!(
        "remote cache {cache_label} uses StoreDir {remote_store_dir}, expected {local_store_dir}; \
         store prefixes must match"
    )))
}

/// Options controlling pull behavior.
#[derive(Debug, Clone)]
pub struct PullOptions {
    /// Accept unsigned/unverified narinfos.
    pub trust_unsigned: bool,
    /// Trusted public keys for signature verification.
    pub trusted_public_keys: Vec<VerifyingKey>,
}

/// Source transport for a pull operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullSource {
    Directory(PathBuf),
    Http(Url),
}

/// Record of a single successfully imported store path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledPath {
    pub store_path: String,
    pub nar_hash_hex: String,
    pub nar_size: u64,
}

/// Summary of a completed pull operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullReport {
    pub imported_count: u32,
    pub skipped_already_present_count: u32,
    pub skipped_untrusted_count: u32,
    pub skipped_hash_mismatch_count: u32,
    pub skipped_missing_nar_count: u32,
    pub skipped_parse_error_count: u32,
    pub skipped_store_dir_mismatch_count: u32,
    pub total_nar_bytes: u64,
    pub paths: Vec<PulledPath>,
}

/// Strict seeded HTTP closure import result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpClosurePullReport {
    pub plan: HttpClosurePlan,
    pub pull: PullReport,
    pub reused_complete_count: u32,
    pub roots_admitted: bool,
}

/// Import PathInfo entries from a flat Nix binary cache directory.
///
/// Scans `*.narinfo` files in `source`, verifies signatures, ingests
/// the referenced NAR into castore, persists PathInfo, and exports
/// the output to the local store directory on disk.
///
/// If `paths_filter` is `Some`, only narinfos whose store path matches
/// one of the given selectors (substring match) are imported.
pub async fn import_paths_from_cache_dir(
    handle: &StoreHandle,
    source: &Path,
    paths_filter: Option<&[String]>,
    options: &PullOptions,
) -> Result<PullReport, Error> {
    assert!(!source.as_os_str().is_empty(), "pull source must not be empty");
    handle.revalidate_overlay_bases()?;

    if !source.exists() {
        return Err(Error::Store(format!("pull source directory does not exist: {}", source.display())));
    }

    let narinfo_files = scan_narinfo_files(source).await?;
    assert!(narinfo_files.len() <= MAX_PULL_PATHS, "pull scan exceeds limit of {MAX_PULL_PATHS}");

    let mut pull_result = PullReport {
        imported_count: 0,
        skipped_already_present_count: 0,
        skipped_untrusted_count: 0,
        skipped_hash_mismatch_count: 0,
        skipped_missing_nar_count: 0,
        skipped_parse_error_count: 0,
        skipped_store_dir_mismatch_count: 0,
        total_nar_bytes: 0,
        paths: Vec::with_capacity(narinfo_files.len().min(256)),
    };
    let context = DirectoryPullContext {
        handle,
        source,
        paths_filter,
        options,
    };

    for narinfo_path in &narinfo_files {
        handle.revalidate_overlay_bases()?;
        pull_single_narinfo(&context, narinfo_path, &mut pull_result).await?;
        handle.revalidate_overlay_bases()?;
    }

    Ok(pull_result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HttpPullClientConfig {
    connect_timeout_secs: u64,
    read_timeout_secs: u64,
    max_redirect_hops: usize,
}

fn http_pull_client_config() -> HttpPullClientConfig {
    HttpPullClientConfig {
        connect_timeout_secs: HTTP_PULL_CONNECT_TIMEOUT_SECS,
        read_timeout_secs: HTTP_PULL_READ_TIMEOUT_SECS,
        max_redirect_hops: HTTP_PULL_MAX_REDIRECT_HOPS,
    }
}

fn http_pull_user_agent() -> String {
    format!("{HTTP_PULL_USER_AGENT_PREFIX}/{}", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn build_http_pull_client() -> Result<reqwest::Client, Error> {
    let config = http_pull_client_config();
    reqwest::Client::builder()
        .user_agent(http_pull_user_agent())
        .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
        .read_timeout(Duration::from_secs(config.read_timeout_secs))
        .redirect(Policy::none())
        .build()
        .map_err(|e| Error::Store(format!("building HTTP pull client: {e}")))
}

fn is_allowed_plain_http_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_loopback = ip == std::net::Ipv4Addr::LOCALHOST;
    let is_tailscale_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    let is_rfc1918 = matches!(octets, [10, ..] | [172, 16..=31, ..] | [192, 168, ..]);
    is_loopback || is_tailscale_cgnat || is_rfc1918
}

pub(crate) fn validate_http_cache_url(cache_url: &Url) -> Result<(), Error> {
    if !matches!(cache_url.scheme(), "http" | "https") {
        return Err(Error::Store(format!("HTTP pull requires http:// or https:// source, got {}", cache_url.scheme())));
    }
    if !cache_url.username().is_empty() || cache_url.password().is_some() {
        return Err(Error::Store(format!("HTTP pull source must not include URL credentials: {cache_url}")));
    }
    match (cache_url.scheme(), cache_url.host()) {
        ("https", Some(url::Host::Domain(domain))) if !domain.is_empty() => Ok(()),
        ("https", Some(url::Host::Ipv4(ip)))
            if !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast() && !ip.is_link_local() =>
        {
            Ok(())
        }
        ("https", Some(url::Host::Ipv6(ip))) if !ip.is_unspecified() && !ip.is_multicast() => Ok(()),
        ("http", Some(url::Host::Ipv4(ip))) if is_allowed_plain_http_ipv4(ip) => Ok(()),
        ("http", Some(url::Host::Ipv6(ip))) if ip.is_loopback() => Ok(()),
        ("http", _) => Err(Error::Store(format!(
            "HTTP pull plain http:// requires loopback, Tailscale CGNAT, or RFC1918 LAN IPv4 host: {cache_url}"
        ))),
        _ => Err(Error::Store(format!("HTTP pull source host is not permitted: {cache_url}"))),
    }
}

// r[impl cache_substitution.transport_normalization]
fn multi_frame_bzip2_decoder<R>(reader: R) -> async_compression::tokio::bufread::BzDecoder<R>
where R: AsyncBufRead {
    let mut decoder = async_compression::tokio::bufread::BzDecoder::new(reader);
    decoder.multiple_members(true);
    decoder
}

// r[impl cache_substitution.transport_normalization]
fn multi_frame_gzip_decoder<R>(reader: R) -> async_compression::tokio::bufread::GzipDecoder<R>
where R: AsyncBufRead {
    let mut decoder = async_compression::tokio::bufread::GzipDecoder::new(reader);
    decoder.multiple_members(true);
    decoder
}

// r[impl cache_substitution.transport_normalization]
fn multi_frame_xz_decoder<R>(reader: R) -> async_compression::tokio::bufread::XzDecoder<R>
where R: AsyncBufRead {
    let mut decoder = async_compression::tokio::bufread::XzDecoder::new(reader);
    decoder.multiple_members(true);
    decoder
}

// r[impl cache_substitution.transport_normalization]
fn multi_frame_zstd_decoder<R>(reader: R) -> async_compression::tokio::bufread::ZstdDecoder<R>
where R: AsyncBufRead {
    let mut decoder = async_compression::tokio::bufread::ZstdDecoder::new(reader);
    decoder.multiple_members(true);
    decoder
}

// r[impl cache_substitution.transport_normalization]
/// Decode cache transport bytes before ingesting and hashing the signed NAR.
/// NarHash covers the uncompressed NAR, not the URL payload.
///
/// Note on `br` (brotli): `brotli` is not present in the offline workspace `Cargo.lock`,
/// so `Some("br")` is explicitly rejected with a clean unsupported-compression error rather
/// than adding an unvendored crate dependency.
pub(crate) fn decoded_nar_reader<R>(reader: R, compression: Option<&str>) -> Option<Box<dyn AsyncRead + Send + Unpin>>
where R: AsyncBufRead + Send + Unpin + 'static {
    match compression {
        None => Some(Box::new(reader)),
        Some("bzip2") => Some(Box::new(multi_frame_bzip2_decoder(reader))),
        Some("gzip") => Some(Box::new(multi_frame_gzip_decoder(reader))),
        Some("xz") => Some(Box::new(multi_frame_xz_decoder(reader))),
        Some("zstd") => Some(Box::new(multi_frame_zstd_decoder(reader))),
        Some("br") => None,
        Some(_) => None,
    }
}

// r[impl cache_substitution.transport_normalization]
pub(crate) fn normalize_http_cache_base_url(cache_url: &Url) -> Url {
    let mut normalized = cache_url.clone();
    normalized.set_query(None);
    normalized.set_fragment(None);
    let current_path = normalized.path().to_string();
    if !current_path.ends_with('/') {
        normalized.set_path(&format!("{current_path}/"));
    }
    normalized
}

pub(crate) fn narinfo_url_for_digest(cache_url: &Url, digest: [u8; 20]) -> Result<Url, Error> {
    let narinfo_name = format!("{}.narinfo", nixbase32::encode(&digest));
    cache_url
        .join(&narinfo_name)
        .map_err(|e| Error::Store(format!("joining cache URL {cache_url} with {narinfo_name}: {e}")))
}

pub(crate) fn nix_cache_info_url(cache_url: &Url) -> Result<Url, Error> {
    cache_url
        .join(NIX_CACHE_INFO_FILE_NAME)
        .map_err(|e| Error::Store(format!("joining cache URL {cache_url} with {NIX_CACHE_INFO_FILE_NAME}: {e}")))
}

async fn fetch_remote_nix_cache_info(
    client: &reqwest::Client,
    cache_url: &Url,
    auth: &CacheAuthConfig,
) -> Result<Option<NixCacheInfo>, String> {
    let cache_info_url = nix_cache_info_url(cache_url).map_err(|e| e.to_string())?;
    let request = auth.apply_to_http_request(client.get(cache_info_url.clone()), &cache_info_url);
    let response = request.send().await.map_err(|e| format!("requesting {cache_info_url}: {e}"))?;

    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("requesting {cache_info_url}: HTTP {}", response.status()));
    }

    let cache_info_text = response.text().await.map_err(|e| format!("reading {cache_info_url}: {e}"))?;
    let parsed = parse_nix_cache_info(&cache_info_text);
    if parsed.store_dir.is_none() {
        return Err(format!("{cache_info_url} does not contain a parseable StoreDir"));
    }
    Ok(Some(parsed))
}

async fn validate_remote_store_dir(
    client: &reqwest::Client,
    cache_url: &Url,
    local_store_dir: &str,
    auth: &CacheAuthConfig,
) -> Result<(), Error> {
    match fetch_remote_nix_cache_info(client, cache_url, auth).await {
        Ok(Some(cache_info)) => {
            if let Some(remote_store_dir) = cache_info.store_dir.as_deref() {
                validate_store_dir_compatibility(cache_url.as_str(), remote_store_dir, local_store_dir)?;
            }
        }
        Ok(None) => {
            tracing::warn!(cache_url = %cache_url, "remote nix-cache-info missing; proceeding without StoreDir preflight");
        }
        Err(detail) => {
            tracing::warn!(cache_url = %cache_url, "remote nix-cache-info unavailable or invalid: {detail}");
        }
    }
    Ok(())
}

pub(crate) fn verify_narinfo_signatures(narinfo: &NarInfo<'_>, store_dir: &str, options: &PullOptions) -> bool {
    if options.trust_unsigned {
        return true;
    }
    if options.trusted_public_keys.is_empty() {
        return false;
    }
    let fingerprint = narinfo.fingerprint_with_store_dir(store_dir);
    narinfo
        .signatures
        .iter()
        .any(|signature| options.trusted_public_keys.iter().any(|key| key.verify(&fingerprint, signature)))
}

async fn fetch_http_narinfo_text(
    client: &reqwest::Client,
    cache_url: &Url,
    digest: [u8; 20],
    auth: &CacheAuthConfig,
) -> Result<Option<String>, String> {
    fetch_http_narinfo_text_bounded(client, cache_url, digest, MAX_HTTP_CLOSURE_NARINFO_BYTES, auth).await
}

async fn fetch_http_narinfo_text_bounded(
    client: &reqwest::Client,
    cache_url: &Url,
    digest: [u8; 20],
    max_bytes: u64,
    auth: &CacheAuthConfig,
) -> Result<Option<String>, String> {
    if max_bytes == 0 {
        return Err("narinfo byte limit must be positive".to_string());
    }
    let narinfo_url = narinfo_url_for_digest(cache_url, digest).map_err(|error| error.to_string())?;
    let request = auth.apply_to_http_request(client.get(narinfo_url.clone()), &narinfo_url);
    let response = request.send().await.map_err(|error| format!("requesting {narinfo_url}: {error}"))?;

    if matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("requesting {narinfo_url}: HTTP {}", response.status()));
    }
    if response.content_length().is_some_and(|content_length| content_length > max_bytes) {
        return Err(format!("narinfo response exceeds {max_bytes} bytes"));
    }

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.try_next().await.map_err(|error| format!("reading {narinfo_url}: {error}"))? {
        let next_length = u64::try_from(bytes.len())
            .ok()
            .and_then(|length| length.checked_add(u64::try_from(chunk.len()).ok()?))
            .ok_or_else(|| "narinfo response size overflow".to_string())?;
        if next_length > max_bytes {
            return Err(format!("narinfo response exceeds {max_bytes} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(bytes).map_err(|error| format!("narinfo response is not UTF-8: {error}"))?;
    debug_assert!(u64::try_from(text.len()).is_ok_and(|length| length <= max_bytes));
    debug_assert!(!narinfo_url.as_str().is_empty());
    Ok(Some(text))
}

pub(crate) fn resolve_relative_nar_url(cache_url: &Url, narinfo_url_field: &str) -> Result<Url, String> {
    let has_scheme = Url::parse(narinfo_url_field).is_ok();
    if has_scheme || narinfo_url_field.starts_with("//") || narinfo_url_field.starts_with('/') {
        return Err(format!("narinfo URL must be relative, got {narinfo_url_field}"));
    }
    cache_url
        .join(narinfo_url_field)
        .map_err(|e| format!("joining narinfo URL {narinfo_url_field}: {e}"))
}

pub async fn import_paths_from_http_cache(
    handle: &StoreHandle,
    cache_url: &Url,
    paths: &[StorePath<String>],
    options: &PullOptions,
) -> Result<PullReport, Error> {
    let auth = CacheAuthConfig::default();
    import_paths_from_http_cache_with_auth(handle, cache_url, paths, options, &auth).await
}

/// Import specific store paths from an HTTP(S) binary cache with optional authentication.
pub async fn import_paths_from_http_cache_with_auth(
    handle: &StoreHandle,
    cache_url: &Url,
    paths: &[StorePath<String>],
    options: &PullOptions,
    auth: &CacheAuthConfig,
) -> Result<PullReport, Error> {
    assert!(!cache_url.as_str().is_empty(), "cache URL must not be empty");
    assert!(paths.len() <= MAX_PULL_PATHS, "pull batch exceeds limit of {MAX_PULL_PATHS}");
    let _source_lease = handle.admit_http_source(cache_url)?;
    handle.revalidate_overlay_bases()?;

    validate_http_cache_url(cache_url)?;

    let client = build_http_pull_client()?;
    let normalized_cache_url = normalize_http_cache_base_url(cache_url);
    validate_remote_store_dir(&client, &normalized_cache_url, handle.store_dir(), auth).await?;

    let mut pull_result = empty_pull_report(paths.len());
    let context = HttpPullContext {
        handle,
        client: &client,
        cache_url: &normalized_cache_url,
        options,
        auth,
    };

    for requested_path in paths {
        handle.revalidate_overlay_bases()?;
        pull_single_http_path(&context, requested_path, &mut pull_result).await?;
        handle.revalidate_overlay_bases()?;
    }

    Ok(pull_result)
}

/// Discover and import one complete signed HTTP cache closure.
/// r[impl cache_substitution.complete_http_closure_pull]
pub async fn import_http_cache_closure(
    handle: &StoreHandle,
    cache_url: &Url,
    root: &StorePath<String>,
    options: &PullOptions,
    limits: HttpClosureLimits,
) -> Result<HttpClosurePullReport, Error> {
    import_http_cache_closures(handle, cache_url, std::slice::from_ref(root), options, limits).await
}

/// Discover and import one complete signed HTTP cache closure with optional authentication.
pub async fn import_http_cache_closure_with_auth(
    handle: &StoreHandle,
    cache_url: &Url,
    root: &StorePath<String>,
    options: &PullOptions,
    limits: HttpClosureLimits,
    auth: &CacheAuthConfig,
) -> Result<HttpClosurePullReport, Error> {
    import_http_cache_closures_with_auth(handle, cache_url, std::slice::from_ref(root), options, limits, auth).await
}

/// Discover and import one or more complete signed HTTP cache closures in one batch.
///
/// Shares a single HTTP client (keep-alive) across all roots, deduplicates shared
/// closure members, and skips all network I/O when the complete transitive closure
/// for every root is already present, trusted, and complete locally.
pub async fn import_http_cache_closures(
    handle: &StoreHandle,
    cache_url: &Url,
    roots: &[StorePath<String>],
    options: &PullOptions,
    limits: HttpClosureLimits,
) -> Result<HttpClosurePullReport, Error> {
    let auth = CacheAuthConfig::default();
    import_http_cache_closures_with_auth(handle, cache_url, roots, options, limits, &auth).await
}

/// Discover and import one or more complete signed HTTP cache closures with optional
/// authentication.
pub async fn import_http_cache_closures_with_auth(
    handle: &StoreHandle,
    cache_url: &Url,
    roots: &[StorePath<String>],
    options: &PullOptions,
    limits: HttpClosureLimits,
    auth: &CacheAuthConfig,
) -> Result<HttpClosurePullReport, Error> {
    import_http_cache_closure_with_validator_and_auth(handle, cache_url, roots, options, limits, auth, |_| Ok(())).await
}

/// Discover and validate the complete metadata closure before content import.
pub async fn import_http_cache_closure_with_validator<F>(
    handle: &StoreHandle,
    cache_url: &Url,
    roots: &[StorePath<String>],
    options: &PullOptions,
    limits: HttpClosureLimits,
    validate_plan: F,
) -> Result<HttpClosurePullReport, Error>
where
    F: FnOnce(&HttpClosurePlan) -> Result<(), String>,
{
    let auth = CacheAuthConfig::default();
    import_http_cache_closure_with_validator_and_auth(handle, cache_url, roots, options, limits, &auth, validate_plan)
        .await
}

/// Discover and validate the complete metadata closure before content import, with authentication.
pub async fn import_http_cache_closure_with_validator_and_auth<F>(
    handle: &StoreHandle,
    cache_url: &Url,
    roots: &[StorePath<String>],
    options: &PullOptions,
    limits: HttpClosureLimits,
    auth: &CacheAuthConfig,
    validate_plan: F,
) -> Result<HttpClosurePullReport, Error>
where
    F: FnOnce(&HttpClosurePlan) -> Result<(), String>,
{
    if roots.is_empty() {
        return Err(Error::Store("http-closure-roots-empty".to_string()));
    }
    let _source_lease = handle.admit_http_source(cache_url)?;
    handle.revalidate_overlay_bases()?;
    validate_http_cache_url(cache_url)?;
    let normalized_cache_url = normalize_http_cache_base_url(cache_url);

    // 100x warm fast-path: if every requested root and every transitive reference
    // is already persisted with trusted signatures and complete castore content,
    // return immediately with zero HTTP requests.
    if let Some((plan, local_members)) =
        try_resolve_local_complete_closure(handle, &normalized_cache_url, roots, options, limits).await?
    {
        if !verify_http_closure_plan_identity(&plan).map_err(http_closure_plan_error)? {
            return Err(Error::Store("http-closure-plan-identity-mismatch".to_string()));
        }
        validate_plan(&plan).map_err(Error::Store)?;
        for member in &plan.members {
            let path_info = local_members
                .get(&member.store_path)
                .ok_or_else(|| Error::Store(format!("http-closure-local-member-missing: {}", member.store_path)))?;
            ensure_local_path_materialized(handle, path_info).await?;
        }
        let reused_complete_count = u32::try_from(plan.members.len())
            .map_err(|_| Error::Store("http-closure-reused-count-overflow".to_string()))?;
        let mut pull = empty_pull_report(0);
        pull.skipped_already_present_count = reused_complete_count;
        handle.revalidate_overlay_bases()?;
        return Ok(HttpClosurePullReport {
            plan,
            pull,
            reused_complete_count,
            roots_admitted: true,
        });
    }

    let client = build_http_pull_client()?;
    validate_remote_store_dir(&client, &normalized_cache_url, handle.store_dir(), auth).await?;

    let discovered =
        discover_http_cache_closure(handle, &client, &normalized_cache_url, roots, options, limits, auth).await?;
    if !verify_http_closure_plan_identity(&discovered.plan).map_err(http_closure_plan_error)? {
        return Err(Error::Store("http-closure-plan-identity-mismatch".to_string()));
    }
    validate_plan(&discovered.plan).map_err(Error::Store)?;
    let report =
        import_discovered_http_closure(handle, &client, &normalized_cache_url, options, auth, discovered).await?;
    handle.revalidate_overlay_bases()?;
    Ok(report)
}

/// Probe whether one path is offered by the signed HTTP cache, without importing content.
///
/// A hit requires a bounded narinfo response whose store path matches and whose
/// signature verifies against `options.trusted_public_keys`.
pub async fn probe_http_cache_path(
    handle: &StoreHandle,
    cache_url: &Url,
    path: &StorePath<String>,
    options: &PullOptions,
) -> Result<bool, Error> {
    let auth = CacheAuthConfig::default();
    probe_http_cache_path_with_auth(handle, cache_url, path, options, &auth).await
}

/// Probe whether one path is offered by an authenticated signed HTTP cache, without importing
/// content.
pub async fn probe_http_cache_path_with_auth(
    handle: &StoreHandle,
    cache_url: &Url,
    path: &StorePath<String>,
    options: &PullOptions,
    auth: &CacheAuthConfig,
) -> Result<bool, Error> {
    assert!(!cache_url.as_str().is_empty(), "cache URL must not be empty");
    if options.trusted_public_keys.is_empty() {
        assert!(options.trust_unsigned, "probe requires a trust set");
    }
    let _source_lease = handle.admit_http_source(cache_url)?;
    validate_http_cache_url(cache_url)?;
    let client = build_http_pull_client()?;
    let normalized_cache_url = normalize_http_cache_base_url(cache_url);
    validate_remote_store_dir(&client, &normalized_cache_url, handle.store_dir(), auth).await?;
    match fetch_http_narinfo_text_bounded(
        &client,
        &normalized_cache_url,
        *path.digest(),
        MAX_HTTP_CLOSURE_NARINFO_BYTES,
        auth,
    )
    .await
    {
        Ok(Some(text)) => {
            strict_http_closure_observation(&text, path, handle.store_dir(), options)?;
            Ok(true)
        }
        Ok(None) => Ok(false),
        Err(detail) => Err(Error::Store(format!("http-cache-probe-failed: {path}: {detail}"))),
    }
}

#[derive(Debug)]
struct DiscoveredHttpNarinfo {
    path: StorePath<String>,
    text: String,
}

#[derive(Debug)]
enum DiscoveredClosureMember {
    Http(DiscoveredHttpNarinfo),
    LocalComplete(Box<PathInfo>),
}

#[derive(Debug)]
struct DiscoveredHttpClosure {
    plan: HttpClosurePlan,
    members: BTreeMap<String, DiscoveredClosureMember>,
}

fn local_pathinfo_observation_blake3(path_info: &PathInfo, store_dir: &str) -> [u8; 32] {
    const LOCAL_CLOSURE_OBSERVATION_DOMAIN: &[u8] = b"mantle-local-closure-reuse-v1\0";
    let mut references = path_info.references.iter().map(ToString::to_string).collect::<Vec<_>>();
    references.sort();
    let mut hasher = blake3::Hasher::new();
    hasher.update(LOCAL_CLOSURE_OBSERVATION_DOMAIN);
    hasher.update(store_dir.as_bytes());
    hasher.update(b"\0");
    hasher.update(path_info.store_path.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(&path_info.nar_sha256);
    hasher.update(&path_info.nar_size.to_le_bytes());
    for reference in &references {
        hasher.update(reference.as_bytes());
        hasher.update(b"\0");
    }
    *hasher.finalize().as_bytes()
}

fn pathinfo_has_duplicate_references(references: &[StorePath<String>]) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    for reference in references {
        if !seen.insert(reference.digest()) {
            return true;
        }
    }
    false
}

pub(crate) async fn local_closure_observation(
    handle: &StoreHandle,
    requested_path: &StorePath<String>,
    options: &PullOptions,
) -> Result<Option<(HttpClosureObservation, PathInfo)>, Error> {
    let Some(path_info) = handle
        .pathinfo_service()
        .get(*requested_path.digest())
        .await
        .map_err(|error| Error::PathInfoService(format!("checking local closure member PathInfo: {error}")))?
    else {
        return Ok(None);
    };
    if path_info.store_path != *requested_path {
        return Ok(None);
    }
    if !verify_pathinfo_signatures(&path_info, handle.store_dir(), options) {
        return Ok(None);
    }
    if !handle.castore_has_complete_content(&path_info.node).await? {
        return Ok(None);
    }
    if pathinfo_has_duplicate_references(&path_info.references) {
        return Ok(None);
    }
    let observation = HttpClosureObservation {
        requested_path: requested_path.clone(),
        returned_path: path_info.store_path.clone(),
        references: path_info.references.clone(),
        nar_sha256: path_info.nar_sha256,
        nar_size: path_info.nar_size,
        narinfo_blake3: local_pathinfo_observation_blake3(&path_info, handle.store_dir()),
    };
    Ok(Some((observation, path_info)))
}

async fn try_resolve_local_complete_closure(
    handle: &StoreHandle,
    cache_url: &Url,
    roots: &[StorePath<String>],
    options: &PullOptions,
    limits: HttpClosureLimits,
) -> Result<Option<(HttpClosurePlan, BTreeMap<String, PathInfo>)>, Error> {
    let trust_policy_blake3 = http_pull_trust_policy_blake3(options)?;
    let mut builder = HttpClosurePlanBuilder::new(
        roots.to_vec(),
        cache_url.to_string(),
        trust_policy_blake3,
        handle.store_dir().to_string(),
        limits,
    )
    .map_err(http_closure_plan_error)?;
    let mut local_members = BTreeMap::new();

    while let Some(request) = builder.take_next_request().map_err(http_closure_plan_error)? {
        let Some((observation, path_info)) = local_closure_observation(handle, &request.path, options).await? else {
            return Ok(None);
        };
        let map_key = request.path.to_string();
        if builder.observe(observation).is_err() {
            return Ok(None);
        }
        local_members.insert(map_key, path_info);
    }
    let plan = builder.finalize().map_err(http_closure_plan_error)?;
    if plan.members.len() != local_members.len() {
        return Ok(None);
    }
    Ok(Some((plan, local_members)))
}

pub(crate) async fn ensure_local_path_materialized(handle: &StoreHandle, path_info: &PathInfo) -> Result<(), Error> {
    let abs_path = path_info.store_path.to_absolute_path_with_prefix(handle.output_dir_str());
    match std::fs::symlink_metadata(Path::new(&abs_path)) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            export_admitted_path(handle, path_info, PullTransport::Http).await
        }
        Err(error) => Err(Error::Export(format!("inspecting materialized closure member {abs_path}: {error}"))),
    }
}

async fn discover_http_cache_closure(
    handle: &StoreHandle,
    client: &reqwest::Client,
    cache_url: &Url,
    roots: &[StorePath<String>],
    options: &PullOptions,
    limits: HttpClosureLimits,
    auth: &CacheAuthConfig,
) -> Result<DiscoveredHttpClosure, Error> {
    let store_dir = handle.store_dir();
    let trust_policy_blake3 = http_pull_trust_policy_blake3(options)?;
    let mut builder = HttpClosurePlanBuilder::new(
        roots.to_vec(),
        cache_url.to_string(),
        trust_policy_blake3,
        store_dir.to_string(),
        limits,
    )
    .map_err(http_closure_plan_error)?;
    let mut members = BTreeMap::new();

    while let Some(request) = builder.take_next_request().map_err(http_closure_plan_error)? {
        let map_key = request.path.to_string();
        if let Some((observation, path_info)) = local_closure_observation(handle, &request.path, options).await? {
            builder.observe(observation).map_err(http_closure_plan_error)?;
            members.insert(map_key, DiscoveredClosureMember::LocalComplete(Box::new(path_info)));
            continue;
        }
        let text =
            fetch_required_closure_narinfo(client, cache_url, &request.path, limits.max_narinfo_bytes, auth).await?;
        let observation = strict_http_closure_observation(&text, &request.path, store_dir, options)?;
        builder.observe(observation).map_err(http_closure_plan_error)?;
        members.insert(
            map_key,
            DiscoveredClosureMember::Http(DiscoveredHttpNarinfo {
                path: request.path,
                text,
            }),
        );
    }
    let plan = builder.finalize().map_err(http_closure_plan_error)?;
    if plan.members.len() != members.len() {
        return Err(Error::Store("http-closure-plan-member-count-mismatch".to_string()));
    }
    debug_assert!(!plan.roots.is_empty() && plan.roots.len() <= roots.len());
    debug_assert_eq!(plan.members.len(), members.len());
    Ok(DiscoveredHttpClosure { plan, members })
}

async fn fetch_required_closure_narinfo(
    client: &reqwest::Client,
    cache_url: &Url,
    path: &StorePath<String>,
    max_bytes: u64,
    auth: &CacheAuthConfig,
) -> Result<String, Error> {
    match fetch_http_narinfo_text_bounded(client, cache_url, *path.digest(), max_bytes, auth).await {
        Ok(Some(text)) => Ok(text),
        Ok(None) => Err(Error::Store(format!("http-closure-missing-narinfo: {path}"))),
        Err(detail) => Err(Error::Store(format!("http-closure-narinfo-fetch-failed: {path}: {detail}"))),
    }
}

fn strict_http_closure_observation(
    text: &str,
    requested_path: &StorePath<String>,
    store_dir: &str,
    options: &PullOptions,
) -> Result<HttpClosureObservation, Error> {
    let narinfo = NarInfo::parse_with_store_dir(text, store_dir)
        .map_err(|error| Error::Store(format!("http-closure-narinfo-parse-failed: {requested_path}: {error}")))?;
    let returned_path = narinfo.store_path.to_owned();
    if returned_path != *requested_path {
        return Err(Error::Store(format!(
            "http-closure-returned-path-mismatch: requested {requested_path}, returned {returned_path}"
        )));
    }
    if !verify_narinfo_signatures(&narinfo, store_dir, options) {
        return Err(Error::Store(format!("http-closure-untrusted-narinfo: {requested_path}")));
    }
    let observation = HttpClosureObservation {
        requested_path: requested_path.clone(),
        returned_path,
        references: narinfo.references.iter().map(StorePath::to_owned).collect(),
        nar_sha256: narinfo.nar_hash,
        nar_size: narinfo.nar_size,
        narinfo_blake3: *blake3::hash(text.as_bytes()).as_bytes(),
    };
    debug_assert_eq!(observation.requested_path, observation.returned_path);
    debug_assert!(!text.is_empty());
    Ok(observation)
}

async fn import_discovered_http_closure(
    handle: &StoreHandle,
    client: &reqwest::Client,
    cache_url: &Url,
    options: &PullOptions,
    auth: &CacheAuthConfig,
    discovered: DiscoveredHttpClosure,
) -> Result<HttpClosurePullReport, Error> {
    let mut pull = empty_pull_report(discovered.plan.members.len());
    let mut reused_complete_count = 0_u32;
    let context = HttpPullContext {
        handle,
        client,
        cache_url,
        options,
        auth,
    };

    for member in &discovered.plan.members {
        let discovered_member = discovered
            .members
            .get(&member.store_path)
            .ok_or_else(|| Error::Store(format!("http-closure-missing-planned-metadata: {}", member.store_path)))?;
        match discovered_member {
            DiscoveredClosureMember::LocalComplete(path_info) => {
                ensure_local_path_materialized(handle, path_info).await?;
                reused_complete_count = reused_complete_count.saturating_add(1);
                pull.skipped_already_present_count = pull.skipped_already_present_count.saturating_add(1);
            }
            DiscoveredClosureMember::Http(discovered_narinfo) => {
                if local_member_is_complete(handle, discovered_narinfo, member, options).await? {
                    ensure_local_member_exported(handle, &discovered_narinfo.path).await?;
                    reused_complete_count = reused_complete_count.saturating_add(1);
                    pull.skipped_already_present_count = pull.skipped_already_present_count.saturating_add(1);
                    continue;
                }
                import_planned_http_member(&context, discovered_narinfo, member, &mut pull).await?;
            }
        }
    }

    let members_by_path = discovered
        .plan
        .members
        .iter()
        .map(|member| (member.store_path.as_str(), member))
        .collect::<BTreeMap<_, _>>();
    let mut roots_admitted = true;
    for root in &discovered.plan.roots {
        let root_member = discovered
            .members
            .get(root)
            .ok_or_else(|| Error::Store(format!("http-closure-seed-metadata-missing-after-import: {root}")))?;
        let member = members_by_path
            .get(root.as_str())
            .ok_or_else(|| Error::Store(format!("http-closure-seed-not-in-plan: {root}")))?;
        let admitted = match root_member {
            DiscoveredClosureMember::LocalComplete(path_info) => {
                local_path_is_complete(handle, &path_info.store_path, member, options).await?
            }
            DiscoveredClosureMember::Http(discovered_narinfo) => {
                local_member_is_complete(handle, discovered_narinfo, member, options).await?
            }
        };
        roots_admitted = roots_admitted && admitted;
    }
    if !roots_admitted {
        return Err(Error::Store("http-closure-seed-not-admitted".to_string()));
    }
    debug_assert_eq!(pull.imported_count.saturating_add(reused_complete_count) as usize, discovered.plan.members.len());
    Ok(HttpClosurePullReport {
        plan: discovered.plan,
        pull,
        reused_complete_count,
        roots_admitted,
    })
}

async fn local_member_is_complete(
    handle: &StoreHandle,
    discovered: &DiscoveredHttpNarinfo,
    member: &HttpClosurePlanMember,
    options: &PullOptions,
) -> Result<bool, Error> {
    local_path_is_complete(handle, &discovered.path, member, options).await
}

async fn local_path_is_complete(
    handle: &StoreHandle,
    expected_path: &StorePath<String>,
    member: &HttpClosurePlanMember,
    options: &PullOptions,
) -> Result<bool, Error> {
    let Some(path_info) = handle
        .pathinfo_service()
        .get(*expected_path.digest())
        .await
        .map_err(|error| Error::PathInfoService(format!("checking closure member PathInfo: {error}")))?
    else {
        return Ok(false);
    };
    ensure_pathinfo_matches_plan(&path_info, expected_path, member)?;
    if !verify_pathinfo_signatures(&path_info, handle.store_dir(), options) {
        return Ok(false);
    }
    let is_complete = handle.castore_has_complete_content(&path_info.node).await?;
    debug_assert_eq!(path_info.store_path, *expected_path);
    debug_assert_eq!(path_info.nar_size, member.nar_size);
    Ok(is_complete)
}

fn ensure_pathinfo_matches_plan(
    path_info: &PathInfo,
    expected_path: &StorePath<String>,
    member: &HttpClosurePlanMember,
) -> Result<(), Error> {
    let mut references = path_info.references.iter().map(ToString::to_string).collect::<Vec<_>>();
    references.sort();
    let nar_sha256_hex = data_encoding::HEXLOWER.encode(&path_info.nar_sha256);
    if path_info.store_path != *expected_path
        || path_info.store_path.to_string() != member.store_path
        || path_info.nar_size != member.nar_size
        || nar_sha256_hex != member.nar_sha256_hex
        || references != member.references
    {
        return Err(Error::Store(format!("http-closure-local-metadata-conflict: {}", member.store_path)));
    }
    debug_assert_eq!(references, member.references);
    debug_assert_eq!(nar_sha256_hex, member.nar_sha256_hex);
    Ok(())
}

pub(crate) fn verify_pathinfo_signatures(path_info: &PathInfo, store_dir: &str, options: &PullOptions) -> bool {
    if options.trust_unsigned {
        return true;
    }
    if options.trusted_public_keys.is_empty() {
        return false;
    }
    let store_path_ref = path_info.store_path.as_ref();
    let references = path_info.references.iter().map(StorePath::as_ref).collect::<Vec<_>>();
    let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
        &store_path_ref,
        &path_info.nar_sha256,
        path_info.nar_size,
        references.iter(),
        store_dir,
    );
    let is_trusted = path_info
        .signatures
        .iter()
        .any(|signature| options.trusted_public_keys.iter().any(|key| key.verify(&fingerprint, &signature.as_ref())));
    debug_assert!(!store_dir.is_empty());
    debug_assert!(options.trust_unsigned || !is_trusted || !path_info.signatures.is_empty());
    is_trusted
}

async fn ensure_local_member_exported(handle: &StoreHandle, path: &StorePath<String>) -> Result<(), Error> {
    let Some(path_info) = handle
        .pathinfo_service()
        .get(*path.digest())
        .await
        .map_err(|error| Error::PathInfoService(format!("loading reusable closure member: {error}")))?
    else {
        return Err(Error::Store(format!("http-closure-reusable-member-disappeared: {path}")));
    };
    if path_info.store_path != *path {
        return Err(Error::Store(format!("http-closure-reusable-member-identity-conflict: {path}")));
    }
    export_admitted_path(handle, &path_info, PullTransport::Http).await
}

async fn import_planned_http_member(
    context: &HttpPullContext<'_>,
    discovered: &DiscoveredHttpNarinfo,
    member: &HttpClosurePlanMember,
    result: &mut PullReport,
) -> Result<(), Error> {
    let narinfo = NarInfo::parse_with_store_dir(&discovered.text, context.handle.store_dir()).map_err(|error| {
        Error::Store(format!("http-closure-planned-narinfo-parse-failed: {}: {error}", member.store_path))
    })?;
    ensure_narinfo_matches_plan(&narinfo, &discovered.text, member, context.options, context.handle.store_dir())?;
    let ingested = match ingest_http_nar(context, &narinfo, &member.store_path, result).await? {
        NarIngestion::Ingested(ingested) => ingested,
        NarIngestion::Refused(refusal) => {
            return Err(Error::Store(format!(
                "http-closure-content-admission-failed: {}: {}",
                member.store_path,
                refusal.render()
            )));
        }
    };
    if ingested.nar_sha256 != narinfo.nar_hash || ingested.nar_size_bytes != narinfo.nar_size {
        return Err(Error::Store(format!("http-closure-nar-facts-mismatch: {}", member.store_path)));
    }
    let path_info = path_info_from_narinfo(
        discovered.path.clone(),
        ingested.node,
        ingested.nar_sha256,
        ingested.nar_size_bytes,
        &narinfo,
    );
    persist_pulled_admission(
        context.handle,
        PulledPathAdmission {
            path_info,
            transport: PullTransport::Http,
        },
        result,
    )
    .await
}

fn ensure_narinfo_matches_plan(
    narinfo: &NarInfo<'_>,
    text: &str,
    member: &HttpClosurePlanMember,
    options: &PullOptions,
    store_dir: &str,
) -> Result<(), Error> {
    let mut references = narinfo.references.iter().map(ToString::to_string).collect::<Vec<_>>();
    references.sort();
    let nar_hash_hex = data_encoding::HEXLOWER.encode(&narinfo.nar_hash);
    let narinfo_blake3 = blake3::hash(text.as_bytes()).to_hex().to_string();
    if narinfo.store_path.to_string() != member.store_path
        || narinfo.nar_size != member.nar_size
        || nar_hash_hex != member.nar_sha256_hex
        || references != member.references
        || narinfo_blake3 != member.narinfo_blake3
    {
        return Err(Error::Store(format!("http-closure-planned-metadata-mismatch: {}", member.store_path)));
    }
    if !verify_narinfo_signatures(narinfo, store_dir, options) {
        return Err(Error::Store(format!("http-closure-planned-signature-mismatch: {}", member.store_path)));
    }
    debug_assert_eq!(references, member.references);
    debug_assert_eq!(nar_hash_hex, member.nar_sha256_hex);
    Ok(())
}

#[derive(Serialize)]
struct HttpPullTrustIdentity {
    trust_unsigned: bool,
    trusted_public_keys: Vec<String>,
}

fn http_pull_trust_policy_blake3(options: &PullOptions) -> Result<String, Error> {
    const TRUST_POLICY_DOMAIN: &[u8] = b"mantle-http-pull-trust-policy-v1\0";
    let mut trusted_public_keys = options.trusted_public_keys.iter().map(ToString::to_string).collect::<Vec<_>>();
    trusted_public_keys.sort();
    trusted_public_keys.dedup();
    let identity = HttpPullTrustIdentity {
        trust_unsigned: options.trust_unsigned,
        trusted_public_keys,
    };
    let bytes = serde_json::to_vec(&identity)
        .map_err(|error| Error::Store(format!("serializing HTTP pull trust identity: {error}")))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(TRUST_POLICY_DOMAIN);
    hasher.update(&bytes);
    let digest = hasher.finalize().to_hex().to_string();
    debug_assert!(!bytes.is_empty());
    debug_assert_eq!(digest.len(), 64);
    Ok(digest)
}

fn http_closure_plan_error(error: crate::http_closure::HttpClosurePlanError) -> Error {
    Error::Store(error.to_string())
}

fn empty_pull_report(expected_paths: usize) -> PullReport {
    PullReport {
        imported_count: 0,
        skipped_already_present_count: 0,
        skipped_untrusted_count: 0,
        skipped_hash_mismatch_count: 0,
        skipped_missing_nar_count: 0,
        skipped_parse_error_count: 0,
        skipped_store_dir_mismatch_count: 0,
        total_nar_bytes: 0,
        paths: Vec::with_capacity(expected_paths.min(256)),
    }
}

struct HttpPullContext<'a> {
    handle: &'a StoreHandle,
    client: &'a reqwest::Client,
    cache_url: &'a Url,
    options: &'a PullOptions,
    auth: &'a CacheAuthConfig,
}

async fn pull_single_http_path(
    context: &HttpPullContext<'_>,
    requested_path: &StorePath<String>,
    result: &mut PullReport,
) -> Result<(), Error> {
    assert!(!requested_path.name().is_empty());
    assert!(!context.handle.store_dir().is_empty());
    let requested_digest: [u8; 20] = *requested_path.digest();
    let requested_path_text = requested_path.to_string();
    if let Some(existing) = context
        .handle
        .pathinfo_service()
        .get(requested_digest)
        .await
        .map_err(|e| Error::PathInfoService(format!("checking existing PathInfo: {e}")))?
        && existing.store_path == *requested_path
        && verify_pathinfo_signatures(&existing, context.handle.store_dir(), context.options)
        && materialized_nar_matches(
            Path::new(context.handle.output_dir_str()).join(&requested_path_text).as_path(),
            &existing,
        )
        .await?
    {
        result.skipped_already_present_count = result.skipped_already_present_count.saturating_add(1);
        return Ok(());
    }
    let Some(narinfo_text) = fetch_http_narinfo_for_path(context, requested_digest, &requested_path_text, result).await
    else {
        return Ok(());
    };
    let Some(narinfo) = parse_http_narinfo(
        HttpNarinfoParseInput {
            text: &narinfo_text,
            requested_path_text: &requested_path_text,
            store_dir: context.handle.store_dir(),
            options: context.options,
        },
        result,
    ) else {
        return Ok(());
    };
    let NarIngestion::Ingested(ingested) = ingest_http_nar(context, &narinfo, &requested_path_text, result).await?
    else {
        return Ok(());
    };
    if ingested.nar_sha256 != narinfo.nar_hash || ingested.nar_size_bytes != narinfo.nar_size {
        result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
        return Ok(());
    }
    let path_info = path_info_from_narinfo(
        requested_path.clone(),
        ingested.node,
        ingested.nar_sha256,
        ingested.nar_size_bytes,
        &narinfo,
    );
    persist_pulled_admission(
        context.handle,
        PulledPathAdmission {
            path_info,
            transport: PullTransport::Http,
        },
        result,
    )
    .await
}

async fn fetch_http_narinfo_for_path(
    context: &HttpPullContext<'_>,
    requested_digest: [u8; 20],
    requested_path_text: &str,
    result: &mut PullReport,
) -> Option<String> {
    assert!(!requested_path_text.is_empty());
    assert!(matches!(context.cache_url.scheme(), "http" | "https"));
    match fetch_http_narinfo_text(context.client, context.cache_url, requested_digest, context.auth).await {
        Ok(Some(text)) => Some(text),
        Ok(None) => {
            result.skipped_missing_nar_count = result.skipped_missing_nar_count.saturating_add(1);
            None
        }
        Err(detail) => {
            tracing::warn!(requested_path = %requested_path_text, "failed to fetch HTTP narinfo: {detail}");
            result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
            None
        }
    }
}

struct HttpNarinfoParseInput<'a> {
    text: &'a str,
    requested_path_text: &'a str,
    store_dir: &'a str,
    options: &'a PullOptions,
}

fn parse_http_narinfo<'a>(input: HttpNarinfoParseInput<'a>, result: &mut PullReport) -> Option<NarInfo<'a>> {
    assert!(!input.requested_path_text.is_empty());
    assert!(!input.store_dir.is_empty());
    let narinfo = match NarInfo::parse_with_store_dir(input.text, input.store_dir) {
        Ok(narinfo) => narinfo,
        Err(error) => {
            if matches!(error, nix_compat::narinfo::Error::InvalidStorePath(_)) {
                result.skipped_store_dir_mismatch_count = result.skipped_store_dir_mismatch_count.saturating_add(1);
            } else {
                result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
            }
            tracing::warn!(requested_path = %input.requested_path_text, "failed to parse HTTP narinfo: {error}");
            return None;
        }
    };
    if narinfo.store_path.to_string() != input.requested_path_text {
        tracing::warn!(requested_path = %input.requested_path_text, narinfo_store_path = %narinfo.store_path, "HTTP narinfo store path mismatch");
        result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
        return None;
    }
    if !verify_narinfo_signatures(&narinfo, input.store_dir, input.options) {
        result.skipped_untrusted_count = result.skipped_untrusted_count.saturating_add(1);
        return None;
    }
    Some(narinfo)
}

#[derive(Debug)]
pub(crate) struct IngestedNar {
    pub(crate) node: Node,
    pub(crate) nar_sha256: [u8; 32],
    pub(crate) nar_size_bytes: u64,
}

/// Why one HTTP NAR ingestion was refused.
// r[impl foreign_derivation_import.content_admission_diagnostics]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NarRefusal {
    /// Stable kebab-case refusal class.
    class: &'static str,
    /// Bounded operator-facing detail, never empty.
    detail: String,
}

impl NarRefusal {
    pub(crate) fn new(class: &'static str, detail: impl Into<String>) -> Self {
        assert!(!class.is_empty(), "NAR refusal class must not be empty");
        assert!(
            MAX_NAR_REFUSAL_DETAIL_BYTES > NAR_REFUSAL_TRUNCATION_MARKER.len(),
            "NAR refusal detail limit must leave room for the truncation marker"
        );
        let detail = bounded_nar_refusal_detail(&detail.into());
        assert!(!detail.is_empty(), "NAR refusal detail must not be empty");
        Self { class, detail }
    }

    pub(crate) fn render(&self) -> String {
        assert!(!self.class.is_empty());
        assert!(!self.detail.is_empty());
        format!("{}: {}", self.class, self.detail)
    }
}

/// Outcome of one HTTP NAR download and ingestion attempt.
#[derive(Debug)]
pub(crate) enum NarIngestion {
    Ingested(IngestedNar),
    Refused(NarRefusal),
}

/// Maximum compressed NAR bytes buffered in memory during pre-decompression `FileHash`/`FileSize`
/// verification before spilling cleanly to an unlinked temporary file.
const TRANSPORT_VERIFY_MEMORY_LIMIT_BYTES: usize = 8 * 1024 * 1024;
/// Chunk size used when streaming-verifying local cache NAR files before decompression.
const TRANSPORT_VERIFY_FILE_CHUNK_BYTES: usize = 64 * 1024;

enum VerifiedTransportPayload {
    Memory(Vec<u8>),
    TempFile(tokio::fs::File),
}

fn check_transport_integrity(
    expected_size: Option<u64>,
    expected_hash: Option<[u8; 32]>,
    actual_size: u64,
    actual_hash: [u8; 32],
) -> Result<(), TransportIntegrityError> {
    if let Some(expected) = expected_size
        && actual_size != expected
    {
        return Err(TransportIntegrityError::FileSizeMismatch {
            expected,
            actual: actual_size,
        });
    }
    if let Some(expected) = expected_hash
        && actual_hash != expected
    {
        return Err(TransportIntegrityError::FileHashMismatch {
            expected: nixbase32::encode(&expected),
            actual: nixbase32::encode(&actual_hash),
        });
    }
    Ok(())
}

/// Compute the strict maximum allowed compressed transport bytes as a function of the
/// signed `NarInfo::nar_size` (`nar_size + nar_size/8 + 64 KiB`, capped at
/// `MAX_SINGLE_PULL_BYTES`).
#[must_use]
pub(crate) fn max_compressed_transport_bytes_for_nar_size(nar_size: u64) -> u64 {
    nar_size
        .saturating_add(nar_size / 8)
        .saturating_add(MAX_COMPRESSED_TRANSPORT_OVERHEAD_BYTES)
        .min(MAX_SINGLE_PULL_BYTES)
}

/// Download and verify compressed HTTP response bytes against `.narinfo` `FileSize` and `FileHash`
/// BEFORE handing any bytes to a decompressor, strictly bounded by `max_compressed_bytes`.
async fn read_and_verify_http_transport(
    nar_response: reqwest::Response,
    expected_size: Option<u64>,
    expected_hash: Option<[u8; 32]>,
    max_compressed_bytes: u64,
    nar_url_label: &str,
) -> Result<VerifiedTransportPayload, NarRefusal> {
    if let Some(expected) = expected_size
        && expected > max_compressed_bytes
    {
        return Err(NarRefusal::new(
            "nar-ingestion-failed",
            format!("{nar_url_label}: declared FileSize {expected} exceeds compressed limit {max_compressed_bytes}"),
        ));
    }
    if let Some(content_len) = nar_response.content_length()
        && content_len > max_compressed_bytes
    {
        return Err(NarRefusal::new(
            "nar-ingestion-failed",
            format!(
                "{nar_url_label}: HTTP Content-Length {content_len} exceeds compressed limit {max_compressed_bytes}"
            ),
        ));
    }
    if let (Some(expected), Some(content_len)) = (expected_size, nar_response.content_length())
        && content_len != expected
    {
        let integrity_err = TransportIntegrityError::FileSizeMismatch {
            expected,
            actual: content_len,
        };
        return Err(NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: {integrity_err}")));
    }

    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let initial_cap = expected_size
        .and_then(|size| usize::try_from(size).ok())
        .map_or(0, |size| size.min(TRANSPORT_VERIFY_MEMORY_LIMIT_BYTES));
    let mut mem_buf: Vec<u8> = Vec::with_capacity(initial_cap);
    let mut spill_file: Option<tokio::fs::File> = None;

    let mut stream = nar_response.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|error| {
            NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: {}", error.without_url()))
        })?;
        let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        total_bytes = total_bytes.saturating_add(chunk_len);
        if let Some(expected) = expected_size
            && total_bytes > expected
        {
            let integrity_err = TransportIntegrityError::FileSizeMismatch {
                expected,
                actual: total_bytes,
            };
            return Err(NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: {integrity_err}")));
        }
        if total_bytes > max_compressed_bytes {
            return Err(NarRefusal::new(
                "nar-ingestion-failed",
                format!("{nar_url_label}: compressed payload exceeds maximum size {max_compressed_bytes}"),
            ));
        }

        hasher.update(&chunk);

        if let Some(file) = spill_file.as_mut() {
            file.write_all(&chunk).await.map_err(|error| {
                NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: staging transport bytes: {error}"))
            })?;
        } else if mem_buf.len().saturating_add(chunk.len()) <= TRANSPORT_VERIFY_MEMORY_LIMIT_BYTES {
            mem_buf.extend_from_slice(&chunk);
        } else {
            let std_file = tempfile::tempfile().map_err(|error| {
                NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: creating staging temp file: {error}"))
            })?;
            let mut file = tokio::fs::File::from_std(std_file);
            if !mem_buf.is_empty() {
                file.write_all(&mem_buf).await.map_err(|error| {
                    NarRefusal::new(
                        "nar-ingestion-failed",
                        format!("{nar_url_label}: flushing staged transport bytes: {error}"),
                    )
                })?;
                mem_buf.clear();
                mem_buf.shrink_to_fit();
            }
            file.write_all(&chunk).await.map_err(|error| {
                NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: staging transport bytes: {error}"))
            })?;
            spill_file = Some(file);
        }
    }

    let actual_hash: [u8; 32] = hasher.finalize().into();
    if let Err(integrity_err) = check_transport_integrity(expected_size, expected_hash, total_bytes, actual_hash) {
        return Err(NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: {integrity_err}")));
    }

    match spill_file {
        Some(mut file) => {
            file.flush().await.map_err(|error| {
                NarRefusal::new("nar-ingestion-failed", format!("{nar_url_label}: flushing staging temp file: {error}"))
            })?;
            file.seek(SeekFrom::Start(0)).await.map_err(|error| {
                NarRefusal::new(
                    "nar-ingestion-failed",
                    format!("{nar_url_label}: rewinding staging temp file: {error}"),
                )
            })?;
            Ok(VerifiedTransportPayload::TempFile(file))
        }
        None => Ok(VerifiedTransportPayload::Memory(mem_buf)),
    }
}

/// Verify a local cache NAR file's exact byte length (`FileSize`) and SHA-256 (`FileHash`)
/// BEFORE decompressing, then rewind to offset 0.
pub(crate) async fn verify_local_file_transport(
    file: &mut tokio::fs::File,
    expected_size: Option<u64>,
    expected_hash: Option<[u8; 32]>,
) -> Result<(), TransportIntegrityError> {
    if expected_size.is_none() && expected_hash.is_none() {
        return Ok(());
    }
    if let (Some(expected), Ok(meta)) = (expected_size, file.metadata().await)
        && meta.len() != expected
    {
        return Err(TransportIntegrityError::FileSizeMismatch {
            expected,
            actual: meta.len(),
        });
    }
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut buf = vec![0u8; TRANSPORT_VERIFY_FILE_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if let Some(expected) = expected_size
            && total_bytes > expected
        {
            return Err(TransportIntegrityError::FileSizeMismatch {
                expected,
                actual: total_bytes,
            });
        }
        hasher.update(&buf[..n]);
    }
    let actual_hash: [u8; 32] = hasher.finalize().into();
    check_transport_integrity(expected_size, expected_hash, total_bytes, actual_hash)?;
    let _ = file.seek(SeekFrom::Start(0)).await;
    Ok(())
}

fn unsupported_compression_detail(compression: Option<&str>) -> String {
    match compression {
        Some("br") => "unsupported compression \"br\" (brotli feature not enabled in offline build)".to_string(),
        other => format!("unsupported compression {other:?}"),
    }
}

/// Decompress and ingest an already transport-verified (or unpinned) NAR reader, verifying
/// uncompressed `NarSize` and `NarHash` against the signed `.narinfo`.
pub(crate) async fn ingest_decoded_nar_reader(
    handle: &StoreHandle,
    nar_reader: Box<dyn AsyncRead + Send + Unpin>,
    narinfo: &NarInfo<'_>,
    source_label: &str,
) -> Result<IngestedNar, NarRefusal> {
    let nar_read_limit = narinfo.nar_size.saturating_add(1);
    let mut bounded_nar_reader = nar_reader.take(nar_read_limit);
    let ingestion =
        ingest_nar_and_hash(handle.blob_service(), handle.directory_service(), &mut bounded_nar_reader, &narinfo.ca)
            .await;
    match ingestion {
        Ok((node, nar_sha256, nar_size_bytes)) => {
            // Drain any remaining decompressed byte so truncated multi-frame streams or
            // trailing decompressed data beyond NarSize are caught deterministically.
            let mut trailing = [0u8; 1];
            match bounded_nar_reader.read(&mut trailing).await {
                Ok(0) => {}
                Ok(_) => {
                    return Err(NarRefusal::new(
                        "nar-ingestion-failed",
                        format!("{source_label}: decompressed stream exceeds declared NarSize {}", narinfo.nar_size),
                    ));
                }
                Err(error) => {
                    return Err(NarRefusal::new("nar-ingestion-failed", format!("{source_label}: {error}")));
                }
            }
            Ok(IngestedNar {
                node,
                nar_sha256,
                nar_size_bytes,
            })
        }
        Err(error) => Err(NarRefusal::new("nar-ingestion-failed", format!("{source_label}: {error}"))),
    }
}

/// Verify compressed transport bytes (`FileSize`/`FileHash` when present), decompress, and ingest
/// a successful HTTP `reqwest::Response` into castore.
pub(crate) async fn ingest_verified_http_response(
    handle: &StoreHandle,
    nar_response: reqwest::Response,
    narinfo: &NarInfo<'_>,
    requested_path_text: &str,
    result: &mut PullReport,
) -> Result<NarIngestion, Error> {
    if narinfo.compression.is_some()
        && decoded_nar_reader(tokio::io::BufReader::new(std::io::Cursor::new(Vec::<u8>::new())), narinfo.compression)
            .is_none()
    {
        tracing::warn!(requested_path = %requested_path_text, "unsupported HTTP NAR compression: {:?}", narinfo.compression);
        result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
        return Ok(NarIngestion::Refused(NarRefusal::new(
            "nar-compression-unsupported",
            unsupported_compression_detail(narinfo.compression),
        )));
    }

    let max_compressed = max_compressed_transport_bytes_for_nar_size(narinfo.nar_size);
    if let Some(expected_file_size) = narinfo.file_size
        && expected_file_size > max_compressed
    {
        let refusal = NarRefusal::new(
            "nar-ingestion-failed",
            format!(
                "{}: declared FileSize {expected_file_size} exceeds compressed limit {max_compressed} for NarSize {}",
                narinfo.url, narinfo.nar_size
            ),
        );
        tracing::warn!(requested_path = %requested_path_text, "HTTP NAR FileSize rejected before download: {}", refusal.render());
        result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
        return Ok(NarIngestion::Refused(refusal));
    }

    let nar_reader: Box<dyn AsyncRead + Send + Unpin> = if narinfo.file_hash.is_some() || narinfo.file_size.is_some() {
        let verified = match read_and_verify_http_transport(
            nar_response,
            narinfo.file_size,
            narinfo.file_hash,
            max_compressed,
            narinfo.url,
        )
        .await
        {
            Ok(payload) => payload,
            Err(refusal) => {
                tracing::warn!(requested_path = %requested_path_text, "HTTP NAR transport verification failed: {}", refusal.render());
                result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
                return Ok(NarIngestion::Refused(refusal));
            }
        };
        match verified {
            VerifiedTransportPayload::Memory(bytes) => {
                let reader = tokio::io::BufReader::new(std::io::Cursor::new(bytes));
                decoded_nar_reader(reader, narinfo.compression).expect("compression pre-checked above")
            }
            VerifiedTransportPayload::TempFile(file) => {
                let reader = tokio::io::BufReader::new(file);
                decoded_nar_reader(reader, narinfo.compression).expect("compression pre-checked above")
            }
        }
    } else {
        if let Some(content_len) = nar_response.content_length()
            && content_len > max_compressed
        {
            let refusal = NarRefusal::new(
                "nar-ingestion-failed",
                format!(
                    "{}: HTTP Content-Length {content_len} exceeds compressed limit {max_compressed} for NarSize {}",
                    narinfo.url, narinfo.nar_size
                ),
            );
            tracing::warn!(requested_path = %requested_path_text, "HTTP NAR Content-Length rejected: {}", refusal.render());
            result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
            return Ok(NarIngestion::Refused(refusal));
        }
        // A cache URL can carry userinfo or query tokens; the stream error must not echo it.
        // Always wrap in a strict compressed-byte limiter derived from signed NarSize so
        // zstd skippable-frame bombs cannot stream unbounded bytes when FileSize is omitted.
        let mut compressed_seen: u64 = 0;
        let response_stream = nar_response.bytes_stream().map(move |chunk_res| match chunk_res {
            Ok(chunk) => {
                let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                compressed_seen = compressed_seen.saturating_add(chunk_len);
                if compressed_seen > max_compressed {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("compressed HTTP transport stream exceeded limit of {max_compressed} bytes"),
                    ))
                } else {
                    Ok(chunk)
                }
            }
            Err(error) => Err(std::io::Error::other(error.without_url().to_string())),
        });
        let response_reader = tokio::io::BufReader::new(StreamReader::new(response_stream));
        decoded_nar_reader(response_reader, narinfo.compression).expect("compression pre-checked above")
    };

    match ingest_decoded_nar_reader(handle, nar_reader, narinfo, narinfo.url).await {
        Ok(ingested) => Ok(NarIngestion::Ingested(ingested)),
        Err(refusal) => {
            tracing::warn!(requested_path = %requested_path_text, "HTTP NAR ingestion failed: {}", refusal.render());
            result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
            Ok(NarIngestion::Refused(refusal))
        }
    }
}

fn bounded_nar_refusal_detail(detail: &str) -> String {
    assert!(!detail.is_empty(), "NAR refusal detail must not be empty");
    if detail.len() <= MAX_NAR_REFUSAL_DETAIL_BYTES {
        return detail.to_string();
    }
    let keep = MAX_NAR_REFUSAL_DETAIL_BYTES.saturating_sub(NAR_REFUSAL_TRUNCATION_MARKER.len());
    let mut end = keep;
    while end > 0 && !detail.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mut bounded = detail[..end].to_string();
    bounded.push_str(NAR_REFUSAL_TRUNCATION_MARKER);
    assert!(bounded.len() <= MAX_NAR_REFUSAL_DETAIL_BYTES);
    assert!(bounded.len() >= NAR_REFUSAL_TRUNCATION_MARKER.len());
    bounded
}

async fn ingest_http_nar(
    context: &HttpPullContext<'_>,
    narinfo: &NarInfo<'_>,
    requested_path_text: &str,
    result: &mut PullReport,
) -> Result<NarIngestion, Error> {
    assert!(!requested_path_text.is_empty());
    assert!(matches!(context.cache_url.scheme(), "http" | "https"));
    let nar_url = match resolve_relative_nar_url(context.cache_url, narinfo.url) {
        Ok(url) => url,
        Err(detail) => {
            tracing::warn!(requested_path = %requested_path_text, "rejecting HTTP narinfo URL: {detail}");
            result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
            return Ok(NarIngestion::Refused(NarRefusal::new("nar-url-rejected", detail)));
        }
    };
    let request = context.auth.apply_to_http_request(context.client.get(nar_url.clone()), &nar_url);
    let nar_response = match request.send().await {
        Ok(response) if response.status().is_success() => response,
        Ok(response) if response.status().is_redirection() => {
            tracing::warn!(requested_path = %requested_path_text, nar_url = %nar_url, "HTTP NAR redirect rejected with status {}", response.status());
            result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
            let detail = format!("{} returned redirect status {}", narinfo.url, response.status());
            return Ok(NarIngestion::Refused(NarRefusal::new("nar-redirect-rejected", detail)));
        }
        Ok(response) => {
            tracing::warn!(requested_path = %requested_path_text, nar_url = %nar_url, "HTTP NAR download failed with status {}", response.status());
            result.skipped_missing_nar_count = result.skipped_missing_nar_count.saturating_add(1);
            let detail = format!("{} returned status {}", narinfo.url, response.status());
            return Ok(NarIngestion::Refused(NarRefusal::new("nar-http-status", detail)));
        }
        Err(error) => {
            tracing::warn!(requested_path = %requested_path_text, nar_url = %nar_url, "HTTP NAR request failed: {error}");
            result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
            let detail = format!("request for {} failed: {}", narinfo.url, error.without_url());
            return Ok(NarIngestion::Refused(NarRefusal::new("nar-request-failed", detail)));
        }
    };
    ingest_verified_http_response(context.handle, nar_response, narinfo, requested_path_text, result).await
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PullTransport {
    Directory,
    Http,
    CatalogDelta,
}

impl PullTransport {
    fn export_error(self, failure: PullExportFailure<'_>) -> Error {
        match self {
            Self::Directory => {
                Error::Export(format!("exporting imported path {}: {}", failure.abs_path, failure.error))
            }
            Self::Http => {
                Error::Export(format!("exporting imported HTTP path {}: {}", failure.abs_path, failure.error))
            }
            Self::CatalogDelta => {
                Error::Export(format!("exporting imported catalog delta path {}: {}", failure.abs_path, failure.error))
            }
        }
    }
}

struct PullExportFailure<'a> {
    abs_path: &'a str,
    error: &'a str,
}

struct PulledPathAdmission {
    path_info: PathInfo,
    transport: PullTransport,
}

pub(crate) async fn materialized_nar_matches(path: &Path, path_info: &PathInfo) -> Result<bool, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::Export(format!("inspecting imported path {}: {error}", path.display()))),
    }
    let request = FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_PULL_NAR_OBSERVATION_BYTES);
    let observed = crunch_nar::observe_path_blocking(path.to_path_buf(), request)
        .await
        .map_err(|error| Error::Export(format!("observing imported path {}: {error}", path.display())))?;
    Ok(observed.nar_size == path_info.nar_size && observed.digest.digest_as_bytes() == path_info.nar_sha256)
}

#[cfg(unix)]
fn make_directory_movable(path: &Path) -> std::io::Result<Option<std::fs::Permissions>> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o200 != 0 {
        return Ok(None);
    }
    let original = metadata.permissions();
    let mut writable = original.clone();
    writable.set_mode(writable.mode() | 0o200);
    std::fs::set_permissions(path, writable)?;
    Ok(Some(original))
}

/// The publication state of one admitted path export.
struct PullExportPublication<'a> {
    abs_path: &'a str,
    destination: &'a Path,
    parent: &'a Path,
    store_path_text: &'a str,
    transport: PullTransport,
}

/// An incomplete previous export moved aside before the complete tree is published.
struct QuarantinedExport {
    preserved_dir: PathBuf,
    preserved: PathBuf,
    #[cfg(unix)]
    original_permissions: Option<std::fs::Permissions>,
}

impl PullExportPublication<'_> {
    fn failure(&self, error: String) -> Error {
        self.transport.export_error(PullExportFailure {
            abs_path: self.abs_path,
            error: &error,
        })
    }

    /// Materialize the admitted NAR into a staging directory beside the root.
    fn create_staging(&self) -> Result<tempfile::TempDir, Error> {
        debug_assert!(self.parent.is_absolute());
        debug_assert_eq!(self.destination.parent(), Some(self.parent));
        std::fs::create_dir_all(self.parent)
            .map_err(|error| self.failure(format!("creating export directory: {error}")))?;
        tempfile::Builder::new()
            .prefix(".mantle-pull-stage-")
            .tempdir_in(self.parent)
            .map_err(|error| self.failure(format!("creating materialization staging directory: {error}")))
    }

    /// Write the signed NAR into the staging directory.
    async fn export_staged_tree(
        &self,
        handle: &StoreHandle,
        path_info: &PathInfo,
        staged_path: &Path,
    ) -> Result<(), Error> {
        let staged_text = staged_path.to_str().ok_or_else(|| self.failure("non-UTF8 staged path".to_string()))?;
        export_castore_to_disk(&path_info.node, staged_text, &handle.blob_service(), &handle.directory_service())
            .await
            .map_err(|error| self.failure(error))
    }

    /// Keep an interrupted or corrupt old export as evidence.
    ///
    /// Only the complete staged tree becomes the final root; a failed rename
    /// restores the old one.
    fn quarantine_existing_export(&self) -> Result<Option<QuarantinedExport>, Error> {
        if std::fs::symlink_metadata(self.destination).is_err() {
            return Ok(None);
        }
        // Some Unix filesystems deny renaming normalized 0555 directories even
        // when their parent is owned. Only the root mode changes temporarily;
        // directory modes are not encoded in the authenticated NAR.
        #[cfg(unix)]
        let original_permissions = make_directory_movable(self.destination)
            .map_err(|error| self.failure(format!("making corrupt directory movable: {error}")))?;
        let quarantine = tempfile::Builder::new()
            .prefix(".mantle-pull-corrupt-")
            .tempdir_in(self.parent)
            .map_err(|error| self.failure(format!("creating corrupt-export quarantine: {error}")))?;
        let preserved = quarantine.path().join(self.store_path_text);
        assert!(preserved.starts_with(self.parent), "quarantined export must stay beside the published root");
        assert_eq!(
            preserved.file_name(),
            Some(std::ffi::OsStr::new(self.store_path_text)),
            "quarantined export must be named after the store path"
        );
        if let Err(error) = std::fs::rename(self.destination, &preserved) {
            #[cfg(unix)]
            if let Some(original) = original_permissions {
                std::fs::set_permissions(self.destination, original).map_err(|restore| {
                    self.failure(format!("preserving corrupt export: {error}; restoring permissions: {restore}"))
                })?;
            }
            return Err(self.failure(format!("preserving corrupt export: {error}")));
        }
        // No failed publication or interrupted follow-up may erase the old
        // physical tree: keep the quarantine immediately after moving it.
        let preserved_dir = quarantine.keep();
        #[cfg(unix)]
        if let Some(original) = &original_permissions {
            std::fs::set_permissions(&preserved, original.clone()).map_err(|error| {
                self.failure(format!("restoring corrupt export mode at {}: {error}", preserved_dir.display()))
            })?;
        }
        Ok(Some(QuarantinedExport {
            preserved_dir,
            preserved,
            #[cfg(unix)]
            original_permissions,
        }))
    }

    /// Publish the staged export, restoring the quarantined export on failure.
    fn publish_staged_tree(&self, staged_path: &Path, quarantine: Option<&QuarantinedExport>) -> Result<(), Error> {
        if let Err(error) = std::fs::rename(staged_path, self.destination) {
            if let Some(quarantined) = quarantine {
                self.restore_quarantined_export(quarantined, &error)?;
            }
            return Err(self.failure(format!("publishing complete export: {error}")));
        }
        Ok(())
    }

    /// Restore the quarantined export after a failed publication.
    fn restore_quarantined_export(
        &self,
        quarantined: &QuarantinedExport,
        publish_error: &std::io::Error,
    ) -> Result<(), Error> {
        assert!(
            quarantined.preserved.starts_with(self.parent),
            "quarantined export must stay beside the published root"
        );
        assert_eq!(
            quarantined.preserved.file_name(),
            Some(std::ffi::OsStr::new(self.store_path_text)),
            "quarantined export must be named after the store path"
        );
        #[cfg(unix)]
        if quarantined.original_permissions.is_some() {
            make_directory_movable(&quarantined.preserved).map_err(|restore| {
                self.failure(format!("publishing complete export: {publish_error}; making original movable: {restore}"))
            })?;
        }
        std::fs::rename(&quarantined.preserved, self.destination).map_err(|restore| {
            self.failure(format!("publishing complete export: {publish_error}; restoring original: {restore}"))
        })?;
        #[cfg(unix)]
        if let Some(original) = &quarantined.original_permissions {
            std::fs::set_permissions(self.destination, original.clone()).map_err(|restore| {
                self.failure(format!("publishing complete export: {publish_error}; restoring original mode: {restore}"))
            })?;
        }
        Ok(())
    }
}

pub(crate) async fn export_admitted_path(
    handle: &StoreHandle,
    path_info: &PathInfo,
    transport: PullTransport,
) -> Result<(), Error> {
    let abs_path = path_info.store_path.to_absolute_path_with_prefix(handle.output_dir_str());
    let destination = Path::new(&abs_path);
    if materialized_nar_matches(destination, path_info).await? {
        return Ok(());
    }
    let parent = destination.parent().expect("store output has a parent");
    let store_path_text = path_info.store_path.to_string();
    assert!(!store_path_text.is_empty(), "store path must name the exported root");
    let publication = PullExportPublication {
        abs_path: &abs_path,
        destination,
        parent,
        store_path_text: &store_path_text,
        transport,
    };
    let staging = publication.create_staging()?;
    let staged_path = staging.path().join(&store_path_text);
    assert_eq!(
        staged_path.file_name(),
        Some(std::ffi::OsStr::new(&store_path_text)),
        "staged export must be named after the store path"
    );
    publication.export_staged_tree(handle, path_info, &staged_path).await?;
    if !materialized_nar_matches(&staged_path, path_info).await? {
        return Err(publication.failure("staged export differs from signed NAR".to_string()));
    }
    // Some Unix filesystems deny renaming normalized 0555 directories even
    // when their parent is owned. Only the root mode changes temporarily;
    // directory modes are not encoded in the authenticated NAR.
    #[cfg(unix)]
    let staged_directory_permissions = make_directory_movable(&staged_path)
        .map_err(|error| publication.failure(format!("making staged directory movable: {error}")))?;
    let quarantine = publication.quarantine_existing_export()?;
    publication.publish_staged_tree(&staged_path, quarantine.as_ref())?;
    #[cfg(unix)]
    if let Some(original) = staged_directory_permissions {
        std::fs::set_permissions(destination, original)
            .map_err(|error| publication.failure(format!("restoring published directory permissions: {error}")))?;
    }
    if let Some(quarantined) = quarantine {
        tracing::warn!(path = %abs_path, preserved = %quarantined.preserved_dir.display(), "replaced incomplete imported NAR root");
    }
    Ok(())
}

async fn persist_pulled_admission(
    handle: &StoreHandle,
    admission: PulledPathAdmission,
    result: &mut PullReport,
) -> Result<(), Error> {
    assert!(!admission.path_info.store_path.name().is_empty());
    assert_eq!(admission.path_info.store_path.digest().len(), 20);
    handle
        .pathinfo_service()
        .put(admission.path_info.clone())
        .await
        .map_err(|error| Error::PathInfoService(format!("persisting imported PathInfo: {error}")))?;
    // PathInfo can outlive a failed disk export. The next pull checks the
    // physical NAR instead of treating that metadata as proof of completion.
    export_admitted_path(handle, &admission.path_info, admission.transport).await?;
    result.imported_count = result.imported_count.saturating_add(1);
    result.total_nar_bytes = result.total_nar_bytes.saturating_add(admission.path_info.nar_size);
    result.paths.push(PulledPath {
        store_path: admission.path_info.store_path.to_string(),
        nar_hash_hex: data_encoding::HEXLOWER.encode(&admission.path_info.nar_sha256),
        nar_size: admission.path_info.nar_size,
    });
    Ok(())
}

async fn scan_narinfo_files(source: &Path) -> Result<Vec<std::path::PathBuf>, Error> {
    let mut entries = tokio::fs::read_dir(source)
        .await
        .map_err(|e| Error::Store(format!("reading pull source {}: {e}", source.display())))?;

    let mut narinfo_files = Vec::with_capacity(256);
    for _ in 0..MAX_PULL_DIR_SCAN_ENTRIES {
        let Some(entry) = entries.next_entry().await.map_err(|e| Error::Store(format!("scanning pull source: {e}")))?
        else {
            break;
        };

        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "narinfo") {
            narinfo_files.push(path);
        }
    }
    Ok(narinfo_files)
}

struct DirectoryPullContext<'a> {
    handle: &'a StoreHandle,
    source: &'a Path,
    paths_filter: Option<&'a [String]>,
    options: &'a PullOptions,
}

async fn pull_single_narinfo(
    context: &DirectoryPullContext<'_>,
    narinfo_path: &Path,
    result: &mut PullReport,
) -> Result<(), Error> {
    assert!(!narinfo_path.as_os_str().is_empty());
    assert!(!context.handle.store_dir().is_empty());
    let narinfo_text = match tokio::fs::read_to_string(narinfo_path).await {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(path = %narinfo_path.display(), "failed to read narinfo: {error}");
            result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
            return Ok(());
        }
    };
    let Some(narinfo) = parse_directory_narinfo(
        DirectoryNarinfoParseInput {
            text: &narinfo_text,
            path: narinfo_path,
            store_dir: context.handle.store_dir(),
        },
        result,
    ) else {
        return Ok(());
    };
    let Some(nar_file_path) = admitted_directory_nar_path(context, &narinfo, result).await? else {
        return Ok(());
    };
    let Some(ingested) = ingest_directory_nar(context, &narinfo, &nar_file_path, result).await? else {
        return Ok(());
    };
    if ingested.nar_sha256 != narinfo.nar_hash || ingested.nar_size_bytes != narinfo.nar_size {
        result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
        return Ok(());
    }
    let path_info = path_info_from_narinfo(
        narinfo.store_path.to_owned(),
        ingested.node,
        ingested.nar_sha256,
        ingested.nar_size_bytes,
        &narinfo,
    );
    persist_pulled_admission(
        context.handle,
        PulledPathAdmission {
            path_info,
            transport: PullTransport::Directory,
        },
        result,
    )
    .await
}

struct DirectoryNarinfoParseInput<'a> {
    text: &'a str,
    path: &'a Path,
    store_dir: &'a str,
}

fn parse_directory_narinfo<'a>(input: DirectoryNarinfoParseInput<'a>, result: &mut PullReport) -> Option<NarInfo<'a>> {
    assert!(!input.path.as_os_str().is_empty());
    assert!(!input.store_dir.is_empty());
    match NarInfo::parse_with_store_dir(input.text, input.store_dir) {
        Ok(narinfo) => Some(narinfo),
        Err(error) => {
            if input.store_dir != nix_compat::store_path::STORE_DIR && NarInfo::parse(input.text).is_ok() {
                result.skipped_store_dir_mismatch_count = result.skipped_store_dir_mismatch_count.saturating_add(1);
                return None;
            }
            tracing::warn!(path = %input.path.display(), "failed to parse narinfo: {error}");
            if matches!(error, nix_compat::narinfo::Error::InvalidStorePath(_)) {
                result.skipped_store_dir_mismatch_count = result.skipped_store_dir_mismatch_count.saturating_add(1);
            } else {
                result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
            }
            None
        }
    }
}

async fn admitted_directory_nar_path(
    context: &DirectoryPullContext<'_>,
    narinfo: &NarInfo<'_>,
    result: &mut PullReport,
) -> Result<Option<PathBuf>, Error> {
    let store_path_text = narinfo.store_path.to_string();
    assert!(!store_path_text.is_empty());
    assert!(!context.source.as_os_str().is_empty());
    if let Some(filter) = context.paths_filter
        && !filter.iter().any(|selector| store_path_text.contains(selector.as_str()))
    {
        return Ok(None);
    }
    if !verify_narinfo_signatures(narinfo, context.handle.store_dir(), context.options) {
        result.skipped_untrusted_count = result.skipped_untrusted_count.saturating_add(1);
        return Ok(None);
    }
    if let Some(existing) = context
        .handle
        .pathinfo_service()
        .get(*narinfo.store_path.digest())
        .await
        .map_err(|error| Error::PathInfoService(format!("checking existing PathInfo: {error}")))?
    {
        let references_match = existing.references.len() == narinfo.references.len()
            && existing
                .references
                .iter()
                .zip(&narinfo.references)
                .all(|(old, signed)| old.digest() == signed.digest() && old.name() == signed.name());
        if existing.store_path.digest() != narinfo.store_path.digest()
            || existing.store_path.name() != narinfo.store_path.name()
            || existing.nar_sha256 != narinfo.nar_hash
            || existing.nar_size != narinfo.nar_size
            || !references_match
        {
            return Err(Error::Store(format!(
                "existing PathInfo conflicts with signed NAR for {}",
                narinfo.store_path
            )));
        }
        let output = Path::new(context.handle.output_dir_str()).join(&store_path_text);
        if materialized_nar_matches(&output, &existing).await? {
            result.skipped_already_present_count = result.skipped_already_present_count.saturating_add(1);
            return Ok(None);
        }
    }
    let nar_file_path = context.source.join(narinfo.url);
    if !nar_file_path.exists() {
        result.skipped_missing_nar_count = result.skipped_missing_nar_count.saturating_add(1);
        return Ok(None);
    }
    Ok(Some(nar_file_path))
}

async fn ingest_directory_nar(
    context: &DirectoryPullContext<'_>,
    narinfo: &NarInfo<'_>,
    nar_file_path: &Path,
    result: &mut PullReport,
) -> Result<Option<IngestedNar>, Error> {
    assert!(!nar_file_path.as_os_str().is_empty());
    assert!(!narinfo.store_path.name().is_empty());
    let mut nar_file = tokio::fs::File::open(nar_file_path)
        .await
        .map_err(|error| Error::Store(format!("opening NAR {}: {error}", nar_file_path.display())))?;
    if let Err(integrity_err) = verify_local_file_transport(&mut nar_file, narinfo.file_size, narinfo.file_hash).await {
        tracing::warn!(path = %nar_file_path.display(), "directory NAR transport verification failed: {integrity_err}");
        result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
        return Ok(None);
    }
    let nar_reader = tokio::io::BufReader::new(nar_file);
    let Some(nar_reader) = decoded_nar_reader(nar_reader, narinfo.compression) else {
        tracing::warn!(
            path = %nar_file_path.display(),
            "{}",
            unsupported_compression_detail(narinfo.compression)
        );
        result.skipped_parse_error_count = result.skipped_parse_error_count.saturating_add(1);
        return Ok(None);
    };
    match ingest_decoded_nar_reader(context.handle, nar_reader, narinfo, narinfo.url).await {
        Ok(ingested) => Ok(Some(ingested)),
        Err(refusal) => {
            tracing::warn!(path = %nar_file_path.display(), "NAR ingestion failed (corrupt data?): {}", refusal.render());
            result.skipped_hash_mismatch_count = result.skipped_hash_mismatch_count.saturating_add(1);
            Ok(None)
        }
    }
}

/// Chunk size for streaming BLAKE3 verification and reference scanning of catalog NAR files.
const CATALOG_NAR_STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Expected lowercase hex string length for a 32-byte BLAKE3 digest.
const CATALOG_BLAKE3_HEX_LEN: usize = 64;
/// Raw byte length of a BLAKE3 digest.
const CATALOG_BLAKE3_DIGEST_BYTES: usize = 32;

/// Verified local catalog NAR file scheduled for batch ingestion into a Mantle store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogNarImportItem {
    /// Canonical absolute logical store path (e.g. `/nix/store/<32-nixbase32>-<name>`).
    pub store_path: String,
    /// Path to the verified raw NAR file on disk.
    pub nar_file: PathBuf,
    /// Expected 64-character lowercase hex BLAKE3 digest of the raw NAR file.
    pub expected_blake3_hex: String,
    /// Optional expected SRI NAR SHA-256 digest (e.g. `sha256-<base64>`).
    pub expected_nar_hash_sri: Option<String>,
    /// Optional extra candidate store paths (e.g. from the same catalog) used for reference
    /// scanning.
    pub candidate_store_paths: Vec<String>,
}

/// Deterministic summary emitted by [`import_verified_catalog_nars`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogNarImportReport {
    pub imported_count: u64,
    pub skipped_already_present_count: u64,
    pub total_nar_bytes: u64,
    pub imported_store_paths: Vec<String>,
}

struct ValidatedCatalogNarImportItem {
    abs_store_path: String,
    store_path: StorePath<String>,
    nar_file: PathBuf,
    expected_blake3: [u8; CATALOG_BLAKE3_DIGEST_BYTES],
    expected_sha256: Option<[u8; 32]>,
    extra_candidates: Vec<StorePath<String>>,
}

/// Fail-closed batch ingestion and materialization of pre-synced catalog NAR files into a single
/// opened [`StoreHandle`].
///
/// Validates all store paths, digests, and NAR payloads (BLAKE3 + NAR parse + optional SRI
/// SHA-256) before persisting any `PathInfo` record or materializing any output tree on disk.
pub async fn import_verified_catalog_nars(
    handle: &StoreHandle,
    items: &[CatalogNarImportItem],
) -> Result<CatalogNarImportReport, Error> {
    if items.len() > MAX_PULL_PATHS {
        return Err(Error::Store(format!(
            "catalog NAR import batch exceeds limit ({} > {MAX_PULL_PATHS})",
            items.len()
        )));
    }
    handle.revalidate_overlay_bases()?;
    if items.is_empty() {
        return Ok(CatalogNarImportReport {
            imported_count: 0,
            skipped_already_present_count: 0,
            total_nar_bytes: 0,
            imported_store_paths: Vec::new(),
        });
    }

    let store_dir = handle.store_dir();
    let validated_items = validate_catalog_nar_import_items(items, store_dir)?;
    let mut skipped_already_present_count: u64 = 0;
    let mut to_import: Vec<&ValidatedCatalogNarImportItem> = Vec::with_capacity(validated_items.len());

    for item in &validated_items {
        if let Some(existing) = handle.pathinfo_service().get(*item.store_path.digest()).await.map_err(|error| {
            Error::PathInfoService(format!("checking existing PathInfo for {}: {error}", item.abs_store_path))
        })? {
            if existing.store_path != item.store_path {
                return Err(Error::Store(format!(
                    "existing PathInfo identity conflict for {}: found {}",
                    item.abs_store_path, existing.store_path
                )));
            }
            if let Some(expected_sha256) = item.expected_sha256
                && existing.nar_sha256 != expected_sha256
            {
                return Err(Error::Store(format!(
                    "existing PathInfo NAR SHA-256 conflicts with catalog nar_hash for {}",
                    item.abs_store_path
                )));
            }
            let materialized_path = Path::new(handle.output_dir_str()).join(item.store_path.to_string());
            if handle.castore_has_complete_content(&existing.node).await?
                && materialized_nar_matches(&materialized_path, &existing).await?
            {
                skipped_already_present_count = skipped_already_present_count.saturating_add(1);
                continue;
            }
        }
        to_import.push(item);
    }

    if to_import.is_empty() {
        handle.revalidate_overlay_bases()?;
        return Ok(CatalogNarImportReport {
            imported_count: 0,
            skipped_already_present_count,
            total_nar_bytes: 0,
            imported_store_paths: Vec::new(),
        });
    }

    let (candidate_map, reference_pattern) = collect_catalog_reference_candidates(handle, &validated_items).await?;

    // Verify BLAKE3, scan references, ingest NAR into castore, and verify SRI SHA-256 for EVERY
    // item before persisting any PathInfo or materializing any tree on disk.
    let mut prepared_admissions: Vec<PathInfo> = Vec::with_capacity(to_import.len());
    for item in &to_import {
        handle.revalidate_overlay_bases()?;
        let path_info = ingest_verified_catalog_nar(handle, item, &reference_pattern, &candidate_map).await?;
        prepared_admissions.push(path_info);
    }

    let mut imported_count: u64 = 0;
    let mut total_nar_bytes: u64 = 0;
    let mut imported_store_paths: Vec<String> = Vec::with_capacity(prepared_admissions.len());

    for path_info in prepared_admissions {
        handle.revalidate_overlay_bases()?;
        handle.pathinfo_service().put(path_info.clone()).await.map_err(|error| {
            Error::PathInfoService(format!(
                "persisting catalog PathInfo for {}: {error}",
                path_info.store_path.to_absolute_path_with_prefix(store_dir)
            ))
        })?;
        export_admitted_path(handle, &path_info, PullTransport::CatalogDelta).await?;
        handle.revalidate_overlay_bases()?;

        imported_count = imported_count.saturating_add(1);
        total_nar_bytes = total_nar_bytes.saturating_add(path_info.nar_size);
        imported_store_paths.push(path_info.store_path.to_absolute_path_with_prefix(store_dir));
    }

    imported_store_paths.sort();
    debug_assert_eq!(imported_store_paths.len(), usize::try_from(imported_count).unwrap_or(usize::MAX));
    Ok(CatalogNarImportReport {
        imported_count,
        skipped_already_present_count,
        total_nar_bytes,
        imported_store_paths,
    })
}

fn parse_expected_blake3_hex(hex_str: &str) -> Result<[u8; CATALOG_BLAKE3_DIGEST_BYTES], Error> {
    let trimmed = hex_str.trim();
    if trimmed.len() != CATALOG_BLAKE3_HEX_LEN {
        return Err(Error::Store(format!(
            "catalog NAR expected BLAKE3 hex length mismatch: expected {CATALOG_BLAKE3_HEX_LEN} lowercase hex chars, got {}",
            trimmed.len()
        )));
    }
    let decoded = data_encoding::HEXLOWER
        .decode(trimmed.as_bytes())
        .map_err(|error| Error::Store(format!("invalid lowercase hex catalog BLAKE3 digest '{trimmed}': {error}")))?;
    if decoded.len() != CATALOG_BLAKE3_DIGEST_BYTES {
        return Err(Error::Store(format!(
            "decoded catalog BLAKE3 digest length mismatch: expected {CATALOG_BLAKE3_DIGEST_BYTES} bytes, got {}",
            decoded.len()
        )));
    }
    let mut digest = [0u8; CATALOG_BLAKE3_DIGEST_BYTES];
    digest.copy_from_slice(&decoded);
    Ok(digest)
}

fn parse_expected_nar_sha256_sri(sri: &str) -> Result<[u8; 32], Error> {
    let trimmed = sri.trim();
    if trimmed.is_empty() {
        return Err(Error::Store("catalog NAR expected SRI hash must not be empty".to_string()));
    }
    let parsed = NixHash::from_sri(trimmed)
        .map_err(|error| Error::Store(format!("malformed catalog NAR SRI hash '{trimmed}': {error}")))?;
    match parsed {
        NixHash::Sha256(digest) => Ok(digest),
        other => Err(Error::Store(format!(
            "unsupported catalog NAR SRI hash algorithm '{}' in '{trimmed}'; expected sha256",
            other.algo()
        ))),
    }
}

fn validate_catalog_nar_import_items(
    items: &[CatalogNarImportItem],
    store_dir: &str,
) -> Result<Vec<ValidatedCatalogNarImportItem>, Error> {
    assert!(!store_dir.is_empty(), "store_dir must not be empty");
    type SeenCatalogNarEntry = ([u8; CATALOG_BLAKE3_DIGEST_BYTES], Option<[u8; 32]>, String);
    let mut validated = Vec::with_capacity(items.len());
    let mut seen: BTreeMap<[u8; 20], SeenCatalogNarEntry> = BTreeMap::new();

    for item in items {
        if item.nar_file.as_os_str().is_empty() {
            return Err(Error::Store(format!(
                "catalog NAR import item for '{}' has empty nar_file path",
                item.store_path
            )));
        }
        let store_path = StorePath::<String>::from_absolute_path_with_prefix(item.store_path.as_bytes(), store_dir)
            .map_err(|error| {
                Error::Store(format!(
                    "catalog NAR import store_path '{}' is invalid for store_dir '{store_dir}': {error}",
                    item.store_path
                ))
            })?;
        let canonical = store_path.to_absolute_path_with_prefix(store_dir);
        if canonical != item.store_path {
            return Err(Error::Store(format!(
                "catalog NAR import store_path '{}' is not canonical (expected '{canonical}')",
                item.store_path
            )));
        }
        let expected_blake3 = parse_expected_blake3_hex(&item.expected_blake3_hex)?;
        let expected_sha256 = match item.expected_nar_hash_sri.as_deref() {
            Some(sri) => Some(parse_expected_nar_sha256_sri(sri)?),
            None => None,
        };

        let digest_key = *store_path.digest();
        if let Some((prev_blake3, prev_sha256, prev_path)) = seen.get(&digest_key) {
            if *prev_path != canonical || *prev_blake3 != expected_blake3 || *prev_sha256 != expected_sha256 {
                return Err(Error::Store(format!("conflicting duplicate catalog NAR import item for '{canonical}'")));
            }
            continue;
        }
        seen.insert(digest_key, (expected_blake3, expected_sha256, canonical.clone()));

        let mut extra_candidates = Vec::new();
        for raw_candidate in &item.candidate_store_paths {
            if let Ok(candidate_path) =
                StorePath::<String>::from_absolute_path_with_prefix(raw_candidate.as_bytes(), store_dir)
                && candidate_path.to_absolute_path_with_prefix(store_dir) == *raw_candidate
            {
                extra_candidates.push(candidate_path);
            }
        }

        validated.push(ValidatedCatalogNarImportItem {
            abs_store_path: canonical,
            store_path,
            nar_file: item.nar_file.clone(),
            expected_blake3,
            expected_sha256,
            extra_candidates,
        });
    }

    Ok(validated)
}

fn store_path_reference_prefix(store_dir: &str, store_path: &StorePath<String>) -> String {
    format!("{store_dir}/{}", nixbase32::encode(store_path.digest()))
}

async fn collect_catalog_reference_candidates(
    handle: &StoreHandle,
    validated_items: &[ValidatedCatalogNarImportItem],
) -> Result<(BTreeMap<String, StorePath<String>>, ReferencePattern<String>), Error> {
    let store_dir = handle.store_dir();
    let mut candidate_map: BTreeMap<String, StorePath<String>> = BTreeMap::new();

    for item in validated_items {
        let key = store_path_reference_prefix(store_dir, &item.store_path);
        candidate_map.entry(key).or_insert_with(|| item.store_path.clone());
        for extra in &item.extra_candidates {
            let extra_key = store_path_reference_prefix(store_dir, extra);
            candidate_map.entry(extra_key).or_insert_with(|| extra.clone());
        }
    }

    let mut pathinfo_stream = handle.pathinfo_service().list();
    for _ in 0..MAX_PULL_PATHS {
        let Some(next_res) = pathinfo_stream.next().await else {
            break;
        };
        let path_info = next_res.map_err(|error| {
            Error::PathInfoService(format!("listing existing PathInfo entries for reference scanning: {error}"))
        })?;
        let key = store_path_reference_prefix(store_dir, &path_info.store_path);
        candidate_map.entry(key).or_insert(path_info.store_path);
    }

    let patterns: Vec<String> = candidate_map.keys().cloned().collect();
    let reference_pattern = ReferencePattern::new(patterns);
    Ok((candidate_map, reference_pattern))
}

async fn verify_nar_blake3_and_scan_references(
    nar_file: &Path,
    expected_blake3: &[u8; CATALOG_BLAKE3_DIGEST_BYTES],
    reference_pattern: &ReferencePattern<String>,
    candidate_map: &BTreeMap<String, StorePath<String>>,
) -> Result<(u64, Vec<StorePath<String>>), Error> {
    let file = tokio::fs::File::open(nar_file)
        .await
        .map_err(|error| Error::Store(format!("opening verified catalog NAR {}: {error}", nar_file.display())))?;
    let scanner = ReferenceScanner::new(reference_pattern.clone());
    let mut reader = ReferenceReader::with_capacity(CATALOG_NAR_STREAM_CHUNK_BYTES, &scanner, file);

    let mut blake3_hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; CATALOG_NAR_STREAM_CHUNK_BYTES];
    let mut total_bytes: u64 = 0;

    let max_reads = MAX_PULL_NAR_OBSERVATION_BYTES
        .checked_div(u64::try_from(CATALOG_NAR_STREAM_CHUNK_BYTES).unwrap_or(1))
        .unwrap_or(0)
        .saturating_add(2);
    let mut reached_eof = false;
    for _ in 0..max_reads {
        let read_count = reader
            .read(&mut buffer)
            .await
            .map_err(|error| Error::Store(format!("reading catalog NAR {}: {error}", nar_file.display())))?;
        if read_count == 0 {
            reached_eof = true;
            break;
        }
        let read_bytes = u64::try_from(read_count)
            .map_err(|_| Error::Store(format!("catalog NAR {} read size overflow", nar_file.display())))?;
        total_bytes = total_bytes.saturating_add(read_bytes);
        if total_bytes > MAX_PULL_NAR_OBSERVATION_BYTES {
            return Err(Error::Store(format!(
                "catalog NAR {} exceeds maximum observation size ({MAX_PULL_NAR_OBSERVATION_BYTES} bytes)",
                nar_file.display()
            )));
        }
        blake3_hasher.update(&buffer[..read_count]);
    }
    if !reached_eof {
        return Err(Error::Store(format!(
            "catalog NAR {} exceeded bounded streaming read iterations",
            nar_file.display()
        )));
    }

    let actual_blake3 = *blake3_hasher.finalize().as_bytes();
    if actual_blake3 != *expected_blake3 {
        return Err(Error::Store(format!(
            "catalog NAR {} failed BLAKE3 verification (expected {}, got {})",
            nar_file.display(),
            data_encoding::HEXLOWER.encode(expected_blake3),
            data_encoding::HEXLOWER.encode(&actual_blake3)
        )));
    }
    if total_bytes == 0 {
        return Err(Error::Store(format!("catalog NAR {} is empty", nar_file.display())));
    }

    let matched_keys: BTreeSet<String> = scanner.finalise();
    let mut references: Vec<StorePath<String>> =
        matched_keys.iter().filter_map(|matched_key| candidate_map.get(matched_key).cloned()).collect();
    references.sort_by_key(ToString::to_string);
    references.dedup_by(|left, right| left.digest() == right.digest());

    Ok((total_bytes, references))
}

async fn ingest_verified_catalog_nar(
    handle: &StoreHandle,
    item: &ValidatedCatalogNarImportItem,
    reference_pattern: &ReferencePattern<String>,
    candidate_map: &BTreeMap<String, StorePath<String>>,
) -> Result<PathInfo, Error> {
    let (file_bytes, references) =
        verify_nar_blake3_and_scan_references(&item.nar_file, &item.expected_blake3, reference_pattern, candidate_map)
            .await?;

    let nar_file = tokio::fs::File::open(&item.nar_file).await.map_err(|error| {
        Error::Store(format!("re-opening verified catalog NAR {}: {error}", item.nar_file.display()))
    })?;
    let nar_reader = tokio::io::BufReader::new(nar_file);
    let mut bounded_nar_reader = nar_reader.take(file_bytes.saturating_add(1));
    let (node, nar_sha256, nar_size) =
        ingest_nar_and_hash(handle.blob_service(), handle.directory_service(), &mut bounded_nar_reader, &None)
            .await
            .map_err(|error| {
                Error::Store(format!(
                    "ingesting catalog NAR {} for {}: {error}",
                    item.nar_file.display(),
                    item.abs_store_path
                ))
            })?;

    if nar_size != file_bytes {
        return Err(Error::Store(format!(
            "catalog NAR {} for {} has trailing or truncated bytes (ingested {nar_size} bytes, file is {file_bytes} bytes)",
            item.nar_file.display(),
            item.abs_store_path
        )));
    }
    if let Some(expected_sha256) = item.expected_sha256
        && nar_sha256 != expected_sha256
    {
        return Err(Error::Store(format!(
            "catalog NAR SHA-256 mismatch for {}: expected {}, got {}",
            item.abs_store_path,
            data_encoding::HEXLOWER.encode(&expected_sha256),
            data_encoding::HEXLOWER.encode(&nar_sha256)
        )));
    }

    Ok(PathInfo {
        store_path: item.store_path.clone(),
        node,
        references,
        nar_sha256,
        nar_size,
        signatures: Vec::new(),
        deriver: None,
        ca: None,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpListener;
    use std::net::TcpStream;
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread::JoinHandle;
    use std::thread::{self};
    use std::time::Duration;

    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use nix_compat::nixbase32;
    use snix_castore::Directory;
    use snix_castore::Node;
    use snix_castore::blobservice::BlobService;
    use snix_castore::blobservice::MemoryBlobService;
    use snix_castore::directoryservice::DirectoryService;
    use snix_castore::directoryservice::RedbDirectoryService;
    use snix_castore::directoryservice::RedbDirectoryServiceConfig;
    use snix_store::pathinfoservice::LruPathInfoService;
    use tokio::io::AsyncWriteExt;
    use xz2::write::XzEncoder;

    use super::*;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::StoreHandleServices;
    use crate::push::PushOptions;
    use crate::push::export_paths_to_cache_dir;

    /// Build a minimal signed PathInfo with a single blob in the store.
    async fn make_signed_pathinfo(handle: &StoreHandle, name: &str, content: &[u8]) -> PathInfo {
        make_signed_pathinfo_with_references(handle, name, content, vec![]).await
    }

    async fn make_signed_pathinfo_with_references(
        handle: &StoreHandle,
        name: &str,
        content: &[u8],
        references: Vec<StorePath<String>>,
    ) -> PathInfo {
        let mut writer = handle.blob_service().open_write().await;
        writer.write_all(content).await.unwrap();
        let blob_digest = writer.close().await.unwrap();

        let node = Node::File {
            digest: blob_digest,
            size: content.len() as u64,
            executable: false,
        };
        let nar_buf = render_nar_bytes(handle, &node).await;

        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar_buf).into()
        };

        let mut digest = [0u8; 20];
        for (i, b) in name.as_bytes().iter().enumerate().take(20) {
            digest[i] = *b;
        }
        let store_path = StorePath::from_name_and_digest_fixed(name, digest).unwrap();

        let mut pi = PathInfo {
            store_path,
            node,
            references,
            nar_sha256,
            nar_size: nar_buf.len() as u64,
            signatures: vec![],
            deriver: None,
            ca: None,
        };

        sign_pathinfo(&mut pi, handle.store_dir());
        pi
    }

    fn test_signing_key() -> nix_compat::narinfo::SigningKey<ed25519_dalek::SigningKey> {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        nix_compat::narinfo::SigningKey::new("test-key-1".to_string(), secret)
    }

    fn test_verifying_key() -> VerifyingKey {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        let public = ed25519_dalek::VerifyingKey::from(&secret);
        VerifyingKey::new("test-key-1".to_string(), public)
    }

    fn sign_pathinfo(pi: &mut PathInfo, store_dir: &str) {
        let signing_key = test_signing_key();
        let store_path_ref: nix_compat::store_path::StorePathRef = pi.store_path.as_ref();
        let refs: Vec<nix_compat::store_path::StorePathRef> = pi.references.iter().map(StorePath::as_ref).collect();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &store_path_ref,
            &pi.nar_sha256,
            pi.nar_size,
            refs.iter(),
            store_dir,
        );
        let sig = signing_key.sign(fp.as_bytes()).to_owned();
        pi.signatures.push(sig);
    }

    async fn render_nar_bytes(handle: &StoreHandle, node: &Node) -> Vec<u8> {
        use snix_store::nar::write_nar;
        use tokio::io::AsyncReadExt;

        let (mut reader, writer) = tokio::io::duplex(64 * 1024);
        let node = node.clone();
        let bs = handle.blob_service();
        let ds = handle.directory_service();
        let write_task = tokio::spawn(async move { write_nar(writer, &node, bs, ds).await });
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.unwrap();
        write_task.await.unwrap().unwrap();
        buf
    }

    async fn open_test_store_with_store_dir(dir: &Path, store_dir: &str) -> StoreHandle {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        StoreHandle::open(StoreConfig {
            backend: crate::StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: store_dir.to_string(),
            base_state_dirs: Vec::new(),
            source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
        })
        .await
        .unwrap()
    }

    async fn open_test_store(dir: &Path) -> StoreHandle {
        open_test_store_with_store_dir(dir, "/nix/store").await
    }

    fn default_test_pathinfo_service() -> Arc<dyn PathInfoService> {
        Arc::new(LruPathInfoService::with_capacity("pull-test-pathinfo".to_string(), NonZeroUsize::new(32).unwrap()))
            as Arc<dyn PathInfoService>
    }

    fn test_service_backed_store(
        state_dir: &Path,
        output_dir_str: String,
        store_dir: &str,
        pathinfo_service: Arc<dyn PathInfoService>,
    ) -> StoreHandle {
        std::fs::create_dir_all(state_dir).unwrap();
        let blob_service = Arc::new(MemoryBlobService::default()) as Arc<dyn BlobService>;
        let directory_service = Arc::new(
            RedbDirectoryService::new_temporary(
                format!("pull-test-{}", store_dir.replace('/', "_")),
                RedbDirectoryServiceConfig::default(),
            )
            .unwrap(),
        ) as Arc<dyn DirectoryService>;
        let mut handle = StoreHandle::from_services_with_store_dir(
            crate::StoreBackend::Snix,
            StoreHandleServices {
                blob_service,
                directory_service,
                pathinfo_service,
                remote_pathinfo: None,
                state_dir: state_dir.to_path_buf(),
                output_dir_str,
                publishers: Vec::new(),
            },
            store_dir.to_string(),
        )
        .unwrap();
        handle.set_test_source_admission();
        handle
    }

    struct PutFailingPathInfoService {
        inner: Arc<dyn PathInfoService>,
        detail: String,
    }

    #[async_trait]
    impl PathInfoService for PutFailingPathInfoService {
        async fn get(&self, digest: [u8; 20]) -> Result<Option<PathInfo>, snix_store::pathinfoservice::Error> {
            self.inner.get(digest).await
        }

        async fn put(&self, _path_info: PathInfo) -> Result<PathInfo, snix_store::pathinfoservice::Error> {
            Err(std::io::Error::other(self.detail.clone()).into())
        }

        fn list(&self) -> BoxStream<'static, Result<PathInfo, snix_store::pathinfoservice::Error>> {
            self.inner.list()
        }
    }

    fn default_pull_options() -> PullOptions {
        PullOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_verifying_key()],
        }
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct HttpRequestStats {
        nix_cache_info_requests: u32,
        narinfo_requests: u32,
        nar_requests: u32,
        request_paths: Vec<String>,
        last_user_agent: Option<String>,
    }

    #[derive(Debug, Clone)]
    enum HttpResponse {
        Fixed {
            status_line: String,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        },
        DropConnection,
    }

    impl HttpResponse {
        fn ok_text(body: String) -> Self {
            Self::Fixed {
                status_line: "HTTP/1.1 200 OK".to_string(),
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: body.into_bytes(),
            }
        }

        fn ok_bytes(body: Vec<u8>) -> Self {
            Self::Fixed {
                status_line: "HTTP/1.1 200 OK".to_string(),
                headers: vec![("Content-Type".to_string(), "application/octet-stream".to_string())],
                body,
            }
        }

        fn not_found() -> Self {
            Self::Fixed {
                status_line: "HTTP/1.1 404 Not Found".to_string(),
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: b"not found".to_vec(),
            }
        }

        fn redirect(location: &str) -> Self {
            Self::Fixed {
                status_line: "HTTP/1.1 302 Found".to_string(),
                headers: vec![("Location".to_string(), location.to_string())],
                body: Vec::new(),
            }
        }
    }

    struct HttpTestServer {
        base_url: Url,
        stats: Arc<Mutex<HttpRequestStats>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl HttpTestServer {
        fn spawn(routes: BTreeMap<String, HttpResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
            listener.set_nonblocking(true).expect("nonblocking listener");
            let addr = listener.local_addr().expect("listener addr");
            let stats = Arc::new(Mutex::new(HttpRequestStats::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let stats_ref = Arc::clone(&stats);
            let stop_ref = Arc::clone(&stop);
            let routes_ref = Arc::new(routes);
            let routes_thread = Arc::clone(&routes_ref);
            let handle = thread::spawn(move || {
                while !stop_ref.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _peer)) => {
                            serve_http_request(&mut stream, &routes_thread, &stats_ref);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(err) => panic!("accept failed: {err}"),
                    }
                }
            });

            Self {
                base_url: format!("http://{addr}/").parse().expect("base url"),
                stats,
                stop,
                handle: Some(handle),
            }
        }

        fn stats(&self) -> HttpRequestStats {
            self.stats.lock().expect("stats lock").clone()
        }
    }

    impl Drop for HttpTestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let host = self.base_url.host_str().expect("host");
            let port = self.base_url.port_or_known_default().expect("port");
            let _ = TcpStream::connect((host, port));
            if let Some(handle) = self.handle.take() {
                handle.join().expect("server join");
            }
        }
    }

    fn serve_http_request(
        stream: &mut TcpStream,
        routes: &BTreeMap<String, HttpResponse>,
        stats: &Arc<Mutex<HttpRequestStats>>,
    ) {
        let mut request_bytes = [0u8; 4096];
        let bytes_read = stream.read(&mut request_bytes).expect("read request");
        let request = String::from_utf8_lossy(&request_bytes[..bytes_read]);
        let path = request.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("/").to_string();
        let user_agent = request.lines().find_map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("user-agent:") {
                line.split_once(':').map(|(_, value)| value.trim().to_string())
            } else {
                None
            }
        });

        {
            let mut guard = stats.lock().expect("stats lock");
            guard.request_paths.push(path.clone());
            guard.last_user_agent = user_agent;
            if path == format!("/{NIX_CACHE_INFO_FILE_NAME}") {
                guard.nix_cache_info_requests = guard.nix_cache_info_requests.saturating_add(1);
            } else if path.ends_with(".narinfo") {
                guard.narinfo_requests = guard.narinfo_requests.saturating_add(1);
            } else if path.contains("/nar/") {
                guard.nar_requests = guard.nar_requests.saturating_add(1);
            }
        }

        let response = routes.get(&path).cloned().unwrap_or_else(HttpResponse::not_found);
        match response {
            HttpResponse::DropConnection => {}
            HttpResponse::Fixed {
                status_line,
                headers,
                body,
            } => {
                let mut response_bytes =
                    format!("{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len()).into_bytes();
                for (name, value) in headers {
                    response_bytes.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
                }
                response_bytes.extend_from_slice(b"\r\n");
                response_bytes.extend_from_slice(&body);
                stream.write_all(&response_bytes).expect("write response");
                stream.flush().expect("flush response");
            }
        }
    }

    fn cache_routes(cache_dir: &Path) -> BTreeMap<String, HttpResponse> {
        let mut routes = BTreeMap::new();
        routes.insert(
            format!("/{NIX_CACHE_INFO_FILE_NAME}"),
            HttpResponse::ok_text(std::fs::read_to_string(cache_dir.join(NIX_CACHE_INFO_FILE_NAME)).unwrap()),
        );
        for entry in std::fs::read_dir(cache_dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "narinfo") {
                let route_path = format!("/{}", entry.file_name().to_string_lossy());
                routes.insert(route_path, HttpResponse::ok_text(std::fs::read_to_string(path).unwrap()));
            }
        }
        let nar_dir = cache_dir.join("nar");
        for entry in std::fs::read_dir(nar_dir).unwrap() {
            let entry = entry.unwrap();
            let route_path = format!("/nar/{}", entry.file_name().to_string_lossy());
            routes.insert(route_path, HttpResponse::ok_bytes(std::fs::read(entry.path()).unwrap()));
        }
        routes
    }

    fn narinfo_file_name(store_path: &StorePath<String>) -> String {
        format!("{}.narinfo", nixbase32::encode(store_path.digest()))
    }

    fn read_narinfo_text(cache_dir: &Path, store_path: &StorePath<String>) -> String {
        std::fs::read_to_string(cache_dir.join(narinfo_file_name(store_path))).unwrap()
    }

    fn nar_route(cache_dir: &Path, store_path: &StorePath<String>) -> String {
        let narinfo_text = read_narinfo_text(cache_dir, store_path);
        let relative_url = narinfo_text.lines().find_map(|line| line.strip_prefix("URL: ")).expect("narinfo URL");
        format!("/{relative_url}")
    }

    fn replace_narinfo_field(narinfo_text: &str, field: &str, new_value: &str) -> String {
        narinfo_text
            .lines()
            .map(|line| {
                if line.starts_with(&format!("{field}:")) {
                    format!("{field}: {new_value}")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    fn compress_xz(bytes: &[u8]) -> Vec<u8> {
        const XZ_COMPRESSION_LEVEL: u32 = 6;
        let mut encoder = XzEncoder::new(Vec::new(), XZ_COMPRESSION_LEVEL);
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn compress_gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn compress_bzip2(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }
    fn compress_zstd(bytes: &[u8]) -> Vec<u8> {
        const ZSTD_COMPRESSION_LEVEL: i32 = 0;
        zstd::stream::encode_all(bytes, ZSTD_COMPRESSION_LEVEL).unwrap()
    }

    fn set_cache_zstd_nar(cache_dir: &Path, pi: &PathInfo, nar_bytes: &[u8]) {
        let compressed = compress_zstd(nar_bytes);
        let file_name = format!("{}.nar.zst", nix_base32_sha256(&compressed));
        let narinfo_path = cache_dir.join(narinfo_file_name(&pi.store_path));
        let original = std::fs::read_to_string(&narinfo_path).unwrap();
        let updated = replace_narinfo_field(&original, "URL", &format!("nar/{file_name}"));
        let updated = replace_narinfo_field(&updated, "Compression", "zstd");
        let updated =
            replace_narinfo_field(&updated, "FileHash", &format!("sha256:{}", nix_base32_sha256(&compressed)));
        let updated = replace_narinfo_field(&updated, "FileSize", &compressed.len().to_string());
        std::fs::write(narinfo_path, updated).unwrap();
        std::fs::write(cache_dir.join("nar").join(file_name), compressed).unwrap();
    }

    fn nix_base32_sha256(bytes: &[u8]) -> String {
        use sha2::Digest;
        let digest: [u8; 32] = sha2::Sha256::digest(bytes).into();
        nixbase32::encode(&digest)
    }

    // --- Push → Pull round-trip ---

    #[tokio::test]
    async fn pull_single_signed_path_round_trip() {
        let tmp = tempfile::tempdir().unwrap();

        // Push side: build and push a path.
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "hello", b"hello world").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        // Pull side: import into a fresh store.
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();

        assert_eq!(report.imported_count, 1);
        assert_eq!(report.skipped_already_present_count, 0);
        assert_eq!(report.skipped_untrusted_count, 0);
        assert_eq!(report.skipped_hash_mismatch_count, 0);
        assert_eq!(report.skipped_missing_nar_count, 0);
        assert_eq!(report.skipped_parse_error_count, 0);
        assert_eq!(report.paths.len(), 1);
        assert_eq!(report.paths[0].store_path, pi.store_path.to_string());
        assert_eq!(report.total_nar_bytes, pi.nar_size);

        // Verify PathInfo was persisted.
        let imported_pi = pull_store
            .pathinfo_service()
            .get(*pi.store_path.digest())
            .await
            .unwrap()
            .expect("imported PathInfo must exist");
        assert_eq!(imported_pi.nar_sha256, pi.nar_sha256);
        assert_eq!(imported_pi.nar_size, pi.nar_size);
        assert_eq!(imported_pi.store_path, pi.store_path);
    }

    #[tokio::test]
    async fn pull_signed_zstd_file_cache_imports_verified_nar_and_exports_output() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "signed-zstd", b"signed nar payload").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let original_nar = render_nar_bytes(&push_store, &pi.node).await;
        set_cache_zstd_nar(&cache_dir, &pi, &original_nar);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();
        assert_eq!(report.imported_count, 1);
        assert_eq!(report.skipped_hash_mismatch_count, 0);
        let imported_pi = pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(imported_pi.nar_sha256, pi.nar_sha256);
        assert_eq!(imported_pi.nar_size, pi.nar_size);
        assert_eq!(imported_pi.signatures, pi.signatures);
        assert_eq!(render_nar_bytes(&pull_store, &imported_pi.node).await, original_nar);
        let output_path = pi.store_path.to_absolute_path_with_prefix(pull_store.output_dir_str());
        assert_eq!(std::fs::read(output_path).unwrap(), b"signed nar payload");
    }

    #[tokio::test]
    async fn pull_signed_zstd_file_cache_rejects_valid_nar_with_mutated_content() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "tampered-zstd", b"signed nar payload").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut nar_bytes = render_nar_bytes(&push_store, &pi.node).await;
        let offset = nar_bytes
            .windows(b"signed nar payload".len())
            .position(|part| part == b"signed nar payload")
            .unwrap();
        nar_bytes[offset] = b'X';
        set_cache_zstd_nar(&cache_dir, &pi, &nar_bytes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();
        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_hash_mismatch_count, 1);
        assert_eq!(report.skipped_untrusted_count, 0);
        assert!(pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_none());
        let output_path = pi.store_path.to_absolute_path_with_prefix(pull_store.output_dir_str());
        assert!(!Path::new(&output_path).exists());
    }

    #[tokio::test]
    async fn pull_skips_already_present() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;
        let pi = make_signed_pathinfo(&store, "hello", b"hello world").await;

        // Push and pull once.
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();

        // Pull again — should skip.
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_already_present_count, 1);
        let output = pi.store_path.to_absolute_path_with_prefix(pull_store.output_dir_str());
        assert!(materialized_nar_matches(Path::new(&output), &pi).await.unwrap());
        assert!(
            !std::fs::read_dir(pull_store.output_dir_str()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".mantle-pull-corrupt-"))
        );
    }

    #[tokio::test]
    async fn signed_directory_pull_repairs_interrupted_export_without_trusting_partial_path() {
        use sha2::Digest;

        let tmp = tempfile::tempdir().unwrap();
        let source = open_test_store(&tmp.path().join("source")).await;
        let one = make_signed_pathinfo(&source, "first-child", b"complete source").await;
        let two = make_signed_pathinfo(&source, "second-child", b"compiler").await;
        let mut directory = Directory::new();
        directory.add("lib.rs".try_into().unwrap(), one.node).unwrap();
        directory.add("rustc".try_into().unwrap(), two.node).unwrap();
        let node = Node::Directory {
            digest: directory.digest(),
            size: directory.size(),
        };
        source.directory_service().put(directory).await.unwrap();
        let nar = render_nar_bytes(&source, &node).await;
        let mut signed = make_signed_pathinfo(&source, "nightly-interrupted", b"unused").await;
        signed.node = node;
        signed.nar_sha256 = sha2::Sha256::digest(&nar).into();
        signed.nar_size = nar.len() as u64;
        signed.signatures.clear();
        sign_pathinfo(&mut signed, source.store_dir());
        let cache = tmp.path().join("signed-cache");
        export_paths_to_cache_dir(&source, std::slice::from_ref(&signed), &cache, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let client = open_test_store(&tmp.path().join("client")).await;
        client.pathinfo_service().put(signed.clone()).await.unwrap();
        let output = PathBuf::from(signed.store_path.to_absolute_path_with_prefix(client.output_dir_str()));
        std::fs::create_dir(&output).unwrap();
        std::fs::write(output.join("lib.rs"), b"partial").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        assert!(!materialized_nar_matches(&output, &signed).await.unwrap());

        let report = import_paths_from_cache_dir(&client, &cache, None, &default_pull_options()).await.unwrap();
        assert_eq!(
            (report.imported_count, report.skipped_already_present_count, report.skipped_untrusted_count),
            (1, 0, 0)
        );
        assert_eq!(std::fs::read(output.join("lib.rs")).unwrap(), b"complete source");
        assert_eq!(std::fs::read(output.join("rustc")).unwrap(), b"compiler");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&output).unwrap().permissions().mode() & 0o777, 0o555);
        }
        let selector = signed.store_path.to_string();
        let verification = crate::query::store_verify(
            client.pathinfo_service().as_ref(),
            Some(&selector),
            Path::new(client.output_dir_str()),
        )
        .await
        .unwrap();
        assert!(matches!(verification.as_slice(), [crate::query::VerifyResult::Ok(path)] if path == &selector));
        let stored = client.pathinfo_service().get(*signed.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(stored.signatures, signed.signatures);
        let preserved = std::fs::read_dir(client.output_dir_str())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().starts_with(".mantle-pull-corrupt-"))
            .unwrap();
        assert_eq!(std::fs::read(preserved.path().join(&selector).join("lib.rs")).unwrap(), b"partial");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let original = preserved.path().join(&selector);
            assert_eq!(std::fs::metadata(original).unwrap().permissions().mode() & 0o777, 0o555);
        }

        let repeat = import_paths_from_cache_dir(&client, &cache, None, &default_pull_options()).await.unwrap();
        assert_eq!((repeat.imported_count, repeat.skipped_already_present_count), (0, 1));
    }

    #[tokio::test]
    async fn pull_rejects_untrusted_signature() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "hello", b"hello world").await;

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[pi], &cache_dir, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        // Pull with a different trusted key — should reject.
        let other_secret = ed25519_dalek::SigningKey::from_bytes(&[99u8; 32]);
        let other_public = ed25519_dalek::VerifyingKey::from(&other_secret);
        let other_key = VerifyingKey::new("other-key-1".to_string(), other_public);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &PullOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![other_key],
        })
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_untrusted_count, 1);
    }

    #[tokio::test]
    async fn pull_accepts_unsigned_when_trust_unsigned() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let mut pi = make_signed_pathinfo(&push_store, "hello", b"hello world").await;
        pi.signatures.clear(); // make unsigned

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[pi], &cache_dir, &PushOptions { trust_unsigned: true })
            .await
            .unwrap();

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &PullOptions {
            trust_unsigned: true,
            trusted_public_keys: vec![],
        })
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
    }

    #[tokio::test]
    async fn pull_fails_closed_when_verifying_keys_empty_and_trust_unsigned_false() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let signed_pi = make_signed_pathinfo(&push_store, "signed-empty-keys", b"signed payload").await;
        let mut unsigned_pi = make_signed_pathinfo(&push_store, "unsigned-empty-keys", b"unsigned payload").await;
        unsigned_pi.signatures.clear();

        let strict_empty_opts = PullOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![],
        };

        // Direct PathInfo signature checks fail closed with empty verifying keys.
        assert!(!verify_pathinfo_signatures(&signed_pi, push_store.store_dir(), &strict_empty_opts));
        assert!(!verify_pathinfo_signatures(&unsigned_pi, push_store.store_dir(), &strict_empty_opts));

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[signed_pi.clone(), unsigned_pi.clone()], &cache_dir, &PushOptions {
            trust_unsigned: true,
        })
        .await
        .unwrap();

        // Direct NarInfo signature checks also fail closed with empty verifying keys.
        let signed_b32 = nixbase32::encode(signed_pi.store_path.digest());
        let signed_text = std::fs::read_to_string(cache_dir.join(format!("{signed_b32}.narinfo"))).unwrap();
        let signed_narinfo = NarInfo::parse_with_store_dir(&signed_text, push_store.store_dir()).unwrap();
        assert!(!verify_narinfo_signatures(&signed_narinfo, push_store.store_dir(), &strict_empty_opts));

        let unsigned_b32 = nixbase32::encode(unsigned_pi.store_path.digest());
        let unsigned_text = std::fs::read_to_string(cache_dir.join(format!("{unsigned_b32}.narinfo"))).unwrap();
        let unsigned_narinfo = NarInfo::parse_with_store_dir(&unsigned_text, push_store.store_dir()).unwrap();
        assert!(!verify_narinfo_signatures(&unsigned_narinfo, push_store.store_dir(), &strict_empty_opts));

        // Directory pull with empty verifying keys and trust_unsigned=false rejects both paths.
        let pull_store = open_test_store(&tmp.path().join("pull-dir")).await;
        let dir_report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &strict_empty_opts).await.unwrap();
        assert_eq!(dir_report.imported_count, 0);
        assert_eq!(dir_report.skipped_untrusted_count, 2);

        // HTTP pull with empty verifying keys and trust_unsigned=false rejects without fetching NARs.
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let http_store = open_test_store(&tmp.path().join("pull-http")).await;
        let http_report = import_paths_from_http_cache(
            &http_store,
            &server.base_url,
            &[signed_pi.store_path.clone(), unsigned_pi.store_path.clone()],
            &strict_empty_opts,
        )
        .await
        .unwrap();
        assert_eq!(http_report.imported_count, 0);
        assert_eq!(http_report.skipped_untrusted_count, 2);
        assert_eq!(server.stats().nar_requests, 0);
    }

    #[tokio::test]
    async fn pull_detects_nar_hash_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "hello", b"hello world").await;

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        // Corrupt the NAR file.
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let nar_path = cache_dir.join("nar").join(format!("{nar_hash_b32}.nar"));
        std::fs::write(&nar_path, b"corrupted data that is not a valid nar").unwrap();

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();

        // NAR ingestion will fail because the corrupted data isn't valid NAR format.
        // That manifests as a hash mismatch or an ingestion error. Either way, not imported.
        assert_eq!(report.imported_count, 0);
    }

    #[tokio::test]
    async fn pull_skips_missing_nar() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "hello", b"hello world").await;

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        // Remove the NAR file.
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let nar_path = cache_dir.join("nar").join(format!("{nar_hash_b32}.nar"));
        std::fs::remove_file(&nar_path).unwrap();

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_missing_nar_count, 1);
    }

    #[tokio::test]
    async fn pull_rejects_store_dir_mismatch() {
        let tmp = tempfile::tempdir().unwrap();

        // Push from a /nix/store store.
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "hello", b"hello world").await;

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[pi], &cache_dir, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        // Pull into a /crunch/store store — should reject.
        let pull_dir = tmp.path().join("pull");
        let state_dir = pull_dir.join("state");
        let output_dir = pull_dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        let pull_store = StoreHandle::open(StoreConfig {
            backend: crate::StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/crunch/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
        })
        .await
        .unwrap();

        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &PullOptions {
            trust_unsigned: true,
            trusted_public_keys: vec![],
        })
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_store_dir_mismatch_count, 1);
    }

    #[tokio::test]
    async fn pull_with_path_filter() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let a = make_signed_pathinfo(&push_store, "pkg-a", b"aaa").await;
        let b = make_signed_pathinfo(&push_store, "pkg-b", b"bbb").await;
        let c = make_signed_pathinfo(&push_store, "pkg-c", b"ccc").await;

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[a.clone(), b.clone(), c.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(
            &pull_store,
            &cache_dir,
            Some(&["pkg-a".to_string(), "pkg-c".to_string()]),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 2);
        let imported_names: Vec<&str> = report.paths.iter().map(|p| p.store_path.as_str()).collect();
        assert!(imported_names.iter().any(|s| s.contains("pkg-a")));
        assert!(imported_names.iter().any(|s| s.contains("pkg-c")));
        assert!(!imported_names.iter().any(|s| s.contains("pkg-b")));
    }

    #[tokio::test]
    async fn pull_multiple_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let a = make_signed_pathinfo(&push_store, "pkg-a", b"aaa").await;
        let b = make_signed_pathinfo(&push_store, "pkg-b", b"bbb").await;
        let c = make_signed_pathinfo(&push_store, "pkg-c", b"ccc").await;

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[a, b, c], &cache_dir, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &default_pull_options()).await.unwrap();

        assert_eq!(report.imported_count, 3);
        assert_eq!(report.paths.len(), 3);
    }

    #[tokio::test]
    async fn http_pull_single_signed_path_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-hello", b"hello over http").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
        assert_eq!(report.skipped_missing_nar_count, 0);
        let imported_pi = pull_store
            .pathinfo_service()
            .get(*pi.store_path.digest())
            .await
            .unwrap()
            .expect("imported PathInfo must exist");
        assert_eq!(imported_pi.store_path, pi.store_path);
        assert_eq!(server.stats().narinfo_requests, 1);
        assert_eq!(server.stats().nar_requests, 1);
    }

    // r[verify cache_substitution.complete_http_closure_pull]
    #[tokio::test]
    async fn http_closure_pull_discovers_all_metadata_and_imports_root_last() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-closure")).await;
        let child = make_signed_pathinfo(&push_store, "closure-child", b"child").await;
        let root =
            make_signed_pathinfo_with_references(&push_store, "closure-root", b"root", vec![child.store_path.clone()])
                .await;
        let cache_dir = tmp.path().join("cache-closure");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-closure")).await;
        let report = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();

        assert_eq!(report.plan.members.len(), 2);
        assert_eq!(report.plan.members.last().unwrap().store_path, root.store_path.to_string());
        assert_eq!(report.pull.imported_count, 2);
        assert_eq!(report.reused_complete_count, 0);
        assert!(report.roots_admitted);
        let stats = server.stats();
        assert_eq!(stats.narinfo_requests, 2);
        assert_eq!(stats.nar_requests, 2);
        let first_nar_index = stats.request_paths.iter().position(|path| path.contains("/nar/")).unwrap();
        let narinfo_count_before_content =
            stats.request_paths[..first_nar_index].iter().filter(|path| path.ends_with(".narinfo")).count();
        assert_eq!(narinfo_count_before_content, 2);
        assert_eq!(stats.request_paths.last(), Some(&nar_route(&cache_dir, &root.store_path)));
    }

    #[tokio::test]
    async fn http_closure_plan_validator_rejects_before_nar_download_or_store_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-validator")).await;
        let root = make_signed_pathinfo(&push_store, "validator-root", b"root").await;
        let cache_dir = tmp.path().join("cache-validator");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-validator")).await;

        let error = import_http_cache_closure_with_validator(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&root.store_path),
            &default_pull_options(),
            HttpClosureLimits::default(),
            |_| Err("fixture-plan-rejected".to_string()),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("fixture-plan-rejected"));
        assert_eq!(server.stats().nar_requests, 0);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_pull_reuses_complete_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-reuse")).await;
        let child = make_signed_pathinfo(&push_store, "reuse-child", b"child").await;
        let root =
            make_signed_pathinfo_with_references(&push_store, "reuse-root", b"root", vec![child.store_path.clone()])
                .await;
        let cache_dir = tmp.path().join("cache-reuse");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-reuse")).await;
        let seed_report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&child.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        assert_eq!(seed_report.imported_count, 1);

        let report = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.pull.imported_count, 1);
        assert_eq!(report.reused_complete_count, 1);
        assert_eq!(report.pull.skipped_already_present_count, 1);
        assert!(report.roots_admitted);
    }

    // r[verify cache_substitution.complete_http_closure_pull]
    #[tokio::test]
    async fn http_closure_missing_dependency_fails_before_nar_download() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-missing-ref")).await;
        let missing = StorePath::from_name_and_digest_fixed("missing-child", [77u8; 20]).unwrap();
        let root = make_signed_pathinfo_with_references(&push_store, "missing-root", b"root", vec![missing]).await;
        let cache_dir = tmp.path().join("cache-missing-ref");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-missing-ref")).await;

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("http-closure-missing-narinfo"));
        assert_eq!(server.stats().nar_requests, 0);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_narinfo_limit_fails_before_nar_download() {
        const SMALL_NARINFO_LIMIT_BYTES: u64 = 32;
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-narinfo-limit")).await;
        let root = make_signed_pathinfo(&push_store, "narinfo-limit-root", b"root").await;
        let cache_dir = tmp.path().join("cache-narinfo-limit");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-narinfo-limit")).await;
        let limits = HttpClosureLimits {
            max_narinfo_bytes: SMALL_NARINFO_LIMIT_BYTES,
            ..HttpClosureLimits::default()
        };

        let error =
            import_http_cache_closure(&pull_store, &server.base_url, &root.store_path, &default_pull_options(), limits)
                .await
                .unwrap_err();
        assert!(error.to_string().contains("narinfo response exceeds"));
        assert_eq!(server.stats().nar_requests, 0);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_diamond_fetches_shared_member_once() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-diamond")).await;
        let leaf = make_signed_pathinfo(&push_store, "diamond-leaf", b"leaf").await;
        let left =
            make_signed_pathinfo_with_references(&push_store, "diamond-left", b"left", vec![leaf.store_path.clone()])
                .await;
        let right =
            make_signed_pathinfo_with_references(&push_store, "diamond-right", b"right", vec![leaf.store_path.clone()])
                .await;
        let root = make_signed_pathinfo_with_references(&push_store, "diamond-root", b"root", vec![
            left.store_path.clone(),
            right.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-diamond");
        export_paths_to_cache_dir(&push_store, &[leaf.clone(), left, right, root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-diamond")).await;

        let report = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.plan.members.len(), 4);
        assert_eq!(report.pull.imported_count, 4);
        assert_eq!(server.stats().narinfo_requests, 4);
        assert_eq!(server.stats().nar_requests, 4);
        assert_eq!(
            report.plan.members.iter().filter(|member| member.store_path == leaf.store_path.to_string()).count(),
            1
        );
    }

    #[tokio::test]
    async fn http_closure_path_mismatch_fails_before_nar_download() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-path-mismatch")).await;
        let root = make_signed_pathinfo(&push_store, "path-mismatch-root", b"root").await;
        let cache_dir = tmp.path().join("cache-path-mismatch");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        let mismatched: StorePath<String> =
            StorePath::from_name_and_digest_fixed("different-name", *root.store_path.digest()).unwrap();
        let narinfo_route = format!("/{}", narinfo_file_name(&root.store_path));
        let mismatched_text = replace_narinfo_field(
            &read_narinfo_text(&cache_dir, &root.store_path),
            "StorePath",
            &mismatched.to_absolute_path(),
        );
        routes.insert(narinfo_route, HttpResponse::ok_text(mismatched_text));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-path-mismatch")).await;

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("http-closure-returned-path-mismatch"));
        assert_eq!(server.stats().nar_requests, 0);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_untrusted_root_fails_before_nar_download() {
        const OTHER_KEY_SEED: u8 = 99;
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-untrusted-closure")).await;
        let root = make_signed_pathinfo(&push_store, "untrusted-closure-root", b"root").await;
        let cache_dir = tmp.path().join("cache-untrusted-closure");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-untrusted-closure")).await;
        let other_secret = ed25519_dalek::SigningKey::from_bytes(&[OTHER_KEY_SEED; 32]);
        let options = PullOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![VerifyingKey::new(
                "other-key-1".to_string(),
                other_secret.verifying_key(),
            )],
        };

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &options,
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("http-closure-untrusted-narinfo"));
        assert_eq!(server.stats().nar_requests, 0);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_total_nar_limit_fails_before_nar_download() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-total-limit")).await;
        let root = make_signed_pathinfo(&push_store, "total-limit-root", b"root").await;
        let cache_dir = tmp.path().join("cache-total-limit");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-total-limit")).await;
        let limits = HttpClosureLimits {
            max_total_nar_bytes: root.nar_size.saturating_sub(1),
            ..HttpClosureLimits::default()
        };

        let error =
            import_http_cache_closure(&pull_store, &server.base_url, &root.store_path, &default_pull_options(), limits)
                .await
                .unwrap_err();
        assert!(error.to_string().contains("http-closure-total-nar-size-limit"));
        assert_eq!(server.stats().nar_requests, 0);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_refetches_incomplete_local_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-incomplete-local")).await;
        let child = make_signed_pathinfo(&push_store, "incomplete-local-child", b"child").await;
        let root = make_signed_pathinfo_with_references(&push_store, "incomplete-local-root", b"root", vec![
            child.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-incomplete-local");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-incomplete-local")).await;
        pull_store.pathinfo_service().put(child.clone()).await.unwrap();
        assert!(!pull_store.castore_has_complete_content(&child.node).await.unwrap());

        let report = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.pull.imported_count, 2);
        assert_eq!(report.reused_complete_count, 0);
        assert!(report.roots_admitted);
        assert!(pull_store.castore_has_complete_content(&child.node).await.unwrap());
    }

    #[tokio::test]
    async fn http_closure_duplicate_reference_fails_before_nar_download() {
        const CHILD_DIGEST_SEED: u8 = 78;
        const STORE_PATH_DIGEST_BYTES: usize = 20;
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-duplicate-ref")).await;
        let child =
            StorePath::from_name_and_digest_fixed("duplicate-child", [CHILD_DIGEST_SEED; STORE_PATH_DIGEST_BYTES])
                .unwrap();
        let root =
            make_signed_pathinfo_with_references(&push_store, "duplicate-root", b"root", vec![child.clone(), child])
                .await;
        let cache_dir = tmp.path().join("cache-duplicate-ref");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-duplicate-ref")).await;

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("http-closure-duplicate-reference"));
        assert_eq!(server.stats().nar_requests, 0);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_dependency_content_failure_keeps_root_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-content-failure")).await;
        let child = make_signed_pathinfo(&push_store, "content-failure-child", b"child").await;
        let root = make_signed_pathinfo_with_references(&push_store, "content-failure-root", b"root", vec![
            child.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-content-failure");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.remove(&nar_route(&cache_dir, &child.store_path));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-content-failure")).await;

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("http-closure-content-admission-failed"));
        assert_eq!(server.stats().narinfo_requests, 2);
        assert_eq!(server.stats().nar_requests, 1);
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_changed_dependency_nar_keeps_closure_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-changed-nar")).await;
        let child = make_signed_pathinfo(&push_store, "changed-nar-child", b"child").await;
        let root = make_signed_pathinfo_with_references(&push_store, "changed-nar-root", b"root", vec![
            child.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-changed-nar");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(
            nar_route(&cache_dir, &child.store_path),
            HttpResponse::ok_bytes(b"changed bytes are not the signed NAR".to_vec()),
        );
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-changed-nar")).await;

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("http-closure-content-admission-failed"));
        assert!(pull_store.pathinfo_service().get(*child.store_path.digest()).await.unwrap().is_none());
        assert!(pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().is_none());
    }

    #[test]
    fn nar_refusal_detail_is_bounded_and_utf8_safe() {
        assert_eq!(bounded_nar_refusal_detail("short detail"), "short detail");

        let ascii = "a".repeat(MAX_NAR_REFUSAL_DETAIL_BYTES.saturating_mul(2));
        let bounded = bounded_nar_refusal_detail(&ascii);
        assert_eq!(bounded.len(), MAX_NAR_REFUSAL_DETAIL_BYTES);
        assert!(bounded.ends_with(NAR_REFUSAL_TRUNCATION_MARKER));

        let multibyte = "é".repeat(MAX_NAR_REFUSAL_DETAIL_BYTES);
        let bounded = bounded_nar_refusal_detail(&multibyte);
        assert!(bounded.len() <= MAX_NAR_REFUSAL_DETAIL_BYTES);
        assert!(bounded.ends_with(NAR_REFUSAL_TRUNCATION_MARKER));
        assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());

        let refusal = NarRefusal::new("nar-http-status", "status 503 Service Unavailable");
        assert_eq!(refusal.render(), "nar-http-status: status 503 Service Unavailable");
    }

    #[tokio::test]
    async fn http_closure_content_admission_failure_names_the_http_status() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-status-refusal")).await;
        let child = make_signed_pathinfo(&push_store, "status-refusal-child", b"child").await;
        let root = make_signed_pathinfo_with_references(&push_store, "status-refusal-root", b"root", vec![
            child.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-status-refusal");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(nar_route(&cache_dir, &child.store_path), HttpResponse::Fixed {
            status_line: "HTTP/1.1 503 Service Unavailable".to_string(),
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: b"pool is full".to_vec(),
        });
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-status-refusal")).await;

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("http-closure-content-admission-failed"), "message: {message}");
        assert!(message.contains(child.store_path.name()), "message: {message}");
        assert!(message.contains("nar-http-status"), "message: {message}");
        assert!(message.contains("503 Service Unavailable"), "message: {message}");
        assert!(pull_store.pathinfo_service().get(*child.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_content_admission_failure_names_the_ingestion_error() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-ingestion-refusal")).await;
        let child = make_signed_pathinfo(&push_store, "ingestion-refusal-child", b"child").await;
        let root = make_signed_pathinfo_with_references(&push_store, "ingestion-refusal-root", b"root", vec![
            child.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-ingestion-refusal");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(nar_route(&cache_dir, &child.store_path), HttpResponse::ok_bytes(b"not a nix archive".to_vec()));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-ingestion-refusal")).await;

        let error = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("http-closure-content-admission-failed"), "message: {message}");
        assert!(message.contains(child.store_path.name()), "message: {message}");
        let (_, detail) = message
            .split_once("nar-ingestion-failed: ")
            .unwrap_or_else(|| panic!("message must name the ingestion class: {message}"));
        assert!(!detail.trim().is_empty(), "ingestion detail must not be empty: {message}");
        assert!(detail.len() <= MAX_NAR_REFUSAL_DETAIL_BYTES, "detail must be bounded: {message}");
    }

    #[tokio::test]
    async fn http_nar_refusal_does_not_echo_cache_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-redaction")).await;
        let root = make_signed_pathinfo(&push_store, "redaction-root", b"root").await;
        let cache_dir = tmp.path().join("cache-redaction");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let narinfo_text = read_narinfo_text(&cache_dir, &root.store_path);
        let locator =
            narinfo_text.lines().find_map(|line| line.strip_prefix("URL: ")).expect("narinfo URL").to_string();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(nar_route(&cache_dir, &root.store_path), HttpResponse::Fixed {
            status_line: "HTTP/1.1 503 Service Unavailable".to_string(),
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: b"pool is full".to_vec(),
        });
        let server = HttpTestServer::spawn(routes);
        // Source admission rejects credentialed cache URLs; ingest it directly to prove that a
        // refusal value never carries the cache URL anyway.
        let mut cache_url = server.base_url.clone();
        cache_url.set_username("user").unwrap();
        cache_url.set_password(Some("s3cret")).unwrap();
        cache_url.set_query(Some("token=t0k3n"));
        let pull_store = open_test_store(&tmp.path().join("pull-redaction")).await;
        let client = reqwest::Client::new();
        let options = default_pull_options();
        let auth = CacheAuthConfig::default();
        let context = HttpPullContext {
            handle: &pull_store,
            client: &client,
            cache_url: &cache_url,
            options: &options,
            auth: &auth,
        };
        let narinfo = NarInfo::parse_with_store_dir(&narinfo_text, pull_store.store_dir()).unwrap();
        let mut report = empty_pull_report(1);

        let refusal = match ingest_http_nar(&context, &narinfo, "redaction-root", &mut report).await.unwrap() {
            NarIngestion::Refused(refusal) => refusal,
            NarIngestion::Ingested(_) => panic!("a 503 NAR must be refused"),
        };
        let message = refusal.render();

        assert!(message.contains("nar-http-status"), "message: {message}");
        assert!(message.contains(&locator), "message must name the narinfo locator: {message}");
        assert!(!message.contains("s3cret"), "detail must not echo cache credentials: {message}");
        assert!(!message.contains("t0k3n"), "detail must not echo cache query tokens: {message}");
        assert!(!message.contains("user:"), "detail must not echo cache userinfo: {message}");
        assert_eq!(report.skipped_missing_nar_count, 1);
    }

    #[tokio::test]
    async fn http_pull_status_refusal_still_skips_and_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-skip-status")).await;
        let pi = make_signed_pathinfo(&push_store, "skip-status", b"skip status").await;
        let cache_dir = tmp.path().join("cache-skip-status");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(nar_route(&cache_dir, &pi.store_path), HttpResponse::Fixed {
            status_line: "HTTP/1.1 503 Service Unavailable".to_string(),
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: b"pool is full".to_vec(),
        });
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-skip-status")).await;

        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_missing_nar_count, 1);
        assert_eq!(report.skipped_parse_error_count, 0);
        assert!(pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_closure_successful_import_keeps_its_report() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-unchanged")).await;
        let pi = make_signed_pathinfo(&push_store, "unchanged-success", b"payload").await;
        let cache_dir = tmp.path().join("cache-unchanged");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-unchanged")).await;

        let report = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &pi.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();

        assert_eq!(report.pull.imported_count, 1);
        assert_eq!(report.pull.paths.len(), 1);
        assert_eq!(report.pull.paths[0].store_path, pi.store_path.to_string());
        assert_eq!(report.pull.paths[0].nar_size, pi.nar_size);
        assert_eq!(report.pull.skipped_missing_nar_count, 0);
        assert_eq!(report.pull.skipped_parse_error_count, 0);
        assert_eq!(report.reused_complete_count, 0);
        assert!(report.roots_admitted);
    }

    #[tokio::test]
    async fn http_closure_warm_repeat_makes_zero_http_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-warm-skip")).await;
        let child = make_signed_pathinfo(&push_store, "warm-skip-child", b"child-bytes").await;
        let root = make_signed_pathinfo_with_references(&push_store, "warm-skip-root", b"root-bytes", vec![
            child.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-warm-skip");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-warm-skip")).await;

        let cold = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(cold.pull.imported_count, 2);
        assert_eq!(cold.reused_complete_count, 0);
        assert!(cold.roots_admitted);
        let after_cold = server.stats();

        // Warm repeat against the same counting server: ZERO additional HTTP requests.
        let warm = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        let after_warm = server.stats();
        assert_eq!(warm.plan.members.len(), 2);
        assert_eq!(warm.reused_complete_count, 2);
        assert_eq!(warm.pull.imported_count, 0);
        assert_eq!(warm.pull.skipped_already_present_count, 2);
        assert_eq!(warm.pull.total_nar_bytes, 0);
        assert!(warm.roots_admitted);
        assert_eq!(after_warm.request_paths.len(), after_cold.request_paths.len());
        assert_eq!(after_warm.narinfo_requests, after_cold.narinfo_requests);
        assert_eq!(after_warm.nar_requests, after_cold.nar_requests);

        // Even against an unreachable closed loopback port, complete local closure succeeds with 0 HTTP
        // I/O.
        let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = dead_listener.local_addr().unwrap().port();
        drop(dead_listener);
        let dead_url = Url::parse(&format!("http://127.0.0.1:{dead_port}")).unwrap();
        let offline = import_http_cache_closure(
            &pull_store,
            &dead_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(offline.reused_complete_count, 2);
        assert_eq!(offline.pull.imported_count, 0);
        assert_eq!(offline.pull.total_nar_bytes, 0);
        assert!(offline.roots_admitted);
    }

    #[tokio::test]
    async fn http_closure_incomplete_local_closure_does_not_falsely_skip() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-missing-child")).await;
        let child = make_signed_pathinfo(&push_store, "partial-local-child", b"child-data").await;
        let root = make_signed_pathinfo_with_references(&push_store, "partial-local-root", b"root-data", vec![
            child.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-missing-child");
        export_paths_to_cache_dir(&push_store, &[child.clone(), root.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-missing-child")).await;

        // Seed ONLY root (complete in pathinfo + castore + disk), leaving its referenced child absent!
        let seed_report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&root.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        assert_eq!(seed_report.imported_count, 1);
        assert!(pull_store.pathinfo_service().get(*child.store_path.digest()).await.unwrap().is_none());

        // Closure pull MUST NOT skip when a transitive reference is missing locally!
        let report = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.plan.members.len(), 2);
        assert_eq!(report.pull.imported_count, 1);
        assert_eq!(report.reused_complete_count, 1);
        assert!(report.roots_admitted);
        assert!(pull_store.pathinfo_service().get(*child.store_path.digest()).await.unwrap().is_some());
        let child_disk = child.store_path.to_absolute_path_with_prefix(pull_store.output_dir_str());
        assert!(Path::new(&child_disk).exists(), "missing child must be materialized on disk");
    }

    #[tokio::test]
    async fn http_closure_multi_root_batch_deduplicates_and_skips_warm() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-multi-root")).await;
        let shared = make_signed_pathinfo(&push_store, "multi-shared-leaf", b"shared").await;
        let extra = make_signed_pathinfo(&push_store, "multi-extra-leaf", b"extra").await;
        let root_a = make_signed_pathinfo_with_references(&push_store, "multi-root-a", b"root-a", vec![
            shared.store_path.clone(),
        ])
        .await;
        let root_b = make_signed_pathinfo_with_references(&push_store, "multi-root-b", b"root-b", vec![
            shared.store_path.clone(),
            extra.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-multi-root");
        export_paths_to_cache_dir(
            &push_store,
            &[shared.clone(), extra.clone(), root_a.clone(), root_b.clone()],
            &cache_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-multi-root")).await;

        let roots = vec![root_a.store_path.clone(), root_b.store_path.clone()];
        let cold = import_http_cache_closures(
            &pull_store,
            &server.base_url,
            &roots,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(cold.plan.roots.len(), 2);
        assert_eq!(cold.plan.members.len(), 4);
        assert_eq!(cold.pull.imported_count, 4);
        assert_eq!(cold.reused_complete_count, 0);
        assert!(cold.roots_admitted);
        let after_cold = server.stats();
        assert_eq!(after_cold.narinfo_requests, 4);
        assert_eq!(after_cold.nar_requests, 4);

        // Warm repeat of both roots: 0 HTTP requests!
        let warm = import_http_cache_closures(
            &pull_store,
            &server.base_url,
            &roots,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        let after_warm = server.stats();
        assert_eq!(warm.plan.roots.len(), 2);
        assert_eq!(warm.plan.members.len(), 4);
        assert_eq!(warm.reused_complete_count, 4);
        assert_eq!(warm.pull.imported_count, 0);
        assert_eq!(warm.pull.total_nar_bytes, 0);
        assert!(warm.roots_admitted);
        assert_eq!(after_warm.request_paths.len(), after_cold.request_paths.len());
    }

    #[tokio::test]
    async fn http_closure_mixed_batch_reuses_local_root_without_fetching_its_narinfo() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-mixed-batch")).await;
        let shared = make_signed_pathinfo(&push_store, "mixed-shared", b"shared").await;
        let root_a = make_signed_pathinfo_with_references(&push_store, "mixed-root-a", b"root-a", vec![
            shared.store_path.clone(),
        ])
        .await;
        let root_b = make_signed_pathinfo_with_references(&push_store, "mixed-root-b", b"root-b", vec![
            shared.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache-mixed-batch");
        export_paths_to_cache_dir(
            &push_store,
            &[shared.clone(), root_a.clone(), root_b.clone()],
            &cache_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull-mixed-batch")).await;

        // First pull only root_a (+ shared).
        let first = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &root_a.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(first.pull.imported_count, 2);
        let after_first = server.stats();

        // Batch pull [root_a, root_b]: only root_b should be fetched over HTTP!
        let mixed = import_http_cache_closures(
            &pull_store,
            &server.base_url,
            &[root_a.store_path.clone(), root_b.store_path.clone()],
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();
        let after_mixed = server.stats();
        assert_eq!(mixed.plan.members.len(), 3);
        assert_eq!(mixed.pull.imported_count, 1);
        assert_eq!(mixed.reused_complete_count, 2);
        assert!(mixed.roots_admitted);
        assert_eq!(after_mixed.narinfo_requests - after_first.narinfo_requests, 1);
        assert_eq!(after_mixed.nar_requests - after_first.nar_requests, 1);
    }

    #[tokio::test]
    async fn http_pull_skips_already_present_without_narinfo_request() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-present", b"present").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let first_report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        assert_eq!(first_report.imported_count, 1);
        let after_first_stats = server.stats();
        let second_report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        let after_second_stats = server.stats();

        assert_eq!(second_report.imported_count, 0);
        assert_eq!(second_report.skipped_already_present_count, 1);
        assert_eq!(
            after_second_stats.nix_cache_info_requests,
            after_first_stats.nix_cache_info_requests.saturating_add(1)
        );
        assert_eq!(after_first_stats.narinfo_requests, after_second_stats.narinfo_requests);
        assert_eq!(after_first_stats.nar_requests, after_second_stats.nar_requests);
    }

    #[tokio::test]
    async fn http_pull_skips_missing_narinfo_404() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-404", b"missing narinfo").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.remove(&format!("/{}", narinfo_file_name(&pi.store_path)));
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_missing_nar_count, 1);
    }

    #[tokio::test]
    async fn http_pull_maps_narinfo_http_5xx_to_parse_error_count() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-narinfo-500", b"narinfo 500").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::Fixed {
            status_line: "HTTP/1.1 500 Internal Server Error".to_string(),
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: b"boom".to_vec(),
        });
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_parse_error_count, 1);
    }

    #[tokio::test]
    async fn http_pull_maps_narinfo_http_403_to_missing_nar_count() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-narinfo-403", b"narinfo 403").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::Fixed {
            status_line: "HTTP/1.1 403 Forbidden".to_string(),
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: b"forbidden".to_vec(),
        });
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_missing_nar_count, 1);
    }

    #[tokio::test]
    async fn http_pull_maps_other_narinfo_http_statuses_to_parse_error_count() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-narinfo-status", b"narinfo status").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let cases = [
            ("400", "HTTP/1.1 400 Bad Request"),
            ("401", "HTTP/1.1 401 Unauthorized"),
            ("410", "HTTP/1.1 410 Gone"),
        ];

        for (case_name, status_line) in cases {
            let mut routes = cache_routes(&cache_dir);
            routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::Fixed {
                status_line: status_line.to_string(),
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: case_name.as_bytes().to_vec(),
            });
            let server = HttpTestServer::spawn(routes);
            let pull_store = open_test_store(&tmp.path().join(format!("pull-narinfo-{case_name}"))).await;
            let report = import_paths_from_http_cache(
                &pull_store,
                &server.base_url,
                std::slice::from_ref(&pi.store_path),
                &default_pull_options(),
            )
            .await
            .unwrap();

            assert_eq!(report.imported_count, 0, "case={case_name}");
            assert_eq!(report.skipped_parse_error_count, 1, "case={case_name}");
        }
    }

    #[tokio::test]
    async fn http_pull_rejects_malformed_narinfo_text() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-bad-narinfo", b"bad narinfo").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(
            format!("/{}", narinfo_file_name(&pi.store_path)),
            HttpResponse::ok_text("not a narinfo document\n".to_string()),
        );
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_parse_error_count, 1);
    }

    #[tokio::test]
    async fn http_pull_rejects_untrusted_signature() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-untrusted", b"signed").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));

        let other_secret = ed25519_dalek::SigningKey::from_bytes(&[99u8; 32]);
        let other_public = ed25519_dalek::VerifyingKey::from(&other_secret);
        let other_key = VerifyingKey::new("other-key-1".to_string(), other_public);
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &PullOptions {
                trust_unsigned: false,
                trusted_public_keys: vec![other_key],
            },
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_untrusted_count, 1);
        assert_eq!(server.stats().nar_requests, 0);
    }

    #[tokio::test]
    async fn http_pull_rejects_absolute_nar_url_without_download() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-absolute-url", b"ssrf").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        let narinfo_path = format!("/{}", narinfo_file_name(&pi.store_path));
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        routes.insert(
            narinfo_path,
            HttpResponse::ok_text(replace_narinfo_field(&narinfo_text, "URL", "https://evil.example.com/out.nar")),
        );
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_parse_error_count, 1);
        assert_eq!(server.stats().nar_requests, 0);
    }

    #[tokio::test]
    async fn http_pull_accepts_unknown_key_signature_when_trust_unsigned() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-unknown-key-ok", b"unknown key").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &PullOptions {
                trust_unsigned: true,
                trusted_public_keys: vec![],
            },
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
    }

    #[tokio::test]
    async fn http_pull_rejects_unsigned_when_trust_unsigned_is_false() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let mut pi = make_signed_pathinfo(&push_store, "http-unsigned-reject", b"unsigned reject").await;
        pi.signatures.clear();
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: true,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));

        let pull_store = open_test_store(&tmp.path().join("pull-reject-unsigned")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_untrusted_count, 1);
        assert_eq!(server.stats().nar_requests, 0);
    }

    #[tokio::test]
    async fn http_pull_accepts_unsigned_when_trust_unsigned() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let mut pi = make_signed_pathinfo(&push_store, "http-unsigned", b"unsigned").await;
        pi.signatures.clear();
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: true,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &PullOptions {
                trust_unsigned: true,
                trusted_public_keys: vec![],
            },
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
    }

    #[tokio::test]
    async fn http_pull_missing_and_malformed_nix_cache_info_both_proceed() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-cache-info", b"cache-info").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let mut missing_routes = cache_routes(&cache_dir);
        missing_routes.remove(&format!("/{NIX_CACHE_INFO_FILE_NAME}"));
        let missing_server = HttpTestServer::spawn(missing_routes);
        let missing_store = open_test_store(&tmp.path().join("pull-missing")).await;
        let missing_report = import_paths_from_http_cache(
            &missing_store,
            &missing_server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        assert_eq!(missing_report.imported_count, 1);

        let mut malformed_routes = cache_routes(&cache_dir);
        malformed_routes.insert(
            format!("/{NIX_CACHE_INFO_FILE_NAME}"),
            HttpResponse::ok_text("WantMassQuery: 1\nPriority: 30\n".to_string()),
        );
        let malformed_server = HttpTestServer::spawn(malformed_routes);
        let malformed_store = open_test_store(&tmp.path().join("pull-malformed")).await;
        let malformed_report = import_paths_from_http_cache(
            &malformed_store,
            &malformed_server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        assert_eq!(malformed_report.imported_count, 1);
    }

    #[tokio::test]
    async fn http_pull_store_dir_mismatch_is_hard_error_before_narinfo_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-store-dir", b"dir mismatch").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(
            format!("/{NIX_CACHE_INFO_FILE_NAME}"),
            HttpResponse::ok_text("StoreDir: /crunch/store\nWantMassQuery: 1\nPriority: 30\n".to_string()),
        );
        let server = HttpTestServer::spawn(routes);

        let state_dir = tmp.path().join("pull-state");
        let output_dir = tmp.path().join("pull-output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        let pull_store = StoreHandle::open(StoreConfig {
            backend: crate::StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
        })
        .await
        .unwrap();

        let error = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap_err();
        let stats = server.stats();

        assert!(error.to_string().contains("uses StoreDir /crunch/store"));
        assert_eq!(stats.narinfo_requests, 0);
    }

    #[tokio::test]
    async fn http_pull_handles_compressed_xz_nar() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-xz", b"compressed nar").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let original_nar_path = cache_dir.join("nar").join(format!("{nar_hash_b32}.nar"));
        let compressed_nar = compress_xz(&std::fs::read(&original_nar_path).unwrap());
        let compressed_name = format!("{nar_hash_b32}.nar.xz");
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/nar/{compressed_name}"), HttpResponse::ok_bytes(compressed_nar.clone()));
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        let narinfo_text = replace_narinfo_field(&narinfo_text, "URL", &format!("nar/{compressed_name}"));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "Compression", "xz");
        let narinfo_text =
            replace_narinfo_field(&narinfo_text, "FileHash", &format!("sha256:{}", nix_base32_sha256(&compressed_nar)));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "FileSize", &compressed_nar.len().to_string());
        routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(narinfo_text));
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
    }

    #[tokio::test]
    async fn http_pull_does_not_recurse_into_missing_references() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let referenced = make_signed_pathinfo(&push_store, "http-ref", b"ref").await;
        let root = make_signed_pathinfo_with_references(&push_store, "http-root", b"root", vec![
            referenced.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&root.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        let imported_pi = pull_store
            .pathinfo_service()
            .get(*root.store_path.digest())
            .await
            .unwrap()
            .expect("imported root must exist");

        assert_eq!(report.imported_count, 1);
        assert_eq!(imported_pi.references, vec![referenced.store_path.clone()]);
        assert_eq!(server.stats().narinfo_requests, 1);
    }

    #[tokio::test]
    async fn http_pull_parses_references_with_local_store_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = "/crunch/store";
        let push_store = open_test_store_with_store_dir(&tmp.path().join("push"), store_dir).await;
        let referenced = make_signed_pathinfo(&push_store, "http-ref-prefix", b"ref").await;
        let root = make_signed_pathinfo_with_references(&push_store, "http-root-prefix", b"root", vec![
            referenced.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));

        let pull_store = open_test_store_with_store_dir(&tmp.path().join("pull"), store_dir).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&root.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        let imported_pi = pull_store
            .pathinfo_service()
            .get(*root.store_path.digest())
            .await
            .unwrap()
            .expect("imported root must exist");

        assert_eq!(report.imported_count, 1);
        assert_eq!(imported_pi.references, vec![referenced.store_path.clone()]);
        assert_eq!(
            imported_pi.references[0].to_absolute_path_with_prefix(store_dir),
            referenced.store_path.to_absolute_path_with_prefix(store_dir)
        );
    }

    #[tokio::test]
    async fn http_pull_rejects_malformed_or_wrong_prefix_references_before_persistence() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = "/crunch/store";
        let push_store = open_test_store_with_store_dir(&tmp.path().join("push"), store_dir).await;
        let referenced = make_signed_pathinfo(&push_store, "http-ref-invalid", b"ref").await;
        let root = make_signed_pathinfo_with_references(&push_store, "http-root-invalid", b"root", vec![
            referenced.store_path.clone(),
        ])
        .await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&root), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let narinfo_text = read_narinfo_text(&cache_dir, &root.store_path);
        let cases = [
            ("malformed", "not-a-store-path".to_string()),
            ("absolute-local-prefix", format!("{store_dir}/{}", referenced.store_path)),
            ("wrong-prefix", format!("/nix/store/{}", referenced.store_path)),
        ];

        for (case_name, invalid_references) in cases {
            let mut routes = cache_routes(&cache_dir);
            routes.insert(
                format!("/{}", narinfo_file_name(&root.store_path)),
                HttpResponse::ok_text(replace_narinfo_field(&narinfo_text, "References", &invalid_references)),
            );
            let server = HttpTestServer::spawn(routes);
            let pull_store =
                open_test_store_with_store_dir(&tmp.path().join(format!("pull-{case_name}")), store_dir).await;
            let report = import_paths_from_http_cache(
                &pull_store,
                &server.base_url,
                std::slice::from_ref(&root.store_path),
                &PullOptions {
                    trust_unsigned: true,
                    trusted_public_keys: vec![],
                },
            )
            .await
            .unwrap();
            let imported_pi = pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap();

            assert_eq!(report.imported_count, 0, "case={case_name}");
            assert_eq!(report.skipped_parse_error_count, 1, "case={case_name}");
            assert_eq!(report.skipped_store_dir_mismatch_count, 0, "case={case_name}");
            assert!(imported_pi.is_none(), "case={case_name}");
        }
    }

    #[tokio::test]
    async fn http_pull_network_failure_continues_for_remaining_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let ok_pi = make_signed_pathinfo(&push_store, "http-ok", b"ok").await;
        let drop_pi = make_signed_pathinfo(&push_store, "http-drop", b"drop").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[ok_pi.clone(), drop_pi.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let drop_nar_route = format!("/nar/{}.nar", nixbase32::encode(&drop_pi.nar_sha256));
        let mut routes = cache_routes(&cache_dir);
        routes.insert(drop_nar_route, HttpResponse::DropConnection);
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let requested_paths = vec![ok_pi.store_path.clone(), drop_pi.store_path.clone()];
        let report =
            import_paths_from_http_cache(&pull_store, &server.base_url, &requested_paths, &default_pull_options())
                .await
                .unwrap();

        assert_eq!(report.imported_count, 1);
        assert_eq!(report.skipped_parse_error_count, 1);
    }

    #[tokio::test]
    async fn http_pull_nix_cache_info_client_error_warning_proceeds() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-cache-info-client-error", b"client error").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let cases = [("401", "HTTP/1.1 401 Unauthorized"), ("410", "HTTP/1.1 410 Gone")];

        for (case_name, status_line) in cases {
            let mut routes = cache_routes(&cache_dir);
            routes.insert(format!("/{NIX_CACHE_INFO_FILE_NAME}"), HttpResponse::Fixed {
                status_line: status_line.to_string(),
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: case_name.as_bytes().to_vec(),
            });
            let server = HttpTestServer::spawn(routes);
            let pull_store = open_test_store(&tmp.path().join(format!("pull-cache-info-{case_name}"))).await;
            let report = import_paths_from_http_cache(
                &pull_store,
                &server.base_url,
                std::slice::from_ref(&pi.store_path),
                &default_pull_options(),
            )
            .await
            .unwrap();

            assert_eq!(report.imported_count, 1, "case={case_name}");
        }
    }

    #[tokio::test]
    async fn http_pull_nix_cache_info_redirect_rejection_warns_and_proceeds() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-cache-info-redirect", b"redirected cache info").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/{NIX_CACHE_INFO_FILE_NAME}"), HttpResponse::redirect("/elsewhere"));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
    }

    #[tokio::test]
    async fn http_pull_maps_nar_http_failure_to_missing_nar_count() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-nar-500", b"nar 500").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_route = format!("/nar/{}.nar", nixbase32::encode(&pi.nar_sha256));
        let mut routes = cache_routes(&cache_dir);
        routes.insert(nar_route, HttpResponse::Fixed {
            status_line: "HTTP/1.1 500 Internal Server Error".to_string(),
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: b"boom".to_vec(),
        });
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_missing_nar_count, 1);
    }

    #[tokio::test]
    async fn http_pull_maps_other_nar_http_statuses_to_missing_nar_count() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-nar-status", b"nar status").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_route = format!("/nar/{}.nar", nixbase32::encode(&pi.nar_sha256));
        let cases = [
            ("401", "HTTP/1.1 401 Unauthorized"),
            ("403", "HTTP/1.1 403 Forbidden"),
            ("410", "HTTP/1.1 410 Gone"),
        ];

        for (case_name, status_line) in cases {
            let mut routes = cache_routes(&cache_dir);
            routes.insert(nar_route.clone(), HttpResponse::Fixed {
                status_line: status_line.to_string(),
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: case_name.as_bytes().to_vec(),
            });
            let server = HttpTestServer::spawn(routes);
            let pull_store = open_test_store(&tmp.path().join(format!("pull-nar-{case_name}"))).await;
            let report = import_paths_from_http_cache(
                &pull_store,
                &server.base_url,
                std::slice::from_ref(&pi.store_path),
                &default_pull_options(),
            )
            .await
            .unwrap();

            assert_eq!(report.imported_count, 0, "case={case_name}");
            assert_eq!(report.skipped_missing_nar_count, 1, "case={case_name}");
        }
    }

    #[tokio::test]
    async fn http_pull_blocks_cross_scheme_redirects() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-redirect", b"redirect").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_route = format!("/nar/{}.nar", nixbase32::encode(&pi.nar_sha256));
        let mut routes = cache_routes(&cache_dir);
        routes.insert(nar_route, HttpResponse::redirect("file:///tmp/evil.nar"));
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_parse_error_count, 1);
    }

    #[tokio::test]
    async fn http_pull_handles_gzip_bzip2_and_zstd_nar() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-multi-codec", b"multi codec").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let original_nar_path = cache_dir.join("nar").join(format!("{nar_hash_b32}.nar"));
        let original_nar = std::fs::read(&original_nar_path).unwrap();
        type CodecCase = (&'static str, fn(&[u8]) -> Vec<u8>);
        let cases: [CodecCase; 3] = [
            ("gzip", compress_gzip),
            ("bzip2", compress_bzip2),
            ("zstd", compress_zstd),
        ];

        for (compression, encode) in cases {
            let compressed_nar = encode(&original_nar);
            let compressed_name = format!("{nar_hash_b32}.nar.{compression}");
            let mut routes = cache_routes(&cache_dir);
            routes.insert(format!("/nar/{compressed_name}"), HttpResponse::ok_bytes(compressed_nar.clone()));
            let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
            let narinfo_text = replace_narinfo_field(&narinfo_text, "URL", &format!("nar/{compressed_name}"));
            let narinfo_text = replace_narinfo_field(&narinfo_text, "Compression", compression);
            let narinfo_text = replace_narinfo_field(
                &narinfo_text,
                "FileHash",
                &format!("sha256:{}", nix_base32_sha256(&compressed_nar)),
            );
            let narinfo_text = replace_narinfo_field(&narinfo_text, "FileSize", &compressed_nar.len().to_string());
            routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(narinfo_text));
            let server = HttpTestServer::spawn(routes);
            let pull_store = open_test_store(&tmp.path().join(format!("pull-{compression}"))).await;
            let report = import_paths_from_http_cache(
                &pull_store,
                &server.base_url,
                std::slice::from_ref(&pi.store_path),
                &default_pull_options(),
            )
            .await
            .unwrap();
            assert_eq!(report.imported_count, 1, "compression={compression}");
        }
    }

    #[tokio::test]
    async fn http_pull_consumes_all_zstd_frames() {
        // r[verify cache_substitution.transport_normalization]
        const ZSTD_FRAME_COUNT: usize = 2;

        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-zstd-frames")).await;
        let pi = make_signed_pathinfo(&push_store, "http-zstd-frames", b"zstd frames").await;
        let cache_dir = tmp.path().join("cache-zstd-frames");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let original_nar = std::fs::read(cache_dir.join("nar").join(format!("{nar_hash_b32}.nar"))).unwrap();
        let split_index = original_nar.len().checked_div(ZSTD_FRAME_COUNT).unwrap();
        let mut compressed_nar = compress_zstd(&original_nar[..split_index]);
        compressed_nar.extend_from_slice(&compress_zstd(&original_nar[split_index..]));
        let compressed_name = format!("{nar_hash_b32}.nar.zstd");
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/nar/{compressed_name}"), HttpResponse::ok_bytes(compressed_nar.clone()));
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        let narinfo_text = replace_narinfo_field(&narinfo_text, "URL", &format!("nar/{compressed_name}"));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "Compression", "zstd");
        let narinfo_text =
            replace_narinfo_field(&narinfo_text, "FileHash", &format!("sha256:{}", nix_base32_sha256(&compressed_nar)));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "FileSize", &compressed_nar.len().to_string());
        routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(narinfo_text));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-zstd-frames")).await;

        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
        assert!(pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn http_pull_rejects_truncated_later_zstd_frame_without_pathinfo() {
        // r[verify cache_substitution.transport_normalization]
        const ZSTD_FRAME_COUNT: usize = 2;

        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-zstd-truncated")).await;
        let pi = make_signed_pathinfo(&push_store, "http-zstd-truncated", b"zstd truncated").await;
        let cache_dir = tmp.path().join("cache-zstd-truncated");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let original_nar = std::fs::read(cache_dir.join("nar").join(format!("{nar_hash_b32}.nar"))).unwrap();
        let split_index = original_nar.len().checked_div(ZSTD_FRAME_COUNT).unwrap();
        let mut compressed_nar = compress_zstd(&original_nar[..split_index]);
        let second_frame = compress_zstd(&original_nar[split_index..]);
        let truncated_length = second_frame.len().checked_div(ZSTD_FRAME_COUNT).unwrap();
        compressed_nar.extend_from_slice(&second_frame[..truncated_length]);
        let compressed_name = format!("{nar_hash_b32}.nar.zstd");
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/nar/{compressed_name}"), HttpResponse::ok_bytes(compressed_nar.clone()));
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        let narinfo_text = replace_narinfo_field(&narinfo_text, "URL", &format!("nar/{compressed_name}"));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "Compression", "zstd");
        let narinfo_text =
            replace_narinfo_field(&narinfo_text, "FileHash", &format!("sha256:{}", nix_base32_sha256(&compressed_nar)));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "FileSize", &compressed_nar.len().to_string());
        routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(narinfo_text));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-zstd-truncated")).await;

        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_hash_mismatch_count, 1);
        assert!(pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_pull_rejects_malformed_zstd_without_pathinfo() {
        // r[verify cache_substitution.transport_normalization]
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-zstd-malformed")).await;
        let pi = make_signed_pathinfo(&push_store, "http-zstd-malformed", b"zstd malformed").await;
        let cache_dir = tmp.path().join("cache-zstd-malformed");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let malformed_nar = b"not-a-zstd-frame".to_vec();
        let compressed_name = format!("{nar_hash_b32}.nar.zstd");
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/nar/{compressed_name}"), HttpResponse::ok_bytes(malformed_nar.clone()));
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        let narinfo_text = replace_narinfo_field(&narinfo_text, "URL", &format!("nar/{compressed_name}"));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "Compression", "zstd");
        let narinfo_text =
            replace_narinfo_field(&narinfo_text, "FileHash", &format!("sha256:{}", nix_base32_sha256(&malformed_nar)));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "FileSize", &malformed_nar.len().to_string());
        routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(narinfo_text));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-zstd-malformed")).await;

        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_hash_mismatch_count, 1);
        assert!(pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_pull_rejects_decoded_zstd_bytes_beyond_nar_limit() {
        // r[verify cache_substitution.transport_normalization]
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push-zstd-over-limit")).await;
        let pi = make_signed_pathinfo(&push_store, "http-zstd-over-limit", b"zstd over limit").await;
        let cache_dir = tmp.path().join("cache-zstd-over-limit");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let original_nar = std::fs::read(cache_dir.join("nar").join(format!("{nar_hash_b32}.nar"))).unwrap();
        let mut compressed_nar = compress_zstd(&original_nar);
        compressed_nar.extend_from_slice(&compress_zstd(b"extra"));
        let compressed_name = format!("{nar_hash_b32}.nar.zstd");
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/nar/{compressed_name}"), HttpResponse::ok_bytes(compressed_nar.clone()));
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        let narinfo_text = replace_narinfo_field(&narinfo_text, "URL", &format!("nar/{compressed_name}"));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "Compression", "zstd");
        let narinfo_text =
            replace_narinfo_field(&narinfo_text, "FileHash", &format!("sha256:{}", nix_base32_sha256(&compressed_nar)));
        let narinfo_text = replace_narinfo_field(&narinfo_text, "FileSize", &compressed_nar.len().to_string());
        routes.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(narinfo_text));
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull-zstd-over-limit")).await;

        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_hash_mismatch_count, 1);
        assert!(pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn http_pull_continues_after_narinfo_fetch_transport_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let ok_pi = make_signed_pathinfo(&push_store, "http-narinfo-ok", b"ok").await;
        let drop_pi = make_signed_pathinfo(&push_store, "http-narinfo-drop", b"drop").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, &[ok_pi.clone(), drop_pi.clone()], &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        routes.insert(format!("/{}", narinfo_file_name(&drop_pi.store_path)), HttpResponse::DropConnection);
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let requested_paths = vec![ok_pi.store_path.clone(), drop_pi.store_path.clone()];
        let report =
            import_paths_from_http_cache(&pull_store, &server.base_url, &requested_paths, &default_pull_options())
                .await
                .unwrap();

        assert_eq!(report.imported_count, 1);
        assert_eq!(report.skipped_parse_error_count, 1);
    }

    #[tokio::test]
    async fn http_pull_keeps_path_prefixed_cache_urls_stable() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-prefixed-base", b"prefixed").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut prefixed_routes = BTreeMap::new();
        for (route, response) in cache_routes(&cache_dir) {
            prefixed_routes.insert(format!("/cache{}", route), response);
        }
        let server = HttpTestServer::spawn(prefixed_routes);
        let base_cases = [
            format!("{}{}", server.base_url, "cache"),
            format!("{}{}", server.base_url, "cache/"),
            format!("{}{}", server.base_url, "cache?ignored=1#fragment"),
            format!("{}{}", server.base_url, "cache/?ignored=1#fragment"),
        ];

        for (index, base_case) in base_cases.iter().enumerate() {
            let pull_store = open_test_store(&tmp.path().join(format!("pull-prefix-{index}"))).await;
            let cache_url = Url::parse(base_case).unwrap();
            let report = import_paths_from_http_cache(
                &pull_store,
                &cache_url,
                std::slice::from_ref(&pi.store_path),
                &default_pull_options(),
            )
            .await
            .unwrap();
            assert_eq!(report.imported_count, 1, "base_case={base_case}");
        }
    }

    #[tokio::test]
    async fn http_pull_rejects_narinfo_store_path_prefix_mismatch_after_matching_preflight() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = "/crunch/store";
        let push_store = open_test_store_with_store_dir(&tmp.path().join("push"), store_dir).await;
        let pi = make_signed_pathinfo(&push_store, "http-prefix-mismatch", b"prefix mismatch").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut routes = cache_routes(&cache_dir);
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        routes.insert(
            format!("/{}", narinfo_file_name(&pi.store_path)),
            HttpResponse::ok_text(replace_narinfo_field(
                &narinfo_text,
                "StorePath",
                &format!("/nix/store/{}", pi.store_path),
            )),
        );
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store_with_store_dir(&tmp.path().join("pull"), store_dir).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_store_dir_mismatch_count, 1);
        assert_eq!(server.stats().nar_requests, 0);
    }

    #[tokio::test]
    async fn http_pull_rejects_cache_base_url_userinfo() {
        let tmp = tempfile::tempdir().unwrap();
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let cache_url = Url::parse("http://user@cache.example.com/cache").unwrap();
        let requested_path = StorePath::from_name_and_digest_fixed("userinfo", [7u8; 20]).unwrap();
        let error = import_paths_from_http_cache(
            &pull_store,
            &cache_url,
            std::slice::from_ref(&requested_path),
            &default_pull_options(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("must not include URL credentials"));
    }

    #[test]
    fn validate_http_cache_url_allows_https_and_private_lan_http_and_rejects_public_or_wildcard_http() {
        for allowed in [
            "https://cache.nixos.org",
            "https://cache.nixos.org/",
            "http://192.168.1.239:5000",
            "http://192.168.1.239:5000/",
            "http://10.0.0.5:5000/",
            "http://172.16.0.5:5000/",
            "http://100.64.0.10:5000/",
            "http://127.0.0.1:5000/",
            "http://[::1]:5000/",
        ] {
            let url = Url::parse(allowed).unwrap();
            assert!(validate_http_cache_url(&url).is_ok(), "unexpectedly rejected {allowed}");
        }
        for rejected in [
            "http://0.0.0.0:5000/",
            "https://0.0.0.0/",
            "http://[::]:5000/",
            "https://[::]/",
            "http://cache.nixos.org/",
            "http://8.8.8.8:5000/",
            "http://169.254.1.1:5000/",
            "ftp://cache.nixos.org/",
        ] {
            let url = Url::parse(rejected).unwrap();
            assert!(validate_http_cache_url(&url).is_err(), "unexpectedly accepted {rejected}");
        }
    }

    #[tokio::test]
    async fn http_pull_detects_store_path_mismatch_and_client_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-mismatch", b"mismatch").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let digest_text = nixbase32::encode(pi.store_path.digest());
        let mismatched_store_path = format!("/nix/store/{digest_text}-other-name");
        let mut routes = cache_routes(&cache_dir);
        let narinfo_text = read_narinfo_text(&cache_dir, &pi.store_path);
        routes.insert(
            format!("/{}", narinfo_file_name(&pi.store_path)),
            HttpResponse::ok_text(replace_narinfo_field(&narinfo_text, "StorePath", &mismatched_store_path)),
        );
        let server = HttpTestServer::spawn(routes);
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &PullOptions {
                trust_unsigned: true,
                trusted_public_keys: vec![],
            },
        )
        .await
        .unwrap();
        let config = http_pull_client_config();
        let stats = server.stats();

        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_parse_error_count, 1);
        assert_eq!(config.connect_timeout_secs, HTTP_PULL_CONNECT_TIMEOUT_SECS);
        assert_eq!(config.read_timeout_secs, HTTP_PULL_READ_TIMEOUT_SECS);
        assert_eq!(config.max_redirect_hops, HTTP_PULL_MAX_REDIRECT_HOPS);
        assert_eq!(stats.last_user_agent, Some(http_pull_user_agent()));
    }

    #[tokio::test]
    async fn http_pull_pathinfo_persistence_failure_is_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-put-fail", b"put fail").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let state_dir = tmp.path().join("pull-state");
        let output_dir = tmp.path().join("pull-output");
        std::fs::create_dir_all(&output_dir).unwrap();
        let pull_store = test_service_backed_store(
            &state_dir,
            output_dir.display().to_string(),
            "/nix/store",
            Arc::new(PutFailingPathInfoService {
                inner: default_test_pathinfo_service(),
                detail: "injected pathinfo put failure".to_string(),
            }) as Arc<dyn PathInfoService>,
        );

        let error = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap_err();
        let imported_path = pi.store_path.to_absolute_path_with_prefix(pull_store.output_dir_str());

        assert!(error.to_string().contains("persisting imported PathInfo"));
        assert!(error.to_string().contains("injected pathinfo put failure"));
        assert!(!std::path::Path::new(&imported_path).exists());
    }

    #[tokio::test]
    async fn http_pull_export_failure_after_persistence_is_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "http-export-fail", b"export fail").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let state_dir = tmp.path().join("pull-state");
        let output_root = tmp.path().join("not-a-directory");
        std::fs::write(&output_root, b"file blocks export path").unwrap();
        let pull_store = test_service_backed_store(
            &state_dir,
            output_root.display().to_string(),
            "/nix/store",
            default_test_pathinfo_service(),
        );

        let error = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap_err();
        let imported_pi = pull_store
            .pathinfo_service()
            .get(*pi.store_path.digest())
            .await
            .unwrap()
            .expect("PathInfo must persist before export fails");
        let imported_path = pi.store_path.to_absolute_path_with_prefix(pull_store.output_dir_str());

        assert!(matches!(error, Error::Export(_)));
        assert_eq!(imported_pi.store_path, pi.store_path);
        assert!(!std::path::Path::new(&imported_path).exists());
    }

    #[tokio::test]
    async fn pull_nonexistent_source_returns_error() {
        let tmp = tempfile::tempdir().unwrap();
        let store = open_test_store(&tmp.path().join("store")).await;

        let result =
            import_paths_from_cache_dir(&store, &tmp.path().join("nonexistent"), None, &default_pull_options()).await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("does not exist"), "error: {err}");
    }

    async fn build_directory_nar_bytes(handle: &StoreHandle, files: &[(&str, &[u8], bool)]) -> (Vec<u8>, [u8; 32]) {
        let mut dir = Directory::new();
        for (name, content, executable) in files {
            let mut writer = handle.blob_service().open_write().await;
            writer.write_all(content).await.unwrap();
            let digest = writer.close().await.unwrap();
            dir.add(snix_castore::PathComponent::try_from(*name).unwrap(), Node::File {
                digest,
                size: content.len() as u64,
                executable: *executable,
            })
            .unwrap();
        }
        let dir_size = dir.size();
        let dir_digest = handle.directory_service().put(dir).await.unwrap();
        let root_node = Node::Directory {
            digest: dir_digest,
            size: dir_size,
        };
        let nar_bytes = render_nar_bytes(handle, &root_node).await;
        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar_bytes).into()
        };
        (nar_bytes, nar_sha256)
    }

    #[tokio::test]
    async fn import_verified_catalog_nars_ingests_scans_references_materializes_and_skips_repeat() {
        let tmp = tempfile::tempdir().unwrap();
        let builder_store = open_test_store(&tmp.path().join("builder")).await;
        let target_store = open_test_store(&tmp.path().join("target")).await;

        // Pre-populate an existing path in target_store so reference scanning discovers existing store
        // paths.
        let existing_pi = make_signed_pathinfo(&target_store, "existing-dep-1.0", b"existing dep payload").await;
        target_store.pathinfo_service().put(existing_pi.clone()).await.unwrap();
        let existing_abs = existing_pi.store_path.to_absolute_path_with_prefix(target_store.output_dir_str());
        assert!(!Path::new(&existing_abs).exists());
        let existing_logical = existing_pi.store_path.to_absolute_path_with_prefix(target_store.store_dir());

        let lib_sp = StorePath::<String>::from_name_and_digest_fixed("catalog-lib-1.0", [0x11; 20]).unwrap();
        let app_sp = StorePath::<String>::from_name_and_digest_fixed("catalog-app-1.0", [0x22; 20]).unwrap();
        let unknown_sp = StorePath::<String>::from_name_and_digest_fixed("unknown-ghost-9.9", [0x33; 20]).unwrap();
        let lib_logical = lib_sp.to_absolute_path_with_prefix(target_store.store_dir());
        let app_logical = app_sp.to_absolute_path_with_prefix(target_store.store_dir());
        let unknown_logical = unknown_sp.to_absolute_path_with_prefix(target_store.store_dir());

        let (lib_nar, lib_sha256) =
            build_directory_nar_bytes(&builder_store, &[("lib.txt", b"hello lib\n", false)]).await;
        let app_script = format!(
            "#!/bin/sh\necho {lib_logical}/lib.txt\necho {existing_logical}\necho {app_logical}/run\necho {unknown_logical}\n"
        );
        let (app_nar, app_sha256) =
            build_directory_nar_bytes(&builder_store, &[("run", app_script.as_bytes(), true)]).await;

        let nar_dir = tmp.path().join("nars");
        std::fs::create_dir_all(&nar_dir).unwrap();
        let lib_nar_file = nar_dir.join(lib_sp.to_string());
        let app_nar_file = nar_dir.join(app_sp.to_string());
        std::fs::write(&lib_nar_file, &lib_nar).unwrap();
        std::fs::write(&app_nar_file, &app_nar).unwrap();

        let lib_b3 = blake3::hash(&lib_nar).to_hex().to_string();
        let app_b3 = blake3::hash(&app_nar).to_hex().to_string();
        let lib_sri = NixHash::Sha256(lib_sha256).to_sri_string();
        let app_sri = NixHash::Sha256(app_sha256).to_sri_string();

        let items = vec![
            CatalogNarImportItem {
                store_path: app_logical.clone(),
                nar_file: app_nar_file.clone(),
                expected_blake3_hex: app_b3.clone(),
                expected_nar_hash_sri: Some(app_sri.clone()),
                candidate_store_paths: vec![],
            },
            CatalogNarImportItem {
                store_path: lib_logical.clone(),
                nar_file: lib_nar_file.clone(),
                expected_blake3_hex: lib_b3.clone(),
                expected_nar_hash_sri: Some(lib_sri.clone()),
                candidate_store_paths: vec![],
            },
        ];

        let report = import_verified_catalog_nars(&target_store, &items).await.unwrap();
        assert_eq!(report.imported_count, 2);
        assert_eq!(report.skipped_already_present_count, 0);
        assert_eq!(report.total_nar_bytes, (lib_nar.len() + app_nar.len()) as u64);
        let mut expected_paths = vec![lib_logical.clone(), app_logical.clone()];
        expected_paths.sort();
        assert_eq!(report.imported_store_paths, expected_paths);

        // Verify PathInfo persisted in redb with verified SHA-256, size, and scanned references.
        let lib_pi = target_store.pathinfo_service().get(*lib_sp.digest()).await.unwrap().expect("lib PathInfo");
        assert_eq!(lib_pi.nar_sha256, lib_sha256);
        assert_eq!(lib_pi.nar_size, lib_nar.len() as u64);
        assert!(lib_pi.references.is_empty(), "leaf lib has no references");

        let app_pi = target_store.pathinfo_service().get(*app_sp.digest()).await.unwrap().expect("app PathInfo");
        assert_eq!(app_pi.nar_sha256, app_sha256);
        assert_eq!(app_pi.nar_size, app_nar.len() as u64);
        let app_ref_strings: Vec<String> = app_pi.references.iter().map(ToString::to_string).collect();
        let mut expected_refs = vec![
            existing_pi.store_path.to_string(),
            lib_sp.to_string(),
            app_sp.to_string(),
        ];
        expected_refs.sort();
        assert_eq!(app_ref_strings, expected_refs, "must capture existing + catalog + self refs and ignore unknown");

        // Verify files materialized on disk with exact contents.
        let lib_disk = Path::new(target_store.output_dir_str()).join(lib_sp.to_string()).join("lib.txt");
        let app_disk = Path::new(target_store.output_dir_str()).join(app_sp.to_string()).join("run");
        assert_eq!(std::fs::read(&lib_disk).unwrap(), b"hello lib\n");
        assert_eq!(std::fs::read(&app_disk).unwrap(), app_script.as_bytes());

        // Second run must report skipped_already_present_count without re-importing.
        let second = import_verified_catalog_nars(&target_store, &items).await.unwrap();
        assert_eq!(second.imported_count, 0);
        assert_eq!(second.skipped_already_present_count, 2);
        assert_eq!(second.total_nar_bytes, 0);
        assert!(second.imported_store_paths.is_empty());
    }

    #[tokio::test]
    async fn import_verified_catalog_nars_fails_closed_on_wrong_sri_and_corrupt_nar() {
        let tmp = tempfile::tempdir().unwrap();
        let builder_store = open_test_store(&tmp.path().join("builder")).await;
        let target_store = open_test_store(&tmp.path().join("target")).await;

        let good_sp = StorePath::<String>::from_name_and_digest_fixed("good-pkg-1.0", [0x44; 20]).unwrap();
        let bad_sp = StorePath::<String>::from_name_and_digest_fixed("bad-pkg-1.0", [0x55; 20]).unwrap();
        let good_logical = good_sp.to_absolute_path_with_prefix(target_store.store_dir());
        let bad_logical = bad_sp.to_absolute_path_with_prefix(target_store.store_dir());

        let (good_nar, good_sha256) = build_directory_nar_bytes(&builder_store, &[("ok.txt", b"ok", false)]).await;
        let (bad_nar, _) = build_directory_nar_bytes(&builder_store, &[("bad.txt", b"bad", false)]).await;

        let nar_dir = tmp.path().join("nars");
        std::fs::create_dir_all(&nar_dir).unwrap();
        let good_file = nar_dir.join("good.nar");
        let bad_file = nar_dir.join("bad.nar");
        let corrupt_file = nar_dir.join("corrupt.nar");
        std::fs::write(&good_file, &good_nar).unwrap();
        std::fs::write(&bad_file, &bad_nar).unwrap();
        let corrupt_bytes = b"this is definitely not a nix-archive-1 stream";
        std::fs::write(&corrupt_file, corrupt_bytes).unwrap();

        let wrong_sri = NixHash::Sha256([0xAA; 32]).to_sri_string();
        let good_item = CatalogNarImportItem {
            store_path: good_logical.clone(),
            nar_file: good_file.clone(),
            expected_blake3_hex: blake3::hash(&good_nar).to_hex().to_string(),
            expected_nar_hash_sri: Some(NixHash::Sha256(good_sha256).to_sri_string()),
            candidate_store_paths: vec![],
        };

        // Case 1: wrong SRI sha256 on item 2 must abort entire batch before persisting item 1.
        let wrong_sri_item = CatalogNarImportItem {
            store_path: bad_logical.clone(),
            nar_file: bad_file.clone(),
            expected_blake3_hex: blake3::hash(&bad_nar).to_hex().to_string(),
            expected_nar_hash_sri: Some(wrong_sri),
            candidate_store_paths: vec![],
        };
        let err = import_verified_catalog_nars(&target_store, &[good_item.clone(), wrong_sri_item]).await.unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "unexpected error: {err}");
        assert!(target_store.pathinfo_service().get(*good_sp.digest()).await.unwrap().is_none());
        assert!(target_store.pathinfo_service().get(*bad_sp.digest()).await.unwrap().is_none());
        assert!(!Path::new(target_store.output_dir_str()).join(good_sp.to_string()).exists());
        assert!(!Path::new(target_store.output_dir_str()).join(bad_sp.to_string()).exists());

        // Case 2: corrupted non-NAR bytes (even with matching BLAKE3) must fail closed, persisting nothing.
        let corrupt_item = CatalogNarImportItem {
            store_path: bad_logical.clone(),
            nar_file: corrupt_file.clone(),
            expected_blake3_hex: blake3::hash(corrupt_bytes).to_hex().to_string(),
            expected_nar_hash_sri: None,
            candidate_store_paths: vec![],
        };
        let err = import_verified_catalog_nars(&target_store, &[good_item.clone(), corrupt_item]).await.unwrap_err();
        assert!(err.to_string().contains("ingesting catalog NAR"), "unexpected error: {err}");
        assert!(target_store.pathinfo_service().get(*good_sp.digest()).await.unwrap().is_none());
        assert!(!Path::new(target_store.output_dir_str()).join(good_sp.to_string()).exists());

        // Case 3: non-sha256 SRI (e.g. sha512) and malformed SRI must fail closed.
        let non_sha256_item = CatalogNarImportItem {
            store_path: good_logical.clone(),
            nar_file: good_file.clone(),
            expected_blake3_hex: blake3::hash(&good_nar).to_hex().to_string(),
            expected_nar_hash_sri: Some(NixHash::Sha512(Box::new([0xBB; 64])).to_sri_string()),
            candidate_store_paths: vec![],
        };
        let err = import_verified_catalog_nars(&target_store, &[non_sha256_item]).await.unwrap_err();
        assert!(err.to_string().contains("expected sha256"), "unexpected error: {err}");

        // Case 4: wrong store_dir prefix must fail closed.
        let wrong_prefix_item = CatalogNarImportItem {
            store_path: format!("/mantle/store/{}", good_sp),
            nar_file: good_file.clone(),
            expected_blake3_hex: blake3::hash(&good_nar).to_hex().to_string(),
            expected_nar_hash_sri: None,
            candidate_store_paths: vec![],
        };
        let err = import_verified_catalog_nars(&target_store, &[wrong_prefix_item]).await.unwrap_err();
        assert!(err.to_string().contains("invalid for store_dir"), "unexpected error: {err}");

        // Case 5: BLAKE3 mismatch must fail closed.
        let wrong_b3_item = CatalogNarImportItem {
            store_path: good_logical,
            nar_file: good_file,
            expected_blake3_hex: "0".repeat(64),
            expected_nar_hash_sri: None,
            candidate_store_paths: vec![],
        };
        let err = import_verified_catalog_nars(&target_store, &[wrong_b3_item]).await.unwrap_err();
        assert!(err.to_string().contains("BLAKE3 verification"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn http_closure_rejects_tampered_file_hash_and_file_size_on_compressed_zstd_and_xz_nars() {
        for (label, compression, ext) in [("zstd", "zstd", "zst"), ("xz", "xz", "xz")] {
            let tmp = tempfile::tempdir().unwrap();
            let push_store = open_test_store(&tmp.path().join("push")).await;
            let pi =
                make_signed_pathinfo(&push_store, &format!("tamper-{label}"), b"compressed integrity payload").await;
            let cache_dir = tmp.path().join("cache");
            export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
                trust_unsigned: false,
            })
            .await
            .unwrap();

            let raw_nar =
                std::fs::read(cache_dir.join("nar").join(format!("{}.nar", nixbase32::encode(&pi.nar_sha256))))
                    .unwrap();
            let compressed = match compression {
                "zstd" => compress_zstd(&raw_nar),
                "xz" => {
                    let mut enc = XzEncoder::new(Vec::new(), 6);
                    enc.write_all(&raw_nar).unwrap();
                    enc.finish().unwrap()
                }
                _ => unreachable!(),
            };

            let nar_rel_url = format!("nar/compressed-{label}.nar.{ext}");
            let narinfo_path = cache_dir.join(narinfo_file_name(&pi.store_path));
            let base_narinfo = std::fs::read_to_string(&narinfo_path).unwrap();
            let updated = replace_narinfo_field(&base_narinfo, "URL", &nar_rel_url);
            let updated = replace_narinfo_field(&updated, "Compression", compression);
            let updated =
                replace_narinfo_field(&updated, "FileHash", &format!("sha256:{}", nix_base32_sha256(&compressed)));
            let updated = replace_narinfo_field(&updated, "FileSize", &compressed.len().to_string());

            // Case 1: Same FileSize, 1 bit flipped -> must fail with typed file-hash-mismatch!
            let mut tampered_hash_bytes = compressed.clone();
            tampered_hash_bytes[0] ^= 0xff;
            let mut routes_hash = BTreeMap::new();
            routes_hash.insert(
                format!("/{NIX_CACHE_INFO_FILE_NAME}"),
                HttpResponse::ok_text("StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 30\n".to_string()),
            );
            routes_hash
                .insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(updated.clone()));
            routes_hash.insert(format!("/{nar_rel_url}"), HttpResponse::ok_bytes(tampered_hash_bytes));
            let server_hash = HttpTestServer::spawn(routes_hash);
            let pull_store_hash = open_test_store(&tmp.path().join("pull-hash")).await;

            let err_hash = import_http_cache_closure(
                &pull_store_hash,
                &server_hash.base_url,
                &pi.store_path,
                &default_pull_options(),
                HttpClosureLimits::default(),
            )
            .await
            .unwrap_err();
            let msg_hash = err_hash.to_string();
            assert!(
                msg_hash.contains("file-hash-mismatch"),
                "[{label}] expected file-hash-mismatch error, got: {msg_hash}"
            );
            assert!(pull_store_hash.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_none());

            // Case 2: Extra trailing byte -> must fail before decompression with typed file-size-mismatch!
            let mut tampered_size_bytes = compressed.clone();
            tampered_size_bytes.push(0x00);
            let mut routes_size = BTreeMap::new();
            routes_size.insert(
                format!("/{NIX_CACHE_INFO_FILE_NAME}"),
                HttpResponse::ok_text("StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 30\n".to_string()),
            );
            routes_size.insert(format!("/{}", narinfo_file_name(&pi.store_path)), HttpResponse::ok_text(updated));
            routes_size.insert(format!("/{nar_rel_url}"), HttpResponse::ok_bytes(tampered_size_bytes));
            let server_size = HttpTestServer::spawn(routes_size);
            let pull_store_size = open_test_store(&tmp.path().join("pull-size")).await;

            let err_size = import_http_cache_closure(
                &pull_store_size,
                &server_size.base_url,
                &pi.store_path,
                &default_pull_options(),
                HttpClosureLimits::default(),
            )
            .await
            .unwrap_err();
            let msg_size = err_size.to_string();
            assert!(
                msg_size.contains("file-size-mismatch"),
                "[{label}] expected file-size-mismatch error, got: {msg_size}"
            );
            assert!(pull_store_size.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn http_pull_store_dir_nix_into_mantle_suggests_nix_compat() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "nix-compat-hint", b"payload").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let routes = cache_routes(&cache_dir);
        let server = HttpTestServer::spawn(routes);

        let pull_store = open_test_store_with_store_dir(&tmp.path().join("pull"), "/mantle/store").await;
        let error = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap_err();
        let msg = error.to_string();
        assert!(msg.contains("uses StoreDir /nix/store"), "msg: {msg}");
        assert!(msg.contains("/mantle/store"), "msg: {msg}");
        assert!(msg.contains("--nix-compat"), "msg: {msg}");
        assert_eq!(server.stats().narinfo_requests, 0);
    }

    #[tokio::test]
    async fn http_pull_preserves_deriver_ca_and_extracts_system_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let mut pi = make_signed_pathinfo(&push_store, "metadata-fidelity", b"metadata body").await;
        let deriver = StorePath::from_name_and_digest_fixed("metadata-fidelity", [5u8; 20]).unwrap();
        let ca = CAHash::Text([0x44u8; 32]);
        pi.deriver = Some(deriver.clone());
        pi.ca = Some(ca.clone());

        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let narinfo_path = cache_dir.join(narinfo_file_name(&pi.store_path));
        let mut narinfo_text = std::fs::read_to_string(&narinfo_path).unwrap();
        narinfo_text.push_str("System: aarch64-linux\n");
        std::fs::write(&narinfo_path, &narinfo_text).unwrap();

        let parsed = NarInfo::parse_with_store_dir(&narinfo_text, "/nix/store").unwrap();
        let extracted = extract_narinfo_metadata(&parsed);
        assert_eq!(extracted.deriver, Some(deriver.clone()));
        assert_eq!(extracted.ca, Some(ca.clone()));
        assert_eq!(extracted.system.as_deref(), Some("aarch64-linux"));

        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let report = import_paths_from_http_cache(
            &pull_store,
            &server.base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        assert_eq!(report.imported_count, 1);

        let persisted = pull_store.pathinfo_service().get(*pi.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(persisted.deriver, Some(deriver));
        assert_eq!(persisted.ca, Some(ca));
    }

    #[tokio::test]
    async fn http_closure_rejects_brotli_compression_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "brotli-check", b"brotli").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let narinfo_path = cache_dir.join(narinfo_file_name(&pi.store_path));
        let narinfo_text = std::fs::read_to_string(&narinfo_path).unwrap();
        let updated = replace_narinfo_field(&narinfo_text, "Compression", "br");
        std::fs::write(&narinfo_path, updated).unwrap();

        let server = HttpTestServer::spawn(cache_routes(&cache_dir));
        let pull_store = open_test_store(&tmp.path().join("pull")).await;
        let err = import_http_cache_closure(
            &pull_store,
            &server.base_url,
            &pi.store_path,
            &default_pull_options(),
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("nar-compression-unsupported"), "msg: {msg}");
        assert!(msg.contains("\"br\""), "msg: {msg}");
    }

    #[tokio::test]
    async fn http_pull_with_auth_injects_bearer_token_on_authenticated_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "auth-pkg", b"protected payload").await;
        let cache_dir = tmp.path().join("cache");
        export_paths_to_cache_dir(&push_store, std::slice::from_ref(&pi), &cache_dir, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        // Spawn a minimal auth-enforcing HTTP server (401 without token, 200 with Bearer).
        let routes = cache_routes(&cache_dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let server_handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                        let has_token = req
                            .lines()
                            .any(|line| line.eq_ignore_ascii_case("Authorization: Bearer secret-cache-token"));
                        if !has_token {
                            let _ = stream.write_all(
                                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized",
                            );
                            let _ = stream.flush();
                            continue;
                        }
                        if let Some(HttpResponse::Fixed {
                            status_line,
                            headers,
                            body,
                        }) = routes.get(path)
                        {
                            let mut out =
                                format!("{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len())
                                    .into_bytes();
                            for (k, v) in headers {
                                out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
                            }
                            out.extend_from_slice(b"\r\n");
                            out.extend_from_slice(body);
                            let _ = stream.write_all(&out);
                            let _ = stream.flush();
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                            );
                            let _ = stream.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("accept failed: {e}"),
                }
            }
        });

        let base_url = Url::parse(&format!("http://{addr}/")).unwrap();

        // 1. Without auth -> fails (401 on narinfo).
        let unauth_store = open_test_store(&tmp.path().join("pull-unauth")).await;
        let unauth_report = import_paths_from_http_cache(
            &unauth_store,
            &base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();
        assert_eq!(unauth_report.imported_count, 0);

        // 2. With Bearer token -> succeeds!
        let auth_store = open_test_store(&tmp.path().join("pull-auth")).await;
        let auth = CacheAuthConfig::new().with_bearer_token(base_url.as_str(), "secret-cache-token");
        let auth_report = import_paths_from_http_cache_with_auth(
            &auth_store,
            &base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
            &auth,
        )
        .await
        .unwrap();
        assert_eq!(auth_report.imported_count, 1);

        stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(addr);
        server_handle.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_pull_blocks_zstd_skippable_frame_bomb_when_file_size_omitted() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let pi = make_signed_pathinfo(&push_store, "skippable-bomb", b"tiny-legit-payload").await;
        let hash_prefix = nixbase32::encode(pi.store_path.digest());
        let nar_url_path = format!("/nar/{hash_prefix}.nar.zst");

        // Build a valid signed .narinfo with Compression: zstd and NO FileSize / FileHash!
        let narinfo_body = format!(
            "StorePath: /nix/store/{}\nURL: nar/{hash_prefix}.nar.zst\nCompression: zstd\nNarHash: sha256:{}\nNarSize: {}\nReferences: \nSig: {}\n",
            pi.store_path,
            nixbase32::encode(&pi.nar_sha256),
            pi.nar_size,
            pi.signatures[0],
        );
        let narinfo_path = format!("/{hash_prefix}.narinfo");

        // Build a zstd skippable-frame bomb (magic 0x184D2A50, 32 KiB payload per frame, 8 frames = 256
        // KiB, yielding 0 decompressed bytes and far exceeding max_compressed for this tiny
        // NarSize!).
        let mut skippable_frame = Vec::with_capacity(8 + 32 * 1024);
        skippable_frame.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
        skippable_frame.extend_from_slice(&(32 * 1024u32).to_le_bytes());
        skippable_frame.resize(8 + 32 * 1024, 0u8);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let bytes_written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bytes_written_thread = Arc::clone(&bytes_written);

        let server_handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                        if path == "/nix-cache-info" {
                            let body = b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(body);
                        } else if path == narinfo_path {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                narinfo_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(narinfo_body.as_bytes());
                        } else if path == nar_url_path {
                            // Stream chunked zstd skippable frames without Content-Length until client disconnects.
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                            );
                            for _ in 0..512 {
                                if stop_thread.load(Ordering::SeqCst) {
                                    break;
                                }
                                let header = format!("{:x}\r\n", skippable_frame.len());
                                if stream.write_all(header.as_bytes()).is_err()
                                    || stream.write_all(&skippable_frame).is_err()
                                    || stream.write_all(b"\r\n").is_err()
                                    || stream.flush().is_err()
                                {
                                    break;
                                }
                                bytes_written_thread.fetch_add(skippable_frame.len(), Ordering::SeqCst);
                            }
                            let _ = stream.write_all(b"0\r\n\r\n");
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                            );
                        }
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("accept failed: {e}"),
                }
            }
        });

        let pull_store = open_test_store(&tmp.path().join("pull-bomb")).await;
        let base_url = Url::parse(&format!("http://{addr}/")).unwrap();
        let report = import_paths_from_http_cache(
            &pull_store,
            &base_url,
            std::slice::from_ref(&pi.store_path),
            &default_pull_options(),
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 0, "zstd skippable-frame bomb must not be imported");
        assert!(
            report.skipped_hash_mismatch_count >= 1,
            "zstd skippable-frame bomb must be refused cleanly: {report:?}"
        );
        // Verify we did not consume all 512 * 32 KiB = 16 MiB of skippable frames
        // (exceeding Linux loopback TCP send+recv kernel buffers).
        assert!(
            bytes_written.load(Ordering::SeqCst) < 512 * 32 * 1024,
            "pull must abort early before draining unbounded skippable frames"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(addr);
        server_handle.join().unwrap();
    }
}
