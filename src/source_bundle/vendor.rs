#![forbid(unsafe_code)]

use super::*;

#[derive(Debug, Clone, Copy)]
pub struct LockVendorHydrationRequest<'a> {
    pub manifest: &'a SourceBundleManifest,
    pub expected_manifest_blake3: &'a str,
    pub checkout: &'a Path,
    pub state_dir: &'a Path,
    pub producer_output: &'a Path,
    pub parent_drv_path: &'a str,
    pub canonical_plan_digest: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LockVendorTreeReceipt {
    pub(super) content_blake3: String,
    pub(super) payload_bytes: u64,
}

struct LockVendorHydrationValidated<'a> {
    receipt: &'a SourceRecord,
    archive_index: usize,
}

/// Hydrate an excluded vendor tree from the separately realized producer
/// output. The source manifest carries only its bounded content receipt, so
/// no vendored package bytes are copied into a first-class source archive.
pub fn hydrate_lock_vendor_source_bundle(
    request: LockVendorHydrationRequest<'_>,
) -> Result<SelfBuildHydrationReport, RunError> {
    let validated = validate_lock_vendor_hydration_manifest(&request)?;
    let (checkout, destination, measured) = verify_lock_vendor_hydration_inputs(&request, validated.receipt)?;
    validate_existing_source_state_for_hydration(request.manifest, request.state_dir)?;
    stage_and_publish_lock_vendor_tree(&checkout, &destination, request.producer_output, &measured)?;
    let import = match import_source_bundle(request.manifest, request.state_dir, true) {
        Ok(report) => report,
        Err(error) => return rollback_hydrated_vendor(&destination, error),
    };
    if lock_vendor_tree_receipt(&destination)? != measured {
        return rollback_hydrated_vendor(
            &destination,
            RunError::Internal("lock-vendor published vendor tree failed readback verification".to_string()),
        );
    }
    Ok(SelfBuildHydrationReport {
        format: SELF_BUILD_HYDRATION_REPORT_FORMAT,
        manifest_blake3: request.manifest.manifest_blake3.clone(),
        vendor_content_blake3: measured.content_blake3,
        provider_archive_content_blake3: request.manifest.records[validated.archive_index].content_blake3.clone(),
        imported_record_count: import.imported_count,
        existing_record_count: import.skipped_present_count,
        pinned: import.pinned,
        non_claim: SOURCE_BUNDLE_NON_CLAIM,
    })
}

fn validate_lock_vendor_hydration_manifest<'a>(
    request: &LockVendorHydrationRequest<'a>,
) -> Result<LockVendorHydrationValidated<'a>, RunError> {
    validate_manifest(request.manifest)?;
    validate_blake3_hex(Blake3HexValidation {
        value: request.expected_manifest_blake3,
        label: "expected source bundle manifest BLAKE3",
    })?;
    if request.manifest.manifest_blake3 != request.expected_manifest_blake3 {
        return Err(RunError::Internal("lock-vendor hydration source manifest identity mismatch".to_string()));
    }
    let receipt = lock_vendor_acquisition_record(request.manifest)?;
    validate_lock_vendor_parent_identity(
        request.parent_drv_path,
        request.canonical_plan_digest,
        &request.manifest.store_prefix,
    )?;
    if receipt.metadata[LOCK_VENDOR_PARENT_DRV_PATH_KEY] != request.parent_drv_path
        || receipt.metadata[LOCK_VENDOR_PLAN_DIGEST_KEY] != request.canonical_plan_digest
    {
        return Err(RunError::Internal(
            "lock-vendor hydration parent derivation or accepted plan digest differs from acquisition receipt"
                .to_string(),
        ));
    }
    if request.manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
    }) {
        return Err(RunError::Internal("lock-vendor hydration cannot also embed a vendor tree record".to_string()));
    }
    let mode = BootstrapSourceBundleMode::parse(&receipt.metadata[RECORD_METADATA_PROFILE_MODE_KEY])?;
    let (archive_class, manifest_class) = mode.hydration_authority_classes();
    let archive_index =
        unique_hydration_record_index(request.manifest, archive_class, SourceRecordKind::BootstrapArchive)?;
    let manifest_index =
        unique_hydration_record_index(request.manifest, manifest_class, SourceRecordKind::ProviderManifest)?;
    for index in [archive_index, manifest_index] {
        if request.manifest.records[index].metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str)
            != Some(mode.as_str())
        {
            return Err(RunError::Internal(
                "lock-vendor hydration provider mode differs from producer receipt".to_string(),
            ));
        }
    }
    let provider_kind = request.manifest.records[manifest_index]
        .metadata
        .get(RECORD_METADATA_PROVIDER_KIND_KEY)
        .ok_or_else(|| {
            RunError::Internal("lock-vendor hydration provider manifest is missing provider kind".to_string())
        })?;
    validate_bootstrap_provider_kind(mode, provider_kind)?;
    if request.manifest.records[archive_index].files.is_empty()
        || request.manifest.records[manifest_index].files.is_empty()
    {
        return Err(RunError::Internal(
            "lock-vendor hydration requires materialized provider authority inputs".to_string(),
        ));
    }
    Ok(LockVendorHydrationValidated { receipt, archive_index })
}

