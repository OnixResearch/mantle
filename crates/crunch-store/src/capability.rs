// HARDENING-BACKLOG 2026-09-09: pre-existing tigerstyle findings in this file are
// recorded in the store-capability-migration change evidence and scheduled for the
// standalone hardening pass. Scoped to the lint categories present at recording time.
#![allow(tigerstyle::assertion_density, tigerstyle::unbounded_collection_growth)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::build_ca_path_with_store_dir;
use snix_castore::Node;
use snix_castore::blobservice::BlobService;
use snix_castore::directoryservice::DirectoryService;
use snix_store::nar::NarCalculationService;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;

use crate::ActionResultDiscoveryReport;
use crate::ActionResultOutputProbe;
use crate::ActionResultPublicationReport;
use crate::ActionResultStoreSet;
use crate::ArtifactProvenance;
use crate::Error;
use crate::GcReport;
use crate::GcRootRecord;
use crate::GcRootSource;
use crate::ObservedSourceSlice;
use crate::OutputSubstitutionReport;
use crate::PersistOutputRequest;
use crate::RootRegistration;
use crate::StoreAuditEvent;
use crate::StoreBackend;
use crate::StoreBackendCapabilityProfile;
use crate::StoreFallbackMode;
use crate::StoreHandle;
use crate::VerifiedSourceBatchEntry;
use crate::VerifiedSourceBatchResult;
use crate::VerifiedSourceIngestRequest;
use crate::export::export_castore_to_disk;
use crate::handle::NAR_SHA256_BYTES;
use crate::handle::path_info_content_and_signature_matches;
use crate::handle::signed_path_info_for_node;
use crate::roots;
const MAX_VERIFIED_SOURCE_SLICES: usize = 256;
const MAX_VERIFIED_SOURCE_SLICE_NAR_BYTES: u64 = 1_073_741_824;

/// Build-realization authority with private store services and session state.
///
/// Garbage collection is not part of build authority.
///
/// ```compile_fail
/// fn denied(store: &mut crunch_store::BuildStore) {
///     let _ = store.garbage_collect(false);
/// }
/// ```
///
/// Repair is not part of build authority.
///
/// ```compile_fail
/// fn denied(store: &mut crunch_store::BuildStore) {
///     let _ = store.repair("/nix/store/example");
/// }
/// ```
///
/// Source admission is not part of build authority.
///
/// ```compile_fail
/// fn denied(store: &mut crunch_store::BuildStore) {
///     let _ = store.source_admission();
/// }
/// ```
///
/// Arbitrary root mutation is not part of build authority.
///
/// ```compile_fail
/// fn denied(store: &mut crunch_store::BuildStore) {
///     let _ = store.register_retained_root("/nix/store/example");
/// }
/// ```
///
/// Raw writable services do not escape this capability.
///
/// ```compile_fail
/// fn denied(store: &crunch_store::BuildStore) {
///     let _ = store.blob_service();
/// }
/// ```
pub struct BuildStore {
    handle: StoreHandle,
}
/// Narrow authority for publishing a verified group of source slices together.
///
/// The builder's `BuildStore` cannot create or borrow this view. Composition
/// roots pass it explicitly beside build authority.
pub struct SliceAdmission {
    backend: StoreBackend,
    profile: StoreBackendCapabilityProfile,
    store_dir: String,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
    pathinfo_service: Arc<dyn PathInfoService>,
}

/// Fixed action-result discovery, verification, and publication authority.
///
/// The builder cannot replace action-result backends or publishers.
///
/// ```compile_fail
/// fn denied(port: &mut crunch_store::ActionResultPort) {
///     port.replace_backends(Vec::new());
///     port.replace_publishers(Vec::new());
/// }
/// ```
pub struct ActionResultPort {
    stores: ActionResultStoreSet,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
    pathinfo_service: Arc<dyn PathInfoService>,
    remote_pathinfo: Option<Arc<dyn PathInfoService>>,
    store_dir: String,
}

/// Read-only output lookup authority.
#[derive(Clone)]
pub struct OutputLookup {
    pathinfo_service: Arc<dyn PathInfoService>,
    base_pathinfo_inspection_services: Vec<Arc<dyn PathInfoService>>,
    remote_pathinfo: Option<Arc<dyn PathInfoService>>,
    state_dir: PathBuf,
    store_dir: String,
    overlay_state: Option<crate::overlay::StoreOverlayState>,
    ca_mappings: crate::CaMappings,
    base_ca_mappings: Vec<crate::CaMappings>,
}

/// Selected-root registration and retention-query authority.
#[derive(Clone)]
pub struct RootRegistry {
    state_dir: PathBuf,
    store_dir: String,
    pathinfo_service: Arc<dyn PathInfoService>,
}

/// Source admission authority borrowed from a shell-owned compatibility handle.
pub struct SourceAdmission<'a> {
    handle: &'a mut StoreHandle,
}

/// Administrative authority borrowed from a shell-owned compatibility handle.
pub struct StoreAdmin<'a> {
    handle: &'a mut StoreHandle,
}

/// Build-service castore operations without raw service access.
///
/// ```compile_fail
/// fn denied(store: &crunch_store::BuildServiceStore) {
///     let _ = store.blob_service();
///     let _ = store.directory_service();
/// }
/// ```
#[derive(Clone)]
pub struct BuildServiceStore {
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
}

/// Transfer-object authority for remote transfer spooling and admitted
/// remote-input/output ingestion.
///
/// Exposes NAR rendering, bounded castore blob reads, canonical directory
/// bytes, host-path/NAR ingestion, and output export without leaking raw
/// blob, directory, or PathInfo services.
///
/// ```compile_fail
/// fn denied(store: &crunch_store::TransferObjectStore<'_>) {
///     let _ = store.blob_service();
///     let _ = store.directory_service();
///     let _ = store.pathinfo_service();
/// }
/// ```
///
/// Signing is not part of transfer-object authority.
///
/// ```compile_fail
/// fn denied(store: &crunch_store::TransferObjectStore<'_>) {
///     let _ = store.sign_outputs();
/// }
/// ```
#[derive(Clone)]
pub struct TransferObjectStore<'a> {
    handle: &'a StoreHandle,
}

/// Mantle-owned reader over a stored castore blob.
///
/// The vendored reader trait stays private to the store shell.
pub struct TransferBlobReader {
    inner: Box<dyn snix_castore::blobservice::BlobReader>,
}

impl tokio::io::AsyncRead for TransferBlobReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

/// Capability values retained by pipeline orchestration and the builder.
pub struct PipelineStoreParts {
    pub build_store: BuildStore,
    pub action_results: ActionResultPort,
    pub slice_admission: SliceAdmission,
    pub build_service_store: BuildServiceStore,
    pub output_lookup: OutputLookup,
    pub root_registry: RootRegistry,
}

/// Capability values owned by a builder outside pipeline orchestration.
pub struct BuilderStoreParts {
    pub build_store: BuildStore,
    pub action_results: ActionResultPort,
    pub slice_admission: SliceAdmission,
}

