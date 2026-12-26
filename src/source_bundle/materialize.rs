#![forbid(unsafe_code)]

use super::*;

pub(super) fn source_fetch_overrides_for_manifest(
    manifest: &SourceBundleManifest,
    available_sources: &[SourceRecord],
    pinned_sources: &[SourceRecord],
    source_state_blake3: &str,
) -> Result<(Vec<crunch_build::FetchSourceOverride>, Vec<tempfile::TempDir>), RunError> {
    let manifest_entries = manifest.records.len();
    let mut overrides = Vec::with_capacity(manifest_entries);
    let mut scratch_dirs = Vec::with_capacity(manifest_entries);
    let mut override_payloads = BTreeMap::new();
    for expected in &manifest.records {
        if !source_record_is_fetcher_input(expected) {
            continue;
        }
        let stored_record = imported_source_record_satisfies_fetcher_input(expected, available_sources, pinned_sources)
            .map_err(|blocker| RunError::Internal(format!("{} for {}", blocker.reason_code(), expected.identity)))?;
        let payload_digest = digest_source_entries(&stored_record.files)?;
        let (source_override, scratch_dir) = source_fetch_override_for_record(stored_record, source_state_blake3)?;
        let override_key = source_fetch_override_key(&source_override);
        if !admit_source_override_mapping(&mut override_payloads, override_key, payload_digest, &source_override.url)? {
            continue;
        }
        overrides.push(source_override);
        scratch_dirs.push(scratch_dir);
    }
    Ok((overrides, scratch_dirs))
}

pub(super) type SourceOverrideKey = (&'static str, String, Option<String>);

pub(super) fn admit_source_override_mapping(
    override_payloads: &mut BTreeMap<SourceOverrideKey, String>,
    key: SourceOverrideKey,
    payload_digest: String,
    url: &str,
) -> Result<bool, RunError> {
    if let Some(existing_digest) = override_payloads.get(&key) {
        if existing_digest != &payload_digest {
            return Err(RunError::Internal(format!("conflicting source override mapping for {url}")));
        }
        return Ok(false);
    }
    override_payloads.insert(key, payload_digest);
    assert!(!override_payloads.is_empty());
    debug_assert!(override_payloads.len() <= MAX_SOURCE_RECORDS);
    Ok(true)
}

fn source_fetch_override_key(source_override: &crunch_build::FetchSourceOverride) -> SourceOverrideKey {
    let kind = match source_override.kind {
        crunch_build::FetchSourceOverrideKind::File => "file",
        crunch_build::FetchSourceOverrideKind::Tarball => "tarball",
        crunch_build::FetchSourceOverrideKind::Executable => "executable",
        crunch_build::FetchSourceOverrideKind::Git => "git",
    };
    (kind, source_override.url.clone(), source_override.rev.clone())
}

/// No implicit precedence when a static source bundle and a signed dynamic
/// catalog both claim the same fetch URL/revision.
pub fn merge_source_fetch_overrides(
    mut static_sources: Vec<crunch_build::FetchSourceOverride>,
    dynamic_sources: Vec<crunch_build::FetchSourceOverride>,
) -> Result<Vec<crunch_build::FetchSourceOverride>, RunError> {
    let mut identities = BTreeSet::new();
    for entry in static_sources.iter().chain(&dynamic_sources) {
        let key = source_fetch_override_key(entry);
        if !identities.insert(key) {
            return Err(RunError::Internal(format!(
                "duplicate static and offline vendor source override for {}",
                entry.url,
            )));
        }
    }
    static_sources.extend(dynamic_sources);
    Ok(static_sources)
}

pub(crate) fn source_record_is_fetcher_input(record: &SourceRecord) -> bool {
    matches!(record.kind, SourceRecordKind::FixedUrl | SourceRecordKind::VcsSnapshot)
        || source_record_is_legacy_provider_fetch(record)
}

pub(super) fn source_record_is_legacy_provider_fetch(record: &SourceRecord) -> bool {
    record.kind == SourceRecordKind::BootstrapArchive
        && record.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str)
            == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_URL)
        && record.metadata.get(RECORD_METADATA_HASH_KEY).map(String::as_str)
            == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_HASH)
}

pub(super) fn bootstrap_provider_archive_record_matches(
    record: &SourceRecord,
    mode: BootstrapSourceBundleMode,
) -> bool {
    let record_mode = record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str);
    let is_legacy_compatible_mode = record_mode == Some(BootstrapSourceBundleMode::SelfBuildProof.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneInputs.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneFixedPoint.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneLockVendorInputs.as_str())
        || record_mode == Some(BootstrapSourceBundleMode::FreshCloneLockVendorFixedPoint.as_str());
    let is_mode_match = record_mode == Some(mode.as_str())
        || (mode == BootstrapSourceBundleMode::LegacySeed && is_legacy_compatible_mode);
    record.kind == SourceRecordKind::BootstrapArchive
        && is_mode_match
        && record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_PROVIDER_ARCHIVE)
}

fn imported_source_record_satisfies_fetcher_input<'a>(
    expected: &SourceRecord,
    available_sources: &'a [SourceRecord],
    pinned_sources: &[SourceRecord],
) -> Result<&'a SourceRecord, SourceFetchBlocker> {
    if adapter_declares_unsupported(expected) {
        return Err(SourceFetchBlocker::UnsupportedSourceAdapter);
    }
    if adapter_declares_untrusted(expected) {
        return Err(SourceFetchBlocker::UntrustedSourceAdapter);
    }
    let stored_record = find_matching_source_record(expected, available_sources);
    if source_record_requires_network(expected, stored_record) {
        return Err(SourceFetchBlocker::NetworkRequiredSource);
    }
    let Some(stored_record) = stored_record else {
        return Err(SourceFetchBlocker::MissingSourceState);
    };
    if source_record_is_stale_for_preflight(expected, stored_record) {
        return Err(SourceFetchBlocker::StaleSourceState);
    }
    if !source_record_is_pinned(expected, stored_record, pinned_sources) {
        return Err(SourceFetchBlocker::UnpinnedSourceState);
    }
    if stored_record.files.is_empty() {
        return Err(SourceFetchBlocker::MissingMaterializedPayload);
    }
    assert!(source_record_is_pinned(expected, stored_record, pinned_sources));
    assert!(!stored_record.files.is_empty());
    Ok(stored_record)
}

