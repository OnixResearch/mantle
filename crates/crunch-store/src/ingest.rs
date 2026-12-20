#![forbid(unsafe_code)]
//! Pure-Rust, fail-closed path ingestion (`add-path`) and materialized store adoption (`adopt`).
//!
//! Computes canonical Nix NAR digests (SHA-256, BLAKE3, size) and exact Nix-compatible
//! fixed-output content-addressed store paths without invoking any `nix` binary.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use data_encoding::HEXLOWER;
use digest::Digest;
use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::fingerprint_with_store_dir;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::DIGEST_SIZE;
use nix_compat::store_path::ENCODED_DIGEST_SIZE;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::compress_hash;
use serde::Serialize;
use snix_castore::Node;
use snix_castore::blobservice::BlobService;
use snix_castore::blobservice::MemoryBlobService;
use snix_castore::directoryservice::DirectoryService;
use snix_castore::directoryservice::RedbDirectoryService;
use snix_castore::directoryservice::RedbDirectoryServiceConfig;
use snix_castore::import::fs::ingest_path;
use snix_store::nar::write_nar;
use snix_store::path_info::PathInfo;
use snix_store::utils::AsyncIoBridge;
use tokio::io::AsyncReadExt;

use crate::Error;
use crate::StoreHandle;
use crate::export::export_castore_to_disk;
use crate::nix_grpc_server::dir_is_writable;

/// Maximum byte length of a Nix store path name (`<hash>-<name>`).
pub const MAX_NIX_STORE_NAME_BYTES: usize = 211;
/// Maximum serialized NAR size admitted during ingestion or adoption (16 GiB).
pub const MAX_INGEST_NAR_BYTES: u64 = 17_179_869_184;
/// Maximum number of paths accepted by one `store adopt` call.
pub const MAX_ADOPT_PATHS: usize = 4_096;
/// Maximum castore nodes visited during adoption reference scanning.
pub const MAX_ADOPT_SCAN_NODES: u32 = 200_000;
/// Maximum directory depth visited during adoption reference scanning.
pub const MAX_ADOPT_SCAN_DEPTH: u32 = 128;
/// Maximum total file bytes scanned for references during one adoption (16 GiB).
pub const MAX_ADOPT_SCAN_BYTES: u64 = 17_179_869_184;
/// Maximum distinct store references recorded for one adopted path.
pub const MAX_ADOPT_REFERENCES: usize = 16_384;
/// Maximum store directory entries indexed during adoption reference scanning.
pub const MAX_STORE_INDEX_ENTRIES: usize = 500_000;

const SCAN_READ_BUFFER_BYTES: usize = 65_536;
const MAX_STAGING_CLEANUP_NODES: u32 = 200_000;
const SHA256_DIGEST_BYTES: usize = 32;
const BLAKE3_DIGEST_BYTES: usize = 32;

static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Single-pass canonical NAR measurements for an ingested castore node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NarDigestSummary {
    pub nar_size: u64,
    pub nar_sha256: [u8; SHA256_DIGEST_BYTES],
    pub nar_blake3: [u8; BLAKE3_DIGEST_BYTES],
}

/// Request parameters for `add_path_to_store`.
pub struct AddPathRequest<'a> {
    pub source_path: &'a Path,
    pub name: &'a str,
    pub export: bool,
    pub signing_key: Option<&'a SigningKey<ed25519_dalek::SigningKey>>,
}

/// Structured result returned by `add_path_to_store`.
///
/// Serializes to the exact 5-field CLI JSON contract:
/// `{ store_path, nar_hash, nar_size, blake3, ca }`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AddPathResult {
    pub store_path: String,
    pub nar_hash: String,
    pub nar_size: u64,
    pub blake3: String,
    pub ca: String,
    #[serde(skip_serializing)]
    pub exported: bool,
    #[serde(skip_serializing)]
    pub already_present: bool,
}

/// Disposition of one path processed by `adopt_store_paths`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdoptPathStatus {
    Adopted,
    Skipped,
}

/// Structured per-path entry in an `AdoptReport`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AdoptPathEntry {
    pub store_path: String,
    pub status: AdoptPathStatus,
    pub nar_hash: String,
    pub nar_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    pub references: Vec<String>,
}

/// Structured summary returned by `adopt_store_paths`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AdoptReport {
    pub store_prefix: String,
    pub adopted: u64,
    pub skipped: u64,
    pub paths: Vec<AdoptPathEntry>,
}

struct PersistAddedPath<'a> {
    store_path: &'a StorePath<String>,
    node: &'a Node,
    summary: NarDigestSummary,
    ca: &'a CAHash,
    signing_key: Option<&'a SigningKey<ed25519_dalek::SigningKey>>,
}

struct PathInfoBuild<'a> {
    store_path: StorePath<String>,
    node: Node,
    references: Vec<StorePath<String>>,
    summary: NarDigestSummary,
    ca: Option<CAHash>,
    signing_key: Option<&'a SigningKey<ed25519_dalek::SigningKey>>,
    store_dir: &'a str,
}

struct MaterializeRequest<'a> {
    node: &'a Node,
    store_path: &'a StorePath<String>,
    expected_nar_size: u64,
    expected_nar_sha256: &'a [u8; SHA256_DIGEST_BYTES],
    output_dir: &'a Path,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum StoreHashIndexEntry {
    Unique(StorePath<String>),
    Ambiguous,
}

type StoreHashIndex = HashMap<[u8; ENCODED_DIGEST_SIZE], StoreHashIndexEntry>;

struct RefScanContext<'a> {
    store_index: &'a StoreHashIndex,
    blob_service: &'a Arc<dyn BlobService>,
    directory_service: &'a Arc<dyn DirectoryService>,
}

struct RefScanState {
    found: BTreeSet<String>,
    total_bytes: u64,
}

struct MultiHashNarWriter {
    sha256: sha2::Sha256,
    blake3: Box<blake3::Hasher>,
    bytes_written: u64,
    bytes_max: u64,
    limit_exceeded: bool,
}

impl MultiHashNarWriter {
    fn new(bytes_max: u64) -> Self {
        assert!(bytes_max > 0, "NAR byte limit must be positive");
        Self {
            sha256: sha2::Sha256::new(),
            blake3: Box::new(blake3::Hasher::new()),
            bytes_written: 0,
            bytes_max,
            limit_exceeded: false,
        }
    }

    fn finish(self) -> NarDigestSummary {
        assert!(!self.limit_exceeded, "NAR writer must not finish after limit overflow");
        assert!(self.bytes_written > 0, "canonical NAR must contain archive framing");
        assert!(self.bytes_written <= self.bytes_max, "NAR bytes must not exceed bound");
        let nar_sha256: [u8; SHA256_DIGEST_BYTES] = self.sha256.finalize().into();
        let nar_blake3 = *blake3::Hasher::finalize(self.blake3.as_ref()).as_bytes();
        NarDigestSummary {
            nar_size: self.bytes_written,
            nar_sha256,
            nar_blake3,
        }
    }
}

