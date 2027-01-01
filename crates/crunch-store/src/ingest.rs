#![forbid(unsafe_code)]
//! Pure-Rust, fail-closed path ingestion (`add-path`) and materialized store adoption (`adopt`).
//!
//! Computes canonical Nix NAR digests (SHA-256, BLAKE3, size) and exact Nix-compatible
//! fixed-output content-addressed store paths without invoking any `nix` binary.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use crunch_attestation_core::fleet_seal_gate::FleetCaImplCertInputs;
use crunch_attestation_core::fleet_seal_gate::NPKG_MAGIC_V1;
use crunch_attestation_core::fleet_seal_gate::NPKG_MAGIC_V2;
use crunch_attestation_core::fleet_seal_gate::NPKG_MAGIC_V3;
use crunch_attestation_core::fleet_seal_gate::NPKG_MAX_FILE_BYTES;
use crunch_attestation_core::fleet_seal_gate::NpkgV3EnvelopeSummary;
use crunch_attestation_core::fleet_seal_gate::SEAL_BLAKE3_LEN;
use crunch_attestation_core::fleet_seal_gate::SealRejectReason;
use crunch_attestation_core::fleet_seal_gate::UNPKG_MAGIC;
use crunch_attestation_core::fleet_seal_gate::classify_generation_seal_symlink;
use crunch_attestation_core::fleet_seal_gate::compute_fleet_ca_impl_cert_v1;
use crunch_attestation_core::fleet_seal_gate::compute_fleet_tcb_impl_cert_v1;
use crunch_attestation_core::fleet_seal_gate::ct_eq_32;
use crunch_attestation_core::fleet_seal_gate::verify_npkg_v3_ca_envelope;
use data_encoding::HEXLOWER;
use digest::Digest;
use futures::StreamExt;
use mantle_store_contract::Blake3Hex;
use nix_compat::nar::writer::sync as nar_sync;
use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::fingerprint_with_store_dir;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::DIGEST_SIZE;
use nix_compat::store_path::ENCODED_DIGEST_SIZE;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::compress_hash;
use serde::Deserialize;
use serde::Serialize;
use snix_castore::B3Digest;
use snix_castore::Directory;
use snix_castore::Node;
use snix_castore::PathComponent;
use snix_castore::SymlinkTarget;
use snix_castore::blobservice::BlobService;
use snix_castore::blobservice::MemoryBlobService;
use snix_castore::directoryservice::DirectoryService;
use snix_castore::directoryservice::RedbDirectoryService;
use snix_castore::directoryservice::RedbDirectoryServiceConfig;
use snix_castore::import::fs::ingest_path;
use snix_store::nar::write_nar;
use snix_store::path_info::PathInfo;
use snix_store::utils::AsyncIoBridge;
use tokio::io::AsyncWriteExt;
use tracing::Instrument as _;

use crate::Error;
use crate::StoreHandle;
use crate::export::export_castore_to_disk;
use crate::nix_grpc_server::dir_is_writable;
use crate::static_elf_gate::Elf64TargetArch;
use crate::static_elf_gate::verify_elf_arch_staged_path;
use crate::static_elf_gate::verify_static_elf64_staged_path;
use crate::store_backed_blobs::ImmutableStatStamp;
use crate::store_backed_blobs::StoreBackedBlobRecord;
use crate::store_backed_blobs::store_backed_relative_path;

/// Maximum byte length of a Nix store path name (`<hash>-<name>`).
pub const MAX_NIX_STORE_NAME_BYTES: usize = 211;
/// Maximum serialized NAR size admitted during ingestion or adoption (16 GiB).
pub const MAX_INGEST_NAR_BYTES: u64 = 17_179_869_184;
/// Maximum number of explicit paths accepted by one `store adopt` call.
pub const MAX_ADOPT_PATHS: usize = 16_384;
/// Maximum total store paths admitted during one `store adopt --closure` traversal.
pub const MAX_ADOPT_CLOSURE_PATHS: usize = 65_536;
/// Maximum transitive closure wavefront iterations during `store adopt --closure`.
const MAX_ADOPT_CLOSURE_WAVES: usize = 4_096;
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
/// Canonical filename of the Fleet Security TCB pin manifest.
pub const FLEET_TCB_PINS_FILENAME: &str = "fleet-tcb-pins.json";
/// Canonical `schema` tag required in `fleet-tcb-pins.json`.
pub const FLEET_TCB_MANIFEST_SCHEMA: &str = "noble-fleet-tcb-npkg-v3-manifest/v1";
/// Machine-readable JSON report schema emitted by `mantle store verify-tcb --json`.
pub const VERIFY_TCB_REPORT_SCHEMA: &str = "mantle.store.verify-tcb.v1";
/// The 4 canonical Fleet Security TCB `.npkg` v3 bundle filenames.
pub const REQUIRED_FLEET_TCB_BUNDLES: [&str; 4] = [
    "fleet-crypto-tcb.npkg",
    "fleet-gatekeeper-compositor-tcb.npkg",
    "fleet-storage-sqlite-tcb.npkg",
    "fleet-decision-antilockout-tcb.npkg",
];
/// Dual-architecture ISA requirement for Fleet Security TCB bundles.
pub const REQUIRED_FLEET_TCB_ISAS: [&str; 2] = ["x86_64", "aarch64"];
/// Maximum permitted size of `fleet-tcb-pins.json` in bytes (1 MiB).
pub const MAX_FLEET_TCB_MANIFEST_BYTES: usize = 1024 * 1024;

const DEV_CI_LMS_PUBKEY_BLAKE3_HEX: &str = "68b037bd70adb2f75b65676800f5b6b3623852fc8398415276368cce70f54ad8";
const SCAN_READ_BUFFER_BYTES: usize = 65_536;
const MAX_STAGING_CLEANUP_NODES: u32 = 200_000;
const SHA256_DIGEST_BYTES: usize = 32;
const BLAKE3_DIGEST_BYTES: usize = 32;
const ADOPT_MAX_WORKERS: usize = 16;
const ADOPT_BLOB_UPLOAD_CONCURRENCY: usize = 8;
const ADOPT_INLINE_BLOB_MAX_BYTES: u64 = 256 * 1024;
const ADOPT_INLINE_BUDGET_PER_PATH_BYTES: u64 = 4 * 1024 * 1024;
const NIXBASE32_PREFIX_FILTER_WORDS: usize = 512;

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
    pub assert_static_elf64: bool,
    pub verify_elf_arch: Option<Elf64TargetArch>,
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
    pub blake3: Blake3Hex,
    pub ca: String,
    #[serde(skip_serializing)]
    pub exported: bool,
    #[serde(skip_serializing)]
    pub already_present: bool,
}

/// Mode controlling how `adopt_store_paths_with_options` handles file payloads.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdoptBlobMode {
    /// Default mode: upload deduplicated file blobs into `<state-dir>/blobs`.
    #[default]
    CopyBlobs,
    /// Zero-copy store-backed mode: write 0 blob copies into `<state-dir>/blobs`,
    /// recording exact `PathInfo`, castore directory metadata, and a compact
    /// store-backed blob index pointing directly at the immutable on-disk files
    /// under `<store-prefix>`.
    ZeroCopy,
}

/// Options controlling `adopt_store_paths_with_options`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AdoptOptions {
    pub blob_mode: AdoptBlobMode,
    /// Recursively discover and adopt all transitive store references under
    /// `<store-prefix>` in parallel and commit in one atomic redb transaction.
    pub closure: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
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
    pub blake3: Option<Blake3Hex>,
    pub references: Vec<String>,
    #[serde(skip_serializing)]
    pub already_present: bool,
}

/// Structured summary returned by `adopt_store_paths`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AdoptReport {
    pub store_prefix: String,
    pub adopted: u64,
    pub skipped: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub skipped_already_present_count: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub zero_copy: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub closure: bool,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub store_backed_blobs_registered: u64,
    pub paths: Vec<AdoptPathEntry>,
}

/// Verified structural and cryptographic summary of one Fleet Security TCB `.npkg` v3 bundle.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedTcbBundleReport {
    pub bundle_id: String,
    pub filename: String,
    pub blake3: Blake3Hex,
    pub spec_id: String,
    pub artifact_blake3: String,
    pub proof_table_blake3: String,
    pub version: u32,
    pub flags: u32,
    pub verification_depth: u32,
    pub total_file_len: u64,
    pub proof_table_off: u64,
    pub proof_table_len: u64,
    pub proof_entry_count: u32,
    pub dual_isa_kernels: u64,
    pub isas: Vec<String>,
}

/// Structured fail-closed summary returned by `verify_fleet_tcb_ca_dir` (`mantle store
/// verify-tcb`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifyTcbReport {
    pub schema: String,
    pub status: String,
    pub ca_dir: String,
    pub manifest_schema: String,
    pub manifest_blake3: String,
    pub manifest_root_pinned: bool,
    pub nld1_cic_replayed: bool,
    pub lms_signature_verified: bool,
    pub bundle_count: usize,
    pub total_dual_isa_kernels: u64,
    pub bundles: Vec<VerifiedTcbBundleReport>,
    pub non_claims: Vec<String>,
}

struct PersistAddedPath<'a> {
    store_path: &'a StorePath<String>,
    node: &'a Node,
    references: &'a [StorePath<String>],
    summary: NarDigestSummary,
    ca: Option<&'a CAHash>,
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

struct StoreRefIndex {
    index: StoreHashIndex,
    prefix_bits: [u64; NIXBASE32_PREFIX_FILTER_WORDS],
}

impl StoreRefIndex {
    fn from_hash_index(index: StoreHashIndex) -> Self {
        let mut prefix_bits = [0u64; NIXBASE32_PREFIX_FILTER_WORDS];
        for key in index.keys() {
            if let Some((word, mask)) = nixbase32_prefix_slot(key[0], key[1], key[2]) {
                prefix_bits[word] |= mask;
            }
        }
        Self { index, prefix_bits }
    }

    fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    fn lookup(&self, candidate: &[u8; ENCODED_DIGEST_SIZE]) -> Option<&StoreHashIndexEntry> {
        let (word, mask) = nixbase32_prefix_slot(candidate[0], candidate[1], candidate[2])?;
        if (self.prefix_bits[word] & mask) == 0 {
            return None;
        }
        self.index.get(candidate)
    }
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
#[tracing::instrument(skip_all, fields(component = "crunch_store.ingest"))]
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
#[tracing::instrument(
    skip_all,
    fields(
        component = "crunch_store.ingest",
        name = request.name,
        export = request.export,
    )
)]
pub async fn add_path_to_store(handle: &StoreHandle, request: &AddPathRequest<'_>) -> Result<AddPathResult, Error> {
    validate_nix_store_name(request.name)?;
    validate_source_path_no_traversal(request.source_path)?;
    validate_ingest_root_metadata(request.source_path, "add-path")?;
    validate_fleet_seal_ingest_gate(request.source_path, true)?;
    if request.assert_static_elf64 {
        let _report = verify_static_elf64_staged_path(request.source_path)?;
    }
    if let Some(expected_arch) = request.verify_elf_arch {
        let _report = verify_elf_arch_staged_path(request.source_path, expected_arch)?;
    }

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
    let scan_source = request.source_path.to_path_buf();
    let scan_store_dir = handle.store_dir().to_string();
    let scan_output_dir = handle.output_dir_str().to_string();
    let self_store_path = store_path.clone();
    let references = tokio::task::spawn_blocking(move || {
        scan_add_path_references_sync(&scan_source, &scan_store_dir, &scan_output_dir, &self_store_path)
    })
    .await
    .map_err(|error| Error::Store(format!("add-path reference scan worker join error: {error}")))??;
    let path_info_ca = if references.is_empty() { Some(&ca) } else { None };
    let output_dir = Path::new(handle.output_dir_str());
    // Materialize to disk (when requested or output_dir is writable) BEFORE committing PathInfo
    // so a materialization failure never leaves an orphan metadata record in pathinfo.redb.
    let materialization = maybe_materialize_added_path(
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

    let already_present = match persist_or_verify_added_path(handle, &PersistAddedPath {
        store_path: &store_path,
        node: &node,
        references: &references,
        summary,
        ca: path_info_ca,
        signing_key: request.signing_key,
    })
    .await
    {
        Ok(already_present) => already_present,
        Err(persist_err) => {
            if materialization.newly_created
                && let Some(dest) = materialization.dest.as_deref()
            {
                let _ = remove_staging_path(dest);
                let _ = fsync_directory(output_dir);
            }
            return Err(persist_err);
        }
    };
    let exported = materialization.exported;

    let logical_store_path = store_path.to_absolute_path_with_prefix(handle.store_dir());
    let nar_hash = NixHash::Sha256(summary.nar_sha256).to_sri_string();
    let blake3_hex = Blake3Hex::from_bytes(&summary.nar_blake3);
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
    adopt_store_paths_with_options(handle, raw_paths, signing_key, AdoptOptions::default()).await
}

/// Adopt one or more already-materialized `<store-prefix>/<32-char-nixbase32>-<name>` paths
/// from disk into Mantle's local `pathinfo.redb` + `directories.redb`, with optional
/// zero-copy store-backed blob indexing (`AdoptBlobMode::ZeroCopy`) and parallel
/// transitive closure discovery (`options.closure = true`).
#[tracing::instrument(
    skip_all,
    fields(
        component = "crunch_store.ingest",
        input_paths = raw_paths.len(),
        closure = options.closure,
        zero_copy = (options.blob_mode == AdoptBlobMode::ZeroCopy),
    )
)]
pub async fn adopt_store_paths_with_options(
    handle: &StoreHandle,
    raw_paths: &[String],
    signing_key: Option<&SigningKey<ed25519_dalek::SigningKey>>,
    options: AdoptOptions,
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
    if options.blob_mode == AdoptBlobMode::ZeroCopy && !handle.supports_store_backed_blobs() {
        return Err(Error::Store(
            "zero-copy store adoption requires a Snix store handle with store-backed blob support".to_string(),
        ));
    }

    let store_dir = handle.store_dir();
    validate_store_prefix(store_dir)?;
    let canonical_store_root = fs::canonicalize(store_dir)
        .map_err(|error| Error::Store(format!("canonicalizing store prefix '{store_dir}': {error}")))?;
    let canonical_store_root_arc = Arc::new(canonical_store_root.clone());

    // Stage 1: Fail-closed pre-validation and deduplication of all explicit inputs before any writes.
    let (unique_targets, input_slots) = prevalidate_and_dedup_adopt_paths(raw_paths, store_dir, &canonical_store_root)?;
    let explicit_unique_count = unique_targets.len();

    let (mut resolved_entries, all_completed, skipped_already_present_count) = if options.closure {
        discover_and_observe_adopt_closure(
            handle,
            unique_targets,
            store_dir,
            &canonical_store_root_arc,
            options.blob_mode,
        )
        .await?
    } else {
        observe_explicit_adopt_batch(handle, unique_targets, store_dir, &canonical_store_root_arc, options.blob_mode)
            .await?
    };

    let mut store_backed_blobs_registered: u64 = 0;
    if !all_completed.is_empty() {
        // Stage 5: Commit atomically:
        //   1) Register zero-copy store-backed blob index entries (0 bytes written to <state_dir>/blobs)
        //   2) Commit all newly observed directories in one batched DirectoryPutter transaction
        //   3) Commit all PathInfo rows in one atomic redb write transaction
        if options.blob_mode == AdoptBlobMode::ZeroCopy {
            let mut blob_records: Vec<(B3Digest, StoreBackedBlobRecord)> = Vec::new();
            for item in &all_completed {
                blob_records.extend(item.store_backed_blobs.iter().cloned());
            }
            let registered = handle.register_store_backed_blobs(&blob_records)?;
            store_backed_blobs_registered = u64::try_from(registered).unwrap_or(u64::MAX);
        }

        let directory_service = handle.directory_service();
        commit_directories_batch(&directory_service, &all_completed).await?;

        let mut path_infos = Vec::with_capacity(all_completed.len());
        let mut pending_entries = Vec::with_capacity(all_completed.len());
        for item in all_completed {
            let reference_strings = item
                .references
                .iter()
                .map(|reference| reference.to_absolute_path_with_prefix(store_dir))
                .collect::<Vec<_>>();
            let blake3_hex = Blake3Hex::from_bytes(&item.summary.nar_blake3);
            assert_eq!(blake3_hex.len(), BLAKE3_DIGEST_BYTES * 2);
            let entry = AdoptPathEntry {
                store_path: item.logical_path,
                status: AdoptPathStatus::Adopted,
                nar_hash: NixHash::Sha256(item.summary.nar_sha256).to_sri_string(),
                nar_size: item.summary.nar_size,
                blake3: Some(blake3_hex),
                references: reference_strings,
                already_present: false,
            };
            let path_info = build_path_info(PathInfoBuild {
                store_path: item.store_path,
                node: item.root_node,
                references: item.references,
                summary: item.summary,
                ca: None,
                signing_key,
                store_dir,
            });
            path_infos.push(path_info);
            pending_entries.push((item.unique_idx, entry));
        }

        commit_path_infos_redb_batch(handle, path_infos).await?;
        for (unique_idx, entry) in pending_entries {
            resolved_entries[unique_idx] = Some(entry);
        }
    }

    let report = assemble_adopt_report(
        store_dir,
        &input_slots,
        explicit_unique_count,
        &resolved_entries,
        options,
        store_backed_blobs_registered,
        skipped_already_present_count,
    )?;
    if !options.closure {
        assert_eq!(report.paths.len(), raw_paths.len());
    } else {
        assert!(report.paths.len() >= raw_paths.len());
    }
    assert_eq!(report.adopted.saturating_add(report.skipped), u64::try_from(report.paths.len()).unwrap_or(u64::MAX));
    Ok(report)
}

async fn observe_explicit_adopt_batch(
    handle: &StoreHandle,
    unique_targets: Vec<ValidatedAdoptTarget>,
    store_dir: &str,
    canonical_store_root: &Arc<PathBuf>,
    blob_mode: AdoptBlobMode,
) -> Result<(Vec<Option<AdoptPathEntry>>, Vec<CompletedAdoptPath>, u64), Error> {
    let read_concurrency = adopt_worker_count(unique_targets.len());
    let (resolved_entries, to_adopt, skipped_already_present_count) =
        probe_existing_adopt_targets(handle, unique_targets, store_dir, read_concurrency).await?;
    if to_adopt.is_empty() {
        return Ok((resolved_entries, Vec::new(), skipped_already_present_count));
    }

    let worker_count = adopt_worker_count(to_adopt.len());
    let store_index = build_store_ref_index_async(canonical_store_root).await?;
    let blob_service = handle.blob_service();
    let dedup_blobs: Arc<Mutex<HashSet<B3Digest>>> = Arc::new(Mutex::new(HashSet::new()));
    let completed = observe_and_upload_adopt_batch(
        to_adopt,
        store_index,
        blob_service,
        canonical_store_root.clone(),
        blob_mode,
        dedup_blobs,
        worker_count,
    )
    .await?;
    Ok((resolved_entries, completed, skipped_already_present_count))
}

enum ClosureFrontierItem {
    ValidatedDisk {
        unique_idx: usize,
        target: ValidatedAdoptTarget,
    },
    DeferredReference {
        unique_idx: usize,
        store_path: StorePath<String>,
        logical_path: String,
    },
}

