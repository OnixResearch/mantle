#![forbid(unsafe_code)]

//! Store configuration, request/result types, and service bootstrap helpers.

use super::*;

/// Configuration for opening a store.
pub struct StoreConfig {
    /// Durable authority selected explicitly by the caller.
    pub backend: StoreBackend,

    /// State directory for backend identity and persistent blobs and databases.
    pub state_dir: PathBuf,

    /// Physical output directory (from CLI `--store`). Where root build
    /// outputs are exported on disk. Defaults to the store_dir.
    pub output_dir: PathBuf,

    /// Ordered list of remote binary cache URLs (e.g., "https://cache.nixos.org").
    /// Uses the first URL for existing single-cache dispatch. Empty = no remote substitution.
    pub remote_cache_urls: Vec<String>,

    /// How strictly store-layer fallbacks are handled.
    pub fallback_mode: StoreFallbackMode,

    /// The logical store prefix for derivation paths (e.g. "/crunch/store"
    /// or "/nix/store" in compat mode). Derivation hashes, output paths,
    /// and sandbox layout all use this prefix.
    pub store_dir: String,

    /// Ordered list of read-only base store state directories for overlay
    /// composition. Declared in priority order: base A is consulted before
    /// base B.  The local store remains the writable overlay.  All bases
    /// MUST share the same `store_dir` prefix.  Empty = no overlay composition
    /// (default single-store behavior).
    pub base_state_dirs: Vec<PathBuf>,

    /// Operator-owned admission for remote cache and base-layer sessions.
    /// `None` permits local-only stores, including a declared local base layer;
    /// a configured remote source without an admission authority fails closed.
    pub source_admission: Option<Arc<dyn StoreSourceAdmission>>,
}

impl StoreConfig {
    /// Validate a selected writable store and its read-only bases without creating state.
    pub fn preflight_backend_identity_for(
        backend: StoreBackend,
        state_dir: &Path,
        store_dir: &str,
        base_state_dirs: &[PathBuf],
        source_admission: Option<&dyn StoreSourceAdmission>,
    ) -> Result<(), Error> {
        Self::preflight_backend_identity_with_profile(
            backend,
            backend.profile(),
            state_dir,
            store_dir,
            base_state_dirs,
            source_admission,
        )
    }

    pub(crate) fn preflight_backend_identity_with_profile(
        backend: StoreBackend,
        profile: StoreBackendCapabilityProfile,
        state_dir: &Path,
        store_dir: &str,
        base_state_dirs: &[PathBuf],
        source_admission: Option<&dyn StoreSourceAdmission>,
    ) -> Result<(), Error> {
        // An unsupported overlay composition is refused before any declared base is
        // inspected, so a rejected configuration never touches a caller-declared
        // directory and the refusal does not depend on the base being readable.
        if !base_state_dirs.is_empty() {
            backend.require_overlay_composition(profile)?;
        }
        // The writable state identity is read before any declared base is opened, so a
        // rejected writable state never causes a declared base to be touched. The base
        // identity reads still happen only after the source-session witnesses exist.
        crate::overlay::preflight_store_identity(state_dir, store_dir, backend, profile, !base_state_dirs.is_empty())?;
        let sources = Self::admit_base_sources(base_state_dirs, store_dir, source_admission)?;
        for base_state_dir in &sources.base_dirs {
            crate::overlay::preflight_store_identity(base_state_dir, store_dir, backend, profile, true)?;
        }
        Ok(())
    }

    // Only callers retaining the source-session witnesses may reach raw identity I/O.
    pub(super) fn preflight_admitted_backend_identity(
        backend: StoreBackend,
        profile: StoreBackendCapabilityProfile,
        state_dir: &Path,
        store_dir: &str,
        base_state_dirs: &[PathBuf],
    ) -> Result<(), Error> {
        if !base_state_dirs.is_empty() {
            backend.require_overlay_composition(profile)?;
        }
        crate::overlay::preflight_store_identity(state_dir, store_dir, backend, profile, !base_state_dirs.is_empty())?;
        for base_state_dir in base_state_dirs {
            crate::overlay::preflight_store_identity(base_state_dir, store_dir, backend, profile, true)?;
        }
        Ok(())
    }