impl TransferObjectStore<'_> {
    /// Render a castore node as a NAR stream.
    pub async fn render_nar<W: tokio::io::AsyncWrite + Unpin + Send>(
        &self,
        node: &Node,
        dest: &mut W,
    ) -> Result<(), Error> {
        self.handle.render_nar(node, dest).await
    }

    /// Open a stored castore blob for reading.
    ///
    /// Returns `Ok(None)` when the blob is absent.
    pub async fn open_blob(&self, digest: &snix_castore::B3Digest) -> Result<Option<TransferBlobReader>, Error> {
        let reader = self
            .handle
            .blob_service
            .open_read(digest)
            .await
            .map_err(|err| Error::Export(format!("opening castore blob: {err}")))?;
        Ok(reader.map(|inner| TransferBlobReader { inner }))
    }

    /// Read the canonical postcard-encoded directory payload for a digest.
    ///
    /// The store shell verifies that the encoded bytes hash back to the
    /// requested digest before returning them.
    pub async fn read_directory_canonical_bytes(&self, digest: &snix_castore::B3Digest) -> Result<Vec<u8>, Error> {
        let digest_hex = data_encoding::HEXLOWER.encode(digest.as_ref());
        let directory = self
            .handle
            .directory_service
            .get(digest)
            .await
            .map_err(|err| Error::Export(format!("reading castore directory {digest_hex}: {err}")))?
            .ok_or_else(|| Error::Export(format!("castore directory missing: {digest_hex}")))?;
        let bytes = postcard::to_stdvec(&snix_castore::proto::Directory::from(directory))
            .map_err(|err| Error::Export(format!("serializing castore directory: {err}")))?;
        assert_eq!(
            blake3::hash(&bytes).to_hex().as_str(),
            digest_hex,
            "castore directory bytes must hash to the requested digest"
        );
        Ok(bytes)
    }

    /// Ingest a host filesystem path into the castore and return its node.
    pub async fn ingest_host_path(&self, path: &Path) -> Result<Node, Error> {
        snix_castore::import::fs::ingest_path::<_, _, _, &[u8]>(
            self.handle.blob_service.clone(),
            self.handle.directory_service.clone(),
            path,
            None,
        )
        .await
        .map_err(|err| Error::Export(format!("ingesting host path {}: {err}", path.display())))
    }

    /// Ingest a NAR stream into the castore.
    ///
    /// Returns the root node, the Nix-interoperability SHA-256, and the NAR
    /// size in bytes.
    pub async fn ingest_nar<R: tokio::io::AsyncRead + Unpin + Send>(
        &self,
        reader: &mut R,
        expected_ca_hash: &Option<nix_compat::nixhash::CAHash>,
    ) -> Result<(Node, [u8; NAR_SHA256_BYTES], u64), Error> {
        snix_store::nar::ingest_nar_and_hash(
            self.handle.blob_service.clone(),
            self.handle.directory_service.clone(),
            reader,
            expected_ca_hash,
        )
        .await
        .map_err(|err| Error::Export(format!("ingesting NAR: {err}")))
    }

    /// Export a castore node to its physical output location.
    ///
    /// `logical_path` is the absolute logical store path under the configured
    /// store prefix; the shell strips the prefix and resolves the remainder
    /// against the physical output directory.
    pub async fn export_node_to_output(&self, node: &Node, logical_path: &str) -> Result<(), Error> {
        let relative = logical_path.strip_prefix(self.handle.store_dir()).unwrap_or_else(|| {
            assert!(logical_path.starts_with('/'), "export logical path must be absolute under the store prefix");
            logical_path
        });
        let host_path = std::path::Path::new(&self.handle.output_dir_str).join(relative.trim_start_matches('/'));
        assert!(!host_path.is_symlink(), "export target must not be an existing symlink: {host_path:?}");
        let is_target_kind_regular = !host_path.exists() || host_path.is_file() || host_path.is_dir();
        assert!(is_target_kind_regular, "existing export target must be a regular file or directory");
        if host_path.exists() {
            return Ok(());
        }
        let dest = host_path.to_string_lossy().into_owned();
        export_castore_to_disk(node, &dest, &self.handle.blob_service, &self.handle.directory_service)
            .await
            .map_err(|err| Error::Export(format!("exporting output {logical_path}: {err}")))
    }
}

/// Owned transfer-object authority for an executor that must outlive a single
/// borrowed store handle. It exposes the same bounded surface as
/// `TransferObjectStore` and holds no raw pathinfo or signing authority.
#[derive(Clone)]
pub struct OwnedTransferObjectStore {
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
    store_dir: String,
    output_dir: String,
}

impl OwnedTransferObjectStore {
    /// Configured logical store prefix.
    pub fn store_dir(&self) -> &str {
        &self.store_dir
    }

    /// Configured physical output directory.
    pub fn output_dir_str(&self) -> &str {
        &self.output_dir
    }

    /// Render a castore node as a NAR stream.
    pub async fn render_nar<W: tokio::io::AsyncWrite + Unpin + Send>(
        &self,
        node: &Node,
        dest: &mut W,
    ) -> Result<(), Error> {
        snix_store::nar::write_nar(dest, node, self.blob_service.clone(), self.directory_service.clone())
            .await
            .map_err(|err| Error::Export(format!("rendering NAR: {err}")))
    }

    /// Open a stored castore blob for reading.
    pub async fn open_blob(&self, digest: &snix_castore::B3Digest) -> Result<Option<TransferBlobReader>, Error> {
        let reader = self
            .blob_service
            .open_read(digest)
            .await
            .map_err(|err| Error::Export(format!("opening castore blob: {err}")))?;
        Ok(reader.map(|inner| TransferBlobReader { inner }))
    }

    /// Read the canonical postcard-encoded directory payload for a digest.
    pub async fn read_directory_canonical_bytes(&self, digest: &snix_castore::B3Digest) -> Result<Vec<u8>, Error> {
        let digest_hex = data_encoding::HEXLOWER.encode(digest.as_ref());
        let directory = self
            .directory_service
            .get(digest)
            .await
            .map_err(|err| Error::Export(format!("reading castore directory {digest_hex}: {err}")))?
            .ok_or_else(|| Error::Export(format!("castore directory missing: {digest_hex}")))?;
        let bytes = postcard::to_stdvec(&snix_castore::proto::Directory::from(directory))
            .map_err(|err| Error::Export(format!("serializing castore directory: {err}")))?;
        assert_eq!(blake3::hash(&bytes).to_hex().as_str(), digest_hex, "directory bytes must hash to the digest");
        Ok(bytes)
    }

    /// Ingest a host filesystem path into the castore and return its node.
    pub async fn ingest_host_path(&self, path: &Path) -> Result<Node, Error> {
        snix_castore::import::fs::ingest_path::<_, _, _, &[u8]>(
            self.blob_service.clone(),
            self.directory_service.clone(),
            path,
            None,
        )
        .await
        .map_err(|err| Error::Export(format!("ingesting host path {}: {err}", path.display())))
    }

    /// Ingest a NAR stream into the castore.
    pub async fn ingest_nar<R: tokio::io::AsyncRead + Unpin + Send>(
        &self,
        reader: &mut R,
        expected_ca_hash: &Option<CAHash>,
    ) -> Result<(Node, [u8; NAR_SHA256_BYTES], u64), Error> {
        snix_store::nar::ingest_nar_and_hash(
            self.blob_service.clone(),
            self.directory_service.clone(),
            reader,
            expected_ca_hash,
        )
        .await
        .map_err(|err| Error::Export(format!("ingesting NAR: {err}")))
    }

    /// Export a castore node to its physical output location.
    pub async fn export_node_to_output(&self, node: &Node, logical_path: &str) -> Result<(), Error> {
        let relative = logical_path.strip_prefix(&self.store_dir).unwrap_or_else(|| {
            assert!(logical_path.starts_with('/'), "export logical path must be absolute under the store prefix");
            logical_path
        });
        let host_path = Path::new(&self.output_dir).join(relative.trim_start_matches('/'));
        assert!(!host_path.is_symlink(), "export target must not be an existing symlink: {host_path:?}");
        if host_path.exists() {
            return Ok(());
        }
        let dest = host_path.to_string_lossy().into_owned();
        export_castore_to_disk(node, &dest, &self.blob_service, &self.directory_service)
            .await
            .map_err(|err| Error::Export(format!("exporting output {logical_path}: {err}")))
    }
}

impl StoreHandle {
    /// Borrow the transfer-object read authority.
    pub fn transfer_objects(&self) -> TransferObjectStore<'_> {
        TransferObjectStore { handle: self }
    }

    /// Clone an owned transfer-object authority for a long-lived executor.
    pub fn owned_transfer_objects(&self) -> OwnedTransferObjectStore {
        OwnedTransferObjectStore {
            blob_service: self.blob_service(),
            directory_service: self.directory_service(),
            store_dir: self.store_dir().to_owned(),
            output_dir: self.output_dir_str().to_owned(),
        }
    }
}