fn verify_lock_vendor_hydration_inputs(
    request: &LockVendorHydrationRequest<'_>,
    receipt: &SourceRecord,
) -> Result<(PathBuf, PathBuf, LockVendorTreeReceipt), RunError> {
    let checkout = fs::canonicalize(request.checkout).map_err(|error| {
        RunError::Internal(format!("canonicalizing lock-vendor checkout {}: {error}", request.checkout.display()))
    })?;
    if !checkout.is_dir() {
        return Err(RunError::Internal("lock-vendor hydration checkout is not a directory".to_string()));
    }
    let destination = checkout.join(VENDOR_DEPS_DIR_NAME);
    if destination.exists() {
        return Err(RunError::Internal(format!("lock-vendor hydration refuses existing {}", destination.display())));
    }
    let expected_output = &receipt.metadata[LOCK_VENDOR_OUTPUT_STORE_PATH_KEY];
    let actual_name = request.producer_output.file_name().and_then(|name| name.to_str());
    if actual_name != expected_output.rsplit('/').next() {
        return Err(RunError::Internal(format!(
            "missing lock-vendor materialization step: producer output path differs from {expected_output}"
        )));
    }
    let max_lock_bytes = usize::try_from(mantle_lock_vendor_core::MAX_LOCK_BYTES)
        .map_err(|_| RunError::Internal("lock-vendor max lock bytes exceeds usize".to_string()))?;
    let lock = read_lock_vendor_bounded(&checkout.join("Cargo.lock"), max_lock_bytes)?;
    if blake3::hash(&lock).to_hex().as_str() != receipt.metadata[LOCK_VENDOR_LOCK_CONTENT_KEY] {
        return Err(RunError::Internal(
            "lock-vendor hydration checkout Cargo.lock differs from selected producer input".to_string(),
        ));
    }
    let expected = &receipt.metadata[LOCK_VENDOR_OUTPUT_CONTENT_KEY];
    let measured = lock_vendor_tree_receipt(request.producer_output)?;
    let expected_payload_bytes = receipt.metadata[LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY]
        .parse::<u64>()
        .map_err(|error| RunError::Internal(format!("invalid excluded payload size: {error}")))?;
    if &measured.content_blake3 != expected || measured.payload_bytes != expected_payload_bytes {
        return Err(RunError::Internal(format!(
            "lock-vendor producer output content or excluded payload size mismatch: {expected_output}"
        )));
    }
    Ok((checkout, destination, measured))
}

fn stage_and_publish_lock_vendor_tree(
    checkout: &Path,
    destination: &Path,
    producer_output: &Path,
    measured: &LockVendorTreeReceipt,
) -> Result<(), RunError> {
    let staging = tempfile::Builder::new()
        .prefix(HYDRATION_STAGING_PREFIX)
        .tempdir_in(checkout)
        .map_err(|error| RunError::Internal(format!("creating lock-vendor hydration staging: {error}")))?;
    let cargo_dir = staging.path().join(".cargo");
    fs::create_dir(&cargo_dir)
        .map_err(|error| RunError::Internal(format!("creating lock-vendor staged Cargo config: {error}")))?;
    copy_hydration_input(&checkout.join("Cargo.lock"), &staging.path().join("Cargo.lock"))?;
    copy_hydration_input(&checkout.join(".cargo/vendor-config.toml"), &cargo_dir.join("vendor-config.toml"))?;
    let staged_vendor = staging.path().join(VENDOR_DEPS_DIR_NAME);
    copy_lock_vendor_tree(producer_output, &staged_vendor)?;
    crate::self_build::require_checked_vendor_inputs(staging.path())?;
    if lock_vendor_tree_receipt(&staged_vendor)? != *measured {
        return Err(RunError::Internal(
            "lock-vendor hydrated output changed during per-artifact verification".to_string(),
        ));
    }
    publish_hydrated_vendor(staging.path(), destination)
}