    /// Validate the selected backend and any legacy Snix state before obtaining a mutation lock.
    pub fn preflight_backend_identity(&self) -> Result<(), Error> {
        let sources = self.admit_sources()?;
        Self::preflight_admitted_backend_identity(
            self.backend,
            self.backend.profile(),
            &self.state_dir,
            &self.store_dir,
            &sources.base_dirs,
        )
    }

    /// Create a store config with an explicit durable backend.
    ///
    /// Other fields (remote_cache_urls and base_state_dirs) default to empty;
    /// `fallback_mode` defaults to `Practical`.
    pub fn new(backend: StoreBackend, state_dir: PathBuf, output_dir: PathBuf, store_dir: String) -> Self {
        Self {
            backend,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: crate::StoreFallbackMode::Practical,
            store_dir,
            base_state_dirs: Vec::new(),
            source_admission: None,
        }
    }

    /// Set `base_state_dirs` for overlay composition.
    pub fn with_base_state_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.base_state_dirs = dirs;
        self
    }

    /// Add a single base state directory to the overlay stack.
    pub fn add_base_state_dir(mut self, dir: PathBuf) -> Self {
        self.base_state_dirs.push(dir);
        self
    }

    pub(super) fn admit_sources(&self) -> Result<AdmittedSources, Error> {
        let mut sources =
            Self::admit_base_sources(&self.base_state_dirs, &self.store_dir, self.source_admission.as_deref())?;
        for cache_url in &self.remote_cache_urls {
            let parsed =
                Url::parse(cache_url).map_err(|error| Error::Store(format!("invalid substituter URL: {error}")))?;
            let lease = admit_source(
                self.source_admission.as_deref(),
                StoreSource::Substituter(parsed.as_str()),
                &self.store_dir,
            )?;
            sources.remote_urls.push(parsed);
            sources.remote_leases.push(lease);
        }
        Ok(sources)
    }

    fn admit_base_sources(
        base_state_dirs: &[PathBuf],
        store_dir: &str,
        source_admission: Option<&dyn StoreSourceAdmission>,
    ) -> Result<AdmittedSources, Error> {
        let mut sources = AdmittedSources::default();
        for (declaration_index, base_dir) in base_state_dirs.iter().enumerate() {
            let metadata = std::fs::symlink_metadata(base_dir)
                .map_err(|error| Error::Store(format!("opening overlay base {}: {error}", base_dir.display())))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(Error::Store(format!(
                    "overlay-base-not-directory: declaration {declaration_index} is not a direct directory"
                )));
            }
            let canonical = std::fs::canonicalize(base_dir)
                .map_err(|error| Error::Store(format!("resolving overlay base {}: {error}", base_dir.display())))?;
            // A base layer is a local, operator-declared directory, so its
            // admission rests on that declaration and on the base's own trust
            // policy. A configured admission authority stays the authority for a
            // declared base and can still refuse it; only the absence of an
            // authority leaves a local base layer admitted on its own facts.
            let lease: Arc<dyn StoreSourceLease> = match source_admission {
                Some(admission) => admission.admit(StoreSource::BaseLayer(&canonical), store_dir)?,
                None => Arc::new(LocalBaseLayerLease),
            };
            sources.base_leases.push(lease);
            sources.base_dirs.push(canonical);
        }
        Ok(sources)
    }
}

#[derive(Default)]
pub(super) struct AdmittedSources {
    pub(super) remote_urls: Vec<Url>,
    pub(super) remote_leases: Vec<Arc<dyn StoreSourceLease>>,
    pub(super) base_leases: Vec<Arc<dyn StoreSourceLease>>,
    pub(super) base_dirs: Vec<PathBuf>,
}