fn source_fetch_override_for_record(
    record: &SourceRecord,
    source_state_blake3: &str,
) -> Result<(crunch_build::FetchSourceOverride, tempfile::TempDir), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    assert!(!record.identity.is_empty());
    assert!(record.files.len() <= MAX_SOURCE_FILES_PER_RECORD);
    let kind = source_fetch_override_kind(record)?;
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing url metadata", record.identity)))?
        .clone();
    let rev = if kind == crunch_build::FetchSourceOverrideKind::Git {
        Some(
            record
                .metadata
                .get(FETCH_ENV_REV_KEY)
                .ok_or_else(|| {
                    RunError::Internal(format!("VCS source record {} is missing revision", record.identity))
                })?
                .clone(),
        )
    } else {
        None
    };
    let scratch_dir = tempfile::Builder::new()
        .prefix("mantle-source-fetch-")
        .tempdir()
        .map_err(|err| RunError::Internal(format!("creating source fetch scratch dir: {err}")))?;
    let payload_path = scratch_dir.path().join("payload");
    materialize_source_record_for_fetch_override(record, kind, &payload_path)?;
    Ok((
        crunch_build::FetchSourceOverride {
            url,
            kind,
            rev,
            payload_path,
            source_state_blake3: source_state_blake3.to_string(),
        },
        scratch_dir,
    ))
}

pub(super) fn source_fetch_override_kind(
    record: &SourceRecord,
) -> Result<crunch_build::FetchSourceOverrideKind, RunError> {
    match record.kind {
        SourceRecordKind::VcsSnapshot => Ok(crunch_build::FetchSourceOverrideKind::Git),
        SourceRecordKind::FixedUrl => {
            if record.metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) == Some("1") {
                return Ok(crunch_build::FetchSourceOverrideKind::Tarball);
            }
            if record.metadata.get(FETCH_ENV_EXECUTABLE_KEY).map(String::as_str) == Some("1") {
                return Ok(crunch_build::FetchSourceOverrideKind::Executable);
            }
            Ok(crunch_build::FetchSourceOverrideKind::File)
        }
        SourceRecordKind::BootstrapArchive if source_record_is_legacy_provider_fetch(record) => {
            if record.metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) != Some("1") {
                return Err(RunError::Internal(format!(
                    "legacy provider source record {} is not an unpacked fetch",
                    record.identity
                )));
            }
            Ok(crunch_build::FetchSourceOverrideKind::Tarball)
        }
        SourceRecordKind::LocalPath
        | SourceRecordKind::PackageMirror
        | SourceRecordKind::BootstrapArchive
        | SourceRecordKind::ProviderManifest
        | SourceRecordKind::ToolchainSourceRoot
        | SourceRecordKind::ProofInput => {
            Err(RunError::Internal(format!("source record {} is not a fixed fetcher input", record.identity)))
        }
    }
}

pub(crate) fn materialize_source_record_for_offline_use(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    let kind = source_fetch_override_kind(record)?;
    materialize_source_record_for_fetch_override(record, kind, target)?;
    let expected_hash = expected_source_record_hash(record)?;
    verify_captured_source_record(record, target, &expected_hash)?;
    assert!(target.exists());
    assert!(!record.files.is_empty());
    Ok(())
}

fn materialize_source_record_for_fetch_override(
    record: &SourceRecord,
    kind: crunch_build::FetchSourceOverrideKind,
    payload_path: &Path,
) -> Result<(), RunError> {
    match kind {
        crunch_build::FetchSourceOverrideKind::File | crunch_build::FetchSourceOverrideKind::Executable => {
            materialize_flat_fetch_record_payload(record, payload_path)
        }
        crunch_build::FetchSourceOverrideKind::Tarball if source_record_uses_tarball_archive_payload(record) => {
            materialize_tarball_archive_fetch_record(record, payload_path)
        }
        crunch_build::FetchSourceOverrideKind::Tarball | crunch_build::FetchSourceOverrideKind::Git => {
            materialize_source_record_payload(record, payload_path)
        }
    }
}

fn materialize_tarball_archive_fetch_record(record: &SourceRecord, payload_path: &Path) -> Result<(), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing URL", record.identity)))?;
    let archive_path = payload_path.with_extension("source-archive");
    materialize_flat_fetch_record_payload(record, &archive_path)?;
    let payload_text = payload_path
        .to_str()
        .ok_or_else(|| RunError::Internal("offline tarball output path is not UTF-8".to_string()))?;
    crunch_build::fetcher::unpack_archive_file(url, &archive_path, payload_text)
        .map_err(|error| RunError::Internal(format!("unpacking offline source archive {}: {error}", record.identity)))
}

fn materialize_flat_fetch_record_payload(record: &SourceRecord, payload_path: &Path) -> Result<(), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    if record.files.is_empty() {
        return Err(RunError::Internal(format!("flat source record {} has no file payload", record.identity)));
    }
    let path = record.files[0].path.as_str();
    if record.files.iter().any(|file| file.path != path || file.file_type != SourceFileType::Regular) {
        return Err(RunError::Internal(format!(
            "flat source record {} must contain exactly one logical regular file payload",
            record.identity
        )));
    }
    if record.files[0].chunk_index.is_some() {
        return materialize_chunked_regular_file_entries_at_path(&record.files, payload_path);
    }
    if record.files.len() != 1 {
        return Err(RunError::Internal(format!(
            "flat source record {} must contain exactly one file payload",
            record.identity
        )));
    }
    materialize_regular_file_entry(&record.files[0], payload_path)
}

fn materialize_chunked_regular_file_entries_at_path(
    files: &[SourceFileEntry],
    output_path: &Path,
) -> Result<(), RunError> {
    let min_chunks = usize::try_from(MIN_SOURCE_FILE_CHUNK_COUNT)
        .map_err(|_| RunError::Internal("minimum source file chunk count exceeds usize".to_string()))?;
    assert!(files.len() >= min_chunks);
    let mut output = fs::File::create(output_path)
        .map_err(|err| RunError::Internal(format!("creating chunked source file {}: {err}", output_path.display())))?;
    for file in files {
        let content = decode_regular_file_content(file)?;
        output.write_all(&content).map_err(|err| {
            RunError::Internal(format!("writing chunked source file {}: {err}", output_path.display()))
        })?;
    }
    output
        .flush()
        .map_err(|err| RunError::Internal(format!("flushing chunked source file {}: {err}", output_path.display())))?;
    set_materialized_file_permissions(output_path, files[0].executable)
}