impl Write for MultiHashNarWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let len_bytes =
            u64::try_from(bytes.len()).map_err(|_| io::Error::other("NAR write chunk length exceeds u64"))?;
        let next_bytes = self
            .bytes_written
            .checked_add(len_bytes)
            .ok_or_else(|| io::Error::other("NAR byte counter overflowed u64"))?;
        if next_bytes > self.bytes_max {
            self.limit_exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("serialized NAR exceeds {}-byte limit", self.bytes_max),
            ));
        }
        self.sha256.update(bytes);
        self.blake3.update(bytes);
        self.bytes_written = next_bytes;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Validate a Nix store path name (`<hash>-<name>`).
pub fn validate_nix_store_name(name: &str) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::Store("invalid Nix store name: must not be empty".to_string()));
    }
    if name.len() > MAX_NIX_STORE_NAME_BYTES {
        return Err(Error::Store(format!(
            "invalid Nix store name '{name}': length {} exceeds {MAX_NIX_STORE_NAME_BYTES} bytes",
            name.len()
        )));
    }
    if name == "." || name == ".." {
        return Err(Error::Store(format!("invalid Nix store name '{name}': traversal name is forbidden")));
    }
    for byte in name.bytes() {
        if !is_valid_nix_name_byte(byte) {
            return Err(Error::Store(format!("invalid Nix store name '{name}': contains illegal byte 0x{byte:02x}")));
        }
    }
    assert!(!name.is_empty());
    assert!(name.len() <= MAX_NIX_STORE_NAME_BYTES);
    Ok(())
}

/// Reject empty paths or paths containing `..` traversal components.
pub fn validate_source_path_no_traversal(path: &Path) -> Result<(), Error> {
    if path.as_os_str().is_empty() {
        return Err(Error::Store("source path must not be empty".to_string()));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(Error::Store(format!("path traversal ('..') is not allowed in '{}'", path.display())));
        }
    }
    assert!(!path.as_os_str().is_empty());
    assert!(!path.components().any(|component| matches!(component, Component::ParentDir)));
    Ok(())
}

/// Derive an exact C++ Nix-compatible fixed-output recursive NAR SHA-256 store path
/// (`source:sha256:<hex>:<store_dir>:<name>` -> SHA-256 -> 20-byte XOR fold -> nixbase32).
pub fn derive_nix_fixed_nar_store_path(
    name: &str,
    nar_sha256: &[u8; SHA256_DIGEST_BYTES],
    store_dir: &str,
) -> Result<StorePath<String>, Error> {
    validate_nix_store_name(name)?;
    validate_store_prefix(store_dir)?;
    let ca = CAHash::Nar(NixHash::Sha256(*nar_sha256));
    derive_nix_ca_store_path(name, &ca, &[], store_dir)
}

/// Derive a standard Nix SHA-256 content-addressed store path for an arbitrary store prefix.
pub fn derive_nix_ca_store_path(
    name: &str,
    ca: &CAHash,
    references: &[String],
    store_dir: &str,
) -> Result<StorePath<String>, Error> {
    validate_nix_store_name(name)?;
    validate_store_prefix(store_dir)?;
    let (ty, inner_digest) = match ca {
        CAHash::Text(digest) => (format_reference_type("text", references), *digest),
        CAHash::Nar(NixHash::Sha256(digest)) => (format_reference_type("source", references), *digest),
        CAHash::Nar(hash) => {
            if !references.is_empty() || matches!(hash, NixHash::Blake3(_)) {
                return Err(Error::Store("unsupported Nix CA hash for standard SHA-256 store path".to_string()));
            }
            ("output:out".to_string(), fixed_out_sha256("fixed:out:r", hash))
        }
        CAHash::Flat(hash) => {
            if !references.is_empty() || matches!(hash, NixHash::Blake3(_)) {
                return Err(Error::Store("unsupported Nix flat CA hash for standard SHA-256 store path".to_string()));
            }
            ("output:out".to_string(), fixed_out_sha256("fixed:out", hash))
        }
    };
    let fingerprint = format!("{ty}:sha256:{}:{store_dir}:{name}", HEXLOWER.encode(&inner_digest));
    let digest: [u8; SHA256_DIGEST_BYTES] = sha2::Sha256::digest(fingerprint.as_bytes()).into();
    let compressed: [u8; DIGEST_SIZE] = compress_hash(&digest);
    let store_path = StorePath::from_name_and_digest_fixed(name, compressed)
        .map_err(|error| Error::Store(format!("constructing CA store path for '{name}': {error}")))?;
    assert_eq!(store_path.name(), name);
    assert_eq!(store_path.digest().len(), DIGEST_SIZE);
    Ok(store_path)
}

/// Serialize a castore `Node` as a canonical Nix NAR once and compute `(nar_size, nar_sha256,
/// nar_blake3)`.
pub async fn calculate_nar_digests(
    node: &Node,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
) -> Result<NarDigestSummary, Error> {
    assert!(
        !matches!(node, Node::Symlink { target } if target.as_ref().is_empty()),
        "symlink target must not be empty"
    );
    let mut writer = MultiHashNarWriter::new(MAX_INGEST_NAR_BYTES);
    write_nar(AsyncIoBridge(&mut writer), node, blob_service, directory_service)
        .await
        .map_err(|error| Error::Store(format!("calculating canonical NAR digests: {error}")))?;
    let summary = writer.finish();
    assert!(summary.nar_size > 0);
    assert!(summary.nar_size <= MAX_INGEST_NAR_BYTES);
    Ok(summary)
}