/// Return type for a successful cache lookup on a single output.
#[derive(Debug, Clone)]
pub struct CacheHit {
    pub path_info: PathInfo,
    pub node: Node,
}

/// Pre-built services for the test-only injected Snix handle.
/// Durable callers open a selected backend with `StoreConfig`.
#[cfg(any(test, feature = "test-support"))]
pub struct StoreHandleServices {
    pub blob_service: Arc<dyn BlobService>,
    pub directory_service: Arc<dyn DirectoryService>,
    pub pathinfo_service: Arc<dyn PathInfoService>,
    pub remote_pathinfo: Option<Arc<dyn PathInfoService>>,
    pub state_dir: PathBuf,
    pub output_dir_str: String,
    /// Output publication adapters called after successful admission.
    pub publishers: Vec<Arc<dyn Publisher>>,
}

/// Outputs and logical NAR-byte accounting reconstructed during shared-result admission.
#[derive(Debug, Clone)]
pub struct ActionResultOutputProbe {
    pub outputs: BTreeMap<String, PathInfo>,
    pub transferred_nar_bytes: u64,
    pub reused_nar_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct NarByteAccounting {
    pub(crate) transferred_nar_bytes: u64,
    pub(crate) reused_nar_bytes: u64,
    pub(crate) nar_size_bytes: u64,
    pub(crate) is_transferred: bool,
}

pub(crate) fn account_action_result_nar_bytes(accounting: NarByteAccounting) -> Result<(u64, u64), String> {
    if accounting.is_transferred {
        let transferred_nar_bytes = accounting
            .transferred_nar_bytes
            .checked_add(accounting.nar_size_bytes)
            .ok_or_else(|| "action-result-transferred-nar-bytes-overflow".to_string())?;
        return Ok((transferred_nar_bytes, accounting.reused_nar_bytes));
    }
    let reused_nar_bytes = accounting
        .reused_nar_bytes
        .checked_add(accounting.nar_size_bytes)
        .ok_or_else(|| "action-result-reused-nar-bytes-overflow".to_string())?;
    Ok((accounting.transferred_nar_bytes, reused_nar_bytes))
}

pub(super) fn advisory_metadata_time_now_secs() -> Result<u64, Error> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| Error::Cache(format!("system clock precedes Unix epoch: {error}")))
}

/// Grouped parameters for persisting a build output.
pub struct PersistOutputRequest<'a> {
    pub output_name: &'a str,
    pub output_path: &'a StorePath<String>,
    pub path_info: PathInfo,
    pub final_node: Node,
    pub provenance: Option<ArtifactProvenance>,
    pub is_root: bool,
    pub root_source: Option<GcRootSource>,
}

/// Grouped parameters for verified source ingestion at an exact logical path.
pub struct VerifiedSourceIngestRequest<'a> {
    pub source_path: &'a Path,
    pub logical_store_path: &'a str,
    pub source_name: &'a str,
    pub signing_key: &'a SigningKey<ed25519_dalek::SigningKey>,
}

/// Immutable NAR observation of a castore source subtree.
///
/// Private fields prevent callers from inventing NAR facts without reading
/// the selected store's content. An absent or changed subtree cannot be
/// published through `admit_verified_source_batch`.
#[derive(Clone, Debug)]
pub struct ObservedSourceSlice {
    pub(super) node: Node,
    pub(super) nar_size: u64,
    pub(super) nar_sha256: [u8; NAR_SHA256_BYTES],
    pub(super) nar_blake3: [u8; 32],
}

impl ObservedSourceSlice {
    #[must_use]
    pub fn node(&self) -> &Node {
        &self.node
    }

    #[must_use]
    pub fn nar_size(&self) -> u64 {
        self.nar_size
    }

    #[must_use]
    pub fn nar_sha256(&self) -> [u8; NAR_SHA256_BYTES] {
        self.nar_sha256
    }

    #[must_use]
    pub fn nar_blake3(&self) -> [u8; 32] {
        self.nar_blake3
    }
}

