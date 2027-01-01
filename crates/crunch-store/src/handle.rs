#![forbid(unsafe_code)]

//! StoreHandle: unified access to blob, directory, pathinfo, and remote
//! pathinfo services. Consumers receive a StoreHandle — they do not
//! construct or own individual services.
// r[impl foreign_derivation_import.source_materialization]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use nix_compat::derivation::Derivation;
use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::narinfo::fingerprint_with_store_dir;
use nix_compat::nixhash::CAHash;
use nix_compat::store_path::DIGEST_SIZE;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::StorePathRef;
use reqwest::StatusCode;
use reqwest::redirect::Policy;
use sha2::Digest as _;
use sha2::Sha256;
use snix_castore::Node;
use snix_castore::blobservice::BlobService;
use snix_castore::blobservice::CombinedBlobService;
use snix_castore::blobservice::MemoryBlobService;
use snix_castore::blobservice::ObjectStoreBlobService;
use snix_castore::directoryservice::Cache as DirectoryCache;
use snix_castore::directoryservice::DirectoryService;
use snix_castore::directoryservice::RedbDirectoryService;
use snix_castore::directoryservice::RedbDirectoryServiceConfig;
use snix_castore::import::fs::ingest_path;
use snix_store::nar::NarCalculationService;
use snix_store::nar::SimpleRenderer;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::CachePathInfoService as PathInfoCache;
use snix_store::pathinfoservice::NixHTTPPathInfoService;
use snix_store::pathinfoservice::NixHTTPPathInfoServiceConfig;
use snix_store::pathinfoservice::PathInfoService;
use snix_store::pathinfoservice::RedbPathInfoService;
use snix_store::pathinfoservice::RedbPathInfoServiceConfig;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tracing::info;
use tracing::info as trace_info;
use url::Url;

use crate::ActionResultDiscoveryReport;
use crate::ActionResultPublicationReport;
use crate::ActionResultStoreSet;
use crate::ArtifactProvenance;
use crate::CaMappings;
use crate::Error;
use crate::GcReport;
use crate::GcRootRecord;
use crate::GcRootSource;
use crate::HttpActionResultStore;
use crate::LocalActionResultStore;
use crate::Publisher;
use crate::StoreAuditEvent;
use crate::StoreAuditKind;
use crate::StoreBackend;
use crate::StoreBackendCapabilityProfile;
use crate::StoreFallbackMode;
use crate::StoreSource;
use crate::StoreSourceAdmission;
use crate::StoreSourceLease;
use crate::StoredArtifactAttestation;
use crate::StoredClosureAttestation;
use crate::attestation::artifact_attestation_matches_pathinfo;
use crate::attestation::load_artifact_attestation;
use crate::attestation::load_or_create_runtime_closure_attestation;
use crate::attestation::persist_artifact_attestation;
use crate::completeness::recursive_castore_completeness;
use crate::completeness::recursive_castore_completeness_with_fast_path;
use crate::export::export_castore_to_disk;
use crate::gc;
use crate::metadata_cache::AdvisoryMetadataCache;
use crate::metadata_cache::MetadataCacheKeyInput;
use crate::metadata_cache::MetadataClass;
use crate::metadata_cache::RefreshPolicy;
use crate::metadata_cache::check_metadata_validity;
use crate::metadata_cache::metadata_cache_key;
use crate::metadata_cache::new_metadata_entry;
use crate::overlay::StoreOverlayState;
use crate::path_identity::require_requested_path_identity;
use crate::roots;
use crate::source_admission::Leased;
use crate::source_admission::LocalBaseLayerLease;
use crate::source_admission::admit_source;

pub(crate) const NAR_SHA256_BYTES: usize = 32;
const MAX_PENDING_PUBLICATION_STEPS: usize = 65_536;
const MAX_REMOTE_TRUSTED_PUBLIC_KEYS: usize = 16;
const OVERLAY_DIRECTORY_READ_LIMIT: usize = 1_000_000;
const MAX_LAYERED_CLOSURE_PATHS: usize = 1_000_000;
const MAX_RECORDED_LAYER_SELECTIONS: usize = 65_536;
const SOURCE_SLICE_NAR_MAX_BYTES: u64 = 1_073_741_824;
/// Bound on castore node identities one handle remembers as verified complete.
///
/// At the bound the handle stops inserting and keeps running full checks, so
/// retention never forces an eviction that could admit a stale answer.
const MAX_VERIFIED_COMPLETE_NODES: usize = 65_536;

mod config;
mod delta_substitution;
#[cfg(test)]
mod tests;

pub use config::ActionResultOutputProbe;
pub use config::CacheHit;
pub(crate) use config::NarByteAccounting;
pub use config::ObservedSourceSlice;
pub use config::PersistOutputRequest;
pub use config::StoreConfig;
#[cfg(any(test, feature = "test-support"))]
pub use config::StoreHandleServices;
pub use config::VerifiedSourceBatchEntry;
pub use config::VerifiedSourceBatchResult;
pub use config::VerifiedSourceIngestRequest;
pub(crate) use config::account_action_result_nar_bytes;
pub use config::parse_remote_trusted_public_keys;
use config::*;
pub use delta_substitution::OutputSubstitutionMode;
pub use delta_substitution::OutputSubstitutionReport;
use delta_substitution::RemoteDeltaCapability;

pub(crate) fn path_info_content_and_signature_matches(existing: &PathInfo, candidate: &PathInfo) -> bool {
    existing.store_path == candidate.store_path
        && existing.node == candidate.node
        && existing.references == candidate.references
        && existing.nar_size == candidate.nar_size
        && existing.nar_sha256 == candidate.nar_sha256
        && existing.deriver == candidate.deriver
        && existing.ca == candidate.ca
        && candidate.signatures.iter().all(|signature| existing.signatures.contains(signature))
}

async fn verified_source_candidate(
    request: &VerifiedSourceIngestRequest<'_>,
    store_dir: &str,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
) -> Result<PathInfo, Error> {
    assert!(!request.logical_store_path.is_empty(), "logical_store_path must not be empty");
    assert!(!request.source_name.is_empty(), "source_name must not be empty");
    let store_path = StorePath::from_absolute_path_with_prefix(request.logical_store_path.as_bytes(), store_dir)
        .map_err(|error| {
            Error::Store(format!("verified source logical store path {}: {error}", request.logical_store_path))
        })?;
    let metadata = std::fs::symlink_metadata(request.source_path)
        .map_err(|error| Error::Store(format!("verified source {}: {error}", request.source_path.display())))?;
    if metadata.file_type().is_symlink() {
        return Err(Error::Store(format!(
            "verified source root must not be a symlink: {}",
            request.source_path.display()
        )));
    }
    let node =
        ingest_path::<_, _, _, &[u8]>(blob_service.clone(), directory_service.clone(), request.source_path, None)
            .await
            .map_err(|error| {
                Error::Store(format!("verified source ingest {}: {error}", request.source_path.display()))
            })?;
    let renderer = SimpleRenderer::new(blob_service, directory_service);
    let (nar_size, nar_sha256) = renderer
        .calculate_nar(&node)
        .await
        .map_err(|error| Error::Store(format!("verified source NAR calculation: {error}")))?;
    Ok(signed_path_info_for_node(
        store_path,
        node,
        nar_size,
        nar_sha256,
        request.signing_key,
        store_dir,
        None,
    ))
}

/// Discriminator for the finalized identity of a memoized complete node.
///
/// Executable bits and symlink targets are not part of the key: completeness of
/// a file is a property of its digest and size, and symlinks are inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum VerifiedCompleteNodeKind {
    Directory,
    File,
}

/// Finalized castore node identity whose full tree one handle verified complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct VerifiedCompleteNodeKey {
    kind: VerifiedCompleteNodeKind,
    digest: snix_castore::B3Digest,
    size: u64,
}

/// Return the memo identity of a node, or `None` for inline symlinks.
fn verified_complete_node_key(node: &Node) -> Option<VerifiedCompleteNodeKey> {
    match node {
        Node::Directory { digest, size } => Some(VerifiedCompleteNodeKey {
            kind: VerifiedCompleteNodeKind::Directory,
            digest: *digest,
            size: *size,
        }),
        Node::File { digest, size, .. } => Some(VerifiedCompleteNodeKey {
            kind: VerifiedCompleteNodeKind::File,
            digest: *digest,
            size: *size,
        }),
        Node::Symlink { .. } => None,
    }
}

/// Dynamic dispatch via trait objects. Store operations are I/O-bound so
/// the vtable cost is irrelevant.
pub struct StoreHandle {
    pub(crate) blob_service: Arc<dyn BlobService>,
    pub(crate) directory_service: Arc<dyn DirectoryService>,
    /// Selected durable authority; Snix services are only session scratch under Casita.
    backend: StoreBackend,
    pub(crate) casita_store: Option<Arc<crate::casita::CasitaStore>>,
    pub(crate) pathinfo_service: Arc<dyn PathInfoService>,
    /// Raw writable-overlay services retained for mutation and GC isolation.
    overlay_blob_service: Arc<dyn BlobService>,
    /// Optional zero-copy store-backed blob adapter for Snix writable stores.
    store_backed_blobs: Option<Arc<crate::store_backed_blobs::StoreBackedBlobService>>,
    /// Read-only zero-copy store-backed blob adapters for overlay base layers.
    base_store_backed_blobs: Vec<Arc<Leased<crate::store_backed_blobs::StoreBackedBlobService>>>,
    overlay_directory_service: Arc<dyn DirectoryService>,
    overlay_pathinfo: Arc<dyn PathInfoService>,
    base_pathinfo_inspection_services: Vec<Arc<dyn PathInfoService>>,
    remote_pathinfo: Option<Arc<dyn PathInfoService>>,
    remote_cache_urls: Vec<Url>,
    source_admission: Option<Arc<dyn StoreSourceAdmission>>,
    remote_source_leases: Vec<Arc<dyn StoreSourceLease>>,
    remote_trusted_public_keys: Vec<VerifyingKey>,
    /// Effective caller/destination trust for remote admission. Distinct from
    /// URL-level keys: an absent URL override does not make trust permissive.
    admission_trusted_public_keys: Vec<VerifyingKey>,
    /// Explicit unsigned remote admission; never inferred from an empty key vector.
    trust_unsigned_admission: bool,
    remote_delta_capability: Option<RemoteDeltaCapability>,
    remote_delta_http_client: Option<reqwest::Client>,
    state_dir: PathBuf,
    /// Physical output dir string (from `--store`).
    pub(crate) output_dir_str: String,
    /// Logical store prefix (e.g. "/crunch/store" or "/nix/store").
    store_dir: String,
    /// Startup-time degraded store facts recorded while opening services.
    startup_audit_events: Vec<StoreAuditEvent>,
    /// Output store path -> Node for outputs built/ingested this session.
    pub output_nodes: HashMap<StorePath<String>, Node>,
    /// Absolute output path -> PathInfo for outputs built this session.
    pub built_outputs: HashMap<String, PathInfo>,
    /// Castore node identities this handle verified complete, bounded by
    /// `MAX_VERIFIED_COMPLETE_NODES`.
    ///
    /// The memo is per handle and in memory: it is born empty, never outlives
    /// the process, and is cleared by every handle operation that can remove
    /// castore content. A separate process deleting blobs while this handle is
    /// live was already outside the completeness check's guarantee.
    verified_complete_nodes: HashSet<VerifiedCompleteNodeKey>,
    /// Successful remote substitutions recorded for reporting.
    output_substitution_reports: HashMap<StorePath<String>, OutputSubstitutionReport>,
    /// Exact composed-layer selections observed during this store session.
    read_layer_selections: BTreeMap<String, crate::layer::StoreLayerSelection>,
    /// Persistent writable-overlay CA derivation -> output path mapping.
    pub ca_mappings: CaMappings,
    /// Read-only CA mappings in declared base order.
    base_ca_mappings: Vec<CaMappings>,
    /// Advisory remote metadata cache for accelerating repeat probes.
    /// Loaded from state_dir at construction; saved after each modification.
    #[cfg(not(test))]
    advisory_metadata_cache: AdvisoryMetadataCache,
    #[cfg(test)]
    pub advisory_metadata_cache: AdvisoryMetadataCache,
    /// Advisory shared action-result discovery/publication stores.
    action_result_stores: ActionResultStoreSet,
    /// Accepted ordered base descriptors and generation observations.
    overlay_state: Option<StoreOverlayState>,
    /// Optional managed provenance for selected roots in this build session.
    root_registration: Option<crate::retention::RootRegistration>,
    /// Output publication adapters called after successful admission.
    publishers: Vec<Arc<dyn Publisher>>,
    pending_publication_steps: Vec<crate::PublicationEffectStep>,
}