impl StoreHandle {
    fn slice_admission_view(&self) -> SliceAdmission {
        SliceAdmission {
            backend: self.backend(),
            profile: self.backend().profile(),
            store_dir: self.store_dir().to_owned(),
            blob_service: self.blob_service(),
            directory_service: self.directory_service(),
            pathinfo_service: self.pathinfo_service(),
        }
    }

    #[must_use]
    pub fn into_pipeline_store_parts(mut self) -> PipelineStoreParts {
        let output_lookup = self.output_lookup();
        let root_registry = RootRegistry {
            state_dir: self.state_dir().to_path_buf(),
            store_dir: self.store_dir().to_string(),
            pathinfo_service: self.pathinfo_service(),
        };
        let build_service_store = BuildServiceStore {
            blob_service: self.blob_service(),
            directory_service: self.directory_service(),
        };
        let action_results = ActionResultPort {
            stores: self.take_action_result_stores(),
            blob_service: self.blob_service(),
            directory_service: self.directory_service(),
            pathinfo_service: self.pathinfo_service(),
            remote_pathinfo: self.remote_pathinfo(),
            store_dir: self.store_dir().to_string(),
        };
        let slice_admission = self.slice_admission_view();
        PipelineStoreParts {
            build_store: BuildStore { handle: self },
            action_results,
            build_service_store,
            output_lookup,
            slice_admission,
            root_registry,
        }
    }

    #[must_use]
    pub fn into_builder_store_parts(mut self) -> BuilderStoreParts {
        let action_results = ActionResultPort {
            stores: self.take_action_result_stores(),
            blob_service: self.blob_service(),
            directory_service: self.directory_service(),
            pathinfo_service: self.pathinfo_service(),
            remote_pathinfo: self.remote_pathinfo(),
            store_dir: self.store_dir().to_string(),
        };
        let slice_admission = self.slice_admission_view();
        BuilderStoreParts {
            build_store: BuildStore { handle: self },
            action_results,
            slice_admission,
        }
    }

    pub fn source_admission(&mut self) -> SourceAdmission<'_> {
        SourceAdmission { handle: self }
    }

    pub fn store_admin(&mut self) -> StoreAdmin<'_> {
        StoreAdmin { handle: self }
    }

    /// A read-only output lookup over this store.
    ///
    /// The view shares the store's PathInfo service, overlay state, and CA
    /// mapping snapshots, so a caller that still holds the compatibility handle
    /// reads a record through the narrow view instead of the raw service.
    #[must_use]
    pub fn output_lookup(&self) -> OutputLookup {
        let (ca_mappings, base_ca_mappings) = self.ca_mapping_snapshots();
        OutputLookup {
            pathinfo_service: self.pathinfo_service(),
            base_pathinfo_inspection_services: self.base_pathinfo_inspection_services(),
            remote_pathinfo: self.remote_pathinfo(),
            state_dir: self.state_dir().to_path_buf(),
            store_dir: self.store_dir().to_string(),
            overlay_state: self.overlay_state(),
            ca_mappings,
            base_ca_mappings,
        }
    }

    /// A read-only build service view over this store's castore services.
    #[must_use]
    pub fn build_service_store(&self) -> BuildServiceStore {
        BuildServiceStore {
            blob_service: self.blob_service(),
            directory_service: self.directory_service(),
        }
    }
}

impl BuildStore {
    /// Drain the publication effect plan recorded by output admission.
    pub fn take_publication_effect_plan(&mut self) -> crate::PublicationEffectPlan {
        self.handle.take_publication_effect_plan()
    }

    /// Execute a publication effect plan; observations carry the evidence.
    pub async fn execute_publication_plan(
        &self,
        plan: crate::PublicationEffectPlan,
    ) -> Vec<crate::PublicationObservation> {
        self.handle.execute_publication_plan(plan).await
    }

    #[must_use]
    pub fn store_dir(&self) -> &str {
        self.handle.store_dir()
    }

    #[must_use]
    pub fn output_dir_str(&self) -> &str {
        self.handle.output_dir_str()
    }

    #[must_use]
    pub fn state_dir(&self) -> &Path {
        self.handle.state_dir()
    }

    #[must_use]
    pub fn startup_audit_events(&self) -> &[StoreAuditEvent] {
        self.handle.startup_audit_events()
    }

    pub fn set_root_registration(&mut self, registration: Option<RootRegistration>) {
        self.handle.set_root_registration(registration);
    }

    /// Set the effective caller/destination trust used at remote admission.
    pub fn set_remote_admission_trust(&mut self, keys: Vec<nix_compat::narinfo::VerifyingKey>, trust_unsigned: bool) {
        self.handle.set_remote_admission_trust(keys, trust_unsigned);
    }

    pub async fn read_file_node(&self, node: &Node, max_bytes: u64) -> Result<Vec<u8>, Error> {
        crate::build_io::read_file_node(self.handle.blob_service().as_ref(), node, max_bytes).await
    }
    /// Inspect output CAS bytes without rewriting or publishing them.
    pub async fn scan_output_references(
        &self,
        node: &Node,
        candidates: &[String],
    ) -> Result<Vec<crate::ContextualReferenceHit>, Error> {
        crate::reference_scan::scan_output_references(&self.handle, node, candidates).await
    }

    pub async fn rewrite_node(&self, node: &Node, old_bytes: &[u8], new_bytes: &[u8]) -> Result<(Node, bool), Error> {
        crate::build_io::rewrite_node(
            node,
            old_bytes,
            new_bytes,
            self.handle.blob_service().as_ref(),
            self.handle.directory_service().as_ref(),
        )
        .await
    }

    pub async fn apply_rewrites(&self, node: &Node, rewrites: &[(String, String)]) -> Result<Node, Error> {
        let mut current = node.clone();
        for (old_value, new_value) in rewrites {
            let (rewritten, _) = self.rewrite_node(&current, old_value.as_bytes(), new_value.as_bytes()).await?;
            current = rewritten;
        }
        Ok(current)
    }

    /// Observe a source subtree in existing castore output; this cannot publish it.
    pub async fn observe_source_slice(&self, root: &Node, subpath: &str) -> Result<ObservedSourceSlice, Error> {
        self.handle.observe_source_slice(root, subpath).await
    }

    pub async fn calculate_nar(&self, node: &Node) -> Result<(u64, [u8; 32]), Error> {
        let renderer =
            snix_store::nar::SimpleRenderer::new(self.handle.blob_service(), self.handle.directory_service());
        renderer
            .calculate_nar(node)
            .await
            .map_err(|error| Error::Store(format!("NAR calculation: {error}")))
    }

    /// Ingest an already-authorized, bounded NAR into content storage only.
    /// This grants no PathInfo publication or trust; the caller must verify
    /// the returned identity before separately admitting signed metadata.
    pub async fn ingest_nar<R: tokio::io::AsyncRead + Unpin + Send>(
        &self,
        reader: &mut R,
        expected_ca_hash: &Option<nix_compat::nixhash::CAHash>,
    ) -> Result<(Node, [u8; NAR_SHA256_BYTES], u64), Error> {
        self.handle.transfer_objects().ingest_nar(reader, expected_ca_hash).await
    }

    pub async fn resolve_closure(
        &self,
        root: &StorePath<String>,
        fallback_mode: StoreFallbackMode,
    ) -> Result<crate::ClosureResolution, Error> {
        let remote_pathinfo = self.handle.remote_pathinfo();
        crate::resolve_closure(
            root,
            self.handle.pathinfo_service().as_ref(),
            remote_pathinfo.as_deref(),
            fallback_mode,
            self.handle.store_dir(),
        )
        .await
    }

    pub async fn ingest_build_input(
        &mut self,
        logical_path: StorePath<String>,
        host_path: &Path,
    ) -> Result<Node, Error> {
        let node = snix_castore::import::fs::ingest_path::<_, _, _, &[u8]>(
            self.handle.blob_service(),
            self.handle.directory_service(),
            host_path,
            None,
        )
        .await
        .map_err(|error| Error::Store(format!("ingesting build input {}: {error}", host_path.display())))?;
        self.insert_output_node(logical_path, node.clone());
        Ok(node)
    }