impl ClosureFrontierItem {
    fn unique_idx(&self) -> usize {
        match self {
            Self::ValidatedDisk { unique_idx, .. } | Self::DeferredReference { unique_idx, .. } => *unique_idx,
        }
    }

    fn store_path(&self) -> &StorePath<String> {
        match self {
            Self::ValidatedDisk { target, .. } => &target.store_path,
            Self::DeferredReference { store_path, .. } => store_path,
        }
    }

    fn logical_path(&self) -> &str {
        match self {
            Self::ValidatedDisk { target, .. } => &target.logical_path,
            Self::DeferredReference { logical_path, .. } => logical_path,
        }
    }
}

fn enqueue_closure_references(
    refs: Vec<StorePath<String>>,
    store_dir: &str,
    seen_digests: &mut HashMap<[u8; DIGEST_SIZE], StorePath<String>>,
    resolved_entries: &mut Vec<Option<AdoptPathEntry>>,
    next_frontier: &mut Vec<ClosureFrontierItem>,
) -> Result<(), Error> {
    for ref_sp in refs {
        let digest = *ref_sp.digest();
        if let Some(existing_sp) = seen_digests.get(&digest) {
            if *existing_sp != ref_sp {
                return Err(Error::Store(format!(
                    "store adopt closure digest collision between '{}' and '{}'",
                    existing_sp.to_absolute_path_with_prefix(store_dir),
                    ref_sp.to_absolute_path_with_prefix(store_dir),
                )));
            }
            continue;
        }
        if seen_digests.len() >= MAX_ADOPT_CLOSURE_PATHS {
            return Err(Error::Store(format!("store adopt --closure exceeded limit {MAX_ADOPT_CLOSURE_PATHS} paths")));
        }
        let logical_path = ref_sp.to_absolute_path_with_prefix(store_dir);
        let unique_idx = resolved_entries.len();
        resolved_entries.push(None);
        seen_digests.insert(digest, ref_sp.clone());
        next_frontier.push(ClosureFrontierItem::DeferredReference {
            unique_idx,
            store_path: ref_sp,
            logical_path,
        });
    }
    Ok(())
}

async fn probe_closure_frontier(
    pathinfo_service: &Arc<dyn snix_store::pathinfoservice::PathInfoService>,
    frontier: Vec<ClosureFrontierItem>,
) -> Result<Vec<(ClosureFrontierItem, Option<PathInfo>)>, Error> {
    if frontier.len() == 1 {
        let item = frontier.into_iter().next().expect("checked len == 1");
        let digest = *item.store_path().digest();
        let existing = pathinfo_service.get(digest).await.map_err(|error| {
            Error::PathInfoService(format!("checking existing PathInfo for '{}': {error}", item.logical_path()))
        })?;
        return Ok(vec![(item, existing)]);
    }
    let read_concurrency = adopt_worker_count(frontier.len());
    let mut probe_stream = futures::stream::iter(frontier.into_iter())
        .map(|item| {
            let pathinfo_service = pathinfo_service.clone();
            async move {
                let digest = *item.store_path().digest();
                let existing = pathinfo_service.get(digest).await.map_err(|error| {
                    Error::PathInfoService(format!("checking existing PathInfo for '{}': {error}", item.logical_path()))
                })?;
                Ok::<_, Error>((item, existing))
            }
        })
        .buffer_unordered(read_concurrency.max(1));

    let mut probed = Vec::new();
    while let Some(result) = probe_stream.next().await {
        probed.push(result?);
    }
    Ok(probed)
}

async fn discover_and_observe_adopt_closure(
    handle: &StoreHandle,
    unique_targets: Vec<ValidatedAdoptTarget>,
    store_dir: &str,
    canonical_store_root: &Arc<PathBuf>,
    blob_mode: AdoptBlobMode,
) -> Result<(Vec<Option<AdoptPathEntry>>, Vec<CompletedAdoptPath>, u64), Error> {
    let mut seen_digests: HashMap<[u8; DIGEST_SIZE], StorePath<String>> = HashMap::with_capacity(unique_targets.len());
    let mut resolved_entries: Vec<Option<AdoptPathEntry>> = vec![None; unique_targets.len()];
    let mut frontier: Vec<ClosureFrontierItem> = Vec::with_capacity(unique_targets.len());

    for (unique_idx, target) in unique_targets.into_iter().enumerate() {
        seen_digests.insert(*target.store_path.digest(), target.store_path.clone());
        frontier.push(ClosureFrontierItem::ValidatedDisk { unique_idx, target });
    }

    let pathinfo_service = handle.pathinfo_service();
    let blob_service = handle.blob_service();
    let dedup_blobs: Arc<Mutex<HashSet<B3Digest>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut store_index: Option<Arc<StoreRefIndex>> = None;
    let mut all_completed: Vec<CompletedAdoptPath> = Vec::new();
    let mut skipped_already_present_count: u64 = 0;

    for _wave in 0..MAX_ADOPT_CLOSURE_WAVES {
        if frontier.is_empty() {
            break;
        }
        // Incremental dirty-closure fast path: probe PathInfo FIRST for every
        // frontier item. Already-adopted paths are skipped immediately without
        // disk validation, directory walks, BLAKE3 hashing, or file reference
        // scanning; their transitive references are followed directly from the
        // cached PathInfo via Redb lookups only.
        let probed = probe_closure_frontier(&pathinfo_service, frontier).await?;

        let mut wave_to_adopt: Vec<PendingAdoptTarget> = Vec::new();
        let mut wave_existing_refs: Vec<StorePath<String>> = Vec::new();
        for (item, existing) in probed {
            let unique_idx = item.unique_idx();
            if let Some(existing) = existing {
                if existing.store_path != *item.store_path() {
                    return Err(Error::Store(format!(
                        "store adopt digest collision for '{}': store holds '{}'",
                        item.logical_path(),
                        existing.store_path.to_absolute_path_with_prefix(store_dir)
                    )));
                }
                let reference_strings = existing
                    .references
                    .iter()
                    .map(|reference| reference.to_absolute_path_with_prefix(store_dir))
                    .collect();
                wave_existing_refs.extend(existing.references);
                skipped_already_present_count = skipped_already_present_count.saturating_add(1);
                resolved_entries[unique_idx] = Some(AdoptPathEntry {
                    store_path: item.logical_path().to_string(),
                    status: AdoptPathStatus::Skipped,
                    nar_hash: NixHash::Sha256(existing.nar_sha256).to_sri_string(),
                    nar_size: existing.nar_size,
                    blake3: None,
                    references: reference_strings,
                    already_present: true,
                });
            } else {
                let pending = match item {
                    ClosureFrontierItem::ValidatedDisk { unique_idx, target } => PendingAdoptTarget {
                        unique_idx,
                        store_path: target.store_path,
                        canonical_path: target.canonical_path,
                        logical_path: target.logical_path,
                    },
                    ClosureFrontierItem::DeferredReference {
                        unique_idx,
                        logical_path,
                        ..
                    } => {
                        let (store_path, canonical_path) =
                            validate_adopt_path(&logical_path, store_dir, canonical_store_root)?;
                        PendingAdoptTarget {
                            unique_idx,
                            store_path,
                            canonical_path,
                            logical_path,
                        }
                    }
                };
                wave_to_adopt.push(pending);
            }
        }
        wave_to_adopt.sort_by_key(|target| target.unique_idx);

        let mut wave_observed_refs: Vec<StorePath<String>> = Vec::new();
        if !wave_to_adopt.is_empty() {
            let active_index = match store_index.as_ref() {
                Some(index) => index.clone(),
                None => {
                    let built = build_store_ref_index_async(canonical_store_root).await?;
                    store_index = Some(built.clone());
                    built
                }
            };
            let worker_count = adopt_worker_count(wave_to_adopt.len());
            let wave_completed = observe_and_upload_adopt_batch(
                wave_to_adopt,
                active_index,
                blob_service.clone(),
                canonical_store_root.clone(),
                blob_mode,
                dedup_blobs.clone(),
                worker_count,
            )
            .await?;
            for item in wave_completed {
                wave_observed_refs.extend(item.references.iter().cloned());
                all_completed.push(item);
            }
        }

        // Enqueue both newly observed references and cached-PathInfo references
        // as DeferredReference so PathInfo is checked BEFORE touching disk.
        let mut next_frontier: Vec<ClosureFrontierItem> = Vec::new();
        enqueue_closure_references(
            wave_observed_refs,
            store_dir,
            &mut seen_digests,
            &mut resolved_entries,
            &mut next_frontier,
        )?;
        enqueue_closure_references(
            wave_existing_refs,
            store_dir,
            &mut seen_digests,
            &mut resolved_entries,
            &mut next_frontier,
        )?;

        frontier = next_frontier;
    }

    if !frontier.is_empty() {
        return Err(Error::Store(format!("store adopt --closure exceeded wave depth limit {MAX_ADOPT_CLOSURE_WAVES}")));
    }

    all_completed.sort_by_key(|item| item.unique_idx);
    Ok((resolved_entries, all_completed, skipped_already_present_count))
}

#[tracing::instrument(
    name = "adopt_redb_commit",
    skip_all,
    fields(component = "crunch_store.ingest", path_count = path_infos.len())
)]
async fn commit_path_infos_redb_batch(handle: &StoreHandle, path_infos: Vec<PathInfo>) -> Result<(), Error> {
    handle.put_path_infos_batch(path_infos).await
}

#[tracing::instrument(skip_all, fields(component = "crunch_store.ingest"))]
async fn build_store_ref_index_async(canonical_store_root: &Arc<PathBuf>) -> Result<Arc<StoreRefIndex>, Error> {
    let index_root = canonical_store_root.as_ref().clone();
    let store_index = tokio::task::spawn_blocking(move || index_store_entries(&index_root))
        .await
        .map_err(|error| Error::Store(format!("adopt store index worker join error: {error}")))??;
    Ok(Arc::new(StoreRefIndex::from_hash_index(store_index)))
}

struct ValidatedAdoptTarget {
    store_path: StorePath<String>,
    canonical_path: PathBuf,
    logical_path: String,
}

#[derive(Clone, Copy)]
struct InputAdoptSlot {
    unique_idx: usize,
    is_first_occurrence: bool,
}

struct PendingAdoptTarget {
    unique_idx: usize,
    store_path: StorePath<String>,
    canonical_path: PathBuf,
    logical_path: String,
}

enum PendingBlobPayload {
    Inline(Vec<u8>),
    FilePath(PathBuf),
}

struct PendingBlobUpload {
    digest: B3Digest,
    expected_size: u64,
    payload: PendingBlobPayload,
}

struct ObservedAdoptPath {
    unique_idx: usize,
    store_path: StorePath<String>,
    logical_path: String,
    root_node: Node,
    directories_ltr: Vec<Directory>,
    summary: NarDigestSummary,
    references: Vec<StorePath<String>>,
    blobs_to_upload: Vec<PendingBlobUpload>,
    store_backed_blobs: Vec<(B3Digest, StoreBackedBlobRecord)>,
}

struct CompletedAdoptPath {
    unique_idx: usize,
    store_path: StorePath<String>,
    logical_path: String,
    root_node: Node,
    directories_ltr: Vec<Directory>,
    summary: NarDigestSummary,
    references: Vec<StorePath<String>>,
    store_backed_blobs: Vec<(B3Digest, StoreBackedBlobRecord)>,
}

struct AdoptObserveState<'a> {
    store_index: &'a StoreRefIndex,
    dedup_blobs: &'a Mutex<HashSet<B3Digest>>,
    canonical_store_root: &'a Path,
    blob_mode: AdoptBlobMode,
    visited_nodes: u32,
    ref_state: RefScanState,
    fleet_scan: FleetSealTreeScan,
    directories_ltr: Vec<Directory>,
    seen_dir_digests: HashSet<B3Digest>,
    blobs_to_upload: Vec<PendingBlobUpload>,
    store_backed_blobs: Vec<(B3Digest, StoreBackedBlobRecord)>,
    inline_bytes_used: u64,
    read_buf: Vec<u8>,
    scan_window: Vec<u8>,
}

fn adopt_worker_count(task_count: usize) -> usize {
    let cores = std::thread::available_parallelism().map(usize::from).unwrap_or(1).clamp(1, ADOPT_MAX_WORKERS);
    cores.min(task_count.max(1))
}

#[tracing::instrument(
    name = "adopt_batch_prevalidate",
    skip_all,
    fields(component = "crunch_store.ingest", raw_path_count = raw_paths.len())
)]
fn prevalidate_and_dedup_adopt_paths(
    raw_paths: &[String],
    store_dir: &str,
    canonical_store_root: &Path,
) -> Result<(Vec<ValidatedAdoptTarget>, Vec<InputAdoptSlot>), Error> {
    let mut unique_targets: Vec<ValidatedAdoptTarget> = Vec::with_capacity(raw_paths.len());
    let mut digest_to_unique_idx: HashMap<[u8; DIGEST_SIZE], usize> = HashMap::with_capacity(raw_paths.len());
    let mut input_slots: Vec<InputAdoptSlot> = Vec::with_capacity(raw_paths.len());

    for raw_path in raw_paths {
        let (store_path, canonical_path) = validate_adopt_path(raw_path, store_dir, canonical_store_root)?;
        let logical_path = store_path.to_absolute_path_with_prefix(store_dir);
        let digest = *store_path.digest();
        if let Some(&existing_idx) = digest_to_unique_idx.get(&digest) {
            let existing = &unique_targets[existing_idx];
            if existing.store_path != store_path {
                return Err(Error::Store(format!(
                    "store adopt digest collision for '{logical_path}': batch also contains '{}'",
                    existing.logical_path
                )));
            }
            input_slots.push(InputAdoptSlot {
                unique_idx: existing_idx,
                is_first_occurrence: false,
            });
        } else {
            let unique_idx = unique_targets.len();
            digest_to_unique_idx.insert(digest, unique_idx);
            unique_targets.push(ValidatedAdoptTarget {
                store_path,
                canonical_path,
                logical_path,
            });
            input_slots.push(InputAdoptSlot {
                unique_idx,
                is_first_occurrence: true,
            });
        }
    }

    assert_eq!(input_slots.len(), raw_paths.len());
    Ok((unique_targets, input_slots))
}

async fn probe_existing_adopt_targets(
    handle: &StoreHandle,
    unique_targets: Vec<ValidatedAdoptTarget>,
    store_dir: &str,
    concurrency: usize,
) -> Result<(Vec<Option<AdoptPathEntry>>, Vec<PendingAdoptTarget>, u64), Error> {
    let target_count = unique_targets.len();
    let pathinfo_service = handle.pathinfo_service();
    let mut stream = futures::stream::iter(unique_targets.into_iter().enumerate())
        .map(move |(unique_idx, target)| {
            let pathinfo_service = pathinfo_service.clone();
            async move {
                let existing = pathinfo_service.get(*target.store_path.digest()).await.map_err(|error| {
                    Error::PathInfoService(format!("checking existing PathInfo for '{}': {error}", target.logical_path))
                })?;
                Ok::<_, Error>((unique_idx, target, existing))
            }
        })
        .buffer_unordered(concurrency.max(1));

    let mut resolved: Vec<Option<AdoptPathEntry>> = vec![None; target_count];
    let mut to_adopt: Vec<PendingAdoptTarget> = Vec::new();
    let mut skipped_already_present_count: u64 = 0;
    while let Some(result) = stream.next().await {
        let (unique_idx, target, existing) = result?;
        if let Some(existing) = existing {
            if existing.store_path != target.store_path {
                return Err(Error::Store(format!(
                    "store adopt digest collision for '{}': store holds '{}'",
                    target.logical_path,
                    existing.store_path.to_absolute_path_with_prefix(store_dir)
                )));
            }
            let references = existing
                .references
                .iter()
                .map(|reference| reference.to_absolute_path_with_prefix(store_dir))
                .collect();
            skipped_already_present_count = skipped_already_present_count.saturating_add(1);
            resolved[unique_idx] = Some(AdoptPathEntry {
                store_path: target.logical_path,
                status: AdoptPathStatus::Skipped,
                nar_hash: NixHash::Sha256(existing.nar_sha256).to_sri_string(),
                nar_size: existing.nar_size,
                blake3: None,
                references,
                already_present: true,
            });
        } else {
            to_adopt.push(PendingAdoptTarget {
                unique_idx,
                store_path: target.store_path,
                canonical_path: target.canonical_path,
                logical_path: target.logical_path,
            });
        }
    }

    to_adopt.sort_by_key(|target| target.unique_idx);
    Ok((resolved, to_adopt, skipped_already_present_count))
}

#[tracing::instrument(
    skip_all,
    fields(component = "crunch_store.ingest", path_count = to_adopt.len(), worker_count)
)]
async fn observe_and_upload_adopt_batch(
    to_adopt: Vec<PendingAdoptTarget>,
    store_index: Arc<StoreRefIndex>,
    blob_service: Arc<dyn BlobService>,
    canonical_store_root: Arc<PathBuf>,
    blob_mode: AdoptBlobMode,
    dedup_blobs: Arc<Mutex<HashSet<B3Digest>>>,
    worker_count: usize,
) -> Result<Vec<CompletedAdoptPath>, Error> {
    let expected_count = to_adopt.len();
    let max_in_flight = worker_count.max(1);
    let mut pending_iter = to_adopt.into_iter();
    let mut join_set: tokio::task::JoinSet<Result<CompletedAdoptPath, Error>> = tokio::task::JoinSet::new();

    for target in pending_iter.by_ref().take(max_in_flight) {
        spawn_adopt_worker(
            &mut join_set,
            target,
            &store_index,
            &blob_service,
            &canonical_store_root,
            blob_mode,
            &dedup_blobs,
        );
    }

    let mut completed = Vec::with_capacity(expected_count);
    while let Some(join_result) = join_set.join_next().await {
        let item = match join_result {
            Ok(Ok(item)) => item,
            Ok(Err(error)) => {
                join_set.abort_all();
                return Err(error);
            }
            Err(join_error) => {
                join_set.abort_all();
                return Err(Error::Store(format!("adopt worker task join error: {join_error}")));
            }
        };
        completed.push(item);
        if let Some(next_target) = pending_iter.next() {
            spawn_adopt_worker(
                &mut join_set,
                next_target,
                &store_index,
                &blob_service,
                &canonical_store_root,
                blob_mode,
                &dedup_blobs,
            );
        }
    }

    completed.sort_by_key(|item| item.unique_idx);
    assert_eq!(completed.len(), expected_count);
    Ok(completed)
}

