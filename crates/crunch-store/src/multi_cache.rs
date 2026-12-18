//! Multi-substituter priority cascade and cross-cache closure resolution.
//!
//! Resolves store paths and transitive closures across multiple heterogeneous binary caches
//! (`http://`, `https://`, `s3://`, `file://`, and local directory caches) with:
//! - `nix-cache-info` preflighting (`Priority:` default 40, deterministic `(priority, index)` sort),
//! - strict `StoreDir:` compatibility enforcement against the active store prefix,
//! - per-cache negative-lookup (404) memoization so missing digests are never re-queried,
//! - cross-cache `--closure` resolution (e.g., root on Cache A referencing deps only on Cache B),
//! - Ed25519 signature verification, pre-decompression `FileHash`/`FileSize` verification,
//!   uncompressed `NarHash`/`NarSize` verification, and topological reference-order ingestion.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use futures::TryStreamExt;
use nix_compat::narinfo::NarInfo;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use reqwest::StatusCode;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;
use url::Url;

use crate::Error;
use crate::cache_auth::CacheAuthConfig;
use crate::cache_auth::S3CacheUrl;
use crate::handle::StoreHandle;
use crate::http_closure::HttpClosureLimits;
use crate::http_closure::MAX_HTTP_CLOSURE_NARINFO_BYTES;
use crate::pull::DEFAULT_NIX_CACHE_PRIORITY;
use crate::pull::IngestedNar;
use crate::pull::NIX_CACHE_INFO_FILE_NAME;
use crate::pull::NarIngestion;
use crate::pull::NixCacheInfo;
use crate::pull::PullOptions;
use crate::pull::PullReport;
use crate::pull::PullTransport;
use crate::pull::build_http_pull_client;
use crate::pull::decoded_nar_reader;
use crate::pull::ensure_local_path_materialized;
use crate::pull::export_admitted_path;
use crate::pull::extract_narinfo_metadata;
use crate::pull::ingest_decoded_nar_reader;
use crate::pull::ingest_verified_http_response;
use crate::pull::local_closure_observation;
use crate::pull::materialized_nar_matches;
use crate::pull::narinfo_url_for_digest;
use crate::pull::nix_cache_info_url;
use crate::pull::normalize_http_cache_base_url;
use crate::pull::parse_nix_cache_info;
use crate::pull::path_info_from_narinfo;
use crate::pull::resolve_relative_nar_url;
use crate::pull::validate_http_cache_url;
use crate::pull::validate_store_dir_compatibility;
use crate::pull::verify_local_file_transport;
use crate::pull::verify_narinfo_signatures;
use crate::pull::verify_pathinfo_signatures;
use crate::source_admission::StoreSourceLease;

/// Options controlling multi-substituter cache pulls and cross-cache closure resolution.
#[derive(Debug, Clone)]
pub struct MultiCachePullOptions {
    /// Ordered list of binary cache URLs (`http://`, `https://`, `s3://`, `file://`, or local dir paths).
    pub cache_urls: Vec<String>,
    /// Trusted Ed25519 public keys for verifying `.narinfo` signatures.
    pub trusted_public_keys: Vec<VerifyingKey>,
    /// Authentication config (`.netrc`, per-host/prefix Bearer tokens, S3/R2 SigV4 credentials).
    pub auth: CacheAuthConfig,
    /// Accept unsigned/unverified `.narinfo` records when true.
    pub trust_unsigned: bool,
    /// Active store directory prefix (e.g. `/nix/store` or `/mantle/store`).
    /// If empty, defaults to `handle.store_dir()`.
    pub store_prefix: String,
}

impl MultiCachePullOptions {
    fn pull_options(&self) -> PullOptions {
        PullOptions {
            trust_unsigned: self.trust_unsigned,
            trusted_public_keys: self.trusted_public_keys.clone(),
        }
    }

    fn resolve_store_prefix<'a>(&'a self, handle: &'a StoreHandle) -> Result<&'a str, Error> {
        let trimmed = self.store_prefix.trim();
        if trimmed.is_empty() {
            return Ok(handle.store_dir());
        }
        if trimmed != handle.store_dir() {
            validate_store_dir_compatibility("store_prefix option", trimmed, handle.store_dir())?;
        }
        Ok(trimmed)
    }
}

/// Summary of one preflighted and priority-sorted cache endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCacheInfo {
    /// Original URL or path string supplied in `MultiCachePullOptions::cache_urls`.
    pub cache_url: String,
    /// Effective priority (`Priority:` from `nix-cache-info`, default 40; lower = tried first).
    pub priority: u32,
    /// Declared `StoreDir:` from `nix-cache-info`, if present.
    pub store_dir: Option<String>,
    /// Original 0-based index in `MultiCachePullOptions::cache_urls` (tie-breaker).
    pub original_index: usize,
}

/// Record of one store path imported by a multi-cache pull, including source cache and metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiCachePulledPath {
    pub store_path: String,
    pub nar_hash_hex: String,
    pub nar_size: u64,
    /// Cache URL/path that served this path.
    pub source_cache: String,
    /// Preserved `Deriver` store path (without `.drv`), if present in `.narinfo`.
    pub deriver: Option<String>,
    /// Preserved `CA` string, if present in `.narinfo`.
    pub ca: Option<String>,
    /// Preserved `System` triple, if present in `.narinfo`.
    pub system: Option<String>,
}

/// Summary of a multi-cache batch path pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiCachePullReport {
    pub resolved_caches: Vec<ResolvedCacheInfo>,
    pub imported_count: u32,
    pub skipped_already_present_count: u32,
    pub skipped_missing_count: u32,
    pub skipped_untrusted_count: u32,
    pub skipped_integrity_failure_count: u32,
    pub negative_cache_hits: u64,
    pub total_nar_bytes: u64,
    pub paths: Vec<MultiCachePulledPath>,
}

/// Summary of a cross-cache transitive closure pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiCacheClosurePullReport {
    pub resolved_caches: Vec<ResolvedCacheInfo>,
    pub pull: MultiCachePullReport,
    /// Topological ingestion order (dependencies strictly before acyclic dependents; roots last).
    pub ingestion_order: Vec<String>,
    pub reused_complete_count: u32,
    pub roots_admitted: bool,
}

#[derive(Debug)]
enum CacheTransport {
    Http {
        base_url: Url,
        _lease: Arc<dyn StoreSourceLease>,
    },
    S3 {
        base_url: Url,
        region: String,
        _lease: Arc<dyn StoreSourceLease>,
    },
    Directory {
        root_dir: PathBuf,
    },
}

#[derive(Debug)]
struct ResolvedCache {
    info: ResolvedCacheInfo,
    transport: CacheTransport,
    not_found_digests: BTreeSet<[u8; 20]>,
}

/// Stateful multi-substituter client retaining preflighted priority order and per-cache
/// 404 negative-lookup memoization across calls.
pub struct MultiCacheClient {
    http_client: reqwest::Client,
    options: MultiCachePullOptions,
    store_prefix: String,
    caches: Vec<ResolvedCache>,
    negative_cache_hits: u64,
}

impl MultiCacheClient {
    /// Preflight all configured caches (`nix-cache-info`), enforce `StoreDir` compatibility,
    /// and sort deterministically by `(priority, original_index)`.
    pub async fn preflight(handle: &StoreHandle, options: MultiCachePullOptions) -> Result<Self, Error> {
        if options.cache_urls.is_empty() {
            return Err(Error::Store("multi-cache pull requires at least one cache URL".to_string()));
        }
        handle.revalidate_overlay_bases()?;
        let store_prefix = options.resolve_store_prefix(handle)?.to_string();
        let http_client = build_http_pull_client()?;

        let mut resolved = Vec::with_capacity(options.cache_urls.len());
        for (original_index, raw_url) in options.cache_urls.iter().enumerate() {
            let trimmed = raw_url.trim();
            if trimmed.is_empty() {
                return Err(Error::Store(format!("multi-cache URL at index {original_index} is empty")));
            }
            let transport = parse_cache_transport(handle, trimmed, &options.auth)?;
            let cache_info = preflight_cache_info(&http_client, &transport, trimmed, &options.auth).await?;
            if let Some(remote_store_dir) = cache_info.store_dir.as_deref() {
                validate_store_dir_compatibility(trimmed, remote_store_dir, &store_prefix)?;
            }
            resolved.push(ResolvedCache {
                info: ResolvedCacheInfo {
                    cache_url: trimmed.to_string(),
                    priority: cache_info.priority,
                    store_dir: cache_info.store_dir,
                    original_index,
                },
                transport,
                not_found_digests: BTreeSet::new(),
            });
        }

        resolved.sort_by_key(|cache| (cache.info.priority, cache.info.original_index));

        Ok(Self {
            http_client,
            options,
            store_prefix,
            caches: resolved,
            negative_cache_hits: 0,
        })
    }