/// Ingest a local file or directory into Mantle's local store (`pathinfo.redb` + castore)
/// with exact Nix fixed-output content addressing and optional atomic disk materialization.
pub async fn add_path_to_store(handle: &StoreHandle, request: &AddPathRequest<'_>) -> Result<AddPathResult, Error> {
    validate_nix_store_name(request.name)?;
    validate_source_path_no_traversal(request.source_path)?;
    validate_ingest_root_metadata(request.source_path, "add-path")?;

    let blob_service = handle.blob_service();
    let directory_service = handle.directory_service();
    let node =
        ingest_path::<_, _, _, &[u8]>(blob_service.clone(), directory_service.clone(), request.source_path, None)
            .await
            .map_err(|error| {
                Error::Store(format!("ingesting '{}' into castore: {error}", request.source_path.display()))
            })?;
    let summary = calculate_nar_digests(&node, blob_service.clone(), directory_service.clone()).await?;

    let ca = CAHash::Nar(NixHash::Sha256(summary.nar_sha256));
    let store_path = derive_nix_fixed_nar_store_path(request.name, &summary.nar_sha256, handle.store_dir())?;
    let already_present = persist_or_verify_added_path(handle, &PersistAddedPath {
        store_path: &store_path,
        node: &node,
        summary,
        ca: &ca,
        signing_key: request.signing_key,
    })
    .await?;

    let output_dir = Path::new(handle.output_dir_str());
    let exported = maybe_materialize_added_path(
        request.export,
        &MaterializeRequest {
            node: &node,
            store_path: &store_path,
            expected_nar_size: summary.nar_size,
            expected_nar_sha256: &summary.nar_sha256,
            output_dir,
        },
        blob_service,
        directory_service,
    )
    .await?;

    let logical_store_path = store_path.to_absolute_path_with_prefix(handle.store_dir());
    let nar_hash = NixHash::Sha256(summary.nar_sha256).to_sri_string();
    let blake3_hex = HEXLOWER.encode(&summary.nar_blake3);
    let ca_str = ca.to_nix_nixbase32_string();
    assert!(logical_store_path.starts_with(handle.store_dir()));
    assert_eq!(blake3_hex.len(), BLAKE3_DIGEST_BYTES * 2);

    Ok(AddPathResult {
        store_path: logical_store_path,
        nar_hash,
        nar_size: summary.nar_size,
        blake3: blake3_hex,
        ca: ca_str,
        exported,
        already_present,
    })
}

/// Adopt one or more already-materialized `<store-prefix>/<32-char-nixbase32>-<name>` paths
/// from disk directly into Mantle's local `pathinfo.redb` + castore.
pub async fn adopt_store_paths(
    handle: &StoreHandle,
    raw_paths: &[String],
    signing_key: Option<&SigningKey<ed25519_dalek::SigningKey>>,
) -> Result<AdoptReport, Error> {
    if raw_paths.is_empty() {
        return Err(Error::Store("store adopt requires at least one store path".to_string()));
    }
    if raw_paths.len() > MAX_ADOPT_PATHS {
        return Err(Error::Store(format!(
            "store adopt path count {} exceeds limit {MAX_ADOPT_PATHS}",
            raw_paths.len()
        )));
    }
    let store_dir = handle.store_dir();
    validate_store_prefix(store_dir)?;
    let canonical_store_root = fs::canonicalize(store_dir)
        .map_err(|error| Error::Store(format!("canonicalizing store prefix '{store_dir}': {error}")))?;

    let mut entries = Vec::with_capacity(raw_paths.len());
    let mut adopted: u64 = 0;
    let mut skipped: u64 = 0;
    let mut cached_index: Option<StoreHashIndex> = None;
    for raw_path in raw_paths {
        let entry =
            adopt_single_store_path(handle, raw_path, &canonical_store_root, &mut cached_index, signing_key).await?;
        match entry.status {
            AdoptPathStatus::Adopted => adopted = adopted.saturating_add(1),
            AdoptPathStatus::Skipped => skipped = skipped.saturating_add(1),
        }
        entries.push(entry);
    }

    assert_eq!(entries.len(), raw_paths.len());
    assert_eq!(adopted.saturating_add(skipped), u64::try_from(entries.len()).unwrap_or(u64::MAX));
    Ok(AdoptReport {
        store_prefix: store_dir.to_string(),
        adopted,
        skipped,
        paths: entries,
    })
}

async fn adopt_single_store_path(
    handle: &StoreHandle,
    raw_path: &str,
    canonical_store_root: &Path,
    cached_index: &mut Option<StoreHashIndex>,
    signing_key: Option<&SigningKey<ed25519_dalek::SigningKey>>,
) -> Result<AdoptPathEntry, Error> {
    let store_dir = handle.store_dir();
    let (store_path, canonical_path) = validate_adopt_path(raw_path, store_dir, canonical_store_root)?;
    let logical_path = store_path.to_absolute_path_with_prefix(store_dir);

    if let Some(existing) =
        handle.pathinfo_service().get(*store_path.digest()).await.map_err(|error| {
            Error::PathInfoService(format!("checking existing PathInfo for '{logical_path}': {error}"))
        })?
    {
        if existing.store_path != store_path {
            return Err(Error::Store(format!(
                "store adopt digest collision for '{logical_path}': store holds '{}'",
                existing.store_path.to_absolute_path_with_prefix(store_dir)
            )));
        }
        let references = existing
            .references
            .iter()
            .map(|reference| reference.to_absolute_path_with_prefix(store_dir))
            .collect();
        return Ok(AdoptPathEntry {
            store_path: logical_path,
            status: AdoptPathStatus::Skipped,
            nar_hash: NixHash::Sha256(existing.nar_sha256).to_sri_string(),
            nar_size: existing.nar_size,
            blake3: None,
            references,
        });
    }

    let store_index = match cached_index {
        Some(index) => index,
        None => cached_index.insert(index_store_entries(canonical_store_root)?),
    };

    let blob_service = handle.blob_service();
    let directory_service = handle.directory_service();
    let node = ingest_path::<_, _, _, &[u8]>(blob_service.clone(), directory_service.clone(), &canonical_path, None)
        .await
        .map_err(|error| Error::Store(format!("ingesting adopted path '{logical_path}': {error}")))?;
    let summary = calculate_nar_digests(&node, blob_service.clone(), directory_service.clone()).await?;
    let references = scan_node_store_references(&node, store_index, &blob_service, &directory_service).await?;
    let reference_strings = references
        .iter()
        .map(|reference| reference.to_absolute_path_with_prefix(store_dir))
        .collect::<Vec<_>>();

    let path_info = build_path_info(PathInfoBuild {
        store_path,
        node,
        references,
        summary,
        ca: None,
        signing_key,
        store_dir,
    });
    handle.pathinfo_service().put(path_info).await.map_err(|error| {
        Error::PathInfoService(format!("persisting adopted PathInfo for '{logical_path}': {error}"))
    })?;

    let blake3_hex = HEXLOWER.encode(&summary.nar_blake3);
    assert_eq!(blake3_hex.len(), BLAKE3_DIGEST_BYTES * 2);
    Ok(AdoptPathEntry {
        store_path: logical_path,
        status: AdoptPathStatus::Adopted,
        nar_hash: NixHash::Sha256(summary.nar_sha256).to_sri_string(),
        nar_size: summary.nar_size,
        blake3: Some(blake3_hex),
        references: reference_strings,
    })
}