fn spawn_adopt_worker(
    join_set: &mut tokio::task::JoinSet<Result<CompletedAdoptPath, Error>>,
    target: PendingAdoptTarget,
    store_index: &Arc<StoreRefIndex>,
    blob_service: &Arc<dyn BlobService>,
    canonical_store_root: &Arc<PathBuf>,
    blob_mode: AdoptBlobMode,
    dedup_blobs: &Arc<Mutex<HashSet<B3Digest>>>,
) {
    let store_index = store_index.clone();
    let blob_service = blob_service.clone();
    let canonical_store_root = canonical_store_root.clone();
    let dedup_blobs = dedup_blobs.clone();
    let parent_span = tracing::Span::current();
    join_set.spawn(
        async move {
            let blocking_span = tracing::Span::current();
            let observed = tokio::task::spawn_blocking(move || {
                let _entered = blocking_span.enter();
                observe_adopt_path_sync(target, &store_index, &dedup_blobs, &canonical_store_root, blob_mode)
            })
            .await
            .map_err(|error| Error::Store(format!("adopt observation worker join error: {error}")))??;

            if blob_mode == AdoptBlobMode::CopyBlobs {
                upload_observed_blobs(&blob_service, observed.blobs_to_upload).await?;
            } else {
                assert!(observed.blobs_to_upload.is_empty(), "zero-copy adopt must never enqueue payload blob uploads");
            }
            Ok(CompletedAdoptPath {
                unique_idx: observed.unique_idx,
                store_path: observed.store_path,
                logical_path: observed.logical_path,
                root_node: observed.root_node,
                directories_ltr: observed.directories_ltr,
                summary: observed.summary,
                references: observed.references,
                store_backed_blobs: observed.store_backed_blobs,
            })
        }
        .instrument(parent_span),
    );
}

#[tracing::instrument(
    skip_all,
    fields(
        component = "crunch_store.ingest",
        zero_copy = (blob_mode == AdoptBlobMode::ZeroCopy),
    )
)]
fn observe_adopt_path_sync(
    target: PendingAdoptTarget,
    store_index: &StoreRefIndex,
    dedup_blobs: &Mutex<HashSet<B3Digest>>,
    canonical_store_root: &Path,
    blob_mode: AdoptBlobMode,
) -> Result<ObservedAdoptPath, Error> {
    let root_meta = fs::symlink_metadata(&target.canonical_path).map_err(|error| {
        Error::Store(format!("store adopt cannot inspect '{}': {error}", target.canonical_path.display()))
    })?;
    let root_type = root_meta.file_type();
    if root_type.is_symlink() || (!root_type.is_file() && !root_type.is_dir()) {
        return Err(Error::Store(format!(
            "store adopt root must be a regular file or directory: '{}'",
            target.canonical_path.display()
        )));
    }

    let overlap_bytes = ENCODED_DIGEST_SIZE.saturating_sub(1);
    let mut state = AdoptObserveState {
        store_index,
        dedup_blobs,
        canonical_store_root,
        blob_mode,
        visited_nodes: 0,
        ref_state: RefScanState {
            found: BTreeSet::new(),
            total_bytes: 0,
        },
        fleet_scan: FleetSealTreeScan::default(),
        directories_ltr: Vec::new(),
        seen_dir_digests: HashSet::new(),
        blobs_to_upload: Vec::new(),
        store_backed_blobs: Vec::new(),
        inline_bytes_used: 0,
        read_buf: vec![0u8; SCAN_READ_BUFFER_BYTES],
        scan_window: Vec::with_capacity(SCAN_READ_BUFFER_BYTES.saturating_add(overlap_bytes)),
    };

    let mut nar_writer = MultiHashNarWriter::new(MAX_INGEST_NAR_BYTES);
    let root_node = {
        let nar_root = nar_sync::open(&mut nar_writer)
            .map_err(|error| Error::Store(format!("initializing NAR writer for '{}': {error}", target.logical_path)))?;
        if root_type.is_file() {
            if has_extension_ci(&target.canonical_path, "unpkg") {
                return Err(Error::Store(format!(
                    "fleet seal gate rejected '{}': {}",
                    target.canonical_path.display(),
                    SealRejectReason::UnpkgContainerForbidden
                )));
            }
            let (node, sniffed) = observe_regular_file(&target.canonical_path, &root_meta, nar_root, &mut state)?;
            validate_single_file_fleet_seal_post_sniff(&target.canonical_path, sniffed)?;
            node
        } else {
            let node = observe_directory_recursive(&target.canonical_path, 0, nar_root, &mut state)?;
            validate_fleet_seal_tree_scan(&state.fleet_scan, false)?;
            node
        }
    };

    let summary = nar_writer.finish();
    let mut references = Vec::with_capacity(state.ref_state.found.len());
    for base in state.ref_state.found {
        let store_path = StorePath::<String>::from_bytes(base.as_bytes())
            .map_err(|error| Error::Store(format!("scanned reference '{base}' failed parse: {error}")))?;
        references.push(store_path);
    }
    assert!(references.len() <= MAX_ADOPT_REFERENCES);

    Ok(ObservedAdoptPath {
        unique_idx: target.unique_idx,
        store_path: target.store_path,
        logical_path: target.logical_path,
        root_node,
        directories_ltr: state.directories_ltr,
        summary,
        references,
        blobs_to_upload: state.blobs_to_upload,
        store_backed_blobs: state.store_backed_blobs,
    })
}

fn observe_directory_recursive(
    dir_path: &Path,
    depth: u32,
    nar_node: nar_sync::Node<'_, MultiHashNarWriter>,
    state: &mut AdoptObserveState<'_>,
) -> Result<Node, Error> {
    state.visited_nodes = state.visited_nodes.saturating_add(1);
    if state.visited_nodes > MAX_ADOPT_SCAN_NODES || depth > MAX_ADOPT_SCAN_DEPTH {
        return Err(Error::Store("adopt reference scan exceeded node or depth bound".to_string()));
    }

    let read_dir = fs::read_dir(dir_path)
        .map_err(|error| Error::Store(format!("reading adopted directory '{}': {error}", dir_path.display())))?;
    let mut children: Vec<(PathComponent, PathBuf, fs::FileType)> = Vec::new();
    for entry_res in read_dir {
        let entry = entry_res
            .map_err(|error| Error::Store(format!("iterating adopted directory '{}': {error}", dir_path.display())))?;
        let file_name = entry.file_name();
        let component = PathComponent::try_from(tokio_util::bytes::Bytes::copy_from_slice(
            file_name.as_encoded_bytes(),
        ))
        .map_err(|error| Error::Store(format!("invalid path component under '{}': {error}", dir_path.display())))?;
        let file_type = entry
            .file_type()
            .map_err(|error| Error::Store(format!("inspecting '{}': {error}", entry.path().display())))?;
        children.push((component, entry.path(), file_type));
    }
    children.sort_by(|(lhs, _, _), (rhs, _, _)| lhs.cmp(rhs));

    let mut nar_dir = nar_node
        .directory()
        .map_err(|error| Error::Store(format!("opening NAR directory '{}': {error}", dir_path.display())))?;
    let mut castore_dir = Directory::new();

    for (component, child_path, child_type) in children {
        if has_extension_ci(&child_path, "unpkg") {
            return Err(Error::Store(format!(
                "fleet seal gate rejected '{}': {}",
                child_path.display(),
                SealRejectReason::UnpkgContainerForbidden
            )));
        }
        let child_nar = nar_dir
            .entry(component.as_ref())
            .map_err(|error| Error::Store(format!("writing NAR entry '{}': {error}", child_path.display())))?;
        let child_node = if child_type.is_dir() {
            observe_directory_recursive(&child_path, depth.saturating_add(1), child_nar, state)?
        } else if child_type.is_symlink() {
            observe_symlink(&child_path, child_nar, state)?
        } else if child_type.is_file() {
            state.visited_nodes = state.visited_nodes.saturating_add(1);
            if state.visited_nodes > MAX_ADOPT_SCAN_NODES {
                return Err(Error::Store("adopt reference scan exceeded node or depth bound".to_string()));
            }
            let child_meta = fs::symlink_metadata(&child_path)
                .map_err(|error| Error::Store(format!("stat adopted file '{}': {error}", child_path.display())))?;
            let (node, sniffed) = observe_regular_file(&child_path, &child_meta, child_nar, state)?;
            if child_path.file_name() == Some(OsStr::new(FLEET_TCB_PINS_FILENAME)) {
                state.fleet_scan.manifests.push(child_path);
            } else if has_extension_ci(&child_path, "npkg") || sniffed == Some(SniffedFleetContainer::Npkg) {
                state.fleet_scan.npkg_files.push(child_path);
            }
            node
        } else {
            return Err(Error::Store(format!("unsupported file type at '{}'", child_path.display())));
        };
        castore_dir
            .add(component, child_node)
            .map_err(|error| Error::Store(format!("building castore directory '{}': {error}", dir_path.display())))?;
    }

    nar_dir
        .close()
        .map_err(|error| Error::Store(format!("closing NAR directory '{}': {error}", dir_path.display())))?;

    let digest = castore_dir.digest();
    let size = castore_dir.size();
    if state.seen_dir_digests.insert(digest) {
        state.directories_ltr.push(castore_dir);
    }
    Ok(Node::Directory { digest, size })
}

fn observe_symlink(
    link_path: &Path,
    nar_node: nar_sync::Node<'_, MultiHashNarWriter>,
    state: &mut AdoptObserveState<'_>,
) -> Result<Node, Error> {
    state.visited_nodes = state.visited_nodes.saturating_add(1);
    if state.visited_nodes > MAX_ADOPT_SCAN_NODES {
        return Err(Error::Store("adopt reference scan exceeded node or depth bound".to_string()));
    }
    if link_path.file_name() == Some(OsStr::new(FLEET_TCB_PINS_FILENAME)) || has_extension_ci(link_path, "npkg") {
        return Err(Error::Store(format!(
            "fleet seal gate rejected symlink at protected TCB artifact path '{}'",
            link_path.display()
        )));
    }
    let target_path = fs::read_link(link_path)
        .map_err(|error| Error::Store(format!("reading adopted symlink '{}': {error}", link_path.display())))?;
    let target_bytes = tokio_util::bytes::Bytes::copy_from_slice(target_path.as_os_str().as_encoded_bytes());
    let target = SymlinkTarget::try_from(target_bytes)
        .map_err(|error| Error::Store(format!("invalid symlink target at '{}': {error}", link_path.display())))?;
    nar_node
        .symlink(target.as_ref())
        .map_err(|error| Error::Store(format!("writing NAR symlink '{}': {error}", link_path.display())))?;
    scan_bytes_for_store_hashes_indexed(target.as_ref(), state.store_index, &mut state.ref_state.found)?;
    state.fleet_scan.symlinks.push((link_path.to_path_buf(), target_path));
    Ok(Node::Symlink { target })
}

fn observe_regular_file(
    file_path: &Path,
    metadata: &fs::Metadata,
    nar_node: nar_sync::Node<'_, MultiHashNarWriter>,
    state: &mut AdoptObserveState<'_>,
) -> Result<(Node, Option<SniffedFleetContainer>), Error> {
    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = open_opts
        .open(file_path)
        .map_err(|error| Error::Store(format!("opening adopted file '{}': {error}", file_path.display())))?;
    let pre_fstat = file
        .metadata()
        .map_err(|error| Error::Store(format!("inspecting adopted file fd '{}': {error}", file_path.display())))?;
    let expected_size = metadata.len();
    if !pre_fstat.is_file() || pre_fstat.len() != expected_size {
        return Err(Error::Store(format!(
            "adopted file '{}' changed between stat and open: expected regular file of {expected_size} bytes",
            file_path.display()
        )));
    }
    let executable = file_is_executable(&pre_fstat);
    let should_inline = state.blob_mode == AdoptBlobMode::CopyBlobs
        && expected_size <= ADOPT_INLINE_BLOB_MAX_BYTES
        && state.inline_bytes_used.saturating_add(expected_size) <= ADOPT_INLINE_BUDGET_PER_PATH_BYTES;
    let mut inline_bytes = if should_inline {
        Vec::with_capacity(usize::try_from(expected_size).unwrap_or(0))
    } else {
        Vec::new()
    };

    let (nar_writer, nar_file_close) = nar_node
        .file_manual_write(executable, expected_size)
        .map_err(|error| Error::Store(format!("starting NAR file '{}': {error}", file_path.display())))?;
    let mut blob_hasher = blake3::Hasher::new();
    let mut magic_header = [0u8; 8];
    let mut magic_len: usize = 0;
    let mut total_read: u64 = 0;
    let is_scan_enabled = !state.store_index.is_empty();
    let overlap_bytes = ENCODED_DIGEST_SIZE.saturating_sub(1);
    state.scan_window.clear();

    loop {
        let read_count = file
            .read(&mut state.read_buf)
            .map_err(|error| Error::Store(format!("reading adopted file '{}': {error}", file_path.display())))?;
        if read_count == 0 {
            break;
        }
        let chunk = &state.read_buf[..read_count];
        if magic_len < magic_header.len() {
            let take = (magic_header.len() - magic_len).min(read_count);
            magic_header[magic_len..magic_len + take].copy_from_slice(&chunk[..take]);
            magic_len += take;
            if magic_len >= 6
                && classify_fleet_container_magic(&magic_header[..magic_len]) == Some(SniffedFleetContainer::Unpkg)
            {
                return Err(Error::Store(format!(
                    "fleet seal gate rejected '{}': {}",
                    file_path.display(),
                    SealRejectReason::UnpkgContainerForbidden
                )));
            }
        }
        let chunk_bytes =
            u64::try_from(read_count).map_err(|_| Error::Store("adopted file read count exceeds u64".to_string()))?;
        total_read = total_read
            .checked_add(chunk_bytes)
            .ok_or_else(|| Error::Store("adopted file byte count overflowed u64".to_string()))?;
        if total_read > expected_size {
            return Err(Error::Store(format!(
                "adopted file '{}' grew during observation: expected {expected_size} bytes",
                file_path.display()
            )));
        }
        nar_writer
            .write_all(chunk)
            .map_err(|error| Error::Store(format!("hashing NAR bytes for '{}': {error}", file_path.display())))?;
        blob_hasher.update(chunk);
        if should_inline {
            inline_bytes.extend_from_slice(chunk);
        }
        if is_scan_enabled {
            state.ref_state.total_bytes = state.ref_state.total_bytes.saturating_add(chunk_bytes);
            if state.ref_state.total_bytes > MAX_ADOPT_SCAN_BYTES {
                return Err(Error::Store("adopt reference scan exceeded scanned-byte bound".to_string()));
            }
            state.scan_window.extend_from_slice(chunk);
            scan_bytes_for_store_hashes_indexed(&state.scan_window, state.store_index, &mut state.ref_state.found)?;
            let keep_start = state.scan_window.len().saturating_sub(overlap_bytes);
            let keep_len = state.scan_window.len().saturating_sub(keep_start);
            state.scan_window.copy_within(keep_start.., 0);
            state.scan_window.truncate(keep_len);
        }
    }

    if total_read != expected_size {
        return Err(Error::Store(format!(
            "adopted file '{}' changed size during observation: expected {expected_size}, read {total_read}",
            file_path.display()
        )));
    }
    let post_fstat = file.metadata().map_err(|error| {
        Error::Store(format!("inspecting adopted file fd after read '{}': {error}", file_path.display()))
    })?;
    nar_file_close
        .close(nar_writer)
        .map_err(|error| Error::Store(format!("finishing NAR file '{}': {error}", file_path.display())))?;

    let sniffed = classify_fleet_container_magic(&magic_header[..magic_len]);
    if sniffed == Some(SniffedFleetContainer::Unpkg) {
        return Err(Error::Store(format!(
            "fleet seal gate rejected '{}': {}",
            file_path.display(),
            SealRejectReason::UnpkgContainerForbidden
        )));
    }

    let blob_digest = B3Digest::from(blob_hasher.finalize());
    let is_new_blob = {
        let mut guard = state
            .dedup_blobs
            .lock()
            .map_err(|_| Error::Store("adopt blob deduplication lock poisoned".to_string()))?;
        guard.insert(blob_digest)
    };
    if is_new_blob {
        match state.blob_mode {
            AdoptBlobMode::CopyBlobs => {
                let payload = if should_inline {
                    state.inline_bytes_used = state.inline_bytes_used.saturating_add(expected_size);
                    PendingBlobPayload::Inline(inline_bytes)
                } else {
                    PendingBlobPayload::FilePath(file_path.to_path_buf())
                };
                state.blobs_to_upload.push(PendingBlobUpload {
                    digest: blob_digest,
                    expected_size,
                    payload,
                });
            }
            AdoptBlobMode::ZeroCopy => {
                let relative_path = store_backed_relative_path(state.canonical_store_root, file_path)?;
                let immutable_stat_stamp =
                    ImmutableStatStamp::from_verified_fd_pair(&pre_fstat, &post_fstat, SystemTime::now());
                state.store_backed_blobs.push((blob_digest, StoreBackedBlobRecord {
                    relative_path,
                    size: expected_size,
                    immutable_stat_stamp,
                }));
            }
        }
    }

    Ok((
        Node::File {
            digest: blob_digest,
            size: expected_size,
            executable,
        },
        sniffed,
    ))
}

async fn upload_observed_blobs(
    blob_service: &Arc<dyn BlobService>,
    blobs: Vec<PendingBlobUpload>,
) -> Result<(), Error> {
    if blobs.is_empty() {
        return Ok(());
    }
    let mut stream = futures::stream::iter(blobs)
        .map(|pending| {
            let blob_service = blob_service.clone();
            async move { upload_single_observed_blob(&blob_service, pending).await }
        })
        .buffer_unordered(ADOPT_BLOB_UPLOAD_CONCURRENCY);

    while let Some(result) = stream.next().await {
        result?;
    }
    Ok(())
}

async fn upload_single_observed_blob(
    blob_service: &Arc<dyn BlobService>,
    pending: PendingBlobUpload,
) -> Result<(), Error> {
    if blob_service
        .has(&pending.digest)
        .await
        .map_err(|error| Error::BlobService(format!("checking blob {}: {error}", pending.digest)))?
    {
        return Ok(());
    }
    let mut writer = blob_service.open_write().await;
    match pending.payload {
        PendingBlobPayload::Inline(bytes) => {
            writer
                .write_all(&bytes)
                .await
                .map_err(|error| Error::BlobService(format!("writing blob {}: {error}", pending.digest)))?;
        }
        PendingBlobPayload::FilePath(path) => {
            let mut file = tokio::fs::File::open(&path).await.map_err(|error| {
                Error::BlobService(format!("opening '{}' for blob upload: {error}", path.display()))
            })?;
            let copied = tokio::io::copy(&mut file, &mut writer).await.map_err(|error| {
                Error::BlobService(format!("streaming '{}' to blob service: {error}", path.display()))
            })?;
            if copied != pending.expected_size {
                return Err(Error::Store(format!(
                    "adopted file '{}' changed size during blob upload: expected {}, copied {copied}",
                    path.display(),
                    pending.expected_size
                )));
            }
        }
    }
    let written_digest = writer
        .close()
        .await
        .map_err(|error| Error::BlobService(format!("finalizing blob {}: {error}", pending.digest)))?;
    if written_digest != pending.digest {
        return Err(Error::Store(format!(
            "adopted blob digest mismatch during upload: expected {}, got {written_digest}",
            pending.digest
        )));
    }
    Ok(())
}

