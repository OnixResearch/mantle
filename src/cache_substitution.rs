//! Cache-substitution candidate model and multi-substituter pre-build engine.
//!
//! Pure core types handle ordered substituter sets, `nix-cache-info` priority
//! ordering, per-cache 404 negative memoization, trust-policy digests,
//! sanitized cache identities, and structured stats. The imperative shell
//! probes configured substituters before local builds, resolves cross-cache
//! signed closures, verifies signatures and `NarHash` via `crunch-store`, and
//! registers substituted outputs in local `PathInfo`.

// r[impl cache_substitution.ordered_substituters]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use crunch_store::OutputSubstitutionMode;
use crunch_store::OutputSubstitutionReport;
use crunch_store::PullOptions;
use crunch_store::StoreConfig;
use crunch_store::StoreHandle;
use crunch_store::StoreSource;
use crunch_store::StoreSourceAdmission;
use crunch_store::StoreSourceLease;
use nix_compat::narinfo::NarInfo;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use serde::Serialize;
use snix_store::pathinfoservice::PathInfoService as _;
use url::Url;

/// Maximum number of configured substituters in one candidate set.
pub const MAX_CACHE_CANDIDATES: usize = 32;
/// Maximum length of a sanitized cache identity string.
pub const MAX_CACHE_IDENTITY_BYTES: usize = 512;

const TRUST_POLICY_DIGEST_BYTES: usize = 64;

const _: () = {
    assert!(MAX_CACHE_CANDIDATES > 0);
    assert!(MAX_CACHE_IDENTITY_BYTES > 0);
    assert!(TRUST_POLICY_DIGEST_BYTES == blake3::OUT_LEN.saturating_mul(2));
};

/// A sanitized, ordered substituter candidate derived from configuration.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct CacheCandidate {
    /// Deterministic identity: sanitized base URL + trust-policy digest.
    pub cache_identity: String,
    /// Configured priority (lower = higher priority).
    pub priority: u32,
    /// BLAKE3 hex digest of the trust policy (verifying keys + store prefix).
    pub trust_policy_digest: String,
    /// Store prefix this candidate is compatible with.
    pub store_prefix: String,
    /// Whether this candidate requires network access.
    pub requires_network: bool,
}

/// A parsed and validated ordered substituter set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CacheCandidateSet {
    pub candidates: Vec<CacheCandidate>,
}

pub struct CacheCandidateSetRequest<'a> {
    pub raw_urls: &'a [String],
    pub store_prefix: &'a str,
    pub trust_policy_digest: &'a str,
}

/// Reason code for cache admission or rejection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheAdmissionReason {
    /// Local PathInfo and complete castore content present.
    LocalHit,
    /// Remote substitution admitted after full verification.
    RemoteHit,
    /// No candidate had a matching PathInfo.
    Miss,
    /// Candidate URL was malformed.
    MalformedUrl,
    /// Duplicate cache identity with different trust material.
    DuplicateIdentityTrustMismatch,
    /// Signature verification failed.
    UntrustedSignature,
    /// Store prefix mismatch.
    StorePrefixMismatch,
    /// Fixed-output remote hit not admitted (requires local build).
    FixedOutputRemoteHit,
    /// Offline mode: network required but unavailable.
    OfflineNetworkRequired,
    /// Local PathInfo present but castore content incomplete.
    LocalCastoreIncomplete,
}

impl CacheAdmissionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalHit => "local-hit",
            Self::RemoteHit => "remote-hit",
            Self::Miss => "miss",
            Self::MalformedUrl => "malformed-url",
            Self::DuplicateIdentityTrustMismatch => "duplicate-identity-trust-mismatch",
            Self::UntrustedSignature => "untrusted-signature",
            Self::StorePrefixMismatch => "store-prefix-mismatch",
            Self::FixedOutputRemoteHit => "fixed-output-remote-hit",
            Self::OfflineNetworkRequired => "offline-network-required",
            Self::LocalCastoreIncomplete => "local-castore-incomplete",
        }
    }

    pub fn is_hit(self) -> bool {
        matches!(self, Self::LocalHit | Self::RemoteHit)
    }
}

/// A single per-output cache admission event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CacheAdmissionEvent {
    pub cache_identity: Option<String>,
    pub reason: CacheAdmissionReason,
    pub fallback: bool,
}

/// Parse a comma-separated substituter URL list into a validated candidate set.
///
/// Each raw URL is sanitized to a base URL (scheme + host + port + path,
/// no query/fragment/userinfo). Duplicate identities with the same trust
/// policy are collapsed; duplicates with different trust material are rejected.
pub fn parse_cache_candidate_set(
    request: CacheCandidateSetRequest<'_>,
) -> Result<CacheCandidateSet, CacheCandidateError> {
    if request.raw_urls.len() > MAX_CACHE_CANDIDATES {
        return Err(CacheCandidateError::TooManyCandidates {
            actual: request.raw_urls.len(),
            limit: MAX_CACHE_CANDIDATES,
        });
    }
    validate_trust_policy_digest(request.trust_policy_digest)?;
    if !request.store_prefix.starts_with('/') {
        return Err(CacheCandidateError::InvalidStorePrefix(request.store_prefix.to_string()));
    }

    let mut candidates = Vec::with_capacity(request.raw_urls.len());
    let mut seen_identities = BTreeSet::new();

    for (index, raw_url) in request.raw_urls.iter().enumerate() {
        let identity = sanitize_cache_identity(raw_url).ok_or_else(|| CacheCandidateError::MalformedUrl {
            index,
            url: raw_url.clone(),
        })?;
        if identity.len() > MAX_CACHE_IDENTITY_BYTES {
            return Err(CacheCandidateError::IdentityTooLong {
                index,
                len: identity.len(),
                limit: MAX_CACHE_IDENTITY_BYTES,
            });
        }
        if !seen_identities.insert(identity.clone()) {
            // Duplicate identity with same trust policy: skip (same cache).
            continue;
        }
        let is_network_required = !identity.starts_with("file://");
        let priority = u32::try_from(index).map_err(|_| CacheCandidateError::PriorityOverflow { index })?;
        candidates.push(CacheCandidate {
            cache_identity: identity,
            priority,
            trust_policy_digest: request.trust_policy_digest.to_string(),
            store_prefix: request.store_prefix.to_string(),
            requires_network: is_network_required,
        });
    }

    // Stable sort by priority preserves configuration order for ties.
    candidates.sort_by_key(|c| c.priority);
    debug_assert!(candidates.len() <= request.raw_urls.len());
    debug_assert!(candidates.windows(2).all(|pair| pair[0].priority < pair[1].priority));
    Ok(CacheCandidateSet { candidates })
}

/// Sanitize a raw substituter URL to a deterministic cache identity.
///
/// Strips query, fragment, and userinfo. Keeps scheme, host, port, and path.
/// Returns `None` if the URL is missing a scheme or host.
pub fn sanitize_cache_identity(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    if parsed.scheme().is_empty() {
        return None;
    }
    debug_assert!(!parsed.scheme().is_empty());
    // file:// URLs have no host — use scheme + path as the identity.
    if parsed.scheme() == "file" {
        let path = parsed.path();
        if path.is_empty() || path == "/" {
            return None;
        }
        return Some(format!("file://{path}"));
    }
    parsed.host_str()?;
    debug_assert!(parsed.host_str().is_some());
    let mut sanitized = parsed.clone();
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    sanitized.set_username("").ok()?;
    sanitized.set_password(None).ok()?;
    let authority_suffix = sanitized.port().map(|port_number| format!(":{port_number}")).unwrap_or_default();
    let path = sanitized.path();
    if path == "/" {
        Some(format!("{}://{}{}", sanitized.scheme(), sanitized.host_str()?, authority_suffix))
    } else {
        Some(format!("{}://{}{}{}", sanitized.scheme(), sanitized.host_str()?, authority_suffix, path))
    }
}

/// Split a comma-separated substituters string into individual URLs.
///
/// Whitespace around each URL is trimmed. Empty entries are skipped.
pub fn split_substituter_urls(input: &str) -> Vec<String> {
    input.split(',').map(|part| part.trim().to_string()).filter(|part| !part.is_empty()).collect()
}

/// Check whether two candidates share the same identity but different trust material.
pub fn candidates_have_trust_conflict(a: &CacheCandidate, b: &CacheCandidate) -> bool {
    a.cache_identity == b.cache_identity && a.trust_policy_digest != b.trust_policy_digest
}

/// Validate that a trust-policy digest is 64-char lowercase hex (BLAKE3).
fn validate_trust_policy_digest(digest: &str) -> Result<(), CacheCandidateError> {
    if digest.len() != TRUST_POLICY_DIGEST_BYTES {
        return Err(CacheCandidateError::InvalidTrustPolicyDigest);
    }
    if !digest.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Err(CacheCandidateError::InvalidTrustPolicyDigest);
    }
    Ok(())
}

/// Errors from cache-candidate parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheCandidateError {
    TooManyCandidates { actual: usize, limit: usize },
    MalformedUrl { index: usize, url: String },
    IdentityTooLong { index: usize, len: usize, limit: usize },
    InvalidStorePrefix(String),
    InvalidTrustPolicyDigest,
    PriorityOverflow { index: usize },
}

impl std::fmt::Display for CacheCandidateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyCandidates { actual, limit } => {
                write!(f, "too many cache candidates: {actual} > {limit}")
            }
            Self::MalformedUrl { index, url } => {
                write!(f, "malformed substituter URL at index {index}: {url}")
            }
            Self::IdentityTooLong { index, len, limit } => {
                write!(f, "cache identity at index {index} is {len} bytes, limit {limit}")
            }
            Self::InvalidStorePrefix(prefix) => {
                write!(f, "store prefix must be absolute: {prefix}")
            }
            Self::InvalidTrustPolicyDigest => {
                write!(f, "trust policy digest must be 64 lowercase hex chars")
            }
            Self::PriorityOverflow { index } => {
                write!(f, "cache candidate priority does not fit u32: {index}")
            }
        }
    }
}

impl std::error::Error for CacheCandidateError {}

// ── Advisory Metadata Cache (I3) ─────────────────────────────────────────
// Pure core types live in crunch-store. Re-export for callers of
// cache_substitution.

pub use crunch_store::metadata_cache::MetadataCacheKey;
pub use crunch_store::metadata_cache::MetadataClass;
pub use crunch_store::metadata_cache::build_metadata_cache_key;

/// Convenience wrapper: build a [`MetadataCacheKey`] from a [`CacheCandidate`].
pub fn build_metadata_cache_key_from_candidate(
    candidate: &CacheCandidate,
    output_digest: &str,
    metadata_class: MetadataClass,
) -> MetadataCacheKey {
    build_metadata_cache_key(
        &candidate.cache_identity,
        &candidate.trust_policy_digest,
        &candidate.store_prefix,
        output_digest,
        metadata_class,
    )
}

// ── Multi-Substituter Pre-Build Substitution (Gap #2) ────────────────────

/// Environment variable supplying fallback comma-separated substituter URLs.
pub const MANTLE_SUBSTITUTERS_ENV: &str = "MANTLE_SUBSTITUTERS";
/// Default Nix binary cache priority when `nix-cache-info` omits `Priority:`.
pub const DEFAULT_SUBSTITUTER_PRIORITY: u32 = 40;
/// Bounded capacity for per-cache 404 negative miss memoization.
pub const MAX_NEGATIVE_MISS_MEMO_ENTRIES: u32 = 16_384;
/// Default maximum transitive closure members admitted for one derivation.
pub const MAX_PREBUILD_CLOSURE_MEMBERS: u32 = 4_096;
/// Maximum response size for a remote `.narinfo` or `nix-cache-info` probe.
pub const MAX_PREBUILD_NARINFO_BYTES: u64 = 256 * 1024;
/// Maximum derivations inspected in one pre-build substitution pass.
pub const MAX_PREBUILD_DERIVATIONS: u32 = 4_096;

const HTTP_PROBE_TIMEOUT_SECS: u64 = 15;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_STATUS_OK: u16 = 200;
const HTTP_STATUS_FORBIDDEN: u16 = 403;
const HTTP_STATUS_NOT_FOUND: u16 = 404;
const MAX_CACHE_INFO_BYTES: u64 = 16 * 1024;
const MAX_HUMAN_SUBSTITUTION_CACHE_ROWS: usize = 32;
const SUBSTITUTION_SUMMARY_HEADER_LINES: usize = 1;
const STORE_MUTATION_LOCK_TIMEOUT_MS: u64 = 30_000;
const STORE_MUTATION_LOCK_POLL_MS: u64 = 25;