pub(super) fn materialize_export_records(
    records: &[SourceRecord],
    imported_records: &[SourceRecord],
) -> Result<Vec<SourceRecord>, RunError> {
    let mut materialized = Vec::with_capacity(records.len());
    for record in records {
        let captured = if source_record_is_legacy_provider_fetch(record) {
            materialize_fetcher_record(record, imported_records, false)?
        } else {
            match record.kind {
                SourceRecordKind::FixedUrl => materialize_fetcher_record(record, imported_records, false)?,
                SourceRecordKind::VcsSnapshot => materialize_fetcher_record(record, imported_records, true)?,
                _ => record.clone(),
            }
        };
        materialized.push(captured);
    }
    Ok(materialized)
}

pub(super) fn materialize_export_records_with_connected_fetch(
    records: &[SourceRecord],
    imported_records: &[SourceRecord],
    fetch_calls: &mut u32,
) -> Result<Vec<SourceRecord>, RunError> {
    let mut materialized = Vec::with_capacity(records.len());
    let mut reusable_records = imported_records.to_vec();
    for record in records {
        let captured = if source_record_is_fetcher_input(record) {
            if let Some(stored) = find_matching_materialized_source_record(record, &reusable_records) {
                verify_imported_record_fixed_output(record, stored)?;
                stored.clone()
            } else {
                *fetch_calls = fetch_calls
                    .checked_add(1)
                    .ok_or_else(|| RunError::Internal("connected source fetch count overflow".to_string()))?;
                let fetched = fetch_and_materialize_source_record(record)?;
                reusable_records.push(fetched.clone());
                fetched
            }
        } else {
            record.clone()
        };
        materialized.push(captured);
    }
    Ok(materialized)
}

pub(super) fn verify_imported_record_fixed_output(
    expected: &SourceRecord,
    stored: &SourceRecord,
) -> Result<(), RunError> {
    let expected_hash = expected_source_record_hash(expected)?;
    let kind = source_fetch_override_kind(stored)?;
    let scratch = tempfile::Builder::new()
        .prefix("mantle-source-imported-verify-")
        .tempdir()
        .map_err(|error| RunError::Internal(format!("creating imported source verification scratch: {error}")))?;
    let output = scratch.path().join("output");
    materialize_source_record_for_fetch_override(stored, kind, &output)?;
    verify_captured_source_record(expected, &output, &expected_hash)
}

fn fetch_and_materialize_source_record(record: &SourceRecord) -> Result<SourceRecord, RunError> {
    let expected_hash = expected_source_record_hash(record)?;
    let scratch = tempfile::Builder::new()
        .prefix("mantle-source-connected-fetch-")
        .tempdir()
        .map_err(|error| RunError::Internal(format!("creating connected source fetch scratch: {error}")))?;
    if source_record_uses_tarball_archive_payload(record) {
        return capture_tarball_archive_source_record(record, &expected_hash, scratch.path());
    }
    let fetch = fetch_from_source_record(record, &expected_hash)?;
    let output = scratch.path().join("output");
    let output_text = output
        .to_str()
        .ok_or_else(|| RunError::Internal("connected source fetch path is not UTF-8".to_string()))?;
    crunch_build::fetcher::fetch_to_store(&fetch, output_text)
        .map_err(|error| RunError::Internal(format!("capturing source record {}: {error}", record.identity)))?;
    verify_captured_source_record(record, &output, &expected_hash)?;
    materialize_source_record_from_path(record, &output, record.kind == SourceRecordKind::VcsSnapshot)
}

fn capture_tarball_archive_source_record(
    record: &SourceRecord,
    expected_hash: &NixHash,
    scratch: &Path,
) -> Result<SourceRecord, RunError> {
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing URL", record.identity)))?;
    let archive = scratch.join("archive");
    let output = scratch.join("output");
    let archive_text = archive
        .to_str()
        .ok_or_else(|| RunError::Internal("connected source archive path is not UTF-8".to_string()))?;
    let output_text = output
        .to_str()
        .ok_or_else(|| RunError::Internal("connected source output path is not UTF-8".to_string()))?;
    crunch_build::fetcher::fetch_raw_to_file(url, archive_text)
        .map_err(|error| RunError::Internal(format!("capturing source archive {}: {error}", record.identity)))?;
    crunch_build::fetcher::unpack_archive_file(url, &archive, output_text).map_err(|error| {
        RunError::Internal(format!("unpacking captured source archive {}: {error}", record.identity))
    })?;
    verify_captured_source_record(record, &output, expected_hash)?;
    materialize_source_record_from_path(record, &archive, false)
}

fn expected_source_record_hash(record: &SourceRecord) -> Result<NixHash, RunError> {
    let algo_text = record
        .metadata
        .get(RECORD_METADATA_HASH_ALGO_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing hash algorithm", record.identity)))?;
    let algo = HashAlgo::try_from(algo_text.as_str()).map_err(|error| {
        RunError::Internal(format!("source record {} has invalid hash algorithm: {error}", record.identity))
    })?;
    let hash_text = record
        .metadata
        .get(RECORD_METADATA_HASH_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing expected hash", record.identity)))?;
    if hash_text.contains('-') {
        return NixHash::from_sri(hash_text).map_err(|error| {
            RunError::Internal(format!("source record {} has invalid SRI hash: {error}", record.identity))
        });
    }
    let digest = HEXLOWER.decode(hash_text.as_bytes()).map_err(|error| {
        RunError::Internal(format!("source record {} has invalid hex hash: {error}", record.identity))
    })?;
    NixHash::from_algo_and_digest(algo, &digest).map_err(|error| {
        RunError::Internal(format!("source record {} has invalid hash digest: {error}", record.identity))
    })
}

fn fetch_from_source_record(record: &SourceRecord, expected_hash: &NixHash) -> Result<crunch_build::Fetch, RunError> {
    let url_text = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing URL", record.identity)))?;
    if record.kind == SourceRecordKind::VcsSnapshot {
        let rev = record
            .metadata
            .get(FETCH_ENV_REV_KEY)
            .ok_or_else(|| RunError::Internal(format!("source record {} is missing Git revision", record.identity)))?;
        return Ok(crunch_build::Fetch::Git {
            url: url_text.clone(),
            rev: rev.clone(),
            exp_hash: Some(expected_hash.clone()),
        });
    }
    let url = Url::parse(url_text)
        .map_err(|error| RunError::Internal(format!("source record {} has invalid URL: {error}", record.identity)))?;
    if record.metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) == Some("1") {
        return Ok(crunch_build::Fetch::Tarball {
            url,
            exp_nar_sha256: None,
        });
    }
    if record.metadata.get(FETCH_ENV_EXECUTABLE_KEY).map(String::as_str) == Some("1") {
        return Ok(crunch_build::Fetch::Nar {
            url,
            hash: expected_hash.clone(),
            executable: true,
        });
    }
    Ok(crunch_build::Fetch::Url {
        url,
        exp_hash: Some(expected_hash.clone()),
    })
}

fn verify_captured_source_record(
    record: &SourceRecord,
    output: &Path,
    expected_hash: &NixHash,
) -> Result<(), RunError> {
    let mode = record
        .metadata
        .get(RECORD_METADATA_HASH_MODE_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing hash mode", record.identity)))?;
    let verification = match mode.as_str() {
        "flat" => crunch_build::fetcher::verify_flat_hash(
            output
                .to_str()
                .ok_or_else(|| RunError::Internal("connected source output path is not UTF-8".to_string()))?,
            expected_hash,
            &record.identity,
        ),
        "recursive" => crunch_build::fetcher::verify_recursive_hash(output, expected_hash, &record.identity),
        other => {
            return Err(RunError::Internal(format!(
                "source record {} has unsupported hash mode {other}",
                record.identity
            )));
        }
    };
    verification
        .map_err(|error| RunError::Internal(format!("validating captured source record {}: {error}", record.identity)))
}

fn materialize_fetcher_record(
    record: &SourceRecord,
    available_sources: &[SourceRecord],
    is_skipping_git_dir: bool,
) -> Result<SourceRecord, RunError> {
    if let Some(stored_record) = find_matching_materialized_source_record(record, available_sources) {
        return Ok(stored_record.clone());
    }
    materialize_file_url_record(record, is_skipping_git_dir)
}

fn find_matching_materialized_source_record<'a>(
    expected: &SourceRecord,
    records: &'a [SourceRecord],
) -> Option<&'a SourceRecord> {
    records
        .iter()
        .find(|stored| source_record_metadata_matches_preflight(expected, stored) && !stored.files.is_empty())
}