    pub async fn hash_blob(
        &self,
        digest: &snix_castore::B3Digest,
        algorithm: nix_compat::nixhash::HashAlgo,
    ) -> Result<nix_compat::nixhash::NixHash, Error> {
        crate::build_io::hash_blob(self.handle.blob_service().as_ref(), digest, algorithm).await
    }

    pub async fn nar_hash(
        &self,
        node: &Node,
        algorithm: nix_compat::nixhash::HashAlgo,
    ) -> Result<nix_compat::nixhash::NixHash, Error> {
        crate::build_io::nar_hash(node, algorithm, self.handle.blob_service(), self.handle.directory_service()).await
    }

    pub async fn cached_node_for_path(&mut self, path: &StorePath<String>) -> Result<Option<Node>, Error> {
        self.handle.cached_node_for_path(path).await
    }

    pub async fn check_cache(
        &mut self,
        derivation_path: &StorePath<String>,
        derivation: &nix_compat::derivation::Derivation,
        is_root: bool,
        root_source: Option<GcRootSource>,
    ) -> Result<Option<std::collections::HashMap<String, PathInfo>>, Error> {
        self.handle.check_cache(derivation_path, derivation, is_root, root_source).await
    }

    pub fn take_output_substitution_report(&mut self, path: &StorePath<String>) -> Option<OutputSubstitutionReport> {
        self.handle.take_output_substitution_report(path)
    }

    pub fn overlay_report(&self) -> Result<Option<crate::StoreOverlayReport>, Error> {
        self.handle.overlay_report()
    }

    #[must_use]
    pub fn is_overlay_composed(&self) -> bool {
        self.handle.overlay_state().is_some()
    }

    pub fn take_read_layer_selections(&mut self) -> Vec<crate::layer::StoreLayerSelection> {
        self.handle.take_read_layer_selections()
    }

    pub fn record_verified_output_substitution_report(
        &mut self,
        path: &StorePath<String>,
        report: OutputSubstitutionReport,
    ) {
        self.handle.record_verified_output_substitution_report(path, report);
    }

    pub fn insert_ca_mapping(&mut self, drv_path: &str, output_name: &str, output_path: &str) {
        self.handle.insert_ca_mapping(drv_path, output_name, output_path);
    }

    pub async fn persist_and_export_signed_output(
        &mut self,
        request: PersistOutputRequest<'_>,
    ) -> Result<PathInfo, Error> {
        self.handle.persist_and_export_signed_output(request).await
    }

    /// Materialize one already persisted local store path in the physical store.
    ///
    /// The path must carry a signed PathInfo and complete castore content. This
    /// makes the path readable at its store path for the store's readers without
    /// registering a garbage-collection root for it.
    pub async fn materialize_persisted_output(&mut self, path: &StorePath<String>) -> Result<PathInfo, Error> {
        self.handle
            .export_cached_path_info(path)
            .await?
            .ok_or_else(|| Error::Store(format!("persisted output is not present: {path}")))
    }

    /// Export one persisted output whose goal was requested as a root after it completed.
    ///
    /// A streamed root request can follow its dependency build. The signed
    /// PathInfo and castore content are unchanged; this adds the root's
    /// physical export and its configured retained root.
    pub async fn export_late_root_output(
        &mut self,
        path: &StorePath<String>,
        root_source: Option<GcRootSource>,
    ) -> Result<PathInfo, Error> {
        let path_info = self.materialize_persisted_output(path).await?;
        if let Some(source) = root_source {
            self.handle.register_retained_root(path, source).await?;
        }
        Ok(path_info)
    }

    pub async fn admit_action_result_outputs(
        &mut self,
        outputs: &BTreeMap<String, PathInfo>,
        is_root: bool,
        root_source: Option<GcRootSource>,
    ) -> Result<(), Error> {
        self.handle.admit_action_result_outputs(outputs, is_root, root_source).await
    }

    pub async fn get_artifact_attestation(
        &self,
        store_path: &StorePath<String>,
    ) -> Result<Option<crate::StoredArtifactAttestation>, Error> {
        self.handle.get_artifact_attestation(store_path).await
    }

    #[must_use]
    pub fn output_node(&self, path: &StorePath<String>) -> Option<&Node> {
        self.handle.output_nodes.get(path)
    }

    #[must_use]
    pub fn contains_output_node(&self, path: &StorePath<String>) -> bool {
        self.handle.output_nodes.contains_key(path)
    }

    pub fn insert_output_node(&mut self, path: StorePath<String>, node: Node) -> Option<Node> {
        self.handle.output_nodes.insert(path, node)
    }

    #[must_use]
    pub fn has_built_output(&self, physical_path: &str) -> bool {
        self.handle.built_outputs.contains_key(physical_path)
    }

    pub fn insert_built_output(&mut self, physical_path: String, path_info: PathInfo) -> Option<PathInfo> {
        self.handle.built_outputs.insert(physical_path, path_info)
    }
}

impl ActionResultPort {
    pub async fn discover(&self, action_ref: &str) -> ActionResultDiscoveryReport {
        self.stores.discover(action_ref).await
    }