impl StoreHandle {
    /// Open (or create) a store from a config.
    ///
    /// Initializes blob, directory, and pathinfo services backed by the
    /// state directory. Optionally configures a remote binary cache for
    /// substitution.
    pub async fn open(config: StoreConfig) -> Result<Self, Error> {
        validate_store_dir(&config.store_dir)?;
        // Source admission precedes all base descriptors and backend effects.
        if !config.base_state_dirs.is_empty() {
            return Self::open_overlay(config).await;
        }
        Self::open_single(config).await
    }

    async fn open_single(config: StoreConfig) -> Result<Self, Error> {
        validate_store_dir(&config.store_dir)?;
        let sources = config.admit_sources()?;
        StoreConfig::preflight_admitted_backend_identity(
            config.backend,
            config.backend.profile(),
            &config.state_dir,
            &config.store_dir,
            &sources.base_dirs,
        )?;
        let state_dir = &config.state_dir;
        std::fs::create_dir_all(state_dir)
            .map_err(|e| Error::Store(format!("creating state dir {}: {e}", state_dir.display())))?;
        crate::overlay::ensure_store_identity(state_dir, &config.store_dir, config.backend)?;
        type OpenedStoreServices = (
            Option<Arc<crate::casita::CasitaStore>>,
            Option<Arc<crate::store_backed_blobs::StoreBackedBlobService>>,
            Arc<dyn BlobService>,
            Arc<dyn DirectoryService>,
            Arc<dyn PathInfoService>,
            Vec<StoreAuditEvent>,
        );

        let (
            casita_store,
            store_backed_blobs,
            blob_service,
            directory_service,
            pathinfo_service,
            mut startup_audit_events,
        ): OpenedStoreServices = match config.backend {
            StoreBackend::Snix => {
                let raw_blob_service = open_blob_service(state_dir)?;
                let store_backed = Arc::new(crate::store_backed_blobs::StoreBackedBlobService::new(
                    raw_blob_service,
                    state_dir.to_path_buf(),
                    PathBuf::from(&config.store_dir),
                    false,
                ));
                let blob_service: Arc<dyn BlobService> = store_backed.clone();
                let directory_service = open_directory_service(state_dir).await?;
                let (pathinfo_service, audit_events) = open_pathinfo_service(state_dir, config.fallback_mode).await?;
                (None, Some(store_backed), blob_service, directory_service, pathinfo_service, audit_events)
            }
            StoreBackend::Casita => {
                let store = crate::casita::CasitaStore::open(state_dir, &config.store_dir).await?;
                let blob_service = store.blob_service.clone();
                let directory_service = store.directory_service.clone();
                let pathinfo_service: Arc<dyn PathInfoService> = store.clone();
                (Some(store), None, blob_service, directory_service, pathinfo_service, Vec::new())
            }
        };

        let (remote_pathinfo, remote_trusted_public_keys) =
            configured_remote_pathinfo(&config, &sources, blob_service.clone(), directory_service.clone())?;

        let output_dir_str = config.output_dir.to_str().unwrap_or(&config.store_dir).to_string();
        let ca_mappings = CaMappings::load(&config.state_dir);

        // Warn if CA mappings contain paths from a different store prefix.
        // This happens when switching from /nix/store to /crunch/store (or vice versa).
        let prefix_with_slash = format!("{}/", config.store_dir);
        if let Some(first_stale) = ca_mappings.first_key_with_wrong_prefix(&prefix_with_slash) {
            tracing::warn!(
                stale_path = %first_stale,
                expected_prefix = %config.store_dir,
                "CA mappings contain paths from a different store prefix. \
                 Clear the state directory ({}) to reset.",
                config.state_dir.display(),
            );
        }

        let advisory_metadata_cache = AdvisoryMetadataCache::load(&config.state_dir);
        let action_result_stores =
            configured_action_result_stores(&config.state_dir, &[], &config.remote_cache_urls, &sources);

        Ok(Self {
            backend: config.backend,
            casita_store,
            blob_service: blob_service.clone(),
            directory_service: directory_service.clone(),
            pathinfo_service: pathinfo_service.clone(),
            overlay_blob_service: blob_service,
            store_backed_blobs,
            base_store_backed_blobs: Vec::new(),
            overlay_directory_service: directory_service,
            overlay_pathinfo: pathinfo_service,
            base_pathinfo_inspection_services: Vec::new(),
            remote_pathinfo,
            remote_cache_urls: sources.remote_urls,
            source_admission: config.source_admission,
            remote_source_leases: sources.remote_leases,
            remote_trusted_public_keys,
            admission_trusted_public_keys: Vec::new(),
            trust_unsigned_admission: false,
            remote_delta_capability: None,
            remote_delta_http_client: None,
            state_dir: config.state_dir,
            output_dir_str,
            store_dir: config.store_dir,
            startup_audit_events: std::mem::take(&mut startup_audit_events),
            output_nodes: HashMap::new(),
            built_outputs: HashMap::new(),
            verified_complete_nodes: HashSet::new(),
            output_substitution_reports: HashMap::new(),
            read_layer_selections: BTreeMap::new(),
            ca_mappings,
            base_ca_mappings: Vec::new(),
            advisory_metadata_cache,
            action_result_stores,
            overlay_state: None,
            root_registration: None,
            publishers: Vec::new(),
            pending_publication_steps: Vec::new(),
        })
    }

    /// Open a store with overlay composition: a writable overlay over one or
    /// more read-only base stores.  All bases MUST share the same `store_dir`
    /// prefix as the overlay.  Writes route to the overlay only; bases are
    /// opened read-only.
    ///
    /// When `base_state_dirs` is empty, this is equivalent to `open()`.
    pub async fn open_overlay(mut config: StoreConfig) -> Result<Self, Error> {
        validate_store_dir(&config.store_dir)?;
        // Admit before reading any base identity, descriptor or generation.
        if config.base_state_dirs.is_empty() {
            return Self::open_single(config).await;
        }
        let mut sources = config.admit_sources()?;
        StoreConfig::preflight_admitted_backend_identity(
            config.backend,
            config.backend.profile(),
            &config.state_dir,
            &config.store_dir,
            &sources.base_dirs,
        )?;
        // Use the admitted canonical identity for all subsequent base effects.
        config.base_state_dirs = std::mem::take(&mut sources.base_dirs);

        // Validate every base before creating or opening writable overlay state.
        let overlay_state = crate::overlay::prepare_overlay_state(&config.base_state_dirs, &config.store_dir)?;

        let state_dir = &config.state_dir;
        std::fs::create_dir_all(state_dir)
            .map_err(|e| Error::Store(format!("creating state dir {}: {e}", state_dir.display())))?;
        crate::overlay::ensure_store_identity(state_dir, &config.store_dir, config.backend)?;

        let raw_overlay_blob = open_blob_service(state_dir)?;
        let store_backed_blobs = Arc::new(crate::store_backed_blobs::StoreBackedBlobService::new(
            raw_overlay_blob,
            state_dir.to_path_buf(),
            PathBuf::from(&config.store_dir),
            false,
        ));
        let overlay_blob: Arc<dyn BlobService> = store_backed_blobs.clone();
        let overlay_directory = open_directory_service(state_dir).await?;
        let (overlay_pathinfo, mut startup_audit_events) =
            open_pathinfo_service(state_dir, config.fallback_mode).await?;

        // Open each accepted base through read-only services.
        let mut base_blob_services: Vec<Arc<dyn BlobService>> = Vec::with_capacity(config.base_state_dirs.len());
        let mut base_store_backed_blobs: Vec<Arc<Leased<crate::store_backed_blobs::StoreBackedBlobService>>> =
            Vec::with_capacity(config.base_state_dirs.len());
        let mut base_directory_services: Vec<Arc<dyn DirectoryService>> =
            Vec::with_capacity(config.base_state_dirs.len());
        let mut base_pathinfo_services: Vec<Arc<dyn PathInfoService>> =
            Vec::with_capacity(config.base_state_dirs.len());
        let mut base_pathinfo_inspection_services: Vec<Arc<dyn PathInfoService>> =
            Vec::with_capacity(config.base_state_dirs.len());
        let mut base_ca_mappings = Vec::with_capacity(config.base_state_dirs.len());

        let base_store_dir: Arc<str> = Arc::from(config.store_dir.as_str());
        for (declaration_index, base_dir) in config.base_state_dirs.iter().enumerate() {
            if !base_dir.is_dir() {
                return Err(Error::Store(format!("base state directory does not exist: {}", base_dir.display())));
            }

            // Open base blob service (read-only, no write needed).
            let blob_dir = base_dir.join("blobs");
            if !blob_dir.is_dir() {
                return Err(Error::Store(format!("base blob directory does not exist: {}", blob_dir.display())));
            }
            let base_blob = ObjectStoreBlobService::new_local(&blob_dir)
                .map_err(|e| Error::Store(format!("opening base blob service {}: {e}", blob_dir.display())))?;
            let base_blob = crate::store_backed_blobs::StoreBackedBlobService::new(
                Arc::new(base_blob),
                base_dir.to_path_buf(),
                PathBuf::from(&config.store_dir),
                true,
            );
            let leased_base_blob = Arc::new(Leased::new(base_blob, sources.base_leases[declaration_index].clone()));
            base_store_backed_blobs.push(Arc::clone(&leased_base_blob));
            base_blob_services.push(leased_base_blob);

            // Open base directory service (read-only).
            let base_db_path = base_dir.join("directories.redb");
            let base_directory = RedbDirectoryService::new("base".to_string(), RedbDirectoryServiceConfig {
                path: Some(base_db_path.clone()),
                read_only: true,
                cache_size: None,
            })
            .await
            .map_err(|e| Error::Store(format!("opening base directory {}: {e}", base_db_path.display())))?;
            base_directory_services
                .push(Arc::new(Leased::new(base_directory, sources.base_leases[declaration_index].clone())));

            // Open base pathinfo service (read-only).
            let base_pathinfo: Arc<dyn PathInfoService> = Arc::new(Leased::new(
                open_pathinfo_service_read_only(base_dir, config.fallback_mode).await?,
                sources.base_leases[declaration_index].clone(),
            ));
            base_pathinfo_inspection_services.push(base_pathinfo.clone());
            base_pathinfo_services.push(crate::overlay::trusted_base_pathinfo_service(
                crate::overlay::TrustedBasePathInfoRequest {
                    inner: base_pathinfo,
                    base_state_dir: base_dir,
                    declaration_index,
                    store_dir: base_store_dir.clone(),
                },
            )?);
            base_ca_mappings.push(CaMappings::load(base_dir));
        }

        // Chain services: near=overlay, far=base_stack.
        // For multiple bases, wrap inner layers: overlay -> baseA -> baseB.
        let combined_blob = combine_blob_services(overlay_blob.clone(), base_blob_services)?;
        let combined_directory = combine_directory_services(overlay_directory.clone(), base_directory_services)?;

        // PathInfo writes remain routed to the overlay while reads can fall through.
        let combined_pathinfo = combine_pathinfo_services(overlay_pathinfo.clone(), base_pathinfo_services)?;

        let (remote_pathinfo, remote_trusted_public_keys) =
            configured_remote_pathinfo(&config, &sources, combined_blob.clone(), combined_directory.clone())?;

        let output_dir_str = config.output_dir.to_str().unwrap_or(&config.store_dir).to_string();
        let ca_mappings = CaMappings::load(&config.state_dir);

        let prefix_with_slash = format!("{}/", config.store_dir);
        if let Some(first_stale) = ca_mappings.first_key_with_wrong_prefix(&prefix_with_slash) {
            tracing::warn!(
                stale_path = %first_stale,
                expected_prefix = %config.store_dir,
                "CA mappings contain paths from a different store prefix. \
                 Clear the state directory ({}) to reset.",
                config.state_dir.display(),
            );
        }

        let advisory_metadata_cache = AdvisoryMetadataCache::load(&config.state_dir);
        let action_result_stores = configured_action_result_stores(
            &config.state_dir,
            &config.base_state_dirs,
            &config.remote_cache_urls,
            &sources,
        );

        Ok(Self {
            backend: config.backend,
            casita_store: None,
            blob_service: combined_blob,
            directory_service: combined_directory,
            pathinfo_service: combined_pathinfo,
            overlay_blob_service: overlay_blob,
            store_backed_blobs: Some(store_backed_blobs),
            base_store_backed_blobs,
            overlay_directory_service: overlay_directory,
            overlay_pathinfo,
            base_pathinfo_inspection_services,
            remote_pathinfo,
            remote_cache_urls: sources.remote_urls,
            source_admission: config.source_admission,
            remote_source_leases: sources.remote_leases,
            remote_trusted_public_keys,
            admission_trusted_public_keys: Vec::new(),
            trust_unsigned_admission: false,
            remote_delta_capability: None,
            remote_delta_http_client: None,
            state_dir: config.state_dir,
            output_dir_str,
            store_dir: config.store_dir,
            startup_audit_events: std::mem::take(&mut startup_audit_events),
            output_nodes: HashMap::new(),
            built_outputs: HashMap::new(),
            verified_complete_nodes: HashSet::new(),
            output_substitution_reports: HashMap::new(),
            read_layer_selections: BTreeMap::new(),
            ca_mappings,
            base_ca_mappings,
            advisory_metadata_cache,
            action_result_stores,
            overlay_state: Some(overlay_state),
            root_registration: None,
            publishers: Vec::new(),
            pending_publication_steps: Vec::new(),
        })
    }