fn validate_adopt_path(
    raw_path: &str,
    store_dir: &str,
    canonical_store_root: &Path,
) -> Result<(StorePath<String>, PathBuf), Error> {
    assert!(canonical_store_root.is_absolute(), "canonical store root must be absolute");
    let raw_as_path = Path::new(raw_path);
    validate_source_path_no_traversal(raw_as_path)?;
    let store_path = StorePath::<String>::from_absolute_path_with_prefix(raw_path.as_bytes(), store_dir)
        .map_err(|error| Error::Store(format!("invalid store path '{raw_path}' under '{store_dir}': {error}")))?;
    validate_nix_store_name(store_path.name())?;
    validate_ingest_root_metadata(raw_as_path, "store adopt")?;

    let canonical_path = fs::canonicalize(raw_as_path)
        .map_err(|error| Error::Store(format!("canonicalizing adopt path '{raw_path}': {error}")))?;
    let expected_name = store_path.to_string();
    let parent_matches = canonical_path.parent() == Some(canonical_store_root);
    let name_matches = canonical_path.file_name() == Some(OsStr::new(&expected_name));
    if !parent_matches || !name_matches {
        return Err(Error::Store(format!(
            "adopt path '{raw_path}' canonicalized to '{}' outside store prefix '{}'",
            canonical_path.display(),
            canonical_store_root.display()
        )));
    }
    assert!(canonical_path.starts_with(canonical_store_root));
    Ok((store_path, canonical_path))
}

fn validate_ingest_root_metadata(path: &Path, operation: &str) -> Result<(), Error> {
    assert!(!operation.is_empty(), "operation label must not be empty");
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| Error::Store(format!("{operation} cannot inspect '{}': {error}", path.display())))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(Error::Store(format!("{operation} root must not be a symlink: '{}'", path.display())));
    }
    if !file_type.is_file() && !file_type.is_dir() {
        return Err(Error::Store(format!(
            "{operation} root must be a regular file or directory: '{}'",
            path.display()
        )));
    }
    assert!(file_type.is_file() || file_type.is_dir());
    Ok(())
}

async fn persist_or_verify_added_path(handle: &StoreHandle, input: &PersistAddedPath<'_>) -> Result<bool, Error> {
    let existing = handle.pathinfo_service().get(*input.store_path.digest()).await.map_err(|error| {
        Error::PathInfoService(format!("checking existing PathInfo for '{}': {error}", input.store_path))
    })?;
    if let Some(existing) = existing {
        let matches = existing.store_path == *input.store_path
            && existing.node == *input.node
            && existing.nar_size == input.summary.nar_size
            && existing.nar_sha256 == input.summary.nar_sha256;
        if !matches {
            return Err(Error::Store(format!(
                "existing PathInfo for '{}' conflicts with ingested NAR content",
                input.store_path
            )));
        }
        return Ok(true);
    }

    let path_info = build_path_info(PathInfoBuild {
        store_path: input.store_path.clone(),
        node: input.node.clone(),
        references: Vec::new(),
        summary: input.summary,
        ca: Some(input.ca.clone()),
        signing_key: input.signing_key,
        store_dir: handle.store_dir(),
    });
    handle
        .pathinfo_service()
        .put(path_info)
        .await
        .map_err(|error| Error::PathInfoService(format!("persisting PathInfo for '{}': {error}", input.store_path)))?;
    Ok(false)
}

fn build_path_info(input: PathInfoBuild<'_>) -> PathInfo {
    assert!(input.summary.nar_size > 0, "NAR size must be positive");
    assert!(input.store_dir.starts_with('/'), "store prefix must be absolute");
    let mut signatures = Vec::new();
    if let Some(key) = input.signing_key {
        let store_path_ref = input.store_path.as_ref();
        let ref_slices = input.references.iter().map(StorePath::as_ref).collect::<Vec<_>>();
        let fingerprint = fingerprint_with_store_dir(
            &store_path_ref,
            &input.summary.nar_sha256,
            input.summary.nar_size,
            ref_slices.iter(),
            input.store_dir,
        );
        signatures.push(key.sign(fingerprint.as_bytes()).to_owned());
    }
    PathInfo {
        store_path: input.store_path,
        node: input.node,
        references: input.references,
        nar_size: input.summary.nar_size,
        nar_sha256: input.summary.nar_sha256,
        signatures,
        deriver: None,
        ca: input.ca,
    }
}

async fn maybe_materialize_added_path(
    explicit_export: bool,
    request: &MaterializeRequest<'_>,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
) -> Result<bool, Error> {
    if explicit_export {
        fs::create_dir_all(request.output_dir).map_err(|error| {
            Error::Export(format!("creating export store dir '{}': {error}", request.output_dir.display()))
        })?;
        materialize_node_atomically(request, blob_service, directory_service).await?;
        return Ok(true);
    }
    if dir_is_writable(request.output_dir) {
        materialize_node_atomically(request, blob_service, directory_service).await?;
        return Ok(true);
    }
    Ok(false)
}

async fn materialize_node_atomically(
    request: &MaterializeRequest<'_>,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
) -> Result<PathBuf, Error> {
    assert!(request.output_dir.is_absolute(), "output_dir must be absolute");
    assert!(request.expected_nar_size > 0, "expected NAR size must be positive");

    let basename = request.store_path.to_string();
    let dest = request.output_dir.join(&basename);
    if fs::symlink_metadata(&dest).is_ok() {
        verify_existing_materialization(&dest, request.expected_nar_size, request.expected_nar_sha256).await?;
        return Ok(dest);
    }

    let seq = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let staging_name = format!(".{basename}.mantle-tmp-{}-{seq}", std::process::id());
    let staging_path = request.output_dir.join(staging_name);
    let staging_str = staging_path
        .to_str()
        .ok_or_else(|| Error::Export(format!("non-UTF-8 staging path '{}'", staging_path.display())))?;

    if let Err(error) = export_castore_to_disk(request.node, staging_str, &blob_service, &directory_service).await {
        let _ = remove_staging_path(&staging_path);
        return Err(Error::Export(format!("staging '{}' for export: {error}", dest.display())));
    }

    match fs::rename(&staging_path, &dest) {
        Ok(()) => Ok(dest),
        Err(rename_error) => {
            let _ = remove_staging_path(&staging_path);
            if fs::symlink_metadata(&dest).is_ok()
                && verify_existing_materialization(&dest, request.expected_nar_size, request.expected_nar_sha256)
                    .await
                    .is_ok()
            {
                return Ok(dest);
            }
            Err(Error::Export(format!(
                "atomically renaming staged export '{}' to '{}': {rename_error}",
                staging_path.display(),
                dest.display()
            )))
        }
    }
}