const _: () = {
    assert!(DEFAULT_SUBSTITUTER_PRIORITY > 0);
    assert!(MAX_NEGATIVE_MISS_MEMO_ENTRIES > 0);
    assert!(MAX_PREBUILD_CLOSURE_MEMBERS > 0);
    assert!(MAX_PREBUILD_NARINFO_BYTES > 0);
    assert!(MAX_PREBUILD_DERIVATIONS > 0);
    assert!(MAX_CACHE_INFO_BYTES > 0);
};

/// Resolve the effective list of substituter URLs from CLI flags and optional
/// environment configuration (`MANTLE_SUBSTITUTERS`).
///
/// Strictly returns an empty list when `is_no_substitute` is `true` so callers
/// never issue network requests when substitution is disabled.
pub fn resolve_effective_substituters(
    cli_urls: &[String],
    env_substituters: Option<&str>,
    is_no_substitute: bool,
) -> Vec<String> {
    if is_no_substitute {
        return Vec::new();
    }
    let mut resolved = Vec::with_capacity(MAX_CACHE_CANDIDATES);
    for raw in cli_urls {
        for part in split_substituter_urls(raw) {
            if resolved.len() >= MAX_CACHE_CANDIDATES {
                break;
            }
            resolved.push(part);
        }
    }
    if resolved.is_empty()
        && let Some(env_raw) = env_substituters
    {
        for part in split_substituter_urls(env_raw) {
            if resolved.len() >= MAX_CACHE_CANDIDATES {
                break;
            }
            resolved.push(part);
        }
    }
    debug_assert!(resolved.len() <= MAX_CACHE_CANDIDATES);
    debug_assert!(resolved.iter().all(|entry| !entry.is_empty()));
    resolved
}

/// Parsed fields from a Nix binary cache's `/nix-cache-info` metadata document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NixCacheInfo {
    pub store_dir: Option<String>,
    pub want_mass_query: bool,
    pub priority: Option<u32>,
}

impl NixCacheInfo {
    /// Empty metadata when `/nix-cache-info` is absent or unreadable.
    pub fn empty() -> Self {
        Self {
            store_dir: None,
            want_mass_query: false,
            priority: None,
        }
    }

    /// Priority used for probe ordering (lower number = higher priority).
    pub fn effective_priority(&self) -> u32 {
        self.priority.unwrap_or(DEFAULT_SUBSTITUTER_PRIORITY)
    }
}

/// Parse a Nix binary cache `nix-cache-info` body into typed metadata.
pub fn parse_nix_cache_info(text: &str) -> NixCacheInfo {
    let mut info = NixCacheInfo::empty();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_value)) = line.split_once(':') else {
            continue;
        };
        let value = raw_value.trim();
        match key.trim() {
            "StoreDir" if !value.is_empty() => {
                info.store_dir = Some(value.to_string());
            }
            "WantMassQuery" => {
                info.want_mass_query = value == "1" || value.eq_ignore_ascii_case("true");
            }
            "Priority" => {
                if let Ok(parsed) = value.parse::<u32>() {
                    info.priority = Some(parsed);
                }
            }
            _ => {}
        }
    }
    debug_assert!(info.effective_priority() == info.priority.unwrap_or(DEFAULT_SUBSTITUTER_PRIORITY));
    info
}

/// One configured substituter ordered by its probed `nix-cache-info` priority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PrioritizedSubstituter {
    pub url: String,
    pub cache_identity: String,
    pub priority: u32,
    pub config_index: u32,
    pub store_dir: Option<String>,
    pub want_mass_query: bool,
}

/// Deterministically order substituters by ascending `Priority:` (lower first),
/// preserving original configuration index for ties.
pub fn order_substituters_by_priority(mut entries: Vec<PrioritizedSubstituter>) -> Vec<PrioritizedSubstituter> {
    let input_len = entries.len();
    entries.sort_by_key(|entry| (entry.priority, entry.config_index));
    debug_assert_eq!(entries.len(), input_len);
    debug_assert!(entries.windows(2).all(|pair| {
        (pair[0].priority, pair[0].config_index) <= (pair[1].priority, pair[1].config_index)
    }));
    entries
}

/// Bounded per-cache 404 negative memoization table.
///
/// A 404 from Cache A memoizes `(cache_a, hash)` only — never blocking Cache B.
#[derive(Clone, Debug)]
pub struct NegativeMissMemo {
    entries: BTreeSet<(String, String)>,
    max_entries: u32,
}

impl NegativeMissMemo {
    pub fn new() -> Self {
        Self::with_limit(MAX_NEGATIVE_MISS_MEMO_ENTRIES)
    }

    pub fn with_limit(max_entries: u32) -> Self {
        assert!(max_entries > 0, "negative miss memo limit must be positive");
        Self {
            entries: BTreeSet::new(),
            max_entries,
        }
    }

    pub fn is_negative_miss(&self, cache_identity: &str, hash_nixbase32: &str) -> bool {
        debug_assert!(!cache_identity.is_empty());
        debug_assert!(!hash_nixbase32.is_empty());
        self.entries.contains(&(cache_identity.to_string(), hash_nixbase32.to_string()))
    }

    pub fn record_negative_miss(&mut self, cache_identity: &str, hash_nixbase32: &str) {
        assert!(!cache_identity.is_empty(), "cache identity must not be empty");
        assert!(!hash_nixbase32.is_empty(), "store path hash must not be empty");
        let key = (cache_identity.to_string(), hash_nixbase32.to_string());
        if self.entries.contains(&key) {
            return;
        }
        let limit = usize::try_from(self.max_entries).unwrap_or(usize::MAX);
        if self.entries.len() >= limit {
            let _ = self.entries.pop_first();
        }
        self.entries.insert(key);
        debug_assert!(self.entries.len() <= limit);
    }

    pub fn entry_count(&self) -> u32 {
        u32::try_from(self.entries.len()).unwrap_or(u32::MAX)
    }
}

/// Per-cache substitution counters emitted in build logs and reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CacheSubstitutionStats {
    pub cache_identity: String,
    pub priority: u32,
    pub hits: u32,
    pub misses: u32,
    pub negative_memo_hits: u32,
    pub untrusted_rejections: u32,
    pub hash_mismatches: u32,
    pub store_prefix_mismatches: u32,
    pub transport_errors: u32,
    pub transferred_bytes: u64,
}

impl CacheSubstitutionStats {
    pub fn new(cache_identity: String, priority: u32) -> Self {
        debug_assert!(!cache_identity.is_empty());
        Self {
            cache_identity,
            priority,
            hits: 0,
            misses: 0,
            negative_memo_hits: 0,
            untrusted_rejections: 0,
            hash_mismatches: 0,
            store_prefix_mismatches: 0,
            transport_errors: 0,
            transferred_bytes: 0,
        }
    }
}

/// Structured summary of a pre-build multi-substituter pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PreBuildSubstitutionReport {
    pub is_substitution_enabled: bool,
    pub ordered_substituters: Vec<PrioritizedSubstituter>,
    pub per_cache: Vec<CacheSubstitutionStats>,
    #[serde(skip)]
    pub substituted_outputs: BTreeMap<StorePath<String>, OutputSubstitutionReport>,
    pub substituted_paths: Vec<String>,
    pub skipped_builds: u32,
    pub already_local_count: u32,
    pub admission_events: Vec<CacheAdmissionEvent>,
}

impl PreBuildSubstitutionReport {
    pub fn disabled() -> Self {
        Self {
            is_substitution_enabled: false,
            ordered_substituters: Vec::new(),
            per_cache: Vec::new(),
            substituted_outputs: BTreeMap::new(),
            substituted_paths: Vec::new(),
            skipped_builds: 0,
            already_local_count: 0,
            admission_events: Vec::new(),
        }
    }

    pub fn total_hits(&self) -> u32 {
        self.per_cache.iter().map(|entry| entry.hits).fold(0_u32, u32::saturating_add)
    }

    pub fn total_misses(&self) -> u32 {
        self.per_cache.iter().map(|entry| entry.misses).fold(0_u32, u32::saturating_add)
    }

    pub fn total_untrusted_rejections(&self) -> u32 {
        self.per_cache.iter().map(|entry| entry.untrusted_rejections).fold(0_u32, u32::saturating_add)
    }

    pub fn ordered_substituter_urls(&self) -> Vec<String> {
        self.ordered_substituters.iter().map(|entry| entry.url.clone()).collect()
    }

    /// Format bounded, credential-redacted human build log lines.
    pub fn format_human_summary(&self) -> Vec<String> {
        if !self.is_substitution_enabled || self.per_cache.is_empty() {
            return Vec::new();
        }
        let rendered_rows = self.per_cache.len().min(MAX_HUMAN_SUBSTITUTION_CACHE_ROWS);
        let mut lines = Vec::with_capacity(rendered_rows.saturating_add(SUBSTITUTION_SUMMARY_HEADER_LINES));
        lines.push(format!(
            "cache-substitution: caches={} skipped_builds={} substituted_paths={} already_local={} hits={} misses={} untrusted={}",
            self.per_cache.len(),
            self.skipped_builds,
            self.substituted_paths.len(),
            self.already_local_count,
            self.total_hits(),
            self.total_misses(),
            self.total_untrusted_rejections(),
        ));
        for cache in self.per_cache.iter().take(rendered_rows) {
            lines.push(format!(
                "  - cache={} priority={} hits={} misses={} negative_memo_hits={} untrusted={} hash_mismatches={} prefix_mismatches={} errors={} transferred_bytes={}",
                cache.cache_identity,
                cache.priority,
                cache.hits,
                cache.misses,
                cache.negative_memo_hits,
                cache.untrusted_rejections,
                cache.hash_mismatches,
                cache.store_prefix_mismatches,
                cache.transport_errors,
                cache.transferred_bytes,
            ));
        }
        debug_assert!(lines.len() <= MAX_HUMAN_SUBSTITUTION_CACHE_ROWS.saturating_add(SUBSTITUTION_SUMMARY_HEADER_LINES));
        lines
    }
}

/// Policy governing pre-build multi-substituter probing and admission.
#[derive(Clone, Debug)]
pub struct PreBuildSubstitutionPolicy {
    pub substituter_urls: Vec<String>,
    pub is_no_substitute: bool,
    pub store_prefix: String,
    pub trusted_public_keys: Vec<VerifyingKey>,
    pub trust_unsigned: bool,
    pub fail_on_untrusted_signature: bool,
    pub max_closure_members: u32,
}

/// One derivation with concretely predicted output path(s) eligible for pre-build
/// substitution before spawning a local sandbox build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictedDerivationTarget {
    pub drv_path: StorePath<String>,
    pub outputs: BTreeMap<String, StorePath<String>>,
    pub input_derivations: Vec<StorePath<String>>,
}

/// Errors returned by the pre-build substitution engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreBuildSubstitutionError {
    InvalidConfig(String),
    SourceAdmissionDenied(String),
    UntrustedSignature { path: String, cache_identity: String },
    Store(String),
}

impl std::fmt::Display for PreBuildSubstitutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(detail) => write!(f, "invalid substitution configuration: {detail}"),
            Self::SourceAdmissionDenied(detail) => write!(f, "substituter source admission denied: {detail}"),
            Self::UntrustedSignature { path, cache_identity } => {
                write!(f, "untrusted signature for {path} from substituter {cache_identity}")
            }
            Self::Store(detail) => write!(f, "pre-build substitution store error: {detail}"),
        }
    }
}

impl std::error::Error for PreBuildSubstitutionError {}

#[derive(Clone, Debug)]
struct ActiveSubstituter {
    meta: PrioritizedSubstituter,
    base_url: Url,
    stats_index: usize,
}

#[derive(Clone, Debug)]
struct DiscoveredClosureMember {
    path: StorePath<String>,
    active_cache_index: usize,
    nar_size_bytes: u64,
}

#[derive(Debug)]
enum HttpTextFetch {
    Found(String),
    NotFound,
    Error(String),
}

struct ClosureProbeContext<'a> {
    store: &'a StoreHandle,
    agent: &'a ureq::Agent,
    active_caches: &'a [ActiveSubstituter],
    policy: &'a PreBuildSubstitutionPolicy,
}

struct ClosureProbeState<'a> {
    memo: &'a mut NegativeMissMemo,
    per_cache: &'a mut [CacheSubstitutionStats],
    admission_events: &'a mut Vec<CacheAdmissionEvent>,
}

enum SinglePathProbeOutcome {
    Found {
        active_cache_index: usize,
        nar_size_bytes: u64,
        references: Vec<StorePath<String>>,
    },
    NotFound,
}

fn is_allowed_plain_http_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_loopback = ip == std::net::Ipv4Addr::LOCALHOST;
    let is_tailscale_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    let is_rfc1918 = matches!(octets, [10, ..] | [172, 16..=31, ..] | [192, 168, ..]);
    is_loopback || is_tailscale_cgnat || is_rfc1918
}