    /// Priority-sorted preflight metadata for all configured caches.
    pub fn resolved_caches(&self) -> Vec<ResolvedCacheInfo> {
        self.caches.iter().map(|cache| cache.info.clone()).collect()
    }

    /// Total number of cache lookups skipped via per-cache 404 negative memoization.
    pub fn negative_cache_hits(&self) -> u64 {
        self.negative_cache_hits
    }

    /// Inspect whether a digest is memoized as missing (404) on sorted cache slot `cache_index`.
    pub fn is_known_missing(&self, cache_index: usize, digest: &[u8; 20]) -> bool {
        self.caches.get(cache_index).is_some_and(|cache| cache.not_found_digests.contains(digest))
    }

    /// Pull specific store paths by cascading through priority-sorted caches.
    pub async fn import_paths(
        &mut self,
        handle: &StoreHandle,
        paths: &[StorePath<String>],
    ) -> Result<MultiCachePullReport, Error> {
        handle.revalidate_overlay_bases()?;
        let pull_opts = self.options.pull_options();
        let mut report = MultiCachePullReport {
            resolved_caches: self.resolved_caches(),
            imported_count: 0,
            skipped_already_present_count: 0,
            skipped_missing_count: 0,
            skipped_untrusted_count: 0,
            skipped_integrity_failure_count: 0,
            negative_cache_hits: 0,
            total_nar_bytes: 0,
            paths: Vec::with_capacity(paths.len().min(256)),
        };
        let hits_before = self.negative_cache_hits;

        for requested_path in paths {
            handle.revalidate_overlay_bases()?;
            let digest = *requested_path.digest();
            let path_text = requested_path.to_string();

            if let Some(existing) = handle
                .pathinfo_service()
                .get(digest)
                .await
                .map_err(|error| Error::PathInfoService(format!("checking existing PathInfo: {error}")))?
                && existing.store_path == *requested_path
                && verify_pathinfo_signatures(&existing, &self.store_prefix, &pull_opts)
                && materialized_nar_matches(
                    Path::new(handle.output_dir_str()).join(&path_text).as_path(),
                    &existing,
                )
                .await?
            {
                report.skipped_already_present_count = report.skipped_already_present_count.saturating_add(1);
                continue;
            }

            let mut saw_untrusted = false;
            let mut saw_integrity_failure = false;
            let mut imported = false;

            for cache_idx in 0..self.caches.len() {
                if self.caches[cache_idx].not_found_digests.contains(&digest) {
                    self.negative_cache_hits = self.negative_cache_hits.saturating_add(1);
                    continue;
                }

                let fetched = fetch_narinfo_from_cache(
                    &self.http_client,
                    &self.caches[cache_idx].transport,
                    digest,
                    MAX_HTTP_CLOSURE_NARINFO_BYTES,
                    &self.options.auth,
                )
                .await;

                let narinfo_text = match fetched {
                    Ok(Some(text)) => text,
                    Ok(None) => {
                        self.caches[cache_idx].not_found_digests.insert(digest);
                        continue;
                    }
                    Err(detail) => {
                        tracing::warn!(
                            cache = %self.caches[cache_idx].info.cache_url,
                            path = %path_text,
                            "multi-cache narinfo lookup failed: {detail}"
                        );
                        continue;
                    }
                };

                let narinfo = match NarInfo::parse_with_store_dir(&narinfo_text, &self.store_prefix) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        tracing::warn!(
                            cache = %self.caches[cache_idx].info.cache_url,
                            path = %path_text,
                            "multi-cache narinfo parse failed: {error}"
                        );
                        continue;
                    }
                };

                if narinfo.store_path.to_string() != path_text {
                    tracing::warn!(
                        cache = %self.caches[cache_idx].info.cache_url,
                        requested = %path_text,
                        returned = %narinfo.store_path,
                        "multi-cache returned mismatched store path"
                    );
                    continue;
                }

                if !verify_narinfo_signatures(&narinfo, &self.store_prefix, &pull_opts) {
                    saw_untrusted = true;
                    continue;
                }

                match ingest_nar_from_cache(
                    handle,
                    &self.http_client,
                    &self.caches[cache_idx].transport,
                    &narinfo,
                    &path_text,
                    &self.options.auth,
                )
                .await?
                {
                    Ok(ingested) => {
                        if ingested.nar_sha256 != narinfo.nar_hash || ingested.nar_size_bytes != narinfo.nar_size {
                            saw_integrity_failure = true;
                            continue;
                        }
                        let pulled = persist_multi_cache_member(
                            handle,
                            requested_path.clone(),
                            ingested,
                            &narinfo,
                            &self.caches[cache_idx].info.cache_url,
                            matches!(self.caches[cache_idx].transport, CacheTransport::Directory { .. }),
                        )
                        .await?;
                        report.imported_count = report.imported_count.saturating_add(1);
                        report.total_nar_bytes = report.total_nar_bytes.saturating_add(pulled.nar_size);
                        report.paths.push(pulled);
                        imported = true;
                        break;
                    }
                    Err(detail) => {
                        tracing::warn!(
                            cache = %self.caches[cache_idx].info.cache_url,
                            path = %path_text,
                            "multi-cache NAR verification/ingestion failed: {detail}"
                        );
                        saw_integrity_failure = true;
                    }
                }
            }