/// One previously observed source subtree for atomic PathInfo admission.
pub struct VerifiedSourceBatchEntry<'a> {
    pub observed: &'a ObservedSourceSlice,
    pub source_name: &'a str,
    pub signing_key: &'a SigningKey<ed25519_dalek::SigningKey>,
}

/// A logical source path returned only after batch publication succeeds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedSourceBatchResult {
    pub logical_store_path: String,
    pub nar_size: u64,
    pub nar_sha256: [u8; NAR_SHA256_BYTES],
    pub nar_blake3: [u8; 32],
}

pub(super) struct SourceNarObserver {
    pub(super) sha256: Sha256,
    pub(super) blake3: blake3::Hasher,
    pub(super) size: u64,
    pub(super) limit_exceeded: bool,
}

impl SourceNarObserver {
    pub(super) fn new() -> Self {
        Self {
            sha256: Sha256::new(),
            blake3: blake3::Hasher::new(),
            size: 0,
            limit_exceeded: false,
        }
    }

    pub(super) fn finish(self) -> (u64, [u8; NAR_SHA256_BYTES], [u8; 32]) {
        (self.size, self.sha256.finalize().into(), *blake3::Hasher::finalize(&self.blake3).as_bytes())
    }
}

pub(super) struct NarDigestObserver {
    sha256: Sha256,
    size: u64,
}

impl NarDigestObserver {
    pub(super) fn new() -> Self {
        Self {
            sha256: Sha256::new(),
            size: 0,
        }
    }

    pub(super) fn finish(self) -> (u64, [u8; NAR_SHA256_BYTES]) {
        (self.size, self.sha256.finalize().into())
    }
}