async fn verify_existing_materialization(
    dest: &Path,
    expected_nar_size: u64,
    expected_nar_sha256: &[u8; SHA256_DIGEST_BYTES],
) -> Result<(), Error> {
    validate_ingest_root_metadata(dest, "materialize-verify")?;
    let blob_service = Arc::new(MemoryBlobService::default());
    let directory_service = Arc::new(
        RedbDirectoryService::new_temporary("mantle-materialize-verify".to_string(), RedbDirectoryServiceConfig {
            path: None,
            cache_size: None,
            read_only: false,
        })
        .map_err(|error| Error::Export(format!("creating verification directory service: {error}")))?,
    );
    let observed_node = ingest_path::<_, _, _, &[u8]>(blob_service.clone(), directory_service.clone(), dest, None)
        .await
        .map_err(|error| Error::Export(format!("inspecting existing export '{}': {error}", dest.display())))?;
    let observed = calculate_nar_digests(&observed_node, blob_service, directory_service).await?;
    if observed.nar_size != expected_nar_size || observed.nar_sha256 != *expected_nar_sha256 {
        return Err(Error::Export(format!(
            "existing materialized path '{}' differs from expected NAR content",
            dest.display()
        )));
    }
    Ok(())
}

fn remove_staging_path(root: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(root)?;
    if !meta.file_type().is_dir() {
        return fs::remove_file(root);
    }
    make_tree_writable_bounded(root)?;
    fs::remove_dir_all(root)
}

