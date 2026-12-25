//! Mantle-native streaming store archive transport.
//!
//! The pure layer validates frame order, deterministic export planning, prefix
//! binding, signature policy, and import action selection. The shell layer owns
//! PathInfo lookup, NAR rendering/ingest, filesystem materialization, and
//! reader/writer streaming.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use nix_compat::narinfo::Signature;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::StorePathRef;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use snix_castore::Node;
use snix_store::nar::NarCalculationService;
use snix_store::nar::SimpleRenderer;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::ReadBuf;

use crate::Error;
use crate::export::export_castore_to_disk;
use crate::handle::StoreHandle;
use crate::path_identity::require_ca_path_identity;

pub const ARCHIVE_FORMAT_NAME: &str = "mantle-store-archive-v1";
pub const ARCHIVE_VERSION: u32 = 1;
pub const ARCHIVE_COMPATIBILITY: &str = "mantle-native; nario-v2 byte compatibility unproven";
const MANTLE_FUZZING_ENABLED: bool = matches!(
    option_env!("MANTLE_FUZZING"),
    Some(value) if !value.is_empty() && !matches!(value.as_bytes(), b"0")
);
pub const MAX_ARCHIVE_RECORDS: usize = if MANTLE_FUZZING_ENABLED { 16 } else { 1_000_000 };
pub const MAX_ARCHIVE_METADATA_BYTES: usize = if MANTLE_FUZZING_ENABLED { 64 * 1_024 } else { 1_048_576 };
pub const ARCHIVE_IO_BUFFER_BYTES: usize = 65_536;