    pub async fn probe_outputs(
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
            let (path_info, is_transferred) = match local {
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
            let is_complete = crate::recursive_castore_completeness(
                self.blob_service.as_ref(),
                self.directory_service.as_ref(),
                &path_info.node,
            )
            .await
            .map_err(|error| format!("action-result-object-completeness:{error}"))?;
            if !is_complete {
                return Err("action-result-output-object-incomplete".to_string());
            }
            (transferred_nar_bytes, reused_nar_bytes) =
                crate::handle::account_action_result_nar_bytes(crate::handle::NarByteAccounting {
                    transferred_nar_bytes,
                    reused_nar_bytes,
                    nar_size_bytes: path_info.nar_size,
                    is_transferred,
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

    pub async fn publish_local(
        &self,
        record: &crunch_action_result_core::SignedActionResultRecord,
    ) -> Result<Vec<ActionResultPublicationReport>, String> {
        self.stores.publish_local(record).await
    }

    pub async fn publish_remote(
        &self,
        record: &crunch_action_result_core::SignedActionResultRecord,
    ) -> Result<Vec<ActionResultPublicationReport>, String> {
        self.stores.publish_remote(record).await
    }
}

impl OutputLookup {
    /// The store directory prefix this lookup resolves paths against.
    #[must_use]
    pub fn store_dir(&self) -> &str {
        &self.store_dir
    }

    pub async fn find(&self, path: &StorePath<String>) -> Result<Option<PathInfo>, Error> {
        self.find_with_layer(path).await.map(|found| found.map(|layered| layered.value))
    }

    pub async fn find_with_layer(
        &self,
        path: &StorePath<String>,
    ) -> Result<Option<crate::layer::Layered<PathInfo>>, Error> {
        self.revalidate_overlay()?;
        let found = self
            .pathinfo_service
            .get_with_layer(*path.digest())
            .await
            .map_err(|error| Error::PathInfoService(format!("output lookup: {error}")))?;
        self.revalidate_overlay()?;
        let Some(found) = found else {
            return Ok(None);
        };
        if found.value.store_path != *path {
            return Err(Error::Store(format!("output lookup returned a conflicting path for {path}")));
        }
        if self.overlay_state.is_some() && found.layer_index == 0 {
            let trusted_keys = crate::overlay::load_layer_trust_keys(&self.state_dir)?;
            crate::overlay::verify_pathinfo_trust(&found.value, &trusted_keys, &self.store_dir)
                .map_err(|error| Error::Store(format!("overlay-layer-trust-failure for {path}: {error}")))?;
        }
        let shadows = self.shadow_observations(found.layer_index, &found.value).await;
        let mut layered = crate::layer::Layered::from_service_index(found.value, found.layer_index)
            .map_err(|error| Error::Store(format!("mapping output layer for {path}: {error}")))?;
        layered.shadows = shadows;
        Ok(Some(layered))
    }

    pub async fn find_remote(&self, path: &StorePath<String>) -> Result<Option<PathInfo>, Error> {
        let Some(remote) = self.remote_pathinfo.as_ref() else {
            return Ok(None);
        };
        let found = remote
            .get(*path.digest())
            .await
            .map_err(|error| Error::PathInfoService(format!("remote output lookup: {error}")))?;
        if let Some(path_info) = found.as_ref()
            && path_info.store_path != *path
        {
            return Err(Error::Store(format!("remote output lookup returned a conflicting path for {path}")));
        }
        Ok(found)
    }

    pub fn resolve_ca_mapping(&self, drv_abs: &str, output_name: &str) -> Result<Option<String>, Error> {
        self.revalidate_overlay()?;
        if let Some(path) = self.ca_mappings.get(drv_abs, output_name) {
            return Ok(Some(path.to_string()));
        }
        for mappings in &self.base_ca_mappings {
            if let Some(path) = mappings.get(drv_abs, output_name) {
                return Ok(Some(path.to_string()));
            }
        }
        Ok(None)
    }

    pub fn overlay_report(&self) -> Result<Option<crate::StoreOverlayReport>, Error> {
        self.revalidate_overlay()?;
        self.overlay_state.as_ref().map(crate::overlay::overlay_report).transpose()
    }

    #[must_use]
    pub fn is_overlay_composed(&self) -> bool {
        self.overlay_state.is_some()
    }

    fn revalidate_overlay(&self) -> Result<(), Error> {
        self.overlay_state.as_ref().map_or(Ok(()), crate::overlay::revalidate_overlay_state)
    }

    async fn shadow_observations(
        &self,
        selected_layer_index: usize,
        selected: &PathInfo,
    ) -> Vec<crate::layer::LayerShadowObservation> {
        let mut observations = Vec::new();
        let layer_count_max = self.base_pathinfo_inspection_services.len();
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
            if observations.len() > layer_count_max {
                break;
            }
        }
        observations
    }
}

impl RootRegistry {
    pub fn list(&self) -> Result<Vec<GcRootRecord>, Error> {
        roots::list_roots(&self.state_dir)
    }

    pub async fn register_if_present(
        &self,
        store_path: &StorePath<String>,
        source: GcRootSource,
    ) -> Result<Option<GcRootRecord>, Error> {
        let is_present = self
            .pathinfo_service
            .get(*store_path.digest())
            .await
            .map_err(|error| Error::PathInfoService(format!("root registration lookup: {error}")))?
            .is_some();
        if !is_present {
            return Ok(None);
        }
        roots::register_root(&self.state_dir, &self.store_dir, self.pathinfo_service.as_ref(), store_path, source)
            .await
            .map(Some)
    }

    pub async fn register_managed_batch(
        &self,
        registrations: Vec<(StorePath<String>, GcRootSource, RootRegistration)>,
    ) -> Result<Vec<GcRootRecord>, Error> {
        roots::register_root_batch_with_registration(
            &self.state_dir,
            &self.store_dir,
            self.pathinfo_service.as_ref(),
            registrations,
        )
        .await
    }

    pub async fn register_managed_if_present(
        &self,
        store_path: &StorePath<String>,
        source: GcRootSource,
        registration: RootRegistration,
    ) -> Result<Option<GcRootRecord>, Error> {
        let is_present = self
            .pathinfo_service
            .get(*store_path.digest())
            .await
            .map_err(|error| Error::PathInfoService(format!("managed root registration lookup: {error}")))?
            .is_some();
        if !is_present {
            return Ok(None);
        }
        roots::register_root_with_registration(
            &self.state_dir,
            &self.store_dir,
            self.pathinfo_service.as_ref(),
            store_path,
            source,
            registration,
        )
        .await
        .map(Some)
    }

    /// Release only this operator owner's declarations for one exact path.
    /// Other owners (including other retained profile generations) survive.
    pub fn release_owned_pin(&self, logical_path: &str, owner_label: &str) -> Result<Option<GcRootRecord>, Error> {
        let owner = roots::operator_owner(owner_label)?;
        roots::unpin_owned_root_declarations(
            &self.state_dir,
            roots::LogicalStorePathRef {
                logical_path,
                store_dir: &self.store_dir,
            },
            &owner,
        )
    }
}

impl SourceAdmission<'_> {
    #[must_use]
    pub fn store_dir(&self) -> &str {
        self.handle.store_dir()
    }

    pub async fn preflight(&self, request: VerifiedSourceIngestRequest<'_>) -> Result<PathInfo, Error> {
        self.handle.preflight_verified_source(request).await
    }

    pub async fn ingest(&mut self, request: VerifiedSourceIngestRequest<'_>) -> Result<PathInfo, Error> {
        self.handle.ingest_verified_source(request).await
    }

    pub async fn adopt_local_output(
        &mut self,
        logical_store_path: &str,
        output_name: &str,
        signing_key: &nix_compat::narinfo::SigningKey<ed25519_dalek::SigningKey>,
        provenance: Option<&ArtifactProvenance>,
    ) -> Result<PathInfo, Error> {
        self.handle
            .adopt_verified_local_output(logical_store_path, output_name, signing_key, provenance)
            .await
    }
}

impl SliceAdmission {
    /// Publish a complete verified source group as one visible PathInfo batch.
    ///
    /// Snix can leave unreferenced castore blobs from earlier build output;
    /// physical blob cleanup is not part of this PathInfo transaction. No
    /// physical export, attestation, registry mutation, or publisher effect
    /// occurs here. A post-commit read failure is explicitly uncertain.
    /// Casita conditionally commits its roots; Snix Redb commits the logical
    /// PathInfo group atomically, but its writes unconditionally replace
    /// existing digests. A competing writer can replace a preflighted
    /// PathInfo before this batch commits. This API has no cross-process
    /// no-clobber guarantee.
    pub async fn admit_verified_source_batch(
        &mut self,
        entries: &[VerifiedSourceBatchEntry<'_>],
    ) -> Result<Vec<VerifiedSourceBatchResult>, Error> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        if entries.len() > MAX_VERIFIED_SOURCE_SLICES {
            return Err(Error::Store(format!(
                "verified-source-batch-limit: {} slices exceed {MAX_VERIFIED_SOURCE_SLICES}",
                entries.len()
            )));
        }
        self.backend.require_verified_source_batch(self.profile, entries.len())?;
        let total_nar_bytes = entries
            .iter()
            .try_fold(0u64, |total, entry| total.checked_add(entry.observed.nar_size()))
            .ok_or_else(|| Error::Store("verified-source-batch-limit: NAR byte count overflow".to_string()))?;
        if total_nar_bytes > MAX_VERIFIED_SOURCE_SLICE_NAR_BYTES {
            return Err(Error::Store(format!(
                "verified-source-batch-limit: {total_nar_bytes} NAR bytes exceed {MAX_VERIFIED_SOURCE_SLICE_NAR_BYTES}"
            )));
        }

        let mut seen_digests = BTreeSet::new();
        let mut existing_candidates = Vec::new();
        let mut new_path_infos = Vec::new();
        let mut results = Vec::with_capacity(entries.len());
        for entry in entries {
            let observed = entry.observed;
            let measured =
                snix_store::nar::SimpleRenderer::new(self.blob_service.clone(), self.directory_service.clone())
                    .calculate_nar(observed.node())
                    .await
                    .map_err(|error| Error::Store(format!("verified-source-batch-incomplete: {error}")))?;
            if measured != (observed.nar_size(), observed.nar_sha256()) {
                return Err(Error::Store(format!(
                    "verified-source-batch-stale-observation: {} NAR content changed",
                    entry.source_name
                )));
            }
            let ca = CAHash::Nar(NixHash::Sha256(observed.nar_sha256()));
            let store_path =
                build_ca_path_with_store_dir(entry.source_name, &ca, Vec::<&str>::new(), false, &self.store_dir)
                    .map_err(|error| Error::Store(format!("verified-source-batch-invalid-name: {error}")))?;
            if !seen_digests.insert(*store_path.digest()) {
                return Err(Error::Store(format!("verified-source-batch-duplicate: {store_path}")));
            }
            let candidate = signed_path_info_for_node(
                store_path,
                observed.node().clone(),
                observed.nar_size(),
                observed.nar_sha256(),
                entry.signing_key,
                &self.store_dir,
                Some(ca),
            );
            let existing = self
                .pathinfo_service
                .get(*candidate.store_path.digest())
                .await
                .map_err(|error| Error::Store(format!("verified-source-batch-preflight-read: {error}")))?;
            let logical_store_path = candidate.store_path.to_absolute_path_with_prefix(&self.store_dir);
            if let Some(existing) = existing {
                if !path_info_content_and_signature_matches(&existing, &candidate) {
                    return Err(Error::Store(format!("verified-source-batch-conflict: {}", candidate.store_path)));
                }
                existing_candidates.push(candidate);
            } else {
                new_path_infos.push(candidate);
            }
            results.push(VerifiedSourceBatchResult {
                logical_store_path,
                nar_size: observed.nar_size(),
                nar_sha256: observed.nar_sha256(),
                nar_blake3: observed.nar_blake3(),
            });
        }

        let committed = if new_path_infos.is_empty() {
            Vec::new()
        } else {
            let new_digests = new_path_infos.iter().map(|info| *info.store_path.digest()).collect::<Vec<_>>();
            match self.pathinfo_service.put_batch_atomic(new_path_infos).await {
                Ok(committed)
                    if committed.iter().map(|info| *info.store_path.digest()).eq(new_digests.iter().copied()) =>
                {
                    committed
                }
                Ok(_) => {
                    return Err(Error::Store(
                        "verified-source-batch-publication-uncertain: backend returned a different PathInfo batch"
                            .to_string(),
                    ));
                }
                Err(error) => {
                    for digest in new_digests {
                        match self.pathinfo_service.get(digest).await {
                            Ok(None) => {}
                            Ok(Some(_)) | Err(_) => {
                                return Err(Error::Store(format!(
                                    "verified-source-batch-publication-uncertain: {error}"
                                )));
                            }
                        }
                    }
                    return Err(Error::Store(format!("verified-source-batch-publication-rejected: {error}")));
                }
            }
        };
        for candidate in existing_candidates.iter().chain(committed.iter()) {
            match self.pathinfo_service.get(*candidate.store_path.digest()).await {
                Ok(Some(stored)) if path_info_content_and_signature_matches(&stored, candidate) => {}
                Ok(_) | Err(_) => {
                    return Err(Error::Store(format!(
                        "verified-source-batch-publication-uncertain: {} not verifiably visible",
                        candidate.store_path
                    )));
                }
            }
        }
        Ok(results)
    }
}

impl StoreAdmin<'_> {
    pub fn list_retained_roots(&self) -> Result<Vec<GcRootRecord>, Error> {
        self.handle.list_retained_roots()
    }

    /// Collect stored PathInfo records through the shell-owned admin view.
    pub async fn store_list_pathinfos_bounded(&self, max_entries: u32) -> Result<Vec<PathInfo>, Error> {
        self.handle.store_list_pathinfos_bounded(max_entries).await
    }

    /// Collect stored PathInfo records, bounded inside the store shell.
    pub async fn list_pathinfos_bounded(&self, max_entries: u32) -> Result<Vec<PathInfo>, Error> {
        self.handle.store_list_pathinfos_bounded(max_entries).await
    }

    /// Sign selected PathInfo records without exposing their writable service.
    pub async fn sign_pathinfos(
        &self,
        signing_key: &SigningKey<ed25519_dalek::SigningKey>,
        path_filter: Option<&str>,
        is_sign_all: bool,
    ) -> Result<Vec<crate::SignResult>, Error> {
        crate::query::store_sign(
            self.handle.pathinfo_service.as_ref(),
            signing_key,
            path_filter,
            is_sign_all,
            self.handle.store_dir(),
        )
        .await
    }

    /// Compare exported files with their stored NAR facts at the physical output path.
    pub async fn verify_exported_pathinfos(
        &self,
        path_filter: Option<&str>,
        physical_output_dir: &Path,
    ) -> Result<Vec<crate::VerifyResult>, Error> {
        crate::query::store_verify(self.handle.pathinfo_service.as_ref(), path_filter, physical_output_dir).await
    }

    /// Verify signed PathInfo using the store's own logical fingerprint prefix.
    pub async fn verify_pathinfo_signatures(
        &self,
        path_filter: Option<&str>,
        trusted_keys: &[VerifyingKey],
    ) -> Result<Vec<crate::SignatureVerifyResult>, Error> {
        crate::query::store_verify_signatures(
            self.handle.pathinfo_service.as_ref(),
            path_filter,
            trusted_keys,
            self.handle.store_dir(),
        )
        .await
    }

    pub fn migrate_legacy_root_registry(&self) -> Result<Vec<GcRootRecord>, Error> {
        roots::migrate_legacy_registry(self.handle.state_dir())
    }

    pub async fn garbage_collect(&mut self, accepted_plan_id: Option<&str>) -> Result<GcReport, Error> {
        self.handle.garbage_collect(accepted_plan_id).await
    }

    pub async fn garbage_collect_with_castore_roots(
        &mut self,
        accepted_plan_id: Option<&str>,
        retained_castore_roots: &[Node],
    ) -> Result<GcReport, Error> {
        self.handle.garbage_collect_with_castore_roots(accepted_plan_id, retained_castore_roots).await
    }
}

/// Local execution-only bindings. These never enter a serialized build request.
pub struct LocalBuildRuntime {
    pub compile_cache_socket: Option<PathBuf>,
    pub rust_wait_socket: Option<PathBuf>,
    pub command_factory: Option<Arc<dyn snix_build::bwrap::BwrapCommandFactory>>,
    pub max_concurrent_builds: Option<u32>,
}

impl BuildServiceStore {
    pub async fn has_complete_content(&self, path_info: &PathInfo) -> Result<bool, Error> {
        crate::recursive_castore_completeness(
            self.blob_service.as_ref(),
            self.directory_service.as_ref(),
            &path_info.node,
        )
        .await
    }