struct OfflineVendorVerificationContext<'a> {
    output_lookup: &'a crunch_store::OutputLookup,
    output_dir: &'a Path,
    store_prefix: &'a str,
    trusted_keys: &'a [nix_compat::narinfo::VerifyingKey],
    expected_blake3: &'a str,
}

/// Admit only a complete catalog whose bytes and every referenced artifact
/// have locally trusted PathInfo and independently match the producer's lock
/// decisions. The signing key attests local observation, not upstream origin.
pub fn offline_vendor_cache_overrides(
    catalog_path: &Path,
    expected_blake3: &str,
    state_dir: &Path,
    store_prefix: &str,
    trust: SourceStoreTrust<'_>,
) -> Result<Vec<crunch_build::FetchSourceOverride>, RunError> {
    validate_blake3_hex(Blake3HexValidation {
        value: expected_blake3,
        label: "offline vendor catalog BLAKE3",
    })?;
    if trust.trusted_keys.is_empty() {
        return Err(RunError::Internal("offline vendor cache requires explicit trusted public keys".to_string()));
    }
    let catalog_name = offline_cache_store_name(catalog_path, trust.output_dir, store_prefix)?;
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("offline cache verification runtime: {error}")))?;
    runtime.block_on(async {
        let store = open_offline_cache_store(state_dir, store_prefix, &trust).await?;
        let parts = store.into_pipeline_store_parts();
        let verification = OfflineVendorVerificationContext {
            output_lookup: &parts.output_lookup,
            output_dir: trust.output_dir,
            store_prefix,
            trusted_keys: trust.trusted_keys,
            expected_blake3,
        };
        let catalog = load_verified_offline_vendor_catalog(&verification, catalog_path, catalog_name).await?;
        let planned = plan_verified_offline_vendor_artifacts(&verification, &catalog).await?;
        verify_offline_catalog_cardinality(&planned, &catalog)?;
        collect_offline_vendor_overrides(&verification, &planned, &catalog).await
    })
}

async fn open_offline_cache_store(
    state_dir: &Path,
    store_prefix: &str,
    trust: &SourceStoreTrust<'_>,
) -> Result<crunch_store::StoreHandle, RunError> {
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: trust.backend,
        state_dir: state_dir.to_path_buf(),
        output_dir: trust.output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: store_prefix.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: None,
    })
    .await
    .map_err(|error| RunError::Internal(format!("opening offline cache store: {error}")))
}

async fn load_verified_offline_vendor_catalog(
    verification: &OfflineVendorVerificationContext<'_>,
    catalog_path: &Path,
    catalog_name: &str,
) -> Result<OfflineVendorCache, RunError> {
    verified_offline_cache_path(
        verification.output_lookup,
        catalog_path,
        catalog_name,
        verification.store_prefix,
        verification.trusted_keys,
    )
    .await?;
    let metadata =
        fs::metadata(catalog_path).map_err(|error| RunError::Internal(format!("reading offline catalog: {error}")))?;
    if metadata.len() > MAX_OFFLINE_VENDOR_CACHE_BYTES {
        return Err(RunError::Internal("offline vendor catalog exceeds bounded read size".to_string()));
    }
    let bytes =
        fs::read(catalog_path).map_err(|error| RunError::Internal(format!("reading offline catalog: {error}")))?;
    if blake3::hash(&bytes).to_hex().as_str() != verification.expected_blake3 {
        return Err(RunError::Internal("offline vendor catalog digest differs from declared BLAKE3".to_string()));
    }
    let catalog: OfflineVendorCache = serde_json::from_slice(&bytes)
        .map_err(|error| RunError::Internal(format!("parsing offline vendor catalog: {error}")))?;
    if catalog.format != OFFLINE_VENDOR_CACHE_FORMAT
        || catalog.store_prefix != verification.store_prefix
        || catalog.provenance != OFFLINE_VENDOR_LOCAL_PROVENANCE
    {
        return Err(RunError::Internal(
            "offline vendor catalog format, local-integrity provenance or logical store prefix differs".to_string(),
        ));
    }
    Ok(catalog)
}