const INITIAL_ARCHIVE_REPORT_CAPACITY: usize = 64;
const ARCHIVE_MAGIC: &[u8] = b"mantle-store-archive-v1\n";
const FRAME_LEN_BYTES: usize = 4;
const TEMP_ARCHIVE_RENDER_DIR: &str = "archive-render-tmp";
const HASH_HEX_BYTES: usize = 64;
const SHA256_DIGEST_BYTES: usize = 32;
const STORE_PATH_DIGEST_BYTES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveExportOptions {
    pub trust_unsigned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveImportOptions {
    pub trust_unsigned: bool,
    pub trusted_public_keys: Vec<VerifyingKey>,
    pub materialize: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveExportReport {
    pub exported_count: u32,
    pub total_payload_bytes: u64,
    pub paths: Vec<ArchivePathSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveImportReport {
    pub imported_count: u32,
    pub skipped_already_present_count: u32,
    pub total_payload_bytes: u64,
    pub paths: Vec<ArchivePathSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveListReport {
    pub store_prefix: String,
    pub record_count: u32,
    pub total_payload_bytes: u64,
    pub compatibility: String,
    pub paths: Vec<ArchiveListedPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchivePathSummary {
    pub store_path: String,
    pub nar_size: u64,
    pub nar_sha256_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveListedPath {
    pub store_path: String,
    pub nar_size: u64,
    pub nar_sha256_hex: String,
    pub references: Vec<String>,
    pub signatures: Vec<String>,
    pub reference_count: u32,
    pub signature_count: u32,
    pub deriver: Option<String>,
    pub ca: Option<String>,
    pub root: bool,
    pub payload_blake3: String,
}

/// Bounded wire frames keep large path frames boxed to minimize enum footprint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "kebab-case")]
enum ArchiveFrame {
    Header(ArchiveHeaderFrame),
    Path(Box<ArchivePathFrame>),
    End(ArchiveEndFrame),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveHeaderFrame {
    format: String,
    version: u32,
    store_prefix: String,
    record_count: u32,
    roots: Vec<String>,
    compatibility: String,
    payload_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchivePathFrame {
    path_info: PathInfo,
    root: bool,
    payload_len: u64,
    payload_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveEndFrame {
    record_count: u32,
    total_payload_bytes: u64,
    payload_len: u64,
}

impl ArchiveFrame {
    fn payload_len(&self) -> u64 {
        match self {
            Self::Header(frame) => frame.payload_len,
            Self::Path(frame) => frame.payload_len,
            Self::End(frame) => frame.payload_len,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveImportAction {
    Import,
    SkipExisting,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveImportDecision {
    pub action: ArchiveImportAction,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveImportFacts {
    pub is_local_present: bool,
    pub is_store_prefix_matching: bool,
    pub are_signatures_trusted: bool,
}

pub fn plan_archive_import_action(record: &ArchiveListedPath, facts: ArchiveImportFacts) -> ArchiveImportDecision {
    assert!(!record.store_path.is_empty(), "archive import record path must be present");
    assert_eq!(record.nar_sha256_hex.len(), HASH_HEX_BYTES, "nar sha256 hex must be canonical length");
    if !facts.is_store_prefix_matching {
        return ArchiveImportDecision {
            action: ArchiveImportAction::Reject,
            reason: "store-prefix-mismatch",
        };
    }
    if !facts.are_signatures_trusted {
        return ArchiveImportDecision {
            action: ArchiveImportAction::Reject,
            reason: "untrusted-signature",
        };
    }
    if facts.is_local_present {
        return ArchiveImportDecision {
            action: ArchiveImportAction::SkipExisting,
            reason: "already-present",
        };
    }
    ArchiveImportDecision {
        action: ArchiveImportAction::Import,
        reason: "missing-locally",
    }
}

pub async fn export_store_archive<W: AsyncWrite + Unpin + Send>(
    handle: &StoreHandle,
    roots: &[PathInfo],
    writer: &mut W,
    options: &ArchiveExportOptions,
) -> Result<ArchiveExportReport, Error> {
    assert!(roots.len() <= MAX_ARCHIVE_RECORDS, "archive root count exceeds limit");
    assert!(!handle.store_dir().is_empty(), "archive store prefix must not be empty");
    if roots.is_empty() {
        return Err(Error::Export("archive export requires at least one root PathInfo".to_string()));
    }
    handle.revalidate_overlay_bases()?;

    let planned = plan_export_closure(handle, roots, options).await?;
    let root_set = roots.iter().map(|pi| pi.store_path.to_string()).collect::<BTreeSet<_>>();
    let record_count = checked_record_count(planned.len())?;
    let root_labels = root_set.iter().cloned().collect::<Vec<_>>();

    writer.write_all(ARCHIVE_MAGIC).await.map_err(write_archive_error("writing archive magic"))?;
    write_frame(
        writer,
        &ArchiveFrame::Header(ArchiveHeaderFrame {
            format: ARCHIVE_FORMAT_NAME.to_string(),
            version: ARCHIVE_VERSION,
            store_prefix: handle.store_dir().to_string(),
            record_count,
            roots: root_labels,
            compatibility: ARCHIVE_COMPATIBILITY.to_string(),
            payload_len: 0,
        }),
    )
    .await?;

    let mut archive_state = ArchiveExportReport {
        exported_count: 0,
        total_payload_bytes: 0,
        paths: Vec::with_capacity(planned.len()),
    };

    for path_info in &planned {
        handle.revalidate_overlay_bases()?;
        let rendered = render_payload_to_temp(handle, path_info).await?;
        let canonical_path_info = canonicalize_export_path_info(path_info, options);
        write_frame(
            writer,
            &ArchiveFrame::Path(Box::new(ArchivePathFrame {
                path_info: canonical_path_info,
                root: root_set.contains(&path_info.store_path.to_string()),
                payload_len: rendered.payload_len,
                payload_blake3: rendered.payload_blake3.clone(),
            })),
        )
        .await?;
        copy_payload_file(writer, &rendered.path).await?;
        remove_rendered_payload(&rendered.path).await;
        handle.revalidate_overlay_bases()?;

        archive_state.exported_count = archive_state.exported_count.saturating_add(1);
        archive_state.total_payload_bytes = archive_state.total_payload_bytes.saturating_add(rendered.payload_len);
        archive_state.paths.push(summary_for_pathinfo(path_info));
    }

    write_frame(
        writer,
        &ArchiveFrame::End(ArchiveEndFrame {
            record_count: archive_state.exported_count,
            total_payload_bytes: archive_state.total_payload_bytes,
            payload_len: 0,
        }),
    )
    .await?;
    writer.flush().await.map_err(write_archive_error("flushing archive"))?;
    handle.revalidate_overlay_bases()?;

    Ok(archive_state)
}

pub async fn list_store_archive<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ArchiveListReport, Error> {
    read_magic(reader).await?;
    let header = read_header(reader).await?;
    let planned_path_count = archive_record_capacity(header.record_count)?;
    assert!(header.store_prefix.starts_with('/'));
    assert!(planned_path_count <= MAX_ARCHIVE_RECORDS);
    let mut list_result = ArchiveListReport {
        store_prefix: header.store_prefix,
        record_count: header.record_count,
        total_payload_bytes: 0,
        compatibility: header.compatibility,
        paths: Vec::with_capacity(planned_path_count.min(INITIAL_ARCHIVE_REPORT_CAPACITY)),
    };

    let mut seen = BTreeSet::new();
    for _record_index in 0..=MAX_ARCHIVE_RECORDS {
        let frame = read_frame(reader).await?;
        match frame {
            ArchiveFrame::Path(path_frame) => {
                if list_result.paths.len() >= MAX_ARCHIVE_RECORDS {
                    return Err(Error::Store(format!("archive record count exceeded {MAX_ARCHIVE_RECORDS}")));
                }
                let listed = listed_path_from_frame(&path_frame)?;
                if !seen.insert(listed.store_path.clone()) {
                    return Err(Error::Store(format!("archive contains duplicate path record {}", listed.store_path)));
                }
                drain_payload(reader, &path_frame).await?;
                list_result.total_payload_bytes =
                    list_result.total_payload_bytes.saturating_add(path_frame.payload_len);
                list_result.paths.push(listed);
            }
            ArchiveFrame::End(end) => {
                validate_end_frame(&list_result, &end)?;
                return Ok(list_result);
            }
            ArchiveFrame::Header(_) => {
                return Err(Error::Store("archive header frame repeated after first frame".to_string()));
            }
        }
    }

    Err(Error::Store("archive ended without end marker".to_string()))
}

pub async fn import_store_archive<R: AsyncRead + Unpin + Send>(
    handle: &StoreHandle,
    reader: &mut R,
    options: &ArchiveImportOptions,
) -> Result<ArchiveImportReport, Error> {
    assert!(!handle.store_dir().is_empty());
    assert!(handle.store_dir().starts_with('/'));
    if !handle.backend().profile().unsigned_admission && options.trust_unsigned {
        return Err(Error::Store(format!(
            "{}-trust-unsigned-unsupported: backend requires signatures",
            handle.backend().as_str()
        )));
    }
    handle.revalidate_overlay_bases()?;
    handle.preflight_casita_archive_trust(&options.trusted_public_keys)?;
    read_magic(reader).await?;
    let header = read_header(reader).await?;
    validate_header_store_prefix(&header, handle.store_dir())?;

    let planned_path_count = archive_record_capacity(header.record_count)?;
    let mut archive_state = ArchiveImportReport {
        imported_count: 0,
        skipped_already_present_count: 0,
        total_payload_bytes: 0,
        paths: Vec::with_capacity(planned_path_count.min(INITIAL_ARCHIVE_REPORT_CAPACITY)),
    };
    let mut seen = BTreeSet::new();

    for _record_index in 0..=MAX_ARCHIVE_RECORDS {
        let frame = read_frame(reader).await?;
        match frame {
            ArchiveFrame::Path(path_frame) => {
                if seen.len() >= MAX_ARCHIVE_RECORDS {
                    return Err(Error::Store(format!("archive record count exceeded {MAX_ARCHIVE_RECORDS}")));
                }
                let listed = listed_path_from_frame(&path_frame)?;
                if !seen.insert(listed.store_path.clone()) {
                    return Err(Error::Store(format!("archive contains duplicate path record {}", listed.store_path)));
                }
                handle.revalidate_overlay_bases()?;
                let mut context = ArchiveImportContext {
                    handle,
                    options,
                    result: &mut archive_state,
                };
                import_or_skip_path(
                    reader,
                    ArchiveImportRecord {
                        path_frame: *path_frame,
                        listed,
                    },
                    &mut context,
                )
                .await?;
                handle.revalidate_overlay_bases()?;
            }
            ArchiveFrame::End(end) => {
                validate_import_end(&archive_state, &end, header.record_count)?;
                handle.revalidate_overlay_bases()?;
                return Ok(archive_state);
            }
            ArchiveFrame::Header(_) => {
                return Err(Error::Store("archive header frame repeated after first frame".to_string()));
            }
        }
    }

    Err(Error::Store("archive ended without end marker".to_string()))
}

async fn plan_export_closure(
    handle: &StoreHandle,
    roots: &[PathInfo],
    options: &ArchiveExportOptions,
) -> Result<Vec<PathInfo>, Error> {
    assert!(!roots.is_empty());
    assert!(roots.len() <= MAX_ARCHIVE_RECORDS);
    let mut selected = BTreeMap::<String, PathInfo>::new();
    let mut queue = VecDeque::<StorePath<String>>::new();
    for root in roots {
        // A supplied Casita selector is not store authority. Resolving it
        // verifies the envelope and rehydrates content in a fresh session.
        if handle.backend() == crate::StoreBackend::Casita {
            let current = load_pathinfo(handle.pathinfo_service().as_ref(), &root.store_path).await?;
            if current != *root {
                return Err(Error::Export(format!("archive export root changed: {}", root.store_path)));
            }
        }
        validate_export_candidate(root, options, handle).await?;
        insert_export_candidate(&mut selected, &mut queue, root.clone())?;
    }

    while let Some(next) = queue.pop_front() {
        let key = next.to_string();
        let path_info = selected
            .get(&key)
            .cloned()
            .ok_or_else(|| Error::Export(format!("internal archive closure miss for {key}")))?;
        for reference in &path_info.references {
            if selected.contains_key(&reference.to_string()) {
                continue;
            }
            let referenced = load_pathinfo(handle.pathinfo_service().as_ref(), reference).await?;
            validate_export_candidate(&referenced, options, handle).await?;
            insert_export_candidate(&mut selected, &mut queue, referenced)?;
        }
    }

    assert!(selected.len() <= MAX_ARCHIVE_RECORDS, "archive closure size exceeds limit");
    Ok(selected.into_values().collect())
}

fn insert_export_candidate(
    selected: &mut BTreeMap<String, PathInfo>,
    queue: &mut VecDeque<StorePath<String>>,
    path_info: PathInfo,
) -> Result<(), Error> {
    if selected.len() >= MAX_ARCHIVE_RECORDS {
        return Err(Error::Export(format!("archive closure exceeded {MAX_ARCHIVE_RECORDS} records")));
    }
    let store_path = path_info.store_path.clone();
    selected.insert(store_path.to_string(), path_info);
    queue.push_back(store_path);
    Ok(())
}

// r[impl store_transports.archive_export_closure]
async fn validate_export_candidate(
    path_info: &PathInfo,
    options: &ArchiveExportOptions,
    handle: &StoreHandle,
) -> Result<(), Error> {
    assert!(!path_info.store_path.name().is_empty(), "archive path name must not be empty");
    if path_info.signatures.is_empty() && !options.trust_unsigned {
        return Err(Error::Export(format!(
            "archive export refuses unsigned path {} without trust_unsigned",
            path_info.store_path
        )));
    }
    if !handle.castore_has_content(&path_info.node).await? {
        return Err(Error::Export(format!("archive export missing payload for {}", path_info.store_path)));
    }
    require_ca_path_identity(path_info, handle.store_dir()).map_err(Error::Export)?;
    require_current_final_nar_facts(path_info, handle).await.map_err(Error::Export)
}

async fn require_current_final_nar_facts(path_info: &PathInfo, handle: &StoreHandle) -> Result<(), String> {
    assert!(path_info.nar_size > 0, "archive PathInfo NAR size must be positive");
    assert_eq!(path_info.nar_sha256.len(), SHA256_DIGEST_BYTES);
    let renderer = SimpleRenderer::new(handle.blob_service(), handle.directory_service());
    let (observed_size, observed_sha256) = renderer
        .calculate_nar(&path_info.node)
        .await
        .map_err(|error| format!("rendering final NAR for {}: {error}", path_info.store_path))?;
    if observed_size != path_info.nar_size || observed_sha256 != path_info.nar_sha256 {
        return Err(format!(
            "stale final NAR facts for {}: recorded size {} sha256 {}, observed size {} sha256 {}",
            path_info.store_path,
            path_info.nar_size,
            data_encoding::HEXLOWER.encode(&path_info.nar_sha256),
            observed_size,
            data_encoding::HEXLOWER.encode(&observed_sha256),
        ));
    }
    Ok(())
}

async fn load_pathinfo(pathinfo: &dyn PathInfoService, store_path: &StorePath<String>) -> Result<PathInfo, Error> {
    assert!(!store_path.name().is_empty());
    assert_eq!(store_path.digest().len(), STORE_PATH_DIGEST_BYTES);
    let loaded = pathinfo
        .get(*store_path.digest())
        .await
        .map_err(|err| Error::PathInfoService(format!("loading closure member {store_path}: {err}")))?;
    let Some(loaded) = loaded else {
        return Err(Error::MissingClosureFacts {
            path: store_path.clone(),
            store_dir: nix_compat::store_path::STORE_DIR.to_string(),
            detail: "PathInfo missing for archive export".to_string(),
        });
    };
    if loaded.store_path != *store_path {
        return Err(Error::PathInfoService(format!(
            "PathInfo digest collision for {store_path}: stored path was {}",
            loaded.store_path
        )));
    }
    Ok(loaded)
}

struct RenderedPayload {
    path: PathBuf,
    payload_len: u64,
    payload_blake3: String,
}

async fn render_payload_to_temp(handle: &StoreHandle, path_info: &PathInfo) -> Result<RenderedPayload, Error> {
    assert!(!handle.state_dir().as_os_str().is_empty());
    assert!(!path_info.store_path.name().is_empty());
    let temp_dir = handle.state_dir().join(TEMP_ARCHIVE_RENDER_DIR);
    tokio::fs::create_dir_all(&temp_dir)
        .await
        .map_err(|err| Error::Export(format!("creating archive temp dir {}: {err}", temp_dir.display())))?;
    let temp_path = temp_dir.join(format!("{}.nar", path_info.store_path));
    let temp_file = tokio::fs::File::create(&temp_path)
        .await
        .map_err(|err| Error::Export(format!("creating archive payload {}: {err}", temp_path.display())))?;
    let mut writer = HashingAsyncWriter::new(tokio::io::BufWriter::new(temp_file));
    handle.render_nar(&path_info.node, &mut writer).await?;
    writer.flush().await.map_err(write_archive_error("flushing archive payload"))?;
    let (payload_len, payload_blake3) = writer.finish();
    if payload_len != path_info.nar_size {
        return Err(Error::Export(format!(
            "rendered NAR size mismatch for {}: rendered {payload_len}, PathInfo {}",
            path_info.store_path, path_info.nar_size
        )));
    }
    Ok(RenderedPayload {
        path: temp_path,
        payload_len,
        payload_blake3,
    })
}

async fn copy_payload_file<W: AsyncWrite + Unpin>(writer: &mut W, payload_path: &std::path::Path) -> Result<(), Error> {
    let mut file = tokio::fs::File::open(payload_path)
        .await
        .map_err(|err| Error::Export(format!("opening archive payload {}: {err}", payload_path.display())))?;
    tokio::io::copy(&mut file, writer)
        .await
        .map_err(|err| Error::Export(format!("copying archive payload {}: {err}", payload_path.display())))?;
    Ok(())
}

async fn remove_rendered_payload(payload_path: &std::path::Path) {
    match tokio::fs::remove_file(payload_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(path = %payload_path.display(), error = %error, "failed to remove rendered archive payload")
        }
    }
}

struct ArchiveImportRecord {
    path_frame: ArchivePathFrame,
    listed: ArchiveListedPath,
}

struct ArchiveImportContext<'a> {
    handle: &'a StoreHandle,
    options: &'a ArchiveImportOptions,
    result: &'a mut ArchiveImportReport,
}

// r[impl store_transports.archive_import_idempotent]
async fn import_or_skip_path<R: AsyncRead + Unpin + Send>(
    reader: &mut R,
    record: ArchiveImportRecord,
    context: &mut ArchiveImportContext<'_>,
) -> Result<(), Error> {
    assert!(!record.listed.store_path.is_empty());
    assert!(!context.handle.store_dir().is_empty());
    require_ca_path_identity(&record.path_frame.path_info, context.handle.store_dir()).map_err(Error::Store)?;
    if !context.handle.backend().profile().unsigned_admission && record.path_frame.path_info.signatures.is_empty() {
        return Err(Error::Store(format!(
            "{}-signer-untrusted: {} is unsigned",
            context.handle.backend().as_str(),
            record.listed.store_path
        )));
    }
    let local_state = local_archive_path_state(context.handle, &record.path_frame.path_info).await?;
    let (is_local_present, writable_local) = match local_state {
        LocalArchivePathState::ConflictingMetadata => {
            return Err(Error::Store(format!(
                "local PathInfo for {} conflicts with archive metadata",
                record.listed.store_path
            )));
        }
        LocalArchivePathState::PresentWritable(local) => (true, Some(local)),
        LocalArchivePathState::PresentReadOnlyBase => (true, None),
        LocalArchivePathState::Missing => (false, None),
    };
    let facts = ArchiveImportFacts {
        is_local_present,
        is_store_prefix_matching: true,
        are_signatures_trusted: signatures_trusted(
            &record.path_frame.path_info,
            context.handle.store_dir(),
            context.options,
        ),
    };
    let decision = plan_archive_import_action(&record.listed, facts);
    match decision.action {
        ArchiveImportAction::SkipExisting => {
            drain_payload(reader, &record.path_frame).await?;
            if let Some(local) = writable_local
                && let Some(enriched) = enrich_local_path_info(
                    &local,
                    &record.path_frame.path_info,
                    context.handle.store_dir(),
                    context.options,
                )
            {
                context.handle.pathinfo_service().put(enriched).await.map_err(|err| {
                    Error::PathInfoService(format!("enriching local PathInfo for {}: {err}", record.listed.store_path))
                })?;
            }
            context.result.skipped_already_present_count =
                context.result.skipped_already_present_count.saturating_add(1);
            Ok(())
        }
        ArchiveImportAction::Reject => {
            Err(Error::Store(format!("archive record {} rejected: {}", record.listed.store_path, decision.reason)))
        }
        ArchiveImportAction::Import => import_missing_path(reader, record, context).await,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalArchivePathState {
    Missing,
    PresentWritable(Box<PathInfo>),
    PresentReadOnlyBase,
    ConflictingMetadata,
}

fn path_info_content_matches(local: &PathInfo, incoming: &PathInfo) -> bool {
    local.store_path == incoming.store_path
        && local.node == incoming.node
        && local.nar_size == incoming.nar_size
        && local.nar_sha256 == incoming.nar_sha256
        && local.references == incoming.references
        && local.ca == incoming.ca
}

fn enrich_local_path_info(
    local: &PathInfo,
    incoming: &PathInfo,
    store_dir: &str,
    options: &ArchiveImportOptions,
) -> Option<PathInfo> {
    assert!(path_info_content_matches(local, incoming), "enrichment requires identical PathInfo content");
    assert!(!store_dir.is_empty());
    assert!(store_dir.starts_with('/'));
    let verified_incoming = verified_trusted_signatures(incoming, store_dir, &options.trusted_public_keys);
    if verified_incoming.is_empty() {
        return None;
    }

    let mut enriched = local.clone();
    let mut changed = false;

    for signature in verified_incoming {
        if !enriched.signatures.contains(&signature) {
            enriched.signatures.push(signature);
            changed = true;
        }
    }

    if enriched.deriver.is_none()
        && let Some(deriver) = incoming.deriver.clone()
    {
        enriched.deriver = Some(deriver);
        changed = true;
    }

    if !changed {
        return None;
    }

    enriched.signatures.sort_by_key(|signature| signature.to_string());
    enriched.signatures.dedup();
    assert!(path_info_content_matches(local, &enriched), "enrichment must preserve PathInfo content identity");
    Some(enriched)
}

async fn local_archive_path_state(handle: &StoreHandle, path_info: &PathInfo) -> Result<LocalArchivePathState, Error> {
    assert!(!path_info.store_path.name().is_empty(), "archive import path name must not be empty");
    assert_eq!(path_info.store_path.digest().len(), STORE_PATH_DIGEST_BYTES);
    let local_read = handle
        .pathinfo_service()
        .get_with_layer(*path_info.store_path.digest())
        .await
        .map_err(|err| Error::PathInfoService(format!("checking local archive import path: {err}")))?;
    let Some(local_read) = local_read else {
        return Ok(LocalArchivePathState::Missing);
    };
    let layer_index = local_read.layer_index;
    let local = local_read.value;
    if local.store_path != path_info.store_path {
        return Err(Error::PathInfoService(format!(
            "PathInfo digest collision for {}: stored path was {}",
            path_info.store_path, local.store_path
        )));
    }
    if !path_info_content_matches(&local, path_info) {
        return Ok(LocalArchivePathState::ConflictingMetadata);
    }
    if handle.castore_has_content(&local.node).await? {
        require_current_final_nar_facts(&local, handle)
            .await
            .map_err(|message| Error::Store(format!("archive import rejects local {message}")))?;
        if layer_index == 0 {
            return Ok(LocalArchivePathState::PresentWritable(Box::new(local)));
        }
        return Ok(LocalArchivePathState::PresentReadOnlyBase);
    }
    Ok(LocalArchivePathState::Missing)
}

async fn import_missing_path<R: AsyncRead + Unpin + Send>(
    reader: &mut R,
    record: ArchiveImportRecord,
    context: &mut ArchiveImportContext<'_>,
) -> Result<(), Error> {
    assert!(!record.listed.store_path.is_empty());
    assert!(!context.handle.store_dir().is_empty());
    let blob_service = context.handle.blob_service();
    let directory_service = context.handle.directory_service();
    let mut payload_reader = Blake3AsyncReader::new(reader.take(record.path_frame.payload_len));
    let expected_ca_content_hash = None;
    let (node, actual_nar_sha256, actual_nar_size_bytes) = ingest_nar_and_hash(
        blob_service.clone(),
        directory_service.clone(),
        &mut payload_reader,
        &expected_ca_content_hash,
    )
    .await
    .map_err(|err| Error::Store(format!("ingesting archive payload for {}: {err}", record.listed.store_path)))?;
    let (bytes_read, payload_blake3) = payload_reader.finish();
    validate_imported_payload(&record.path_frame, ImportedPayloadObservation {
        node: &node,
        nar_sha256: actual_nar_sha256,
        nar_size_bytes: actual_nar_size_bytes,
        bytes_read,
        payload_blake3: &payload_blake3,
    })?;

    let mut accepted_path_info = record.path_frame.path_info.clone();
    accepted_path_info.node = node.clone();
    context.handle.pathinfo_service().put(accepted_path_info).await.map_err(|err| {
        Error::PathInfoService(format!("persisting archive PathInfo for {}: {err}", record.listed.store_path))
    })?;

    if context.options.materialize {
        let abs_path =
            record.path_frame.path_info.store_path.to_absolute_path_with_prefix(context.handle.output_dir_str());
        if !std::path::Path::new(&abs_path).exists() {
            export_castore_to_disk(&node, &abs_path, &blob_service, &directory_service)
                .await
                .map_err(|err| Error::Export(format!("materializing archive path {abs_path}: {err}")))?;
        }
    }

    context.result.imported_count = context.result.imported_count.saturating_add(1);
    context.result.total_payload_bytes = context.result.total_payload_bytes.saturating_add(actual_nar_size_bytes);
    context.result.paths.push(listed_summary(&record.listed));
    Ok(())
}

struct ImportedPayloadObservation<'a> {
    node: &'a Node,
    nar_sha256: [u8; 32],
    nar_size_bytes: u64,
    bytes_read: u64,
    payload_blake3: &'a str,
}

fn validate_imported_payload(
    path_frame: &ArchivePathFrame,
    observation: ImportedPayloadObservation<'_>,
) -> Result<(), Error> {
    assert!(!path_frame.path_info.store_path.name().is_empty());
    assert_eq!(observation.payload_blake3.len(), HASH_HEX_BYTES);
    if observation.bytes_read != path_frame.payload_len {
        return Err(Error::Store(format!(
            "archive payload length mismatch for {}: read {}, expected {}",
            path_frame.path_info.store_path, observation.bytes_read, path_frame.payload_len
        )));
    }
    if observation.payload_blake3 != path_frame.payload_blake3 {
        return Err(Error::Store(format!("archive payload BLAKE3 mismatch for {}", path_frame.path_info.store_path)));
    }
    if observation.nar_sha256 != path_frame.path_info.nar_sha256 {
        return Err(Error::Store(format!("archive payload SHA-256 mismatch for {}", path_frame.path_info.store_path)));
    }
    if observation.nar_size_bytes != path_frame.path_info.nar_size {
        return Err(Error::Store(format!("archive payload NAR size mismatch for {}", path_frame.path_info.store_path)));
    }
    if observation.node != &path_frame.path_info.node {
        return Err(Error::Store(format!("archive payload node mismatch for {}", path_frame.path_info.store_path)));
    }
    Ok(())
}

fn verified_trusted_signatures(
    path_info: &PathInfo,
    store_dir: &str,
    trusted_public_keys: &[VerifyingKey],
) -> Vec<Signature<String>> {
    assert!(!store_dir.is_empty());
    assert!(store_dir.starts_with('/'));
    if path_info.signatures.is_empty() || trusted_public_keys.is_empty() {
        return Vec::new();
    }
    let store_path_ref: StorePathRef = path_info.store_path.as_ref();
    let refs: Vec<StorePathRef> = path_info.references.iter().map(StorePath::as_ref).collect();
    let fp = nix_compat::narinfo::fingerprint_with_store_dir(
        &store_path_ref,
        &path_info.nar_sha256,
        path_info.nar_size,
        refs.iter(),
        store_dir,
    );
    path_info
        .signatures
        .iter()
        .filter(|signature| trusted_public_keys.iter().any(|key| key.verify(&fp, &signature.as_ref())))
        .cloned()
        .collect()
}

fn signatures_trusted(path_info: &PathInfo, store_dir: &str, options: &ArchiveImportOptions) -> bool {
    assert!(!store_dir.is_empty());
    assert!(store_dir.starts_with('/'));
    if options.trust_unsigned {
        return true;
    }
    !verified_trusted_signatures(path_info, store_dir, &options.trusted_public_keys).is_empty()
}

fn listed_path_from_frame(path_frame: &ArchivePathFrame) -> Result<ArchiveListedPath, Error> {
    assert!(!path_frame.path_info.store_path.name().is_empty());
    assert_eq!(path_frame.path_info.nar_sha256.len(), SHA256_DIGEST_BYTES);
    if path_frame.payload_blake3.len() != HASH_HEX_BYTES {
        return Err(Error::Store(format!(
            "archive record {} has invalid BLAKE3 digest length",
            path_frame.path_info.store_path
        )));
    }
    Ok(ArchiveListedPath {
        store_path: path_frame.path_info.store_path.to_string(),
        nar_size: path_frame.path_info.nar_size,
        nar_sha256_hex: data_encoding::HEXLOWER.encode(&path_frame.path_info.nar_sha256),
        references: path_frame.path_info.references.iter().map(ToString::to_string).collect(),
        signatures: path_frame.path_info.signatures.iter().map(ToString::to_string).collect(),
        reference_count: checked_reference_count(path_frame.path_info.references.len())?,
        signature_count: checked_signature_count(path_frame.path_info.signatures.len())?,
        deriver: path_frame.path_info.deriver.as_ref().map(ToString::to_string),
        ca: path_frame.path_info.ca.as_ref().map(|ca| format!("{ca:?}")),
        root: path_frame.root,
        payload_blake3: path_frame.payload_blake3.clone(),
    })
}

fn validate_header_store_prefix(header: &ArchiveHeaderFrame, expected_store_prefix: &str) -> Result<(), Error> {
    if header.store_prefix != expected_store_prefix {
        return Err(Error::Store(format!(
            "archive store prefix mismatch: expected {expected_store_prefix}, archive declares {}",
            header.store_prefix
        )));
    }
    Ok(())
}

fn validate_end_frame(report: &ArchiveListReport, end: &ArchiveEndFrame) -> Result<(), Error> {
    let record_count_max = checked_store_record_count(MAX_ARCHIVE_RECORDS)?;
    assert!(report.paths.len() <= MAX_ARCHIVE_RECORDS);
    assert!(report.record_count <= record_count_max);
    if end.payload_len != 0 {
        return Err(Error::Store("archive end frame unexpectedly declares payload bytes".to_string()));
    }
    if end.record_count != report.record_count {
        return Err(Error::Store(format!(
            "archive header/end record count mismatch: header says {}, end says {}",
            report.record_count, end.record_count
        )));
    }
    let listed_record_count = checked_store_record_count(report.paths.len())?;
    if end.record_count != listed_record_count {
        return Err(Error::Store(format!(
            "archive end record count mismatch: saw {}, end says {}",
            report.paths.len(),
            end.record_count
        )));
    }
    if end.total_payload_bytes != report.total_payload_bytes {
        return Err(Error::Store(format!(
            "archive end payload byte mismatch: saw {}, end says {}",
            report.total_payload_bytes, end.total_payload_bytes
        )));
    }
    Ok(())
}

fn validate_import_end(
    report: &ArchiveImportReport,
    end: &ArchiveEndFrame,
    expected_record_count: u32,
) -> Result<(), Error> {
    if end.payload_len != 0 {
        return Err(Error::Store("archive end frame unexpectedly declares payload bytes".to_string()));
    }
    if end.record_count != expected_record_count {
        return Err(Error::Store(format!(
            "archive header/end record count mismatch: header says {expected_record_count}, end says {}",
            end.record_count
        )));
    }
    let processed = report.imported_count.saturating_add(report.skipped_already_present_count);
    if end.record_count != processed {
        return Err(Error::Store(format!(
            "archive end record count mismatch: processed {processed}, end says {}",
            end.record_count
        )));
    }
    Ok(())
}

fn canonicalize_export_path_info(path_info: &PathInfo, options: &ArchiveExportOptions) -> PathInfo {
    assert!(!path_info.store_path.name().is_empty(), "archive path name must not be empty");
    let mut canonical = path_info.clone();
    canonical.references.sort_by_key(|reference| reference.to_string());
    canonical.references.dedup();
    if options.trust_unsigned {
        canonical.signatures.clear();
    } else {
        canonical.signatures.sort_by_key(|signature| signature.to_string());
        canonical.signatures.dedup();
    }
    assert!(
        !options.trust_unsigned || canonical.signatures.is_empty(),
        "unsigned archive export must not embed host-local signatures"
    );
    canonical
}

fn summary_for_pathinfo(path_info: &PathInfo) -> ArchivePathSummary {
    ArchivePathSummary {
        store_path: path_info.store_path.to_string(),
        nar_size: path_info.nar_size,
        nar_sha256_hex: data_encoding::HEXLOWER.encode(&path_info.nar_sha256),
    }
}

fn listed_summary(listed: &ArchiveListedPath) -> ArchivePathSummary {
    ArchivePathSummary {
        store_path: listed.store_path.clone(),
        nar_size: listed.nar_size,
        nar_sha256_hex: listed.nar_sha256_hex.clone(),
    }
}

async fn read_magic<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(), Error> {
    let mut magic = vec![0u8; ARCHIVE_MAGIC.len()];
    reader.read_exact(&mut magic).await.map_err(read_archive_error("reading archive magic"))?;
    if magic != ARCHIVE_MAGIC {
        return Err(Error::Store("unsupported archive magic; expected mantle-store-archive-v1".to_string()));
    }
    Ok(())
}

async fn read_header<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ArchiveHeaderFrame, Error> {
    match read_frame(reader).await? {
        ArchiveFrame::Header(header) => {
            validate_header(&header)?;
            Ok(header)
        }
        ArchiveFrame::Path(_) => Err(Error::Store("archive starts with path frame before header".to_string())),
        ArchiveFrame::End(_) => Err(Error::Store("archive starts with end frame before header".to_string())),
    }
}

fn validate_header(header: &ArchiveHeaderFrame) -> Result<(), Error> {
    if header.format != ARCHIVE_FORMAT_NAME {
        return Err(Error::Store(format!("unsupported archive format {}", header.format)));
    }
    if header.version != ARCHIVE_VERSION {
        return Err(Error::Store(format!("unsupported archive version {}", header.version)));
    }
    if header.payload_len != 0 {
        return Err(Error::Store("archive header unexpectedly declares payload bytes".to_string()));
    }
    if archive_record_capacity(header.record_count)? > MAX_ARCHIVE_RECORDS {
        return Err(Error::Store(format!("archive record count exceeds {MAX_ARCHIVE_RECORDS}")));
    }
    if !header.store_prefix.starts_with('/') {
        return Err(Error::Store(format!("archive store prefix is not absolute: {}", header.store_prefix)));
    }
    Ok(())
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &ArchiveFrame) -> Result<(), Error> {
    let payload_len = frame.payload_len();
    if !matches!(frame, ArchiveFrame::Path(_)) && payload_len != 0 {
        return Err(Error::Export("only path frames may carry payload bytes".to_string()));
    }
    let encoded = serde_json::to_vec(frame).map_err(|err| Error::Export(format!("encoding archive frame: {err}")))?;
    if encoded.len() > MAX_ARCHIVE_METADATA_BYTES {
        return Err(Error::Export(format!("archive metadata frame exceeded {MAX_ARCHIVE_METADATA_BYTES} bytes")));
    }
    let frame_len = checked_frame_len(encoded.len())?;
    writer
        .write_all(&frame_len.to_le_bytes())
        .await
        .map_err(write_archive_error("writing archive frame length"))?;
    writer.write_all(&encoded).await.map_err(write_archive_error("writing archive frame metadata"))?;
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ArchiveFrame, Error> {
    let mut len_bytes = [0u8; FRAME_LEN_BYTES];
    reader
        .read_exact(&mut len_bytes)
        .await
        .map_err(read_archive_error("reading archive frame length"))?;
    let len = usize::try_from(u32::from_le_bytes(len_bytes))
        .map_err(|_| Error::Store("archive metadata frame length does not fit usize".to_string()))?;
    if len == 0 || len > MAX_ARCHIVE_METADATA_BYTES {
        return Err(Error::Store(format!(
            "archive metadata frame length {len} is outside 1..={MAX_ARCHIVE_METADATA_BYTES}"
        )));
    }
    assert!(len > 0);
    assert!(len <= MAX_ARCHIVE_METADATA_BYTES);
    let mut metadata = vec![0u8; len];
    reader
        .read_exact(&mut metadata)
        .await
        .map_err(read_archive_error("reading archive frame metadata"))?;
    serde_json::from_slice(&metadata).map_err(|err| Error::Store(format!("parsing archive frame metadata: {err}")))
}

async fn drain_payload<R: AsyncRead + Unpin>(reader: &mut R, path_frame: &ArchivePathFrame) -> Result<(), Error> {
    if path_frame.payload_len != path_frame.path_info.nar_size {
        return Err(Error::Store(format!("archive payload NAR size mismatch for {}", path_frame.path_info.store_path)));
    }
    let mut remaining_bytes = path_frame.payload_len;
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = sha2::Sha256::new();
    let mut buffer = vec![0u8; ARCHIVE_IO_BUFFER_BYTES];
    let buffer_capacity_bytes = u64::try_from(ARCHIVE_IO_BUFFER_BYTES)
        .map_err(|_| Error::Store("archive I/O buffer size does not fit u64".to_string()))?;
    assert_eq!(buffer.len(), ARCHIVE_IO_BUFFER_BYTES);
    assert!(buffer_capacity_bytes > 0);
    while remaining_bytes > 0 {
        let read_limit_bytes = usize::try_from(remaining_bytes.min(buffer_capacity_bytes))
            .map_err(|_| Error::Store("archive payload read limit does not fit usize".to_string()))?;
        let read_bytes = reader
            .read(&mut buffer[..read_limit_bytes])
            .await
            .map_err(read_archive_error("draining archive payload"))?;
        if read_bytes == 0 {
            return Err(Error::Store(format!("archive ended while draining {remaining_bytes} payload bytes")));
        }
        blake3.update(&buffer[..read_bytes]);
        sha256.update(&buffer[..read_bytes]);
        let read_bytes = u64::try_from(read_bytes)
            .map_err(|_| Error::Store("archive payload read size does not fit u64".to_string()))?;
        remaining_bytes = remaining_bytes.saturating_sub(read_bytes);
    }
    if blake3::Hasher::finalize(&blake3).to_hex().as_str() != path_frame.payload_blake3 {
        return Err(Error::Store(format!("archive payload BLAKE3 mismatch for {}", path_frame.path_info.store_path)));
    }
    let nar_sha256: [u8; SHA256_DIGEST_BYTES] = sha256.finalize().into();
    if nar_sha256 != path_frame.path_info.nar_sha256 {
        return Err(Error::Store(format!("archive payload SHA-256 mismatch for {}", path_frame.path_info.store_path)));
    }
    Ok(())
}

fn checked_frame_len(len: usize) -> Result<u32, Error> {
    u32::try_from(len).map_err(|_| Error::Export(format!("archive frame length does not fit in u32: {len}")))
}

fn checked_record_count(count: usize) -> Result<u32, Error> {
    u32::try_from(count).map_err(|_| Error::Export(format!("archive record count does not fit in u32: {count}")))
}

fn checked_store_record_count(count: usize) -> Result<u32, Error> {
    u32::try_from(count).map_err(|_| Error::Store(format!("archive record count does not fit in u32: {count}")))
}

fn archive_record_capacity(record_count: u32) -> Result<usize, Error> {
    usize::try_from(record_count)
        .map_err(|_| Error::Store(format!("archive record count does not fit usize: {record_count}")))
}

fn checked_reference_count(count: usize) -> Result<u32, Error> {
    u32::try_from(count).map_err(|_| Error::Store(format!("archive reference count does not fit in u32: {count}")))
}

fn checked_signature_count(count: usize) -> Result<u32, Error> {
    u32::try_from(count).map_err(|_| Error::Store(format!("archive signature count does not fit in u32: {count}")))
}

fn read_archive_error(context: &'static str) -> impl FnOnce(std::io::Error) -> Error {
    move |err| Error::Store(format!("{context}: {err}"))
}

fn write_archive_error(context: &'static str) -> impl FnOnce(std::io::Error) -> Error {
    move |err| Error::Export(format!("{context}: {err}"))
}

struct HashingAsyncWriter<W> {
    inner: W,
    hasher: blake3::Hasher,
    bytes_written: u64,
}

impl<W> HashingAsyncWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes_written: 0,
        }
    }

    fn finish(self) -> (u64, String) {
        (self.bytes_written, blake3::Hasher::finalize(&self.hasher).to_hex().to_string())
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for HashingAsyncWriter<W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize, std::io::Error>> {
        let written = futures::ready!(Pin::new(&mut self.inner).poll_write(cx, buf))?;
        if written > 0 {
            self.hasher.update(&buf[..written]);
            let written_bytes = u64::try_from(written).map_err(std::io::Error::other)?;
            self.bytes_written = self.bytes_written.saturating_add(written_bytes);
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct Blake3AsyncReader<R> {
    inner: R,
    hasher: blake3::Hasher,
    bytes_read: u64,
}

impl<R> Blake3AsyncReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes_read: 0,
        }
    }

    fn finish(self) -> (u64, String) {
        (self.bytes_read, blake3::Hasher::finalize(&self.hasher).to_hex().to_string())
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Blake3AsyncReader<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let filled_before = buf.filled().len();
        futures::ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
        let filled_after = buf.filled().len();
        if filled_after > filled_before {
            let new_bytes = &buf.filled()[filled_before..filled_after];
            self.hasher.update(new_bytes);
            let new_byte_count = u64::try_from(new_bytes.len()).map_err(std::io::Error::other)?;
            self.bytes_read = self.bytes_read.saturating_add(new_byte_count);
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
#[allow(clippy::cloned_ref_to_slice_refs)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use casita::experimental::MetadataStore;
    use nix_compat::narinfo::SigningKey;
    use nix_compat::store_path::StorePath;
    use nix_compat::store_path::build_ca_path_with_store_dir;
    use sha2::Digest;
    use snix_castore::Node;
    use snix_store::pathinfoservice::LruPathInfoService;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;

    async fn open_test_store(dir: &std::path::Path, store_dir: &str) -> StoreHandle {
        StoreHandle::open(StoreConfig {
            source_admission: None,
            backend: crate::StoreBackend::Snix,
            state_dir: dir.join("state"),
            output_dir: dir.join("store"),
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: store_dir.to_string(),
            base_state_dirs: Vec::new(),
        })
        .await
        .unwrap()
    }

    async fn open_casita_test_store(dir: &std::path::Path) -> StoreHandle {
        StoreHandle::open(StoreConfig {
            source_admission: None,
            backend: crate::StoreBackend::Casita,
            state_dir: dir.join("state"),
            output_dir: dir.join("store"),
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/mantle/store".to_string(),
            base_state_dirs: Vec::new(),
        })
        .await
        .unwrap()
    }

    async fn signed_pathinfo(handle: &StoreHandle, name: &str, content: &[u8]) -> PathInfo {
        let mut writer = handle.blob_service().open_write().await;
        writer.write_all(content).await.unwrap();
        let blob_digest = writer.close().await.unwrap();
        let node = Node::File {
            digest: blob_digest,
            size: content.len() as u64,
            executable: false,
        };
        let nar_buf = render_nar_bytes(handle, &node).await;
        let nar_sha256: [u8; 32] = sha2::Sha256::digest(&nar_buf).into();
        let mut digest = [0u8; 20];
        for (index, byte) in name.as_bytes().iter().enumerate().take(20) {
            digest[index] = *byte;
        }
        let mut path_info = PathInfo {
            store_path: StorePath::from_name_and_digest_fixed(name, digest).unwrap(),
            node,
            references: vec![],
            nar_size: nar_buf.len() as u64,
            nar_sha256,
            signatures: vec![],
            deriver: None,
            ca: None,
        };
        sign_pathinfo(&mut path_info);
        path_info
    }

    async fn marker_ca_pathinfo(handle: &StoreHandle, name: &str, content: &[u8]) -> PathInfo {
        const MARKER_CA_HASH_BYTE: u8 = 0xA5;
        let mut path_info = signed_pathinfo(handle, name, content).await;
        let ca_hash = nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256(
            [MARKER_CA_HASH_BYTE; SHA256_DIGEST_BYTES],
        ));
        path_info.store_path =
            build_ca_path_with_store_dir(name, &ca_hash, Vec::<String>::new(), false, handle.store_dir()).unwrap();
        path_info.ca = Some(ca_hash);
        path_info.signatures.clear();
        sign_pathinfo(&mut path_info);
        assert_ne!(path_info.ca.as_ref().unwrap().hash().digest_as_bytes(), path_info.nar_sha256.as_slice(),);
        path_info
    }

    async fn render_nar_bytes(handle: &StoreHandle, node: &Node) -> Vec<u8> {
        use snix_store::nar::write_nar;
        use tokio::io::AsyncReadExt;

        let (mut reader, writer) = tokio::io::duplex(ARCHIVE_IO_BUFFER_BYTES);
        let blob_service = handle.blob_service();
        let directory_service = handle.directory_service();
        let node = node.clone();
        let write_task = tokio::spawn(async move { write_nar(writer, &node, blob_service, directory_service).await });
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.unwrap();
        write_task.await.unwrap().unwrap();
        buf
    }

    fn test_keypair() -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        let raw_signing_key = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        let verifying_key = VerifyingKey::new("archive-test-1".to_string(), raw_signing_key.verifying_key());
        let signing_key = SigningKey::new("archive-test-1".to_string(), raw_signing_key);
        (signing_key, verifying_key)
    }

    fn sign_pathinfo(path_info: &mut PathInfo) {
        sign_pathinfo_with_key(path_info, &test_keypair().0);
    }

    fn sign_pathinfo_with_key(path_info: &mut PathInfo, signing_key: &SigningKey<ed25519_dalek::SigningKey>) {
        let store_path_ref: StorePathRef = path_info.store_path.as_ref();
        let refs: Vec<StorePathRef> = path_info.references.iter().map(StorePath::as_ref).collect();
        let fp = nix_compat::narinfo::fingerprint_with_store_dir(
            &store_path_ref,
            &path_info.nar_sha256,
            path_info.nar_size,
            refs.iter(),
            "/mantle/store",
        );
        path_info.signatures.push(signing_key.sign(fp.as_bytes()).to_owned());
    }

    fn wrong_verifying_key() -> VerifyingKey {
        const WRONG_KEY_BYTE: u8 = 7;
        let raw_signing_key = ed25519_dalek::SigningKey::from_bytes(&[WRONG_KEY_BYTE; 32]);
        VerifyingKey::new("archive-test-1".to_string(), raw_signing_key.verifying_key())
    }

    fn first_payload_range(archive: &[u8]) -> std::ops::Range<usize> {
        let mut offset = ARCHIVE_MAGIC.len();
        offset = skip_metadata_frame(archive, offset);
        let path_frame_len = frame_len_at(archive, offset);
        let path_frame_start = offset + FRAME_LEN_BYTES;
        let path_frame_end = path_frame_start + path_frame_len;
        let frame: ArchiveFrame = serde_json::from_slice(&archive[path_frame_start..path_frame_end]).unwrap();
        let ArchiveFrame::Path(path_frame) = frame else {
            panic!("expected first record frame to be a path frame");
        };
        let payload_len = usize::try_from(path_frame.payload_len).unwrap();
        path_frame_end..path_frame_end + payload_len
    }

    fn skip_metadata_frame(archive: &[u8], offset: usize) -> usize {
        offset + FRAME_LEN_BYTES + frame_len_at(archive, offset)
    }

    fn frame_len_at(archive: &[u8], offset: usize) -> usize {
        let len_end = offset + FRAME_LEN_BYTES;
        let len_bytes: [u8; FRAME_LEN_BYTES] = archive[offset..len_end].try_into().unwrap();
        u32::from_le_bytes(len_bytes) as usize
    }

    fn tamper_payload_content(archive: &mut [u8], needle: &[u8]) {
        const PAYLOAD_TAMPER_MASK: u8 = 1;
        let range = first_payload_range(archive);
        let relative = archive[range.clone()].windows(needle.len()).position(|window| window == needle).unwrap();
        archive[range.start + relative] ^= PAYLOAD_TAMPER_MASK;
    }

    fn truncate_first_payload(archive: &mut Vec<u8>) {
        const TRUNCATED_PAYLOAD_BYTES: usize = 1;
        let range = first_payload_range(archive);
        archive.truncate(range.end - TRUNCATED_PAYLOAD_BYTES);
    }

    fn replace_first_path_frame_metadata(archive: &mut Vec<u8>, mutate: impl FnOnce(&mut serde_json::Value)) {
        let mut offset = ARCHIVE_MAGIC.len();
        offset = skip_metadata_frame(archive, offset);
        let path_frame_len = frame_len_at(archive, offset);
        let path_frame_start = offset + FRAME_LEN_BYTES;
        let path_frame_end = path_frame_start + path_frame_len;
        let mut value: serde_json::Value = serde_json::from_slice(&archive[path_frame_start..path_frame_end]).unwrap();
        mutate(&mut value);
        let encoded = serde_json::to_vec(&value).unwrap();
        assert!(encoded.len() <= MAX_ARCHIVE_METADATA_BYTES);
        let frame_len = u32::try_from(encoded.len()).unwrap();
        let mut replacement = Vec::with_capacity(FRAME_LEN_BYTES + encoded.len());
        replacement.extend_from_slice(&frame_len.to_le_bytes());
        replacement.extend_from_slice(&encoded);
        archive.splice(offset..path_frame_end, replacement);
    }

    struct ChunkedAsyncRead {
        bytes: Vec<u8>,
        pos: usize,
        chunk_bytes: usize,
    }

    impl ChunkedAsyncRead {
        fn new(bytes: Vec<u8>, chunk_bytes: usize) -> Self {
            assert!(chunk_bytes > 0, "chunked reader chunk size must be positive");
            Self {
                bytes,
                pos: 0,
                chunk_bytes,
            }
        }
    }

    impl AsyncRead for ChunkedAsyncRead {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.pos >= self.bytes.len() {
                return Poll::Ready(Ok(()));
            }
            let remaining = self.bytes.len() - self.pos;
            let writable = buf.remaining().min(self.chunk_bytes).min(remaining);
            let start = self.pos;
            let end = start + writable;
            buf.put_slice(&self.bytes[start..end]);
            self.pos = end;
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn archive_export_is_bit_for_bit_deterministic_across_independent_stores() {
        let host_a_dir = tempfile::tempdir().unwrap();
        let host_a = open_test_store(host_a_dir.path(), "/mantle/store").await;

        // Distinct per-host auto-generated signing keys (matching two independent hosts).
        let key_a_raw = ed25519_dalek::SigningKey::from_bytes(&[0x11_u8; 32]);
        let key_a = SigningKey::new("crunch-aspen1-1".to_string(), key_a_raw);
        let key_b_raw = ed25519_dalek::SigningKey::from_bytes(&[0x22_u8; 32]);
        let key_b = SigningKey::new("crunch-aspen3-1".to_string(), key_b_raw);

        let mut dep_a1 = signed_pathinfo(&host_a, "det-dep-alpha", b"dep alpha bytes").await;
        dep_a1.signatures.clear();
        sign_pathinfo_with_key(&mut dep_a1, &key_a);
        let mut dep_a2 = signed_pathinfo(&host_a, "det-dep-beta", b"dep beta bytes").await;
        dep_a2.signatures.clear();
        sign_pathinfo_with_key(&mut dep_a2, &key_a);
        let mut root_a = signed_pathinfo(&host_a, "det-root", b"reproducible output").await;
        root_a.references = vec![dep_a2.store_path.clone(), dep_a1.store_path.clone()];
        root_a.signatures.clear();
        sign_pathinfo_with_key(&mut root_a, &key_a);
        host_a.pathinfo_service().put(dep_a1.clone()).await.unwrap();
        host_a.pathinfo_service().put(dep_a2.clone()).await.unwrap();
        host_a.pathinfo_service().put(root_a.clone()).await.unwrap();

        let mut archive_a = Vec::new();
        let report_a =
            export_store_archive(&host_a, &[root_a.clone(), dep_a1.clone()], &mut archive_a, &ArchiveExportOptions {
                trust_unsigned: true,
            })
            .await
            .unwrap();

        // Advance wall-clock between initializing the two fresh stores.
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;

        let host_b_dir = tempfile::tempdir().unwrap();
        let host_b = open_test_store(host_b_dir.path(), "/mantle/store").await;
        let mut dep_b1 = signed_pathinfo(&host_b, "det-dep-alpha", b"dep alpha bytes").await;
        dep_b1.signatures.clear();
        sign_pathinfo_with_key(&mut dep_b1, &key_b);
        let mut dep_b2 = signed_pathinfo(&host_b, "det-dep-beta", b"dep beta bytes").await;
        dep_b2.signatures.clear();
        sign_pathinfo_with_key(&mut dep_b2, &key_b);
        let mut root_b = signed_pathinfo(&host_b, "det-root", b"reproducible output").await;
        // Reversed reference order compared to host A.
        root_b.references = vec![dep_b1.store_path.clone(), dep_b2.store_path.clone()];
        root_b.signatures.clear();
        sign_pathinfo_with_key(&mut root_b, &key_b);
        host_b.pathinfo_service().put(dep_b1.clone()).await.unwrap();
        host_b.pathinfo_service().put(dep_b2.clone()).await.unwrap();
        host_b.pathinfo_service().put(root_b.clone()).await.unwrap();

        let mut archive_b = Vec::new();
        // Reversed root argument order compared to host A.
        let report_b =
            export_store_archive(&host_b, &[dep_b1.clone(), root_b.clone()], &mut archive_b, &ArchiveExportOptions {
                trust_unsigned: true,
            })
            .await
            .unwrap();

        assert_eq!(report_a, report_b);
        assert_eq!(archive_a, archive_b, "unsigned archives across independent hosts must be bit-for-bit identical");
        let sha_a: [u8; 32] = sha2::Sha256::digest(&archive_a).into();
        let sha_b: [u8; 32] = sha2::Sha256::digest(&archive_b).into();
        assert_eq!(sha_a, sha_b);

        // Signed exports with shared key material and different root/signature orderings also match
        // bit-for-bit.
        let mut sorted_refs = vec![dep_a2.store_path.clone(), dep_a1.store_path.clone()];
        sorted_refs.sort_by_key(|reference| reference.to_string());
        let mut signed_a = signed_pathinfo(&host_a, "det-signed-root", b"signed deterministic bytes").await;
        signed_a.references = sorted_refs.clone();
        signed_a.signatures.clear();
        sign_pathinfo(&mut signed_a);
        sign_pathinfo_with_key(&mut signed_a, &key_a);
        let dep_s1_a = signed_pathinfo(&host_a, "det-dep-alpha", b"dep alpha bytes").await;
        let dep_s2_a = signed_pathinfo(&host_a, "det-dep-beta", b"dep beta bytes").await;
        host_a.pathinfo_service().put(dep_s1_a.clone()).await.unwrap();
        host_a.pathinfo_service().put(dep_s2_a.clone()).await.unwrap();
        host_a.pathinfo_service().put(signed_a.clone()).await.unwrap();

        let mut signed_b = signed_pathinfo(&host_b, "det-signed-root", b"signed deterministic bytes").await;
        signed_b.references = sorted_refs;
        signed_b.signatures.clear();
        // Reversed signature insertion order compared to host A.
        sign_pathinfo_with_key(&mut signed_b, &key_a);
        sign_pathinfo(&mut signed_b);
        let dep_s1_b = signed_pathinfo(&host_b, "det-dep-alpha", b"dep alpha bytes").await;
        let dep_s2_b = signed_pathinfo(&host_b, "det-dep-beta", b"dep beta bytes").await;
        host_b.pathinfo_service().put(dep_s1_b.clone()).await.unwrap();
        host_b.pathinfo_service().put(dep_s2_b.clone()).await.unwrap();
        host_b.pathinfo_service().put(signed_b.clone()).await.unwrap();

        let mut signed_archive_a = Vec::new();
        export_store_archive(
            &host_a,
            &[signed_a.clone(), dep_s1_a.clone()],
            &mut signed_archive_a,
            &ArchiveExportOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        let mut signed_archive_b = Vec::new();
        export_store_archive(
            &host_b,
            &[dep_s1_b.clone(), signed_b.clone()],
            &mut signed_archive_b,
            &ArchiveExportOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        assert_eq!(signed_archive_a, signed_archive_b, "signed archives must be canonical across root/signature order");
    }

    #[tokio::test]
    async fn archive_export_list_round_trip_preserves_metadata_before_payload() {
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&store, "archive-root", b"hello archive").await;
        store.pathinfo_service().put(path_info.clone()).await.unwrap();

        let mut archive = Vec::new();
        let report =
            export_store_archive(&store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
                trust_unsigned: false,
            })
            .await
            .unwrap();
        assert_eq!(report.exported_count, 1);
        assert!(archive.starts_with(ARCHIVE_MAGIC));

        let mut reader = std::io::Cursor::new(archive);
        let listed = list_store_archive(&mut reader).await.unwrap();
        assert_eq!(listed.store_prefix, "/mantle/store");
        assert_eq!(listed.paths.len(), 1);
        assert_eq!(listed.paths[0].store_path, path_info.store_path.to_string());
        assert_eq!(listed.paths[0].signature_count, 1);
    }

    #[tokio::test]
    async fn archive_import_rejects_store_prefix_mismatch_before_persisting() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&source_store, "prefix-root", b"wrong prefix").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/nix/store").await;
        let mut reader = std::io::Cursor::new(archive);
        let err = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("store prefix mismatch"));
        assert!(dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn ca_path_identity_accepts_reference_aware_standard_path() {
        const CA_HASH_BYTE: u8 = 0x31;
        const REFERENCE_DIGEST_BYTE: u8 = 0x42;
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let mut path_info = signed_pathinfo(&store, "reference-aware-ca", b"reference-aware bytes").await;
        let reference =
            StorePath::from_name_and_digest_fixed("reference-input", [REFERENCE_DIGEST_BYTE; STORE_PATH_DIGEST_BYTES])
                .unwrap();
        let ca_hash =
            nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256([CA_HASH_BYTE; SHA256_DIGEST_BYTES]));
        let marker_path: StorePath<String> = build_ca_path_with_store_dir(
            path_info.store_path.name(),
            &ca_hash,
            Vec::<String>::new(),
            false,
            store.store_dir(),
        )
        .unwrap();
        let standard_path = build_ca_path_with_store_dir(
            path_info.store_path.name(),
            &ca_hash,
            [reference.to_string()],
            false,
            store.store_dir(),
        )
        .unwrap();
        path_info.store_path = standard_path;
        path_info.references = vec![reference];
        path_info.ca = Some(ca_hash);

        assert_ne!(path_info.store_path, marker_path);
        assert!(require_ca_path_identity(&path_info, store.store_dir()).is_ok());
    }

    // r[verify store_transports.archive_import_idempotent]
    #[tokio::test]
    async fn archive_round_trip_preserves_distinct_marker_ca_and_final_nar_identities() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = marker_ca_pathinfo(&source_store, "marker-ca-root", b"final rewritten bytes").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut reader = std::io::Cursor::new(archive);
        let report = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap();
        let persisted = dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().unwrap();

        assert_eq!(report.imported_count, 1);
        assert_eq!(persisted, path_info);
        assert_ne!(persisted.ca.as_ref().unwrap().hash().digest_as_bytes(), persisted.nar_sha256.as_slice(),);
    }

    #[tokio::test]
    async fn archive_import_round_trip_and_skip_existing_are_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&source_store, "import-root", b"import me").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut first_reader = std::io::Cursor::new(archive.clone());
        let first = import_store_archive(&dest_store, &mut first_reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: true,
        })
        .await
        .unwrap();
        assert_eq!(first.imported_count, 1);
        assert_eq!(first.skipped_already_present_count, 0);
        assert!(dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().is_some());

        let mut second_reader = std::io::Cursor::new(archive);
        let second = import_store_archive(&dest_store, &mut second_reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: true,
        })
        .await
        .unwrap();
        assert_eq!(second.imported_count, 0);
        assert_eq!(second.skipped_already_present_count, 1);
    }

    #[tokio::test]
    async fn signed_snix_archive_requires_casita_destination_trust_and_round_trips_unchanged() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = open_test_store(source_dir.path(), "/mantle/store").await;
        let signed = signed_pathinfo(&source, "casita-migrated", b"archive migrated bytes").await;
        source.pathinfo_service().put(signed.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source, std::slice::from_ref(&signed), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        let destination = open_casita_test_store(destination_dir.path()).await;
        let keys_path = destination.state_dir().join("casita-trusted-public-keys");
        let options = ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        };
        let missing =
            import_store_archive(&destination, &mut std::io::Cursor::new(&archive), &options).await.unwrap_err();
        assert!(missing.to_string().contains("casita-trust-policy-missing"), "{missing}");
        std::fs::write(&keys_path, format!("{}\n", wrong_verifying_key())).unwrap();
        let unauthorized =
            import_store_archive(&destination, &mut std::io::Cursor::new(&archive), &options).await.unwrap_err();
        assert!(unauthorized.to_string().contains("casita-import-key-unauthorized"), "{unauthorized}");
        assert!(destination.pathinfo_service().get(*signed.store_path.digest()).await.unwrap().is_none());
        std::fs::write(&keys_path, format!("{}\n", test_keypair().1)).unwrap();
        let report = import_store_archive(&destination, &mut std::io::Cursor::new(&archive), &options).await.unwrap();
        assert_eq!(report.imported_count, 1);
        drop(destination);

        let reopened = open_casita_test_store(destination_dir.path()).await;
        let imported = reopened.pathinfo_service().get(*signed.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(imported, signed);
        assert_eq!(imported.signatures, signed.signatures);
        let mut exported_again = Vec::new();
        export_store_archive(&reopened, std::slice::from_ref(&imported), &mut exported_again, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        assert_eq!(exported_again, archive);
    }

    #[tokio::test]
    async fn casita_archive_export_rechecks_revoked_closure_signer_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let policy = state.join("casita-trusted-public-keys");
        let root_key = test_keypair().1;
        let reference_raw = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let reference_key = VerifyingKey::new("archive-reference-1".to_string(), reference_raw.verifying_key());
        let reference_signer = SigningKey::new("archive-reference-1".to_string(), reference_raw);
        let both_keys = format!("{root_key}\n{reference_key}\n");
        std::fs::write(&policy, &both_keys).unwrap();

        let store = open_casita_test_store(temp.path()).await;
        let mut reference = signed_pathinfo(&store, "revocable-reference", b"reference bytes").await;
        reference.signatures.clear();
        sign_pathinfo_with_key(&mut reference, &reference_signer);
        let mut root = signed_pathinfo(&store, "trusted-closure-root", b"root bytes").await;
        root.references.push(reference.store_path.clone());
        root.signatures.clear();
        sign_pathinfo(&mut root);
        store.pathinfo_service().put(reference.clone()).await.unwrap();
        store.pathinfo_service().put(root.clone()).await.unwrap();
        assert_eq!(
            store.pathinfo_service().get(*reference.store_path.digest()).await.unwrap(),
            Some(reference.clone())
        );
        assert_eq!(store.pathinfo_service().get(*root.store_path.digest()).await.unwrap(), Some(root.clone()));

        let options = ArchiveExportOptions { trust_unsigned: false };
        let mut expected = Vec::new();
        let report = export_store_archive(&store, std::slice::from_ref(&root), &mut expected, &options).await.unwrap();
        assert_eq!(report.exported_count, 2);
        let repository = &store.casita_store.as_ref().unwrap().repository;
        let root_name = crate::casita::CasitaStore::root_name(&root.store_path).unwrap();
        let reference_name = crate::casita::CasitaStore::root_name(&reference.store_path).unwrap();
        let snapshot = repository.metadata().snapshot().await.unwrap();
        let root_target = snapshot.root(&root_name).await.unwrap();
        let reference_target = snapshot.root(&reference_name).await.unwrap();
        assert!(root_target.is_some() && reference_target.is_some());
        drop(snapshot);

        let root_only = format!("{root_key}\n");
        std::fs::write(&policy, &root_only).unwrap();
        let mut refused = Vec::new();
        let error =
            export_store_archive(&store, std::slice::from_ref(&root), &mut refused, &options).await.unwrap_err();
        assert!(error.to_string().contains("casita-signer-untrusted"), "{error}");
        assert!(error.to_string().contains(&reference.store_path.to_string()), "{error}");
        assert!(refused.is_empty(), "revoked reference leaked an archive header or payload");
        assert_eq!(std::fs::read(&policy).unwrap(), root_only.as_bytes());
        let snapshot = repository.metadata().snapshot().await.unwrap();
        assert_eq!(snapshot.root(&root_name).await.unwrap(), root_target);
        assert_eq!(snapshot.root(&reference_name).await.unwrap(), reference_target);
        drop(snapshot);

        std::fs::write(&policy, &both_keys).unwrap();
        let mut restored = Vec::new();
        let report = export_store_archive(&store, std::slice::from_ref(&root), &mut restored, &options).await.unwrap();
        assert_eq!(report.exported_count, 2);
        assert_eq!(restored, expected, "restored policy must export the same signed closure");
        assert_eq!(std::fs::read(&policy).unwrap(), both_keys.as_bytes());
    }

    #[tokio::test]
    async fn casita_archive_rejects_unsigned_override_before_reading_or_admitting() {
        let destination_dir = tempfile::tempdir().unwrap();
        let destination = open_casita_test_store(destination_dir.path()).await;
        let mut input = std::io::Cursor::new(b"not an archive");
        let error = import_store_archive(&destination, &mut input, &ArchiveImportOptions {
            trust_unsigned: true,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("casita-trust-unsigned-unsupported"), "{error}");
        assert_eq!(input.position(), 0);
    }

    #[tokio::test]
    async fn casita_archive_rejects_unsigned_record_under_signed_import() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = open_test_store(source_dir.path(), "/mantle/store").await;
        let mut unsigned = signed_pathinfo(&source, "unsigned-casita-archive", b"unsigned NAR bytes").await;
        unsigned.signatures.clear();
        source.pathinfo_service().put(unsigned.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source, std::slice::from_ref(&unsigned), &mut archive, &ArchiveExportOptions {
            trust_unsigned: true,
        })
        .await
        .unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(destination_dir.path().join("state")).unwrap();
        std::fs::write(
            destination_dir.path().join("state/casita-trusted-public-keys"),
            format!("{}\n", test_keypair().1),
        )
        .unwrap();
        let destination = open_casita_test_store(destination_dir.path()).await;
        let error = import_store_archive(&destination, &mut std::io::Cursor::new(archive), &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("casita-signer-untrusted"), "{error}");
        assert!(destination.pathinfo_service().get(*unsigned.store_path.digest()).await.unwrap().is_none());
    }

    #[test]
    fn import_action_core_rejects_untrusted_and_skips_present() {
        let record = ArchiveListedPath {
            store_path: "/mantle/store/example".to_string(),
            nar_size: 1,
            nar_sha256_hex: "0".repeat(HASH_HEX_BYTES),
            references: Vec::new(),
            signatures: Vec::new(),
            reference_count: 0,
            signature_count: 1,
            deriver: None,
            ca: None,
            root: true,
            payload_blake3: "1".repeat(HASH_HEX_BYTES),
        };
        let rejected = plan_archive_import_action(&record, ArchiveImportFacts {
            is_local_present: false,
            is_store_prefix_matching: true,
            are_signatures_trusted: false,
        });
        assert_eq!(rejected.action, ArchiveImportAction::Reject);
        assert_eq!(rejected.reason, "untrusted-signature");
        let skipped = plan_archive_import_action(&record, ArchiveImportFacts {
            is_local_present: true,
            is_store_prefix_matching: true,
            are_signatures_trusted: true,
        });
        assert_eq!(skipped.action, ArchiveImportAction::SkipExisting);
        assert_eq!(skipped.reason, "already-present");
    }

    #[tokio::test]
    async fn archive_list_rejects_bad_magic() {
        let mut reader = std::io::Cursor::new(b"not-an-archive".to_vec());
        let err = list_store_archive(&mut reader).await.unwrap_err();
        assert!(err.to_string().contains("archive magic"));
    }

    #[tokio::test]
    async fn archive_list_rejects_header_end_count_mismatch() {
        const DECLARED_RECORD_COUNT: u32 = 1;
        const ACTUAL_RECORD_COUNT: u32 = 0;
        let mut archive = Vec::new();
        archive.extend_from_slice(ARCHIVE_MAGIC);
        write_frame(
            &mut archive,
            &ArchiveFrame::Header(ArchiveHeaderFrame {
                format: ARCHIVE_FORMAT_NAME.to_string(),
                version: ARCHIVE_VERSION,
                store_prefix: "/mantle/store".to_string(),
                record_count: DECLARED_RECORD_COUNT,
                roots: vec![],
                compatibility: ARCHIVE_COMPATIBILITY.to_string(),
                payload_len: 0,
            }),
        )
        .await
        .unwrap();
        write_frame(
            &mut archive,
            &ArchiveFrame::End(ArchiveEndFrame {
                record_count: ACTUAL_RECORD_COUNT,
                total_payload_bytes: 0,
                payload_len: 0,
            }),
        )
        .await
        .unwrap();

        let mut reader = std::io::Cursor::new(archive);
        let err = list_store_archive(&mut reader).await.unwrap_err();
        assert!(err.to_string().contains("header/end record count mismatch"));
    }

    #[tokio::test]
    async fn export_closure_includes_references_deterministically() {
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let dep = signed_pathinfo(&store, "closure-dep", b"dep").await;
        let mut root = signed_pathinfo(&store, "closure-root", b"root").await;
        root.references.push(dep.store_path.clone());
        sign_pathinfo(&mut root);
        store.pathinfo_service().put(root.clone()).await.unwrap();
        store.pathinfo_service().put(dep.clone()).await.unwrap();

        let plan =
            plan_export_closure(&store, std::slice::from_ref(&root), &ArchiveExportOptions { trust_unsigned: false })
                .await
                .unwrap();
        let paths = plan.iter().map(|pi| pi.store_path.to_string()).collect::<Vec<_>>();
        assert_eq!(paths, vec![dep.store_path.to_string(), root.store_path.to_string()]);
    }

    #[tokio::test]
    async fn missing_closure_reference_fails_export_plan() {
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let missing = StorePath::from_name_and_digest_fixed("missing-dep", [9u8; 20]).unwrap();
        let mut root = signed_pathinfo(&store, "missing-root", b"root").await;
        root.references.push(missing.clone());
        sign_pathinfo(&mut root);
        store.pathinfo_service().put(root.clone()).await.unwrap();

        let err =
            plan_export_closure(&store, std::slice::from_ref(&root), &ArchiveExportOptions { trust_unsigned: false })
                .await
                .unwrap_err();
        assert!(err.to_string().contains("missing closure facts"));
    }

    // r[verify store_transports.archive_export_closure]
    #[tokio::test]
    async fn archive_export_rejects_stale_final_nar_facts_before_writing() {
        const STALE_HASH_MASK: u8 = 1;
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let mut path_info = signed_pathinfo(&store, "stale-final-nar", b"fresh final bytes").await;
        path_info.nar_sha256[0] ^= STALE_HASH_MASK;
        path_info.signatures.clear();
        sign_pathinfo(&mut path_info);
        store.pathinfo_service().put(path_info.clone()).await.unwrap();

        let mut archive = Vec::new();
        let error =
            export_store_archive(&store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
                trust_unsigned: false,
            })
            .await
            .unwrap_err();

        assert!(error.to_string().contains("stale final NAR facts"));
        assert!(archive.is_empty(), "stale PathInfo must fail before archive magic");
    }

    #[tokio::test]
    async fn archive_import_rejects_existing_path_with_stale_final_nar_facts() {
        const STALE_HASH_MASK: u8 = 1;
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&source_store, "stale-local-hit", b"final local bytes").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let mut stale_path_info = path_info.clone();
        stale_path_info.nar_sha256[0] ^= STALE_HASH_MASK;
        stale_path_info.signatures.clear();
        replace_first_path_frame_metadata(&mut archive, |frame| {
            frame["path_info"] = serde_json::to_value(&stale_path_info).unwrap();
        });

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let dest_path_info = signed_pathinfo(&dest_store, "stale-local-hit", b"final local bytes").await;
        assert_eq!(dest_path_info.node, stale_path_info.node);
        dest_store.pathinfo_service().put(stale_path_info).await.unwrap();
        let mut reader = std::io::Cursor::new(archive);
        let error = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: true,
            trusted_public_keys: Vec::new(),
            materialize: false,
        })
        .await
        .unwrap_err();

        assert!(error.to_string().contains("rejects local stale final NAR facts"));
        assert!(reader.position() < u64::try_from(reader.get_ref().len()).unwrap());
    }

    // r[verify store_transports.archive_import_idempotent]
    #[tokio::test]
    async fn archive_import_rejects_ca_metadata_for_another_store_path() {
        const WRONG_CA_HASH_BYTE: u8 = 0x5A;
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = marker_ca_pathinfo(&source_store, "wrong-ca-root", b"trusted final bytes").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let wrong_ca = nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256(
            [WRONG_CA_HASH_BYTE; SHA256_DIGEST_BYTES],
        ));
        replace_first_path_frame_metadata(&mut archive, |frame| {
            frame["path_info"]["ca"] = serde_json::to_value(wrong_ca).unwrap();
        });

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut reader = std::io::Cursor::new(archive);
        let error = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: true,
            trusted_public_keys: Vec::new(),
            materialize: false,
        })
        .await
        .unwrap_err();

        assert!(error.to_string().contains("does not derive its signed store-path identity"));
        assert!(dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn archive_export_refuses_unsigned_without_escape_hatch() {
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let mut path_info = signed_pathinfo(&store, "unsigned-root", b"unsigned archive").await;
        path_info.signatures.clear();
        store.pathinfo_service().put(path_info.clone()).await.unwrap();

        let mut rejected_archive = Vec::new();
        let rejected = export_store_archive(
            &store,
            std::slice::from_ref(&path_info),
            &mut rejected_archive,
            &ArchiveExportOptions { trust_unsigned: false },
        )
        .await
        .unwrap_err();
        assert!(rejected.to_string().contains("unsigned"));
        assert!(rejected_archive.is_empty());

        let mut accepted_archive = Vec::new();
        let accepted = export_store_archive(
            &store,
            std::slice::from_ref(&path_info),
            &mut accepted_archive,
            &ArchiveExportOptions { trust_unsigned: true },
        )
        .await
        .unwrap();
        assert_eq!(accepted.exported_count, 1);
        assert!(accepted_archive.starts_with(ARCHIVE_MAGIC));
    }

    #[tokio::test]
    async fn archive_import_rejects_untrusted_signature_without_persisting() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&source_store, "untrusted-root", b"untrusted archive").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut reader = std::io::Cursor::new(archive);
        let err = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![wrong_verifying_key()],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("untrusted-signature"));
        assert!(dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn archive_import_rejects_tampered_payload_without_persisting() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let payload = b"tamper me";
        let path_info = signed_pathinfo(&source_store, "tamper-root", payload).await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        tamper_payload_content(&mut archive, payload);

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut reader = std::io::Cursor::new(archive);
        let err = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("mismatch") || err.to_string().contains("ingesting"));
        assert!(dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn archive_import_rejects_unsupported_ca_metadata_without_persisting() {
        const UNSUPPORTED_CA_HASH_ALGO: &str = "unsupported";
        const VALID_CA_HASH_BASE32: &str = "1fnf2m46ya7r7afkcb8ba2j0sc4a85m749sh9jz64g4hx6z3r088";
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&source_store, "unsupported-ca-root", b"unsupported ca archive").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        replace_first_path_frame_metadata(&mut archive, |frame| {
            frame["path_info"]["ca"] = serde_json::json!({
                "hash": VALID_CA_HASH_BASE32,
                "hashAlgo": UNSUPPORTED_CA_HASH_ALGO,
            });
        });

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut reader = std::io::Cursor::new(archive);
        let err = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("parsing archive frame metadata"));
        assert!(dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn archive_import_rejects_truncated_payload_without_persisting() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&source_store, "truncated-root", b"truncated archive").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        truncate_first_payload(&mut archive);

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut reader = std::io::Cursor::new(archive);
        let err = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("ingesting") || err.to_string().contains("mismatch"));
        assert!(dest_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn archive_import_rejects_conflicting_local_pathinfo() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&source_store, "conflict-root", b"archive content").await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let stale = signed_pathinfo(&dest_store, "conflict-root", b"stale local content").await;
        dest_store.pathinfo_service().put(stale.clone()).await.unwrap();
        let mut reader = std::io::Cursor::new(archive);
        let err = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("conflicts with archive metadata"));
        let retained = dest_store.pathinfo_service().get(*stale.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(retained.nar_sha256, stale.nar_sha256);
    }

    #[tokio::test]
    async fn archive_import_skips_content_identical_unsigned_local_pathinfo() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let signed = signed_pathinfo(&source_store, "adopted-root", b"identical content").await;
        source_store.pathinfo_service().put(signed.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&signed), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut unsigned_local = signed_pathinfo(&dest_store, "adopted-root", b"identical content").await;
        unsigned_local.signatures.clear();
        unsigned_local.deriver = None;
        dest_store.pathinfo_service().put(unsigned_local.clone()).await.unwrap();

        let mut reader = std::io::Cursor::new(archive);
        let report = import_store_archive(&dest_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap();
        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_already_present_count, 1);
    }

    #[tokio::test]
    async fn archive_import_enriches_unsigned_local_pathinfo_with_trusted_signatures() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let mut signed = signed_pathinfo(&source_store, "enrich-root", b"identical enriched content").await;
        signed.deriver = Some(StorePath::from_name_and_digest_fixed("enrich-root.drv", [0x33u8; 20]).unwrap());
        source_store.pathinfo_service().put(signed.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&signed), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut unsigned_local = signed_pathinfo(&dest_store, "enrich-root", b"identical enriched content").await;
        unsigned_local.signatures.clear();
        unsigned_local.deriver = None;
        dest_store.pathinfo_service().put(unsigned_local.clone()).await.unwrap();

        let options = ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        };
        let mut reader = std::io::Cursor::new(archive.clone());
        let report = import_store_archive(&dest_store, &mut reader, &options).await.unwrap();
        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_already_present_count, 1);

        let enriched = dest_store.pathinfo_service().get(*unsigned_local.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(enriched.signatures, signed.signatures);
        assert_eq!(enriched.deriver, signed.deriver);
        assert_eq!(enriched.store_path, unsigned_local.store_path);
        assert_eq!(enriched.node, unsigned_local.node);
        assert_eq!(enriched.nar_size, unsigned_local.nar_size);
        assert_eq!(enriched.nar_sha256, unsigned_local.nar_sha256);
        assert_eq!(enriched.references, unsigned_local.references);
        assert_eq!(enriched.ca, unsigned_local.ca);

        let mut second_reader = std::io::Cursor::new(archive);
        let second_report = import_store_archive(&dest_store, &mut second_reader, &options).await.unwrap();
        assert_eq!(second_report.imported_count, 0);
        assert_eq!(second_report.skipped_already_present_count, 1);
        let after_second =
            dest_store.pathinfo_service().get(*unsigned_local.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(after_second, enriched);
    }

    #[tokio::test]
    async fn archive_import_rejects_untrusted_signature_even_when_content_matches_unsigned_local() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let signed = signed_pathinfo(&source_store, "untrusted-local-match", b"shared content").await;
        source_store.pathinfo_service().put(signed.clone()).await.unwrap();
        let mut signed_archive = Vec::new();
        export_store_archive(
            &source_store,
            std::slice::from_ref(&signed),
            &mut signed_archive,
            &ArchiveExportOptions { trust_unsigned: false },
        )
        .await
        .unwrap();

        let mut unsigned_archive = Vec::new();
        export_store_archive(
            &source_store,
            std::slice::from_ref(&signed),
            &mut unsigned_archive,
            &ArchiveExportOptions { trust_unsigned: true },
        )
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut unsigned_local = signed_pathinfo(&dest_store, "untrusted-local-match", b"shared content").await;
        unsigned_local.signatures.clear();
        unsigned_local.deriver = None;
        dest_store.pathinfo_service().put(unsigned_local.clone()).await.unwrap();

        let mut wrong_key_reader = std::io::Cursor::new(signed_archive);
        let err = import_store_archive(&dest_store, &mut wrong_key_reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![wrong_verifying_key()],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("untrusted-signature"), "{err}");

        let retained = dest_store.pathinfo_service().get(*unsigned_local.store_path.digest()).await.unwrap().unwrap();
        assert!(retained.signatures.is_empty());
        assert_eq!(retained, unsigned_local);

        let mut unsigned_reader = std::io::Cursor::new(unsigned_archive);
        let unsigned_err = import_store_archive(&dest_store, &mut unsigned_reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(unsigned_err.to_string().contains("untrusted-signature"), "{unsigned_err}");

        let retained_after_unsigned =
            dest_store.pathinfo_service().get(*unsigned_local.store_path.digest()).await.unwrap().unwrap();
        assert!(retained_after_unsigned.signatures.is_empty());
        assert_eq!(retained_after_unsigned, unsigned_local);
    }

    #[tokio::test]
    async fn archive_import_enrichment_merges_only_verified_signatures_and_preserves_existing_deriver() {
        let raw_a = ed25519_dalek::SigningKey::from_bytes(&[0x11u8; 32]);
        let key_a = SigningKey::new("enrich-a-1".to_string(), raw_a.clone());
        let pub_a = VerifyingKey::new("enrich-a-1".to_string(), raw_a.verifying_key());

        let raw_b = ed25519_dalek::SigningKey::from_bytes(&[0x22u8; 32]);
        let key_b = SigningKey::new("enrich-b-1".to_string(), raw_b.clone());
        let pub_b = VerifyingKey::new("enrich-b-1".to_string(), raw_b.verifying_key());

        let raw_untrusted = ed25519_dalek::SigningKey::from_bytes(&[0x33u8; 32]);
        let key_untrusted = SigningKey::new("enrich-untrusted-1".to_string(), raw_untrusted);

        let drv_first = StorePath::from_name_and_digest_fixed("multi-sig.drv", [0x44u8; 20]).unwrap();
        let drv_second = StorePath::from_name_and_digest_fixed("multi-sig-other.drv", [0x55u8; 20]).unwrap();

        let source_temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(source_temp.path(), "/mantle/store").await;
        let mut incoming = signed_pathinfo(&source_store, "multi-sig-root", b"multi-sig payload").await;
        incoming.signatures.clear();
        sign_pathinfo_with_key(&mut incoming, &key_a);
        sign_pathinfo_with_key(&mut incoming, &key_b);
        sign_pathinfo_with_key(&mut incoming, &key_untrusted);
        incoming.deriver = Some(drv_first.clone());
        source_store.pathinfo_service().put(incoming.clone()).await.unwrap();

        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&incoming), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut local = signed_pathinfo(&dest_store, "multi-sig-root", b"multi-sig payload").await;
        local.signatures.clear();
        sign_pathinfo_with_key(&mut local, &key_a);
        local.deriver = None;
        dest_store.pathinfo_service().put(local.clone()).await.unwrap();

        let options = ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![pub_a.clone(), pub_b.clone()],
            materialize: false,
        };
        let report = import_store_archive(&dest_store, &mut std::io::Cursor::new(archive), &options).await.unwrap();
        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_already_present_count, 1);

        let enriched = dest_store.pathinfo_service().get(*local.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(enriched.signatures.len(), 2);
        let sig_names: BTreeSet<&str> = enriched.signatures.iter().map(|sig| sig.name().as_str()).collect();
        assert_eq!(sig_names, BTreeSet::from(["enrich-a-1", "enrich-b-1"]));
        assert_eq!(enriched.deriver, Some(drv_first.clone()));
        assert!(path_info_content_matches(&local, &enriched));

        // A subsequent archive with a different deriver must not overwrite the existing deriver.
        let mut second_incoming = incoming.clone();
        second_incoming.deriver = Some(drv_second);
        source_store.pathinfo_service().put(second_incoming.clone()).await.unwrap();
        let mut second_archive = Vec::new();
        export_store_archive(
            &source_store,
            std::slice::from_ref(&second_incoming),
            &mut second_archive,
            &ArchiveExportOptions { trust_unsigned: false },
        )
        .await
        .unwrap();

        let second_report = import_store_archive(&dest_store, &mut std::io::Cursor::new(second_archive), &options)
            .await
            .unwrap();
        assert_eq!(second_report.imported_count, 0);
        assert_eq!(second_report.skipped_already_present_count, 1);
        let after_second = dest_store.pathinfo_service().get(*local.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(after_second.deriver, Some(drv_first));
        assert_eq!(after_second.signatures, enriched.signatures);
    }

    #[tokio::test]
    async fn archive_import_enrichment_does_not_persist_on_tampered_payload() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let payload = b"untampered archive bytes";
        let signed = signed_pathinfo(&source_store, "tamper-enrich", payload).await;
        source_store.pathinfo_service().put(signed.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&signed), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        tamper_payload_content(&mut archive, payload);

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut unsigned_local = signed_pathinfo(&dest_store, "tamper-enrich", payload).await;
        unsigned_local.signatures.clear();
        dest_store.pathinfo_service().put(unsigned_local.clone()).await.unwrap();

        let err = import_store_archive(&dest_store, &mut std::io::Cursor::new(archive), &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("mismatch"), "{err}");

        let retained = dest_store.pathinfo_service().get(*unsigned_local.store_path.digest()).await.unwrap().unwrap();
        assert!(retained.signatures.is_empty());
        assert_eq!(retained, unsigned_local);
    }

    #[tokio::test]
    async fn archive_import_enrichment_rejects_conflicting_references_even_with_trusted_signature() {
        let temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(temp.path(), "/mantle/store").await;
        let dep = signed_pathinfo(&source_store, "conflict-ref-dep", b"dep bytes").await;
        let mut signed = signed_pathinfo(&source_store, "conflict-ref-root", b"same root bytes").await;
        signed.references = vec![dep.store_path.clone()];
        signed.signatures.clear();
        sign_pathinfo(&mut signed);
        source_store.pathinfo_service().put(dep.clone()).await.unwrap();
        source_store.pathinfo_service().put(signed.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&signed), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut unsigned_local = signed_pathinfo(&dest_store, "conflict-ref-root", b"same root bytes").await;
        unsigned_local.signatures.clear();
        unsigned_local.references.clear();
        dest_store.pathinfo_service().put(unsigned_local.clone()).await.unwrap();

        let err = import_store_archive(&dest_store, &mut std::io::Cursor::new(archive), &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("conflicts with archive metadata"), "{err}");

        let retained = dest_store.pathinfo_service().get(*unsigned_local.store_path.digest()).await.unwrap().unwrap();
        assert!(retained.signatures.is_empty());
        assert!(retained.references.is_empty());
    }

    #[tokio::test]
    async fn archive_import_trust_unsigned_does_not_enrich_deriver_without_verified_signature() {
        let forged_drv = StorePath::from_name_and_digest_fixed("forged-deriver.drv", [0x66u8; 20]).unwrap();
        let rogue_raw = ed25519_dalek::SigningKey::from_bytes(&[0x77u8; 32]);
        let rogue_key = SigningKey::new("rogue-signer-1".to_string(), rogue_raw);

        let source_temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(source_temp.path(), "/mantle/store").await;
        let mut rogue_entry = signed_pathinfo(&source_store, "unsigned-no-enrich", b"shared immutable bytes").await;
        rogue_entry.signatures.clear();
        sign_pathinfo_with_key(&mut rogue_entry, &rogue_key);
        rogue_entry.deriver = Some(forged_drv.clone());
        source_store.pathinfo_service().put(rogue_entry.clone()).await.unwrap();

        let mut unsigned_archive = Vec::new();
        export_store_archive(
            &source_store,
            std::slice::from_ref(&rogue_entry),
            &mut unsigned_archive,
            &ArchiveExportOptions { trust_unsigned: true },
        )
        .await
        .unwrap();

        let mut rogue_signed_archive = Vec::new();
        export_store_archive(
            &source_store,
            std::slice::from_ref(&rogue_entry),
            &mut rogue_signed_archive,
            &ArchiveExportOptions { trust_unsigned: false },
        )
        .await
        .unwrap();

        let dest_temp = tempfile::tempdir().unwrap();
        let dest_store = open_test_store(dest_temp.path(), "/mantle/store").await;
        let mut local = signed_pathinfo(&dest_store, "unsigned-no-enrich", b"shared immutable bytes").await;
        local.signatures.clear();
        local.deriver = None;
        dest_store.pathinfo_service().put(local.clone()).await.unwrap();

        let options = ArchiveImportOptions {
            trust_unsigned: true,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        };

        let unsigned_report = import_store_archive(&dest_store, &mut std::io::Cursor::new(unsigned_archive), &options)
            .await
            .unwrap();
        assert_eq!(unsigned_report.imported_count, 0);
        assert_eq!(unsigned_report.skipped_already_present_count, 1);
        let after_unsigned = dest_store.pathinfo_service().get(*local.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(after_unsigned, local);
        assert!(after_unsigned.deriver.is_none());
        assert!(after_unsigned.signatures.is_empty());

        let rogue_report = import_store_archive(&dest_store, &mut std::io::Cursor::new(rogue_signed_archive), &options)
            .await
            .unwrap();
        assert_eq!(rogue_report.imported_count, 0);
        assert_eq!(rogue_report.skipped_already_present_count, 1);
        let after_rogue = dest_store.pathinfo_service().get(*local.store_path.digest()).await.unwrap().unwrap();
        assert_eq!(after_rogue, local);
        assert!(after_rogue.deriver.is_none());
        assert!(after_rogue.signatures.is_empty());
    }

    struct ReadOnlyTreeGuard {
        saved: Vec<(PathBuf, std::fs::Permissions)>,
    }

    impl ReadOnlyTreeGuard {
        fn lock(root: &std::path::Path) -> Self {
            let mut directories = vec![root.to_path_buf()];
            let mut visited_directories = Vec::new();
            let mut saved = Vec::new();
            while let Some(directory) = directories.pop() {
                let dir_permissions = std::fs::metadata(&directory).unwrap().permissions();
                visited_directories.push((directory.clone(), dir_permissions));
                for entry in std::fs::read_dir(&directory).unwrap() {
                    let path = entry.unwrap().path();
                    let metadata = std::fs::symlink_metadata(&path).unwrap();
                    if metadata.file_type().is_symlink() {
                        continue;
                    }
                    if metadata.is_dir() {
                        directories.push(path);
                        continue;
                    }
                    let original = metadata.permissions();
                    let mut readonly = original.clone();
                    readonly.set_readonly(true);
                    std::fs::set_permissions(&path, readonly).unwrap();
                    saved.push((path, original));
                }
            }
            for (directory, original) in visited_directories.into_iter().rev() {
                let mut readonly = original.clone();
                readonly.set_readonly(true);
                std::fs::set_permissions(&directory, readonly).unwrap();
                saved.push((directory, original));
            }
            Self { saved }
        }
    }

    impl Drop for ReadOnlyTreeGuard {
        fn drop(&mut self) {
            for (path, original) in self.saved.iter().rev() {
                if path.exists() {
                    let _ = std::fs::set_permissions(path, original.clone());
                }
            }
        }
    }

    #[tokio::test]
    async fn archive_import_skips_read_only_base_layer_without_overlay_backfill() {
        let base_temp = tempfile::tempdir().unwrap();
        let base_store = open_test_store(base_temp.path(), "/mantle/store").await;
        let base_state_dir = base_store.state_dir().to_path_buf();
        std::fs::write(base_state_dir.join("overlay-trusted-public-keys"), format!("{}\n", test_keypair().1)).unwrap();

        let mut base_entry = signed_pathinfo(&base_store, "overlay-base-root", b"base layer payload").await;
        base_entry.deriver = None;
        base_store.pathinfo_service().put(base_entry.clone()).await.unwrap();
        drop(base_store);
        let _restore_writable = ReadOnlyTreeGuard::lock(&base_state_dir);

        // Build a content-identical archive carrying an extra signing key (not in overlay trust
        // policy) and a deriver so any erroneous backfill into layer 0 would both write layer 0
        // and fail overlay trust validation on subsequent reads.
        let extra_raw = ed25519_dalek::SigningKey::from_bytes(&[0x88u8; 32]);
        let extra_signer = SigningKey::new("archive-extra-1".to_string(), extra_raw.clone());
        let extra_pub = VerifyingKey::new("archive-extra-1".to_string(), extra_raw.verifying_key());
        let extra_drv = StorePath::from_name_and_digest_fixed("overlay-base-root.drv", [0x99u8; 20]).unwrap();

        let source_temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(source_temp.path(), "/mantle/store").await;
        let mut incoming = signed_pathinfo(&source_store, "overlay-base-root", b"base layer payload").await;
        incoming.signatures.clear();
        sign_pathinfo_with_key(&mut incoming, &extra_signer);
        incoming.deriver = Some(extra_drv);
        source_store.pathinfo_service().put(incoming.clone()).await.unwrap();

        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&incoming), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let overlay_temp = tempfile::tempdir().unwrap();
        let overlay_state_dir = overlay_temp.path().join("state");
        std::fs::create_dir_all(&overlay_state_dir).unwrap();
        std::fs::write(overlay_state_dir.join("overlay-trusted-public-keys"), format!("{}\n", test_keypair().1))
            .unwrap();
        let overlay_store = StoreHandle::open_overlay(StoreConfig {
            source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
            backend: crate::StoreBackend::Snix,
            state_dir: overlay_state_dir.clone(),
            output_dir: overlay_temp.path().join("store"),
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/mantle/store".to_string(),
            base_state_dirs: vec![base_state_dir],
        })
        .await
        .unwrap();

        let report = import_store_archive(&overlay_store, &mut std::io::Cursor::new(archive), &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![extra_pub],
            materialize: false,
        })
        .await
        .unwrap();
        assert_eq!(report.imported_count, 0);
        assert_eq!(report.skipped_already_present_count, 1);

        let layered = overlay_store.path_info_with_layer(&base_entry.store_path).await.unwrap().unwrap();
        assert_eq!(layered.layer, crate::layer::StoreLayer::Base { index: 1 });
        assert!(layered.shadows.is_empty());
        assert_eq!(layered.value, base_entry);
        drop(overlay_store);

        let standalone_overlay = open_test_store(overlay_temp.path(), "/mantle/store").await;
        assert!(
            standalone_overlay.pathinfo_service().get(*base_entry.store_path.digest()).await.unwrap().is_none(),
            "read-only base-layer hit must not backfill into writable layer 0"
        );
    }

    #[tokio::test]
    async fn archive_list_drains_non_seekable_payloads_in_bounded_chunks() {
        const NON_SEEK_CHUNK_BYTES: usize = 7;
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let first = signed_pathinfo(&store, "stream-a", b"first streamed payload").await;
        let second = signed_pathinfo(&store, "stream-b", b"second streamed payload").await;
        store.pathinfo_service().put(first.clone()).await.unwrap();
        store.pathinfo_service().put(second.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&store, &[first.clone(), second.clone()], &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let mut reader = ChunkedAsyncRead::new(archive, NON_SEEK_CHUNK_BYTES);
        let listed = list_store_archive(&mut reader).await.unwrap();
        let paths = listed.paths.iter().map(|path| path.store_path.clone()).collect::<BTreeSet<_>>();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&first.store_path.to_string()));
        assert!(paths.contains(&second.store_path.to_string()));
    }

    #[tokio::test]
    async fn archive_list_rejects_stream_corruption_even_with_resealed_payload_blake3() {
        const INPUT_CHUNK_BYTES: usize = 113;
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let payload = vec![b'x'; ARCHIVE_IO_BUFFER_BYTES + 1];
        let path_info = signed_pathinfo(&store, "list-integrity-root", &payload).await;
        store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let mut valid = ChunkedAsyncRead::new(archive.clone(), INPUT_CHUNK_BYTES);
        let listed = list_store_archive(&mut valid).await.unwrap();
        assert_eq!(listed.paths[0].nar_sha256_hex, data_encoding::HEXLOWER.encode(&path_info.nar_sha256));
        assert_eq!(listed.total_payload_bytes, path_info.nar_size);

        let mut corrupted = archive;
        tamper_payload_content(&mut corrupted, &payload);
        let mut reader = ChunkedAsyncRead::new(corrupted.clone(), INPUT_CHUNK_BYTES);
        let error = list_store_archive(&mut reader).await.unwrap_err();
        assert!(error.to_string().contains("archive payload BLAKE3 mismatch"));

        let replacement_blake3 = blake3::hash(&corrupted[first_payload_range(&corrupted)]).to_hex().to_string();
        replace_first_path_frame_metadata(&mut corrupted, |frame| {
            frame["payload_blake3"] = serde_json::Value::String(replacement_blake3);
        });
        let mut reader = ChunkedAsyncRead::new(corrupted, INPUT_CHUNK_BYTES);
        let error = list_store_archive(&mut reader).await.unwrap_err();
        assert!(error.to_string().contains("archive payload SHA-256 mismatch"));
    }

    #[tokio::test]
    async fn archive_list_rejects_signed_size_mismatch_and_truncated_stream() {
        const INPUT_CHUNK_BYTES: usize = 7;
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let path_info = signed_pathinfo(&store, "list-size-root", b"bounded stream payload").await;
        store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let mut wrong_size = archive.clone();
        replace_first_path_frame_metadata(&mut wrong_size, |frame| {
            frame["path_info"]["nar_size"] = serde_json::Value::from(path_info.nar_size + 1);
        });
        let mut reader = ChunkedAsyncRead::new(wrong_size, INPUT_CHUNK_BYTES);
        let error = list_store_archive(&mut reader).await.unwrap_err();
        assert!(error.to_string().contains("archive payload NAR size mismatch"));

        truncate_first_payload(&mut archive);
        let mut reader = ChunkedAsyncRead::new(archive, INPUT_CHUNK_BYTES);
        let error = list_store_archive(&mut reader).await.unwrap_err();
        assert!(error.to_string().contains("archive ended while draining"));
    }

    // r[verify store_transports.nix_archive_castore_separation]
    #[tokio::test]
    async fn large_archive_payload_stays_on_the_chunked_castore_ingest_path() {
        const BUFFER_MULTIPLIER: usize = 8;
        const LARGE_PAYLOAD_BYTES: usize = ARCHIVE_IO_BUFFER_BYTES * BUFFER_MULTIPLIER + 1;
        const INPUT_CHUNK_BYTES: usize = 4_096;
        const PAYLOAD_BYTE: u8 = 0x5a;
        let source_temp = tempfile::tempdir().unwrap();
        let source_store = open_test_store(source_temp.path(), "/mantle/store").await;
        let payload = vec![PAYLOAD_BYTE; LARGE_PAYLOAD_BYTES];
        let path_info = signed_pathinfo(&source_store, "large-stream", &payload).await;
        source_store.pathinfo_service().put(path_info.clone()).await.unwrap();
        let mut archive = Vec::new();
        export_store_archive(&source_store, std::slice::from_ref(&path_info), &mut archive, &ArchiveExportOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        let destination_temp = tempfile::tempdir().unwrap();
        let destination_store = open_test_store(destination_temp.path(), "/mantle/store").await;
        let mut reader = ChunkedAsyncRead::new(archive, INPUT_CHUNK_BYTES);
        let report = import_store_archive(&destination_store, &mut reader, &ArchiveImportOptions {
            trust_unsigned: false,
            trusted_public_keys: vec![test_keypair().1],
            materialize: false,
        })
        .await
        .unwrap();
        let retained = destination_store.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap();
        assert_eq!(report.imported_count, 1);
        assert!(report.total_payload_bytes > u64::try_from(LARGE_PAYLOAD_BYTES).unwrap());
        assert!(retained.is_some());
    }

    #[test]
    fn pathinfo_fixture_service_is_bounded() {
        const {
            assert!(MAX_ARCHIVE_RECORDS > 0);
            assert!(MAX_ARCHIVE_METADATA_BYTES >= FRAME_LEN_BYTES);
        }
        let service = LruPathInfoService::with_capacity("archive-fixture".to_string(), NonZeroUsize::new(32).unwrap());
        let _: Arc<dyn PathInfoService> = Arc::new(service);
    }

    fn encode_test_frame(frame: &ArchiveFrame) -> Vec<u8> {
        let encoded = serde_json::to_vec(frame).unwrap();
        let len = u32::try_from(encoded.len()).unwrap();
        let mut out = Vec::with_capacity(FRAME_LEN_BYTES + encoded.len());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&encoded);
        out
    }

    fn header_frame_bytes(record_count: u32) -> Vec<u8> {
        let mut bytes = Vec::from(ARCHIVE_MAGIC);
        bytes.extend_from_slice(&encode_test_frame(&ArchiveFrame::Header(ArchiveHeaderFrame {
            format: ARCHIVE_FORMAT_NAME.to_string(),
            version: ARCHIVE_VERSION,
            store_prefix: "/mantle/store".to_string(),
            record_count,
            roots: Vec::new(),
            compatibility: ARCHIVE_COMPATIBILITY.to_string(),
            payload_len: 0,
        })));
        bytes
    }

    #[tokio::test]
    async fn archive_list_rejects_inflated_record_count_header_without_oom() {
        let max_records_u32 = u32::try_from(MAX_ARCHIVE_RECORDS).unwrap();
        let bytes = header_frame_bytes(max_records_u32);
        let mut reader = std::io::Cursor::new(bytes);
        let err = list_store_archive(&mut reader).await.unwrap_err();
        assert!(err.to_string().contains("reading archive frame length"));

        let over_limit = header_frame_bytes(max_records_u32.saturating_add(1));
        let mut over_reader = std::io::Cursor::new(over_limit);
        let over_err = list_store_archive(&mut over_reader).await.unwrap_err();
        assert!(over_err.to_string().contains("archive record count exceeds"));
    }

    #[tokio::test]
    async fn archive_list_rejects_malformed_frames_and_headers() {
        let mut zero_len = Vec::from(ARCHIVE_MAGIC);
        zero_len.extend_from_slice(&0u32.to_le_bytes());
        assert!(
            list_store_archive(&mut std::io::Cursor::new(zero_len))
                .await
                .unwrap_err()
                .to_string()
                .contains("outside 1..=")
        );

        let mut oversized_len = Vec::from(ARCHIVE_MAGIC);
        let too_big = u32::try_from(MAX_ARCHIVE_METADATA_BYTES + 1).unwrap();
        oversized_len.extend_from_slice(&too_big.to_le_bytes());
        assert!(
            list_store_archive(&mut std::io::Cursor::new(oversized_len))
                .await
                .unwrap_err()
                .to_string()
                .contains("outside 1..=")
        );

        let mut end_before_header = Vec::from(ARCHIVE_MAGIC);
        end_before_header.extend_from_slice(&encode_test_frame(&ArchiveFrame::End(ArchiveEndFrame {
            record_count: 0,
            total_payload_bytes: 0,
            payload_len: 0,
        })));
        assert!(
            list_store_archive(&mut std::io::Cursor::new(end_before_header))
                .await
                .unwrap_err()
                .to_string()
                .contains("before header")
        );

        let mut repeated_header = header_frame_bytes(0);
        repeated_header.extend_from_slice(&encode_test_frame(&ArchiveFrame::Header(ArchiveHeaderFrame {
            format: ARCHIVE_FORMAT_NAME.to_string(),
            version: ARCHIVE_VERSION,
            store_prefix: "/mantle/store".to_string(),
            record_count: 0,
            roots: Vec::new(),
            compatibility: ARCHIVE_COMPATIBILITY.to_string(),
            payload_len: 0,
        })));
        assert!(
            list_store_archive(&mut std::io::Cursor::new(repeated_header))
                .await
                .unwrap_err()
                .to_string()
                .contains("repeated after first frame")
        );
    }

    #[tokio::test]
    async fn archive_list_accepts_exact_max_archive_records_when_fuzz_bounded() {
        if !MANTLE_FUZZING_ENABLED {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let store = open_test_store(temp.path(), "/mantle/store").await;
        let payload = b"bound";
        let path_info = signed_pathinfo(&store, "bound-item", payload).await;
        let nar = render_nar_bytes(&store, &path_info.node).await;
        let nar_blake3 = blake3::hash(&nar).to_hex().to_string();

        let build_n_records = |count: usize, header_count: u32, end_count: u32| -> Vec<u8> {
            let mut out = header_frame_bytes(header_count);
            for index in 0..count {
                let mut entry = path_info.clone();
                let mut digest = [0u8; 20];
                digest[0..8].copy_from_slice(&(index as u64).to_le_bytes());
                entry.store_path = StorePath::from_name_and_digest_fixed("bound-item", digest).unwrap();
                out.extend_from_slice(&encode_test_frame(&ArchiveFrame::Path(Box::new(ArchivePathFrame {
                    path_info: entry,
                    root: true,
                    payload_len: nar.len() as u64,
                    payload_blake3: nar_blake3.clone(),
                }))));
                out.extend_from_slice(&nar);
            }
            out.extend_from_slice(&encode_test_frame(&ArchiveFrame::End(ArchiveEndFrame {
                record_count: end_count,
                total_payload_bytes: (nar.len() as u64) * u64::from(end_count),
                payload_len: 0,
            })));
            out
        };

        let max_u32 = u32::try_from(MAX_ARCHIVE_RECORDS).unwrap();
        let exact = build_n_records(MAX_ARCHIVE_RECORDS, max_u32, max_u32);
        let listed = list_store_archive(&mut std::io::Cursor::new(exact)).await.unwrap();
        assert_eq!(listed.paths.len(), MAX_ARCHIVE_RECORDS);

        let extra = build_n_records(MAX_ARCHIVE_RECORDS + 1, max_u32, max_u32);
        let err = list_store_archive(&mut std::io::Cursor::new(extra)).await.unwrap_err();
        assert!(err.to_string().contains("archive record count exceeded"));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        #[test]
        fn proptest_list_store_archive_chunk_invariance_and_roundtrip(
            payload_a in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..=128),
            payload_b in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..=128),
            chunk_size in 1usize..=64,
            mutate_idx in proptest::option::of(0usize..512),
            mutate_xor in 1u8..=255,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let temp = tempfile::tempdir().unwrap();
                let store = open_test_store(temp.path(), "/mantle/store").await;
                let info_a = signed_pathinfo(&store, "prop-a", &payload_a).await;
                let info_b = signed_pathinfo(&store, "prop-b", &payload_b).await;
                store.pathinfo_service().put(info_a.clone()).await.unwrap();
                store.pathinfo_service().put(info_b.clone()).await.unwrap();

                let mut archive = Vec::new();
                let exported = export_store_archive(
                    &store,
                    &[info_a.clone(), info_b.clone()],
                    &mut archive,
                    &ArchiveExportOptions { trust_unsigned: false },
                )
                .await
                .unwrap();
                assert_eq!(exported.exported_count, 2);

                let direct = list_store_archive(&mut std::io::Cursor::new(archive.clone())).await.unwrap();
                let chunked = list_store_archive(&mut ChunkedAsyncRead::new(archive.clone(), chunk_size))
                    .await
                    .unwrap();
                assert_eq!(direct, chunked);
                assert_eq!(direct.record_count, 2);
                assert_eq!(direct.total_payload_bytes, exported.total_payload_bytes);

                if let Some(raw_idx) = mutate_idx && !archive.is_empty() {
                    let idx = raw_idx % archive.len();
                    archive[idx] ^= mutate_xor;
                    let r1 = list_store_archive(&mut std::io::Cursor::new(archive.clone())).await;
                    let r2 = list_store_archive(&mut ChunkedAsyncRead::new(archive, chunk_size)).await;
                    assert_eq!(r1.is_ok(), r2.is_ok());
                    if let (Ok(ok1), Ok(ok2)) = (r1, r2) {
                        assert_eq!(ok1, ok2);
                    }
                }
            });
        }
    }
}