#[tracing::instrument(
    name = "adopt_commit_directories_batch",
    skip_all,
    fields(component = "crunch_store.ingest", completed_count = completed.len())
)]
async fn commit_directories_batch(
    directory_service: &Arc<dyn DirectoryService>,
    completed: &[CompletedAdoptPath],
) -> Result<(), Error> {
    let mut seen_dirs: HashSet<B3Digest> = HashSet::new();
    let mut unique_dirs_ltr: Vec<Directory> = Vec::new();
    let mut seen_roots: HashSet<B3Digest> = HashSet::new();
    let mut unique_roots: Vec<(B3Digest, u64)> = Vec::new();

    for item in completed {
        for dir in &item.directories_ltr {
            let digest = dir.digest();
            if seen_dirs.insert(digest) {
                unique_dirs_ltr.push(dir.clone());
            }
        }
        if let Node::Directory { digest, size } = &item.root_node
            && seen_roots.insert(*digest)
        {
            unique_roots.push((*digest, *size));
        }
    }

    if unique_dirs_ltr.is_empty() {
        return Ok(());
    }

    let mut putter = directory_service.put_multiple_start();
    for dir in unique_dirs_ltr {
        putter
            .put(dir)
            .await
            .map_err(|error| Error::DirectoryService(format!("staging adopted directory batch: {error}")))?;
    }

    if unique_roots.len() > 1 {
        let mut umbrella = Directory::new();
        for (idx, (digest, size)) in unique_roots.into_iter().enumerate() {
            let name = PathComponent::try_from(format!("r{idx}").as_str())
                .map_err(|error| Error::DirectoryService(format!("building batch directory key: {error}")))?;
            umbrella
                .add(name, Node::Directory { digest, size })
                .map_err(|error| Error::DirectoryService(format!("building batch directory root: {error}")))?;
        }
        putter
            .put(umbrella)
            .await
            .map_err(|error| Error::DirectoryService(format!("staging adopted batch root directory: {error}")))?;
    }

    putter
        .close()
        .await
        .map_err(|error| Error::DirectoryService(format!("committing adopted directory batch: {error}")))?;
    Ok(())
}

fn assemble_adopt_report(
    store_dir: &str,
    input_slots: &[InputAdoptSlot],
    explicit_unique_count: usize,
    resolved_entries: &[Option<AdoptPathEntry>],
    options: AdoptOptions,
    store_backed_blobs_registered: u64,
    skipped_already_present_count: u64,
) -> Result<AdoptReport, Error> {
    let transitive_count = resolved_entries.len().saturating_sub(explicit_unique_count);
    let mut entries = Vec::with_capacity(input_slots.len().saturating_add(transitive_count));
    let mut adopted: u64 = 0;
    let mut skipped: u64 = 0;

    for slot in input_slots {
        let base_entry = resolved_entries
            .get(slot.unique_idx)
            .and_then(Option::as_ref)
            .ok_or_else(|| Error::Store("internal error: missing resolved adopt entry".to_string()))?;
        let entry = if slot.is_first_occurrence {
            base_entry.clone()
        } else {
            AdoptPathEntry {
                store_path: base_entry.store_path.clone(),
                status: AdoptPathStatus::Skipped,
                nar_hash: base_entry.nar_hash.clone(),
                nar_size: base_entry.nar_size,
                blake3: None,
                references: base_entry.references.clone(),
                already_present: base_entry.already_present,
            }
        };
        match entry.status {
            AdoptPathStatus::Adopted => adopted = adopted.saturating_add(1),
            AdoptPathStatus::Skipped => skipped = skipped.saturating_add(1),
        }
        entries.push(entry);
    }

    if options.closure && transitive_count > 0 {
        let mut discovered = Vec::with_capacity(transitive_count);
        for slot_entry in &resolved_entries[explicit_unique_count..] {
            let entry = slot_entry
                .as_ref()
                .ok_or_else(|| Error::Store("internal error: missing resolved closure adopt entry".to_string()))?;
            discovered.push(entry.clone());
        }
        discovered.sort_by(|lhs, rhs| lhs.store_path.cmp(&rhs.store_path));
        for entry in discovered {
            match entry.status {
                AdoptPathStatus::Adopted => adopted = adopted.saturating_add(1),
                AdoptPathStatus::Skipped => skipped = skipped.saturating_add(1),
            }
            entries.push(entry);
        }
    }

    Ok(AdoptReport {
        store_prefix: store_dir.to_string(),
        adopted,
        skipped,
        skipped_already_present_count,
        zero_copy: options.blob_mode == AdoptBlobMode::ZeroCopy,
        closure: options.closure,
        store_backed_blobs_registered,
        paths: entries,
    })
}