async fn plan_verified_offline_vendor_artifacts(
    verification: &OfflineVendorVerificationContext<'_>,
    catalog: &OfflineVendorCache,
) -> Result<mantle_lock_vendor_core::VendorPlan, RunError> {
    let source = offline_cache_physical_path(
        &catalog.source_bundle_store_path,
        verification.output_dir,
        verification.store_prefix,
    )?;
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RunError::Internal("invalid offline source-bundle store path".to_string()))?;
    verified_offline_cache_path(
        verification.output_lookup,
        &source,
        source_name,
        verification.store_prefix,
        verification.trusted_keys,
    )
    .await?;
    let lock_path = source.join("workspace/Cargo.lock");
    if lock_path.is_symlink() || !lock_path.is_file() {
        return Err(RunError::Internal(
            "signed offline source bundle lacks a regular workspace/Cargo.lock".to_string(),
        ));
    }
    let lock = fs::read(&lock_path)
        .map_err(|error| RunError::Internal(format!("reading signed offline Cargo.lock: {error}")))?;
    let max_lock_bytes = usize::try_from(mantle_lock_vendor_core::MAX_LOCK_BYTES)
        .map_err(|_| RunError::Internal("offline Cargo.lock bound exceeds usize".to_string()))?;
    if lock.len() > max_lock_bytes {
        return Err(RunError::Internal("signed offline Cargo.lock exceeds producer bound".to_string()));
    }
    let table = mantle_lock_vendor_core::shared_table::SharedHashTable::parse(catalog.reviewed_table.as_bytes())
        .map_err(|error| RunError::Internal(format!("offline reviewed table: {error:?}")))?;
    let limits = mantle_lock_vendor_core::Limits {
        lock_bytes: mantle_lock_vendor_core::MAX_LOCK_BYTES,
        artifacts: mantle_lock_vendor_core::MAX_ARTIFACTS,
        plan_bytes: mantle_lock_vendor_core::MAX_PLAN_BYTES,
    };
    let planned = mantle_lock_vendor_core::plan_cargo_vendor_with_table(&lock, limits, Some(&table))
        .map_err(|error| RunError::Internal(format!("offline locked artifact plan: {error:?}")))?;
    if planned.artifacts.is_empty() {
        return Err(RunError::Internal(
            "offline vendor catalog requires at least one locked external artifact".to_string(),
        ));
    }
    Ok(planned)
}

fn verify_offline_catalog_cardinality(
    planned: &mantle_lock_vendor_core::VendorPlan,
    catalog: &OfflineVendorCache,
) -> Result<(), RunError> {
    let max_artifacts = usize::try_from(mantle_lock_vendor_core::MAX_ARTIFACTS)
        .map_err(|_| RunError::Internal("offline vendor artifact bound exceeds usize".to_string()))?;
    let mut seen_artifacts = BTreeSet::new();
    for artifact in &catalog.artifacts {
        if seen_artifacts.len() >= max_artifacts {
            return Err(RunError::Internal("offline vendor catalog exceeds producer artifact bound".to_string()));
        }
        if !seen_artifacts.insert((artifact.name.as_str(), artifact.version.as_str())) {
            return Err(RunError::Internal(format!(
                "duplicate offline vendor catalog artifact: {}@{}",
                artifact.name, artifact.version,
            )));
        }
    }
    if planned.artifacts.len() == catalog.artifacts.len() {
        return Ok(());
    }
    let offending = planned
        .artifacts
        .iter()
        .find(|artifact| !seen_artifacts.contains(&(artifact.name.as_str(), artifact.version.as_str())))
        .map(|artifact| format!("missing {}@{}", artifact.name, artifact.version))
        .or_else(|| {
            catalog
                .artifacts
                .iter()
                .find(|declared| {
                    !planned
                        .artifacts
                        .iter()
                        .any(|expected| declared.name == expected.name && declared.version == expected.version)
                })
                .map(|artifact| format!("unexpected {}@{}", artifact.name, artifact.version))
        })
        .ok_or_else(|| RunError::Internal("offline vendor catalog artifact cardinality is inconsistent".to_string()))?;
    Err(RunError::Internal(format!(
        "offline vendor catalog {offending}; has {} artifacts but signed Cargo.lock requires {}",
        catalog.artifacts.len(),
        planned.artifacts.len(),
    )))
}