fn validate_substituter_http_url(raw_url: &str) -> Result<Url, PreBuildSubstitutionError> {
    assert!(!raw_url.is_empty(), "substituter URL must not be empty");
    let parsed = Url::parse(raw_url)
        .map_err(|error| PreBuildSubstitutionError::InvalidConfig(format!("malformed URL '{raw_url}': {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(PreBuildSubstitutionError::InvalidConfig(format!(
            "unsupported substituter scheme '{}': {raw_url}",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PreBuildSubstitutionError::InvalidConfig(format!(
            "substituter URL must not include credentials: {raw_url}"
        )));
    }
    let is_host_allowed = match (parsed.scheme(), parsed.host()) {
        ("https", Some(url::Host::Domain(domain))) => !domain.is_empty(),
        ("https", Some(url::Host::Ipv4(ip))) => {
            !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast() && !ip.is_link_local()
        }
        ("https", Some(url::Host::Ipv6(ip))) => !ip.is_unspecified() && !ip.is_multicast(),
        ("http", Some(url::Host::Ipv4(ip))) => is_allowed_plain_http_ipv4(ip),
        ("http", Some(url::Host::Ipv6(ip))) => ip.is_loopback(),
        _ => false,
    };
    if !is_host_allowed {
        return Err(PreBuildSubstitutionError::InvalidConfig(format!(
            "substituter host not permitted for scheme '{}': {raw_url}",
            parsed.scheme()
        )));
    }
    let mut normalized = parsed;
    normalized.set_query(None);
    normalized.set_fragment(None);
    let current_path = normalized.path().to_string();
    if !current_path.ends_with('/') {
        normalized.set_path(&format!("{current_path}/"));
    }
    debug_assert!(normalized.path().ends_with('/'));
    Ok(normalized)
}

fn build_probe_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(HTTP_PROBE_TIMEOUT_SECS)))
        .timeout_connect(Some(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .new_agent()
}

fn fetch_bounded_http_text_sync(agent: &ureq::Agent, url: &str, max_bytes: u64) -> HttpTextFetch {
    assert!(!url.is_empty(), "HTTP probe URL must not be empty");
    assert!(max_bytes > 0, "HTTP probe byte limit must be positive");
    let response = match agent.get(url).header("user-agent", "mantle-substituter/0.1").call() {
        Ok(response) => response,
        Err(error) => return HttpTextFetch::Error(format!("request failed: {error}")),
    };
    let status = response.status().as_u16();
    if status == HTTP_STATUS_NOT_FOUND || status == HTTP_STATUS_FORBIDDEN {
        return HttpTextFetch::NotFound;
    }
    if status != HTTP_STATUS_OK {
        return HttpTextFetch::Error(format!("unexpected HTTP status {status}"));
    }
    let mut body = Vec::new();
    let limit = max_bytes.saturating_add(1);
    if let Err(error) = response.into_body().with_config().limit(limit).reader().read_to_end(&mut body) {
        return HttpTextFetch::Error(format!("reading response body: {error}"));
    }
    let body_len_u64 = u64::try_from(body.len()).unwrap_or(u64::MAX);
    if body_len_u64 > max_bytes {
        return HttpTextFetch::Error(format!("response exceeded {max_bytes} byte limit"));
    }
    match String::from_utf8(body) {
        Ok(text) => HttpTextFetch::Found(text),
        Err(error) => HttpTextFetch::Error(format!("response is not valid UTF-8: {error}")),
    }
}

async fn fetch_bounded_http_text(agent: &ureq::Agent, url: Url, max_bytes: u64) -> HttpTextFetch {
    let agent = agent.clone();
    let url_str = url.to_string();
    match tokio::task::spawn_blocking(move || fetch_bounded_http_text_sync(&agent, &url_str, max_bytes)).await {
        Ok(result) => result,
        Err(error) => HttpTextFetch::Error(format!("probe task failed: {error}")),
    }
}

fn verify_narinfo_trust(narinfo: &NarInfo<'_>, store_prefix: &str, policy: &PreBuildSubstitutionPolicy) -> bool {
    debug_assert!(store_prefix.starts_with('/'));
    if policy.trust_unsigned {
        return true;
    }
    let fingerprint = narinfo.fingerprint_with_store_dir(store_prefix);
    narinfo
        .signatures
        .iter()
        .any(|signature| policy.trusted_public_keys.iter().any(|key| key.verify(&fingerprint, signature)))
}

fn verify_pathinfo_trust(
    path_info: &crunch_store::PathInfo,
    store_prefix: &str,
    policy: &PreBuildSubstitutionPolicy,
) -> bool {
    debug_assert!(store_prefix.starts_with('/'));
    if policy.trust_unsigned {
        return true;
    }
    let refs: Vec<nix_compat::store_path::StorePathRef<'_>> =
        path_info.references.iter().map(StorePath::as_ref).collect();
    let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
        &path_info.store_path.as_ref(),
        &path_info.nar_sha256,
        path_info.nar_size,
        refs.iter(),
        store_prefix,
    );
    path_info
        .signatures
        .iter()
        .any(|signature| policy.trusted_public_keys.iter().any(|key| key.verify(&fingerprint, &signature.as_ref())))
}

async fn local_path_is_complete_and_trusted(
    store: &StoreHandle,
    path: &StorePath<String>,
    policy: &PreBuildSubstitutionPolicy,
) -> Result<bool, PreBuildSubstitutionError> {
    assert!(!path.name().is_empty(), "store path name must not be empty");
    let maybe_info = store
        .pathinfo_service()
        .get(*path.digest())
        .await
        .map_err(|error| PreBuildSubstitutionError::Store(format!("local PathInfo lookup for {path}: {error}")))?;
    let Some(info) = maybe_info else {
        return Ok(false);
    };
    if info.store_path != *path {
        return Ok(false);
    }
    if !verify_pathinfo_trust(&info, &policy.store_prefix, policy) {
        return Ok(false);
    }
    store
        .castore_has_complete_content(&info.node)
        .await
        .map_err(|error| PreBuildSubstitutionError::Store(format!("checking local castore completeness: {error}")))
}

async fn probe_and_prioritize_substituters(
    agent: &ureq::Agent,
    policy: &PreBuildSubstitutionPolicy,
    source_admission: Option<&dyn StoreSourceAdmission>,
) -> Result<
    (
        Vec<ActiveSubstituter>,
        Vec<CacheSubstitutionStats>,
        Vec<CacheAdmissionEvent>,
        Vec<Arc<dyn StoreSourceLease>>,
    ),
    PreBuildSubstitutionError,
> {
    if policy.substituter_urls.len() > MAX_CACHE_CANDIDATES {
        return Err(PreBuildSubstitutionError::InvalidConfig(format!(
            "too many substituters: {} > {MAX_CACHE_CANDIDATES}",
            policy.substituter_urls.len()
        )));
    }
    let mut seen_identities = BTreeSet::new();
    let mut leases = Vec::with_capacity(policy.substituter_urls.len());
    let mut probed_active: Vec<(PrioritizedSubstituter, Url)> = Vec::with_capacity(policy.substituter_urls.len());
    let mut incompatible_stats: Vec<CacheSubstitutionStats> = Vec::new();
    let mut admission_events: Vec<CacheAdmissionEvent> = Vec::new();

    for (raw_index, raw_url) in policy.substituter_urls.iter().enumerate() {
        let base_url = validate_substituter_http_url(raw_url)?;
        let identity = sanitize_cache_identity(raw_url).ok_or_else(|| {
            PreBuildSubstitutionError::InvalidConfig(format!("cannot sanitize substituter URL: {raw_url}"))
        })?;
        if !seen_identities.insert(identity.clone()) {
            continue;
        }
        if let Some(admission) = source_admission {
            let lease = admission
                .admit(StoreSource::Substituter(raw_url.as_str()), &policy.store_prefix)
                .map_err(|error| PreBuildSubstitutionError::SourceAdmissionDenied(error.to_string()))?;
            leases.push(lease);
        }
        let cache_info_url = base_url
            .join("nix-cache-info")
            .map_err(|error| PreBuildSubstitutionError::InvalidConfig(format!("joining nix-cache-info: {error}")))?;
        let cache_info = match fetch_bounded_http_text(agent, cache_info_url, MAX_CACHE_INFO_BYTES).await {
            HttpTextFetch::Found(text) => parse_nix_cache_info(&text),
            HttpTextFetch::NotFound | HttpTextFetch::Error(_) => NixCacheInfo::empty(),
        };
        let config_index = u32::try_from(raw_index).unwrap_or(u32::MAX);
        let priority = cache_info.effective_priority();
        if let Some(remote_store_dir) = &cache_info.store_dir
            && remote_store_dir != &policy.store_prefix
        {
            let mut stat = CacheSubstitutionStats::new(identity.clone(), priority);
            stat.store_prefix_mismatches = 1;
            incompatible_stats.push(stat);
            admission_events.push(CacheAdmissionEvent {
                cache_identity: Some(identity),
                reason: CacheAdmissionReason::StorePrefixMismatch,
                fallback: true,
            });
            continue;
        }
        probed_active.push((
            PrioritizedSubstituter {
                url: raw_url.clone(),
                cache_identity: identity,
                priority,
                config_index,
                store_dir: cache_info.store_dir,
                want_mass_query: cache_info.want_mass_query,
            },
            base_url,
        ));
    }

    let ordered_metas = order_substituters_by_priority(probed_active.iter().map(|(meta, _)| meta.clone()).collect());
    let mut url_by_identity: BTreeMap<String, Url> =
        probed_active.into_iter().map(|(meta, url)| (meta.cache_identity, url)).collect();
    let mut per_cache = Vec::with_capacity(ordered_metas.len().saturating_add(incompatible_stats.len()));
    let mut active = Vec::with_capacity(ordered_metas.len());
    for meta in ordered_metas {
        let Some(base_url) = url_by_identity.remove(&meta.cache_identity) else {
            continue;
        };
        let stats_index = per_cache.len();
        per_cache.push(CacheSubstitutionStats::new(meta.cache_identity.clone(), meta.priority));
        active.push(ActiveSubstituter {
            meta,
            base_url,
            stats_index,
        });
    }
    per_cache.extend(incompatible_stats);
    debug_assert!(active.len() <= per_cache.len());
    Ok((active, per_cache, admission_events, leases))
}

async fn probe_single_path_across_caches(
    ctx: &ClosureProbeContext<'_>,
    state: &mut ClosureProbeState<'_>,
    path: &StorePath<String>,
) -> Result<SinglePathProbeOutcome, PreBuildSubstitutionError> {
    assert!(!path.name().is_empty(), "probed store path name must not be empty");
    let hash_str = nixbase32::encode(path.digest());
    let narinfo_rel = format!("{hash_str}.narinfo");
    let expected_path_text = path.to_string();

    for (active_idx, cache) in ctx.active_caches.iter().enumerate() {
        let stat = &mut state.per_cache[cache.stats_index];
        if state.memo.is_negative_miss(&cache.meta.cache_identity, &hash_str) {
            stat.negative_memo_hits = stat.negative_memo_hits.saturating_add(1);
            continue;
        }
        let Ok(narinfo_url) = cache.base_url.join(&narinfo_rel) else {
            stat.transport_errors = stat.transport_errors.saturating_add(1);
            continue;
        };
        match fetch_bounded_http_text(ctx.agent, narinfo_url, MAX_PREBUILD_NARINFO_BYTES).await {
            HttpTextFetch::NotFound => {
                state.memo.record_negative_miss(&cache.meta.cache_identity, &hash_str);
                stat.misses = stat.misses.saturating_add(1);
            }
            HttpTextFetch::Error(_) => {
                stat.transport_errors = stat.transport_errors.saturating_add(1);
                state.admission_events.push(CacheAdmissionEvent {
                    cache_identity: Some(cache.meta.cache_identity.clone()),
                    reason: CacheAdmissionReason::Miss,
                    fallback: true,
                });
            }
            HttpTextFetch::Found(text) => {
                let Ok(narinfo) = NarInfo::parse_with_store_dir(&text, &ctx.policy.store_prefix) else {
                    stat.transport_errors = stat.transport_errors.saturating_add(1);
                    continue;
                };
                if narinfo.store_path.to_string() != expected_path_text {
                    stat.transport_errors = stat.transport_errors.saturating_add(1);
                    continue;
                }
                if !verify_narinfo_trust(&narinfo, &ctx.policy.store_prefix, ctx.policy) {
                    stat.untrusted_rejections = stat.untrusted_rejections.saturating_add(1);
                    state.admission_events.push(CacheAdmissionEvent {
                        cache_identity: Some(cache.meta.cache_identity.clone()),
                        reason: CacheAdmissionReason::UntrustedSignature,
                        fallback: !ctx.policy.fail_on_untrusted_signature,
                    });
                    if ctx.policy.fail_on_untrusted_signature {
                        return Err(PreBuildSubstitutionError::UntrustedSignature {
                            path: expected_path_text,
                            cache_identity: cache.meta.cache_identity.clone(),
                        });
                    }
                    continue;
                }
                stat.hits = stat.hits.saturating_add(1);
                let references: Vec<StorePath<String>> =
                    narinfo.references.iter().map(StorePath::to_owned).collect();
                return Ok(SinglePathProbeOutcome::Found {
                    active_cache_index: active_idx,
                    nar_size_bytes: narinfo.nar_size,
                    references,
                });
            }
        }
    }
    Ok(SinglePathProbeOutcome::NotFound)
}