    #[must_use]
    pub fn bubblewrap_build_service(
        &self,
        work_directory: PathBuf,
        failure_workspace_root: Option<PathBuf>,
    ) -> impl snix_build::buildservice::BuildService + use<> {
        let service = snix_build::buildservice::BubblewrapBuildService::new(
            work_directory,
            self.blob_service.clone(),
            self.directory_service.clone(),
        );
        match failure_workspace_root {
            Some(root) => service.with_failure_workspace_root(root),
            None => service,
        }
    }

    /// Construct a local Bubblewrap sandbox sized from the resolved job policy
    /// under the declared file-descriptor safety budget.
    pub fn bubblewrap_build_service_with_concurrency(
        &self,
        work_directory: PathBuf,
        failure_workspace_root: Option<PathBuf>,
        max_concurrent_builds: u32,
    ) -> std::io::Result<impl snix_build::buildservice::BuildService + use<>> {
        assert!(!work_directory.as_os_str().is_empty(), "work directory must not be empty");
        assert!(max_concurrent_builds >= 1, "sandbox concurrency must be at least 1");
        let service = snix_build::buildservice::BubblewrapBuildService::new(
            work_directory,
            self.blob_service.clone(),
            self.directory_service.clone(),
        )
        .with_max_concurrent_builds(max_concurrent_builds)?;
        Ok(match failure_workspace_root {
            Some(root) => service.with_failure_workspace_root(root),
            None => service,
        })
    }