    /// Construct a Snix handle from pre-built services for focused compatibility tests.
    /// Injected services are caller-owned; this preflights identity before reading
    /// shell metadata but does not bind identity or open services. Durable callers
    /// must use `open`, which also constructs the selected backend's services.
    /// Casita cannot be injected without its durable repository.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_services_with_store_dir(
        backend: StoreBackend,
        services: StoreHandleServices,
        store_dir: String,
    ) -> Result<Self, Error> {
        if backend != StoreBackend::Snix {
            return Err(Error::Store(
                "casita-store-services-unsupported: open the durable Casita repository".to_string(),
            ));
        }
        StoreConfig::preflight_backend_identity_for(backend, &services.state_dir, &store_dir, &[], None)?;
        let ca_mappings = CaMappings::load(&services.state_dir);
        let advisory_metadata_cache = AdvisoryMetadataCache::load(&services.state_dir);
        let action_result_stores =
            configured_action_result_stores(&services.state_dir, &[], &[], &AdmittedSources::default());
        Ok(Self {
            backend,
            casita_store: None,
            blob_service: services.blob_service.clone(),
            directory_service: services.directory_service.clone(),
            pathinfo_service: services.pathinfo_service.clone(),
            overlay_blob_service: services.blob_service,
            store_backed_blobs: None,
            base_store_backed_blobs: Vec::new(),
            overlay_directory_service: services.directory_service,
            overlay_pathinfo: services.pathinfo_service.clone(),
            base_pathinfo_inspection_services: Vec::new(),
            remote_pathinfo: services.remote_pathinfo,
            remote_cache_urls: Vec::new(),
            source_admission: None,
            remote_source_leases: Vec::new(),
            remote_trusted_public_keys: Vec::new(),
            admission_trusted_public_keys: Vec::new(),
            trust_unsigned_admission: false,
            remote_delta_capability: None,
            remote_delta_http_client: None,
            state_dir: services.state_dir,
            output_dir_str: services.output_dir_str,
            store_dir,
            startup_audit_events: Vec::new(),
            output_nodes: HashMap::new(),
            built_outputs: HashMap::new(),
            verified_complete_nodes: HashSet::new(),
            output_substitution_reports: HashMap::new(),
            read_layer_selections: BTreeMap::new(),
            ca_mappings,
            base_ca_mappings: Vec::new(),
            advisory_metadata_cache,
            action_result_stores,
            overlay_state: None,
            root_registration: None,
            publishers: services.publishers,
            pending_publication_steps: Vec::new(),
        })
    }

    /// Arc-cloned blob service.
    /// Drain the pending publication effect plan.
    ///
    /// Admission records effects; the application shell owns execution.
    pub fn take_publication_effect_plan(&mut self) -> crate::PublicationEffectPlan {
        crate::PublicationEffectPlan {
            steps: std::mem::take(&mut self.pending_publication_steps),
        }
    }

    /// Execute a publication effect plan and return typed observations.
    ///
    /// Failed publication is observed and logged; it never erases the
    /// underlying output admission.
    pub async fn execute_publication_plan(
        &self,
        plan: crate::PublicationEffectPlan,
    ) -> Vec<crate::PublicationObservation> {
        const PUBLISHER_WARN_PREFIX: &str = "output publication failed (admitted anyway)";
        let mut observations = Vec::with_capacity(plan.steps.len());
        for step in &plan.steps {
            let observation = step.execute().await;
            if let Err(err) = &observation.outcome {
                tracing::warn!(path = %step.logical_path, err = %err, PUBLISHER_WARN_PREFIX);
            }
            observations.push(observation);
        }
        observations
    }

    /// Selected durable backend and its declared capability profile.
    pub fn backend(&self) -> StoreBackend {
        self.backend
    }

    /// Read-only check before a guarded Casita GC recovery attempt.
    pub fn casita_gc_fence_pending(state_dir: &Path) -> Result<bool, Error> {
        gc::casita_gc_fence_pending(state_dir)
    }

    /// Finish only previously fenced removals; never acquire a nested lock.
    pub async fn recover_casita_gc_under_guard(&mut self, guard: &crate::StoreMutationGuard) -> Result<(), Error> {
        if !guard.protects_state_dir(&self.state_dir) {
            return Err(Error::MutationLock(
                "gc-plan-stale: recovery guard does not protect selected state directory".to_string(),
            ));
        }
        // Fenced removals delete castore content, so no memoized node identity
        // may outlive this call.
        self.verified_complete_nodes.clear();
        if let Some(store) = &self.casita_store {
            gc::recover_casita_gc(
                &self.state_dir,
                gc::CasitaGcPaths {
                    output_dir_str: &self.output_dir_str,
                    store_dir: &self.store_dir,
                },
                store,
                &mut self.ca_mappings,
            )
            .await?;
        }
        Ok(())
    }

    /// Publish an otherwise unreferenced castore node as one durable Casita root.
    pub async fn admit_castore_payload_root(&self, node: &Node) -> Result<(), Error> {
        if let Some(store) = &self.casita_store {
            store.admit_castore_payload_root(node).await?;
        }
        Ok(())
    }

    /// Rehydrate a retained castore node before a fresh-process cache probe.
    pub async fn rehydrate_castore_payload_root(&self, node: &Node) -> Result<(), Error> {
        if let Some(store) = &self.casita_store {
            store.rehydrate_castore_payload_root(node).await?;
        }
        Ok(())
    }

    pub(crate) fn preflight_casita_archive_trust(&self, import_keys: &[VerifyingKey]) -> Result<(), Error> {
        match self.backend {
            StoreBackend::Snix => Ok(()),
            StoreBackend::Casita => self
                .casita_store
                .as_ref()
                .ok_or_else(|| Error::Store("casita-backend-unavailable: Casita authority is not open".to_string()))?
                .preflight_archive_trust(import_keys),
        }
    }

    pub(crate) fn casita_batch_root_change_limit(&self) -> Option<usize> {
        self.casita_store.as_ref().map(|store| store.repository.limits().max_root_changes)
    }

    pub fn blob_service(&self) -> Arc<dyn BlobService> {
        self.blob_service.clone()
    }

    /// Whether this handle supports zero-copy store-backed blob registration.
    pub(crate) fn supports_store_backed_blobs(&self) -> bool {
        self.store_backed_blobs.is_some()
    }

    /// Atomically register zero-copy store-backed file blob mappings without
    /// duplicating payload bytes into `<state_dir>/blobs`.
    pub(crate) fn register_store_backed_blobs(
        &self,
        entries: &[(snix_castore::B3Digest, crate::store_backed_blobs::StoreBackedBlobRecord)],
    ) -> Result<usize, Error> {
        let Some(store_backed) = self.store_backed_blobs.as_ref() else {
            return Err(Error::Store(
                "zero-copy store adoption requires a Snix store handle with store-backed blob support".to_string(),
            ));
        };
        store_backed.register_batch(entries)
    }

    /// Asynchronously flush any pending backfilled `ImmutableStatStamp` entries
    /// for the writable store-backed blob index without blocking Tokio workers.
    pub async fn flush_store_backed_blob_backfill(&self) -> Result<(), Error> {
        if let Some(store_backed) = self.store_backed_blobs.as_ref() {
            store_backed.flush_backfill().await?;
        }
        Ok(())
    }

    /// Startup-time degraded store facts captured while opening services.
    pub fn startup_audit_events(&self) -> &[StoreAuditEvent] {
        &self.startup_audit_events
    }

    /// Arc-cloned directory service.
    pub fn directory_service(&self) -> Arc<dyn DirectoryService> {
        self.directory_service.clone()
    }

    /// Arc-cloned local pathinfo service.
    pub fn pathinfo_service(&self) -> Arc<dyn PathInfoService> {
        self.pathinfo_service.clone()
    }

    /// Persist a batch of `PathInfo` records into the writable pathinfo layer in
    /// one atomic backend transaction (chunked to the backend's root-change limit
    /// when applicable, e.g. Casita).
    ///
    /// Routes directly to `overlay_pathinfo` so overlay stores commit atomically
    /// to the writable `pathinfo.redb` instead of going through the read-through
    /// cache wrapper.
    pub async fn put_path_infos_batch(&self, path_infos: Vec<PathInfo>) -> Result<(), Error> {
        if path_infos.is_empty() {
            return Ok(());
        }
        let max_batch = self.casita_batch_root_change_limit().unwrap_or(path_infos.len()).max(1);
        let mut pending = path_infos;
        while !pending.is_empty() {
            let chunk_len = pending.len().min(max_batch);
            let rest = pending.split_off(chunk_len);
            let chunk = std::mem::replace(&mut pending, rest);
            self.overlay_pathinfo
                .put_batch_atomic(chunk)
                .await
                .map_err(|error| Error::PathInfoService(format!("persisting PathInfo batch: {error}")))?;
        }
        Ok(())
    }

    pub(crate) fn base_pathinfo_inspection_services(&self) -> Vec<Arc<dyn PathInfoService>> {
        self.base_pathinfo_inspection_services.clone()
    }

    pub(crate) fn overlay_state(&self) -> Option<StoreOverlayState> {
        self.overlay_state.clone()
    }

    pub(crate) fn ca_mapping_snapshots(&self) -> (CaMappings, Vec<CaMappings>) {
        (self.ca_mappings.clone(), self.base_ca_mappings.clone())
    }

    /// Arc-cloned remote pathinfo service (if configured).
    pub fn remote_pathinfo(&self) -> Option<Arc<dyn PathInfoService>> {
        self.remote_pathinfo.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_test_source_admission(&mut self) {
        self.source_admission = Some(Arc::new(crate::source_admission::TestSourceAdmission));
    }

    pub(crate) fn admit_http_source(&self, cache_url: &Url) -> Result<Arc<dyn StoreSourceLease>, Error> {
        admit_source(self.source_admission.as_deref(), StoreSource::Substituter(cache_url.as_str()), &self.store_dir)
    }

    /// The state directory backing this store.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The logical store prefix (e.g. "/crunch/store").
    pub fn store_dir(&self) -> &str {
        &self.store_dir
    }

    pub fn overlay_report(&self) -> Result<Option<crate::StoreOverlayReport>, Error> {
        self.revalidate_overlay_bases()?;
        self.overlay_state.as_ref().map(crate::overlay::overlay_report).transpose()
    }

    pub fn revalidate_overlay_bases(&self) -> Result<(), Error> {
        let Some(state) = self.overlay_state.as_ref() else {
            return Ok(());
        };
        crate::overlay::revalidate_overlay_state(state)
    }

    pub async fn path_info_with_layer(
        &self,
        path: &StorePath<String>,
    ) -> Result<Option<crate::layer::Layered<PathInfo>>, Error> {
        self.revalidate_overlay_bases()?;
        let read = self
            .pathinfo_service
            .get_with_layer(*path.digest())
            .await
            .map_err(|error| Error::Store(format!("PathInfo lookup for {path}: {error}")))?;
        self.revalidate_overlay_bases()?;
        let Some(read) = read else {
            return Ok(None);
        };
        if read.value.store_path != *path {
            return Err(Error::Store(format!(
                "overlay-pathinfo-digest-collision: requested {path}, observed {} in layer {}",
                read.value.store_path, read.layer_index,
            )));
        }
        if self.overlay_state.is_some() && read.layer_index == 0 {
            let trusted_keys = crate::overlay::load_layer_trust_keys(&self.state_dir)?;
            crate::overlay::verify_pathinfo_trust(&read.value, &trusted_keys, &self.store_dir)
                .map_err(|error| Error::Store(format!("overlay-layer-trust-failure for {path}: {error}")))?;
        }
        let shadows = self.pathinfo_shadow_observations(read.layer_index, &read.value).await;
        let mut layered = crate::layer::Layered::from_service_index(read.value, read.layer_index)
            .map_err(|error| Error::Store(format!("mapping PathInfo layer for {path}: {error}")))?;
        layered.shadows = shadows;
        Ok(Some(layered))
    }

    async fn pathinfo_shadow_observations(
        &self,
        selected_layer_index: usize,
        selected: &PathInfo,
    ) -> Vec<crate::layer::LayerShadowObservation> {
        let mut observations = Vec::new();
        for (base_index, service) in self.base_pathinfo_inspection_services.iter().enumerate() {
            let layer_index = base_index.saturating_add(1);
            if layer_index <= selected_layer_index {
                continue;
            }
            let layer = crate::layer::StoreLayer::Base { index: layer_index };
            let status = match service.get(*selected.store_path.digest()).await {
                Ok(Some(lower)) if lower.store_path != selected.store_path => {
                    crate::layer::LayerShadowStatus::DigestCollision
                }
                Ok(Some(lower)) if lower == *selected => crate::layer::LayerShadowStatus::Matching,
                Ok(Some(_)) => crate::layer::LayerShadowStatus::Conflicting,
                Ok(None) => continue,
                Err(_) => crate::layer::LayerShadowStatus::ReadFailure,
            };
            observations.push(crate::layer::LayerShadowObservation { layer, status });
        }
        observations
    }

    fn record_layer_selection<T>(
        &mut self,
        store_path: &StorePath<String>,
        layered: &crate::layer::Layered<T>,
    ) -> Result<(), Error> {
        let key = store_path.to_string();
        if !self.read_layer_selections.contains_key(&key)
            && self.read_layer_selections.len() >= MAX_RECORDED_LAYER_SELECTIONS
        {
            return Err(Error::Store("store layer selection limit exceeded".to_string()));
        }
        self.read_layer_selections
            .insert(key.clone(), crate::layer::StoreLayerSelection::from_layered(key, layered));
        Ok(())
    }

    pub fn take_read_layer_selections(&mut self) -> Vec<crate::layer::StoreLayerSelection> {
        std::mem::take(&mut self.read_layer_selections).into_values().collect()
    }

    pub async fn list_pathinfos_with_layer(&self) -> Result<Vec<crate::layer::Layered<PathInfo>>, Error> {
        use futures::StreamExt;
        use snix_store::pathinfoservice::PathInfoService;

        self.revalidate_overlay_bases()?;
        const LISTED_PATHINFOS_MAX: usize = 1_000_000;
        let mut pathinfos = Vec::new();
        let mut seen = std::collections::BTreeSet::new();

        // Layer 0: the writable overlay. Trust-check entries against the
        // overlay trusted keys exactly as before.
        let mut overlay_stream = self.overlay_pathinfo.list();
        // Empty fresh overlays need no key, but every present record must pass
        // exactly the same trust check as a direct layered lookup.
        let mut overlay_trusted_keys = None;
        let mut remaining = LISTED_PATHINFOS_MAX;
        while let Some(result) = overlay_stream.next().await {
            assert!(remaining > 0, "composed PathInfo listing exceeds {LISTED_PATHINFOS_MAX} entries");
            remaining -= 1;
            let path_info = result.map_err(|err| Error::Store(format!("listing overlay PathInfos: {err}")))?;
            if self.overlay_state.is_some() && overlay_trusted_keys.is_none() {
                overlay_trusted_keys = Some(crate::overlay::load_layer_trust_keys(&self.state_dir)?);
            }
            if let Some(trusted_keys) = &overlay_trusted_keys {
                crate::overlay::verify_pathinfo_trust(&path_info, trusted_keys, &self.store_dir).map_err(|error| {
                    Error::Store(format!("overlay-layer-trust-failure for {}: {error}", path_info.store_path))
                })?;
            }
            seen.insert(path_info.store_path.clone());
            let shadows = self.pathinfo_shadow_observations(0, &path_info).await;
            let mut layered = crate::layer::Layered::from_service_index(path_info, 0)
                .map_err(|error| Error::Store(format!("mapping listed overlay PathInfo layer: {error}")))?;
            layered.shadows = shadows;
            pathinfos.push(layered);
        }

        // Layers 1..: base stores in declaration order; entries already
        // present in a nearer layer are shadowed and skipped.
        for (base_index, base) in self.base_pathinfo_inspection_services.iter().enumerate() {
            let service_index = base_index.checked_add(1).ok_or_else(|| Error::Store("base index overflow".into()))?;
            let base_dir = self
                .overlay_state
                .as_ref()
                .and_then(|state| state.base_state_dirs.get(base_index))
                .ok_or_else(|| Error::Store("listed base has no declared overlay state".to_string()))?;
            let trusted_keys = crate::overlay::load_layer_trust_keys(base_dir)?;
            assert!(remaining > 0, "composed PathInfo listing exceeds {LISTED_PATHINFOS_MAX} entries");
            let mut base_stream = base.list();
            while let Some(result) = base_stream.next().await {
                assert!(remaining > 0, "composed PathInfo listing exceeds {LISTED_PATHINFOS_MAX} entries");
                remaining -= 1;
                let path_info = result.map_err(|err| Error::Store(format!("listing base PathInfos: {err}")))?;
                if !seen.insert(path_info.store_path.clone()) {
                    continue;
                }
                crate::overlay::verify_pathinfo_trust(&path_info, &trusted_keys, &self.store_dir).map_err(|error| {
                    Error::Store(format!("overlay-layer-trust-failure in base {base_index}: {error}"))
                })?;
                let shadows = self.pathinfo_shadow_observations(service_index, &path_info).await;
                let mut layered = crate::layer::Layered::from_service_index(path_info, service_index)
                    .map_err(|error| Error::Store(format!("mapping listed base PathInfo layer: {error}")))?;
                layered.shadows = shadows;
                pathinfos.push(layered);
            }
        }

        assert!(pathinfos.len() <= LISTED_PATHINFOS_MAX, "listing bound must hold");
        pathinfos.sort_by(|left, right| left.value.store_path.cmp(&right.value.store_path));
        self.revalidate_overlay_bases()?;
        Ok(pathinfos)
    }

    pub async fn discover_action_results(&self, action_ref: &str) -> ActionResultDiscoveryReport {
        self.action_result_stores.discover(action_ref).await
    }

    pub async fn probe_action_result_outputs(
        &self,
        record: &crunch_action_result_core::ActionResultRecord,
    ) -> Result<ActionResultOutputProbe, String> {
        let mut outputs = BTreeMap::new();
        let mut transferred_nar_bytes = 0_u64;
        let mut reused_nar_bytes = 0_u64;
        for output in &record.outputs {
            let store_path = StorePath::from_absolute_path_with_prefix(output.store_path.as_bytes(), &self.store_dir)
                .map_err(|_| format!("action-result-output-store-path-invalid:{}", output.store_path))?;
            let digest = *store_path.digest();
            let local = self
                .pathinfo_service
                .get(digest)
                .await
                .map_err(|error| format!("action-result-local-pathinfo-query:{error}"))?;
            let (path_info, transferred) = match local {
                Some(path_info) => (path_info, false),
                None => {
                    let remote = self
                        .remote_pathinfo
                        .as_ref()
                        .ok_or_else(|| "action-result-output-pathinfo-missing".to_string())?;
                    let path_info = remote
                        .get(digest)
                        .await
                        .map_err(|error| format!("action-result-remote-pathinfo-query:{error}"))?
                        .ok_or_else(|| "action-result-output-pathinfo-missing".to_string())?;
                    (path_info, true)
                }
            };
            if path_info.store_path != store_path {
                return Err("action-result-output-pathinfo-store-path-mismatch".to_string());
            }
            if !self
                .castore_has_complete_content(&path_info.node)
                .await
                .map_err(|error| format!("action-result-object-completeness:{error}"))?
            {
                return Err("action-result-output-object-incomplete".to_string());
            }
            (transferred_nar_bytes, reused_nar_bytes) = account_action_result_nar_bytes(NarByteAccounting {
                transferred_nar_bytes,
                reused_nar_bytes,
                nar_size_bytes: path_info.nar_size,
                is_transferred: transferred,
            })?;
            if outputs.insert(output.name.clone(), path_info).is_some() {
                return Err("action-result-output-name-duplicate".to_string());
            }
        }
        Ok(ActionResultOutputProbe {
            outputs,
            transferred_nar_bytes,
            reused_nar_bytes,
        })
    }

    pub async fn admit_action_result_outputs(
        &mut self,
        outputs: &BTreeMap<String, PathInfo>,
        is_root: bool,
        root_source: Option<GcRootSource>,
    ) -> Result<(), Error> {
        for (output_name, path_info) in outputs {
            self.persist_and_export_signed_output(PersistOutputRequest {
                output_name,
                output_path: &path_info.store_path,
                path_info: path_info.clone(),
                final_node: path_info.node.clone(),
                provenance: None,
                is_root,
                root_source,
            })
            .await?;
        }
        Ok(())
    }

    pub async fn publish_local_action_result(
        &self,
        record: &crunch_action_result_core::SignedActionResultRecord,
    ) -> Result<Vec<ActionResultPublicationReport>, String> {
        self.action_result_stores.publish_local(record).await
    }

    pub async fn publish_remote_action_result(
        &self,
        record: &crunch_action_result_core::SignedActionResultRecord,
    ) -> Result<Vec<ActionResultPublicationReport>, String> {
        self.action_result_stores.publish_remote(record).await
    }

    pub fn replace_action_result_stores(&mut self, stores: ActionResultStoreSet) {
        self.action_result_stores = stores;
    }

    pub(crate) fn take_action_result_stores(&mut self) -> ActionResultStoreSet {
        std::mem::replace(&mut self.action_result_stores, ActionResultStoreSet::new(false))
    }

    pub fn list_retained_roots(&self) -> Result<Vec<GcRootRecord>, Error> {
        roots::list_roots(&self.state_dir)
    }

    pub async fn pin_retained_root(
        &self,
        logical_path: &str,
        owner_label: &str,
        reason: &str,
    ) -> Result<GcRootRecord, Error> {
        if let Some(store) = &self.casita_store {
            store.require_recovered_gc()?;
        }
        self.revalidate_overlay_bases()?;
        let root = roots::pin_root_for_owner(
            &self.state_dir,
            &self.store_dir,
            self.pathinfo_service.as_ref(),
            logical_path,
            owner_label,
            reason,
        )
        .await?;
        self.revalidate_overlay_bases()?;
        Ok(root)
    }

    pub fn unpin_retained_root(
        &self,
        logical_path: &str,
        owner_label: &str,
        reason: Option<&str>,
    ) -> Result<Option<GcRootRecord>, Error> {
        if let Some(store) = &self.casita_store {
            store.require_recovered_gc()?;
        }
        let owner = roots::operator_owner(owner_label)?;
        roots::unpin_root_for_owner_reason(
            &self.state_dir,
            roots::LogicalStorePathRef {
                logical_path,
                store_dir: &self.store_dir,
            },
            &owner,
            reason,
        )
    }

    pub fn set_root_registration(&mut self, registration: Option<crate::retention::RootRegistration>) {
        self.root_registration = registration;
    }

    /// Set the caller/destination trust policy used at remote admission.
    ///
    /// This is deliberately separate from URL-level cache overrides. An empty
    /// URL-level key list never implies permissive admission; explicit
    /// `trust_unsigned` is the only way to admit unauthenticated metadata.
    pub(crate) fn set_remote_admission_trust(&mut self, keys: Vec<VerifyingKey>, trust_unsigned: bool) {
        assert!(keys.len() <= 4_096, "trusted key count must stay bounded");
        self.admission_trusted_public_keys = keys;
        self.trust_unsigned_admission = trust_unsigned;
    }

    pub async fn register_retained_root(
        &self,
        store_path: &StorePath<String>,
        source: GcRootSource,
    ) -> Result<GcRootRecord, Error> {
        if let Some(store) = &self.casita_store {
            store.require_recovered_gc()?;
        }
        self.revalidate_overlay_bases()?;
        let root = match &self.root_registration {
            Some(registration) => {
                roots::register_root_with_registration(
                    &self.state_dir,
                    &self.store_dir,
                    self.pathinfo_service.as_ref(),
                    store_path,
                    source,
                    registration.clone(),
                )
                .await
            }
            None => {
                roots::register_root(
                    &self.state_dir,
                    &self.store_dir,
                    self.pathinfo_service.as_ref(),
                    store_path,
                    source,
                )
                .await
            }
        }?;
        self.revalidate_overlay_bases()?;
        Ok(root)
    }

    pub async fn garbage_collect(&mut self, accepted_plan_id: Option<&str>) -> Result<GcReport, Error> {
        self.garbage_collect_with_castore_roots(accepted_plan_id, &[]).await
    }
    /// Casita GC requires the caller's already-held lock for recovery and execution.
    pub async fn garbage_collect_under_guard(
        &mut self,
        guard: &crate::StoreMutationGuard,
        accepted_plan_id: Option<&str>,
    ) -> Result<GcReport, Error> {
        self.garbage_collect_with_castore_roots_under_guard(guard, accepted_plan_id, &[]).await
    }

    /// Plan and execute with the same-state mutation guard, never reacquiring it.
    pub async fn garbage_collect_with_castore_roots_under_guard(
        &mut self,
        guard: &crate::StoreMutationGuard,
        accepted_plan_id: Option<&str>,
        retained_castore_roots: &[Node],
    ) -> Result<GcReport, Error> {
        self.recover_casita_gc_under_guard(guard).await?;
        self.garbage_collect_inner(accepted_plan_id, retained_castore_roots).await
    }

    pub async fn garbage_collect_with_castore_roots(
        &mut self,
        accepted_plan_id: Option<&str>,
        retained_castore_roots: &[Node],
    ) -> Result<GcReport, Error> {
        if self.backend == StoreBackend::Casita {
            return Err(Error::MutationLock(
                "casita-gc-guard-required: use garbage_collect_with_castore_roots_under_guard".to_string(),
            ));
        }
        self.garbage_collect_inner(accepted_plan_id, retained_castore_roots).await
    }

    async fn garbage_collect_inner(
        &mut self,
        accepted_plan_id: Option<&str>,
        retained_castore_roots: &[Node],
    ) -> Result<GcReport, Error> {
        self.revalidate_overlay_bases()?;
        // GC removes castore blobs and directories, so every memoized identity
        // must be re-checked against the services afterwards.
        self.verified_complete_nodes.clear();
        let ctx = gc::GcContext {
            state_dir: &self.state_dir,
            output_dir_str: &self.output_dir_str,
            store_dir: &self.store_dir,
            overlay_pathinfo: self.overlay_pathinfo.as_ref(),
            composed_pathinfo: self.pathinfo_service.as_ref(),
            overlay_directory_service: self.overlay_directory_service.as_ref(),
            overlay_blob_service: self.overlay_blob_service.as_ref(),
            overlay_plan_identity: self.overlay_state.as_ref().map(|state| state.plan.plan_identity.into_bytes()),
            retained_castore_roots,
            casita_store: self.casita_store.clone(),
        };
        let report = gc::run_gc(&ctx, &mut self.ca_mappings, accepted_plan_id).await?;
        self.revalidate_overlay_bases()?;
        Ok(report)
    }

    /// Render a NAR archive from a castore node into an arbitrary writer.
    ///
    /// Streams the archive without buffering the full content in memory.
    /// The writer receives the raw (uncompressed) NAR byte stream.
    /// Collect stored PathInfo records, bounded inside the store shell.
    ///
    /// Named administration operation; raw PathInfo services stay private.
    pub async fn store_list_pathinfos_bounded(&self, max_entries: u32) -> Result<Vec<PathInfo>, Error> {
        use futures::StreamExt;
        use snix_store::pathinfoservice::PathInfoService;

        assert!(max_entries > 0, "pathinfo scan bound must be positive");
        let mut stream = self.pathinfo_service().list();
        let mut results = Vec::new();
        let scan_bound = usize::try_from(max_entries).unwrap_or(usize::MAX);
        for _ in 0..scan_bound {
            let Some(result) = stream.next().await else {
                return Ok(results);
            };
            let path_info = result.map_err(|err| Error::PathInfoService(format!("listing pathinfo: {err}")))?;
            results.push(path_info);
        }
        if stream.next().await.is_none() {
            return Ok(results);
        }
        Err(Error::Store(format!("pathinfo scan exceeds {max_entries} entries")))
    }

    pub async fn render_nar<W: tokio::io::AsyncWrite + Unpin + Send>(
        &self,
        node: &Node,
        dest: &mut W,
    ) -> Result<(), Error> {
        use snix_store::nar::write_nar;

        const NAR_DUPLEX_BUF_BYTES: usize = 64 * 1024;

        let (mut reader, writer) = tokio::io::duplex(NAR_DUPLEX_BUF_BYTES);
        let node = node.clone();
        let blob_service = self.blob_service();
        let directory_service = self.directory_service();

        let write_task = tokio::spawn(async move { write_nar(writer, &node, blob_service, directory_service).await });

        // r[impl mantle.io_fault.fixtures] Fault the actual NAR stream write
        // at the store adapter, without changing the production copy.
        #[cfg(test)]
        let copy_result = async {
            let count = crate::fault_scope::fallible!(tokio::io::copy(&mut reader, dest).await);
            Ok::<_, std::io::Error>(count)
        }
        .await;
        #[cfg(not(test))]
        let copy_result = tokio::io::copy(&mut reader, dest).await;
        copy_result.map_err(|e| Error::Export(format!("streaming NAR: {e}")))?;

        write_task
            .await
            .map_err(|e| Error::Export(format!("NAR writer task panicked: {e}")))?
            .map_err(|e| Error::Export(format!("rendering NAR: {e}")))?;

        Ok(())
    }

    /// Recompute the NAR size and SHA-256 of one stored node from its content.
    ///
    /// The NAR is rendered from the castore's present bytes; the recorded
    /// PathInfo digest is never trusted for this measurement.
    pub async fn recompute_nar_sha256(&self, node: &Node) -> Result<([u8; NAR_SHA256_BYTES], u64), Error> {
        assert!(
            !matches!(node, Node::Directory { size, .. } if *size == u64::MAX),
            "directory size must not be sentinel value"
        );
        let mut observer = NarDigestObserver::new();
        self.render_nar(node, &mut observer).await?;
        let (size, sha256) = observer.finish();
        debug_assert_eq!(sha256.len(), NAR_SHA256_BYTES);
        Ok((sha256, size))
    }

    /// Observe one already-stored source subtree without granting publication authority.
    pub async fn observe_source_slice(&self, root: &Node, subpath: &str) -> Result<ObservedSourceSlice, Error> {
        if subpath.starts_with('/') {
            return Err(Error::Store(format!("verified-source-slice-invalid-subpath: {subpath}")));
        }
        let mut node = root.clone();
        if !subpath.is_empty() {
            for part in subpath.split('/') {
                let component = snix_castore::PathComponent::try_from(part)
                    .map_err(|error| Error::Store(format!("verified-source-slice-invalid-subpath: {error}")))?;
                let digest = match &node {
                    Node::Directory { digest, .. } => *digest,
                    Node::Symlink { .. } => {
                        return Err(Error::Store(format!("verified-source-slice-symlink-traversal: {subpath}")));
                    }
                    Node::File { .. } => {
                        return Err(Error::Store(format!("verified-source-slice-absent: {subpath}")));
                    }
                };
                let directory = self
                    .directory_service
                    .get(&digest)
                    .await
                    .map_err(|error| Error::Store(format!("verified-source-slice-absent: {subpath}: {error}")))?
                    .ok_or_else(|| Error::Store(format!("verified-source-slice-absent: {subpath}")))?;
                node = directory
                    .nodes()
                    .find(|(name, _)| name.as_ref() == component.as_ref())
                    .map(|(_, child)| child.clone())
                    .ok_or_else(|| Error::Store(format!("verified-source-slice-absent: {subpath}")))?;
            }
        }
        if matches!(node, Node::Symlink { .. }) {
            return Err(Error::Store(format!("verified-source-slice-symlink-traversal: {subpath}")));
        }
        if !self.castore_has_complete_content(&node).await? {
            return Err(Error::Store(format!("verified-source-slice-absent: incomplete castore at {subpath}")));
        }
        let mut observer = SourceNarObserver::new();
        if let Err(error) = self.render_nar(&node, &mut observer).await {
            if observer.limit_exceeded {
                return Err(Error::Store(format!(
                    "verified-source-slice-limit: NAR exceeds {SOURCE_SLICE_NAR_MAX_BYTES} bytes"
                )));
            }
            return Err(error);
        }
        let (nar_size, nar_sha256, nar_blake3) = observer.finish();
        Ok(ObservedSourceSlice {
            node,
            nar_size,
            nar_sha256,
            nar_blake3,
        })
    }

    /// Check whether the castore has the content referenced by a Node.
    ///
    /// Files: probe blob_service. Directories: probe directory_service.
    /// Symlinks: always present (target is inline in the Node).
    pub async fn castore_has_content(&self, node: &Node) -> Result<bool, Error> {
        // Tiger Style: verify node structural invariant.
        debug_assert!(
            !matches!(node, Node::Directory { size, .. } if *size == u64::MAX),
            "directory size must not be sentinel value"
        );
        match node {
            Node::File { digest, .. } => {
                self.blob_service.has(digest).await.map_err(|e| Error::BlobService(format!("existence check: {e}")))
            }
            Node::Directory { digest, .. } => self
                .directory_service
                .get(digest)
                .await
                .map(|opt| opt.is_some())
                .map_err(|e| Error::DirectoryService(format!("existence check: {e}"))),
            Node::Symlink { .. } => Ok(true),
        }
    }

    /// Recursive castore completeness check (r[impl cache_substitution.castore_completeness]).
    ///
    /// Returns `true` if the full tree rooted at `node` is present in
    /// local castore storage.  Checks all child blobs/directories
    /// recursively (bounded by `MAX_RECURSIVE_NODES` and `MAX_DEPTH`).
    /// The free function stays uncached: every call checks the active services
    /// so stale process-global state cannot admit an action result whose data
    /// was removed or never imported. Only the handle-level memo in
    /// [`Self::castore_node_verified_complete`] skips honest repeats.
    pub async fn castore_has_complete_content(&self, node: &Node) -> Result<bool, Error> {
        recursive_castore_completeness(&*self.blob_service, &*self.directory_service, node).await
    }

    /// Verify one castore node's completeness at most once per handle.
    ///
    /// r[impl cache_substitution.completeness_memo] A memo hit returns `true`
    /// without touching the services. Otherwise this runs the full recursive
    /// check and records the finalized node identity only when the check
    /// succeeds, so an incomplete node is re-checked on every call. The memo is
    /// bounded by `MAX_VERIFIED_COMPLETE_NODES`: at the bound this keeps doing
    /// full checks instead of evicting entries. A symlink is inline and needs
    /// no entry. The memo survives only while this handle does, and every
    /// handle operation that can delete castore content clears it.
    #[tracing::instrument(skip_all, name = "crunch_store.handle.castore_node_verified_complete")]
    pub async fn castore_node_verified_complete(&mut self, node: &Node) -> Result<bool, Error> {
        assert!(!self.store_dir.is_empty(), "logical store prefix must not be empty");
        debug_assert!(
            self.verified_complete_nodes.len() <= MAX_VERIFIED_COMPLETE_NODES,
            "verified complete node memo must stay within its bound"
        );
        let Some(key) = verified_complete_node_key(node) else {
            return self.castore_has_complete_content(node).await;
        };
        if self.verified_complete_nodes.contains(&key) {
            return Ok(true);
        }
        let mut store_backed_refs = Vec::with_capacity(self.base_store_backed_blobs.len().saturating_add(1));
        if let Some(overlay_store_backed) = self.store_backed_blobs.as_deref() {
            store_backed_refs.push(overlay_store_backed);
        }
        for leased_base in &self.base_store_backed_blobs {
            store_backed_refs.push(&leased_base.inner);
        }
        let is_complete = recursive_castore_completeness_with_fast_path(
            &*self.blob_service,
            &*self.directory_service,
            &store_backed_refs,
            node,
        )
        .await?;
        if !is_complete {
            return Ok(false);
        }
        if self.verified_complete_nodes.len() < MAX_VERIFIED_COMPLETE_NODES {
            self.verified_complete_nodes.insert(key);
        }
        Ok(true)
    }

    /// Read the full content of a file blob from castore.
    pub async fn read_blob(&self, node: &Node) -> Result<Vec<u8>, Error> {
        use tokio::io::AsyncReadExt;

        let digest = match node {
            Node::File { digest, size, .. } => {
                const MAX_BLOB_READ_BYTES: u64 = 8_388_608;
                if *size > MAX_BLOB_READ_BYTES {
                    return Err(Error::BlobService(format!(
                        "blob too large to read: {size} bytes (limit: {MAX_BLOB_READ_BYTES})"
                    )));
                }
                *digest
            }
            other => {
                return Err(Error::BlobService(format!("read_blob called on non-file node: {other:?}")));
            }
        };

        let mut reader = self
            .blob_service
            .open_read(&digest)
            .await
            .map_err(|e| Error::BlobService(format!("opening blob: {e}")))?
            .ok_or_else(|| {
                Error::BlobService(format!("blob not found: {}", data_encoding::HEXLOWER.encode(digest.as_slice())))
            })?;

        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.map_err(|e| Error::BlobService(format!("reading blob: {e}")))?;

        Ok(buf)
    }

    /// The output directory string (from `--store`).
    pub fn output_dir_str(&self) -> &str {
        &self.output_dir_str
    }

    pub fn take_output_substitution_report(
        &mut self,
        output_path: &StorePath<String>,
    ) -> Option<OutputSubstitutionReport> {
        self.output_substitution_reports.remove(output_path)
    }

    pub fn record_verified_output_substitution_report(
        &mut self,
        output_path: &StorePath<String>,
        report: OutputSubstitutionReport,
    ) {
        self.record_output_substitution_report(output_path, report);
    }

    fn record_output_substitution_report(&mut self, output_path: &StorePath<String>, report: OutputSubstitutionReport) {
        let previous = self.output_substitution_reports.insert(output_path.clone(), report);
        debug_assert!(previous.is_none(), "substitution report should only be recorded once per output path");
    }

    /// Reuse a previously known castore node for `path` when possible.
    ///
    /// Snix checks the session cache before local PathInfo. Casita always
    /// rechecks its durable root, envelope, and trust policy instead of treating
    /// session nodes as authority. Returns `None` when no reusable local node
    /// is known or when the referenced castore content is missing.
    pub async fn cached_node_for_path(&mut self, path: &StorePath<String>) -> Result<Option<Node>, Error> {
        Ok(self.cached_node_for_path_with_layer(path).await?.map(|read| read.value))
    }

    pub async fn cached_node_for_path_with_layer(
        &mut self,
        path: &StorePath<String>,
    ) -> Result<Option<crate::layer::Layered<Node>>, Error> {
        if path.name().is_empty() || !path.to_string().contains('-') {
            return Err(Error::Store(format!("invalid logical store path: {path}")));
        }
        if self.backend == StoreBackend::Snix
            && let Some(node) = self.output_nodes.get(path).cloned()
        {
            if self.castore_node_verified_complete(&node).await? {
                return Ok(Some(crate::layer::Layered::overlay(node)));
            }
            self.output_nodes.remove(path);
            return Ok(None);
        }

        let Some(path_info) = self.path_info_with_layer(path).await? else {
            return Ok(None);
        };
        if !self.castore_node_verified_complete(&path_info.value.node).await? {
            if self.overlay_state.is_none() {
                return Ok(None);
            }
            return Err(Error::Store(format!(
                "overlay-content-incomplete: {path} selected from {} has incomplete castore content",
                path_info.layer,
            )));
        }
        self.revalidate_overlay_bases()?;
        self.record_layer_selection(path, &path_info)?;

        let layered_node = path_info.map(|value| value.node);
        if self.backend == StoreBackend::Snix && layered_node.layer.is_overlay() {
            self.output_nodes.insert(path.clone(), layered_node.value.clone());
        }
        Ok(Some(layered_node))
    }

    /// Return one complete local PathInfo without exporting it to the physical store.
    ///
    /// This is the lookup half of [`Self::export_cached_path_info`]: it applies the same castore
    /// completeness and PathInfo identity checks and neither materializes the path nor records a
    /// built output.
    // r[impl foreign_derivation_import.hydrated_input_verification_once]
    pub async fn cached_path_info(&mut self, path: &StorePath<String>) -> Result<Option<PathInfo>, Error> {
        assert!(!path.name().is_empty(), "store path name must not be empty");
        assert!(path.to_string().contains('-'), "logical store path must carry a name separator");
        let Some(node) = self.cached_node_for_path(path).await? else {
            return Ok(None);
        };
        let path_info = self
            .pathinfo_service
            .get(*path.digest())
            .await
            .map_err(|error| Error::Store(format!("PathInfo lookup for {path}: {error}")))?
            .ok_or_else(|| Error::Store(format!("cached node has no PathInfo: {path}")))?;
        if path_info.store_path != *path || path_info.node != node {
            return Err(Error::Store(format!("cached PathInfo changed during lookup: {path}")));
        }
        debug_assert_eq!(path_info.store_path, *path);
        debug_assert_eq!(path_info.node, node);
        Ok(Some(path_info))
    }

    /// Return and physically export one complete local PathInfo.
    pub async fn export_cached_path_info(&mut self, path: &StorePath<String>) -> Result<Option<PathInfo>, Error> {
        assert!(!path.name().is_empty(), "store path name must not be empty");
        let Some(path_info) = self.cached_path_info(path).await? else {
            return Ok(None);
        };
        self.export_output_if_needed(path, &path_info.node, true).await?;
        self.built_outputs
            .insert(path.to_absolute_path_with_prefix(&self.output_dir_str), path_info.clone());
        Ok(Some(path_info))
    }

    pub fn resolve_ca_mapping(
        &self,
        drv_abs: &str,
        output_name: &str,
    ) -> Result<Option<crate::layer::Layered<String>>, Error> {
        self.revalidate_overlay_bases()?;
        if let Some(path) = self.ca_mappings.get(drv_abs, output_name) {
            return Ok(Some(crate::layer::Layered::overlay(path.to_string())));
        }
        for (base_index, mappings) in self.base_ca_mappings.iter().enumerate() {
            if let Some(path) = mappings.get(drv_abs, output_name) {
                return Ok(Some(crate::layer::Layered {
                    value: path.to_string(),
                    layer: crate::layer::StoreLayer::Base {
                        index: base_index.saturating_add(1),
                    },
                    shadows: Vec::new(),
                }));
            }
        }
        Ok(None)
    }

    /// Record a CA mapping and persist to disk.
    pub fn insert_ca_mapping(&mut self, drv_abs: &str, output_name: &str, ca_abs: &str) {
        self.ca_mappings.insert(drv_abs, output_name, ca_abs);
        self.ca_mappings.save(&self.state_dir);
    }

    // -- Cache checking --

    /// Check whether all outputs of a derivation are cached.
    ///
    /// Returns `Some(outputs)` on full hit, `None` on any miss.
    /// Checks local PathInfo + castore content, falls back to remote
    /// binary cache substitution.
    pub async fn check_cache(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        is_root: bool,
        root_source: Option<GcRootSource>,
    ) -> Result<Option<HashMap<String, PathInfo>>, Error> {
        assert!(!derivation.outputs.is_empty(), "derivation must have at least one output");

        let mut infos = HashMap::with_capacity(derivation.outputs.len());
        let drv_abs = drv_path.to_absolute_path_with_prefix(&self.store_dir);

        let is_fod = derivation.outputs.values().any(|o| o.ca_hash.is_some());

        for (output_name, output) in &derivation.outputs {
            let output_path: StorePath<String> = match output.path.as_ref() {
                Some(p) => p.clone(),
                None => match self.resolve_ca_mapping(&drv_abs, output_name)? {
                    Some(ca_mapping) => {
                        StorePath::from_absolute_path_with_prefix(ca_mapping.value.as_bytes(), &self.store_dir)
                            .map_err(|_| Error::Cache(format!("invalid CA mapping path: {}", ca_mapping.value)))?
                    }
                    None => return Ok(None),
                },
            };

            let stored = self.path_info_with_layer(&output_path).await?;

            match stored {
                Some(layered_path_info) => {
                    self.record_layer_selection(&output_path, &layered_path_info)?;
                    let path_info = layered_path_info.value;
                    // All outputs require declared-size castore completeness.
                    // Directory outputs recursively check child blobs and directories;
                    // file outputs verify the blob can reconstruct the declared size;
                    // symlinks are inline and always complete.
                    // r[impl cache_substitution.castore_completeness]
                    let has_content = self.castore_node_verified_complete(&path_info.node).await?;
                    if has_content {
                        self.persist_artifact_attestation_without_evidence_loss(&path_info, output_name, None).await?;
                        self.export_output_if_needed(&output_path, &path_info.node, is_root).await?;
                        if layered_path_info.layer.is_overlay() {
                            self.output_nodes.insert(output_path.clone(), path_info.node.clone());
                        }
                        self.built_outputs
                            .insert(output_path.to_absolute_path_with_prefix(&self.output_dir_str), path_info.clone());
                        if is_root && let Some(source) = root_source {
                            self.register_retained_root(&output_path, source).await?;
                        }
                        infos.insert(output_name.clone(), path_info);
                    } else {
                        tracing::warn!(
                            path = %output_path,
                            "PathInfo exists but castore content missing or incomplete, rebuilding"
                        );
                        return Ok(None);
                    }
                }
                None => {
                    if !is_fod
                        && let Some(remote_pi) = self
                            .try_substitute_remote(
                                *output_path.digest(),
                                &output_path,
                                output_name,
                                is_root,
                                root_source,
                            )
                            .await?
                    {
                        infos.insert(output_name.clone(), remote_pi);
                        continue;
                    }
                    return Ok(None);
                }
            }
        }

        Ok(Some(infos))
    }

    // -- Persistence + realization --

    /// Check a verified source candidate without mutating this store.
    pub async fn preflight_verified_source(&self, request: VerifiedSourceIngestRequest<'_>) -> Result<PathInfo, Error> {
        let preview_blob_service = Arc::new(MemoryBlobService::default()) as Arc<dyn BlobService>;
        let preview_directory_service = Arc::new(
            RedbDirectoryService::new_temporary(
                "verified-source-preflight".to_string(),
                RedbDirectoryServiceConfig::default(),
            )
            .map_err(|error| Error::Store(format!("verified source preflight directory service: {error}")))?,
        ) as Arc<dyn DirectoryService>;
        let candidate =
            verified_source_candidate(&request, &self.store_dir, preview_blob_service, preview_directory_service)
                .await?;
        if let Some(existing) = self
            .pathinfo_service
            .get(*candidate.store_path.digest())
            .await
            .map_err(|error| Error::PathInfoService(format!("verified source preflight: {error}")))?
        {
            if path_info_content_and_signature_matches(&existing, &candidate) {
                return Ok(existing);
            }
            return Err(Error::Store(format!(
                "verified source refuses conflicting existing PathInfo: {}",
                request.logical_store_path
            )));
        }
        Ok(candidate)
    }

    /// Ingest verified source bytes at an exact logical store path.
    ///
    /// The caller binds the source bytes to a receipt before this shell runs. This
    /// method preserves the requested target path, signs PathInfo, accepts exact
    /// idempotent reuse, and refuses conflicting existing PathInfo.
    pub async fn ingest_verified_source(
        &mut self,
        request: VerifiedSourceIngestRequest<'_>,
    ) -> Result<PathInfo, Error> {
        let candidate = verified_source_candidate(
            &request,
            &self.store_dir,
            self.blob_service.clone(),
            self.directory_service.clone(),
        )
        .await?;
        if let Some(existing) = self
            .pathinfo_service
            .get(*candidate.store_path.digest())
            .await
            .map_err(|error| Error::PathInfoService(format!("verified source preflight: {error}")))?
        {
            if path_info_content_and_signature_matches(&existing, &candidate) {
                return Ok(existing);
            }
            return Err(Error::Store(format!(
                "verified source refuses conflicting existing PathInfo: {}",
                request.logical_store_path
            )));
        }
        let output_path = candidate.store_path.clone();
        let final_node = candidate.node.clone();
        self.persist_and_export_signed_output(PersistOutputRequest {
            output_name: request.source_name,
            output_path: &output_path,
            path_info: candidate,
            final_node,
            provenance: None,
            is_root: false,
            root_source: None,
        })
        .await
    }

    /// Adopt a locally materialized output only after its caller independently verifies it.
    ///
    /// The logical path must map to an existing entry in this handle's physical output
    /// directory. Existing PathInfo entries are never replaced through this seam;
    /// an exact signed match is returned only after fresh tree and NAR validation.
    pub async fn adopt_verified_local_output(
        &mut self,
        logical_store_path: &str,
        output_name: &str,
        signing_key: &SigningKey<ed25519_dalek::SigningKey>,
        provenance: Option<&ArtifactProvenance>,
    ) -> Result<PathInfo, Error> {
        assert!(!logical_store_path.is_empty(), "logical_store_path must not be empty");
        assert!(!output_name.is_empty(), "output_name must not be empty");
        let store_path = StorePath::from_absolute_path_with_prefix(logical_store_path.as_bytes(), &self.store_dir)
            .map_err(|error| Error::Store(format!("adoption logical store path {logical_store_path}: {error}")))?;
        let existing = self
            .pathinfo_service
            .get(*store_path.digest())
            .await
            .map_err(|error| Error::PathInfoService(format!("adoption preflight: {error}")))?;
        let physical_path = Path::new(&self.output_dir_str).join(store_path.to_string());
        let metadata = std::fs::symlink_metadata(&physical_path)
            .map_err(|error| Error::Store(format!("adoption source {}: {error}", physical_path.display())))?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Store(format!(
                "adoption source root must not be a symlink: {}",
                physical_path.display()
            )));
        }
        let node = ingest_path::<_, _, _, &[u8]>(
            self.blob_service.clone(),
            self.directory_service.clone(),
            &physical_path,
            None,
        )
        .await
        .map_err(|error| Error::Store(format!("adoption ingest {}: {error}", physical_path.display())))?;
        let renderer = SimpleRenderer::new(self.blob_service.clone(), self.directory_service.clone());
        let (nar_size, nar_sha256) = renderer
            .calculate_nar(&node)
            .await
            .map_err(|error| Error::Store(format!("adoption NAR calculation: {error}")))?;
        if let Some(existing) = existing {
            validate_existing_adoption(&existing, &store_path, &node, nar_size, &nar_sha256)?;
            return Ok(existing);
        }
        let path_info = signed_path_info_for_node(
            store_path.clone(),
            node.clone(),
            nar_size,
            nar_sha256,
            signing_key,
            &self.store_dir,
            None,
        );
        self.persist_and_export_signed_output(PersistOutputRequest {
            output_name,
            output_path: &store_path,
            path_info,
            final_node: node,
            provenance: provenance.cloned(),
            is_root: true,
            root_source: Some(GcRootSource::Build),
        })
        .await
    }

    /// Persist a signed PathInfo and export it to disk when needed.
    ///
    /// This build-output boundary refuses to persist unsigned PathInfos. That
    /// keeps the "always sign build outputs before persist" invariant, even if
    /// a caller constructs the PathInfo itself. The invariant is scoped to
    /// build outputs: store imports admitted through an explicit
    /// `--trust-unsigned` policy may persist unsigned PathInfo directly, and
    /// GC must preserve those records without signing them.
    pub async fn persist_and_export_signed_output(&mut self, req: PersistOutputRequest<'_>) -> Result<PathInfo, Error> {
        if req.output_name.is_empty() {
            return Err(Error::Store("output name must not be empty".to_string()));
        }

        if req.path_info.store_path != *req.output_path {
            return Err(Error::Store(format!(
                "PathInfo store path mismatch: expected {}, got {}",
                req.output_path, req.path_info.store_path,
            )));
        }

        if req.path_info.signatures.is_empty() {
            return Err(Error::Store(format!("refusing to persist unsigned PathInfo for {}", req.output_path)));
        }

        self.revalidate_overlay_bases()?;
        self.pathinfo_service
            .put(req.path_info.clone())
            .await
            .map_err(|e| Error::Store(format!("persisting PathInfo: {e}")))?;
        self.persist_artifact_attestation_without_evidence_loss(
            &req.path_info,
            req.output_name,
            req.provenance.as_ref(),
        )
        .await?;

        self.export_output_if_needed(req.output_path, &req.final_node, req.is_root).await?;
        self.revalidate_overlay_bases()?;
        let abs_path = req.output_path.to_absolute_path_with_prefix(&self.output_dir_str);
        self.built_outputs.insert(abs_path, req.path_info.clone());
        self.output_nodes.insert(req.output_path.clone(), req.final_node.clone());
        if req.is_root
            && let Some(source) = req.root_source
        {
            self.register_retained_root(req.output_path, source).await?;
        }

        // Record a publication effect plan instead of executing publishers
        // inline. The application shell drains the plan and executes it, and
        // observations carry the success or failure evidence.
        // r[impl remote_builds.production_verified_publication]
        for (publisher_index, publisher) in self.publishers.iter().enumerate() {
            assert!(
                self.pending_publication_steps.len() < MAX_PENDING_PUBLICATION_STEPS,
                "pending publication steps exceed bounded plan capacity"
            );
            self.pending_publication_steps.push(crate::PublicationEffectStep::new(
                u32::try_from(publisher_index).expect("publisher index fits u32"),
                req.output_path.to_string(),
                std::sync::Arc::new(req.path_info.clone()),
                publisher.clone(),
            ));
        }

        Ok(req.path_info)
    }

    async fn persist_artifact_attestation_without_evidence_loss(
        &self,
        path_info: &PathInfo,
        output_name: &str,
        provenance: Option<&ArtifactProvenance>,
    ) -> Result<(), Error> {
        assert!(!output_name.is_empty(), "output_name must not be empty");

        let preserve_existing = match provenance {
            Some(_) => false,
            None => match load_artifact_attestation(&self.state_dir, &path_info.store_path, &self.store_dir).await? {
                Some(stored) => {
                    artifact_attestation_matches_pathinfo(&self.store_dir, path_info, output_name, &stored.attestation)
                }
                None => false,
            },
        };
        if preserve_existing {
            return Ok(());
        }
        persist_artifact_attestation(&self.state_dir, &self.store_dir, path_info, output_name, provenance).await?;
        Ok(())
    }

    async fn export_output_if_needed(
        &self,
        output_path: &StorePath<String>,
        final_node: &Node,
        is_root: bool,
    ) -> Result<(), Error> {
        if !is_root {
            return Ok(());
        }

        let abs_path = output_path.to_absolute_path_with_prefix(&self.output_dir_str);
        let abs_path_buf = PathBuf::from(&abs_path);
        if std::fs::symlink_metadata(&abs_path_buf).is_ok() {
            if self.exported_path_matches_node(&abs_path_buf, final_node).await? {
                return Ok(());
            }
            tracing::warn!(
                path = %abs_path,
                "existing exported output differs from castore; refreshing materialization"
            );
            remove_existing_export_path(&abs_path_buf)
                .map_err(|e| Error::Export(format!("removing stale exported output {abs_path}: {e}")))?;
        }

        match export_castore_to_disk(final_node, &abs_path, &self.blob_service, &self.directory_service).await {
            Ok(()) => Ok(()),
            Err(e) if e.contains("Read-only file system") || e.contains("Permission denied") => {
                tracing::warn!(
                    path = %abs_path,
                    "could not export output to disk (read-only store), \
                     output is available in castore"
                );
                Ok(())
            }
            Err(e) => Err(Error::Export(format!("exporting output {abs_path} to disk: {e}"))),
        }
    }

    async fn exported_path_matches_node(&self, path: &Path, expected_node: &Node) -> Result<bool, Error> {
        let actual_node =
            ingest_path::<_, _, _, &[u8]>(self.blob_service.clone(), self.directory_service.clone(), path, None)
                .await
                .map_err(|e| Error::Export(format!("inspecting existing export {}: {e}", path.display())))?;
        Ok(actual_node == *expected_node)
    }

    pub async fn get_artifact_attestation(
        &self,
        store_path: &StorePath<String>,
    ) -> Result<Option<StoredArtifactAttestation>, Error> {
        Ok(self.get_artifact_attestation_with_layer(store_path).await?.map(|read| read.value))
    }

    pub async fn get_artifact_attestation_with_layer(
        &self,
        store_path: &StorePath<String>,
    ) -> Result<Option<crate::layer::Layered<StoredArtifactAttestation>>, Error> {
        let Some(path_info) = self.path_info_with_layer(store_path).await? else {
            return Ok(None);
        };
        let state_dir = match path_info.layer {
            crate::layer::StoreLayer::Overlay => &self.state_dir,
            crate::layer::StoreLayer::Base { index } => {
                let base_index = index
                    .checked_sub(1)
                    .ok_or_else(|| Error::Store("base layer index must be greater than zero".to_string()))?;
                self.overlay_state
                    .as_ref()
                    .and_then(|state| state.base_state_dirs.get(base_index))
                    .ok_or_else(|| Error::Store(format!("base layer index {index} is not declared")))?
            }
        };
        let attestation = load_artifact_attestation(state_dir, store_path, &self.store_dir).await?;
        self.revalidate_overlay_bases()?;
        Ok(attestation.map(|mut value| {
            value.selected_layer = path_info.layer;
            crate::layer::Layered {
                value,
                layer: path_info.layer,
                shadows: path_info.shadows.clone(),
            }
        }))
    }

    pub async fn runtime_closure_attestation(
        &self,
        roots: &[StorePath<String>],
    ) -> Result<StoredClosureAttestation, Error> {
        self.revalidate_overlay_bases()?;
        let remote: Option<&dyn PathInfoService> = self.remote_pathinfo.as_ref().map(|svc| svc.as_ref());
        let mut attestation = load_or_create_runtime_closure_attestation(
            &self.state_dir,
            &self.store_dir,
            self.pathinfo_service.as_ref(),
            remote,
            roots,
        )
        .await?;
        attestation.selected_layers = self.closure_layer_provenance(roots).await?;
        self.revalidate_overlay_bases()?;
        Ok(attestation)
    }

    async fn closure_layer_provenance(
        &self,
        roots: &[StorePath<String>],
    ) -> Result<BTreeMap<String, crate::layer::StoreLayer>, Error> {
        let mut pending = roots.to_vec();
        let mut visited = BTreeSet::new();
        let mut selected_layers = BTreeMap::new();
        while let Some(path) = pending.pop() {
            if !visited.insert(path.clone()) {
                continue;
            }
            if visited.len() > MAX_LAYERED_CLOSURE_PATHS {
                return Err(Error::Store(format!("layered closure exceeds {MAX_LAYERED_CLOSURE_PATHS} paths")));
            }
            let read = self
                .pathinfo_service
                .get_with_layer(*path.digest())
                .await
                .map_err(|error| Error::Store(format!("reading closure layer for {path}: {error}")))?
                .ok_or_else(|| Error::MissingClosureFacts {
                    path: path.clone(),
                    store_dir: self.store_dir.clone(),
                    detail: "PathInfo missing while recording closure layer provenance".to_string(),
                })?;
            if read.value.store_path != path {
                return Err(Error::Store(format!(
                    "closure layer digest collision: requested {path}, observed {}",
                    read.value.store_path
                )));
            }
            if self.overlay_state.is_some() && read.layer_index == 0 {
                let trusted_keys = crate::overlay::load_layer_trust_keys(&self.state_dir)?;
                crate::overlay::verify_pathinfo_trust(&read.value, &trusted_keys, &self.store_dir)
                    .map_err(|error| Error::Store(format!("overlay-layer-trust-failure for {path}: {error}")))?;
            }
            let layer = crate::layer::StoreLayer::from_service_index(read.layer_index)
                .map_err(|error| Error::Store(format!("mapping closure layer for {path}: {error}")))?;
            selected_layers.insert(path.to_absolute_path_with_prefix(&self.store_dir), layer);
            pending.extend(read.value.references);
        }
        Ok(selected_layers)
    }
}