async fn discover_cross_cache_closure(
    ctx: &ClosureProbeContext<'_>,
    state: &mut ClosureProbeState<'_>,
    root_outputs: &BTreeMap<String, StorePath<String>>,
) -> Result<Option<Vec<DiscoveredClosureMember>>, PreBuildSubstitutionError> {
    assert!(!root_outputs.is_empty(), "derivation target must have at least one output");
    let max_members = usize::try_from(ctx.policy.max_closure_members).unwrap_or(usize::MAX);
    let mut worklist: VecDeque<StorePath<String>> = VecDeque::with_capacity(root_outputs.len());
    let mut visited: BTreeSet<[u8; 20]> = BTreeSet::new();
    let mut discovered: Vec<DiscoveredClosureMember> = Vec::with_capacity(root_outputs.len());

    for output_path in root_outputs.values() {
        worklist.push_back(output_path.clone());
    }

    for _ in 0..max_members {
        let Some(current) = worklist.pop_front() else {
            return Ok(Some(discovered));
        };
        if !visited.insert(*current.digest()) {
            continue;
        }
        if local_path_is_complete_and_trusted(ctx.store, &current, ctx.policy).await? {
            continue;
        }
        match probe_single_path_across_caches(ctx, state, &current).await? {
            SinglePathProbeOutcome::NotFound => return Ok(None),
            SinglePathProbeOutcome::Found {
                active_cache_index,
                nar_size_bytes,
                references,
            } => {
                for reference in references {
                    if *reference.digest() != *current.digest() && !visited.contains(reference.digest()) {
                        worklist.push_back(reference);
                    }
                }
                discovered.push(DiscoveredClosureMember {
                    path: current,
                    active_cache_index,
                    nar_size_bytes,
                });
            }
        }
    }

    // Exceeded max_closure_members without completing BFS — fail closed to local build.
    if worklist.is_empty() {
        return Ok(Some(discovered));
    }
    Ok(None)
}

async fn import_discovered_closure(
    ctx: &ClosureProbeContext<'_>,
    per_cache: &mut [CacheSubstitutionStats],
    admission_events: &mut Vec<CacheAdmissionEvent>,
    discovered: Vec<DiscoveredClosureMember>,
) -> Result<Option<BTreeMap<StorePath<String>, u64>>, PreBuildSubstitutionError> {
    let pull_options = PullOptions {
        trust_unsigned: ctx.policy.trust_unsigned,
        trusted_public_keys: ctx.policy.trusted_public_keys.clone(),
    };
    let mut transferred_by_path: BTreeMap<StorePath<String>, u64> = BTreeMap::new();

    // Reverse BFS discovery order imports dependencies before dependents.
    for member in discovered.into_iter().rev() {
        let cache = &ctx.active_caches[member.active_cache_index];
        let pull_report = crunch_store::import_paths_from_http_cache(
            ctx.store,
            &cache.base_url,
            std::slice::from_ref(&member.path),
            &pull_options,
        )
        .await
        .map_err(|error| PreBuildSubstitutionError::Store(error.to_string()))?;

        let stat = &mut per_cache[cache.stats_index];
        if pull_report.skipped_hash_mismatch_count > 0 {
            stat.hash_mismatches = stat.hash_mismatches.saturating_add(pull_report.skipped_hash_mismatch_count);
            return Ok(None);
        }
        if pull_report.skipped_untrusted_count > 0 {
            stat.untrusted_rejections =
                stat.untrusted_rejections.saturating_add(pull_report.skipped_untrusted_count);
            admission_events.push(CacheAdmissionEvent {
                cache_identity: Some(cache.meta.cache_identity.clone()),
                reason: CacheAdmissionReason::UntrustedSignature,
                fallback: !ctx.policy.fail_on_untrusted_signature,
            });
            return Ok(None);
        }
        let is_admitted = pull_report.imported_count > 0 || pull_report.skipped_already_present_count > 0;
        if !is_admitted {
            stat.transport_errors = stat.transport_errors.saturating_add(1);
            return Ok(None);
        }
        let bytes = if pull_report.total_nar_bytes > 0 {
            pull_report.total_nar_bytes
        } else {
            member.nar_size_bytes
        };
        stat.transferred_bytes = stat.transferred_bytes.saturating_add(bytes);
        admission_events.push(CacheAdmissionEvent {
            cache_identity: Some(cache.meta.cache_identity.clone()),
            reason: CacheAdmissionReason::RemoteHit,
            fallback: false,
        });
        transferred_by_path.insert(member.path, bytes);
    }

    Ok(Some(transferred_by_path))
}

async fn persist_substituted_output_attestations(
    store: &StoreHandle,
    outputs: &BTreeMap<String, StorePath<String>>,
    transferred_by_path: &BTreeMap<StorePath<String>, u64>,
    report: &mut PreBuildSubstitutionReport,
) -> Result<(), PreBuildSubstitutionError> {
    for (output_name, output_path) in outputs {
        let Some(path_info) = store
            .pathinfo_service()
            .get(*output_path.digest())
            .await
            .map_err(|error| PreBuildSubstitutionError::Store(format!("reading substituted PathInfo: {error}")))?
        else {
            continue;
        };
        crunch_store::persist_artifact_attestation(
            store.state_dir(),
            store.store_dir(),
            &path_info,
            output_name,
            None,
        )
        .await
        .map_err(|error| PreBuildSubstitutionError::Store(format!("persisting substituted attestation: {error}")))?;
        let transferred_bytes = transferred_by_path.get(output_path).copied().unwrap_or(path_info.nar_size);
        report.substituted_outputs.insert(
            output_path.clone(),
            OutputSubstitutionReport {
                mode: OutputSubstitutionMode::Full,
                transferred_bytes,
                reused_bytes: 0,
                fallback_reason: None,
                metadata_reused: false,
            },
        );
    }
    Ok(())
}

/// Probe Priority-ordered substituters for a graph of predicted derivations,
/// pulling complete signed cross-cache closures and registering outputs into
/// local `PathInfo` before `crunch-build` spawns any sandbox builders.
///
/// Strictly performs zero network calls when `policy.is_no_substitute` is true
/// or `policy.substituter_urls` is empty.
pub async fn substitute_predicted_derivations(
    store: &StoreHandle,
    targets: &[PredictedDerivationTarget],
    policy: &PreBuildSubstitutionPolicy,
    source_admission: Option<&dyn StoreSourceAdmission>,
) -> Result<PreBuildSubstitutionReport, PreBuildSubstitutionError> {
    if policy.is_no_substitute || policy.substituter_urls.is_empty() {
        return Ok(PreBuildSubstitutionReport::disabled());
    }
    if !policy.store_prefix.starts_with('/') {
        return Err(PreBuildSubstitutionError::InvalidConfig(format!(
            "store prefix must be absolute: {}",
            policy.store_prefix
        )));
    }
    if policy.max_closure_members == 0 {
        return Err(PreBuildSubstitutionError::InvalidConfig("max_closure_members must be positive".to_string()));
    }

    let agent = build_probe_agent();
    let (active_caches, mut per_cache, mut admission_events, _leases) =
        probe_and_prioritize_substituters(&agent, policy, source_admission).await?;

    let mut report = PreBuildSubstitutionReport {
        is_substitution_enabled: true,
        ordered_substituters: active_caches.iter().map(|entry| entry.meta.clone()).collect(),
        per_cache: Vec::new(),
        substituted_outputs: BTreeMap::new(),
        substituted_paths: Vec::new(),
        skipped_builds: 0,
        already_local_count: 0,
        admission_events: Vec::new(),
    };

    if active_caches.is_empty() || targets.is_empty() {
        report.per_cache = per_cache;
        report.admission_events = admission_events;
        return Ok(report);
    }

    let targets_by_drv: BTreeMap<StorePath<String>, &PredictedDerivationTarget> =
        targets.iter().map(|target| (target.drv_path.clone(), target)).collect();
    let mut queue: VecDeque<StorePath<String>> = targets.iter().map(|target| target.drv_path.clone()).collect();
    let mut visited_drvs: BTreeSet<StorePath<String>> = BTreeSet::new();
    let mut recorded_paths: BTreeSet<String> = BTreeSet::new();
    let mut memo = NegativeMissMemo::new();

    let ctx = ClosureProbeContext {
        store,
        agent: &agent,
        active_caches: &active_caches,
        policy,
    };

    let max_drvs = usize::try_from(MAX_PREBUILD_DERIVATIONS).unwrap_or(usize::MAX);
    for _ in 0..max_drvs {
        let Some(drv_path) = queue.pop_front() else {
            break;
        };
        if !visited_drvs.insert(drv_path.clone()) {
            continue;
        }
        let Some(target) = targets_by_drv.get(&drv_path).copied() else {
            continue;
        };
        if target.outputs.is_empty() {
            continue;
        }
        let mut is_all_local = true;
        for output_path in target.outputs.values() {
            if !local_path_is_complete_and_trusted(store, output_path, policy).await? {
                is_all_local = false;
                break;
            }
        }
        if is_all_local {
            report.already_local_count = report.already_local_count.saturating_add(1);
            continue;
        }

        let discovered = {
            let mut probe_state = ClosureProbeState {
                memo: &mut memo,
                per_cache: &mut per_cache,
                admission_events: &mut admission_events,
            };
            discover_cross_cache_closure(&ctx, &mut probe_state, &target.outputs).await?
        };

        let Some(discovered_members) = discovered else {
            for dep_drv in &target.input_derivations {
                if !visited_drvs.contains(dep_drv) {
                    queue.push_back(dep_drv.clone());
                }
            }
            continue;
        };

        let imported = import_discovered_closure(&ctx, &mut per_cache, &mut admission_events, discovered_members).await?;
        let Some(transferred_by_path) = imported else {
            for dep_drv in &target.input_derivations {
                if !visited_drvs.contains(dep_drv) {
                    queue.push_back(dep_drv.clone());
                }
            }
            continue;
        };

        for path in transferred_by_path.keys() {
            let text = path.to_string();
            if recorded_paths.insert(text.clone()) {
                report.substituted_paths.push(text);
            }
        }
        persist_substituted_output_attestations(store, &target.outputs, &transferred_by_path, &mut report).await?;
        report.skipped_builds = report.skipped_builds.saturating_add(1);
    }

    report.per_cache = per_cache;
    report.admission_events = admission_events;
    debug_assert!(report.per_cache.len() >= report.ordered_substituters.len());
    Ok(report)
}

/// Extract predicted non-FOD, non-CA derivation targets from a Nickel build file.
fn evaluate_predicted_derivation_targets(
    config: &crunch_pipeline::BuildConfig,
) -> Option<Vec<PredictedDerivationTarget>> {
    let mut session = crunch_eval::session::EvaluationSession::open_file(&config.file, &config.import_paths).ok()?;
    let roots = session.force_all_roots::<crunch_glue::CrunchDerivation>().ok()?;
    if roots.is_empty() {
        return None;
    }

    let mut conversion_cache = crunch_glue::ConversionCache::new(&config.store_dir);
    let mut root_drv_paths = Vec::with_capacity(roots.len());
    for (_, root) in &roots {
        let (drv_path, _) = crunch_glue::convert(root, &mut conversion_cache).ok()?;
        root_drv_paths.push(drv_path);
    }

    let mut entries_by_drv: BTreeMap<StorePath<String>, PredictedDerivationTarget> = BTreeMap::new();
    for (drv_path, _, derivation, _, _, _) in conversion_cache.iter_entries() {
        let is_fod = derivation.outputs.values().any(|output| output.ca_hash.is_some());
        if is_fod {
            continue;
        }
        let mut concrete_outputs = BTreeMap::new();
        let mut is_all_concrete = !derivation.outputs.is_empty();
        for (output_name, output) in &derivation.outputs {
            let Some(path) = &output.path else {
                is_all_concrete = false;
                break;
            };
            concrete_outputs.insert(output_name.clone(), path.clone());
        }
        if !is_all_concrete {
            continue;
        }
        let input_derivations: Vec<StorePath<String>> = derivation.input_derivations.keys().cloned().collect();
        entries_by_drv.insert(
            drv_path.clone(),
            PredictedDerivationTarget {
                drv_path: drv_path.clone(),
                outputs: concrete_outputs,
                input_derivations,
            },
        );
    }

    let mut ordered = Vec::with_capacity(entries_by_drv.len());
    for root_path in root_drv_paths {
        if let Some(target) = entries_by_drv.remove(&root_path) {
            ordered.push(target);
        }
    }
    ordered.extend(entries_by_drv.into_values());
    Some(ordered)
}