impl tokio::io::AsyncWrite for NarDigestObserver {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let added = u64::try_from(bytes.len()).map_err(std::io::Error::other)?;
        let next = self.size.checked_add(added).ok_or_else(|| std::io::Error::other("nar-size-overflow"))?;
        self.sha256.update(bytes);
        self.size = next;
        std::task::Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl tokio::io::AsyncWrite for SourceNarObserver {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let next = u64::try_from(bytes.len()).ok().and_then(|added| self.size.checked_add(added));
        match next {
            Some(next) if next <= SOURCE_SLICE_NAR_MAX_BYTES => {
                self.sha256.update(bytes);
                self.blake3.update(bytes);
                self.size = next;
                std::task::Poll::Ready(Ok(bytes.len()))
            }
            _ => {
                self.limit_exceeded = true;
                std::task::Poll::Ready(Err(std::io::Error::other("verified-source-slice-limit")))
            }
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

pub(super) fn remove_existing_export_path(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

pub(super) fn combine_blob_services(
    overlay: Arc<dyn BlobService>,
    base_services: Vec<Arc<dyn BlobService>>,
) -> Result<Arc<dyn BlobService>, Error> {
    assert!(!base_services.is_empty());
    let mut bases = base_services.into_iter();
    let Some(mut inner) = bases.next() else {
        return Err(Error::Store("overlay blob service requires at least one base".to_string()));
    };
    for base in bases {
        inner = Arc::new(CombinedBlobService::new_no_backfill("base-chain".to_string(), inner, base));
    }
    Ok(Arc::new(CombinedBlobService::new_no_backfill("overlay".to_string(), overlay, inner)))
}

pub(super) fn combine_directory_services(
    overlay: Arc<dyn DirectoryService>,
    base_services: Vec<Arc<dyn DirectoryService>>,
) -> Result<Arc<dyn DirectoryService>, Error> {
    assert!(!base_services.is_empty());
    let mut bases = base_services.into_iter();
    let Some(mut inner) = bases.next() else {
        return Err(Error::Store("overlay directory service requires at least one base".to_string()));
    };
    let read_limit = NonZeroUsize::new(OVERLAY_DIRECTORY_READ_LIMIT)
        .ok_or_else(|| Error::Store("overlay directory read limit must be positive".to_string()))?;
    for base in bases {
        inner = Arc::new(DirectoryCache::new_no_backfill("base-chain".to_string(), inner, base, read_limit));
    }
    Ok(Arc::new(DirectoryCache::new_no_backfill("overlay".to_string(), overlay, inner, read_limit)))
}

pub(super) fn combine_pathinfo_services(
    overlay: Arc<dyn PathInfoService>,
    base_services: Vec<Arc<dyn PathInfoService>>,
) -> Result<Arc<dyn PathInfoService>, Error> {
    assert!(!base_services.is_empty());
    let mut bases = base_services.into_iter();
    let Some(mut inner) = bases.next() else {
        return Err(Error::Store("overlay PathInfo service requires at least one base".to_string()));
    };
    for base in bases {
        inner = Arc::new(PathInfoCache::new_no_backfill("base-chain".to_string(), inner, base));
    }
    Ok(Arc::new(PathInfoCache::new_no_backfill("overlay".to_string(), overlay, inner)))
}

pub(super) fn validate_store_dir(store_dir: &str) -> Result<(), Error> {
    let path = Path::new(store_dir);
    if store_dir.is_empty() || !path.is_absolute() || store_dir.ends_with('/') {
        return Err(Error::Store(format!(
            "logical store directory must be absolute, non-empty, and have no trailing slash: {store_dir:?}"
        )));
    }
    Ok(())
}

pub(super) fn configured_action_result_stores(
    state_dir: &Path,
    base_state_dirs: &[PathBuf],
    remote_urls: &[String],
    sources: &AdmittedSources,
) -> ActionResultStoreSet {
    let policy = crate::action_result::action_result_runtime_policy();
    assert!(policy.limits.max_sources > 0);
    assert!(policy.limits.max_candidates > 0);
    let mut stores = ActionResultStoreSet::new(remote_urls.is_empty());
    if policy.sources.local_enabled {
        stores.add_local(Box::new(LocalActionResultStore::new(state_dir)));
        for (base_index, base_state_dir) in base_state_dirs.iter().enumerate() {
            stores.add_discovery_only(Box::new(Leased::new(
                LocalActionResultStore::new_with_source_id(
                    base_state_dir,
                    format!("base[{}]", base_index.saturating_add(1)),
                ),
                sources.base_leases[base_index].clone(),
            )));
        }
    }
    if !policy.sources.http_enabled {
        return stores;
    }
    for (remote_index, remote_url) in remote_urls.iter().enumerate() {
        let parsed = match Url::parse(remote_url) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(url = %remote_url, error = %error, "shared action-result HTTP source disabled");
                continue;
            }
        };
        match HttpActionResultStore::with_default_timeout(parsed) {
            Ok(store) => stores.add_remote(Box::new(Leased::new(store, sources.remote_leases[remote_index].clone()))),
            Err(error) => {
                tracing::warn!(url = %remote_url, error = %error, "shared action-result HTTP source disabled");
            }
        }
    }
    stores
}

pub fn parse_remote_trusted_public_keys(url_str: &str) -> Result<Vec<VerifyingKey>, String> {
    assert!(!url_str.is_empty(), "substituter URL must not be empty");

    let nix_url_str = format!("nix+{url_str}");
    let nix_url: Url = nix_url_str.parse().map_err(|e| format!("invalid substituter URL '{url_str}': {e}"))?;

    let mut indexed_keys = Vec::<(u32, String)>::with_capacity(MAX_REMOTE_TRUSTED_PUBLIC_KEYS);
    for (key, value) in nix_url.query_pairs() {
        let Some(index_text) = key.strip_prefix("trusted_public_keys[").and_then(|rest| rest.strip_suffix(']')) else {
            continue;
        };
        let index = index_text
            .parse::<u32>()
            .map_err(|e| format!("parsing trusted public key index '{index_text}': {e}"))?;
        if indexed_keys.len() >= MAX_REMOTE_TRUSTED_PUBLIC_KEYS {
            return Err(format!("substituter URL exceeds trusted public key limit {MAX_REMOTE_TRUSTED_PUBLIC_KEYS}"));
        }
        indexed_keys.push((index, value.into_owned()));
    }
    indexed_keys.sort_by_key(|(index, _)| *index);
    if indexed_keys.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("substituter URL repeats a trusted public key index".to_string());
    }

    let expected_key_count = indexed_keys.len();
    let mut trusted_public_keys = Vec::with_capacity(expected_key_count);
    for (_index, key_text) in indexed_keys {
        let key =
            VerifyingKey::parse(&key_text).map_err(|e| format!("parsing trusted public key '{key_text}': {e}"))?;
        trusted_public_keys.push(key);
    }
    assert_eq!(trusted_public_keys.len(), expected_key_count, "every indexed key must produce a verifying key");
    Ok(trusted_public_keys)
}

// -- Service construction (moved from main.rs) --

pub(super) fn open_blob_service(state_dir: &Path) -> Result<Arc<dyn BlobService>, Error> {
    let blob_dir = state_dir.join("blobs");
    std::fs::create_dir_all(&blob_dir)
        .map_err(|e| Error::BlobService(format!("creating blob dir {}: {e}", blob_dir.display())))?;

    let svc = ObjectStoreBlobService::new_local(&blob_dir)
        .map_err(|e| Error::BlobService(format!("opening at {}: {e}", blob_dir.display())))?;

    info!(path = %blob_dir.display(), "blob service opened");
    Ok(Arc::new(svc))
}

pub(super) async fn open_directory_service(state_dir: &Path) -> Result<Arc<dyn DirectoryService>, Error> {
    let db_path = state_dir.join("directories.redb");
    let svc = RedbDirectoryService::new("crunch".to_string(), RedbDirectoryServiceConfig {
        path: Some(db_path.clone()),
        read_only: false,
        cache_size: None,
    })
    .await
    .map_err(|e| Error::DirectoryService(format!("opening {}: {e}", db_path.display())))?;
    Ok(Arc::new(svc))
}

pub(super) async fn open_pathinfo_service(
    state_dir: &Path,
    fallback_mode: StoreFallbackMode,
) -> Result<(Arc<dyn PathInfoService>, Vec<StoreAuditEvent>), Error> {
    assert!(state_dir.is_absolute(), "state_dir must be absolute");
    assert!(state_dir.is_dir(), "state_dir must exist");

    let db_path = state_dir.join("pathinfo.redb");
    match RedbPathInfoService::new("crunch".to_string(), RedbPathInfoServiceConfig {
        path: Some(db_path.clone()),
        read_only: false,
        cache_size: None,
    })
    .await
    {
        Ok(svc) => {
            info!(path = %db_path.display(), "PathInfo database opened");
            Ok((Arc::new(svc), Vec::new()))
        }
        Err(e) => {
            let detail = format!("failed to open PathInfo database at {}: {e}", db_path.display());
            if fallback_mode.is_strict() {
                return Err(Error::PathInfoFallbackRejected { detail });
            }
            tracing::warn!(
                path = %db_path.display(),
                err = %e,
                "failed to open PathInfo database, using in-memory fallback"
            );
            let svc = RedbPathInfoService::new_temporary("crunch".to_string(), RedbPathInfoServiceConfig {
                path: None,
                cache_size: None,
                read_only: false,
            })
            .map_err(|e| Error::PathInfoService(format!("in-memory fallback: {e}")))?;
            let detail = format!("{detail}; using in-memory fallback");
            Ok((Arc::new(svc), vec![StoreAuditEvent::new(StoreAuditKind::PathInfoFallback, detail)]))
        }
    }
}

/// Open a PathInfo service in read-only mode for a base store.
/// This is a simplified version that opens the database read-only
/// and does not provide an in-memory fallback (base must be readable).
pub(super) async fn open_pathinfo_service_read_only(
    state_dir: &Path,
    fallback_mode: StoreFallbackMode,
) -> Result<Arc<dyn PathInfoService>, Error> {
    assert!(state_dir.is_absolute(), "base state_dir must be absolute");
    assert!(state_dir.is_dir(), "base state_dir must exist");

    let db_path = state_dir.join("pathinfo.redb");
    match RedbPathInfoService::new("base".to_string(), RedbPathInfoServiceConfig {
        path: Some(db_path.clone()),
        read_only: true,
        cache_size: None,
    })
    .await
    {
        Ok(svc) => {
            info!(path = %db_path.display(), "base PathInfo database opened (read-only)");
            Ok(Arc::new(svc))
        }
        Err(e) => {
            let detail = format!("failed to open base PathInfo database at {}: {e}", db_path.display());
            if fallback_mode.is_strict() {
                return Err(Error::PathInfoFallbackRejected { detail });
            }
            tracing::warn!(
                path = %db_path.display(),
                err = %e,
                "failed to open base PathInfo database, using in-memory fallback (read-only)"
            );
            let svc = RedbPathInfoService::new_temporary("base".to_string(), RedbPathInfoServiceConfig {
                path: None,
                cache_size: None,
                read_only: false,
            })
            .map_err(|e| Error::PathInfoService(format!("in-memory fallback for base: {e}")))?;
            Ok(Arc::new(svc))
        }
    }
}

/// Remote PathInfo service plus the public keys admitted for its cache.
pub(super) type RemotePathInfoSelection = (Option<Arc<dyn PathInfoService>>, Vec<VerifyingKey>);

pub(super) fn configured_remote_pathinfo(
    config: &StoreConfig,
    sources: &AdmittedSources,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
) -> Result<RemotePathInfoSelection, Error> {
    let Some(cache_url) = config.remote_cache_urls.first() else {
        return Ok((None, Vec::new()));
    };
    let trusted_public_keys = parse_remote_trusted_public_keys(cache_url).map_err(Error::PathInfoService)?;
    let service = build_remote_pathinfo(RemotePathInfoOptions {
        cache_url,
        store_dir: &config.store_dir,
        blob_service,
        directory_service,
        lease: sources.remote_leases[0].clone(),
    })?;
    info!(url = %cache_url, "binary cache substitution enabled");
    Ok((Some(service), trusted_public_keys))
}

pub(super) struct RemotePathInfoOptions<'a> {
    pub(super) cache_url: &'a str,
    pub(super) store_dir: &'a str,
    pub(super) blob_service: Arc<dyn BlobService>,
    pub(super) directory_service: Arc<dyn DirectoryService>,
    pub(super) lease: Arc<dyn StoreSourceLease>,
}