fn compute_pathinfo_fingerprint(path_info: &PathInfo, store_dir: &str) -> String {
    let store_path_ref: StorePathRef = path_info.store_path.as_ref();
    let references = path_info.references.iter().map(|reference| reference.as_ref()).collect::<Vec<_>>();
    fingerprint_with_store_dir(&store_path_ref, &path_info.nar_sha256, path_info.nar_size, references.iter(), store_dir)
}

fn validate_existing_adoption(
    existing: &PathInfo,
    store_path: &StorePath<String>,
    observed_node: &Node,
    observed_nar_size: u64,
    observed_nar_sha256: &[u8; NAR_SHA256_BYTES],
) -> Result<(), Error> {
    if existing.store_path != *store_path {
        return Err(Error::Store(format!(
            "adoption PathInfo digest collision: expected {store_path}, found {}",
            existing.store_path
        )));
    }
    if existing.signatures.is_empty() {
        return Err(Error::Store(format!("adoption existing PathInfo is unsigned: {store_path}")));
    }
    if existing.node != *observed_node {
        return Err(Error::Store(format!("adoption existing PathInfo node differs from physical tree: {store_path}")));
    }
    if existing.nar_size != observed_nar_size || existing.nar_sha256 != *observed_nar_sha256 {
        return Err(Error::Store(format!(
            "adoption existing PathInfo NAR facts differ from physical tree: {store_path}"
        )));
    }
    assert_eq!(existing.store_path, *store_path);
    assert!(!existing.signatures.is_empty());
    Ok(())
}

pub(crate) fn signed_path_info_for_node(
    store_path: StorePath<String>,
    node: Node,
    nar_size: u64,
    nar_sha256: [u8; NAR_SHA256_BYTES],
    signing_key: &SigningKey<ed25519_dalek::SigningKey>,
    store_dir: &str,
    ca: Option<CAHash>,
) -> PathInfo {
    let mut path_info = PathInfo {
        store_path,
        node,
        references: Vec::new(),
        nar_size,
        nar_sha256,
        signatures: Vec::new(),
        deriver: None,
        ca,
    };
    let path_info_fingerprint = compute_pathinfo_fingerprint(&path_info, store_dir);
    path_info.signatures.push(signing_key.sign(path_info_fingerprint.as_bytes()).to_owned());
    assert_eq!(path_info.signatures.len(), 1);
    debug_assert!(!path_info_fingerprint.is_empty());
    path_info
}