    /// Local runtime mappings and supervision, outside derivation/store identity.
    pub fn bubblewrap_build_service_with_runtime(
        &self,
        work_directory: PathBuf,
        runtime: LocalBuildRuntime,
    ) -> std::io::Result<impl snix_build::buildservice::BuildService + use<>> {
        let mut service = snix_build::buildservice::BubblewrapBuildService::new(
            work_directory,
            self.blob_service.clone(),
            self.directory_service.clone(),
        );
        if let Some(max_concurrent) = runtime.max_concurrent_builds {
            service = service.with_max_concurrent_builds(max_concurrent)?;
        }
        if let Some(socket) = runtime.compile_cache_socket {
            service = service.with_compile_socket(socket)?;
        }
        if let Some(socket) = runtime.rust_wait_socket {
            service = service.with_rust_wait_socket(socket)?;
        }
        if let Some(factory) = runtime.command_factory {
            service = service.with_command_factory(factory);
        }
        Ok(service)
    }

    pub async fn ingest_host_path(&self, path: &Path) -> Result<Node, Error> {
        snix_castore::import::fs::ingest_path::<_, _, _, &[u8]>(
            self.blob_service.clone(),
            self.directory_service.clone(),
            path,
            None,
        )
        .await
        .map_err(|error| Error::Store(format!("ingesting build-service path {}: {error}", path.display())))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use nix_compat::narinfo::SigningKey;
    use nix_compat::narinfo::VerifyingKey;
    use snix_castore::Directory;
    use snix_castore::PathComponent;
    use snix_castore::SymlinkTarget;
    use snix_store::pathinfoservice::LruPathInfoService;

    use super::*;

    const TEST_PATH_INFO_CAPACITY: usize = 16;
    const TEST_PATH_DIGEST_BYTE: u8 = 7;
    const TEST_NAR_DIGEST_BYTE: u8 = 11;
    const TEST_NAR_DIGEST_BYTES: usize = 32;

    fn snapshot_backend_state(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut snapshot = BTreeMap::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    snapshot.insert(relative, None);
                    pending.push(path);
                } else {
                    assert!(metadata.is_file(), "unexpected store state member: {}", path.display());
                    // Ignore Casita's ephemeral reader-lease heartbeat sidecar whose background
                    // counter/timestamp ticks independently of durable store mutations.
                    if path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".online-pins.readers"))
                    {
                        continue;
                    }
                    snapshot.insert(relative, Some(std::fs::read(path).unwrap()));
                }
            }
        }
        snapshot
    }

    fn path_info(store_path: StorePath<String>) -> PathInfo {
        PathInfo {
            store_path,
            node: Node::Symlink {
                target: SymlinkTarget::try_from("target").expect("valid symlink target"),
            },
            references: Vec::new(),
            nar_size: 1,
            nar_sha256: [TEST_NAR_DIGEST_BYTE; TEST_NAR_DIGEST_BYTES],
            signatures: Vec::new(),
            deriver: None,
            ca: None,
        }
    }

    fn path_info_service() -> Arc<dyn PathInfoService> {
        let capacity = NonZeroUsize::new(TEST_PATH_INFO_CAPACITY).expect("test capacity must be positive");
        Arc::new(LruPathInfoService::with_capacity("capability-test".to_string(), capacity))
    }

    #[tokio::test]
    async fn output_lookup_and_selected_root_registration_share_exact_identity() {
        let state = tempfile::tempdir().expect("temporary root registry state");
        let service = path_info_service();
        let store_path = StorePath::from_name_and_digest_fixed(
            "capability-output",
            [TEST_PATH_DIGEST_BYTE; nix_compat::store_path::DIGEST_SIZE],
        )
        .expect("valid test store path");
        let expected = path_info(store_path.clone());
        service.put(expected.clone()).await.expect("insert test PathInfo");
        let output_lookup = OutputLookup {
            pathinfo_service: service.clone(),
            base_pathinfo_inspection_services: Vec::new(),
            remote_pathinfo: None,
            state_dir: state.path().to_path_buf(),
            store_dir: nix_compat::store_path::STORE_DIR.to_string(),
            overlay_state: None,
            ca_mappings: crate::CaMappings::default(),
            base_ca_mappings: Vec::new(),
        };
        let root_registry = RootRegistry {
            state_dir: state.path().to_path_buf(),
            store_dir: nix_compat::store_path::STORE_DIR.to_string(),
            pathinfo_service: service,
        };

        let found = output_lookup.find(&store_path).await.expect("find exact output");
        let registered = root_registry
            .register_if_present(&store_path, GcRootSource::Build)
            .await
            .expect("register selected root");
        let roots = root_registry.list().expect("list selected roots");

        assert_eq!(found, Some(expected));
        assert_eq!(registered.as_ref(), roots.first());
        assert_eq!(roots.len(), 1);
    }

    #[tokio::test]
    async fn missing_output_does_not_create_a_root() {
        let state = tempfile::tempdir().expect("temporary root registry state");
        let service = path_info_service();
        let store_path = StorePath::from_name_and_digest_fixed(
            "missing-output",
            [TEST_PATH_DIGEST_BYTE; nix_compat::store_path::DIGEST_SIZE],
        )
        .expect("valid test store path");
        let root_registry = RootRegistry {
            state_dir: state.path().to_path_buf(),
            store_dir: nix_compat::store_path::STORE_DIR.to_string(),
            pathinfo_service: service,
        };

        let registered = root_registry
            .register_if_present(&store_path, GcRootSource::Build)
            .await
            .expect("missing output is not an error");

        assert!(registered.is_none());
        assert!(root_registry.list().expect("list roots").is_empty());
    }
    #[tokio::test]
    async fn source_slice_batch_publishes_both_backends_without_partial_conflicts() {
        const STORE_PREFIX: &str = "/nix/store";
        const FIRST_KEY_BYTE: u8 = 41;
        const OTHER_KEY_BYTE: u8 = 42;
        for backend in [StoreBackend::Snix, StoreBackend::Casita] {
            let root = tempfile::tempdir().unwrap();
            let state = root.path().join("state");
            let output = root.path().join("store");
            std::fs::create_dir_all(&state).unwrap();
            let raw_key = ed25519_dalek::SigningKey::from_bytes(&[FIRST_KEY_BYTE; 32]);
            let verifier = VerifyingKey::new("slice-fixture".to_string(), raw_key.verifying_key());
            let signer = SigningKey::new("slice-fixture".to_string(), raw_key);
            if backend == StoreBackend::Casita {
                std::fs::write(state.join("casita-trusted-public-keys"), format!("{verifier}\n")).unwrap();
            }
            let other_raw_key = ed25519_dalek::SigningKey::from_bytes(&[OTHER_KEY_BYTE; 32]);
            let other_verifier = VerifyingKey::new("other-slice-fixture".to_string(), other_raw_key.verifying_key());
            let other_signer = SigningKey::new("other-slice-fixture".to_string(), other_raw_key);
            let handle =
                StoreHandle::open(crate::StoreConfig::new(backend, state.clone(), output, STORE_PREFIX.to_string()))
                    .await
                    .unwrap();
            let source_one = root.path().join("first.txt");
            let source_two = root.path().join("second.txt");
            std::fs::write(&source_one, b"first verified subtree").unwrap();
            std::fs::write(&source_two, b"second verified subtree").unwrap();
            let first_node = snix_castore::import::fs::ingest_path::<_, _, _, &[u8]>(
                handle.blob_service(),
                handle.directory_service(),
                &source_one,
                None,
            )
            .await
            .unwrap();
            let second_node = snix_castore::import::fs::ingest_path::<_, _, _, &[u8]>(
                handle.blob_service(),
                handle.directory_service(),
                &source_two,
                None,
            )
            .await
            .unwrap();
            let directory = Directory::try_from_iter([
                (PathComponent::try_from("first").unwrap(), first_node),
                (PathComponent::try_from("second").unwrap(), second_node),
                (PathComponent::try_from("link").unwrap(), Node::Symlink {
                    target: SymlinkTarget::try_from("first").unwrap(),
                }),
            ])
            .unwrap();
            let digest = handle.directory_service().put(directory.clone()).await.unwrap();
            let root_node = Node::Directory {
                digest,
                size: directory.size(),
            };
            let mut parts = handle.into_builder_store_parts();
            let first = parts.build_store.observe_source_slice(&root_node, "first").await.unwrap();
            let second = parts.build_store.observe_source_slice(&root_node, "second").await.unwrap();
            assert_ne!(first.nar_blake3(), second.nar_blake3());
            assert!(
                parts
                    .build_store
                    .observe_source_slice(&root_node, "link")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("verified-source-slice-symlink-traversal")
            );
            assert!(
                parts
                    .build_store
                    .observe_source_slice(&root_node, "link/child")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("verified-source-slice-symlink-traversal")
            );
            assert!(
                parts
                    .build_store
                    .observe_source_slice(&root_node, "missing")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("verified-source-slice-absent")
            );
            let entries = [
                VerifiedSourceBatchEntry {
                    observed: &first,
                    source_name: "first-source",
                    signing_key: &signer,
                },
                VerifiedSourceBatchEntry {
                    observed: &second,
                    source_name: "second-source",
                    signing_key: &signer,
                },
            ];
            // A test-only profile exercises the production batch guard before
            // any backend read or write, without changing admitted profiles.
            parts.slice_admission.profile.max_root_changes = Some(2);
            let results = parts.slice_admission.admit_verified_source_batch(&entries).await.unwrap();
            assert_eq!(results.len(), 2, "{backend:?}");
            let mut original_records = Vec::with_capacity(results.len());
            for (result, observed) in results.iter().zip([&first, &second]) {
                assert_eq!(result.nar_blake3, observed.nar_blake3());
                assert_eq!(result.nar_size, observed.nar_size());
                let stored_path =
                    StorePath::from_absolute_path_with_prefix(result.logical_store_path.as_bytes(), STORE_PREFIX)
                        .unwrap();
                let stored = parts.slice_admission.pathinfo_service.get(*stored_path.digest()).await.unwrap().unwrap();
                assert_eq!(stored.store_path, stored_path);
                assert_eq!(stored.nar_sha256, observed.nar_sha256());
                assert_eq!(stored.node, *observed.node());
                assert_eq!(stored.signatures.len(), 1);
                assert!(stored.ca.is_some());
                let signed = crate::query::store_verify_signatures(
                    parts.slice_admission.pathinfo_service.as_ref(),
                    Some(&stored_path.to_string()),
                    std::slice::from_ref(&verifier),
                    STORE_PREFIX,
                )
                .await
                .unwrap();
                assert_eq!(signed.len(), 1);
                assert_eq!(signed[0].trusted_count, 1, "{backend:?}: signature did not verify");
                let wrong_key = crate::query::store_verify_signatures(
                    parts.slice_admission.pathinfo_service.as_ref(),
                    Some(&stored_path.to_string()),
                    std::slice::from_ref(&other_verifier),
                    STORE_PREFIX,
                )
                .await
                .unwrap();
                assert_eq!(wrong_key.len(), 1);
                assert_eq!(wrong_key[0].trusted_count, 0, "{backend:?}: wrong key verified");
                original_records.push(serde_json::to_vec(&stored).unwrap());
            }
            let reused = parts.slice_admission.admit_verified_source_batch(&entries).await.unwrap();
            assert_eq!(reused, results);
            let before_bound_rejection = snapshot_backend_state(&state);
            let beyond_backend_bound = [
                VerifiedSourceBatchEntry {
                    observed: &first,
                    source_name: "first-source",
                    signing_key: &signer,
                },
                VerifiedSourceBatchEntry {
                    observed: &second,
                    source_name: "second-source",
                    signing_key: &signer,
                },
                VerifiedSourceBatchEntry {
                    observed: &first,
                    source_name: "third-source",
                    signing_key: &signer,
                },
            ];
            let error = parts.slice_admission.admit_verified_source_batch(&beyond_backend_bound).await.unwrap_err();
            assert!(error.to_string().contains("verified-source-batch-limit"), "{backend:?}: {error}");
            assert_eq!(snapshot_backend_state(&state), before_bound_rejection, "{backend:?} mutated on batch denial");

            parts.slice_admission.profile.atomic_batch_import = false;
            let error = parts.slice_admission.admit_verified_source_batch(&entries).await.unwrap_err();
            assert!(error.to_string().contains("verified-source-batch-unsupported"), "{backend:?}: {error}");
            assert_eq!(snapshot_backend_state(&state), before_bound_rejection, "{backend:?} mutated on profile denial");
            parts.slice_admission.profile = backend.profile();

            let conflicting = [
                VerifiedSourceBatchEntry {
                    observed: &second,
                    source_name: "not-published",
                    signing_key: &signer,
                },
                VerifiedSourceBatchEntry {
                    observed: &first,
                    source_name: "first-source",
                    signing_key: &other_signer,
                },
            ];
            let error = parts.slice_admission.admit_verified_source_batch(&conflicting).await.unwrap_err();
            assert!(error.to_string().contains("verified-source-batch-conflict"), "{backend:?}: {error}");
            let absent_ca = CAHash::Nar(NixHash::Sha256(second.nar_sha256()));
            let absent_path: StorePath<String> =
                build_ca_path_with_store_dir("not-published", &absent_ca, Vec::<&str>::new(), false, STORE_PREFIX)
                    .unwrap();
            assert!(
                parts.slice_admission.pathinfo_service.get(*absent_path.digest()).await.unwrap().is_none(),
                "{backend:?} published an earlier candidate from a rejected batch"
            );
            for (result, original) in results.iter().zip(&original_records) {
                let path: StorePath<String> =
                    StorePath::from_absolute_path_with_prefix(result.logical_store_path.as_bytes(), STORE_PREFIX)
                        .unwrap();
                let record = parts.slice_admission.pathinfo_service.get(*path.digest()).await.unwrap().unwrap();
                assert_eq!(serde_json::to_vec(&record).unwrap(), *original, "{backend:?} changed a retained PathInfo");
            }
            let names =
                (0..=MAX_VERIFIED_SOURCE_SLICES).map(|index| format!("too-many-{index:04}")).collect::<Vec<_>>();
            let excessive = names
                .iter()
                .map(|name| VerifiedSourceBatchEntry {
                    observed: &first,
                    source_name: name,
                    signing_key: &signer,
                })
                .collect::<Vec<_>>();
            let error = parts.slice_admission.admit_verified_source_batch(&excessive).await.unwrap_err();
            assert!(error.to_string().contains("verified-source-batch-limit"), "{backend:?}: {error}");
            let first_ca = CAHash::Nar(NixHash::Sha256(first.nar_sha256()));
            let first_excess_path: StorePath<String> =
                build_ca_path_with_store_dir(&names[0], &first_ca, Vec::<&str>::new(), false, STORE_PREFIX).unwrap();
            assert!(parts.slice_admission.pathinfo_service.get(*first_excess_path.digest()).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn owned_transfer_objects_outlive_the_borrowed_handle() {
        const STORE_PREFIX: &str = "/nix/store";
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let output = root.path().join("store");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        let handle = StoreHandle::open(crate::StoreConfig::new(
            StoreBackend::Snix,
            state,
            output.clone(),
            STORE_PREFIX.to_string(),
        ))
        .await
        .unwrap();
        let owned = handle.owned_transfer_objects();
        drop(handle);

        let source = root.path().join("payload.txt");
        std::fs::write(&source, b"owned transfer payload").unwrap();
        let node = owned.ingest_host_path(&source).await.unwrap();
        let mut nar = Vec::new();
        owned.render_nar(&node, &mut nar).await.unwrap();
        assert!(!nar.is_empty());

        let logical = format!("{STORE_PREFIX}/owned-transfer-output");
        owned.export_node_to_output(&node, &logical).await.unwrap();
        assert_eq!(std::fs::read(output.join("owned-transfer-output")).unwrap(), b"owned transfer payload");
    }
}