            if !imported {
                if saw_integrity_failure {
                    report.skipped_integrity_failure_count = report.skipped_integrity_failure_count.saturating_add(1);
                } else if saw_untrusted {
                    report.skipped_untrusted_count = report.skipped_untrusted_count.saturating_add(1);
                } else {
                    report.skipped_missing_count = report.skipped_missing_count.saturating_add(1);
                }
            }
            handle.revalidate_overlay_bases()?;
        }

        report.negative_cache_hits = self.negative_cache_hits.saturating_sub(hits_before);
        Ok(report)
    }

    /// Resolve and import one complete transitive closure across all configured caches.
    pub async fn import_closure(
        &mut self,
        handle: &StoreHandle,
        root: &StorePath<String>,
        limits: HttpClosureLimits,
    ) -> Result<MultiCacheClosurePullReport, Error> {
        self.import_closures(handle, std::slice::from_ref(root), limits).await
    }

    /// Resolve and import one or more complete transitive closures across all configured caches.
    ///
    /// Discovers the complete metadata graph across all caches (so a root on Cache A can depend
    /// on transitive references present only on Cache B), enforces `HttpClosureLimits`, verifies
    /// Ed25519 signatures on every member before downloading any NAR, and ingests all missing
    /// members in topological reference order (dependencies before dependents, roots last).
    pub async fn import_closures(
        &mut self,
        handle: &StoreHandle,
        roots: &[StorePath<String>],
        limits: HttpClosureLimits,
    ) -> Result<MultiCacheClosurePullReport, Error> {
        if roots.is_empty() {
            return Err(Error::Store("multi-cache-closure-roots-empty".to_string()));
        }
        handle.revalidate_overlay_bases()?;
        let pull_opts = self.options.pull_options();
        let hits_before = self.negative_cache_hits;

        let mut canonical_roots = roots.to_vec();
        canonical_roots.sort_by_key(ToString::to_string);
        canonical_roots.dedup_by(|left, right| left.digest() == right.digest());

        if canonical_roots.len() > limits.max_members as usize {
            return Err(Error::Store(format!(
                "multi-cache-closure-member-limit: roots exceed maximum {}",
                limits.max_members
            )));
        }

        // Phase 1: Cross-cache BFS closure discovery (zero NAR downloads or store mutations).
        let mut queue: VecDeque<(StorePath<String>, u32)> = VecDeque::new();
        let mut known_paths: BTreeMap<[u8; 20], StorePath<String>> = BTreeMap::new();
        let mut discovered: BTreeMap<[u8; 20], DiscoveredMultiCacheMember> = BTreeMap::new();
        let mut total_nar_bytes: u64 = 0;
        let mut total_references: u32 = 0;

        for root in &canonical_roots {
            let digest = *root.digest();
            known_paths.insert(digest, root.clone());
            queue.push_back((root.clone(), 0));
        }

        while let Some((requested_path, depth)) = queue.pop_front() {
            let digest = *requested_path.digest();
            if discovered.contains_key(&digest) {
                continue;
            }

            let member = if let Some((_obs, path_info)) =
                local_closure_observation(handle, &requested_path, &pull_opts).await?
            {
                DiscoveredMultiCacheMember::LocalComplete(Box::new(path_info))
            } else {
                self.discover_remote_member(&requested_path, limits.max_narinfo_bytes, &pull_opts).await?
            };

            let (member_nar_size, member_refs) = match &member {
                DiscoveredMultiCacheMember::LocalComplete(pi) => (pi.nar_size, pi.references.clone()),
                DiscoveredMultiCacheMember::Remote(remote) => (remote.nar_size, remote.references.clone()),
            };

            total_nar_bytes = total_nar_bytes
                .checked_add(member_nar_size)
                .ok_or_else(|| Error::Store("multi-cache-closure-total-nar-size-overflow".to_string()))?;
            if total_nar_bytes > limits.max_total_nar_bytes {
                return Err(Error::Store(format!(
                    "multi-cache-closure-total-nar-size-limit: total {total_nar_bytes} exceeds maximum {}",
                    limits.max_total_nar_bytes
                )));
            }

            let mut canonical_refs = member_refs;
            canonical_refs.sort_by_key(ToString::to_string);
            for pair in canonical_refs.windows(2) {
                if pair[0] == pair[1] {
                    return Err(Error::Store(format!("multi-cache-closure-duplicate-reference: {}", pair[0])));
                }
            }
            let ref_count = u32::try_from(canonical_refs.len())
                .map_err(|_| Error::Store("multi-cache-closure-reference-count-overflow".to_string()))?;
            total_references = total_references
                .checked_add(ref_count)
                .ok_or_else(|| Error::Store("multi-cache-closure-reference-count-overflow".to_string()))?;
            if total_references > limits.max_references {
                return Err(Error::Store(format!(
                    "multi-cache-closure-reference-limit: total {total_references} exceeds maximum {}",
                    limits.max_references
                )));
            }

            let child_depth = depth
                .checked_add(1)
                .ok_or_else(|| Error::Store("multi-cache-closure-depth-overflow".to_string()))?;
            for reference in &canonical_refs {
                let ref_digest = *reference.digest();
                if let Some(existing) = known_paths.get(&ref_digest) {
                    if existing != reference {
                        return Err(Error::Store(format!(
                            "multi-cache-closure-conflicting-path-identity: {existing} conflicts with {reference}"
                        )));
                    }
                    continue;
                }
                if child_depth > limits.max_depth {
                    return Err(Error::Store(format!(
                        "multi-cache-closure-depth-limit: {reference} depth {child_depth} exceeds maximum {}",
                        limits.max_depth
                    )));
                }
                let next_count = known_paths.len().saturating_add(1);
                if next_count > limits.max_members as usize {
                    return Err(Error::Store(format!(
                        "multi-cache-closure-member-limit: maximum {}",
                        limits.max_members
                    )));
                }
                known_paths.insert(ref_digest, reference.clone());
                queue.push_back((reference.clone(), child_depth));
            }

            discovered.insert(digest, member);
        }

        // Phase 2: Compute deterministic topological ingestion order (dependencies before dependents).
        let root_digests: BTreeSet<[u8; 20]> = canonical_roots.iter().map(|path| *path.digest()).collect();
        let topo_digests = topological_ingestion_order(&discovered, &root_digests);
        let ingestion_order: Vec<String> = topo_digests
            .iter()
            .map(|digest| discovered.get(digest).expect("topological digest present").store_path().to_string())
            .collect();

        // Phase 3: Download, verify (FileHash/FileSize + NarHash/NarSize), and ingest in topological order.
        let mut pull = MultiCachePullReport {
            resolved_caches: self.resolved_caches(),
            imported_count: 0,
            skipped_already_present_count: 0,
            skipped_missing_count: 0,
            skipped_untrusted_count: 0,
            skipped_integrity_failure_count: 0,
            negative_cache_hits: 0,
            total_nar_bytes: 0,
            paths: Vec::with_capacity(discovered.len().min(256)),
        };
        let mut reused_complete_count: u32 = 0;

        for digest in &topo_digests {
            handle.revalidate_overlay_bases()?;
            let member = discovered.get(digest).expect("topological digest present");
            match member {
                DiscoveredMultiCacheMember::LocalComplete(path_info) => {
                    ensure_local_path_materialized(handle, path_info).await?;
                    reused_complete_count = reused_complete_count.saturating_add(1);
                    pull.skipped_already_present_count = pull.skipped_already_present_count.saturating_add(1);
                }
                DiscoveredMultiCacheMember::Remote(remote) => {
                    let narinfo = NarInfo::parse_with_store_dir(&remote.narinfo_text, &self.store_prefix).map_err(
                        |error| {
                            Error::Store(format!(
                                "multi-cache-closure-narinfo-parse-failed: {}: {error}",
                                remote.path
                            ))
                        },
                    )?;
                    if !verify_narinfo_signatures(&narinfo, &self.store_prefix, &pull_opts) {
                        return Err(Error::Store(format!(
                            "multi-cache-closure-untrusted-narinfo: {}",
                            remote.path
                        )));
                    }

                    let cache = &self.caches[remote.cache_index];
                    let path_text = remote.path.to_string();
                    let ingested = match ingest_nar_from_cache(
                        handle,
                        &self.http_client,
                        &cache.transport,
                        &narinfo,
                        &path_text,
                        &self.options.auth,
                    )
                    .await?
                    {
                        Ok(ingested) => ingested,
                        Err(detail) => {
                            return Err(Error::Store(format!(
                                "multi-cache-closure-content-admission-failed: {} (from {}): {detail}",
                                remote.path, cache.info.cache_url
                            )));
                        }
                    };
                    if ingested.nar_sha256 != narinfo.nar_hash || ingested.nar_size_bytes != narinfo.nar_size {
                        return Err(Error::Store(format!(
                            "multi-cache-closure-nar-facts-mismatch: {} (from {})",
                            remote.path, cache.info.cache_url
                        )));
                    }

                    let pulled = persist_multi_cache_member(
                        handle,
                        remote.path.clone(),
                        ingested,
                        &narinfo,
                        &cache.info.cache_url,
                        matches!(cache.transport, CacheTransport::Directory { .. }),
                    )
                    .await?;
                    pull.imported_count = pull.imported_count.saturating_add(1);
                    pull.total_nar_bytes = pull.total_nar_bytes.saturating_add(pulled.nar_size);
                    pull.paths.push(pulled);
                }
            }
            handle.revalidate_overlay_bases()?;
        }

        // Phase 4: Verify all roots are admitted and complete locally.
        let mut roots_admitted = true;
        for root in &canonical_roots {
            let local_ok = local_closure_observation(handle, root, &pull_opts).await?.is_some();
            roots_admitted = roots_admitted && local_ok;
        }
        if !roots_admitted {
            return Err(Error::Store("multi-cache-closure-roots-not-admitted".to_string()));
        }

        pull.negative_cache_hits = self.negative_cache_hits.saturating_sub(hits_before);
        Ok(MultiCacheClosurePullReport {
            resolved_caches: self.resolved_caches(),
            pull,
            ingestion_order,
            reused_complete_count,
            roots_admitted,
        })
    }

    async fn discover_remote_member(
        &mut self,
        requested_path: &StorePath<String>,
        max_narinfo_bytes: u64,
        pull_opts: &PullOptions,
    ) -> Result<DiscoveredMultiCacheMember, Error> {
        let digest = *requested_path.digest();
        let mut saw_untrusted = false;
        let mut last_error: Option<String> = None;

        for cache_idx in 0..self.caches.len() {
            if self.caches[cache_idx].not_found_digests.contains(&digest) {
                self.negative_cache_hits = self.negative_cache_hits.saturating_add(1);
                continue;
            }

            let fetched = fetch_narinfo_from_cache(
                &self.http_client,
                &self.caches[cache_idx].transport,
                digest,
                max_narinfo_bytes,
                &self.options.auth,
            )
            .await;

            let text = match fetched {
                Ok(Some(text)) => text,
                Ok(None) => {
                    self.caches[cache_idx].not_found_digests.insert(digest);
                    continue;
                }
                Err(detail) => {
                    last_error = Some(format!("{} ({detail})", self.caches[cache_idx].info.cache_url));
                    continue;
                }
            };

            let narinfo = match NarInfo::parse_with_store_dir(&text, &self.store_prefix) {
                Ok(parsed) => parsed,
                Err(error) => {
                    last_error = Some(format!("{} (parse error: {error})", self.caches[cache_idx].info.cache_url));
                    continue;
                }
            };

            let returned_path = narinfo.store_path.to_owned();
            if returned_path != *requested_path {
                last_error = Some(format!(
                    "{} (returned path {returned_path} != requested {requested_path})",
                    self.caches[cache_idx].info.cache_url
                ));
                continue;
            }

            if !verify_narinfo_signatures(&narinfo, &self.store_prefix, pull_opts) {
                saw_untrusted = true;
                continue;
            }

            let references = narinfo.references.iter().map(StorePath::to_owned).collect();
            let nar_size = narinfo.nar_size;
            return Ok(DiscoveredMultiCacheMember::Remote(DiscoveredRemoteMember {
                cache_index: cache_idx,
                path: requested_path.clone(),
                narinfo_text: text,
                references,
                nar_size,
            }));
        }

        if saw_untrusted {
            return Err(Error::Store(format!(
                "multi-cache-closure-untrusted-narinfo: {requested_path} (no trusted signature across {} cache(s))",
                self.caches.len()
            )));
        }
        if let Some(detail) = last_error {
            return Err(Error::Store(format!(
                "multi-cache-closure-narinfo-fetch-failed: {requested_path}: {detail}"
            )));
        }
        Err(Error::Store(format!(
            "multi-cache-closure-missing-narinfo: {requested_path} (absent across {} cache(s))",
            self.caches.len()
        )))
    }
}