pub(super) fn build_remote_pathinfo(options: RemotePathInfoOptions<'_>) -> Result<Arc<dyn PathInfoService>, Error> {
    assert!(!options.cache_url.is_empty(), "remote cache URL must not be empty");
    assert!(!options.store_dir.is_empty(), "remote cache store prefix must not be empty");

    // NixHTTPPathInfoServiceConfig::try_from expects "nix+https://..." scheme.
    let nix_url_str = format!("nix+{}", options.cache_url);
    let nix_url: url::Url = nix_url_str
        .parse()
        .map_err(|error| Error::PathInfoService(format!("invalid substituter URL '{}': {error}", options.cache_url)))?;

    let config: NixHTTPPathInfoServiceConfig = nix_url
        .try_into()
        .map_err(|error| Error::PathInfoService(format!("remote cache config for '{}': {error}", options.cache_url)))?;
    let config = config.with_store_dir(options.store_dir.to_string()).map_err(|error| {
        Error::PathInfoService(format!("remote cache store prefix '{}': {error}", options.store_dir))
    })?;

    let service = NixHTTPPathInfoService::try_build(
        "crunch-remote".to_string(),
        config,
        options.blob_service,
        options.directory_service,
    )
    .map_err(|error| Error::PathInfoService(format!("building remote cache client: {error}")))?;

    Ok(Arc::new(Leased::new(service, options.lease)))
}