#[cfg(unix)]
fn file_is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn file_is_executable(_metadata: &fs::Metadata) -> bool {
    false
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

#[tracing::instrument(name = "add_path_redb_commit", skip_all, fields(component = "crunch_store.ingest"))]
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
        if existing.references.is_empty() && !input.references.is_empty() {
            let updated = build_path_info(PathInfoBuild {
                store_path: input.store_path.clone(),
                node: input.node.clone(),
                references: input.references.to_vec(),
                summary: input.summary,
                ca: input.ca.cloned(),
                signing_key: input.signing_key,
                store_dir: handle.store_dir(),
            });
            handle.pathinfo_service().put(updated).await.map_err(|error| {
                Error::PathInfoService(format!("updating PathInfo references for '{}': {error}", input.store_path))
            })?;
        }
        return Ok(true);
    }

    let path_info = build_path_info(PathInfoBuild {
        store_path: input.store_path.clone(),
        node: input.node.clone(),
        references: input.references.to_vec(),
        summary: input.summary,
        ca: input.ca.cloned(),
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

struct MaterializeOutcome {
    exported: bool,
    newly_created: bool,
    dest: Option<PathBuf>,
}

async fn maybe_materialize_added_path(
    explicit_export: bool,
    request: &MaterializeRequest<'_>,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
) -> Result<MaterializeOutcome, Error> {
    if explicit_export {
        fs::create_dir_all(request.output_dir).map_err(|error| {
            Error::Export(format!("creating export store dir '{}': {error}", request.output_dir.display()))
        })?;
        let (dest, newly_created) = materialize_node_atomically(request, blob_service, directory_service).await?;
        return Ok(MaterializeOutcome {
            exported: true,
            newly_created,
            dest: Some(dest),
        });
    }
    if dir_is_writable(request.output_dir) {
        let (dest, newly_created) = materialize_node_atomically(request, blob_service, directory_service).await?;
        return Ok(MaterializeOutcome {
            exported: true,
            newly_created,
            dest: Some(dest),
        });
    }
    Ok(MaterializeOutcome {
        exported: false,
        newly_created: false,
        dest: None,
    })
}

async fn materialize_node_atomically(
    request: &MaterializeRequest<'_>,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
) -> Result<(PathBuf, bool), Error> {
    assert!(request.output_dir.is_absolute(), "output_dir must be absolute");
    assert!(request.expected_nar_size > 0, "expected NAR size must be positive");

    let basename = request.store_path.to_string();
    let dest = request.output_dir.join(&basename);
    if fs::symlink_metadata(&dest).is_ok() {
        verify_existing_materialization(&dest, request.expected_nar_size, request.expected_nar_sha256).await?;
        return Ok((dest, false));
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

    if let Err(sync_err) = fsync_staged_tree(&staging_path) {
        let _ = remove_staging_path(&staging_path);
        return Err(Error::Export(format!("fsyncing staged export '{}': {sync_err}", staging_path.display())));
    }

    match fs::rename(&staging_path, &dest) {
        Ok(()) => {
            fsync_directory(request.output_dir).map_err(|sync_err| {
                Error::Export(format!(
                    "fsyncing parent directory '{}' after renaming '{}': {sync_err}",
                    request.output_dir.display(),
                    dest.display()
                ))
            })?;
            Ok((dest, true))
        }
        Err(rename_error) => {
            let _ = remove_staging_path(&staging_path);
            if fs::symlink_metadata(&dest).is_ok()
                && verify_existing_materialization(&dest, request.expected_nar_size, request.expected_nar_sha256)
                    .await
                    .is_ok()
            {
                return Ok((dest, false));
            }
            Err(Error::Export(format!(
                "atomically renaming staged export '{}' to '{}': {rename_error}",
                staging_path.display(),
                dest.display()
            )))
        }
    }
}

fn fsync_staged_tree(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.file_type().is_file() {
        fs::File::open(path)?.sync_all()?;
        return Ok(());
    }
    if meta.file_type().is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            fsync_staged_tree(&entry.path())?;
        }
        fs::File::open(path)?.sync_all()?;
    }
    Ok(())
}

fn fsync_directory(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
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

fn scan_add_path_references_sync(
    source_path: &Path,
    store_dir: &str,
    output_dir: &str,
    self_store_path: &StorePath<String>,
) -> Result<Vec<StorePath<String>>, Error> {
    let mut index = StoreHashIndex::new();
    let mut seen_roots = Vec::<PathBuf>::with_capacity(2);
    for candidate_root in [store_dir, output_dir] {
        let Ok(canonical_root) = fs::canonicalize(candidate_root) else {
            continue;
        };
        if seen_roots.contains(&canonical_root) {
            continue;
        }
        seen_roots.push(canonical_root.clone());
        let root_index = index_store_entries(&canonical_root)?;
        for (hash_key, entry) in root_index {
            match entry {
                StoreHashIndexEntry::Unique(sp) => insert_store_hash_entry(&mut index, hash_key, sp),
                StoreHashIndexEntry::Ambiguous => {
                    index.insert(hash_key, StoreHashIndexEntry::Ambiguous);
                }
            }
        }
    }
    let store_index = StoreRefIndex::from_hash_index(index);
    if store_index.is_empty() {
        return Ok(Vec::new());
    }

    let mut ref_state = RefScanState {
        found: BTreeSet::new(),
        total_bytes: 0,
    };
    let overlap_bytes = ENCODED_DIGEST_SIZE.saturating_sub(1);
    let mut read_buf = vec![0u8; SCAN_READ_BUFFER_BYTES];
    let mut scan_window = Vec::with_capacity(SCAN_READ_BUFFER_BYTES.saturating_add(overlap_bytes));
    let mut visited_nodes: u32 = 0;
    let mut stack: Vec<(PathBuf, u32)> = vec![(source_path.to_path_buf(), 0)];

    while let Some((path, depth)) = stack.pop() {
        visited_nodes = visited_nodes.saturating_add(1);
        if visited_nodes > MAX_ADOPT_SCAN_NODES || depth > MAX_ADOPT_SCAN_DEPTH {
            return Err(Error::Store("add-path reference scan exceeded node or depth bound".to_string()));
        }
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| Error::Store(format!("inspecting '{}' for reference scan: {error}", path.display())))?;
        let ftype = meta.file_type();
        if ftype.is_symlink() {
            let target = fs::read_link(&path).map_err(|error| {
                Error::Store(format!("reading symlink '{}' for reference scan: {error}", path.display()))
            })?;
            scan_bytes_for_store_hashes_indexed(
                target.as_os_str().as_encoded_bytes(),
                &store_index,
                &mut ref_state.found,
            )?;
        } else if ftype.is_file() {
            scan_regular_file_for_references(&path, &store_index, &mut ref_state, &mut read_buf, &mut scan_window)?;
        } else if ftype.is_dir() {
            let read_dir = fs::read_dir(&path).map_err(|error| {
                Error::Store(format!("reading directory '{}' for reference scan: {error}", path.display()))
            })?;
            let mut children = Vec::new();
            for entry_res in read_dir {
                let entry = entry_res.map_err(|error| {
                    Error::Store(format!("iterating directory '{}' for reference scan: {error}", path.display()))
                })?;
                children.push(entry.path());
            }
            children.sort();
            for child in children {
                stack.push((child, depth.saturating_add(1)));
            }
        }
    }

    let mut references = Vec::with_capacity(ref_state.found.len());
    for base in ref_state.found {
        let store_path = StorePath::<String>::from_bytes(base.as_bytes())
            .map_err(|error| Error::Store(format!("scanned reference '{base}' failed parse: {error}")))?;
        if store_path == *self_store_path {
            continue;
        }
        references.push(store_path);
    }
    assert!(references.len() <= MAX_ADOPT_REFERENCES);
    Ok(references)
}

fn scan_regular_file_for_references(
    file_path: &Path,
    store_index: &StoreRefIndex,
    ref_state: &mut RefScanState,
    read_buf: &mut [u8],
    scan_window: &mut Vec<u8>,
) -> Result<(), Error> {
    let mut file = fs::File::open(file_path)
        .map_err(|error| Error::Store(format!("opening '{}' for reference scan: {error}", file_path.display())))?;
    let overlap_bytes = ENCODED_DIGEST_SIZE.saturating_sub(1);
    scan_window.clear();
    loop {
        let read_count = file
            .read(read_buf)
            .map_err(|error| Error::Store(format!("reading '{}' for reference scan: {error}", file_path.display())))?;
        if read_count == 0 {
            break;
        }
        let chunk_bytes =
            u64::try_from(read_count).map_err(|_| Error::Store("reference scan read count exceeds u64".to_string()))?;
        ref_state.total_bytes = ref_state.total_bytes.saturating_add(chunk_bytes);
        if ref_state.total_bytes > MAX_ADOPT_SCAN_BYTES {
            return Err(Error::Store("add-path reference scan exceeded scanned-byte bound".to_string()));
        }
        scan_window.extend_from_slice(&read_buf[..read_count]);
        scan_bytes_for_store_hashes_indexed(scan_window, store_index, &mut ref_state.found)?;
        let keep_start = scan_window.len().saturating_sub(overlap_bytes);
        let keep_len = scan_window.len().saturating_sub(keep_start);
        scan_window.copy_within(keep_start.., 0);
        scan_window.truncate(keep_len);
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
                if *existing == candidate {
                    // Identical StorePath seen across distinct store roots (e.g. store_dir &
                    // output_dir).
                } else if is_nix_companion_name(existing.name(), candidate.name()) {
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

fn scan_bytes_for_store_hashes_indexed(
    haystack: &[u8],
    store_index: &StoreRefIndex,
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
        let Some(entry) = store_index.lookup(&candidate) else {
            continue;
        };
        record_scanned_store_hash_entry(&candidate, entry, out)?;
    }
    Ok(())
}

#[cfg(test)]
fn scan_bytes_for_store_hashes(
    haystack: &[u8],
    store_index: &StoreHashIndex,
    out: &mut BTreeSet<String>,
) -> Result<(), Error> {
    let indexed = StoreRefIndex::from_hash_index(store_index.clone());
    scan_bytes_for_store_hashes_indexed(haystack, &indexed, out)
}

fn record_scanned_store_hash_entry(
    candidate: &[u8; ENCODED_DIGEST_SIZE],
    entry: &StoreHashIndexEntry,
    out: &mut BTreeSet<String>,
) -> Result<(), Error> {
    match entry {
        StoreHashIndexEntry::Unique(store_path) => {
            let key = store_path.to_string();
            if !out.contains(&key) && out.len() >= MAX_ADOPT_REFERENCES {
                return Err(Error::Store(format!("adopted path references exceed limit {MAX_ADOPT_REFERENCES}")));
            }
            out.insert(key);
        }
        StoreHashIndexEntry::Ambiguous => {
            let hash_str = std::str::from_utf8(candidate).unwrap_or("<non-utf8>");
            return Err(Error::Store(format!("ambiguous store entries under store prefix for hash '{hash_str}'")));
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

const fn nixbase32_digit(byte: u8) -> Option<usize> {
    match byte {
        b'0'..=b'9' => Some((byte - b'0') as usize),
        b'a'..=b'd' => Some(10 + (byte - b'a') as usize),
        b'f'..=b'n' => Some(14 + (byte - b'f') as usize),
        b'p'..=b's' => Some(23 + (byte - b'p') as usize),
        b'v'..=b'z' => Some(27 + (byte - b'v') as usize),
        _ => None,
    }
}

const fn nixbase32_prefix_slot(b0: u8, b1: u8, b2: u8) -> Option<(usize, u64)> {
    let Some(v0) = nixbase32_digit(b0) else {
        return None;
    };
    let Some(v1) = nixbase32_digit(b1) else {
        return None;
    };
    let Some(v2) = nixbase32_digit(b2) else {
        return None;
    };
    let slot = (v0 << 10) | (v1 << 5) | v2;
    Some((slot >> 6, 1u64 << (slot & 63)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ManifestScope {
    FullFourBundleTcb,
    IngestDirectory,
}

#[derive(Debug, Deserialize)]
struct RawFleetTcbManifest {
    schema: String,
    #[serde(default, alias = "isas", alias = "architectures")]
    required_isas: Vec<String>,
    #[serde(default)]
    lms_pubkey_blake3: Option<String>,
    bundles: Vec<RawFleetTcbBundlePin>,
}

#[derive(Debug, Deserialize)]
struct RawFleetTcbBundlePin {
    #[serde(default, alias = "id", alias = "name")]
    bundle_id: Option<String>,
    #[serde(alias = "file", alias = "path", alias = "bundle")]
    filename: String,
    #[serde(alias = "npkg_blake3", alias = "artifact_blake3")]
    blake3: String,
    #[serde(default, alias = "required_isas", alias = "architectures")]
    isas: Vec<String>,
    #[serde(default, alias = "kernel_count", alias = "kernels")]
    dual_isa_kernels: Option<u64>,
    #[serde(default)]
    spec_id: Option<String>,
    #[serde(default)]
    contract_id: Option<String>,
    #[serde(default)]
    abi_id: Option<String>,
    #[serde(default)]
    impl_cert: Option<String>,
    #[serde(default)]
    lms_pubkey_blake3: Option<String>,
}

#[derive(Clone, Debug)]
struct FleetTcbBundlePin {
    bundle_id: String,
    filename: String,
    blake3_hex: String,
    blake3_bytes: [u8; SEAL_BLAKE3_LEN],
    isas: Vec<String>,
    dual_isa_kernels: Option<u64>,
    spec_id_bytes: Option<[u8; SEAL_BLAKE3_LEN]>,
    contract_id_bytes: Option<[u8; SEAL_BLAKE3_LEN]>,
    abi_id_bytes: Option<[u8; SEAL_BLAKE3_LEN]>,
    impl_cert_bytes: Option<[u8; SEAL_BLAKE3_LEN]>,
    lms_pubkey_blake3_bytes: Option<[u8; SEAL_BLAKE3_LEN]>,
}

#[derive(Clone, Debug)]
struct ParsedFleetTcbManifest {
    schema: String,
    bundles: Vec<FleetTcbBundlePin>,
}

#[derive(Default)]
struct FleetSealTreeScan {
    manifests: Vec<PathBuf>,
    npkg_files: Vec<PathBuf>,
    symlinks: Vec<(PathBuf, PathBuf)>,
}

const VERIFY_TCB_NON_CLAIM_NO_CIC_REPLAY: &str = "Does not replay embedded NLD1 Lean 4.35 CIC proofs through NoStdLeanKernel; run noble-verify-core or noble-embed before mapping exec_text RX.";
const VERIFY_TCB_NON_CLAIM_NO_LMS_SIG: &str = "Does not verify SP 800-208 LMS/HSS cryptographic publisher signatures; validates non-dev pubkey digest hygiene only.";
const VERIFY_TCB_NON_CLAIM_UNPINNED_MANIFEST: &str = "fleet-tcb-pins.json manifest root was not pinned out-of-band (--expected-manifest-blake3 not supplied); bundles were verified only against the on-disk manifest.";

/// Fail-closed verification of a Mantle CA-store Fleet Security TCB directory
/// (`<ca-dir>/fleet-tcb-pins.json` + all 4 canonical fat `.npkg` v3 bundles) via
/// `crunch_attestation_core::fleet_seal_gate::verify_npkg_v3_ca_envelope`.
pub fn verify_fleet_tcb_ca_dir(ca_dir: &Path) -> Result<VerifyTcbReport, Error> {
    verify_fleet_tcb_ca_dir_with_expected_manifest_blake3(ca_dir, None)
}

/// Fail-closed verification of a Mantle CA-store Fleet Security TCB directory with optional
/// out-of-band BLAKE3 pinning of `fleet-tcb-pins.json` (`--expected-manifest-blake3`).
pub fn verify_fleet_tcb_ca_dir_with_expected_manifest_blake3(
    ca_dir: &Path,
    expected_manifest_blake3: Option<&str>,
) -> Result<VerifyTcbReport, Error> {
    validate_source_path_no_traversal(ca_dir)?;
    let dir_meta = fs::symlink_metadata(ca_dir)
        .map_err(|error| Error::Store(format!("inspecting TCB CA-store directory '{}': {error}", ca_dir.display())))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(Error::Store(format!("TCB CA-store path '{}' must be a real directory", ca_dir.display())));
    }

    let scan = scan_fleet_seal_tree(ca_dir)?;
    validate_scanned_symlinks(&scan.symlinks, true, true)?;

    let manifest_path = ca_dir.join(FLEET_TCB_PINS_FILENAME);
    let manifest_limit =
        u64::try_from(MAX_FLEET_TCB_MANIFEST_BYTES).map_err(|_| Error::Store("manifest size bound overflow".into()))?;
    let manifest_bytes = read_regular_bounded_file(&manifest_path, manifest_limit, FLEET_TCB_PINS_FILENAME)?;
    let manifest_blake3_actual = *blake3::hash(&manifest_bytes).as_bytes();
    let manifest_blake3_hex = HEXLOWER.encode(&manifest_blake3_actual);
    let manifest_root_pinned = match expected_manifest_blake3 {
        Some(expected_hex) => {
            let expected_bytes = parse_blake3_hex_32("--expected-manifest-blake3", expected_hex)?;
            if !ct_eq_32(&manifest_blake3_actual, &expected_bytes) {
                return Err(Error::Store(format!(
                    "{FLEET_TCB_PINS_FILENAME} BLAKE3 mismatch: expected {expected_hex}, actual {manifest_blake3_hex}"
                )));
            }
            true
        }
        None => false,
    };

    let manifest = parse_fleet_tcb_manifest(&manifest_bytes, ManifestScope::FullFourBundleTcb)?;

    let expected_paths: BTreeSet<PathBuf> = manifest.bundles.iter().map(|pin| ca_dir.join(&pin.filename)).collect();
    for observed_npkg in &scan.npkg_files {
        if !expected_paths.contains(observed_npkg) {
            return Err(Error::Store(format!(
                "unexpected non-canonical .npkg file '{}' in Fleet Security TCB CA directory '{}'",
                observed_npkg.display(),
                ca_dir.display()
            )));
        }
    }

    let mut verified_bundles = Vec::with_capacity(manifest.bundles.len());
    let mut total_dual_isa_kernels: u64 = 0;

    for pin in &manifest.bundles {
        let bundle_path = ca_dir.join(&pin.filename);
        let (summary, dual_isa_kernels) = verify_pinned_npkg_file(&bundle_path, pin, true)?;
        total_dual_isa_kernels = total_dual_isa_kernels.saturating_add(dual_isa_kernels);
        verified_bundles.push(VerifiedTcbBundleReport {
            bundle_id: pin.bundle_id.clone(),
            filename: pin.filename.clone(),
            blake3: Blake3Hex::from_bytes(&summary.envelope_blake3),
            spec_id: HEXLOWER.encode(&summary.spec_id),
            artifact_blake3: HEXLOWER.encode(&summary.artifact_blake3),
            proof_table_blake3: HEXLOWER.encode(&summary.proof_table_blake3),
            version: summary.version,
            flags: summary.flags,
            verification_depth: summary.verification_depth,
            total_file_len: summary.total_file_len,
            proof_table_off: summary.proof_table_off,
            proof_table_len: summary.proof_table_len,
            proof_entry_count: summary.proof_entry_count,
            dual_isa_kernels,
            isas: pin.isas.clone(),
        });
    }

    assert_eq!(verified_bundles.len(), REQUIRED_FLEET_TCB_BUNDLES.len());
    let mut non_claims = vec![
        VERIFY_TCB_NON_CLAIM_NO_CIC_REPLAY.to_string(),
        VERIFY_TCB_NON_CLAIM_NO_LMS_SIG.to_string(),
    ];
    if !manifest_root_pinned {
        non_claims.push(VERIFY_TCB_NON_CLAIM_UNPINNED_MANIFEST.to_string());
    }
    Ok(VerifyTcbReport {
        schema: VERIFY_TCB_REPORT_SCHEMA.to_string(),
        status: "verified".to_string(),
        ca_dir: ca_dir.display().to_string(),
        manifest_schema: manifest.schema,
        manifest_blake3: manifest_blake3_hex,
        manifest_root_pinned,
        nld1_cic_replayed: false,
        lms_signature_verified: false,
        bundle_count: verified_bundles.len(),
        total_dual_isa_kernels,
        bundles: verified_bundles,
        non_claims,
    })
}

fn validate_fleet_seal_ingest_gate(root: &Path, enforce_absolute_symlinks: bool) -> Result<(), Error> {
    let meta = fs::symlink_metadata(root)
        .map_err(|error| Error::Store(format!("fleet seal gate cannot inspect '{}': {error}", root.display())))?;
    let file_type = meta.file_type();
    if file_type.is_file() {
        return validate_single_file_fleet_seal(root);
    }
    if !file_type.is_dir() {
        return Ok(());
    }

    let scan = scan_fleet_seal_tree(root)?;
    validate_fleet_seal_tree_scan(&scan, enforce_absolute_symlinks)
}

fn validate_fleet_seal_tree_scan(scan: &FleetSealTreeScan, enforce_absolute_symlinks: bool) -> Result<(), Error> {
    let is_fleet_tcb_tree = !scan.manifests.is_empty() || !scan.npkg_files.is_empty();
    validate_scanned_symlinks(&scan.symlinks, is_fleet_tcb_tree, enforce_absolute_symlinks)?;

    if !is_fleet_tcb_tree {
        return Ok(());
    }

    let manifest_limit =
        u64::try_from(MAX_FLEET_TCB_MANIFEST_BYTES).map_err(|_| Error::Store("manifest size bound overflow".into()))?;
    let mut verified_npkg_paths: BTreeSet<PathBuf> = BTreeSet::new();

    for manifest_path in &scan.manifests {
        let manifest_dir = manifest_path.parent().ok_or_else(|| {
            Error::Store(format!("fleet TCB manifest '{}' has no parent directory", manifest_path.display()))
        })?;
        let manifest_bytes = read_regular_bounded_file(manifest_path, manifest_limit, FLEET_TCB_PINS_FILENAME)?;
        let manifest = parse_fleet_tcb_manifest(&manifest_bytes, ManifestScope::IngestDirectory)?;
        for pin in &manifest.bundles {
            let bundle_path = manifest_dir.join(&pin.filename);
            let _ = verify_pinned_npkg_file(&bundle_path, pin, false)?;
            verified_npkg_paths.insert(bundle_path);
        }
    }

    for npkg_path in &scan.npkg_files {
        if verified_npkg_paths.contains(npkg_path) {
            continue;
        }
        let _ = verify_unpinned_npkg_file(npkg_path)?;
    }

    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SniffedFleetContainer {
    Unpkg,
    Npkg,
}

fn classify_fleet_container_magic(slice: &[u8]) -> Option<SniffedFleetContainer> {
    let filled = slice.len();
    if (filled == 8 && slice == UNPKG_MAGIC) || slice.starts_with(b"UNPKG\x01") {
        return Some(SniffedFleetContainer::Unpkg);
    }
    if (filled == 8 && (slice == NPKG_MAGIC_V1 || slice == NPKG_MAGIC_V2 || slice == NPKG_MAGIC_V3))
        || slice.starts_with(b"NPKG\x01")
        || slice.starts_with(b"NPKG\x02")
        || slice.starts_with(b"NPKG\x03")
    {
        return Some(SniffedFleetContainer::Npkg);
    }
    None
}

fn sniff_fleet_container_magic(path: &Path) -> Result<Option<SniffedFleetContainer>, Error> {
    let mut file = fs::File::open(path)
        .map_err(|error| Error::Store(format!("opening '{}' for fleet seal magic sniff: {error}", path.display())))?;
    let mut header = [0u8; 8];
    let mut filled = 0usize;
    while filled < header.len() {
        let n = file.read(&mut header[filled..]).map_err(|error| {
            Error::Store(format!("reading magic bytes of '{}' for fleet seal gate: {error}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(classify_fleet_container_magic(&header[..filled]))
}

fn validate_single_file_fleet_seal(path: &Path) -> Result<(), Error> {
    let sniffed = sniff_fleet_container_magic(path)?;
    validate_single_file_fleet_seal_post_sniff(path, sniffed)
}

fn validate_single_file_fleet_seal_post_sniff(
    path: &Path,
    sniffed: Option<SniffedFleetContainer>,
) -> Result<(), Error> {
    if has_extension_ci(path, "unpkg") || sniffed == Some(SniffedFleetContainer::Unpkg) {
        return Err(Error::Store(format!(
            "fleet seal gate rejected '{}': {}",
            path.display(),
            SealRejectReason::UnpkgContainerForbidden
        )));
    }
    if has_extension_ci(path, "npkg") || sniffed == Some(SniffedFleetContainer::Npkg) {
        let _ = verify_unpinned_npkg_file(path)?;
        return Ok(());
    }
    if path.file_name() == Some(OsStr::new(FLEET_TCB_PINS_FILENAME)) {
        let manifest_limit = u64::try_from(MAX_FLEET_TCB_MANIFEST_BYTES)
            .map_err(|_| Error::Store("manifest size bound overflow".into()))?;
        let manifest_bytes = read_regular_bounded_file(path, manifest_limit, FLEET_TCB_PINS_FILENAME)?;
        let _ = parse_fleet_tcb_manifest(&manifest_bytes, ManifestScope::IngestDirectory)?;
    }
    Ok(())
}

fn scan_fleet_seal_tree(root: &Path) -> Result<FleetSealTreeScan, Error> {
    let mut scan = FleetSealTreeScan::default();
    let mut stack = vec![(root.to_path_buf(), 0_u32)];
    let mut visited: u32 = 0;

    while let Some((dir, depth)) = stack.pop() {
        visited = visited.saturating_add(1);
        if visited > MAX_ADOPT_SCAN_NODES || depth > MAX_ADOPT_SCAN_DEPTH {
            return Err(Error::Store(format!("fleet seal scan exceeded node/depth bound under '{}'", root.display())));
        }
        let read_dir = fs::read_dir(&dir).map_err(|error| {
            Error::Store(format!("reading directory '{}' for fleet seal gate: {error}", dir.display()))
        })?;
        let mut child_entries = Vec::new();
        for entry_res in read_dir {
            let entry = entry_res.map_err(|error| {
                Error::Store(format!("iterating directory '{}' for fleet seal gate: {error}", dir.display()))
            })?;
            child_entries.push(entry);
        }
        child_entries.sort_by_key(|entry| entry.file_name());

        for entry in child_entries {
            visited = visited.saturating_add(1);
            if visited > MAX_ADOPT_SCAN_NODES {
                return Err(Error::Store(format!("fleet seal scan exceeded node bound under '{}'", root.display())));
            }
            let path = entry.path();
            if has_extension_ci(&path, "unpkg") {
                return Err(Error::Store(format!(
                    "fleet seal gate rejected '{}': {}",
                    path.display(),
                    SealRejectReason::UnpkgContainerForbidden
                )));
            }
            let file_type = entry.file_type().map_err(|error| {
                Error::Store(format!("inspecting '{}' for fleet seal gate: {error}", path.display()))
            })?;
            if file_type.is_symlink() {
                if path.file_name() == Some(OsStr::new(FLEET_TCB_PINS_FILENAME)) || has_extension_ci(&path, "npkg") {
                    return Err(Error::Store(format!(
                        "fleet seal gate rejected symlink at protected TCB artifact path '{}'",
                        path.display()
                    )));
                }
                let target = fs::read_link(&path).map_err(|error| {
                    Error::Store(format!("reading symlink target '{}' for fleet seal gate: {error}", path.display()))
                })?;
                scan.symlinks.push((path, target));
            } else if file_type.is_dir() {
                stack.push((path, depth.saturating_add(1)));
            } else if file_type.is_file() {
                let sniffed = sniff_fleet_container_magic(&path)?;
                if sniffed == Some(SniffedFleetContainer::Unpkg) {
                    return Err(Error::Store(format!(
                        "fleet seal gate rejected '{}': {}",
                        path.display(),
                        SealRejectReason::UnpkgContainerForbidden
                    )));
                }
                if path.file_name() == Some(OsStr::new(FLEET_TCB_PINS_FILENAME)) {
                    scan.manifests.push(path);
                } else if has_extension_ci(&path, "npkg") || sniffed == Some(SniffedFleetContainer::Npkg) {
                    scan.npkg_files.push(path);
                }
            }
        }
    }

    Ok(scan)
}

fn validate_scanned_symlinks(
    symlinks: &[(PathBuf, PathBuf)],
    require_all: bool,
    enforce_absolute: bool,
) -> Result<(), Error> {
    for (link_path, target) in symlinks {
        let should_check = require_all || (enforce_absolute && target.is_absolute());
        if !should_check {
            continue;
        }
        let target_str = target.to_str().ok_or_else(|| {
            Error::Store(format!("fleet seal gate rejected non-UTF-8 symlink target at '{}'", link_path.display()))
        })?;
        classify_generation_seal_symlink(target_str.as_bytes()).map_err(|reason| {
            Error::Store(format!(
                "fleet seal symlink hygiene rejected '{}' -> '{}': {reason}",
                link_path.display(),
                target_str
            ))
        })?;
    }
    Ok(())
}

fn parse_fleet_tcb_manifest(bytes: &[u8], scope: ManifestScope) -> Result<ParsedFleetTcbManifest, Error> {
    if bytes.len() > MAX_FLEET_TCB_MANIFEST_BYTES {
        return Err(Error::Store(format!(
            "{FLEET_TCB_PINS_FILENAME} size {} exceeds bound {MAX_FLEET_TCB_MANIFEST_BYTES}",
            bytes.len()
        )));
    }
    let raw: RawFleetTcbManifest = serde_json::from_slice(bytes)
        .map_err(|error| Error::Store(format!("parsing {FLEET_TCB_PINS_FILENAME}: {error}")))?;
    if raw.schema != FLEET_TCB_MANIFEST_SCHEMA {
        return Err(Error::Store(format!(
            "invalid {FLEET_TCB_PINS_FILENAME} schema '{}': expected '{FLEET_TCB_MANIFEST_SCHEMA}'",
            raw.schema
        )));
    }
    let manifest_lms_pubkey_bytes =
        validate_optional_lms_pubkey("lms_pubkey_blake3", raw.lms_pubkey_blake3.as_deref())?;
    if raw.bundles.is_empty() {
        return Err(Error::Store(format!("{FLEET_TCB_PINS_FILENAME} must declare at least one .npkg v3 bundle")));
    }
    if raw.bundles.len() > MAX_ADOPT_PATHS {
        return Err(Error::Store(format!(
            "{FLEET_TCB_PINS_FILENAME} bundle count {} exceeds limit {MAX_ADOPT_PATHS}",
            raw.bundles.len()
        )));
    }

    let top_isas = if raw.required_isas.is_empty() {
        Vec::new()
    } else if scope == ManifestScope::FullFourBundleTcb {
        check_dual_isas("manifest", &raw.required_isas)?
    } else {
        raw.required_isas.clone()
    };

    let mut by_filename: BTreeMap<String, FleetTcbBundlePin> = BTreeMap::new();
    for entry in raw.bundles {
        let filename = validate_manifest_bundle_filename(&entry.filename)?;
        if scope == ManifestScope::FullFourBundleTcb && !REQUIRED_FLEET_TCB_BUNDLES.contains(&filename.as_str()) {
            return Err(Error::Store(format!(
                "{FLEET_TCB_PINS_FILENAME} contains unexpected non-canonical bundle '{filename}'"
            )));
        }
        if by_filename.contains_key(&filename) {
            return Err(Error::Store(format!("{FLEET_TCB_PINS_FILENAME} declares duplicate bundle '{filename}'")));
        }

        let blake3_bytes = parse_blake3_hex_32(&format!("bundles[{filename}].blake3"), &entry.blake3)?;
        let bundle_lms_pubkey_bytes = validate_optional_lms_pubkey(
            &format!("bundles[{filename}].lms_pubkey_blake3"),
            entry.lms_pubkey_blake3.as_deref(),
        )?;
        let spec_id_bytes = match entry.spec_id.as_deref() {
            Some(spec_hex) => Some(parse_blake3_hex_32(&format!("bundles[{filename}].spec_id"), spec_hex)?),
            None => None,
        };
        let contract_id_bytes = match entry.contract_id.as_deref() {
            Some(contract_hex) => Some(parse_blake3_hex_32(&format!("bundles[{filename}].contract_id"), contract_hex)?),
            None => None,
        };
        let abi_id_bytes = match entry.abi_id.as_deref() {
            Some(abi_hex) => Some(parse_blake3_hex_32(&format!("bundles[{filename}].abi_id"), abi_hex)?),
            None => None,
        };
        let impl_cert_bytes = match entry.impl_cert.as_deref() {
            Some(cert_hex) => Some(parse_blake3_hex_32(&format!("bundles[{filename}].impl_cert"), cert_hex)?),
            None => None,
        };
        let effective_isas = if scope == ManifestScope::FullFourBundleTcb {
            if entry.isas.is_empty() {
                check_dual_isas(&filename, &top_isas)?
            } else {
                check_dual_isas(&filename, &entry.isas)?
            }
        } else if entry.isas.is_empty() {
            top_isas.clone()
        } else {
            entry.isas
        };
        let default_id = filename.strip_suffix(".npkg").unwrap_or(&filename).to_string();
        let bundle_id = entry.bundle_id.filter(|id| !id.trim().is_empty()).unwrap_or(default_id);

        by_filename.insert(filename.clone(), FleetTcbBundlePin {
            bundle_id,
            filename,
            blake3_hex: entry.blake3,
            blake3_bytes,
            isas: effective_isas,
            dual_isa_kernels: entry.dual_isa_kernels,
            spec_id_bytes,
            contract_id_bytes,
            abi_id_bytes,
            impl_cert_bytes,
            lms_pubkey_blake3_bytes: bundle_lms_pubkey_bytes.or(manifest_lms_pubkey_bytes),
        });
    }

    let ordered_bundles = match scope {
        ManifestScope::FullFourBundleTcb => {
            let mut ordered = Vec::with_capacity(REQUIRED_FLEET_TCB_BUNDLES.len());
            for req_file in REQUIRED_FLEET_TCB_BUNDLES {
                let Some(pin) = by_filename.remove(req_file) else {
                    return Err(Error::Store(format!(
                        "{FLEET_TCB_PINS_FILENAME} missing required Fleet Security TCB bundle '{req_file}'"
                    )));
                };
                ordered.push(pin);
            }
            ordered
        }
        ManifestScope::IngestDirectory => by_filename.into_values().collect(),
    };

    Ok(ParsedFleetTcbManifest {
        schema: raw.schema,
        bundles: ordered_bundles,
    })
}

fn verify_pinned_npkg_file(
    bundle_path: &Path,
    pin: &FleetTcbBundlePin,
    require_even_dual_isa: bool,
) -> Result<(NpkgV3EnvelopeSummary, u64), Error> {
    let bytes = read_regular_bounded_file(bundle_path, NPKG_MAX_FILE_BYTES, &pin.filename)?;
    let summary = verify_npkg_v3_ca_envelope(&bytes, &pin.blake3_bytes).map_err(|reason| {
        Error::Store(format!(
            "fleet seal gate rejected pinned bundle '{}' ({}): {reason} (expected blake3={})",
            pin.filename,
            bundle_path.display(),
            pin.blake3_hex
        ))
    })?;
    if let Some(expected_spec_id) = &pin.spec_id_bytes
        && !ct_eq_32(&summary.spec_id, expected_spec_id)
    {
        return Err(Error::Store(format!(
            "fleet seal gate rejected '{}': header spec_id mismatch against {FLEET_TCB_PINS_FILENAME}",
            pin.filename
        )));
    }
    if let Some(expected_contract_id) = &pin.contract_id_bytes
        && !ct_eq_32(&summary.contract_id, expected_contract_id)
    {
        return Err(Error::Store(format!(
            "fleet seal gate rejected '{}': header contract_id mismatch against {FLEET_TCB_PINS_FILENAME}",
            pin.filename
        )));
    }
    if let Some(expected_abi_id) = &pin.abi_id_bytes
        && !ct_eq_32(&summary.abi_id, expected_abi_id)
    {
        return Err(Error::Store(format!(
            "fleet seal gate rejected '{}': header abi_id mismatch against {FLEET_TCB_PINS_FILENAME}",
            pin.filename
        )));
    }
    if let Some(expected_impl_cert) = &pin.impl_cert_bytes {
        let pack_impl_cert = compute_fleet_tcb_impl_cert_v1(
            &summary.spec_id,
            &summary.contract_id,
            &summary.abi_id,
            &summary.artifact_blake3,
            &summary.exec_text_blake3,
            &summary.proof_table_blake3,
        );
        let ca_impl_cert = pin.lms_pubkey_blake3_bytes.as_ref().map(|lms_pk_b3| {
            compute_fleet_ca_impl_cert_v1(&FleetCaImplCertInputs {
                spec_id: &summary.spec_id,
                contract_id: &summary.contract_id,
                abi_id: &summary.abi_id,
                envelope_blake3: &summary.envelope_blake3,
                exec_text_blake3: &summary.exec_text_blake3,
                proof_table_blake3: &summary.proof_table_blake3,
                lms_pubkey_blake3: lms_pk_b3,
                required_isas: &pin.isas,
            })
        });
        let matches_pack = ct_eq_32(expected_impl_cert, &pack_impl_cert);
        let matches_ca = ca_impl_cert.as_ref().is_some_and(|cert| ct_eq_32(expected_impl_cert, cert));
        if !matches_pack && !matches_ca {
            return Err(Error::Store(format!(
                "fleet seal gate rejected '{}': pin impl_cert mismatch against computed container impl_cert",
                pin.filename
            )));
        }
    }
    if (require_even_dual_isa || pin.dual_isa_kernels.is_some())
        && (!summary.has_x86_64_slice || !summary.has_aarch64_slice)
    {
        return Err(Error::Store(format!(
            "fleet seal gate rejected '{}': fat .npkg v3 NFAT slices missing required dual-ISA x86_64/aarch64 pair",
            pin.filename
        )));
    }
    if (require_even_dual_isa || pin.dual_isa_kernels.is_some()) && !summary.proof_entry_count.is_multiple_of(2) {
        return Err(Error::Store(format!(
            "fleet seal gate rejected '{}': dual-ISA NPTB proof_entry_count {} is odd",
            pin.filename, summary.proof_entry_count
        )));
    }
    let dual_isa_kernels = match pin.dual_isa_kernels {
        Some(declared) => {
            if declared == 0 || declared.checked_mul(2) != Some(u64::from(summary.proof_entry_count)) {
                return Err(Error::Store(format!(
                    "fleet seal gate rejected '{}': declared dual_isa_kernels {declared} disagrees with {} NPTB proof entries",
                    pin.filename, summary.proof_entry_count
                )));
            }
            declared
        }
        None => u64::from(summary.proof_entry_count / 2),
    };
    Ok((summary, dual_isa_kernels))
}

fn verify_unpinned_npkg_file(bundle_path: &Path) -> Result<NpkgV3EnvelopeSummary, Error> {
    let label = bundle_path.file_name().and_then(OsStr::to_str).unwrap_or(".npkg");
    let bytes = read_regular_bounded_file(bundle_path, NPKG_MAX_FILE_BYTES, label)?;
    let self_blake3 = *blake3::hash(&bytes).as_bytes();
    verify_npkg_v3_ca_envelope(&bytes, &self_blake3)
        .map_err(|reason| Error::Store(format!("fleet seal gate rejected '{}': {reason}", bundle_path.display())))
}

fn read_regular_bounded_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, Error> {
    assert!(max_bytes > 0, "file read bound must be positive");
    let meta = fs::symlink_metadata(path)
        .map_err(|error| Error::Store(format!("inspecting {label} at '{}': {error}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(Error::Store(format!("{label} at '{}' must be a regular non-symlink file", path.display())));
    }
    if meta.len() > max_bytes {
        return Err(Error::Store(format!(
            "{label} at '{}' size {} exceeds maximum bound {max_bytes} bytes",
            path.display(),
            meta.len()
        )));
    }

    let file = fs::File::open(path)
        .map_err(|error| Error::Store(format!("opening {label} at '{}': {error}", path.display())))?;
    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|error| Error::Store(format!("reading {label} at '{}': {error}", path.display())))?;
    let actual_len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    if actual_len > max_bytes {
        return Err(Error::Store(format!(
            "{label} at '{}' exceeded maximum bound {max_bytes} bytes during read",
            path.display()
        )));
    }
    Ok(buf)
}

fn parse_blake3_hex_32(field: &str, value: &str) -> Result<[u8; SEAL_BLAKE3_LEN], Error> {
    let valid_chars =
        value.len() == SEAL_BLAKE3_LEN * 2 && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !valid_chars {
        return Err(Error::Store(format!(
            "invalid BLAKE3 hex digest in '{field}': expected 64 lowercase hex characters"
        )));
    }
    let decoded = HEXLOWER
        .decode(value.as_bytes())
        .map_err(|error| Error::Store(format!("decoding BLAKE3 hex digest in '{field}': {error}")))?;
    let digest: [u8; SEAL_BLAKE3_LEN] =
        decoded.try_into().map_err(|_| Error::Store(format!("invalid BLAKE3 byte length in '{field}'")))?;
    if digest == [0u8; SEAL_BLAKE3_LEN] {
        return Err(Error::Store(format!("all-zero BLAKE3 digest is forbidden in '{field}'")));
    }
    Ok(digest)
}

fn validate_optional_lms_pubkey(field: &str, value: Option<&str>) -> Result<Option<[u8; SEAL_BLAKE3_LEN]>, Error> {
    let Some(hex) = value else {
        return Ok(None);
    };
    let parsed = parse_blake3_hex_32(field, hex)?;
    let forbidden = parse_blake3_hex_32("DEV_CI_LMS_PUBKEY_BLAKE3_HEX", DEV_CI_LMS_PUBKEY_BLAKE3_HEX)?;
    if ct_eq_32(&parsed, &forbidden) {
        return Err(Error::Store(format!(
            "{FLEET_TCB_PINS_FILENAME} '{field}' references forbidden CI dev LMS public key"
        )));
    }
    Ok(Some(parsed))
}

fn check_dual_isas(bundle_label: &str, isas: &[String]) -> Result<Vec<String>, Error> {
    let set: BTreeSet<&str> = isas.iter().map(String::as_str).collect();
    for req in REQUIRED_FLEET_TCB_ISAS {
        if !set.contains(req) {
            return Err(Error::Store(format!(
                "{FLEET_TCB_PINS_FILENAME} '{bundle_label}' missing required dual-ISA target '{req}'"
            )));
        }
    }
    let mut ordered = Vec::with_capacity(set.len());
    for req in REQUIRED_FLEET_TCB_ISAS {
        ordered.push(req.to_string());
    }
    for isa in set {
        if !REQUIRED_FLEET_TCB_ISAS.contains(&isa) {
            ordered.push(isa.to_string());
        }
    }
    Ok(ordered)
}

fn validate_manifest_bundle_filename(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(Error::Store(format!(
            "invalid bundle filename '{raw}' in {FLEET_TCB_PINS_FILENAME}: path traversal is forbidden"
        )));
    }
    let as_path = Path::new(trimmed);
    if has_extension_ci(as_path, "unpkg") {
        return Err(Error::Store(format!(
            "{FLEET_TCB_PINS_FILENAME} rejected '{trimmed}': {}",
            SealRejectReason::UnpkgContainerForbidden
        )));
    }
    if !trimmed.ends_with(".npkg") || as_path.file_name() != Some(OsStr::new(trimmed)) {
        return Err(Error::Store(format!(
            "invalid bundle filename '{trimmed}' in {FLEET_TCB_PINS_FILENAME}: expected single '<name>.npkg' basename"
        )));
    }
    Ok(trimmed.to_string())
}

fn has_extension_ci(path: &Path, expected_ext: &str) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|ext| ext.eq_ignore_ascii_case(expected_ext))
}

#[cfg(test)]
pub(crate) mod tests {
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
            assert_static_elf64: false,
            verify_elf_arch: None,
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
            assert_static_elf64: false,
            verify_elf_arch: None,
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
            assert_static_elf64: false,
            verify_elf_arch: None,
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
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("invalid name must fail");
        assert!(bad_name.to_string().contains("invalid Nix store name"));

        let traversal = add_path_to_store(&store, &AddPathRequest {
            source_path: &temp.path().join("sub/../real.txt"),
            name: "real.txt",
            export: false,
            assert_static_elf64: false,
            verify_elf_arch: None,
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
                assert_static_elf64: false,
                verify_elf_arch: None,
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
            assert_static_elf64: false,
            verify_elf_arch: None,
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
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("tampered existing export must fail closed");
        assert!(err.to_string().contains("differs from expected NAR content"));
    }

    pub(crate) fn build_valid_fat_npkg_v3_fixture(proof_entry_count: u32, seed: u8) -> (Vec<u8>, [u8; 32]) {
        use crunch_attestation_core::fleet_seal_gate::FLAG_ELF_DYN;
        use crunch_attestation_core::fleet_seal_gate::FLAG_FAT_MULTI_ISA;
        use crunch_attestation_core::fleet_seal_gate::FLAG_HAS_EXEC_TEXT;
        use crunch_attestation_core::fleet_seal_gate::FLAG_HAS_PROOF_TABLE;
        use crunch_attestation_core::fleet_seal_gate::NFAT_HEADER_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NFAT_MAGIC;
        use crunch_attestation_core::fleet_seal_gate::NFAT_RECORD_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NFAT_SLICE_ALIGN_8;
        use crunch_attestation_core::fleet_seal_gate::NLD1_HEADER_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NLD1_HEADER_PREFIX_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NLD1_MAGIC;
        use crunch_attestation_core::fleet_seal_gate::NLD1_VERSION;
        use crunch_attestation_core::fleet_seal_gate::NPKG_MAGIC_V3;
        use crunch_attestation_core::fleet_seal_gate::NPKG_PAGE_SIZE;
        use crunch_attestation_core::fleet_seal_gate::NPKG_PROOF_ALIGN_8;
        use crunch_attestation_core::fleet_seal_gate::NPKG_PROOF_ENTRY_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NPKG_PROOF_TABLE_HEADER_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NPKG_PROOF_TABLE_MAGIC;
        use crunch_attestation_core::fleet_seal_gate::NPKG_SYM_NAME_MAX;
        use crunch_attestation_core::fleet_seal_gate::NPKG_SYMTAB_ENTRY_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NPKG_V3_DEPTH_SPEC_VERIFIED;
        use crunch_attestation_core::fleet_seal_gate::NPKG_V3_HEADER_BYTES;
        use crunch_attestation_core::fleet_seal_gate::NPKG_VERSION_V3;
        use crunch_attestation_core::fleet_seal_gate::compute_nld1_payload_blake3;
        use crunch_attestation_core::fleet_seal_gate::compute_npkg_v3_ext_header_blake3;

        fn align_up(v: usize, align: usize) -> usize {
            let rem = v % align;
            if rem == 0 { v } else { v + (align - rem) }
        }

        fn write_nul_padded(dst: &mut [u8], text: &str) {
            dst.fill(0);
            let bytes = text.as_bytes();
            assert!(bytes.len() < dst.len());
            dst[..bytes.len()].copy_from_slice(bytes);
        }

        fn build_elf64_dyn(e_machine: u16, code: &[u8]) -> Vec<u8> {
            let text_off = 0x1000usize;
            let mut elf = vec![0u8; text_off + code.len()];
            elf[0..4].copy_from_slice(b"\x7fELF");
            elf[4] = 2;
            elf[5] = 1;
            elf[6] = 1;
            elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
            elf[18..20].copy_from_slice(&e_machine.to_le_bytes());
            elf[20..24].copy_from_slice(&1u32.to_le_bytes());
            elf[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
            elf[32..40].copy_from_slice(&64u64.to_le_bytes());
            elf[52..54].copy_from_slice(&64u16.to_le_bytes());
            elf[54..56].copy_from_slice(&56u16.to_le_bytes());
            elf[56..58].copy_from_slice(&2u16.to_le_bytes());
            let code_len = u64::try_from(code.len()).unwrap();
            // PHDR 0: PT_LOAD (PF_R | PF_X = 5)
            elf[64..68].copy_from_slice(&1u32.to_le_bytes());
            elf[68..72].copy_from_slice(&5u32.to_le_bytes());
            elf[72..80].copy_from_slice(&0x1000u64.to_le_bytes());
            elf[80..88].copy_from_slice(&0x1000u64.to_le_bytes());
            elf[88..96].copy_from_slice(&0x1000u64.to_le_bytes());
            elf[96..104].copy_from_slice(&code_len.to_le_bytes());
            elf[104..112].copy_from_slice(&code_len.to_le_bytes());
            elf[112..120].copy_from_slice(&NPKG_PAGE_SIZE.to_le_bytes());
            // PHDR 1: PT_GNU_STACK (PF_R | PF_W = 6)
            elf[120..124].copy_from_slice(&0x6474_e551u32.to_le_bytes());
            elf[124..128].copy_from_slice(&6u32.to_le_bytes());
            elf[text_off..text_off + code.len()].copy_from_slice(code);
            elf
        }

        fn build_nld1(seed: u8, tag: u32) -> Vec<u8> {
            let payload = [
                0x91u8.wrapping_add(seed),
                (tag & 0xFF) as u8,
                0x01,
                0x02,
                0x03,
                0x04,
                0x05,
                0x06,
            ];
            let mut blob = vec![0u8; NLD1_HEADER_BYTES + payload.len()];
            blob[0..4].copy_from_slice(&NLD1_MAGIC);
            blob[4..6].copy_from_slice(&NLD1_VERSION.to_le_bytes());
            blob[8..40].copy_from_slice(&[seed.wrapping_add(0x33); 32]);
            blob[40..44].copy_from_slice(&1u32.to_le_bytes());
            blob[44..48].copy_from_slice(&1u32.to_le_bytes());
            blob[48..52].copy_from_slice(&1u32.to_le_bytes());
            blob[52..56].copy_from_slice(&1u32.to_le_bytes());
            blob[60..64].copy_from_slice(&1u32.to_le_bytes());
            blob[NLD1_HEADER_BYTES..].copy_from_slice(&payload);
            let prefix: [u8; NLD1_HEADER_PREFIX_BYTES] = blob[0..NLD1_HEADER_PREFIX_BYTES].try_into().unwrap();
            let p_b3 = compute_nld1_payload_blake3(&prefix, &payload);
            blob[NLD1_HEADER_PREFIX_BYTES..NLD1_HEADER_BYTES].copy_from_slice(&p_b3);
            blob
        }

        assert!(proof_entry_count >= 2 && proof_entry_count.is_multiple_of(2));
        let kernels = proof_entry_count / 2;
        let spec_id = [seed.wrapping_add(1); 32];
        let contract_id = [seed.wrapping_add(2); 32];
        let abi_id = [seed.wrapping_add(3); 32];
        let metadata = format!("{{\"schema\":\"fleet-tcb-npkg-v3/v1\",\"seed\":{seed}}}");
        let metadata_bytes = metadata.as_bytes();

        struct SymFixture {
            name: String,
            isa_str: &'static str,
            wire_id: u32,
            off: u32,
            sz: u32,
            nld1: Vec<u8>,
        }
        let mut exec_text = Vec::new();
        let mut x86_concat = Vec::new();
        let mut a64_concat = Vec::new();
        let mut syms: Vec<SymFixture> = Vec::with_capacity(proof_entry_count as usize);

        for i in 0..kernels {
            let code = [0xB8u8, seed.wrapping_add(i as u8), 0x00, 0x00, 0x00, 0xC3];
            let off = u32::try_from(exec_text.len()).unwrap();
            exec_text.extend_from_slice(&code);
            x86_concat.extend_from_slice(&code);
            syms.push(SymFixture {
                name: format!("tcb_k{i}"),
                isa_str: "x86_64-avx2",
                wire_id: 2,
                off,
                sz: code.len() as u32,
                nld1: build_nld1(seed, i * 2),
            });
        }
        let aligned = align_up(exec_text.len(), 4);
        exec_text.resize(aligned, 0);
        for i in 0..kernels {
            let code = [0x00u8, seed.wrapping_add(i as u8), 0x80, 0xD2, 0xC0, 0x03, 0x5F, 0xD6];
            let off = u32::try_from(exec_text.len()).unwrap();
            exec_text.extend_from_slice(&code);
            a64_concat.extend_from_slice(&code);
            syms.push(SymFixture {
                name: format!("tcb_k{i}"),
                isa_str: "aarch64-neon",
                wire_id: 4,
                off,
                sz: code.len() as u32,
                nld1: build_nld1(seed.wrapping_add(1), i * 2 + 1),
            });
        }

        let x86_elf = build_elf64_dyn(62, &x86_concat);
        let a64_elf = build_elf64_dyn(183, &a64_concat);
        let nfat_dir_end = NFAT_HEADER_BYTES + 2 * NFAT_RECORD_BYTES;
        let mut payload = vec![0u8; nfat_dir_end];
        payload[0..8].copy_from_slice(&NFAT_MAGIC);
        payload[8..12].copy_from_slice(&2u32.to_le_bytes());
        for (idx, (wire_id, elf)) in [(2u32, x86_elf.as_slice()), (4u32, a64_elf.as_slice())].into_iter().enumerate() {
            let off = align_up(payload.len(), NFAT_SLICE_ALIGN_8 as usize);
            payload.resize(off, 0);
            payload.extend_from_slice(elf);
            let rec = NFAT_HEADER_BYTES + idx * NFAT_RECORD_BYTES;
            payload[rec..rec + 4].copy_from_slice(&wire_id.to_le_bytes());
            payload[rec + 8..rec + 16].copy_from_slice(&(off as u64).to_le_bytes());
            payload[rec + 16..rec + 24].copy_from_slice(&(elf.len() as u64).to_le_bytes());
            payload[rec + 32..rec + 64].copy_from_slice(blake3::hash(elf).as_bytes());
        }

        let mut symtab = vec![0u8; syms.len() * (NPKG_SYMTAB_ENTRY_BYTES as usize)];
        for (idx, sym) in syms.iter().enumerate() {
            let base = idx * (NPKG_SYMTAB_ENTRY_BYTES as usize);
            write_nul_padded(&mut symtab[base..base + NPKG_SYM_NAME_MAX], &sym.name);
            symtab[base + 64..base + 68].copy_from_slice(&sym.off.to_le_bytes());
            symtab[base + 68..base + 72].copy_from_slice(&sym.sz.to_le_bytes());
            symtab[base + 72..base + 76].copy_from_slice(&64u32.to_le_bytes());
            write_nul_padded(&mut symtab[base + 80..base + 128], sym.isa_str);
        }

        let pt_dir_end = (NPKG_PROOF_TABLE_HEADER_BYTES as usize) + syms.len() * (NPKG_PROOF_ENTRY_BYTES as usize);
        let mut proof_table = vec![0u8; pt_dir_end];
        proof_table[0..8].copy_from_slice(&NPKG_PROOF_TABLE_MAGIC);
        proof_table[8..12].copy_from_slice(&proof_entry_count.to_le_bytes());
        for (idx, sym) in syms.iter().enumerate() {
            let nld1_off = align_up(proof_table.len(), NPKG_PROOF_ALIGN_8 as usize);
            proof_table.resize(nld1_off, 0);
            proof_table.extend_from_slice(&sym.nld1);
            let e = (NPKG_PROOF_TABLE_HEADER_BYTES as usize) + idx * (NPKG_PROOF_ENTRY_BYTES as usize);
            let sym_rx = &exec_text[(sym.off as usize)..(sym.off as usize) + (sym.sz as usize)];
            proof_table[e..e + 32].copy_from_slice(&spec_id);
            proof_table[e + 32..e + 64].copy_from_slice(&contract_id);
            proof_table[e + 64..e + 96].copy_from_slice(&abi_id);
            proof_table[e + 96..e + 128].copy_from_slice(blake3::hash(sym_rx).as_bytes());
            proof_table[e + 128..e + 160].copy_from_slice(blake3::hash(&sym.nld1).as_bytes());
            proof_table[e + 160..e + 168].copy_from_slice(&(nld1_off as u64).to_le_bytes());
            proof_table[e + 168..e + 176].copy_from_slice(&(sym.nld1.len() as u64).to_le_bytes());
            proof_table[e + 176..e + 180].copy_from_slice(&64u32.to_le_bytes());
            proof_table[e + 180..e + 184].copy_from_slice(&sym.wire_id.to_le_bytes());
            proof_table[e + 184..e + 188].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());
            write_nul_padded(&mut proof_table[e + 192..e + 256], &format!("Noble.Fleet.{}.refines", sym.name));
        }

        let mut buf = vec![0u8; NPKG_V3_HEADER_BYTES];
        let pt_off = buf.len();
        buf.extend_from_slice(&proof_table);
        let symtab_off = align_up(buf.len(), 8);
        buf.resize(symtab_off, 0);
        buf.extend_from_slice(&symtab);
        let metadata_off = align_up(buf.len(), 8);
        buf.resize(metadata_off, 0);
        buf.extend_from_slice(metadata_bytes);
        let exec_text_off = align_up(buf.len(), NPKG_PAGE_SIZE as usize);
        buf.resize(exec_text_off, 0);
        buf.extend_from_slice(&exec_text);
        let payload_off = align_up(buf.len(), NPKG_PAGE_SIZE as usize);
        buf.resize(payload_off, 0);
        buf.extend_from_slice(&payload);
        let total_len = buf.len();

        let empty_b3 = *blake3::hash(&[]).as_bytes();
        let payload_b3 = *blake3::hash(&payload).as_bytes();
        buf[0..8].copy_from_slice(&NPKG_MAGIC_V3);
        buf[8..12].copy_from_slice(&NPKG_VERSION_V3.to_le_bytes());
        let flags = FLAG_HAS_EXEC_TEXT | FLAG_ELF_DYN | FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE;
        buf[12..16].copy_from_slice(&flags.to_le_bytes());
        buf[16..48].copy_from_slice(&spec_id);
        buf[48..80].copy_from_slice(&contract_id);
        buf[80..112].copy_from_slice(&abi_id);
        buf[112..144].copy_from_slice(&payload_b3);
        buf[144..152].copy_from_slice(&(symtab_off as u64).to_le_bytes());
        buf[152..156].copy_from_slice(&proof_entry_count.to_le_bytes());
        buf[156..160].copy_from_slice(&NPKG_SYMTAB_ENTRY_BYTES.to_le_bytes());
        buf[160..168].copy_from_slice(&(metadata_off as u64).to_le_bytes());
        buf[168..176].copy_from_slice(&(metadata_bytes.len() as u64).to_le_bytes());
        buf[176..184].copy_from_slice(&(payload_off as u64).to_le_bytes());
        buf[184..192].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        buf[192..200].copy_from_slice(&(exec_text_off as u64).to_le_bytes());
        buf[200..208].copy_from_slice(&(exec_text.len() as u64).to_le_bytes());
        buf[240..248].copy_from_slice(&(total_len as u64).to_le_bytes());
        buf[256..288].copy_from_slice(blake3::hash(&symtab).as_bytes());
        buf[288..320].copy_from_slice(blake3::hash(metadata_bytes).as_bytes());
        buf[320..352].copy_from_slice(&payload_b3);
        buf[352..384].copy_from_slice(blake3::hash(&exec_text).as_bytes());
        buf[384..416].copy_from_slice(&empty_b3);
        buf[416..448].copy_from_slice(&empty_b3);

        buf[512..520].copy_from_slice(&(pt_off as u64).to_le_bytes());
        buf[520..528].copy_from_slice(&(proof_table.len() as u64).to_le_bytes());
        buf[528..532].copy_from_slice(&proof_entry_count.to_le_bytes());
        buf[532..536].copy_from_slice(&NPKG_PROOF_ENTRY_BYTES.to_le_bytes());
        buf[536..540].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());

        let pt_b3 = *blake3::hash(&buf[pt_off..pt_off + proof_table.len()]).as_bytes();
        buf[544..576].copy_from_slice(&pt_b3);
        let ext_hdr: [u8; 64] = buf[512..576].try_into().unwrap();
        let ext_b3 = compute_npkg_v3_ext_header_blake3(&ext_hdr);
        buf[448..480].copy_from_slice(&ext_b3);
        let hdr_b3 = *blake3::hash(&buf[0..480]).as_bytes();
        buf[480..512].copy_from_slice(&hdr_b3);

        let digest = *blake3::hash(&buf).as_bytes();
        (buf, digest)
    }

    fn seed_valid_four_bundle_tcb_dir(dir: &Path) {
        fs::create_dir_all(dir).expect("mkdir tcb dir");
        let specs: [(&str, &str, u32, u8); 4] = [
            ("fleet-crypto-tcb", "fleet-crypto-tcb.npkg", 20, 0x10),
            ("fleet-gatekeeper-compositor-tcb", "fleet-gatekeeper-compositor-tcb.npkg", 5, 0x20),
            ("fleet-storage-sqlite-tcb", "fleet-storage-sqlite-tcb.npkg", 3, 0x30),
            ("fleet-decision-antilockout-tcb", "fleet-decision-antilockout-tcb.npkg", 4, 0x40),
        ];
        let mut bundles = Vec::with_capacity(4);
        for (bundle_id, filename, kernels, seed) in specs {
            let (bytes, digest) = build_valid_fat_npkg_v3_fixture(kernels * 2, seed);
            fs::write(dir.join(filename), &bytes).expect("write tcb npkg");
            bundles.push(serde_json::json!({
                "bundle_id": bundle_id,
                "filename": filename,
                "blake3": HEXLOWER.encode(&digest),
                "isas": ["x86_64", "aarch64"],
                "dual_isa_kernels": kernels,
            }));
        }
        let manifest = serde_json::json!({
            "schema": FLEET_TCB_MANIFEST_SCHEMA,
            "required_isas": ["x86_64", "aarch64"],
            "bundles": bundles,
        });
        fs::write(dir.join(FLEET_TCB_PINS_FILENAME), serde_json::to_vec_pretty(&manifest).unwrap())
            .expect("write fleet-tcb-pins.json");
    }

    #[tokio::test]
    async fn add_path_admits_valid_fat_npkg_v3_and_fleet_tcb_pins_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let output_dir = temp.path().join("nix-store");
        let store = open_test_store(temp.path(), "/nix/store", output_dir.clone()).await;

        let tcb_dir = temp.path().join("noble-fleet-tcb-v3");
        seed_valid_four_bundle_tcb_dir(&tcb_dir);

        // Allowed generation-seal symlinks (/dev/null mask and /nix/store/<non-empty>) must pass.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/dev/null", tcb_dir.join("masked-unit")).expect("create /dev/null mask");
            std::os::unix::fs::symlink(
                "/nix/store/00000000000000000000000000000001-tcb-ref",
                tcb_dir.join("store-ref"),
            )
            .expect("create /nix/store symlink");
        }

        let res = add_path_to_store(&store, &AddPathRequest {
            source_path: &tcb_dir,
            name: "noble-fleet-tcb-v3",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect("valid fat .npkg v3 + fleet-tcb-pins.json directory must be admitted");
        assert!(res.store_path.starts_with("/nix/store/"));
        assert!(res.store_path.ends_with("-noble-fleet-tcb-v3"));
        assert!(res.exported);

        let report = verify_fleet_tcb_ca_dir(&tcb_dir).expect("verify_fleet_tcb_ca_dir must pass");
        assert_eq!(report.schema, VERIFY_TCB_REPORT_SCHEMA);
        assert_eq!(report.status, "verified");
        assert!(!report.manifest_root_pinned);
        assert!(!report.nld1_cic_replayed);
        assert!(!report.lms_signature_verified);
        assert_eq!(report.non_claims.len(), 3);
        assert_eq!(report.bundle_count, 4);
        assert_eq!(report.total_dual_isa_kernels, 32);

        // Pinning the manifest root via expected_manifest_blake3 sets manifest_root_pinned = true.
        let pinned_report =
            verify_fleet_tcb_ca_dir_with_expected_manifest_blake3(&tcb_dir, Some(&report.manifest_blake3))
                .expect("pinned manifest root must pass");
        assert!(pinned_report.manifest_root_pinned);
        assert!(!pinned_report.nld1_cic_replayed);
        assert!(!pinned_report.lms_signature_verified);
        assert_eq!(pinned_report.non_claims.len(), 2);

        // Mismatched expected_manifest_blake3 fails closed.
        let wrong_manifest_b3 = "ff".repeat(32);
        let mismatch_err = verify_fleet_tcb_ca_dir_with_expected_manifest_blake3(&tcb_dir, Some(&wrong_manifest_b3))
            .expect_err("manifest BLAKE3 mismatch must fail closed");
        assert!(mismatch_err.to_string().contains("BLAKE3 mismatch"), "unexpected error: {mismatch_err}");
    }

    #[test]
    fn verify_tcb_enforces_impl_cert_and_rejects_dev_lms_key_and_dot_store_symlinks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ca_dir = temp.path().join("impl-cert-tcb");
        fs::create_dir_all(&ca_dir).expect("mkdir");

        let prod_lms_b3 = HEXLOWER.encode(blake3::hash(b"onix-fleet-prod-hss-root-v1").as_bytes());
        let specs: [(&str, &str, u32, u8); 4] = [
            ("fleet-crypto-tcb", "fleet-crypto-tcb.npkg", 2, 0x11),
            ("fleet-gatekeeper-compositor-tcb", "fleet-gatekeeper-compositor-tcb.npkg", 2, 0x22),
            ("fleet-storage-sqlite-tcb", "fleet-storage-sqlite-tcb.npkg", 2, 0x33),
            ("fleet-decision-antilockout-tcb", "fleet-decision-antilockout-tcb.npkg", 2, 0x44),
        ];
        let mut bundles = Vec::with_capacity(4);
        for (bundle_id, filename, kernels, seed) in specs {
            let (bytes, digest) = build_valid_fat_npkg_v3_fixture(kernels * 2, seed);
            let summary = verify_npkg_v3_ca_envelope(&bytes, &digest).expect("valid fixture");
            let impl_cert = compute_fleet_tcb_impl_cert_v1(
                &summary.spec_id,
                &summary.contract_id,
                &summary.abi_id,
                &summary.artifact_blake3,
                &summary.exec_text_blake3,
                &summary.proof_table_blake3,
            );
            fs::write(ca_dir.join(filename), &bytes).expect("write npkg");
            bundles.push(serde_json::json!({
                "bundle_id": bundle_id,
                "filename": filename,
                "blake3": HEXLOWER.encode(&digest),
                "spec_id": HEXLOWER.encode(&summary.spec_id),
                "contract_id": HEXLOWER.encode(&summary.contract_id),
                "abi_id": HEXLOWER.encode(&summary.abi_id),
                "impl_cert": HEXLOWER.encode(&impl_cert),
                "lms_pubkey_blake3": prod_lms_b3,
                "isas": ["x86_64", "aarch64"],
                "dual_isa_kernels": kernels,
            }));
        }
        let manifest = serde_json::json!({
            "schema": FLEET_TCB_MANIFEST_SCHEMA,
            "required_isas": ["x86_64", "aarch64"],
            "lms_pubkey_blake3": prod_lms_b3,
            "bundles": bundles,
        });
        fs::write(ca_dir.join(FLEET_TCB_PINS_FILENAME), serde_json::to_vec_pretty(&manifest).unwrap())
            .expect("write manifest");

        verify_fleet_tcb_ca_dir(&ca_dir).expect("valid impl_cert and prod lms key must pass");

        // Tamper pin.impl_cert -> FAIL CLOSED.
        let mut bad_cert_manifest = manifest.clone();
        bad_cert_manifest["bundles"][0]["impl_cert"] = serde_json::json!("aa".repeat(32));
        fs::write(ca_dir.join(FLEET_TCB_PINS_FILENAME), serde_json::to_vec_pretty(&bad_cert_manifest).unwrap())
            .expect("write bad impl_cert manifest");
        let err = verify_fleet_tcb_ca_dir(&ca_dir).expect_err("tampered impl_cert must fail closed");
        assert!(err.to_string().contains("impl_cert mismatch"), "unexpected error: {err}");

        // Forbidden dev-CI LMS pubkey -> FAIL CLOSED.
        let mut dev_key_manifest = manifest.clone();
        dev_key_manifest["lms_pubkey_blake3"] = serde_json::json!(DEV_CI_LMS_PUBKEY_BLAKE3_HEX);
        fs::write(ca_dir.join(FLEET_TCB_PINS_FILENAME), serde_json::to_vec_pretty(&dev_key_manifest).unwrap())
            .expect("write dev key manifest");
        let dev_err = verify_fleet_tcb_ca_dir(&ca_dir).expect_err("dev CI LMS pubkey must fail closed");
        assert!(dev_err.to_string().contains("forbidden CI dev LMS public key"), "unexpected error: {dev_err}");

        // Restore valid manifest, then test `/nix/store/.` and `/nix/store//` symlinks fail closed.
        fs::write(ca_dir.join(FLEET_TCB_PINS_FILENAME), serde_json::to_vec_pretty(&manifest).unwrap())
            .expect("restore manifest");
        #[cfg(unix)]
        for bad_target in ["/nix/store/.", "/nix/store//", "/nix/store/./foo"] {
            let link = ca_dir.join("bad-store-link");
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(bad_target, &link).expect("create symlink");
            let sym_err = verify_fleet_tcb_ca_dir(&ca_dir).expect_err("bad store symlink must fail closed");
            assert!(sym_err.to_string().contains("symlink"), "unexpected error for {bad_target}: {sym_err}");
            fs::remove_file(&link).expect("cleanup symlink");
        }
    }

    #[tokio::test]
    async fn add_path_fails_closed_on_tampered_npkg_v3_unpkg_and_legacy_v1_v2() {
        use crunch_attestation_core::fleet_seal_gate::FLAG_ELF_EXEC;
        use crunch_attestation_core::fleet_seal_gate::FLAG_HAS_EXEC_TEXT;
        use crunch_attestation_core::fleet_seal_gate::FLAG_HAS_PROOF_TABLE;
        use crunch_attestation_core::fleet_seal_gate::NPKG_MAGIC_V1;
        use crunch_attestation_core::fleet_seal_gate::NPKG_MAGIC_V2;
        use crunch_attestation_core::fleet_seal_gate::NPKG_V3_HEADER_BYTES;
        use crunch_attestation_core::fleet_seal_gate::UNPKG_MAGIC;
        use crunch_attestation_core::fleet_seal_gate::compute_npkg_v3_ext_header_blake3;

        let temp = tempfile::tempdir().expect("tempdir");
        let store = open_test_store(temp.path(), "/nix/store", temp.path().join("store")).await;

        // 1. 1-byte tampered `.npkg` v3 inside a `fleet-tcb-pins.json` directory -> FAIL CLOSED.
        let tampered_dir = temp.path().join("tampered-tcb");
        seed_valid_four_bundle_tcb_dir(&tampered_dir);
        let tampered_file = tampered_dir.join("fleet-decision-antilockout-tcb.npkg");
        let mut tampered_bytes = fs::read(&tampered_file).expect("read bundle");
        let last_idx = tampered_bytes.len() - 1;
        tampered_bytes[last_idx] ^= 0x01;
        fs::write(&tampered_file, &tampered_bytes).expect("write 1-byte tampered bundle");

        let tamper_err = add_path_to_store(&store, &AddPathRequest {
            source_path: &tampered_dir,
            name: "tampered-tcb",
            export: false,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("1-byte tampered .npkg v3 must fail closed");
        assert!(tamper_err.to_string().contains("BLAKE3 digest mismatch"), "unexpected tamper error: {tamper_err}");
        assert!(verify_fleet_tcb_ca_dir(&tampered_dir).is_err());

        // 2. `.unpkg` file inside a directory AND standalone `.unpkg` file -> FAIL CLOSED.
        let unpkg_dir = temp.path().join("unpkg-dir");
        fs::create_dir_all(&unpkg_dir).expect("mkdir unpkg");
        let mut unpkg_bytes = vec![0u8; NPKG_V3_HEADER_BYTES + 64];
        unpkg_bytes[0..8].copy_from_slice(&UNPKG_MAGIC);
        let unpkg_path = unpkg_dir.join("dev-artifact.unpkg");
        fs::write(&unpkg_path, &unpkg_bytes).expect("write .unpkg");

        let unpkg_dir_err = add_path_to_store(&store, &AddPathRequest {
            source_path: &unpkg_dir,
            name: "unpkg-dir",
            export: false,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err(".unpkg directory must fail closed");
        assert!(unpkg_dir_err.to_string().contains(".unpkg"), "unexpected unpkg dir error: {unpkg_dir_err}");

        let unpkg_file_err = add_path_to_store(&store, &AddPathRequest {
            source_path: &unpkg_path,
            name: "dev-artifact.unpkg",
            export: false,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("standalone .unpkg file must fail closed");
        assert!(unpkg_file_err.to_string().contains(".unpkg"), "unexpected unpkg file error: {unpkg_file_err}");

        // Disguised `.unpkg` magic renamed to `.npkg` -> FAIL CLOSED.
        let disguised_dir = temp.path().join("disguised-unpkg");
        fs::create_dir_all(&disguised_dir).expect("mkdir disguised");
        fs::write(disguised_dir.join("sneaky.npkg"), &unpkg_bytes).expect("write disguised unpkg");
        let disguised_err = add_path_to_store(&store, &AddPathRequest {
            source_path: &disguised_dir,
            name: "disguised-unpkg",
            export: false,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("UNPK magic renamed to .npkg must fail closed");
        assert!(disguised_err.to_string().contains(".unpkg"), "unexpected disguised error: {disguised_err}");

        // 3. Legacy v1 and v2 `.npkg` containers -> FAIL CLOSED.
        for (label, magic, version) in [("v1", NPKG_MAGIC_V1, 1u32), ("v2", NPKG_MAGIC_V2, 2u32)] {
            let legacy_dir = temp.path().join(format!("legacy-{label}"));
            fs::create_dir_all(&legacy_dir).expect("mkdir legacy");
            let mut legacy_bytes = vec![0u8; NPKG_V3_HEADER_BYTES + 64];
            legacy_bytes[0..8].copy_from_slice(&magic);
            legacy_bytes[8..12].copy_from_slice(&version.to_le_bytes());
            fs::write(legacy_dir.join(format!("legacy-{label}.npkg")), &legacy_bytes).expect("write legacy npkg");

            let legacy_err = add_path_to_store(&store, &AddPathRequest {
                source_path: &legacy_dir,
                name: &format!("legacy-{label}"),
                export: false,
                assert_static_elf64: false,
                verify_elf_arch: None,
                signing_key: None,
            })
            .await
            .expect_err("legacy v1/v2 .npkg must fail closed");
            assert!(
                legacy_err.to_string().contains(&format!("legacy .npkg v{version}")),
                "unexpected legacy error: {legacy_err}"
            );
        }

        // 4. Non-fat `.npkg` v3 (missing FLAG_FAT_MULTI_ISA) -> FAIL CLOSED.
        let non_fat_dir = temp.path().join("non-fat-v3");
        fs::create_dir_all(&non_fat_dir).expect("mkdir non-fat");
        let (mut non_fat, _) = build_valid_fat_npkg_v3_fixture(2, 0x77);
        let flags_no_fat = FLAG_HAS_EXEC_TEXT | FLAG_ELF_EXEC | FLAG_HAS_PROOF_TABLE;
        non_fat[12..16].copy_from_slice(&flags_no_fat.to_le_bytes());
        let ext_hdr: [u8; 64] = non_fat[512..576].try_into().unwrap();
        let ext_b3 = compute_npkg_v3_ext_header_blake3(&ext_hdr);
        non_fat[448..480].copy_from_slice(&ext_b3);
        let hdr_b3 = *blake3::hash(&non_fat[0..480]).as_bytes();
        non_fat[480..512].copy_from_slice(&hdr_b3);
        fs::write(non_fat_dir.join("single-isa.npkg"), &non_fat).expect("write non-fat npkg");
        let non_fat_err = add_path_to_store(&store, &AddPathRequest {
            source_path: &non_fat_dir,
            name: "non-fat-v3",
            export: false,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("non-fat .npkg v3 must fail closed");
        assert!(non_fat_err.to_string().contains("FLAG_FAT_MULTI_ISA"), "unexpected non-fat error: {non_fat_err}");

        // 5. Symlink escape inside a Fleet TCB directory -> FAIL CLOSED.
        #[cfg(unix)]
        {
            let escape_dir = temp.path().join("symlink-escape-tcb");
            seed_valid_four_bundle_tcb_dir(&escape_dir);
            std::os::unix::fs::symlink("/etc/passwd", escape_dir.join("bad-link")).expect("create escape symlink");
            let sym_err = add_path_to_store(&store, &AddPathRequest {
                source_path: &escape_dir,
                name: "symlink-escape-tcb",
                export: false,
                assert_static_elf64: false,
                verify_elf_arch: None,
                signing_key: None,
            })
            .await
            .expect_err("symlink escape in Fleet TCB directory must fail closed");
            assert!(sym_err.to_string().contains("symlink"), "unexpected symlink error: {sym_err}");
        }
    }

    #[tokio::test]
    async fn renamed_unpkg_and_npkg_containers_rejected_by_magic_sniffing_and_materialize_before_put() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).expect("mkdir store");
        let store = open_test_store(temp.path(), "/nix/store", store_dir.clone()).await;

        // 1. Renamed UNPKG container (`payload.bin` with UNPK\x01 or UNPKG\x01 magic) fails closed!
        for (idx, magic) in [UNPKG_MAGIC.as_slice(), b"UNPKG\x01\x00\x00".as_slice()].iter().enumerate() {
            let renamed_file = temp.path().join(format!("payload-{idx}.bin"));
            let mut bytes = vec![0u8; 64];
            bytes[..magic.len()].copy_from_slice(magic);
            fs::write(&renamed_file, &bytes).expect("write renamed unpkg");
            let err = add_path_to_store(&store, &AddPathRequest {
                source_path: &renamed_file,
                name: "disguised-unpkg",
                export: false,
                assert_static_elf64: false,
                verify_elf_arch: None,
                signing_key: None,
            })
            .await
            .expect_err("renamed UNPKG file must fail closed via magic sniffing");
            assert!(err.to_string().contains("unconditionally forbidden"), "unexpected error: {err}");

            let renamed_dir = temp.path().join(format!("disguised-dir-{idx}"));
            fs::create_dir_all(&renamed_dir).expect("mkdir dir");
            fs::write(renamed_dir.join("innocent.dat"), &bytes).expect("write nested unpkg");
            let dir_err = add_path_to_store(&store, &AddPathRequest {
                source_path: &renamed_dir,
                name: "disguised-dir",
                export: false,
                assert_static_elf64: false,
                verify_elf_arch: None,
                signing_key: None,
            })
            .await
            .expect_err("nested renamed UNPKG file must fail closed via magic sniffing");
            assert!(dir_err.to_string().contains("unconditionally forbidden"), "unexpected dir error: {dir_err}");
        }

        // 2. Renamed legacy/corrupt NPKG container (`payload.bin` with NPKG\x01/02/03) fails closed!
        for (idx, magic) in [NPKG_MAGIC_V1, NPKG_MAGIC_V2, NPKG_MAGIC_V3].iter().enumerate() {
            let renamed_npkg = temp.path().join(format!("disguised-npkg-{idx}.bin"));
            let mut bytes = vec![0u8; 64];
            bytes[..8].copy_from_slice(magic);
            fs::write(&renamed_npkg, &bytes).expect("write renamed npkg");
            assert!(
                add_path_to_store(&store, &AddPathRequest {
                    source_path: &renamed_npkg,
                    name: "disguised-npkg",
                    export: false,
                    assert_static_elf64: false,
                    verify_elf_arch: None,
                    signing_key: None,
                })
                .await
                .is_err(),
                "renamed NPKG v{} file must fail closed via magic sniffing",
                idx + 1
            );
        }

        // 3. Materialize-before-put: if target output path already contains conflicting bytes,
        //    add_path_to_store fails AND does NOT commit PathInfo into pathinfo.redb!
        let src_file = temp.path().join("good-file.txt");
        fs::write(&src_file, b"expected-good-content").expect("write src");
        let tmp_blob = Arc::new(MemoryBlobService::default());
        let tmp_dir = Arc::new(
            RedbDirectoryService::new_temporary("precalc".to_string(), RedbDirectoryServiceConfig {
                path: None,
                cache_size: None,
                read_only: false,
            })
            .unwrap(),
        );
        let node = ingest_path::<_, _, _, &[u8]>(tmp_blob.clone(), tmp_dir.clone(), &src_file, None).await.unwrap();
        let summary = calculate_nar_digests(&node, tmp_blob, tmp_dir).await.unwrap();
        let expected_sp = derive_nix_fixed_nar_store_path("mat-before-put", &summary.nar_sha256, "/nix/store").unwrap();

        // Pre-populate conflicting content at output_dir/<expected_sp>.
        fs::write(store_dir.join(expected_sp.to_string()), b"corrupt-preexisting").expect("seed conflict");

        let mat_err = add_path_to_store(&store, &AddPathRequest {
            source_path: &src_file,
            name: "mat-before-put",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("conflicting materialized destination must fail");
        assert!(mat_err.to_string().contains("differs from expected NAR content"), "unexpected err: {mat_err}");
        assert!(
            store.pathinfo_service().get(*expected_sp.digest()).await.unwrap().is_none(),
            "PathInfo must NOT be committed to redb when materialization fails"
        );

        // 4. Rollback cleanup on persist_or_verify_added_path failure: (a) Newly materialized read-only
        //    directory tree MUST be removed if PathInfo commit fails.
        let src_tree = temp.path().join("rollback-tree");
        fs::create_dir_all(src_tree.join("sub")).expect("mkdir src tree");
        fs::write(src_tree.join("sub/data.txt"), b"rollback-payload").expect("write tree data");
        let tree_blob = Arc::new(MemoryBlobService::default());
        let tree_dir = Arc::new(
            RedbDirectoryService::new_temporary("precalc-tree".to_string(), RedbDirectoryServiceConfig {
                path: None,
                cache_size: None,
                read_only: false,
            })
            .unwrap(),
        );
        let tree_node =
            ingest_path::<_, _, _, &[u8]>(tree_blob.clone(), tree_dir.clone(), &src_tree, None).await.unwrap();
        let tree_summary = calculate_nar_digests(&tree_node, tree_blob, tree_dir).await.unwrap();
        let tree_sp = derive_nix_fixed_nar_store_path("rollback-tree", &tree_summary.nar_sha256, "/nix/store").unwrap();

        // Seed a conflicting PathInfo in redb (same digest, mismatched nar_sha256) while disk is absent.
        let conflicting_pi = PathInfo {
            store_path: tree_sp.clone(),
            node: tree_node.clone(),
            references: Vec::new(),
            nar_size: tree_summary.nar_size,
            nar_sha256: [0xFFu8; 32],
            signatures: Vec::new(),
            deriver: None,
            ca: None,
        };
        store.pathinfo_service().put(conflicting_pi.clone()).await.unwrap();
        let tree_dest = store_dir.join(tree_sp.to_string());
        assert!(!tree_dest.exists());

        let persist_fail = add_path_to_store(&store, &AddPathRequest {
            source_path: &src_tree,
            name: "rollback-tree",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("conflicting PathInfo must fail persist_or_verify_added_path");
        assert!(persist_fail.to_string().contains("conflicts with ingested NAR content"));
        assert!(
            !tree_dest.exists(),
            "newly materialized path '{}' must be cleaned up when persist_or_verify_added_path fails",
            tree_dest.display()
        );

        //    (b) Pre-existing valid path on disk MUST NOT be deleted when persist_or_verify_added_path
        // fails!
        fs::create_dir_all(tree_dest.join("sub")).expect("pre-create dest tree");
        fs::write(tree_dest.join("sub/data.txt"), b"rollback-payload").expect("pre-write dest data");
        let persist_fail_existing = add_path_to_store(&store, &AddPathRequest {
            source_path: &src_tree,
            name: "rollback-tree",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect_err("conflicting PathInfo must still fail when path already exists on disk");
        assert!(persist_fail_existing.to_string().contains("conflicts with ingested NAR content"));
        assert!(
            tree_dest.join("sub/data.txt").is_file(),
            "pre-existing path on disk must NEVER be deleted on persist_or_verify_added_path error"
        );
    }

    #[tokio::test]
    async fn add_path_to_store_discovers_and_persists_embedded_store_references() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).expect("mkdir store");
        let store_dir_str = store_dir.to_str().expect("utf8 store dir");
        let store = open_test_store(temp.path(), store_dir_str, store_dir.clone()).await;

        // Seed two realistic store dependencies (e.g., glibc + gcc-lib) under the store root.
        let dep_glibc = "pqyiidz5mi73wv5f91d48s9plcqyj5bz-glibc-2.44-57";
        let dep_gcclib = "7a2cjhcgzyym5zaz6m4fksw47qvm150w-gcc-16.2.0-lib";
        let dep_unused = "00000000000000000000000000000000-unused-dep";
        fs::create_dir_all(store_dir.join(dep_glibc).join("lib")).expect("mkdir glibc");
        fs::create_dir_all(store_dir.join(dep_gcclib).join("lib")).expect("mkdir gcclib");
        fs::create_dir_all(store_dir.join(dep_unused)).expect("mkdir unused");

        // Build a synthetic binary + tree embedding both store paths (like PT_INTERP & DT_RUNPATH).
        let app_dir = temp.path().join("mantle-pkg");
        fs::create_dir_all(app_dir.join("bin")).expect("mkdir bin");
        let mut fake_elf = b"\x7fELF\x02\x01\x01\x00".to_vec();
        fake_elf.extend_from_slice(format!("{store_dir_str}/{dep_glibc}/lib/ld-linux-x86-64.so.2\0").as_bytes());
        fake_elf.extend_from_slice(format!("{store_dir_str}/{dep_gcclib}/lib\0").as_bytes());
        fs::write(app_dir.join("bin/mantle"), &fake_elf).expect("write synthetic elf");

        let added = add_path_to_store(&store, &AddPathRequest {
            source_path: &app_dir,
            name: "mantle-test-bin",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect("add_path_to_store");

        let basename = Path::new(&added.store_path).file_name().and_then(|n| n.to_str()).expect("store path basename");
        let sp = StorePath::<String>::from_bytes(basename.as_bytes()).expect("parse store path");
        let pi = store.pathinfo_service().get(*sp.digest()).await.expect("get pathinfo").expect("persisted pathinfo");

        let persisted_refs: Vec<String> = pi.references.iter().map(ToString::to_string).collect();
        assert_eq!(
            persisted_refs,
            vec![dep_gcclib.to_string(), dep_glibc.to_string()],
            "add_path_to_store must persist sorted deduplicated embedded store references into PathInfo"
        );
        assert!(
            pi.ca.is_none(),
            "PathInfo.ca must be None when external store references are present for C++ Nix checkCA() compatibility"
        );
        assert!(crate::path_identity::require_ca_path_identity(&pi, store_dir_str).is_ok());

        // Empty-reference ingest must still persist ca: Some(CAHash::Nar(...)) and pass identity check.
        let plain_file = temp.path().join("plain-no-refs.txt");
        fs::write(&plain_file, b"no store references here\n").expect("write plain");
        let plain_added = add_path_to_store(&store, &AddPathRequest {
            source_path: &plain_file,
            name: "plain-no-refs",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect("add plain file");
        let plain_base = Path::new(&plain_added.store_path).file_name().and_then(|n| n.to_str()).expect("plain base");
        let plain_sp = StorePath::<String>::from_bytes(plain_base.as_bytes()).expect("parse plain sp");
        let plain_pi = store.pathinfo_service().get(*plain_sp.digest()).await.expect("get plain pi").expect("plain pi");
        assert!(plain_pi.references.is_empty());
        assert!(plain_pi.ca.is_some());
        assert!(crate::path_identity::require_ca_path_identity(&plain_pi, store_dir_str).is_ok());
    }

    #[tokio::test]
    async fn add_path_to_store_handles_shared_store_output_dirs_and_reingest_reference_upgrade() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_dir = temp.path().join("logical-store");
        let output_dir = temp.path().join("materialized-out");
        fs::create_dir_all(&store_dir).expect("mkdir store_dir");
        fs::create_dir_all(&output_dir).expect("mkdir output_dir");
        let store_dir_str = store_dir.to_str().expect("utf8 store dir");
        let store = open_test_store(temp.path(), store_dir_str, output_dir.clone()).await;

        // Place the EXACT same dependency StorePath in BOTH distinct store_dir and output_dir.
        // Merging them MUST remain Unique (never falsely Ambiguous!).
        let dep_shared = "pqyiidz5mi73wv5f91d48s9plcqyj5bz-glibc-2.44-57";
        fs::create_dir_all(store_dir.join(dep_shared)).expect("mkdir dep in store_dir");
        fs::create_dir_all(output_dir.join(dep_shared)).expect("mkdir dep in output_dir");

        let src = temp.path().join("app-with-shared-dep");
        fs::create_dir_all(&src).expect("mkdir src");
        fs::write(src.join("bin"), format!("{store_dir_str}/{dep_shared}/lib/libc.so.6\n")).expect("write bin");

        // First ingest: succeeds without false Ambiguous error, records dep_shared and ca: None.
        let first = add_path_to_store(&store, &AddPathRequest {
            source_path: &src,
            name: "shared-dep-app",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect("first add_path_to_store");
        assert!(!first.already_present);
        let base = Path::new(&first.store_path).file_name().and_then(|n| n.to_str()).expect("base");
        let sp = StorePath::<String>::from_bytes(base.as_bytes()).expect("sp");
        let pi1 = store.pathinfo_service().get(*sp.digest()).await.expect("get pi1").expect("pi1");
        assert_eq!(pi1.references.iter().map(ToString::to_string).collect::<Vec<_>>(), vec![dep_shared.to_string()]);
        assert!(pi1.ca.is_none());

        // Simulate a legacy PathInfo record persisted before reference scanning (`references: []`, `ca:
        // Some(...)`).
        let mut legacy_pi = pi1.clone();
        legacy_pi.references.clear();
        legacy_pi.ca = Some(CAHash::Nar(NixHash::Sha256(legacy_pi.nar_sha256)));
        store.pathinfo_service().put(legacy_pi).await.expect("seed legacy pi");

        // Re-ingest same path: must stay idempotent (already_present == true) AND upgrade legacy empty
        // references!
        let second = add_path_to_store(&store, &AddPathRequest {
            source_path: &src,
            name: "shared-dep-app",
            export: true,
            assert_static_elf64: false,
            verify_elf_arch: None,
            signing_key: None,
        })
        .await
        .expect("second add_path_to_store");
        assert!(second.already_present);
        assert_eq!(second.store_path, first.store_path);
        let pi2 = store.pathinfo_service().get(*sp.digest()).await.expect("get pi2").expect("pi2");
        assert_eq!(pi2.references.iter().map(ToString::to_string).collect::<Vec<_>>(), vec![dep_shared.to_string()]);
        assert!(pi2.ca.is_none(), "upgraded PathInfo with external references must clear ca");
    }
}