/// Convenience helper: preflight configured caches and pull specific paths by priority cascade.
pub async fn import_paths_from_multi_cache(
    handle: &StoreHandle,
    paths: &[StorePath<String>],
    options: MultiCachePullOptions,
) -> Result<MultiCachePullReport, Error> {
    let mut client = MultiCacheClient::preflight(handle, options).await?;
    client.import_paths(handle, paths).await
}

/// Convenience helper: preflight configured caches and pull one complete cross-cache closure.
pub async fn import_multi_cache_closure(
    handle: &StoreHandle,
    root: &StorePath<String>,
    options: MultiCachePullOptions,
    limits: HttpClosureLimits,
) -> Result<MultiCacheClosurePullReport, Error> {
    import_multi_cache_closures(handle, std::slice::from_ref(root), options, limits).await
}

/// Convenience helper: preflight configured caches and pull one or more complete cross-cache closures.
pub async fn import_multi_cache_closures(
    handle: &StoreHandle,
    roots: &[StorePath<String>],
    options: MultiCachePullOptions,
    limits: HttpClosureLimits,
) -> Result<MultiCacheClosurePullReport, Error> {
    let mut client = MultiCacheClient::preflight(handle, options).await?;
    client.import_closures(handle, roots, limits).await
}

#[derive(Debug)]
struct DiscoveredRemoteMember {
    cache_index: usize,
    path: StorePath<String>,
    narinfo_text: String,
    references: Vec<StorePath<String>>,
    nar_size: u64,
}

#[derive(Debug)]
enum DiscoveredMultiCacheMember {
    LocalComplete(Box<PathInfo>),
    Remote(DiscoveredRemoteMember),
}

impl DiscoveredMultiCacheMember {
    fn store_path(&self) -> &StorePath<String> {
        match self {
            Self::LocalComplete(pi) => &pi.store_path,
            Self::Remote(remote) => &remote.path,
        }
    }

    fn references(&self) -> &[StorePath<String>] {
        match self {
            Self::LocalComplete(pi) => &pi.references,
            Self::Remote(remote) => &remote.references,
        }
    }
}

/// Deterministically sort discovered closure members in topological reference order so that
/// every acyclic dependency `D` is ingested strictly before any dependent `R` that references `D`.
///
/// Self-references (`P -> P`) are ignored for ordering. If a mutual reference cycle exists,
/// it is broken deterministically by picking the lexicographically smallest non-root member
/// (or smallest root if only roots remain).
fn topological_ingestion_order(
    discovered: &BTreeMap<[u8; 20], DiscoveredMultiCacheMember>,
    root_digests: &BTreeSet<[u8; 20]>,
) -> Vec<[u8; 20]> {
    let mut remaining_deps: BTreeMap<[u8; 20], usize> = BTreeMap::new();
    let mut dependents: BTreeMap<[u8; 20], Vec<[u8; 20]>> = BTreeMap::new();
    let mut path_names: BTreeMap<[u8; 20], String> = BTreeMap::new();

    for (&digest, member) in discovered {
        path_names.insert(digest, member.store_path().to_string());
        dependents.entry(digest).or_default();
    }

    for (&digest, member) in discovered {
        let mut dep_count: usize = 0;
        let mut seen_deps: BTreeSet<[u8; 20]> = BTreeSet::new();
        for reference in member.references() {
            let ref_digest = *reference.digest();
            if ref_digest == digest || !discovered.contains_key(&ref_digest) {
                continue;
            }
            if seen_deps.insert(ref_digest) {
                dep_count = dep_count.saturating_add(1);
                dependents.entry(ref_digest).or_default().push(digest);
            }
        }
        remaining_deps.insert(digest, dep_count);
    }

    // Order key: (is_root, store_path_string, digest) so non-root leaves are emitted first,
    // roots last, with deterministic lexicographical tie-breaking.
    let order_key = |digest: [u8; 20]| -> (bool, String, [u8; 20]) {
        let is_root = root_digests.contains(&digest);
        let name = path_names.get(&digest).cloned().unwrap_or_default();
        (is_root, name, digest)
    };

    let mut ready: BTreeSet<(bool, String, [u8; 20])> = BTreeSet::new();
    for (&digest, &count) in &remaining_deps {
        if count == 0 {
            ready.insert(order_key(digest));
        }
    }

    let mut emitted: BTreeSet<[u8; 20]> = BTreeSet::new();
    let mut order = Vec::with_capacity(discovered.len());

    while order.len() < discovered.len() {
        let next_digest = if let Some((_, _, digest)) = ready.pop_first() {
            digest
        } else {
            // Break mutual cycle deterministically: pick smallest unemitted node (non-root first).
            discovered
                .keys()
                .filter(|digest| !emitted.contains(*digest))
                .map(|&digest| order_key(digest))
                .min()
                .expect("at least one unemitted member remains")
                .2
        };

        if !emitted.insert(next_digest) {
            continue;
        }
        order.push(next_digest);

        if let Some(parents) = dependents.get(&next_digest) {
            for &parent in parents {
                if emitted.contains(&parent) {
                    continue;
                }
                if let Some(count) = remaining_deps.get_mut(&parent) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        ready.insert(order_key(parent));
                    }
                }
            }
        }
    }

    debug_assert_eq!(order.len(), discovered.len());
    order
}

fn parse_cache_transport(
    handle: &StoreHandle,
    raw: &str,
    auth: &CacheAuthConfig,
) -> Result<CacheTransport, Error> {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        let parsed = Url::parse(raw).map_err(|error| Error::Store(format!("invalid HTTP cache URL {raw:?}: {error}")))?;
        validate_http_cache_url(&parsed)?;
        let lease = handle.admit_http_source(&parsed)?;
        let base_url = normalize_http_cache_base_url(&parsed);
        return Ok(CacheTransport::Http {
            base_url,
            _lease: lease,
        });
    }

    if raw.starts_with("s3://") {
        let s3 = S3CacheUrl::parse(raw)?;
        let creds = auth.effective_s3_credentials();
        let (base_url, region) = s3.resolve_base_http_url(creds.as_ref())?;
        validate_http_cache_url(&base_url)?;
        let lease = handle.admit_http_source(&base_url)?;
        return Ok(CacheTransport::S3 {
            base_url,
            region,
            _lease: lease,
        });
    }

    if raw.starts_with("file://") {
        let parsed = Url::parse(raw).map_err(|error| Error::Store(format!("invalid file:// cache URL {raw:?}: {error}")))?;
        let dir = parsed
            .to_file_path()
            .map_err(|()| Error::Store(format!("file:// cache URL cannot be mapped to a local path: {raw}")))?;
        if !dir.is_dir() {
            return Err(Error::Store(format!("local cache directory does not exist: {}", dir.display())));
        }
        return Ok(CacheTransport::Directory { root_dir: dir });
    }

    let dir = PathBuf::from(raw);
    if !dir.is_dir() {
        return Err(Error::Store(format!("local cache directory does not exist: {}", dir.display())));
    }
    Ok(CacheTransport::Directory { root_dir: dir })
}