fn materialize_file_url_record(record: &SourceRecord, is_skipping_git_dir: bool) -> Result<SourceRecord, RunError> {
    let url_text = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("source record {} is missing url metadata", record.identity)))?;
    let payload_path = local_file_url_path(url_text).ok_or_else(|| {
        RunError::Internal(format!(
            "source bundle export cannot materialize non-local source URL for {}: {url_text}",
            record.identity
        ))
    })?;
    if record.kind == SourceRecordKind::VcsSnapshot {
        verify_local_vcs_snapshot_revision(record, &payload_path)?;
    }
    materialize_source_record_from_path(record, &payload_path, is_skipping_git_dir)
}

fn verify_local_vcs_snapshot_revision(record: &SourceRecord, checkout_path: &Path) -> Result<(), RunError> {
    let requested_rev = record.metadata.get(FETCH_ENV_REV_KEY).ok_or_else(|| {
        RunError::Internal(format!("VCS source record {} is missing revision metadata", record.identity))
    })?;
    let git_dir = local_checkout_git_dir(checkout_path)?;
    let head_revision = resolve_git_revision(&git_dir, GIT_HEAD_REF)?;
    let requested_revision = resolve_git_revision(&git_dir, requested_rev)?;
    if head_revision != requested_revision {
        return Err(RunError::Internal(format!(
            "VCS source record {} checkout revision mismatch: {head_revision} != {requested_revision}",
            record.identity
        )));
    }
    Ok(())
}

fn local_checkout_git_dir(checkout_path: &Path) -> Result<PathBuf, RunError> {
    let dot_git = checkout_path.join(DOT_GIT_DIR_NAME);
    assert!(dot_git.starts_with(checkout_path));
    assert!(dot_git.ends_with(DOT_GIT_DIR_NAME));
    let metadata = fs::symlink_metadata(&dot_git)
        .map_err(|err| RunError::Internal(format!("reading local VCS metadata {}: {err}", dot_git.display())))?;
    if metadata.is_dir() {
        return Ok(dot_git);
    }
    if metadata.is_file() {
        let pointer = fs::read_to_string(&dot_git).map_err(|err| {
            RunError::Internal(format!("reading local VCS gitdir pointer {}: {err}", dot_git.display()))
        })?;
        let target = pointer.trim().strip_prefix(GIT_DIR_POINTER_PREFIX).ok_or_else(|| {
            RunError::Internal(format!("local VCS metadata {} is not a gitdir pointer", dot_git.display()))
        })?;
        if target.is_empty() || target.contains('\0') {
            return Err(RunError::Internal(format!("unsafe local VCS gitdir pointer in {}", dot_git.display())));
        }
        let target_path = PathBuf::from(target.trim());
        if target_path.is_absolute() {
            return Ok(target_path);
        }
        return Ok(checkout_path.join(target_path));
    }
    Err(RunError::Internal(format!("local VCS metadata {} is not a file or dir", dot_git.display())))
}

fn resolve_git_revision(git_dir: &Path, revision: &str) -> Result<String, RunError> {
    validate_git_revision_text(revision)?;
    assert!(!revision.is_empty());
    assert!(!revision.contains('\0'));
    let mut current_revision = revision.to_string();
    for _ in 0..MAX_GIT_REF_INDIRECTIONS {
        validate_git_revision_text(&current_revision)?;
        if is_git_object_id(&current_revision) {
            return Ok(current_revision);
        }
        let ref_text = read_git_ref_text(git_dir, &current_revision)?;
        if let Some(target_ref) = ref_text.strip_prefix(GIT_REF_PREFIX) {
            current_revision = target_ref.trim().to_string();
            continue;
        }
        if is_git_object_id(&ref_text) {
            return Ok(ref_text);
        }
        return Err(RunError::Internal(format!("local VCS ref {current_revision} does not resolve to an object id")));
    }
    Err(RunError::Internal(format!(
        "local VCS ref {revision} exceeds {MAX_GIT_REF_INDIRECTIONS} symbolic indirections"
    )))
}

fn read_git_ref_text(git_dir: &Path, rev: &str) -> Result<String, RunError> {
    let ref_path = git_dir.join(rev);
    match fs::read_to_string(&ref_path) {
        Ok(text) => return Ok(text.trim().to_string()),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(RunError::Internal(format!("reading local VCS ref {}: {err}", ref_path.display())));
        }
    }
    read_git_packed_ref(git_dir, rev)
}