async fn collect_offline_vendor_overrides(
    verification: &OfflineVendorVerificationContext<'_>,
    planned: &mantle_lock_vendor_core::VendorPlan,
    catalog: &OfflineVendorCache,
) -> Result<Vec<crunch_build::FetchSourceOverride>, RunError> {
    let artifact_cap = planned.artifacts.len();
    let mut cache_paths = BTreeMap::<String, [u8; 32]>::new();
    let mut override_paths = BTreeMap::<(&str, &str, Option<&str>), &str>::new();
    let mut overrides = Vec::with_capacity(artifact_cap);
    for (expected, declared) in planned.artifacts.iter().zip(&catalog.artifacts) {
        let (mode, identity) = verify_offline_artifact_declaration(expected, declared)?;
        let source_path =
            offline_cache_physical_path(&declared.store_path, verification.output_dir, verification.store_prefix)?;
        let stored_nar =
            cached_verified_offline_nar(verification, &mut cache_paths, artifact_cap, &source_path, &identity).await?;
        let kind = verify_offline_artifact_payload(mode, &source_path, &stored_nar, &expected.sha256, &identity)?;
        let key = (mode, declared.fetch_url.as_str(), declared.git_rev.as_deref());
        if override_paths.len() >= artifact_cap && !override_paths.contains_key(&key) {
            return Err(RunError::Internal("offline vendor override map exceeded planned artifact bound".to_string()));
        }
        if let Some(prior) = override_paths.insert(key, declared.store_path.as_str()) {
            if prior != declared.store_path {
                return Err(RunError::Internal(format!("contradictory offline Git source paths for {identity}")));
            }
            continue;
        }
        overrides.push(crunch_build::FetchSourceOverride {
            url: declared.fetch_url.clone(),
            kind,
            rev: declared.git_rev.clone(),
            payload_path: source_path,
            source_state_blake3: verification.expected_blake3.to_string(),
        });
    }
    Ok(overrides)
}

fn verify_offline_artifact_declaration(
    expected: &mantle_lock_vendor_core::Artifact,
    declared: &OfflineVendorArtifact,
) -> Result<(&'static str, String), RunError> {
    let identity = format!("{}@{}", expected.name, expected.version);
    let mode = match expected.hash_mode {
        mantle_lock_vendor_core::shared_table::HashMode::FlatSha256 => "flat",
        mantle_lock_vendor_core::shared_table::HashMode::RecursiveSha256 => "recursive",
    };
    if declared.name != expected.name
        || declared.version != expected.version
        || declared.sha256 != expected.sha256
        || declared.hash_mode != mode
        || declared.fetch_url != expected.fetch_url
        || declared.git_rev.as_deref() != expected.git_rev.as_deref()
    {
        return Err(RunError::Internal(format!(
            "offline vendor catalog identity, hash, mode or transport differs for {identity}"
        )));
    }
    Ok((mode, identity))
}

async fn cached_verified_offline_nar(
    verification: &OfflineVendorVerificationContext<'_>,
    cache_paths: &mut BTreeMap<String, [u8; 32]>,
    artifact_cap: usize,
    source_path: &Path,
    identity: &str,
) -> Result<[u8; 32], RunError> {
    let stored_name = source_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RunError::Internal(format!("invalid cache store path for {identity}")))?;
    if let Some(nar) = cache_paths.get(stored_name) {
        return Ok(*nar);
    }
    if cache_paths.len() >= artifact_cap {
        return Err(RunError::Internal("offline vendor cache map exceeded planned artifact bound".to_string()));
    }
    let (nar, _, _) = verified_offline_cache_path(
        verification.output_lookup,
        source_path,
        stored_name,
        verification.store_prefix,
        verification.trusted_keys,
    )
    .await?;
    cache_paths.insert(stored_name.to_string(), nar);
    Ok(nar)
}

fn verify_offline_artifact_payload(
    mode: &str,
    source_path: &Path,
    stored_nar: &[u8; 32],
    expected_sha256: &str,
    identity: &str,
) -> Result<crunch_build::FetchSourceOverrideKind, RunError> {
    if mode == "flat" {
        if !source_path.is_file() || source_path.is_symlink() {
            return Err(RunError::Internal(format!("offline crate cache is not a regular file: {identity}")));
        }
        verify_flat_offline_crate_sha256(source_path, expected_sha256, identity)?;
        return Ok(crunch_build::FetchSourceOverrideKind::File);
    }
    if !source_path.is_dir() || source_path.is_symlink() || HEXLOWER.encode(stored_nar) != expected_sha256 {
        return Err(RunError::Internal(format!("offline reviewed Git NAR SHA-256 differs for {identity}")));
    }
    Ok(crunch_build::FetchSourceOverrideKind::Git)
}