async fn preflight_cache_info(
    client: &reqwest::Client,
    transport: &CacheTransport,
    label: &str,
    auth: &CacheAuthConfig,
) -> Result<NixCacheInfo, Error> {
    match transport {
        CacheTransport::Directory { root_dir } => {
            let info_path = root_dir.join(NIX_CACHE_INFO_FILE_NAME);
            match tokio::fs::read_to_string(&info_path).await {
                Ok(text) => Ok(parse_nix_cache_info(&text)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(NixCacheInfo {
                    store_dir: None,
                    priority: DEFAULT_NIX_CACHE_PRIORITY,
                    want_mass_query: None,
                }),
                Err(error) => Err(Error::Store(format!("reading {}: {error}", info_path.display()))),
            }
        }
        CacheTransport::Http { base_url, .. } => {
            let info_url = nix_cache_info_url(base_url)?;
            let req = auth.apply_to_http_request(client.get(info_url.clone()), &info_url);
            fetch_and_parse_remote_cache_info(req, &info_url, label).await
        }
        CacheTransport::S3 { base_url, region, .. } => {
            let info_url = nix_cache_info_url(base_url)?;
            let req = auth.apply_s3_sigv4(client.get(info_url.clone()), "GET", &info_url, region)?;
            fetch_and_parse_remote_cache_info(req, &info_url, label).await
        }
    }
}

async fn fetch_and_parse_remote_cache_info(
    request: reqwest::RequestBuilder,
    info_url: &Url,
    label: &str,
) -> Result<NixCacheInfo, Error> {
    let response = match request.send().await {
        Ok(resp) => resp,
        Err(error) => {
            tracing::warn!(cache = %label, "remote nix-cache-info request failed: {error}");
            return Ok(NixCacheInfo {
                store_dir: None,
                priority: DEFAULT_NIX_CACHE_PRIORITY,
                want_mass_query: None,
            });
        }
    };
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(NixCacheInfo {
            store_dir: None,
            priority: DEFAULT_NIX_CACHE_PRIORITY,
            want_mass_query: None,
        });
    }
    if !response.status().is_success() {
        tracing::warn!(cache = %label, status = %response.status(), "remote nix-cache-info returned non-success");
        return Ok(NixCacheInfo {
            store_dir: None,
            priority: DEFAULT_NIX_CACHE_PRIORITY,
            want_mass_query: None,
        });
    }
    let text = match response.text().await {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(cache = %label, url = %info_url, "reading nix-cache-info body failed: {error}");
            return Ok(NixCacheInfo {
                store_dir: None,
                priority: DEFAULT_NIX_CACHE_PRIORITY,
                want_mass_query: None,
            });
        }
    };
    Ok(parse_nix_cache_info(&text))
}