fn read_git_packed_ref(git_dir: &Path, rev: &str) -> Result<String, RunError> {
    let packed_refs_path = git_dir.join(GIT_PACKED_REFS_FILE);
    let text = fs::read_to_string(&packed_refs_path).map_err(|err| {
        RunError::Internal(format!("reading local VCS packed refs {} for {rev}: {err}", packed_refs_path.display()))
    })?;
    for line in text.lines() {
        if git_packed_ref_line_matches(GitPackedRefMatch { line, revision: rev }) {
            let object_id = line
                .split_whitespace()
                .next()
                .ok_or_else(|| RunError::Internal(format!("local VCS packed ref {rev} is malformed")))?;
            validate_git_object_id(object_id)?;
            return Ok(object_id.to_string());
        }
    }
    Err(RunError::Internal(format!("local VCS ref {rev} was not found")))
}

fn git_packed_ref_line_matches(request: GitPackedRefMatch<'_>) -> bool {
    if request.line.is_empty() {
        return false;
    }
    if request.line.starts_with(PACKED_REF_COMMENT_PREFIX) {
        return false;
    }
    if request.line.starts_with(PACKED_REF_PEELED_PREFIX) {
        return false;
    }
    request.line.split_whitespace().nth(1) == Some(request.revision)
}

fn validate_git_revision_text(revision: &str) -> Result<(), RunError> {
    if revision.is_empty() {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.contains('\0') {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.contains("..") {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.contains('\\') {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    if revision.starts_with('/') {
        return Err(RunError::Internal(format!("unsafe local VCS revision '{revision}'")));
    }
    assert!(!revision.is_empty());
    assert!(!revision.starts_with('/'));
    if revision == GIT_HEAD_REF || revision.starts_with(GIT_REFS_PREFIX) || is_git_object_id(revision) {
        return Ok(());
    }
    Err(RunError::Internal(format!("local VCS revision '{revision}' must be an object id or refs/* name")))
}

fn is_git_object_id(value: &str) -> bool {
    value.len() == GIT_OBJECT_ID_HEX_BYTES && HEXLOWER.decode(value.as_bytes()).is_ok()
}

fn validate_git_object_id(value: &str) -> Result<(), RunError> {
    if is_git_object_id(value) {
        return Ok(());
    }
    Err(RunError::Internal(format!(
        "local VCS object id must be {GIT_OBJECT_ID_HEX_BYTES} lowercase hex bytes"
    )))
}

pub(crate) fn materialize_source_record_from_path(
    record: &SourceRecord,
    payload_path: &Path,
    is_skipping_git_dir: bool,
) -> Result<SourceRecord, RunError> {
    let (files, payload_bytes) = if source_record_is_fetcher_input(record) {
        canonicalize_fetch_payload_entries(payload_path, is_skipping_git_dir)?
    } else {
        canonicalize_payload_entries_with_policy(payload_path, SourcePayloadCollectionPolicy {
            is_skipping_git_dir,
            is_chunking_large_files: source_record_uses_canonical_chunks(record),
            root_entry_allowlist: None,
            is_skipping_lock_vendor_table: record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)
                && record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).is_some_and(|mode| {
                    BootstrapSourceBundleMode::parse(mode).is_ok_and(BootstrapSourceBundleMode::is_lock_vendor)
                }),
        })?
    };
    let content_blake3 = digest_source_record_content(&record.kind, &record.metadata, &files)?;
    Ok(SourceRecord {
        payload_bytes,
        content_blake3,
        files,
        ..record.clone()
    })
}

pub(crate) fn materialize_imported_source_record_for_store_path(
    state_dir: &Path,
    store_prefix: &str,
    logical_store_path: impl AsRef<str>,
    target: &Path,
) -> Result<bool, RunError> {
    let lookup = StorePathLookup {
        store_prefix,
        logical_store_path: logical_store_path.as_ref(),
    };
    let available_sources = read_imported_source_records(state_dir)?;
    for record in &available_sources {
        if imported_record_matches_store_path(record, &lookup) {
            materialize_source_record_payload(record, target)?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn imported_record_matches_store_path(record: &SourceRecord, lookup: &StorePathLookup<'_>) -> bool {
    if record.files.is_empty() {
        return false;
    }
    if record.store_prefix.as_deref() != Some(lookup.store_prefix) {
        return false;
    }
    record.metadata.get(RECORD_METADATA_STORE_PATH_KEY).map(String::as_str) == Some(lookup.logical_store_path)
}

pub(crate) fn materialize_source_record_exact_payload(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    if record.files.is_empty() {
        return Err(RunError::Internal(format!("source record {} has no materialized payload", record.identity)));
    }
    let is_flat_payload = record.metadata.get(FOREIGN_PAYLOAD_SHAPE_METADATA_KEY).map(String::as_str)
        == Some(FOREIGN_PAYLOAD_SHAPE_FLAT_FILE);
    if !is_flat_payload {
        return materialize_source_record_payload(record, target);
    }
    if record.files.iter().any(|file| file.file_type == SourceFileType::Symlink) {
        return Err(RunError::Internal(format!("source record {} has an unsupported root symlink", record.identity)));
    }
    if source_record_uses_canonical_chunks(record) {
        materialize_chunked_regular_file_entries_at_path(&record.files, target)?;
    } else {
        assert_eq!(record.files.len(), 1);
        materialize_regular_file_entry(&record.files[0], target)?;
    }
    let mut observed = materialize_source_record_from_path(record, target, false)?;
    if observed.files.len() == record.files.len() {
        for (observed_file, expected_file) in observed.files.iter_mut().zip(&record.files) {
            observed_file.path.clone_from(&expected_file.path);
        }
        observed.content_blake3 = digest_source_record_content(&observed.kind, &observed.metadata, &observed.files)?;
    }
    if observed.files != record.files || observed.content_blake3 != record.content_blake3 {
        return Err(RunError::Internal(format!(
            "materialized source record {} does not preserve declared files and identity",
            record.identity
        )));
    }
    assert_eq!(observed.payload_bytes, record.payload_bytes);
    Ok(())
}

pub(crate) fn materialize_source_record_payload(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    materialize_source_record_payload_shared(record, target, None).map(|_| ())
}

pub(crate) fn materialize_source_record_payload_shared(
    record: &SourceRecord,
    target: &Path,
    shared_cache_root: Option<&Path>,
) -> Result<SharedStoreWriteStats, RunError> {
    validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    if record.files.is_empty() {
        return Err(RunError::Internal(format!("source record {} has no materialized payload", record.identity)));
    }
    let stats = match shared_cache_root {
        Some(cache_root) => materialize_from_shared_tree(record, target, cache_root)?,
        None => {
            fs::create_dir_all(target).map_err(|err| {
                RunError::Internal(format!("creating materialized source root {}: {err}", target.display()))
            })?;
            materialize_source_record_files(record, target)?;
            SharedStoreWriteStats {
                bytes_written: record.payload_bytes,
                bytes_shared: 0,
            }
        }
    };
    let observed = materialize_source_record_from_path(record, target, false)?;
    if observed.files != record.files || observed.content_blake3 != record.content_blake3 {
        return Err(RunError::Internal(format!(
            "materialized source record {} does not preserve declared files and identity",
            record.identity
        )));
    }
    assert_eq!(observed.payload_bytes, record.payload_bytes);
    assert_eq!(observed.files.len(), record.files.len());
    Ok(stats)
}

fn materialize_from_shared_tree(
    record: &SourceRecord,
    target: &Path,
    cache_root: &Path,
) -> Result<SharedStoreWriteStats, RunError> {
    let trees_dir = cache_root.join(SHARED_TREES_DIR_NAME);
    fs::create_dir_all(&trees_dir).map_err(|err| {
        RunError::Internal(format!("creating shared source trees dir {}: {err}", trees_dir.display()))
    })?;
    let cached_root = trees_dir.join(&record.content_blake3);
    let mut stats = SharedStoreWriteStats::default();
    if cached_root.exists() {
        verify_materialized_tree_matches_record(record, &cached_root, "cached shared source tree")?;
        stats.bytes_shared = record.payload_bytes;
    } else {
        populate_shared_source_tree(record, &trees_dir, &cached_root)?;
        stats.bytes_written = record.payload_bytes;
    }
    fs::create_dir_all(target)
        .map_err(|err| RunError::Internal(format!("creating materialized source root {}: {err}", target.display())))?;
    link_or_copy_materialized_tree(record, &cached_root, target)?;
    Ok(stats)
}

fn populate_shared_source_tree(record: &SourceRecord, trees_dir: &Path, cached_root: &Path) -> Result<(), RunError> {
    let tmp_root = trees_dir.join(format!(".tmp-{}-{}", record.content_blake3, std::process::id()));
    if tmp_root.exists() {
        fs::remove_dir_all(&tmp_root).map_err(|err| {
            RunError::Internal(format!("cleaning stale shared tree temp {}: {err}", tmp_root.display()))
        })?;
    }
    fs::create_dir_all(&tmp_root)
        .map_err(|err| RunError::Internal(format!("creating shared tree temp {}: {err}", tmp_root.display())))?;
    materialize_source_record_files(record, &tmp_root)?;
    verify_materialized_tree_matches_record(record, &tmp_root, "staged shared source tree")?;
    if let Err(rename_err) = fs::rename(&tmp_root, cached_root) {
        match fs::remove_dir_all(&tmp_root) {
            Ok(()) => {}
            Err(cleanup_err) if cleanup_err.kind() == ErrorKind::NotFound => {}
            Err(cleanup_err) => {
                return Err(RunError::Internal(format!(
                    "publishing shared source tree {}: {rename_err} (cleanup {} also failed: {cleanup_err})",
                    cached_root.display(),
                    tmp_root.display()
                )));
            }
        }
        if cached_root.exists() {
            return verify_materialized_tree_matches_record(record, cached_root, "cached shared source tree");
        }
        return Err(RunError::Internal(format!(
            "publishing shared source tree {}: {rename_err}",
            cached_root.display()
        )));
    }
    Ok(())
}

fn verify_materialized_tree_matches_record(record: &SourceRecord, root: &Path, label: &str) -> Result<(), RunError> {
    let observed = materialize_source_record_from_path(record, root, false)?;
    if observed.files != record.files || observed.content_blake3 != record.content_blake3 {
        return Err(RunError::Internal(format!(
            "{label} {} at {} failed integrity verification",
            record.identity,
            root.display()
        )));
    }
    Ok(())
}

fn next_source_file_group_end(files: &[SourceFileEntry], start: usize) -> usize {
    let path = files[start].path.as_str();
    let mut end = start + 1;
    while end < files.len() && files[end].path == path {
        end += 1;
    }
    end
}

fn link_or_copy_materialized_tree(
    record: &SourceRecord,
    source_root: &Path,
    target_root: &Path,
) -> Result<(), RunError> {
    let mut group_start = 0usize;
    while group_start < record.files.len() {
        let group_end = next_source_file_group_end(&record.files, group_start);
        let entry = &record.files[group_start];
        let src = source_root.join(&entry.path);
        let dst = prepare_source_output_path(entry, target_root)?;
        match entry.file_type {
            SourceFileType::Regular => {
                if dst.exists() {
                    fs::remove_file(&dst).map_err(|err| {
                        RunError::Internal(format!("removing existing source payload {}: {err}", dst.display()))
                    })?;
                }
                if fs::hard_link(&src, &dst).is_err() {
                    fs::copy(&src, &dst).map_err(|err| {
                        RunError::Internal(format!(
                            "copying shared source file {} to {}: {err}",
                            src.display(),
                            dst.display()
                        ))
                    })?;
                    set_materialized_file_permissions(&dst, entry.executable)?;
                }
            }
            SourceFileType::Symlink => materialize_symlink_file_entry(entry, &dst)?,
        }
        group_start = group_end;
    }
    Ok(())
}

pub(super) fn source_record_uses_canonical_chunks(record: &SourceRecord) -> bool {
    record.files.iter().any(|file| file.chunk_index.is_some())
}

fn materialize_source_record_files(record: &SourceRecord, target: &Path) -> Result<(), RunError> {
    let mut group_start = 0usize;
    while group_start < record.files.len() {
        let group_end = next_source_file_group_end(&record.files, group_start);
        let files = &record.files[group_start..group_end];
        if files[0].chunk_index.is_some() {
            materialize_chunked_regular_file_entries(files, target)?;
        } else {
            materialize_source_file_entry(&files[0], target)?;
        }
        group_start = group_end;
    }
    Ok(())
}

fn prepare_source_output_path(file: &SourceFileEntry, target: &Path) -> Result<PathBuf, RunError> {
    let output_path = target.join(&file.path);
    if !output_path.starts_with(target) {
        return Err(RunError::Internal(format!("source file {} escapes materialization root", file.path)));
    }
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating source payload dir {}: {err}", parent.display())))?;
    }
    Ok(output_path)
}

fn materialize_source_file_entry(file: &SourceFileEntry, target: &Path) -> Result<(), RunError> {
    validate_source_file_entry(file, ManifestPayloadValidation::VerifyPayloads)?;
    if file.chunk_index.is_some() {
        return Err(RunError::Internal(format!("source file chunk {} requires grouped materialization", file.path)));
    }
    let output_path = prepare_source_output_path(file, target)?;
    match file.file_type {
        SourceFileType::Regular => materialize_regular_file_entry(file, &output_path),
        SourceFileType::Symlink => materialize_symlink_file_entry(file, &output_path),
    }
}

fn materialize_chunked_regular_file_entries(files: &[SourceFileEntry], target: &Path) -> Result<(), RunError> {
    let min_chunks = usize::try_from(MIN_SOURCE_FILE_CHUNK_COUNT)
        .map_err(|_| RunError::Internal("minimum source file chunk count exceeds usize".to_string()))?;
    assert!(files.len() >= min_chunks);
    assert!(files.iter().all(|file| file.path == files[0].path));
    let output_path = prepare_source_output_path(&files[0], target)?;
    materialize_chunked_regular_file_entries_at_path(files, &output_path)
}

fn materialize_regular_file_entry(file: &SourceFileEntry, output_path: &Path) -> Result<(), RunError> {
    let content = decode_regular_file_content(file)?;
    fs::write(output_path, content)
        .map_err(|err| RunError::Internal(format!("writing source payload file {}: {err}", output_path.display())))?;
    set_materialized_file_permissions(output_path, file.executable)
}

#[cfg(unix)]
fn set_materialized_file_permissions(output_path: &Path, executable: bool) -> Result<(), RunError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable {
        UNIX_EXECUTABLE_FILE_MODE
    } else {
        UNIX_REGULAR_FILE_MODE
    };
    let permissions = fs::Permissions::from_mode(mode);
    fs::set_permissions(output_path, permissions)
        .map_err(|err| RunError::Internal(format!("setting source payload file mode {}: {err}", output_path.display())))
}

#[cfg(not(unix))]
fn set_materialized_file_permissions(_output_path: &Path, _executable: bool) -> Result<(), RunError> {
    Ok(())
}

#[cfg(unix)]
fn materialize_symlink_file_entry(file: &SourceFileEntry, output_path: &Path) -> Result<(), RunError> {
    use std::os::unix::fs::symlink;
    let target = file
        .symlink_target
        .as_ref()
        .ok_or_else(|| RunError::Internal(format!("symlink source file {} is missing target", file.path)))?;
    symlink(target, output_path)
        .map_err(|err| RunError::Internal(format!("creating source payload symlink {}: {err}", output_path.display())))
}

#[cfg(not(unix))]
fn materialize_symlink_file_entry(file: &SourceFileEntry, _output_path: &Path) -> Result<(), RunError> {
    Err(RunError::Internal(format!(
        "symlink source file {} cannot be materialized on this platform",
        file.path
    )))
}

pub(super) fn local_file_url_path(raw_url: &str) -> Option<PathBuf> {
    let parsed = Url::parse(raw_url).ok()?;
    if parsed.scheme() != FILE_URL_SCHEME {
        return None;
    }
    parsed.to_file_path().ok()
}

#[cfg(test)]
pub(super) fn walk_derivation_source_records(
    pending: &mut Vec<DerivationSourceWalkItem<'_>>,
    store_prefix: &str,
    records: &mut Vec<SourceRecord>,
) -> Result<(), RunError> {
    assert!(pending.len() <= MAX_DERIVED_SOURCE_WALK_ITEMS);
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    let mut visited_nodes_len = 0usize;
    for _ in 0..MAX_DERIVED_SOURCE_WALK_ITEMS {
        let Some(item) = pending.pop() else { return Ok(()) };
        match item {
            DerivationSourceWalkItem::Derivation(derivation) => {
                visited_nodes_len = visited_nodes_len
                    .checked_add(1)
                    .ok_or_else(|| RunError::Internal("derived source walk count overflow".to_string()))?;
                if visited_nodes_len > MAX_DERIVED_SOURCE_WALK_NODES {
                    return Err(RunError::Internal(format!(
                        "derived source walk exceeds {MAX_DERIVED_SOURCE_WALK_NODES} derivation nodes"
                    )));
                }
                if let Some(record) = fixed_fetcher_source_record(derivation)? {
                    push_bounded_source_record(records, record)?;
                }
                queue_derivation_inputs(derivation, pending)?;
            }
            DerivationSourceWalkItem::StorePath(source_path) => {
                let record = store_path_source_record(StorePathSourceRequest {
                    source_path,
                    store_prefix,
                })?;
                push_bounded_source_record(records, record)?;
            }
        }
    }
    Err(RunError::Internal(format!(
        "derived source walk exceeds {MAX_DERIVED_SOURCE_WALK_ITEMS} total items"
    )))
}

#[cfg(test)]
fn queue_derivation_inputs<'a>(
    derivation: &'a crunch_glue::CrunchDerivation,
    pending: &mut Vec<DerivationSourceWalkItem<'a>>,
) -> Result<(), RunError> {
    let next_len = pending
        .len()
        .checked_add(derivation.inputs.len())
        .ok_or_else(|| RunError::Internal("derived source walk queue overflow".to_string()))?;
    if next_len > MAX_DERIVED_SOURCE_WALK_ITEMS {
        return Err(RunError::Internal(format!(
            "derived source walk queue exceeds {MAX_DERIVED_SOURCE_WALK_ITEMS} items"
        )));
    }
    pending
        .try_reserve(derivation.inputs.len())
        .map_err(|err| RunError::Internal(format!("reserving derived source walk queue: {err}")))?;
    for input in derivation.inputs.iter().rev() {
        let item = match input {
            crunch_glue::Input::Source(source_path) => DerivationSourceWalkItem::StorePath(source_path),
            crunch_glue::Input::DerivationFile(reference) => {
                return Err(RunError::Internal(format!(
                    "derived source walk requires pipeline resolution for derivation-file input {}",
                    reference.path
                )));
            }
            crunch_glue::Input::ResolvedDerivation(reference) => {
                return Err(RunError::Internal(format!(
                    "derived source walk cannot recover source records from preconverted derivation {}",
                    reference.drv_path
                )));
            }
            crunch_glue::Input::OutputSelection(output) => DerivationSourceWalkItem::Derivation(&output.drv),
            crunch_glue::Input::PlanOutput(reference) => DerivationSourceWalkItem::Derivation(&reference.producer),
            crunch_glue::Input::Derivation(input_derivation) => DerivationSourceWalkItem::Derivation(input_derivation),
        };
        pending.push(item);
    }
    assert_eq!(pending.len(), next_len);
    assert!(pending.len() <= MAX_DERIVED_SOURCE_WALK_ITEMS);
    Ok(())
}

pub(super) fn push_bounded_source_record(
    records: &mut Vec<SourceRecord>,
    record: SourceRecord,
) -> Result<(), RunError> {
    if records.len() >= MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("source record count exceeds {MAX_SOURCE_RECORDS}")));
    }
    records
        .try_reserve(1)
        .map_err(|err| RunError::Internal(format!("reserving derived source record: {err}")))?;
    records.push(record);
    Ok(())
}