fn make_tree_writable_bounded(root: &Path) -> io::Result<()> {
    let mut stack = vec![root.to_path_buf()];
    let mut visited: u32 = 0;
    while let Some(path) = stack.pop() {
        visited = visited.saturating_add(1);
        if visited > MAX_STAGING_CLEANUP_NODES {
            return Err(io::Error::other("staging cleanup exceeded node bound"));
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let _ = crate::export::ensure_owner_writable(&path);
        if meta.file_type().is_dir()
            && let Ok(entries) = fs::read_dir(&path)
        {
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

fn index_store_entries(canonical_store_root: &Path) -> Result<StoreHashIndex, Error> {
    assert!(canonical_store_root.is_absolute(), "canonical store root must be absolute");
    let read_dir = fs::read_dir(canonical_store_root).map_err(|error| {
        Error::Store(format!(
            "reading store directory '{}' for reference index: {error}",
            canonical_store_root.display()
        ))
    })?;
    let mut index = StoreHashIndex::new();
    let mut scanned: usize = 0;
    for entry_result in read_dir {
        scanned = scanned.saturating_add(1);
        if scanned > MAX_STORE_INDEX_ENTRIES {
            return Err(Error::Store(format!(
                "store directory '{}' exceeds reference index limit {MAX_STORE_INDEX_ENTRIES}",
                canonical_store_root.display()
            )));
        }
        let Ok(entry) = entry_result else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || (!file_type.is_file() && !file_type.is_dir()) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(store_path) = StorePath::<String>::from_bytes(name_str.as_bytes()) else {
            continue;
        };
        if validate_nix_store_name(store_path.name()).is_err() {
            continue;
        }
        let Ok(hash_key): Result<[u8; ENCODED_DIGEST_SIZE], _> = name_str.as_bytes()[..ENCODED_DIGEST_SIZE].try_into()
        else {
            continue;
        };
        insert_store_hash_entry(&mut index, hash_key, store_path);
    }
    assert!(index.len() <= MAX_STORE_INDEX_ENTRIES);
    Ok(index)
}

fn insert_store_hash_entry(
    index: &mut StoreHashIndex,
    hash_key: [u8; ENCODED_DIGEST_SIZE],
    candidate: StorePath<String>,
) {
    match index.get_mut(&hash_key) {
        None => {
            index.insert(hash_key, StoreHashIndexEntry::Unique(candidate));
        }
        Some(existing_slot) => match existing_slot {
            StoreHashIndexEntry::Ambiguous => {}
            StoreHashIndexEntry::Unique(existing) => {
                if is_nix_companion_name(existing.name(), candidate.name()) {
                    // Keep the real store path over its `.lock`/`.chroot` companion.
                } else if is_nix_companion_name(candidate.name(), existing.name()) {
                    *existing = candidate;
                } else {
                    *existing_slot = StoreHashIndexEntry::Ambiguous;
                }
            }
        },
    }
}

fn is_nix_companion_name(base_name: &str, companion_name: &str) -> bool {
    let Some(suffix) = companion_name.strip_prefix(base_name) else {
        return false;
    };
    suffix == ".lock" || suffix == ".chroot"
}

async fn scan_node_store_references(
    root: &Node,
    store_index: &StoreHashIndex,
    blob_service: &Arc<dyn BlobService>,
    directory_service: &Arc<dyn DirectoryService>,
) -> Result<Vec<StorePath<String>>, Error> {
    let ctx = RefScanContext {
        store_index,
        blob_service,
        directory_service,
    };
    let mut state = RefScanState {
        found: BTreeSet::new(),
        total_bytes: 0,
    };
    let mut stack = vec![(root.clone(), 0_u32)];
    let mut visited: u32 = 0;

    while let Some((node, depth)) = stack.pop() {
        visited = visited.saturating_add(1);
        if visited > MAX_ADOPT_SCAN_NODES || depth > MAX_ADOPT_SCAN_DEPTH {
            return Err(Error::Store("adopt reference scan exceeded node or depth bound".to_string()));
        }
        match node {
            Node::Directory { digest, .. } => {
                let directory = ctx
                    .directory_service
                    .get(&digest)
                    .await
                    .map_err(|error| Error::DirectoryService(format!("reading adopt scan directory: {error}")))?
                    .ok_or_else(|| Error::DirectoryService("missing adopt scan directory".to_string()))?;
                for (_name, child) in directory.nodes() {
                    stack.push((child.clone(), depth.saturating_add(1)));
                }
            }
            Node::Symlink { target } => {
                scan_bytes_for_store_hashes(target.as_ref(), ctx.store_index, &mut state.found)?;
            }
            Node::File { digest, .. } => {
                scan_blob_for_store_hashes(&digest, &ctx, &mut state).await?;
            }
        }
    }

    let mut parsed = Vec::with_capacity(state.found.len());
    for base in state.found {
        let store_path = StorePath::<String>::from_bytes(base.as_bytes())
            .map_err(|error| Error::Store(format!("scanned reference '{base}' failed parse: {error}")))?;
        parsed.push(store_path);
    }
    assert!(parsed.len() <= MAX_ADOPT_REFERENCES);
    Ok(parsed)
}

async fn scan_blob_for_store_hashes(
    digest: &snix_castore::B3Digest,
    ctx: &RefScanContext<'_>,
    state: &mut RefScanState,
) -> Result<(), Error> {
    assert!(state.total_bytes <= MAX_ADOPT_SCAN_BYTES, "scan byte total within bound");
    if ctx.store_index.is_empty() {
        return Ok(());
    }

    let mut reader = ctx
        .blob_service
        .open_read(digest)
        .await
        .map_err(|error| Error::BlobService(format!("opening blob for reference scan: {error}")))?
        .ok_or_else(|| Error::BlobService("missing blob during reference scan".to_string()))?;

    let overlap_bytes = ENCODED_DIGEST_SIZE.saturating_sub(1);
    let mut buffer = vec![0_u8; SCAN_READ_BUFFER_BYTES];
    let mut window = Vec::with_capacity(SCAN_READ_BUFFER_BYTES.saturating_add(overlap_bytes));

    let max_reads = MAX_ADOPT_SCAN_BYTES.saturating_sub(state.total_bytes).saturating_add(1);
    for _ in 0..max_reads {
        let read_count = reader
            .read(&mut buffer)
            .await
            .map_err(|error| Error::BlobService(format!("reading blob for reference scan: {error}")))?;
        if read_count == 0 {
            return Ok(());
        }
        let chunk_bytes =
            u64::try_from(read_count).map_err(|_| Error::Store("reference scan read count exceeds u64".to_string()))?;
        state.total_bytes = state.total_bytes.saturating_add(chunk_bytes);
        if state.total_bytes > MAX_ADOPT_SCAN_BYTES {
            return Err(Error::Store("adopt reference scan exceeded scanned-byte bound".to_string()));
        }
        window.extend_from_slice(&buffer[..read_count]);
        scan_bytes_for_store_hashes(&window, ctx.store_index, &mut state.found)?;
        let keep_start = window.len().saturating_sub(overlap_bytes);
        let keep_len = window.len().saturating_sub(keep_start);
        window.copy_within(keep_start.., 0);
        window.truncate(keep_len);
    }
    Err(Error::Store("adopt reference scan exceeded read bound".to_string()))
}

fn scan_bytes_for_store_hashes(
    haystack: &[u8],
    store_index: &StoreHashIndex,
    out: &mut BTreeSet<String>,
) -> Result<(), Error> {
    if store_index.is_empty() || haystack.len() < ENCODED_DIGEST_SIZE {
        return Ok(());
    }
    let mut run_len: usize = 0;
    for (pos, &byte) in haystack.iter().enumerate() {
        if !is_nixbase32_byte(byte) {
            run_len = 0;
            continue;
        }
        run_len = run_len.saturating_add(1);
        if run_len < ENCODED_DIGEST_SIZE {
            continue;
        }
        let start = pos.saturating_add(1).saturating_sub(ENCODED_DIGEST_SIZE);
        let candidate: [u8; ENCODED_DIGEST_SIZE] = haystack[start..=pos]
            .try_into()
            .map_err(|_| Error::Store("internal nixbase32 slice length mismatch".to_string()))?;
        let Some(entry) = store_index.get(&candidate) else {
            continue;
        };
        match entry {
            StoreHashIndexEntry::Unique(store_path) => {
                let key = store_path.to_string();
                if !out.contains(&key) && out.len() >= MAX_ADOPT_REFERENCES {
                    return Err(Error::Store(format!("adopted path references exceed limit {MAX_ADOPT_REFERENCES}")));
                }
                out.insert(key);
            }
            StoreHashIndexEntry::Ambiguous => {
                let hash_str = std::str::from_utf8(&candidate).unwrap_or("<non-utf8>");
                return Err(Error::Store(format!("ambiguous store entries under store prefix for hash '{hash_str}'")));
            }
        }
    }
    Ok(())
}

fn validate_store_prefix(store_dir: &str) -> Result<(), Error> {
    if store_dir.is_empty() || !store_dir.starts_with('/') || store_dir.ends_with('/') {
        return Err(Error::Store(format!(
            "store prefix must be absolute, non-empty, and without a trailing slash: '{store_dir}'"
        )));
    }
    Ok(())
}

fn format_reference_type(prefix: &str, references: &[String]) -> String {
    let mut value = prefix.to_string();
    for reference in references {
        value.push(':');
        value.push_str(reference);
    }
    value
}

fn fixed_out_sha256(prefix: &str, hash: &NixHash) -> [u8; SHA256_DIGEST_BYTES] {
    let fingerprint = format!("{prefix}:{}:", hash.to_nix_lowerhex_string());
    sha2::Sha256::digest(fingerprint.as_bytes()).into()
}

const fn is_valid_nix_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

const fn is_nixbase32_byte(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'z') && !matches!(byte, b'e' | b'o' | b't' | b'u')
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;

    async fn open_test_store(root: &Path, store_dir: &str, output_dir: PathBuf) -> StoreHandle {
        StoreHandle::open(StoreConfig {
            source_admission: None,
            backend: StoreBackend::Snix,
            state_dir: root.join("state"),
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: store_dir.to_string(),
            base_state_dirs: Vec::new(),
        })
        .await
        .expect("open test store")
    }

    #[test]
    fn validates_nix_store_names_and_rejects_traversal() {
        assert!(validate_nix_store_name("hello-1.2.3_foo+bar=baz?1").is_ok());
        assert!(validate_nix_store_name(".hidden").is_ok());
        assert!(validate_nix_store_name("").is_err());
        assert!(validate_nix_store_name(".").is_err());
        assert!(validate_nix_store_name("..").is_err());
        assert!(validate_nix_store_name("bad/name").is_err());
        assert!(validate_nix_store_name("bad name").is_err());
        assert!(validate_nix_store_name(&"a".repeat(MAX_NIX_STORE_NAME_BYTES + 1)).is_err());

        assert!(validate_source_path_no_traversal(Path::new("/tmp/safe/file.txt")).is_ok());
        assert!(validate_source_path_no_traversal(Path::new("")).is_err());
        assert!(validate_source_path_no_traversal(Path::new("/tmp/safe/../escape")).is_err());
        assert!(validate_source_path_no_traversal(Path::new("../escape")).is_err());
    }

    #[tokio::test]
    async fn add_path_matches_nix_store_add_path_for_file_and_directory_tree() {
        let temp = tempfile::tempdir().expect("tempdir");
        let output_dir = temp.path().join("nix-store");
        let store = open_test_store(temp.path(), "/nix/store", output_dir.clone()).await;

        // 1. Single regular file parity (matches known Nix vector AND live `nix` if present).
        let file_path = temp.path().join("greeting.txt");
        fs::write(&file_path, b"hello world\n").expect("write greeting");
        let file_res = add_path_to_store(&store, &AddPathRequest {
            source_path: &file_path,
            name: "greeting.txt",
            export: true,
            signing_key: None,
        })
        .await
        .expect("add file");
        assert_eq!(file_res.store_path, "/nix/store/ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt");
        assert_eq!(file_res.nar_hash, "sha256-NMo6xjCU0dV1H3QRAWkqePle7fEHRLCIEp/DJN/Q9gM=");
        assert!(file_res.ca.starts_with("fixed:r:sha256:"));
        assert_eq!(file_res.blake3.len(), 64);
        assert!(file_res.exported);
        assert!(!file_res.already_present);
        assert!(output_dir.join("ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt").is_file());

        // Re-adding the same path is idempotent.
        let file_res_again = add_path_to_store(&store, &AddPathRequest {
            source_path: &file_path,
            name: "greeting.txt",
            export: true,
            signing_key: None,
        })
        .await
        .expect("idempotent add file");
        assert_eq!(file_res_again.store_path, file_res.store_path);
        assert!(file_res_again.already_present);
        assert!(file_res_again.exported);

        // 2. Directory tree with nested files, an executable script, and an internal symlink.
        let tree_dir = temp.path().join("sample-tree");
        fs::create_dir_all(tree_dir.join("bin")).expect("mkdir bin");
        fs::create_dir_all(tree_dir.join("share")).expect("mkdir share");
        fs::write(tree_dir.join("share/data.txt"), b"mantle zero-nix tree\n").expect("write data");
        let tool_path = tree_dir.join("bin/tool");
        fs::write(&tool_path, b"#!/bin/sh\necho ok\n").expect("write tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool_path, fs::Permissions::from_mode(0o755)).expect("chmod tool");
            std::os::unix::fs::symlink("../share/data.txt", tree_dir.join("bin/data-link"))
                .expect("create internal symlink");
        }
        let tree_res = add_path_to_store(&store, &AddPathRequest {
            source_path: &tree_dir,
            name: "sample-tree-1.0",
            export: true,
            signing_key: None,
        })
        .await
        .expect("add tree");
        assert!(tree_res.store_path.starts_with("/nix/store/"));
        assert!(tree_res.store_path.ends_with("-sample-tree-1.0"));
        assert!(tree_res.exported);
        assert!(!tree_res.already_present);
        let exported_tree = output_dir.join(tree_res.store_path.strip_prefix("/nix/store/").expect("store prefix"));
        assert_eq!(
            fs::read(exported_tree.join("share/data.txt")).expect("read exported tree file"),
            b"mantle zero-nix tree\n"
        );

        // If `nix` is installed on the host, assert byte-for-byte parity with `nix store add-path
        // --dry-run`.
        if let Ok(output) = Command::new("nix")
            .args(["store", "add-path", "--dry-run", "--name", "sample-tree-1.0"])
            .arg(&tree_dir)
            .output()
            && output.status.success()
        {
            let nix_store_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            assert_eq!(tree_res.store_path, nix_store_path, "directory tree store path must match nix byte-for-byte");
        }
        if let Ok(output) =
            Command::new("nix").args(["hash", "path", "--type", "sha256", "--sri"]).arg(&tree_dir).output()
            && output.status.success()
        {
            let nix_sri = String::from_utf8_lossy(&output.stdout).trim().to_string();
            assert_eq!(tree_res.nar_hash, nix_sri, "directory tree NAR SRI hash must match nix byte-for-byte");
        }
    }

    #[tokio::test]
    async fn add_path_rejects_invalid_name_traversal_and_root_symlink() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = open_test_store(temp.path(), "/nix/store", temp.path().join("store")).await;
        let real_file = temp.path().join("real.txt");
        fs::write(&real_file, b"content").expect("write real file");

        let bad_name = add_path_to_store(&store, &AddPathRequest {
            source_path: &real_file,
            name: "../escape",
            export: false,
            signing_key: None,
        })
        .await
        .expect_err("invalid name must fail");
        assert!(bad_name.to_string().contains("invalid Nix store name"));

        let traversal = add_path_to_store(&store, &AddPathRequest {
            source_path: &temp.path().join("sub/../real.txt"),
            name: "real.txt",
            export: false,
            signing_key: None,
        })
        .await
        .expect_err("traversal source path must fail");
        assert!(traversal.to_string().contains("traversal"));

        #[cfg(unix)]
        {
            let symlink_path = temp.path().join("root-link");
            std::os::unix::fs::symlink(&real_file, &symlink_path).expect("create root symlink");
            let sym_err = add_path_to_store(&store, &AddPathRequest {
                source_path: &symlink_path,
                name: "root-link",
                export: false,
                signing_key: None,
            })
            .await
            .expect_err("root symlink must fail");
            assert!(sym_err.to_string().contains("must not be a symlink"));
        }
    }

    #[tokio::test]
    async fn adopt_ingests_scans_references_skips_idempotently_and_rejects_unsafe_paths() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_store_dir = temp.path().join("store");
        fs::create_dir_all(&fake_store_dir).expect("create fake store");
        let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
        let store = open_test_store(temp.path(), &store_prefix, fake_store_dir.clone()).await;

        let dep_base = "00000000000000000000000000000001-dep-lib";
        let dep_path = fake_store_dir.join(dep_base);
        fs::write(&dep_path, b"dependency bytes\n").expect("write dep");

        let app_base = "00000000000000000000000000000002-app-bin";
        let app_dir = fake_store_dir.join(app_base);
        fs::create_dir_all(app_dir.join("bin")).expect("mkdir app bin");
        let ref_payload = format!("#!{store_prefix}/{dep_base}/bin/sh\necho hi\n");
        fs::write(app_dir.join("bin/run"), ref_payload.as_bytes()).expect("write app script");

        let dep_str = format!("{store_prefix}/{dep_base}");
        let app_str = format!("{store_prefix}/{app_base}");

        let first = adopt_store_paths(&store, &[dep_str.clone(), app_str.clone()], None).await.expect("first adopt");
        assert_eq!(first.adopted, 2);
        assert_eq!(first.skipped, 0);
        assert_eq!(first.paths[0].status, AdoptPathStatus::Adopted);
        assert_eq!(first.paths[1].status, AdoptPathStatus::Adopted);
        assert!(first.paths[1].blake3.as_deref().is_some_and(|hex| hex.len() == 64));
        assert_eq!(first.paths[1].references, vec![dep_str.clone()]);

        // Verify persisted PathInfo in pathinfo.redb carries scanned references.
        let app_sp = StorePath::<String>::from_bytes(app_base.as_bytes()).expect("parse app sp");
        let stored_pi = store.pathinfo_service().get(*app_sp.digest()).await.expect("get pi").expect("app pi present");
        assert_eq!(stored_pi.references.len(), 1);
        assert_eq!(stored_pi.references[0].to_string(), dep_base);

        // Second adopt skips already-present paths idempotently.
        let second = adopt_store_paths(&store, &[dep_str.clone(), app_str.clone()], None)
            .await
            .expect("idempotent adopt");
        assert_eq!(second.adopted, 0);
        assert_eq!(second.skipped, 2);
        assert_eq!(second.paths[0].status, AdoptPathStatus::Skipped);
        assert_eq!(second.paths[1].status, AdoptPathStatus::Skipped);
        assert_eq!(second.paths[1].references, vec![dep_str.clone()]);

        // Reject path outside store prefix.
        let outside = temp.path().join("outside-file");
        fs::write(&outside, b"nope").expect("write outside");
        assert!(adopt_store_paths(&store, &[outside.to_string_lossy().into_owned()], None).await.is_err());

        // Reject `..` traversal.
        let traversal = format!("{store_prefix}/../store/{dep_base}");
        assert!(adopt_store_paths(&store, &[traversal], None).await.is_err());

        // Reject root symlink inside store prefix.
        #[cfg(unix)]
        {
            let sym_base = "00000000000000000000000000000003-evil-link";
            let sym_path = fake_store_dir.join(sym_base);
            std::os::unix::fs::symlink(&outside, &sym_path).expect("create evil symlink");
            let sym_err = adopt_store_paths(&store, &[format!("{store_prefix}/{sym_base}")], None)
                .await
                .expect_err("root symlink in store must be rejected");
            assert!(sym_err.to_string().contains("must not be a symlink"));
        }
    }

    #[test]
    fn hash_reference_scanner_handles_packed_literals_hash_only_and_drops_nonexistent() {
        let mut index = StoreHashIndex::new();
        let libdep = StorePath::<String>::from_bytes(b"0000000000000000000000000000000a-libdep").unwrap();
        let onlyhash = StorePath::<String>::from_bytes(b"0000000000000000000000000000000c-onlyhash").unwrap();
        let libdep_lock = StorePath::<String>::from_bytes(b"0000000000000000000000000000000a-libdep.lock").unwrap();
        insert_store_hash_entry(&mut index, *b"0000000000000000000000000000000a", libdep);
        insert_store_hash_entry(&mut index, *b"0000000000000000000000000000000a", libdep_lock);
        insert_store_hash_entry(&mut index, *b"0000000000000000000000000000000c", onlyhash);

        let payload = concat!(
            "packed-rodata:/nix/store/0000000000000000000000000000000a-libdepzRustPackedLiteral",
            " and hash-only 0000000000000000000000000000000c",
            " and nonexistent 0000000000000000000000000000000f-ghost",
            " and no-delim:abc0000000000000000000000000000000cXYZ"
        );
        let mut out = BTreeSet::new();
        scan_bytes_for_store_hashes(payload.as_bytes(), &index, &mut out).expect("scan hashes");
        assert_eq!(out.into_iter().collect::<Vec<_>>(), vec![
            "0000000000000000000000000000000a-libdep".to_string(),
            "0000000000000000000000000000000c-onlyhash".to_string(),
        ]);
    }

    #[tokio::test]
    async fn adopt_resolves_packed_literal_hash_only_self_ref_chunk_split_and_drops_missing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_store_dir = temp.path().join("store");
        fs::create_dir_all(&fake_store_dir).expect("create fake store");
        let store_prefix = fake_store_dir.to_str().expect("utf8 store prefix").to_string();
        let store = open_test_store(temp.path(), &store_prefix, fake_store_dir.clone()).await;

        let dep_hash = "0000000000000000000000000000000a";
        let only_hash = "0000000000000000000000000000000c";
        let split_hash = "0000000000000000000000000000000d";
        let app_hash = "0000000000000000000000000000000b";
        let ghost_hash = "0000000000000000000000000000000f";

        let dep_base = format!("{dep_hash}-libdep");
        let only_base = format!("{only_hash}-onlyhash");
        let split_base = format!("{split_hash}-chunksplit");
        let app_base = format!("{app_hash}-myapp");

        fs::write(fake_store_dir.join(&dep_base), b"libdep").expect("write libdep");
        // Companion Nix `.lock` file must NOT clobber or make `libdep` ambiguous.
        fs::write(fake_store_dir.join(format!("{dep_base}.lock")), b"").expect("write lock");
        fs::write(fake_store_dir.join(&only_base), b"onlyhash").expect("write onlyhash");
        fs::write(fake_store_dir.join(&split_base), b"chunksplit").expect("write chunksplit");

        let app_dir = fake_store_dir.join(&app_base);
        fs::create_dir_all(&app_dir).expect("mkdir app");
        let packed_data = format!(
            "{store_prefix}/{dep_base}zRustPackedLiteral and hash-only {only_hash} and self {app_hash} and missing {ghost_hash}-ghost"
        );
        fs::write(app_dir.join("data"), packed_data.as_bytes()).expect("write packed data");

        // Place `split_hash` straddling the 64 KiB read buffer boundary (16 bytes + 16 bytes).
        let mut big = vec![b'X'; SCAN_READ_BUFFER_BYTES - 16];
        big.extend_from_slice(split_hash.as_bytes());
        big.extend_from_slice(b"trailing");
        fs::write(app_dir.join("big.bin"), &big).expect("write big.bin");

        let report =
            adopt_store_paths(&store, &[format!("{store_prefix}/{app_base}")], None).await.expect("adopt myapp");
        assert_eq!(report.adopted, 1);
        assert_eq!(report.paths[0].references, vec![
            format!("{store_prefix}/{dep_base}"),
            format!("{store_prefix}/{app_base}"),
            format!("{store_prefix}/{only_base}"),
            format!("{store_prefix}/{split_base}"),
        ]);
    }

    #[tokio::test]
    async fn add_path_handles_non_writable_store_without_export_and_detects_corrupted_materialization() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nonexistent_store = temp.path().join("nonexistent-store");
        let store = open_test_store(temp.path(), "/nix/store", nonexistent_store.clone()).await;

        let file_path = temp.path().join("hello.txt");
        fs::write(&file_path, b"hello world\n").expect("write file");

        // Without --export, a non-existent/non-writable store dir skips disk export cleanly.
        let res = add_path_to_store(&store, &AddPathRequest {
            source_path: &file_path,
            name: "greeting.txt",
            export: false,
            signing_key: None,
        })
        .await
        .expect("add-path without export must succeed");
        assert!(!res.exported);
        assert!(!nonexistent_store.exists());

        // Strict JSON wire format has exactly the 5 canonical keys.
        let json: serde_json::Value = serde_json::to_value(&res).expect("serialize AddPathResult");
        let obj = json.as_object().expect("JSON object");
        assert_eq!(obj.len(), 5);
        assert!(obj.contains_key("store_path"));
        assert!(obj.contains_key("nar_hash"));
        assert!(obj.contains_key("nar_size"));
        assert!(obj.contains_key("blake3"));
        assert!(obj.contains_key("ca"));

        // Corrupt an existing materialized file at destination -> --export must fail closed.
        fs::create_dir_all(&nonexistent_store).expect("create store dir");
        fs::write(nonexistent_store.join("ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt"), b"tampered")
            .expect("write tampered export");
        let err = add_path_to_store(&store, &AddPathRequest {
            source_path: &file_path,
            name: "greeting.txt",
            export: true,
            signing_key: None,
        })
        .await
        .expect_err("tampered existing export must fail closed");
        assert!(err.to_string().contains("differs from expected NAR content"));
    }
}