async fn fetch_narinfo_from_cache(
    client: &reqwest::Client,
    transport: &CacheTransport,
    digest: [u8; 20],
    max_bytes: u64,
    auth: &CacheAuthConfig,
) -> Result<Option<String>, String> {
    if max_bytes == 0 {
        return Err("narinfo byte limit must be positive".to_string());
    }
    match transport {
        CacheTransport::Directory { root_dir } => {
            let file_path = root_dir.join(format!("{}.narinfo", nixbase32::encode(&digest)));
            match tokio::fs::read(&file_path).await {
                Ok(bytes) => {
                    if u64::try_from(bytes.len()).is_ok_and(|len| len > max_bytes) {
                        return Err(format!("local narinfo exceeds {max_bytes} bytes"));
                    }
                    let text = String::from_utf8(bytes)
                        .map_err(|error| format!("local narinfo is not UTF-8: {error}"))?;
                    Ok(Some(text))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(format!("reading {}: {error}", file_path.display())),
            }
        }
        CacheTransport::Http { base_url, .. } => {
            let url = narinfo_url_for_digest(base_url, digest).map_err(|error| error.to_string())?;
            let req = auth.apply_to_http_request(client.get(url.clone()), &url);
            read_bounded_http_narinfo(req, &url, max_bytes).await
        }
        CacheTransport::S3 { base_url, region, .. } => {
            let url = narinfo_url_for_digest(base_url, digest).map_err(|error| error.to_string())?;
            let req = auth
                .apply_s3_sigv4(client.get(url.clone()), "GET", &url, region)
                .map_err(|error| error.to_string())?;
            read_bounded_http_narinfo(req, &url, max_bytes).await
        }
    }
}

async fn read_bounded_http_narinfo(
    request: reqwest::RequestBuilder,
    url: &Url,
    max_bytes: u64,
) -> Result<Option<String>, String> {
    let response = request.send().await.map_err(|error| format!("requesting {url}: {error}"))?;
    if matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("requesting {url}: HTTP {}", response.status()));
    }
    if response.content_length().is_some_and(|len| len > max_bytes) {
        return Err(format!("narinfo response exceeds {max_bytes} bytes"));
    }

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.try_next().await.map_err(|error| format!("reading {url}: {error}"))? {
        let next_len = u64::try_from(bytes.len())
            .ok()
            .and_then(|len| len.checked_add(u64::try_from(chunk.len()).ok()?))
            .ok_or_else(|| "narinfo response size overflow".to_string())?;
        if next_len > max_bytes {
            return Err(format!("narinfo response exceeds {max_bytes} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(bytes).map_err(|error| format!("narinfo response is not UTF-8: {error}"))?;
    Ok(Some(text))
}

async fn ingest_nar_from_cache(
    handle: &StoreHandle,
    client: &reqwest::Client,
    transport: &CacheTransport,
    narinfo: &NarInfo<'_>,
    requested_path_text: &str,
    auth: &CacheAuthConfig,
) -> Result<Result<IngestedNar, String>, Error> {
    match transport {
        CacheTransport::Directory { root_dir } => {
            if narinfo.url.starts_with('/') || narinfo.url.contains("..") {
                return Ok(Err(format!("unsafe relative NAR path in narinfo: {}", narinfo.url)));
            }
            let nar_file_path = root_dir.join(narinfo.url);
            let mut file = match tokio::fs::File::open(&nar_file_path).await {
                Ok(file) => file,
                Err(error) => {
                    return Ok(Err(format!("opening local NAR {}: {error}", nar_file_path.display())));
                }
            };
            if let Err(integrity_err) = verify_local_file_transport(&mut file, narinfo.file_size, narinfo.file_hash).await {
                return Ok(Err(format!("{}: {integrity_err}", narinfo.url)));
            }
            let reader = tokio::io::BufReader::new(file);
            let Some(decoded) = decoded_nar_reader(reader, narinfo.compression) else {
                return Ok(Err(format!("unsupported compression {:?}", narinfo.compression)));
            };
            match ingest_decoded_nar_reader(handle, decoded, narinfo, narinfo.url).await {
                Ok(ingested) => Ok(Ok(ingested)),
                Err(refusal) => Ok(Err(refusal.render())),
            }
        }
        CacheTransport::Http { base_url, .. } => {
            let nar_url = match resolve_relative_nar_url(base_url, narinfo.url) {
                Ok(url) => url,
                Err(detail) => return Ok(Err(detail)),
            };
            let request = auth.apply_to_http_request(client.get(nar_url.clone()), &nar_url);
            send_and_ingest_http_nar(handle, request, narinfo, requested_path_text).await
        }
        CacheTransport::S3 { base_url, region, .. } => {
            let nar_url = match resolve_relative_nar_url(base_url, narinfo.url) {
                Ok(url) => url,
                Err(detail) => return Ok(Err(detail)),
            };
            let request = auth.apply_s3_sigv4(client.get(nar_url.clone()), "GET", &nar_url, region)?;
            send_and_ingest_http_nar(handle, request, narinfo, requested_path_text).await
        }
    }
}

async fn send_and_ingest_http_nar(
    handle: &StoreHandle,
    request: reqwest::RequestBuilder,
    narinfo: &NarInfo<'_>,
    requested_path_text: &str,
) -> Result<Result<IngestedNar, String>, Error> {
    let response = match request.send().await {
        Ok(resp) if resp.status().is_success() => resp,
        Ok(resp) if resp.status().is_redirection() => {
            return Ok(Err(format!("{} returned redirect status {}", narinfo.url, resp.status())));
        }
        Ok(resp) => {
            return Ok(Err(format!("{} returned HTTP status {}", narinfo.url, resp.status())));
        }
        Err(error) => {
            return Ok(Err(format!("request for {} failed: {}", narinfo.url, error.without_url())));
        }
    };
    let mut scratch_report = PullReport {
        imported_count: 0,
        skipped_already_present_count: 0,
        skipped_untrusted_count: 0,
        skipped_hash_mismatch_count: 0,
        skipped_missing_nar_count: 0,
        skipped_parse_error_count: 0,
        skipped_store_dir_mismatch_count: 0,
        total_nar_bytes: 0,
        paths: Vec::new(),
    };
    match ingest_verified_http_response(handle, response, narinfo, requested_path_text, &mut scratch_report).await? {
        NarIngestion::Ingested(ingested) => Ok(Ok(ingested)),
        NarIngestion::Refused(refusal) => Ok(Err(refusal.render())),
    }
}

async fn persist_multi_cache_member(
    handle: &StoreHandle,
    store_path: StorePath<String>,
    ingested: IngestedNar,
    narinfo: &NarInfo<'_>,
    source_cache: &str,
    is_directory_transport: bool,
) -> Result<MultiCachePulledPath, Error> {
    let metadata = extract_narinfo_metadata(narinfo);
    let path_info = path_info_from_narinfo(
        store_path,
        ingested.node,
        ingested.nar_sha256,
        ingested.nar_size_bytes,
        narinfo,
    );
    handle
        .pathinfo_service()
        .put(path_info.clone())
        .await
        .map_err(|error| Error::PathInfoService(format!("persisting multi-cache PathInfo: {error}")))?;
    let transport = if is_directory_transport {
        PullTransport::Directory
    } else {
        PullTransport::Http
    };
    export_admitted_path(handle, &path_info, transport).await?;
    Ok(MultiCachePulledPath {
        store_path: path_info.store_path.to_string(),
        nar_hash_hex: data_encoding::HEXLOWER.encode(&path_info.nar_sha256),
        nar_size: path_info.nar_size,
        source_cache: source_cache.to_string(),
        deriver: metadata.deriver.map(|d| d.to_string()),
        ca: metadata.ca.map(|ca| ca.to_nix_nixbase32_string()),
        system: metadata.system,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpListener;
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread::JoinHandle;
    use std::thread::{self};
    use std::time::Duration;

    use nix_compat::narinfo::SigningKey;
    use nix_compat::nixhash::CAHash;
    use snix_castore::Node;
    use snix_castore::blobservice::BlobService;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::cache_auth::S3Credentials;
    use crate::push::PushOptions;
    use crate::push::export_paths_to_cache_dir;

    fn make_keypair(name: &str, seed_byte: u8) -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[seed_byte; 32]);
        let public = ed25519_dalek::VerifyingKey::from(&secret);
        (SigningKey::new(name.to_string(), secret), VerifyingKey::new(name.to_string(), public))
    }

    async fn open_test_store(dir: &Path, store_dir: &str) -> StoreHandle {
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

    async fn make_signed_path(
        handle: &StoreHandle,
        name: &str,
        content: &[u8],
        references: Vec<StorePath<String>>,
        signer: &SigningKey<ed25519_dalek::SigningKey>,
    ) -> PathInfo {
        let mut writer = handle.blob_service().open_write().await;
        writer.write_all(content).await.unwrap();
        let blob_digest = writer.close().await.unwrap();

        let node = Node::File {
            digest: blob_digest,
            size: content.len() as u64,
            executable: false,
        };
        let (mut reader, nar_writer) = tokio::io::duplex(64 * 1024);
        let node_clone = node.clone();
        let bs = handle.blob_service();
        let ds = handle.directory_service();
        let write_task = tokio::spawn(async move { snix_store::nar::write_nar(nar_writer, &node_clone, bs, ds).await });
        let mut nar_buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut nar_buf).await.unwrap();
        write_task.await.unwrap().unwrap();

        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar_buf).into()
        };

        let mut digest = [0u8; 20];
        for (idx, byte) in name.as_bytes().iter().enumerate().take(20) {
            digest[idx] = *byte;
        }
        let store_path = StorePath::from_name_and_digest_fixed(name, digest).unwrap();

        let refs_ref: Vec<_> = references.iter().map(StorePath::as_ref).collect();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &store_path.as_ref(),
            &nar_sha256,
            nar_buf.len() as u64,
            refs_ref.iter(),
            handle.store_dir(),
        );
        let sig = signer.sign(fp.as_bytes()).to_owned();

        PathInfo {
            store_path,
            node,
            references,
            nar_sha256,
            nar_size: nar_buf.len() as u64,
            signatures: vec![sig],
            deriver: None,
            ca: None,
        }
    }

    #[derive(Debug, Default, Clone)]
    struct ServerStats {
        requests: Vec<String>,
        authorization_headers: Vec<Option<String>>,
    }

    struct MockHttpCacheServer {
        base_url: Url,
        stats: Arc<Mutex<ServerStats>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockHttpCacheServer {
        fn spawn(
            routes: BTreeMap<String, Vec<u8>>,
            required_auth_prefix: Option<String>,
            path_prefix: Option<String>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stats = Arc::new(Mutex::new(ServerStats::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let stats_ref = Arc::clone(&stats);
            let stop_ref = Arc::clone(&stop);
            let routes_ref = Arc::new(routes);

            let handle = thread::spawn(move || {
                while !stop_ref.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut buf = [0u8; 8192];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let raw_path = req
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .to_string();
                            let auth_header = req.lines().find_map(|line| {
                                let (name, val) = line.split_once(':')?;
                                if name.eq_ignore_ascii_case("authorization") {
                                    Some(val.trim().to_string())
                                } else {
                                    None
                                }
                            });
                            {
                                let mut guard = stats_ref.lock().unwrap();
                                guard.requests.push(raw_path.clone());
                                guard.authorization_headers.push(auth_header.clone());
                            }

                            let auth_ok = match &required_auth_prefix {
                                None => true,
                                Some(prefix) => auth_header.as_deref().is_some_and(|hdr| hdr.starts_with(prefix)),
                            };

                            if !auth_ok {
                                let resp = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized";
                                let _ = stream.write_all(resp);
                                let _ = stream.flush();
                                continue;
                            }

                            let lookup_path = match &path_prefix {
                                Some(prefix) => raw_path.strip_prefix(prefix).unwrap_or(&raw_path).to_string(),
                                None => raw_path,
                            };

                            if let Some(body) = routes_ref.get(&lookup_path) {
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(header.as_bytes());
                                let _ = stream.write_all(body);
                                let _ = stream.flush();
                            } else {
                                let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                                let _ = stream.write_all(resp);
                                let _ = stream.flush();
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("accept failed: {err}"),
                    }
                }
            });

            Self {
                base_url: Url::parse(&format!("http://{addr}/")).unwrap(),
                stats,
                stop,
                handle: Some(handle),
            }
        }

        fn stats(&self) -> ServerStats {
            self.stats.lock().unwrap().clone()
        }
    }

    impl Drop for MockHttpCacheServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let host = self.base_url.host_str().unwrap();
            let port = self.base_url.port_or_known_default().unwrap();
            let _ = TcpStream::connect((host, port));
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
        }
    }

    fn routes_from_cache_dir(cache_dir: &Path, priority: u32, store_dir: &str) -> BTreeMap<String, Vec<u8>> {
        let mut routes = BTreeMap::new();
        routes.insert(
            "/nix-cache-info".to_string(),
            format!("StoreDir: {store_dir}\nWantMassQuery: 1\nPriority: {priority}\n").into_bytes(),
        );
        for entry in std::fs::read_dir(cache_dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "narinfo") {
                let name = path.file_name().unwrap().to_str().unwrap();
                routes.insert(format!("/{name}"), std::fs::read(&path).unwrap());
            }
        }
        let nar_dir = cache_dir.join("nar");
        if nar_dir.is_dir() {
            for entry in std::fs::read_dir(nar_dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_file() {
                    let name = path.file_name().unwrap().to_str().unwrap();
                    routes.insert(format!("/nar/{name}"), std::fs::read(&path).unwrap());
                }
            }
        }
        routes
    }

    #[tokio::test]
    async fn priority_ordering_tries_priority_20_before_priority_40() {
        let tmp = tempfile::tempdir().unwrap();
        let (signer, verifier) = make_keypair("prio-key-1", 11);
        let push_store = open_test_store(&tmp.path().join("push"), "/nix/store").await;
        let pi = make_signed_path(&push_store, "prio-pkg", b"hello priority", vec![], &signer).await;

        let cache_slow_dir = tmp.path().join("cache-40");
        let cache_fast_dir = tmp.path().join("cache-20");
        export_paths_to_cache_dir(
            &push_store,
            std::slice::from_ref(&pi),
            &cache_slow_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        export_paths_to_cache_dir(
            &push_store,
            std::slice::from_ref(&pi),
            &cache_fast_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();

        // Intentionally list priority-40 BEFORE priority-20 in cache_urls.
        let server_40 = MockHttpCacheServer::spawn(routes_from_cache_dir(&cache_slow_dir, 40, "/nix/store"), None, None);
        let server_20 = MockHttpCacheServer::spawn(routes_from_cache_dir(&cache_fast_dir, 20, "/nix/store"), None, None);

        let pull_store = open_test_store(&tmp.path().join("pull"), "/nix/store").await;
        let report = import_paths_from_multi_cache(
            &pull_store,
            std::slice::from_ref(&pi.store_path),
            MultiCachePullOptions {
                cache_urls: vec![server_40.base_url.to_string(), server_20.base_url.to_string()],
                trusted_public_keys: vec![verifier],
                auth: CacheAuthConfig::new(),
                trust_unsigned: false,
                store_prefix: "/nix/store".to_string(),
            },
        )
        .await
        .unwrap();

        assert_eq!(report.imported_count, 1);
        assert_eq!(report.resolved_caches[0].priority, 20);
        assert_eq!(report.resolved_caches[1].priority, 40);
        assert_eq!(report.paths[0].source_cache, server_20.base_url.to_string());

        // Server with priority 40 should have ONLY seen /nix-cache-info, zero .narinfo/NAR fetches!
        let stats_40 = server_40.stats();
        assert_eq!(stats_40.requests, vec!["/nix-cache-info".to_string()]);
    }

    #[tokio::test]
    async fn negative_404_memoization_prevents_duplicate_queries() {
        let tmp = tempfile::tempdir().unwrap();
        let (signer, verifier) = make_keypair("memo-key-1", 22);
        let push_store = open_test_store(&tmp.path().join("push"), "/nix/store").await;
        let missing_pi = make_signed_path(&push_store, "absent-pkg", b"not uploaded", vec![], &signer).await;

        let empty_cache_dir = tmp.path().join("empty-cache");
        std::fs::create_dir_all(&empty_cache_dir).unwrap();
        let server = MockHttpCacheServer::spawn(routes_from_cache_dir(&empty_cache_dir, 30, "/nix/store"), None, None);

        let pull_store = open_test_store(&tmp.path().join("pull"), "/nix/store").await;
        let mut client = MultiCacheClient::preflight(
            &pull_store,
            MultiCachePullOptions {
                cache_urls: vec![server.base_url.to_string()],
                trusted_public_keys: vec![verifier],
                auth: CacheAuthConfig::new(),
                trust_unsigned: false,
                store_prefix: "/nix/store".to_string(),
            },
        )
        .await
        .unwrap();

        // Query the same missing digest twice via batch pull (and again in a second call).
        let first = client
            .import_paths(&pull_store, &[missing_pi.store_path.clone(), missing_pi.store_path.clone()])
            .await
            .unwrap();
        assert_eq!(first.skipped_missing_count, 2);
        assert_eq!(first.negative_cache_hits, 1);
        assert!(client.is_known_missing(0, missing_pi.store_path.digest()));

        let second = client.import_paths(&pull_store, std::slice::from_ref(&missing_pi.store_path)).await.unwrap();
        assert_eq!(second.skipped_missing_count, 1);
        assert_eq!(second.negative_cache_hits, 1);
        assert_eq!(client.negative_cache_hits(), 2);

        // Server must have received ONLY ONE .narinfo request despite 3 lookup attempts!
        let narinfo_reqs: Vec<_> =
            server.stats().requests.into_iter().filter(|path| path.ends_with(".narinfo")).collect();
        assert_eq!(narinfo_reqs.len(), 1);
    }

    #[tokio::test]
    async fn cross_cache_closure_pull_resolves_root_from_server_a_and_dep_only_on_server_b() {
        let tmp = tempfile::tempdir().unwrap();
        let (signer_a, verifier_a) = make_keypair("cache-a-1", 31);
        let (signer_b, verifier_b) = make_keypair("cache-b-1", 32);

        let push_store = open_test_store(&tmp.path().join("push"), "/nix/store").await;
        let leaf = make_signed_path(&push_store, "leaf-only-on-b", b"leaf payload from B", vec![], &signer_b).await;
        let mut root = make_signed_path(
            &push_store,
            "root-only-on-a",
            b"root payload from A",
            vec![leaf.store_path.clone()],
            &signer_a,
        )
        .await;
        // Attach Deriver and CA to verify lossless metadata preservation across multi-cache pull!
        let deriver = StorePath::from_name_and_digest_fixed("root-only-on-a", [7u8; 20]).unwrap();
        root.deriver = Some(deriver.clone());
        root.ca = Some(CAHash::Text([9u8; 32]));

        let cache_a_dir = tmp.path().join("cache-a");
        let cache_b_dir = tmp.path().join("cache-b");
        // Cache A has ONLY root (signed by key A), priority 20.
        export_paths_to_cache_dir(&push_store, &[root.clone()], &cache_a_dir, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();
        // Inject `System: x86_64-linux` into root's narinfo on Cache A.
        let root_narinfo_path = cache_a_dir.join(format!("{}.narinfo", nixbase32::encode(root.store_path.digest())));
        let mut root_narinfo_text = std::fs::read_to_string(&root_narinfo_path).unwrap();
        root_narinfo_text.push_str("System: x86_64-linux\n");
        std::fs::write(&root_narinfo_path, root_narinfo_text).unwrap();

        // Cache B has ONLY leaf (signed by key B), priority 40.
        export_paths_to_cache_dir(
            &push_store,
            std::slice::from_ref(&leaf),
            &cache_b_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();

        let server_a = MockHttpCacheServer::spawn(
            routes_from_cache_dir(&cache_a_dir, 20, "/nix/store"),
            Some("Bearer token-for-a".to_string()),
            None,
        );
        let server_b = MockHttpCacheServer::spawn(routes_from_cache_dir(&cache_b_dir, 40, "/nix/store"), None, None);

        let pull_store = open_test_store(&tmp.path().join("pull"), "/nix/store").await;
        let auth = CacheAuthConfig::new().with_bearer_token(server_a.base_url.as_str(), "token-for-a");

        let report = import_multi_cache_closure(
            &pull_store,
            &root.store_path,
            MultiCachePullOptions {
                // List B before A to also verify priority sorting (A=20 < B=40)!
                cache_urls: vec![server_b.base_url.to_string(), server_a.base_url.to_string()],
                trusted_public_keys: vec![verifier_a, verifier_b],
                auth,
                trust_unsigned: false,
                store_prefix: "/nix/store".to_string(),
            },
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();

        assert!(report.roots_admitted);
        assert_eq!(report.pull.imported_count, 2);
        // Topological order: leaf dependency strictly before root!
        assert_eq!(report.ingestion_order, vec![leaf.store_path.to_string(), root.store_path.to_string()]);
        assert_eq!(report.pull.paths[0].store_path, leaf.store_path.to_string());
        assert_eq!(report.pull.paths[0].source_cache, server_b.base_url.to_string());
        assert_eq!(report.pull.paths[1].store_path, root.store_path.to_string());
        assert_eq!(report.pull.paths[1].source_cache, server_a.base_url.to_string());
        assert_eq!(report.pull.paths[1].deriver.as_deref(), Some(deriver.to_string().as_str()));
        assert!(report.pull.paths[1].ca.is_some());
        assert_eq!(report.pull.paths[1].system.as_deref(), Some("x86_64-linux"));

        // Verify persisted PathInfo in local store preserves Deriver and CA losslessly.
        let persisted_root = pull_store.pathinfo_service().get(*root.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(persisted_root.deriver, Some(deriver));
        assert_eq!(persisted_root.ca, Some(CAHash::Text([9u8; 32])));
        assert!(pull_store.pathinfo_service().get(*leaf.store_path.digest()).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn s3_sigv4_and_file_directory_transports_resolve_cross_cache_closure() {
        let tmp = tempfile::tempdir().unwrap();
        let (signer, verifier) = make_keypair("s3-key-1", 41);

        let push_store = open_test_store(&tmp.path().join("push"), "/nix/store").await;
        let dep = make_signed_path(&push_store, "local-file-dep", b"dep from local file:// cache", vec![], &signer).await;
        let root = make_signed_path(
            &push_store,
            "s3-signed-root",
            b"root from s3:// sigv4 cache",
            vec![dep.store_path.clone()],
            &signer,
        )
        .await;

        let s3_cache_dir = tmp.path().join("s3-cache");
        let file_cache_dir = tmp.path().join("file-cache");
        export_paths_to_cache_dir(
            &push_store,
            std::slice::from_ref(&root),
            &s3_cache_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        export_paths_to_cache_dir(
            &push_store,
            std::slice::from_ref(&dep),
            &file_cache_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();

        // Mock S3/R2 server mounted at `/my-bucket/nix-prefix` requiring AWS4-HMAC-SHA256 Authorization!
        let s3_server = MockHttpCacheServer::spawn(
            routes_from_cache_dir(&s3_cache_dir, 15, "/nix/store"),
            Some("AWS4-HMAC-SHA256 Credential=R2KEYID/".to_string()),
            Some("/my-bucket/nix-prefix".to_string()),
        );
        let endpoint_host_port = format!(
            "{}:{}",
            s3_server.base_url.host_str().unwrap(),
            s3_server.base_url.port().unwrap()
        );
        let s3_url = format!(
            "s3://my-bucket/nix-prefix?endpoint={endpoint_host_port}&region=auto&scheme=http"
        );
        let file_url = Url::from_directory_path(&file_cache_dir).unwrap().to_string();

        let auth = CacheAuthConfig::new().with_s3_credentials(S3Credentials {
            access_key_id: "R2KEYID".to_string(),
            secret_access_key: "R2SECRETKEY".to_string(),
            session_token: None,
            region: Some("auto".to_string()),
            endpoint_url: None,
        });

        let pull_store = open_test_store(&tmp.path().join("pull"), "/nix/store").await;
        let report = import_multi_cache_closure(
            &pull_store,
            &root.store_path,
            MultiCachePullOptions {
                cache_urls: vec![file_url.clone(), s3_url.clone()],
                trusted_public_keys: vec![verifier],
                auth,
                trust_unsigned: false,
                store_prefix: "/nix/store".to_string(),
            },
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();

        assert!(report.roots_admitted);
        assert_eq!(report.pull.imported_count, 2);
        assert_eq!(report.ingestion_order, vec![dep.store_path.to_string(), root.store_path.to_string()]);
        assert_eq!(report.pull.paths[0].source_cache, file_url);
        assert_eq!(report.pull.paths[1].source_cache, s3_url);

        // Confirm every request hitting the S3 server carried a valid SigV4 Authorization header!
        let s3_stats = s3_server.stats();
        assert!(!s3_stats.authorization_headers.is_empty());
        assert!(s3_stats.authorization_headers.iter().all(|hdr| {
            hdr.as_deref()
                .is_some_and(|v| v.starts_with("AWS4-HMAC-SHA256 Credential=R2KEYID/") && v.contains("/auto/s3/aws4_request"))
        }));
    }

    #[tokio::test]
    async fn multi_cache_rejects_nix_store_into_mantle_store_suggesting_nix_compat() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("nix-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let server = MockHttpCacheServer::spawn(routes_from_cache_dir(&cache_dir, 40, "/nix/store"), None, None);

        let pull_store = open_test_store(&tmp.path().join("pull"), "/mantle/store").await;
        let err = MultiCacheClient::preflight(
            &pull_store,
            MultiCachePullOptions {
                cache_urls: vec![server.base_url.to_string()],
                trusted_public_keys: vec![],
                auth: CacheAuthConfig::new(),
                trust_unsigned: true,
                store_prefix: "/mantle/store".to_string(),
            },
        )
        .await
        .err()
        .expect("must fail on StoreDir mismatch");

        let msg = err.to_string();
        assert!(msg.contains("/nix/store"), "expected /nix/store in {msg}");
        assert!(msg.contains("/mantle/store"), "expected /mantle/store in {msg}");
        assert!(msg.contains("--nix-compat"), "expected --nix-compat hint in {msg}");
    }

    #[test]
    fn topological_order_handles_diamond_self_ref_and_cycle() {
        let make = |name: &str, seed: u8| -> StorePath<String> {
            let mut digest = [0u8; 20];
            digest[0] = seed;
            StorePath::from_name_and_digest_fixed(name, digest).unwrap()
        };
        let root = make("root", 1);
        let mid_a = make("mid-a", 2);
        let mid_b = make("mid-b", 3);
        let leaf = make("leaf", 4);

        let mut discovered = BTreeMap::new();
        for (path, refs) in [
            (root.clone(), vec![mid_a.clone(), mid_b.clone(), root.clone()]),
            (mid_a.clone(), vec![leaf.clone(), mid_b.clone()]),
            (mid_b.clone(), vec![leaf.clone(), mid_a.clone()]),
            (leaf.clone(), vec![leaf.clone()]),
        ] {
            discovered.insert(
                *path.digest(),
                DiscoveredMultiCacheMember::Remote(DiscoveredRemoteMember {
                    cache_index: 0,
                    path,
                    narinfo_text: String::new(),
                    references: refs,
                    nar_size: 16,
                }),
            );
        }

        let roots: BTreeSet<[u8; 20]> = [*root.digest()].into_iter().collect();
        let order = topological_ingestion_order(&discovered, &roots);
        assert_eq!(order.len(), 4);
        assert_eq!(order[0], *leaf.digest(), "leaf must come first");
        assert_eq!(*order.last().unwrap(), *root.digest(), "root must come last");
    }

    #[tokio::test]
    async fn cross_cache_closure_falls_back_past_untrusted_high_priority_cache_and_rejects_tampered_dep() {
        let tmp = tempfile::tempdir().unwrap();
        let (untrusted_signer, _untrusted_verifier) = make_keypair("untrusted-key-1", 71);
        let (trusted_signer, trusted_verifier) = make_keypair("trusted-key-1", 72);

        let push_store = open_test_store(&tmp.path().join("push"), "/nix/store").await;
        let dep_trusted = make_signed_path(&push_store, "fallback-dep", b"dep body", vec![], &trusted_signer).await;
        let root_untrusted = make_signed_path(
            &push_store,
            "fallback-root",
            b"root body",
            vec![dep_trusted.store_path.clone()],
            &untrusted_signer,
        )
        .await;
        let root_trusted = make_signed_path(
            &push_store,
            "fallback-root",
            b"root body",
            vec![dep_trusted.store_path.clone()],
            &trusted_signer,
        )
        .await;

        let untrusted_dir = tmp.path().join("cache-untrusted");
        let trusted_dir = tmp.path().join("cache-trusted");
        export_paths_to_cache_dir(
            &push_store,
            &[root_untrusted],
            &untrusted_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        export_paths_to_cache_dir(
            &push_store,
            &[dep_trusted.clone(), root_trusted.clone()],
            &trusted_dir,
            &PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();

        // Untrusted server has higher priority (10) than trusted server (30).
        let server_untrusted =
            MockHttpCacheServer::spawn(routes_from_cache_dir(&untrusted_dir, 10, "/nix/store"), None, None);
        let server_trusted =
            MockHttpCacheServer::spawn(routes_from_cache_dir(&trusted_dir, 30, "/nix/store"), None, None);

        let pull_store = open_test_store(&tmp.path().join("pull-ok"), "/nix/store").await;
        let report = import_multi_cache_closure(
            &pull_store,
            &root_trusted.store_path,
            MultiCachePullOptions {
                cache_urls: vec![server_untrusted.base_url.to_string(), server_trusted.base_url.to_string()],
                trusted_public_keys: vec![trusted_verifier.clone()],
                auth: CacheAuthConfig::new(),
                trust_unsigned: false,
                store_prefix: "/nix/store".to_string(),
            },
            HttpClosureLimits::default(),
        )
        .await
        .unwrap();

        assert!(report.roots_admitted);
        assert_eq!(report.pull.imported_count, 2);
        assert!(report.pull.paths.iter().all(|p| p.source_cache == server_trusted.base_url.to_string()));

        // Now tamper 1 byte of dep's NAR on the trusted server (keeping FileSize identical) ->
        // must fail closed with file-hash-mismatch and keep root absent!
        let mut tampered_routes = routes_from_cache_dir(&trusted_dir, 30, "/nix/store");
        let dep_nar_route = format!("/nar/{}.nar", nixbase32::encode(&dep_trusted.nar_sha256));
        tampered_routes.get_mut(&dep_nar_route).unwrap()[0] ^= 0x01;
        let server_tampered = MockHttpCacheServer::spawn(tampered_routes, None, None);

        let pull_store_fail = open_test_store(&tmp.path().join("pull-tampered"), "/nix/store").await;
        let err = import_multi_cache_closure(
            &pull_store_fail,
            &root_trusted.store_path,
            MultiCachePullOptions {
                cache_urls: vec![server_tampered.base_url.to_string()],
                trusted_public_keys: vec![trusted_verifier],
                auth: CacheAuthConfig::new(),
                trust_unsigned: false,
                store_prefix: "/nix/store".to_string(),
            },
            HttpClosureLimits::default(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("file-hash-mismatch"), "expected file-hash-mismatch, got: {msg}");
        assert!(pull_store_fail.pathinfo_service().get(*root_trusted.store_path.digest()).await.unwrap().is_none());
    }
}