async fn acquire_prebuild_mutation_guard(
    state_dir: &std::path::Path,
) -> Result<crunch_store::StoreMutationGuard, PreBuildSubstitutionError> {
    let max_polls = STORE_MUTATION_LOCK_TIMEOUT_MS / STORE_MUTATION_LOCK_POLL_MS;
    for poll_index in 0..max_polls {
        if let Some(guard) =
            crunch_store::StoreMutationGuard::try_acquire_nonblocking(state_dir, "pre-build-substitution")
                .map_err(|error| PreBuildSubstitutionError::Store(format!("acquiring store lock: {error}")))?
        {
            return Ok(guard);
        }
        if poll_index.saturating_add(1) < max_polls {
            tokio::time::sleep(Duration::from_millis(STORE_MUTATION_LOCK_POLL_MS)).await;
        }
    }
    Err(PreBuildSubstitutionError::Store("timed out waiting for store mutation lock".to_string()))
}

/// Run multi-substituter pre-build substitution for a [`crunch_pipeline::BuildConfig`].
///
/// Opens the local store cleanly under the store mutation guard, probes
/// Priority-ordered caches, pulls full cross-cache signed closures for predicted
/// outputs, persists attestations, and drops the store handle BEFORE returning
/// so `crunch_pipeline::build` acquires the store with zero lock contention.
pub async fn run_pre_build_substitution_for_config(
    config: &crunch_pipeline::BuildConfig,
) -> Result<PreBuildSubstitutionReport, PreBuildSubstitutionError> {
    if config.substituter_urls.is_empty() {
        return Ok(PreBuildSubstitutionReport::disabled());
    }
    // Preserve fail-closed StoreSourceAdmission enforcement: when no admission
    // authority is configured, defer directly to crunch_pipeline::build so
    // StoreHandle::open emits the canonical `store-source-admission-required`.
    if config.source_admission.is_none() {
        return Ok(PreBuildSubstitutionReport::disabled());
    }
    let Some(targets) = evaluate_predicted_derivation_targets(config) else {
        return Ok(PreBuildSubstitutionReport::disabled());
    };
    if targets.is_empty() {
        return Ok(PreBuildSubstitutionReport::disabled());
    }

    let _mutation_guard = acquire_prebuild_mutation_guard(&config.state_dir).await?;
    let store_config = StoreConfig {
        backend: config.backend,
        state_dir: config.state_dir.clone(),
        output_dir: config.output_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: if config.hermeticity_mode.is_strict() {
            crunch_store::StoreFallbackMode::Strict
        } else {
            crunch_store::StoreFallbackMode::Practical
        },
        store_dir: config.store_dir.clone(),
        base_state_dirs: config.base_state_dirs.clone(),
        source_admission: config.source_admission.clone(),
    };
    let store = if config.base_state_dirs.is_empty() {
        StoreHandle::open(store_config).await
    } else {
        StoreHandle::open_overlay(store_config).await
    }
    .map_err(|error| PreBuildSubstitutionError::Store(error.to_string()))?;

    let policy = PreBuildSubstitutionPolicy {
        substituter_urls: config.substituter_urls.clone(),
        is_no_substitute: false,
        store_prefix: config.store_dir.clone(),
        trusted_public_keys: config.trusted_keys.clone(),
        trust_unsigned: config.trust_unsigned,
        fail_on_untrusted_signature: false,
        max_closure_members: MAX_PREBUILD_CLOSURE_MEMBERS,
    };
    let report =
        substitute_predicted_derivations(&store, &targets, &policy, config.source_admission.as_deref()).await?;
    drop(store);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use crunch_store::metadata_cache::AdmissionSummary;
    use crunch_store::metadata_cache::DEFAULT_METADATA_TTL_SECS;
    use crunch_store::metadata_cache::MetadataSchemaVersion;
    use crunch_store::metadata_cache::MetadataValidity;
    use crunch_store::metadata_cache::NEGATIVE_MISS_TTL_SECS;
    use crunch_store::metadata_cache::RefreshPolicy;
    use crunch_store::metadata_cache::check_metadata_validity;
    use crunch_store::metadata_cache::metadata_ttl_for_class;
    use crunch_store::metadata_cache::new_metadata_entry;

    use super::*;

    const VALID_DIGEST: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    const STORE_PREFIX: &str = "/mantle/store";
    const _: () = assert!(NEGATIVE_MISS_TTL_SECS < DEFAULT_METADATA_TTL_SECS);

    fn parse_fixture(raw_urls: &[String], policy: (&str, &str)) -> Result<CacheCandidateSet, CacheCandidateError> {
        parse_cache_candidate_set(CacheCandidateSetRequest {
            raw_urls,
            store_prefix: policy.0,
            trust_policy_digest: policy.1,
        })
    }

    fn candidate(identity: &str, priority: u32) -> CacheCandidate {
        CacheCandidate {
            cache_identity: identity.to_string(),
            priority,
            trust_policy_digest: VALID_DIGEST.to_string(),
            store_prefix: STORE_PREFIX.to_string(),
            requires_network: !identity.starts_with("file://"),
        }
    }

    // ── sanitize_cache_identity ────────────────────────────────────

    #[test]
    fn sanitize_strips_query_fragment_and_userinfo() {
        let identity = sanitize_cache_identity("https://user:pass@cache.example.com/path?secret=1#frag").unwrap();
        assert_eq!(identity, "https://cache.example.com/path");
    }

    #[test]
    fn sanitize_preserves_port() {
        let identity = sanitize_cache_identity("https://cache.example.com:8080/path").unwrap();
        assert_eq!(identity, "https://cache.example.com:8080/path");
    }

    #[test]
    fn sanitize_strips_trailing_slash_root() {
        let identity = sanitize_cache_identity("https://cache.example.com/").unwrap();
        assert_eq!(identity, "https://cache.example.com");
    }

    #[test]
    fn sanitize_rejects_missing_scheme() {
        assert!(sanitize_cache_identity("cache.example.com/path").is_none());
    }

    #[test]
    fn sanitize_rejects_missing_host_and_scheme() {
        assert!(sanitize_cache_identity("cache.example.com/path").is_none());
        assert!(sanitize_cache_identity("not-a-url").is_none());
    }

    // ── parse_cache_candidate_set ──────────────────────────────────

    #[test]
    fn parse_orders_candidates_by_configuration_order() {
        let urls = vec![
            "https://cache-a.example.com".to_string(),
            "https://cache-b.example.com".to_string(),
        ];
        let set = parse_fixture(&urls, (STORE_PREFIX, VALID_DIGEST)).unwrap();
        assert_eq!(set.candidates.len(), 2);
        assert_eq!(set.candidates[0].cache_identity, "https://cache-a.example.com");
        assert_eq!(set.candidates[0].priority, 0);
        assert_eq!(set.candidates[1].cache_identity, "https://cache-b.example.com");
        assert_eq!(set.candidates[1].priority, 1);
    }

    #[test]
    fn parse_deduplicates_same_identity_same_trust() {
        let urls = vec![
            "https://cache.example.com?k=1".to_string(),
            "https://cache.example.com?k=2".to_string(),
        ];
        let set = parse_fixture(&urls, (STORE_PREFIX, VALID_DIGEST)).unwrap();
        assert_eq!(set.candidates.len(), 1);
    }

    #[test]
    fn parse_rejects_malformed_url() {
        let urls = vec!["not a url".to_string()];
        let err = parse_fixture(&urls, (STORE_PREFIX, VALID_DIGEST)).unwrap_err();
        assert!(matches!(err, CacheCandidateError::MalformedUrl { index: 0, .. }));
    }

    #[test]
    fn parse_rejects_too_many_candidates() {
        let urls: Vec<String> =
            (0..MAX_CACHE_CANDIDATES + 1).map(|i| format!("https://cache-{i}.example.com")).collect();
        let err = parse_fixture(&urls, (STORE_PREFIX, VALID_DIGEST)).unwrap_err();
        assert!(matches!(err, CacheCandidateError::TooManyCandidates { .. }));
    }

    #[test]
    fn parse_rejects_invalid_store_prefix() {
        let urls = vec!["https://cache.example.com".to_string()];
        let err = parse_fixture(&urls, ("relative/path", VALID_DIGEST)).unwrap_err();
        assert!(matches!(err, CacheCandidateError::InvalidStorePrefix(_)));
    }

    #[test]
    fn parse_rejects_invalid_trust_policy_digest() {
        let urls = vec!["https://cache.example.com".to_string()];
        let err = parse_fixture(&urls, (STORE_PREFIX, "not-a-digest")).unwrap_err();
        assert!(matches!(err, CacheCandidateError::InvalidTrustPolicyDigest));
    }

    #[test]
    fn parse_marks_file_url_as_not_requiring_network() {
        let urls = vec!["file:///tmp/cache".to_string()];
        let set = parse_fixture(&urls, (STORE_PREFIX, VALID_DIGEST)).unwrap();
        assert!(!set.candidates[0].requires_network);
    }

    #[test]
    fn parse_marks_https_url_as_requiring_network() {
        let urls = vec!["https://cache.example.com".to_string()];
        let set = parse_fixture(&urls, (STORE_PREFIX, VALID_DIGEST)).unwrap();
        assert!(set.candidates[0].requires_network);
    }

    // ── candidates_have_trust_conflict ─────────────────────────────

    #[test]
    fn trust_conflict_detected_for_same_identity_different_digest() {
        let mut a = candidate("https://cache.example.com", 0);
        let b = candidate("https://cache.example.com", 1);
        a.trust_policy_digest = "1111111111111111111111111111111111111111111111111111111111111111".to_string();
        assert!(candidates_have_trust_conflict(&a, &b));
    }

    #[test]
    fn no_trust_conflict_for_different_identity() {
        let a = candidate("https://cache-a.example.com", 0);
        let b = candidate("https://cache-b.example.com", 1);
        assert!(!candidates_have_trust_conflict(&a, &b));
    }

    #[test]
    fn no_trust_conflict_for_same_identity_same_digest() {
        let a = candidate("https://cache.example.com", 0);
        let b = candidate("https://cache.example.com", 1);
        assert!(!candidates_have_trust_conflict(&a, &b));
    }

    // ── CacheAdmissionReason ───────────────────────────────────────

    #[test]
    fn admission_reason_is_hit_classifies_local_and_remote() {
        assert!(CacheAdmissionReason::LocalHit.is_hit());
        assert!(CacheAdmissionReason::RemoteHit.is_hit());
        assert!(!CacheAdmissionReason::Miss.is_hit());
        assert!(!CacheAdmissionReason::LocalCastoreIncomplete.is_hit());
    }

    #[test]
    fn admission_reason_as_str_is_stable() {
        assert_eq!(CacheAdmissionReason::LocalCastoreIncomplete.as_str(), "local-castore-incomplete");
        assert_eq!(CacheAdmissionReason::OfflineNetworkRequired.as_str(), "offline-network-required");
        assert_eq!(CacheAdmissionReason::DuplicateIdentityTrustMismatch.as_str(), "duplicate-identity-trust-mismatch");
    }

    // ── split_substituter_urls ────────────────────────────────────

    #[test]
    fn split_substituter_urls_splits_commas_and_trims() {
        let urls = split_substituter_urls("https://a.example.com, https://b.example.com");
        assert_eq!(urls, vec!["https://a.example.com", "https://b.example.com"]);
    }

    #[test]
    fn split_substituter_urls_skips_empty_entries() {
        let urls = split_substituter_urls("https://a.example.com,,");
        assert_eq!(urls, vec!["https://a.example.com"]);
    }

    #[test]
    fn split_substituter_urls_returns_single() {
        let urls = split_substituter_urls("https://cache.nixos.org");
        assert_eq!(urls, vec!["https://cache.nixos.org"]);
    }

    #[test]
    fn split_substituter_urls_returns_empty_for_empty_input() {
        assert!(split_substituter_urls("").is_empty());
        assert!(split_substituter_urls(",,").is_empty());
    }

    // ── CacheAdmissionEvent ────────────────────────────────────────

    #[test]
    fn admission_event_serializes_stable_reason_code() {
        let event = CacheAdmissionEvent {
            cache_identity: Some("https://cache.example.com".to_string()),
            reason: CacheAdmissionReason::UntrustedSignature,
            fallback: false,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"reason\":\"untrusted-signature\""));
        assert!(json.contains("\"fallback\":false"));
    }

    // ── Metadata cache (I3) ───────────────────────────────────────

    fn meta_candidate() -> CacheCandidate {
        CacheCandidate {
            cache_identity: "https://cache.example.com".to_string(),
            priority: 0,
            trust_policy_digest: VALID_DIGEST.to_string(),
            store_prefix: STORE_PREFIX.to_string(),
            requires_network: true,
        }
    }

    #[test]
    fn metadata_class_as_str_is_stable() {
        assert_eq!(MetadataClass::Narinfo.as_str(), "narinfo");
        assert_eq!(MetadataClass::NegativeMiss.as_str(), "negative-miss");
        assert_eq!(MetadataClass::CachePreflight.as_str(), "cache-preflight");
        assert_eq!(MetadataClass::DeltaCapability.as_str(), "delta-capability");
    }

    #[test]
    fn metadata_schema_version_current_is_one() {
        assert_eq!(MetadataSchemaVersion::CURRENT, MetadataSchemaVersion(1));
    }

    #[test]
    fn build_metadata_cache_key_includes_all_dimensions() {
        let candidate = meta_candidate();
        let key = build_metadata_cache_key_from_candidate(&candidate, "abc123", MetadataClass::Narinfo);
        assert_eq!(key.cache_identity, "https://cache.example.com");
        assert_eq!(key.trust_policy_digest, VALID_DIGEST);
        assert_eq!(key.store_prefix, STORE_PREFIX);
        assert_eq!(key.output_digest, "abc123");
        assert_eq!(key.metadata_class, MetadataClass::Narinfo);
        assert_eq!(key.schema_version, MetadataSchemaVersion(1));
    }

    #[test]
    fn metadata_ttl_negative_miss_is_shorter() {
        assert_eq!(metadata_ttl_for_class(MetadataClass::NegativeMiss), NEGATIVE_MISS_TTL_SECS);
        assert_eq!(metadata_ttl_for_class(MetadataClass::Narinfo), DEFAULT_METADATA_TTL_SECS);
    }

    #[test]
    fn new_metadata_entry_sets_expiry_from_ttl() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "digest", MetadataClass::Narinfo);
        let entry = new_metadata_entry(key.clone(), 1000, "probe ok".to_string());
        assert_eq!(entry.created_at_secs, 1000);
        assert_eq!(entry.expires_at_secs, 1000 + DEFAULT_METADATA_TTL_SECS);
        assert_eq!(entry.detail, "probe ok");
        assert_eq!(entry.key.output_digest, "digest");
    }

    #[test]
    fn check_metadata_validity_returns_fresh_for_matching_entry() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let entry = new_metadata_entry(key.clone(), 1000, String::new());
        let validity =
            check_metadata_validity(&entry, &key, 1000 + DEFAULT_METADATA_TTL_SECS - 1, RefreshPolicy::Normal);
        assert_eq!(validity, MetadataValidity::Fresh);
        assert!(validity.is_reusable());
    }

    #[test]
    fn check_metadata_validity_expired_when_past_expiry() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let entry = new_metadata_entry(key.clone(), 1000, String::new());
        let validity =
            check_metadata_validity(&entry, &key, 1000 + DEFAULT_METADATA_TTL_SECS + 1, RefreshPolicy::Normal);
        assert_eq!(validity, MetadataValidity::Expired);
        assert!(!validity.is_reusable());
    }

    #[test]
    fn check_metadata_validity_force_refresh_bypasses_fresh_entry() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let entry = new_metadata_entry(key.clone(), 1000, String::new());
        let validity = check_metadata_validity(&entry, &key, 1000, RefreshPolicy::ForceRefresh);
        assert_eq!(validity, MetadataValidity::ExplicitRefresh);
        assert!(!validity.is_reusable());
    }

    #[test]
    fn check_metadata_validity_detects_schema_mismatch() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let mut entry = new_metadata_entry(key.clone(), 1000, String::new());
        entry.key.schema_version = MetadataSchemaVersion(999);
        let validity = check_metadata_validity(&entry, &key, 1000, RefreshPolicy::Normal);
        assert_eq!(validity, MetadataValidity::SchemaMismatch);
    }

    #[test]
    fn check_metadata_validity_detects_trust_policy_mismatch() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let mut entry = new_metadata_entry(key.clone(), 1000, String::new());
        entry.key.trust_policy_digest = "0000000000000000000000000000000000000000000000000000000000000000".to_string();
        let validity = check_metadata_validity(&entry, &key, 1000, RefreshPolicy::Normal);
        assert_eq!(validity, MetadataValidity::TrustPolicyMismatch);
    }

    #[test]
    fn check_metadata_validity_detects_store_prefix_mismatch() {
        let mut key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let entry = new_metadata_entry(key.clone(), 1000, String::new());
        key.store_prefix = "/different/store".to_string();
        let validity = check_metadata_validity(&entry, &key, 1000, RefreshPolicy::Normal);
        assert_eq!(validity, MetadataValidity::StorePrefixMismatch);
    }

    #[test]
    fn check_metadata_validity_detects_identity_mismatch() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let mut entry = new_metadata_entry(key.clone(), 1000, String::new());
        entry.key.cache_identity = "https://other.cache".to_string();
        let validity = check_metadata_validity(&entry, &key, 1000, RefreshPolicy::Normal);
        assert_eq!(validity, MetadataValidity::CacheIdentityMismatch);
    }

    #[test]
    fn check_metadata_validity_detects_output_digest_mismatch() {
        let key = build_metadata_cache_key_from_candidate(&meta_candidate(), "dig", MetadataClass::Narinfo);
        let mut entry = new_metadata_entry(key.clone(), 1000, String::new());
        entry.key.output_digest = "wrong-digest".to_string();
        let validity = check_metadata_validity(&entry, &key, 1000, RefreshPolicy::Normal);
        assert_eq!(validity, MetadataValidity::OutputDigestMismatch);
    }

    #[test]
    fn admission_summary_from_reason_does_not_claim_metadata_reuse() {
        let summary = AdmissionSummary::from_reason("miss");
        assert_eq!(summary.reason, "miss");
        assert!(!summary.metadata_reused);
        assert!(summary.metadata_validity.is_none());
    }

    #[test]
    fn admission_summary_with_reused_metadata_records_validity() {
        let summary = AdmissionSummary::with_reused_metadata("remote-hit", MetadataValidity::Fresh);
        assert_eq!(summary.reason, "remote-hit");
        assert!(summary.metadata_reused);
        assert_eq!(summary.metadata_validity, Some(MetadataValidity::Fresh));
    }

    #[test]
    fn metadata_validity_as_str_is_stable() {
        assert_eq!(MetadataValidity::Fresh.as_str(), "fresh");
        assert_eq!(MetadataValidity::Expired.as_str(), "expired");
        assert_eq!(MetadataValidity::ExplicitRefresh.as_str(), "explicit-refresh");
        assert_eq!(MetadataValidity::Missing.as_str(), "missing");
        assert_eq!(MetadataValidity::SchemaMismatch.as_str(), "schema-mismatch");
        assert_eq!(MetadataValidity::TrustPolicyMismatch.as_str(), "trust-policy-mismatch");
        assert_eq!(MetadataValidity::StorePrefixMismatch.as_str(), "store-prefix-mismatch");
        assert_eq!(MetadataValidity::CacheIdentityMismatch.as_str(), "cache-identity-mismatch");
        assert_eq!(MetadataValidity::OutputDigestMismatch.as_str(), "output-digest-mismatch");
    }

    // ── Multi-substituter pure core tests (Gap #2) ────────────────

    #[test]
    fn parse_nix_cache_info_extracts_store_dir_mass_query_and_priority() {
        let info = parse_nix_cache_info(
            "# comment\nStoreDir: /nix/store\nWantMassQuery: 1\nPriority: 15\n",
        );
        assert_eq!(info.store_dir.as_deref(), Some("/nix/store"));
        assert!(info.want_mass_query);
        assert_eq!(info.priority, Some(15));
        assert_eq!(info.effective_priority(), 15);
    }

    #[test]
    fn parse_nix_cache_info_defaults_priority_to_forty_when_omitted() {
        let info = parse_nix_cache_info("StoreDir: /mantle/store\nWantMassQuery: 0\n");
        assert_eq!(info.store_dir.as_deref(), Some("/mantle/store"));
        assert!(!info.want_mass_query);
        assert_eq!(info.priority, None);
        assert_eq!(info.effective_priority(), DEFAULT_SUBSTITUTER_PRIORITY);
    }

    #[test]
    fn order_substituters_by_priority_sorts_ascending_with_config_tie_breaker() {
        let ordered = order_substituters_by_priority(vec![
            PrioritizedSubstituter {
                url: "http://127.0.0.1:4001".to_string(),
                cache_identity: "http://127.0.0.1:4001".to_string(),
                priority: 40,
                config_index: 0,
                store_dir: Some("/nix/store".to_string()),
                want_mass_query: true,
            },
            PrioritizedSubstituter {
                url: "http://127.0.0.1:4002".to_string(),
                cache_identity: "http://127.0.0.1:4002".to_string(),
                priority: 10,
                config_index: 1,
                store_dir: Some("/nix/store".to_string()),
                want_mass_query: true,
            },
            PrioritizedSubstituter {
                url: "http://127.0.0.1:4003".to_string(),
                cache_identity: "http://127.0.0.1:4003".to_string(),
                priority: 10,
                config_index: 2,
                store_dir: Some("/nix/store".to_string()),
                want_mass_query: true,
            },
        ]);
        assert_eq!(ordered[0].cache_identity, "http://127.0.0.1:4002");
        assert_eq!(ordered[1].cache_identity, "http://127.0.0.1:4003");
        assert_eq!(ordered[2].cache_identity, "http://127.0.0.1:4001");
    }

    #[test]
    fn resolve_effective_substituters_enforces_no_substitute_and_env_fallback() {
        let cli = vec!["http://127.0.0.1:5000".to_string()];
        assert!(resolve_effective_substituters(&cli, Some("http://127.0.0.1:6000"), true).is_empty());
        assert_eq!(
            resolve_effective_substituters(&cli, Some("http://127.0.0.1:6000"), false),
            vec!["http://127.0.0.1:5000"]
        );
        assert_eq!(
            resolve_effective_substituters(&[], Some("http://127.0.0.1:6000, http://127.0.0.1:6001"), false),
            vec!["http://127.0.0.1:6000", "http://127.0.0.1:6001"]
        );
        assert!(resolve_effective_substituters(&[], None, false).is_empty());
    }

    #[test]
    fn negative_miss_memo_isolates_caches_and_enforces_bound() {
        let mut memo = NegativeMissMemo::with_limit(2);
        memo.record_negative_miss("http://127.0.0.1:1001", "hash-a");
        assert!(memo.is_negative_miss("http://127.0.0.1:1001", "hash-a"));
        assert!(!memo.is_negative_miss("http://127.0.0.1:1002", "hash-a"));

        memo.record_negative_miss("http://127.0.0.1:1001", "hash-b");
        memo.record_negative_miss("http://127.0.0.1:1001", "hash-c");
        assert_eq!(memo.entry_count(), 2);
        assert!(!memo.is_negative_miss("http://127.0.0.1:1001", "hash-a"));
        assert!(memo.is_negative_miss("http://127.0.0.1:1001", "hash-c"));
    }

    #[test]
    fn prebuild_report_human_summary_formats_structured_per_cache_stats() {
        assert!(PreBuildSubstitutionReport::disabled().format_human_summary().is_empty());
        let mut cache_stat = CacheSubstitutionStats::new("http://127.0.0.1:8080".to_string(), 10);
        cache_stat.hits = 2;
        cache_stat.misses = 1;
        cache_stat.negative_memo_hits = 1;
        cache_stat.transferred_bytes = 2048;
        let report = PreBuildSubstitutionReport {
            is_substitution_enabled: true,
            ordered_substituters: Vec::new(),
            per_cache: vec![cache_stat],
            substituted_outputs: BTreeMap::new(),
            substituted_paths: vec!["/nix/store/aaa-demo".to_string()],
            skipped_builds: 1,
            already_local_count: 0,
            admission_events: Vec::new(),
        };
        let lines = report.format_human_summary();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("skipped_builds=1"));
        assert!(lines[0].contains("hits=2"));
        assert!(lines[1].contains("cache=http://127.0.0.1:8080"));
        assert!(lines[1].contains("priority=10"));
        assert!(lines[1].contains("negative_memo_hits=1"));
        assert!(lines[1].contains("transferred_bytes=2048"));
    }

    // ── Loopback HTTP multi-substituter + Builder E2E tests ───────

    #[derive(Debug)]
    struct AllowTestSubstituterAdmission;

    #[derive(Debug)]
    struct TestSubstituterLease;

    impl StoreSourceLease for TestSubstituterLease {}

    impl StoreSourceAdmission for AllowTestSubstituterAdmission {
        fn admit(
            &self,
            _source: StoreSource<'_>,
            _store_prefix: &str,
        ) -> Result<Arc<dyn StoreSourceLease>, crunch_store::Error> {
            Ok(Arc::new(TestSubstituterLease))
        }
    }

    struct LoopbackNixCache {
        base_url: String,
        total_requests: Arc<std::sync::atomic::AtomicU32>,
        narinfo_requests: Arc<std::sync::Mutex<Vec<String>>>,
        nar_requests: Arc<std::sync::atomic::AtomicU32>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        addr: std::net::SocketAddr,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl LoopbackNixCache {
        fn start(files: BTreeMap<String, Vec<u8>>) -> Self {
            use std::io::BufRead as _;
            use std::io::BufReader;
            use std::io::Write as _;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback cache");
            let addr = listener.local_addr().expect("local addr");
            listener.set_nonblocking(true).expect("nonblocking listener");

            let total_requests = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let narinfo_requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let nar_requests = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

            let total_clone = Arc::clone(&total_requests);
            let narinfo_clone = Arc::clone(&narinfo_requests);
            let nar_clone = Arc::clone(&nar_requests);
            let stop_clone = Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                while !stop_clone.load(std::sync::atomic::Ordering::Acquire) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(_) => break,
                    };
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                        continue;
                    }
                    // Drain request headers until blank line.
                    loop {
                        let mut header_line = String::new();
                        match reader.read_line(&mut header_line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) if header_line == "\r\n" || header_line == "\n" => break,
                            Ok(_) => {}
                        }
                    }
                    let req_path = request_line.split_whitespace().nth(1).unwrap_or("/");
                    if req_path == "/__shutdown" {
                        break;
                    }
                    total_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if req_path.ends_with(".narinfo") {
                        narinfo_clone.lock().unwrap().push(req_path.to_string());
                    } else if req_path.starts_with("/nar/") {
                        nar_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let mut stream = stream;
                    let key = req_path.trim_start_matches('/');
                    if let Some(body) = files.get(key) {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body);
                    } else {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                    let _ = stream.flush();
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                total_requests,
                narinfo_requests,
                nar_requests,
                stop,
                addr,
                handle: Some(handle),
            }
        }

        fn total_requests(&self) -> u32 {
            self.total_requests.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn nar_requests(&self) -> u32 {
            self.nar_requests.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn narinfo_request_count_for(&self, path: &StorePath<String>) -> usize {
            let expected = format!("/{}.narinfo", nixbase32::encode(path.digest()));
            self.narinfo_requests.lock().unwrap().iter().filter(|seen| seen.as_str() == expected).count()
        }
    }

    impl Drop for LoopbackNixCache {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    struct CountingBuildService {
        calls: Arc<std::sync::atomic::AtomicU32>,
        blob_service: Arc<dyn snix_castore::blobservice::BlobService>,
    }

    #[async_trait::async_trait]
    impl snix_build::buildservice::BuildService for CountingBuildService {
        async fn do_build(
            &self,
            request: snix_build::buildservice::BuildRequest,
        ) -> Result<snix_build::buildservice::BuildResult, std::io::Error> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let payload = b"locally-built-output";
            let mut writer = self.blob_service.open_write().await;
            tokio::io::AsyncWriteExt::write_all(&mut writer, payload).await?;
            let digest = writer.close().await?;
            let outputs = request
                .outputs
                .iter()
                .map(|_| snix_build::buildservice::BuildOutput {
                    node: snix_castore::Node::File {
                        digest,
                        size: u64::try_from(payload.len()).unwrap(),
                        executable: false,
                    },
                    output_needles: BTreeSet::new(),
                })
                .collect();
            Ok(snix_build::buildservice::BuildResult {
                outputs,
                log: None,
                timing: None,
            })
        }
    }

    fn make_test_keypair(name: &str, seed_byte: u8) -> crunch_build::signing::KeyPair {
        let raw = ed25519_dalek::SigningKey::from_bytes(&[seed_byte; 32]);
        let verifying_key = VerifyingKey::new(name.to_string(), raw.verifying_key());
        let signing_key = nix_compat::narinfo::SigningKey::new(name.to_string(), raw);
        crunch_build::signing::KeyPair {
            signing_key,
            verifying_key,
        }
    }

    async fn build_signed_cache_entry(
        store_dir: &str,
        store_path: &StorePath<String>,
        payload: &[u8],
        references: &[StorePath<String>],
        keypair: &crunch_build::signing::KeyPair,
    ) -> (String, Vec<u8>, String, Vec<u8>) {
        use sha2::Digest as _;
        use snix_castore::blobservice::BlobService as _;

        let bs = Arc::new(snix_castore::blobservice::MemoryBlobService::default());
        let ds = Arc::new(
            snix_castore::directoryservice::RedbDirectoryService::new_temporary(
                "cache-subst-test".to_string(),
                snix_castore::directoryservice::RedbDirectoryServiceConfig::default(),
            )
            .unwrap(),
        );
        let mut writer = bs.open_write().await;
        tokio::io::AsyncWriteExt::write_all(&mut writer, payload).await.unwrap();
        let digest = writer.close().await.unwrap();
        let node = snix_castore::Node::File {
            digest,
            size: u64::try_from(payload.len()).unwrap(),
            executable: false,
        };
        let mut nar_bytes = Vec::new();
        snix_store::nar::write_nar(&mut nar_bytes, &node, bs, ds).await.unwrap();
        let nar_size = u64::try_from(nar_bytes.len()).unwrap();
        let nar_sha256: [u8; 32] = sha2::Sha256::digest(&nar_bytes).into();

        let ref_refs: Vec<nix_compat::store_path::StorePathRef<'_>> =
            references.iter().map(StorePath::as_ref).collect();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &store_path.as_ref(),
            &nar_sha256,
            nar_size,
            ref_refs.iter(),
            store_dir,
        );
        let sig = keypair.signing_key.sign(fp.as_bytes());

        let nar_hash_b32 = nixbase32::encode(&nar_sha256);
        let nar_rel = format!("nar/{nar_hash_b32}.nar");
        let refs_line = if references.is_empty() {
            String::new()
        } else {
            let joined = references.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ");
            format!("References: {joined}\n")
        };
        let narinfo_text = format!(
            "StorePath: {store_dir}/{store_path}\nURL: {nar_rel}\nCompression: none\nFileHash: sha256:{nar_hash_b32}\nFileSize: {nar_size}\nNarHash: sha256:{nar_hash_b32}\nNarSize: {nar_size}\n{refs_line}Sig: {sig}\n"
        );
        let narinfo_key = format!("{}.narinfo", nixbase32::encode(store_path.digest()));
        (narinfo_key, narinfo_text.into_bytes(), nar_rel, nar_bytes)
    }

    fn make_simple_derivation(
        name: &str,
        store_dir: &str,
    ) -> (StorePath<String>, nix_compat::derivation::Derivation, StorePath<String>, crunch_build::DerivationRegistry) {
        let mut conversion_cache = crunch_glue::ConversionCache::new(store_dir);
        let crunch_drv = crunch_glue::CrunchDerivation {
            name: name.to_string(),
            builder: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo built > $out".to_string()],
            env: std::collections::HashMap::new(),
            inputs: Vec::new(),
            outputs: vec!["out".to_string()],
            dynamic_plan_outputs: Vec::new(),
            system: "x86_64-linux".to_string(),
            fixed_output: None,
            addressing_mode: "input-addressed".to_string(),
            provenance: None,
        };
        let (drv_path, drv) = crunch_glue::convert(&crunch_drv, &mut conversion_cache).unwrap();
        let out_path = drv.outputs["out"].path.clone().unwrap();
        let mut registry = crunch_build::DerivationRegistry::new(store_dir);
        crunch_build::populate_registry(&mut registry, conversion_cache.iter_entries());
        (drv_path, drv, out_path, registry)
    }

    async fn open_test_store(root: &std::path::Path, store_dir: &str) -> StoreHandle {
        let state_dir = root.join("state");
        let output_dir = root.join("store");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        let config = StoreConfig {
            backend: crunch_store::StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: store_dir.to_string(),
            base_state_dirs: Vec::new(),
            source_admission: Some(Arc::new(AllowTestSubstituterAdmission)),
        };
        StoreHandle::open(config).await.unwrap()
    }

    #[tokio::test]
    async fn prebuild_substitution_respects_priority_and_skips_builder() {
        const STORE_DIR: &str = "/nix/store";
        let work = tempfile::tempdir().unwrap();
        let keypair = make_test_keypair("priority-cache-1", 11);
        let (drv_path, _drv, out_path, mut registry) = make_simple_derivation("priority-demo", STORE_DIR);

        let (ni_slow, ni_slow_bytes, nar_slow, nar_slow_bytes) =
            build_signed_cache_entry(STORE_DIR, &out_path, b"from-slow-cache", &[], &keypair).await;
        let mut slow_files = BTreeMap::new();
        slow_files.insert("nix-cache-info".to_string(), b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 50\n".to_vec());
        slow_files.insert(ni_slow, ni_slow_bytes);
        slow_files.insert(nar_slow, nar_slow_bytes);
        let slow_cache = LoopbackNixCache::start(slow_files);

        let (ni_fast, ni_fast_bytes, nar_fast, nar_fast_bytes) =
            build_signed_cache_entry(STORE_DIR, &out_path, b"from-fast-cache", &[], &keypair).await;
        let mut fast_files = BTreeMap::new();
        fast_files.insert("nix-cache-info".to_string(), b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 10\n".to_vec());
        fast_files.insert(ni_fast, ni_fast_bytes);
        fast_files.insert(nar_fast, nar_fast_bytes);
        let fast_cache = LoopbackNixCache::start(fast_files);

        let store = open_test_store(work.path(), STORE_DIR).await;
        let target = PredictedDerivationTarget {
            drv_path: drv_path.clone(),
            outputs: BTreeMap::from([("out".to_string(), out_path.clone())]),
            input_derivations: Vec::new(),
        };
        let policy = PreBuildSubstitutionPolicy {
            // Listed slow FIRST, fast SECOND: Priority: 10 must win over Priority: 50!
            substituter_urls: vec![slow_cache.base_url.clone(), fast_cache.base_url.clone()],
            is_no_substitute: false,
            store_prefix: STORE_DIR.to_string(),
            trusted_public_keys: vec![keypair.verifying_key.clone()],
            trust_unsigned: false,
            fail_on_untrusted_signature: false,
            max_closure_members: MAX_PREBUILD_CLOSURE_MEMBERS,
        };

        let report =
            substitute_predicted_derivations(&store, &[target], &policy, Some(&AllowTestSubstituterAdmission))
                .await
                .unwrap();

        assert!(report.is_substitution_enabled);
        assert_eq!(report.ordered_substituters.len(), 2);
        assert_eq!(report.ordered_substituters[0].priority, 10);
        assert_eq!(report.ordered_substituters[0].url, fast_cache.base_url);
        assert_eq!(report.ordered_substituters[1].priority, 50);
        assert_eq!(report.skipped_builds, 1);
        assert_eq!(report.total_hits(), 1);
        assert_eq!(fast_cache.nar_requests(), 1);
        assert_eq!(slow_cache.nar_requests(), 0);
        assert!(!report.format_human_summary().is_empty());

        // Now run real crunch_build::Builder against the same store: builder must NOT execute!
        let build_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let build_service = CountingBuildService {
            calls: Arc::clone(&build_calls),
            blob_service: store.blob_service(),
        };
        let mut builder = crunch_build::Builder::from_store_parts(
            store.into_builder_store_parts(),
            build_service,
            keypair.clone(),
            vec![keypair.verifying_key],
            false,
            false,
        );
        let outcome = builder.build(&drv_path, &mut registry).await.unwrap();
        assert!(outcome.cached, "builder must reuse pre-substituted output");
        assert_eq!(build_calls.load(std::sync::atomic::Ordering::SeqCst), 0, "builder must not run");

        let exported_file = work.path().join("store").join(out_path.to_string());
        assert_eq!(std::fs::read(&exported_file).unwrap(), b"from-fast-cache");
    }

    #[tokio::test]
    async fn prebuild_substitution_resolves_cross_cache_signed_closure_and_memoizes_404s() {
        const STORE_DIR: &str = "/nix/store";
        let work = tempfile::tempdir().unwrap();
        let key_a = make_test_keypair("cache-a-1", 21);
        let key_b = make_test_keypair("cache-b-1", 22);

        let (drv_path, _drv, app_out, mut registry) = make_simple_derivation("cross-cache-app", STORE_DIR);
        let (drv2_path, _drv2, missing_out, _reg2) = make_simple_derivation("cross-cache-miss", STORE_DIR);
        let (drv3_path, _drv3, _other_out, _reg3) = make_simple_derivation("cross-cache-miss-repeat", STORE_DIR);
        let dep_lib = StorePath::<String>::from_name_and_digest_fixed("runtime-dep-lib", [33u8; 20]).unwrap();

        // Cache A (Priority 10): holds ONLY app_out (referencing dep_lib), signed with key_a.
        let (ni_app, ni_app_bytes, nar_app, nar_app_bytes) =
            build_signed_cache_entry(STORE_DIR, &app_out, b"app-binary-content", std::slice::from_ref(&dep_lib), &key_a)
                .await;
        let mut cache_a_files = BTreeMap::new();
        cache_a_files.insert("nix-cache-info".to_string(), b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 10\n".to_vec());
        cache_a_files.insert(ni_app, ni_app_bytes);
        cache_a_files.insert(nar_app, nar_app_bytes);
        let cache_a = LoopbackNixCache::start(cache_a_files);

        // Cache B (Priority 20): holds ONLY dep_lib, signed with key_b.
        let (ni_dep, ni_dep_bytes, nar_dep, nar_dep_bytes) =
            build_signed_cache_entry(STORE_DIR, &dep_lib, b"dep-library-content", &[], &key_b).await;
        let mut cache_b_files = BTreeMap::new();
        cache_b_files.insert("nix-cache-info".to_string(), b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 20\n".to_vec());
        cache_b_files.insert(ni_dep, ni_dep_bytes);
        cache_b_files.insert(nar_dep, nar_dep_bytes);
        let cache_b = LoopbackNixCache::start(cache_b_files);

        let store = open_test_store(work.path(), STORE_DIR).await;
        // Include two distinct derivations probing missing_out so the second hits per-cache 404 negative memoization.
        let targets = vec![
            PredictedDerivationTarget {
                drv_path: drv_path.clone(),
                outputs: BTreeMap::from([("out".to_string(), app_out.clone())]),
                input_derivations: Vec::new(),
            },
            PredictedDerivationTarget {
                drv_path: drv2_path,
                outputs: BTreeMap::from([("out".to_string(), missing_out.clone())]),
                input_derivations: Vec::new(),
            },
            PredictedDerivationTarget {
                drv_path: drv3_path,
                outputs: BTreeMap::from([("out".to_string(), missing_out.clone())]),
                input_derivations: Vec::new(),
            },
        ];
        let policy = PreBuildSubstitutionPolicy {
            substituter_urls: vec![cache_a.base_url.clone(), cache_b.base_url.clone()],
            is_no_substitute: false,
            store_prefix: STORE_DIR.to_string(),
            trusted_public_keys: vec![key_a.verifying_key.clone(), key_b.verifying_key.clone()],
            trust_unsigned: false,
            fail_on_untrusted_signature: false,
            max_closure_members: MAX_PREBUILD_CLOSURE_MEMBERS,
        };

        let report =
            substitute_predicted_derivations(&store, &targets, &policy, Some(&AllowTestSubstituterAdmission))
                .await
                .unwrap();

        assert_eq!(report.skipped_builds, 1);
        assert_eq!(report.substituted_paths.len(), 2);
        assert_eq!(cache_a.nar_requests(), 1);
        assert_eq!(cache_b.nar_requests(), 1);
        assert_eq!(cache_a.narinfo_request_count_for(&dep_lib), 1);
        assert_eq!(
            cache_a.narinfo_request_count_for(&missing_out),
            1,
            "per-cache 404 memo must suppress duplicate narinfo requests to Cache A"
        );
        assert_eq!(
            cache_b.narinfo_request_count_for(&missing_out),
            1,
            "per-cache 404 memo must suppress duplicate narinfo requests to Cache B"
        );
        assert_eq!(report.per_cache[0].negative_memo_hits, 1);
        assert_eq!(report.per_cache[1].negative_memo_hits, 1);

        // Both app_out and dep_lib exist in local PathInfo and on disk!
        assert!(store.pathinfo_service().get(*app_out.digest()).await.unwrap().is_some());
        assert!(store.pathinfo_service().get(*dep_lib.digest()).await.unwrap().is_some());
        assert_eq!(std::fs::read(work.path().join("store").join(app_out.to_string())).unwrap(), b"app-binary-content");
        assert_eq!(std::fs::read(work.path().join("store").join(dep_lib.to_string())).unwrap(), b"dep-library-content");

        // Real crunch_build::Builder skips building app_out with 0 builder calls!
        let build_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let build_service = CountingBuildService {
            calls: Arc::clone(&build_calls),
            blob_service: store.blob_service(),
        };
        let mut builder = crunch_build::Builder::from_store_parts(
            store.into_builder_store_parts(),
            build_service,
            key_a.clone(),
            vec![key_a.verifying_key, key_b.verifying_key],
            false,
            false,
        );
        let outcome = builder.build(&drv_path, &mut registry).await.unwrap();
        assert!(outcome.cached);
        assert_eq!(build_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn prebuild_substitution_no_substitute_makes_zero_http_requests() {
        const STORE_DIR: &str = "/nix/store";
        let work = tempfile::tempdir().unwrap();
        let keypair = make_test_keypair("nosubst-1", 41);
        let (drv_path, _drv, out_path, _registry) = make_simple_derivation("nosubst-demo", STORE_DIR);

        let mut files = BTreeMap::new();
        files.insert("nix-cache-info".to_string(), b"StoreDir: /nix/store\nPriority: 10\n".to_vec());
        let cache = LoopbackNixCache::start(files);

        let store = open_test_store(work.path(), STORE_DIR).await;
        let target = PredictedDerivationTarget {
            drv_path,
            outputs: BTreeMap::from([("out".to_string(), out_path)]),
            input_derivations: Vec::new(),
        };
        let policy = PreBuildSubstitutionPolicy {
            substituter_urls: vec![cache.base_url.clone()],
            is_no_substitute: true,
            store_prefix: STORE_DIR.to_string(),
            trusted_public_keys: vec![keypair.verifying_key],
            trust_unsigned: false,
            fail_on_untrusted_signature: false,
            max_closure_members: MAX_PREBUILD_CLOSURE_MEMBERS,
        };

        let report =
            substitute_predicted_derivations(&store, &[target], &policy, Some(&AllowTestSubstituterAdmission))
                .await
                .unwrap();

        assert!(!report.is_substitution_enabled);
        assert_eq!(report.skipped_builds, 0);
        assert_eq!(cache.total_requests(), 0, "--no-substitute must make zero HTTP requests");
    }

    #[tokio::test]
    async fn prebuild_substitution_rejects_untrusted_signature_fail_closed_and_falls_back_to_build() {
        const STORE_DIR: &str = "/nix/store";
        let work = tempfile::tempdir().unwrap();
        let trusted_key = make_test_keypair("trusted-key-1", 51);
        let attacker_key = make_test_keypair("attacker-key-1", 52);
        let (drv_path, _drv, out_path, mut registry) = make_simple_derivation("untrusted-demo", STORE_DIR);

        let (ni_key, ni_bytes, nar_key, nar_bytes) =
            build_signed_cache_entry(STORE_DIR, &out_path, b"tampered-payload", &[], &attacker_key).await;
        let mut files = BTreeMap::new();
        files.insert("nix-cache-info".to_string(), b"StoreDir: /nix/store\nPriority: 10\n".to_vec());
        files.insert(ni_key, ni_bytes);
        files.insert(nar_key, nar_bytes);
        let cache = LoopbackNixCache::start(files);

        let store = open_test_store(work.path(), STORE_DIR).await;
        let target = PredictedDerivationTarget {
            drv_path: drv_path.clone(),
            outputs: BTreeMap::from([("out".to_string(), out_path.clone())]),
            input_derivations: Vec::new(),
        };

        // 1. Strict fail-on-untrusted policy returns explicit UntrustedSignature error.
        let strict_policy = PreBuildSubstitutionPolicy {
            substituter_urls: vec![cache.base_url.clone()],
            is_no_substitute: false,
            store_prefix: STORE_DIR.to_string(),
            trusted_public_keys: vec![trusted_key.verifying_key.clone()],
            trust_unsigned: false,
            fail_on_untrusted_signature: true,
            max_closure_members: MAX_PREBUILD_CLOSURE_MEMBERS,
        };
        let err = substitute_predicted_derivations(
            &store,
            std::slice::from_ref(&target),
            &strict_policy,
            Some(&AllowTestSubstituterAdmission),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PreBuildSubstitutionError::UntrustedSignature { .. }), "unexpected error: {err}");
        assert_eq!(cache.nar_requests(), 0, "untrusted narinfo must not download NAR");

        // 2. Fallback policy rejects untrusted entry fail-closed and lets Builder build locally.
        let fallback_policy = PreBuildSubstitutionPolicy {
            fail_on_untrusted_signature: false,
            ..strict_policy
        };
        let report =
            substitute_predicted_derivations(&store, &[target], &fallback_policy, Some(&AllowTestSubstituterAdmission))
                .await
                .unwrap();
        assert_eq!(report.skipped_builds, 0);
        assert_eq!(report.total_untrusted_rejections(), 1);
        assert_eq!(cache.nar_requests(), 0);
        assert!(report.admission_events.iter().any(|ev| ev.reason == CacheAdmissionReason::UntrustedSignature));
        assert!(store.pathinfo_service().get(*out_path.digest()).await.unwrap().is_none());

        let build_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let build_service = CountingBuildService {
            calls: Arc::clone(&build_calls),
            blob_service: store.blob_service(),
        };
        let mut builder = crunch_build::Builder::from_store_parts(
            store.into_builder_store_parts(),
            build_service,
            trusted_key.clone(),
            vec![trusted_key.verifying_key],
            false,
            false,
        );
        let outcome = builder.build(&drv_path, &mut registry).await.unwrap();
        assert!(!outcome.cached, "untrusted cache hit must fall back to local build");
        assert_eq!(build_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(work.path().join("store").join(out_path.to_string())).unwrap(),
            b"locally-built-output"
        );
    }

    #[tokio::test]
    async fn prebuild_substitution_skips_store_prefix_mismatch_cache() {
        const STORE_DIR: &str = "/nix/store";
        let work = tempfile::tempdir().unwrap();
        let keypair = make_test_keypair("prefix-key-1", 61);
        let (drv_path, _drv, out_path, _registry) = make_simple_derivation("prefix-demo", STORE_DIR);

        let mut bad_prefix_files = BTreeMap::new();
        bad_prefix_files.insert("nix-cache-info".to_string(), b"StoreDir: /wrong/store\nPriority: 1\n".to_vec());
        let bad_prefix_cache = LoopbackNixCache::start(bad_prefix_files);

        let (ni_key, ni_bytes, nar_key, nar_bytes) =
            build_signed_cache_entry(STORE_DIR, &out_path, b"good-prefix-payload", &[], &keypair).await;
        let mut good_files = BTreeMap::new();
        good_files.insert("nix-cache-info".to_string(), b"StoreDir: /nix/store\nPriority: 30\n".to_vec());
        good_files.insert(ni_key, ni_bytes);
        good_files.insert(nar_key, nar_bytes);
        let good_cache = LoopbackNixCache::start(good_files);

        let store = open_test_store(work.path(), STORE_DIR).await;
        let target = PredictedDerivationTarget {
            drv_path,
            outputs: BTreeMap::from([("out".to_string(), out_path)]),
            input_derivations: Vec::new(),
        };
        let policy = PreBuildSubstitutionPolicy {
            substituter_urls: vec![bad_prefix_cache.base_url.clone(), good_cache.base_url.clone()],
            is_no_substitute: false,
            store_prefix: STORE_DIR.to_string(),
            trusted_public_keys: vec![keypair.verifying_key],
            trust_unsigned: false,
            fail_on_untrusted_signature: false,
            max_closure_members: MAX_PREBUILD_CLOSURE_MEMBERS,
        };

        let report =
            substitute_predicted_derivations(&store, &[target], &policy, Some(&AllowTestSubstituterAdmission))
                .await
                .unwrap();

        assert_eq!(report.skipped_builds, 1);
        assert_eq!(report.ordered_substituters.len(), 1);
        assert_eq!(report.ordered_substituters[0].url, good_cache.base_url);
        assert!(report.admission_events.iter().any(|ev| ev.reason == CacheAdmissionReason::StorePrefixMismatch));
        assert_eq!(bad_prefix_cache.nar_requests(), 0);
        assert_eq!(good_cache.nar_requests(), 1);
    }
}