pub(super) fn fixed_fetcher_source_record(
    derivation: &crunch_glue::CrunchDerivation,
) -> Result<Option<SourceRecord>, RunError> {
    if derivation.builder != BUILTIN_FETCHURL_BUILDER {
        return Ok(None);
    }
    assert_eq!(derivation.builder, BUILTIN_FETCHURL_BUILDER);
    let fixed_output = derivation.fixed_output.as_ref().ok_or_else(|| {
        RunError::Internal(format!("builtin fetcher {} cannot be source-bundled without fixed_output", derivation.name))
    })?;
    let url = derivation
        .env
        .get(FETCH_ENV_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("builtin fetcher {} is missing env.url", derivation.name)))?;
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_BUILDER_KEY.to_string(), derivation.builder.clone());
    metadata.insert(RECORD_METADATA_HASH_ALGO_KEY.to_string(), fixed_output.algo.clone());
    metadata.insert(RECORD_METADATA_HASH_KEY.to_string(), fixed_output.hash.clone());
    metadata.insert(RECORD_METADATA_HASH_MODE_KEY.to_string(), fixed_output.mode.clone());
    metadata.insert(RECORD_METADATA_NAME_KEY.to_string(), derivation.name.clone());
    metadata.insert(RECORD_METADATA_URL_KEY.to_string(), url.clone());
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_EXECUTABLE_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_FETCH_POLICY_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_REV_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_TYPE_KEY);
    copy_optional_env_metadata(&derivation.env, &mut metadata, FETCH_ENV_UNPACK_KEY);
    if metadata.get(FETCH_ENV_UNPACK_KEY).map(String::as_str) == Some("1") {
        metadata.insert(RECORD_METADATA_PAYLOAD_ENCODING_KEY.to_string(), TARBALL_ARCHIVE_PAYLOAD_ENCODING.to_string());
    }
    assert_eq!(metadata.get(RECORD_METADATA_URL_KEY), Some(url));
    let kind = if derivation.env.get(FETCH_ENV_TYPE_KEY).map(String::as_str) == Some(FETCH_ENV_TYPE_GIT) {
        SourceRecordKind::VcsSnapshot
    } else if metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str)
        == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_URL)
        && metadata.get(RECORD_METADATA_HASH_KEY).map(String::as_str)
            == Some(crate::bootstrap_source_root::LEGACY_MUSL_CC_HASH)
    {
        SourceRecordKind::BootstrapArchive
    } else {
        SourceRecordKind::FixedUrl
    };
    if kind == SourceRecordKind::VcsSnapshot && !metadata.contains_key(FETCH_ENV_REV_KEY) {
        return Err(RunError::Internal(format!("git fetcher {} is missing env.rev", derivation.name)));
    }
    let id_prefix = if kind == SourceRecordKind::VcsSnapshot {
        DERIVED_VCS_ID_PREFIX
    } else {
        DERIVED_FIXED_URL_ID_PREFIX
    };
    Ok(Some(virtual_source_record(kind, id_prefix, None, metadata)?))
}