fn verify_flat_offline_crate_sha256(source_path: &Path, expected_sha256: &str, identity: &str) -> Result<(), RunError> {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    let mut input = fs::File::open(source_path)
        .map_err(|error| RunError::Internal(format!("opening offline crate {identity}: {error}")))?;
    let mut buffer = [0_u8; 65_536];
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|error| RunError::Internal(format!("reading offline crate {identity}: {error}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    if HEXLOWER.encode(&hasher.finalize()) != expected_sha256 {
        return Err(RunError::Internal(format!("offline crate archive SHA-256 differs for {identity}")));
    }
    Ok(())
}

fn offline_cache_store_name<'a>(path: &'a Path, output_dir: &Path, store_prefix: &str) -> Result<&'a str, RunError> {
    if path.is_symlink() || !path.exists() || path.parent() != Some(output_dir) {
        return Err(RunError::Internal(format!(
            "offline artifact must be directly exported from the declared store: {}",
            path.display()
        )));
    }
    let name = path
        .file_name()
        .and_then(|entry| entry.to_str())
        .ok_or_else(|| RunError::Internal("offline store artifact name is not UTF-8".to_string()))?;
    let logical = format!("{store_prefix}/{name}");
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical.as_bytes(), store_prefix)
        .map_err(|error| RunError::Internal(format!("invalid offline store identity {name}: {error}")))?;
    Ok(name)
}

pub(super) fn offline_cache_physical_path(
    logical: &str,
    output_dir: &Path,
    store_prefix: &str,
) -> Result<PathBuf, RunError> {
    let path =
        nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical.as_bytes(), store_prefix)
            .map_err(|error| RunError::Internal(format!("invalid declared offline store path {logical}: {error}")))?;
    let physical = output_dir.join(path.to_string());
    offline_cache_store_name(&physical, output_dir, store_prefix)?;
    Ok(physical)
}

async fn verified_offline_cache_path(
    lookup: &crunch_store::OutputLookup,
    physical: &Path,
    name: &str,
    store_prefix: &str,
    trusted_keys: &[nix_compat::narinfo::VerifyingKey],
) -> Result<([u8; 32], u64, String), RunError> {
    let logical = format!("{store_prefix}/{name}");
    let path =
        nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical.as_bytes(), store_prefix)
            .map_err(|error| RunError::Internal(format!("invalid offline store identity {name}: {error}")))?;
    let info = lookup
        .find(&path)
        .await
        .map_err(|error| RunError::Internal(format!("reading offline PathInfo {name}: {error}")))?
        .ok_or_else(|| RunError::Internal(format!("missing signed offline PathInfo: {name}")))?;
    if info.store_path != path {
        return Err(RunError::Internal(format!("offline PathInfo identity differs for {name}")));
    }
    let references: Vec<_> = info.references.iter().map(|reference| reference.as_ref()).collect();
    let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
        &info.store_path.as_ref(),
        &info.nar_sha256,
        info.nar_size,
        references.iter(),
        store_prefix,
    );
    if !info
        .signatures
        .iter()
        .any(|signature| trusted_keys.iter().any(|key| key.verify(&fingerprint, &signature.as_ref())))
    {
        return Err(RunError::Internal(format!("untrusted or unsigned offline PathInfo: {name}")));
    }
    let observation = crunch_nar::observe_path_blocking(
        physical.to_path_buf(),
        crunch_nar::FilesystemNarRequest::new(
            HashAlgo::Sha256,
            crunch_nar::CaseHackPolicy::native(),
            MAX_SOURCE_TOTAL_BYTES,
        ),
    )
    .await
    .map_err(|error| RunError::Internal(format!("observing offline NAR {name}: {error}")))?;
    if observation.digest.digest_as_bytes() != info.nar_sha256 || observation.nar_size != info.nar_size {
        return Err(RunError::Internal(format!("signed offline NAR differs from physical bytes: {name}")));
    }
    Ok((info.nar_sha256, info.nar_size, blake3::hash(fingerprint.as_bytes()).to_hex().to_string()))
}