pub(crate) fn import_constructed_store_path_source(
    logical_store_path: &str,
    physical_path: &Path,
    state_dir: &Path,
    store_prefix: &str,
) -> Result<SourceBundleImportReport, RunError> {
    let planned = store_path_source_record(StorePathSourceRequest {
        source_path: logical_store_path,
        store_prefix,
    })?;
    let materialized = materialize_source_record_from_path(&planned, physical_path, false)?;
    let manifest = assemble_source_bundle(vec![materialized], store_prefix)?;
    let report = import_source_bundle(&manifest, state_dir, true)?;
    let accepted_count = report
        .imported_count
        .checked_add(report.skipped_present_count)
        .ok_or_else(|| RunError::Internal("constructed source import count overflow".to_string()))?;
    if accepted_count != 1 || report.records.len() != 1 || !report.pinned {
        return Err(RunError::Internal(format!(
            "constructed source import expected one pinned record, got imported={} skipped={} records={} pinned={}",
            report.imported_count,
            report.skipped_present_count,
            report.records.len(),
            report.pinned
        )));
    }
    assert_eq!(accepted_count, 1);
    assert!(report.pinned);
    Ok(report)
}

pub(super) fn store_path_source_record(request: StorePathSourceRequest<'_>) -> Result<SourceRecord, RunError> {
    if !request.source_path.starts_with('/') {
        return Err(RunError::Internal(format!(
            "source input path must be absolute for source bundle planning: {}",
            request.source_path
        )));
    }
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_SOURCE_KIND_KEY.to_string(), "pre-existing-store-path".to_string());
    metadata.insert(RECORD_METADATA_STORE_PATH_KEY.to_string(), request.source_path.to_string());
    virtual_source_record(
        SourceRecordKind::ToolchainSourceRoot,
        DERIVED_STORE_PATH_ID_PREFIX,
        Some(request.store_prefix.to_string()),
        metadata,
    )
}

fn copy_optional_env_metadata(
    env: &std::collections::HashMap<String, String>,
    metadata: &mut BTreeMap<String, String>,
    key: &str,
) {
    if let Some(value) = env.get(key) {
        metadata.insert(key.to_string(), value.clone());
    }
}

fn virtual_source_record(
    kind: SourceRecordKind,
    id_prefix: &str,
    store_prefix: Option<String>,
    metadata: BTreeMap<String, String>,
) -> Result<SourceRecord, RunError> {
    let digest = digest_virtual_source_record(&kind, &metadata)?;
    let identity = format!("{id_prefix}-{digest}");
    validate_identity(&identity)?;
    Ok(SourceRecord {
        kind,
        identity,
        store_prefix,
        adapter: None,
        metadata,
        payload_bytes: 0,
        content_blake3: digest,
        files: Vec::new(),
        store_path_attestation: None,
    })
}

pub(super) fn checked_u32(count: usize, label: &str) -> Result<u32, RunError> {
    u32::try_from(count).map_err(|_| RunError::Internal(format!("{label} does not fit in u32: {count}")))
}