pub(crate) fn verify_signed_store_root(
    logical: &str,
    state_dir: &Path,
    store_prefix: &str,
    trust: &SourceStoreTrust<'_>,
) -> Result<StorePathAttestation, RunError> {
    if trust.trusted_keys.is_empty() || !trust.output_dir.is_absolute() {
        return Err(RunError::Internal(
            "store-path attestation requires explicit trusted keys and absolute output store".to_string(),
        ));
    }
    let store_metadata = fs::symlink_metadata(trust.output_dir).map_err(|error| {
        RunError::Internal(format!("reading attested output store {}: {error}", trust.output_dir.display()))
    })?;
    if !store_metadata.is_dir() || store_metadata.file_type().is_symlink() {
        return Err(RunError::Internal("attested output store must be a direct directory".to_string()));
    }
    let physical = offline_cache_physical_path(logical, trust.output_dir, store_prefix)?;
    let metadata = fs::symlink_metadata(&physical)
        .map_err(|error| RunError::Internal(format!("reading attested store root {}: {error}", physical.display())))?;
    if metadata.file_type().is_symlink() || !(metadata.is_dir() || metadata.is_file()) {
        return Err(RunError::Internal(format!(
            "attested store root is not a direct physical store output: {}",
            physical.display()
        )));
    }
    let name = physical
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RunError::Internal("attested store path has no UTF-8 basename".to_string()))?;
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("store-root verification runtime: {error}")))?;
    let (nar_sha256, nar_size, signed_fingerprint_blake3) = runtime.block_on(async {
        let store = open_offline_cache_store(state_dir, store_prefix, trust).await?;
        let parts = store.into_pipeline_store_parts();
        verified_offline_cache_path(&parts.output_lookup, &physical, name, store_prefix, trust.trusted_keys).await
    })?;
    Ok(StorePathAttestation {
        logical_store_path: logical.to_string(),
        nar_sha256: HEXLOWER.encode(&nar_sha256),
        nar_size,
        signed_fingerprint_blake3,
    })
}

/// Observe content, modes and empty directories without retaining vendor
/// bytes in the source manifest. Both the old tree and producer output use
/// the same bounded walk; hydration repeats it before and after publication.
pub(super) fn lock_vendor_tree_receipt(path: &Path) -> Result<LockVendorTreeReceipt, RunError> {
    let root_meta = fs::symlink_metadata(path)
        .map_err(|error| RunError::Internal(format!("reading lock-vendor tree {}: {error}", path.display())))?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(RunError::Internal(format!("lock-vendor tree is not an ordinary directory: {}", path.display())));
    }
    let root = fs::canonicalize(path)
        .map_err(|error| RunError::Internal(format!("canonicalizing lock-vendor tree {}: {error}", path.display())))?;
    let mut pending = Vec::with_capacity(1);
    pending.push(root.clone());
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle-lock-vendor-tree-v1\0");
    let mut payload_bytes = 0u64;
    for _ in 0..MAX_SOURCE_FILES_PER_RECORD {
        let Some(current) = pending.pop() else {
            return Ok(LockVendorTreeReceipt {
                content_blake3: hasher.finalize().to_hex().to_string(),
                payload_bytes,
            });
        };
        let metadata = fs::symlink_metadata(&current)
            .map_err(|error| RunError::Internal(format!("reading lock-vendor entry {}: {error}", current.display())))?;
        hash_lock_vendor_entry_name(&mut hasher, &root, &current)?;
        if metadata.file_type().is_symlink() {
            return Err(RunError::Internal(format!("lock-vendor tree contains a symlink: {}", current.display())));
        }
        if metadata.is_dir() {
            hasher.update(b"d");
            let children = read_sorted_source_children(&current, false, None)?;
            reserve_pending_source_paths(&mut pending, children.len())?;
            pending.extend(children.into_iter().rev());
        } else if metadata.is_file() {
            payload_bytes = hash_lock_vendor_regular_file(&mut hasher, &current, &metadata, payload_bytes)?;
        } else {
            return Err(RunError::Internal(format!("lock-vendor tree contains a special file: {}", current.display())));
        }
    }
    Err(RunError::Internal(format!("lock-vendor tree exceeds {MAX_SOURCE_FILES_PER_RECORD} entries")))
}

fn hash_lock_vendor_entry_name(hasher: &mut blake3::Hasher, root: &Path, current: &Path) -> Result<(), RunError> {
    let relative = current
        .strip_prefix(root)
        .map_err(|error| RunError::Internal(format!("lock-vendor path escaped root: {error}")))?;
    let name = relative
        .to_str()
        .ok_or_else(|| RunError::Internal(format!("lock-vendor path is not UTF-8: {}", relative.display())))?;
    let name_length =
        u64::try_from(name.len()).map_err(|_| RunError::Internal("lock-vendor path length exceeds u64".to_string()))?;
    hasher.update(&name_length.to_le_bytes());
    hasher.update(name.as_bytes());
    Ok(())
}

fn hash_lock_vendor_regular_file(
    hasher: &mut blake3::Hasher,
    current: &Path,
    metadata: &fs::Metadata,
    payload_bytes: u64,
) -> Result<u64, RunError> {
    hasher.update(b"f");
    hasher.update(&[u8::from(is_executable(metadata))]);
    hasher.update(&metadata.len().to_le_bytes());
    let updated_payload_bytes = payload_bytes
        .checked_add(metadata.len())
        .ok_or_else(|| RunError::Internal("lock-vendor payload byte count overflow".to_string()))?;
    if updated_payload_bytes > MAX_SOURCE_TOTAL_BYTES {
        return Err(RunError::Internal(format!("lock-vendor payload exceeds {MAX_SOURCE_TOTAL_BYTES} bytes")));
    }
    let mut file = fs::File::open(current)
        .map_err(|error| RunError::Internal(format!("opening lock-vendor file {}: {error}", current.display())))?;
    let mut buffer = [0u8; 64 * 1024];
    let mut observed = 0u64;
    loop {
        let bytes = file
            .read(&mut buffer)
            .map_err(|error| RunError::Internal(format!("reading lock-vendor file {}: {error}", current.display())))?;
        if bytes == 0 {
            break;
        }
        let bytes_u64 =
            u64::try_from(bytes).map_err(|_| RunError::Internal("lock-vendor read size exceeds u64".to_string()))?;
        observed = observed
            .checked_add(bytes_u64)
            .ok_or_else(|| RunError::Internal("lock-vendor file size overflow".to_string()))?;
        if observed > metadata.len() {
            return Err(RunError::Internal(format!("lock-vendor file grew during observation: {}", current.display())));
        }
        hasher.update(&buffer[..bytes]);
    }
    if observed != metadata.len() {
        return Err(RunError::Internal(format!("lock-vendor file changed during observation: {}", current.display())));
    }
    Ok(updated_payload_bytes)
}

pub(super) fn copy_lock_vendor_tree(source: &Path, destination: &Path) -> Result<(), RunError> {
    let root_metadata = fs::symlink_metadata(source)
        .map_err(|error| RunError::Internal(format!("reading producer vendor output {}: {error}", source.display())))?;
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() || destination.exists() {
        return Err(RunError::Internal(
            "producer vendor output must be an ordinary directory and hydration staging must be absent".to_string(),
        ));
    }
    let root = fs::canonicalize(source)
        .map_err(|error| RunError::Internal(format!("canonicalizing producer vendor output: {error}")))?;
    let mut pending = Vec::with_capacity(1);
    pending.push(root.clone());
    for _ in 0..MAX_SOURCE_FILES_PER_RECORD {
        let Some(current) = pending.pop() else { return Ok(()) };
        let metadata = fs::symlink_metadata(&current).map_err(|error| {
            RunError::Internal(format!("reading producer vendor entry {}: {error}", current.display()))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(RunError::Internal(format!(
                "producer vendor output contains a symlink: {}",
                current.display()
            )));
        }
        let relative = current
            .strip_prefix(&root)
            .map_err(|error| RunError::Internal(format!("producer vendor entry escaped root: {error}")))?;
        let target = destination.join(relative);
        if metadata.is_dir() {
            fs::create_dir(&target).map_err(|error| {
                RunError::Internal(format!("creating hydrated vendor directory {}: {error}", target.display()))
            })?;
            let children = read_sorted_source_children(&current, false, None)?;
            reserve_pending_source_paths(&mut pending, children.len())?;
            pending.extend(children.into_iter().rev());
        } else if metadata.is_file() {
            fs::copy(&current, &target).map_err(|error| {
                RunError::Internal(format!("copying verified vendor file {}: {error}", current.display()))
            })?;
            fs::set_permissions(&target, metadata.permissions()).map_err(|error| {
                RunError::Internal(format!("preserving vendor file mode {}: {error}", target.display()))
            })?;
        } else {
            return Err(RunError::Internal(format!(
                "producer vendor output contains a special file: {}",
                current.display()
            )));
        }
    }
    Err(RunError::Internal(format!("producer vendor output exceeds {MAX_SOURCE_FILES_PER_RECORD} entries")))
}
