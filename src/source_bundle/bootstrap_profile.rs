#![forbid(unsafe_code)]

use super::*;

// r[impl bootstrap_inventory.offline_bootstrap_source_bundles]
pub fn plan_bootstrap_source_bundle_profile(
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    validate_bootstrap_profile_input(input, store_prefix)?;
    assert!(store_prefix.starts_with('/'));
    if input.mode.requires_bootstrap_sources() {
        assert!(!input.bootstrap_sources.is_empty());
    }
    let provider_metadata = read_bootstrap_provider_profile_metadata(input.mode, &input.provider_manifest)?;
    validate_bootstrap_provider_kind(input.mode, &provider_metadata.provider_kind)?;
    assert_eq!(provider_metadata.provider_kind, input.mode.expected_provider_kind());
    let profile_entries = bootstrap_profile_records_capacity(input)?;
    let mut records = Vec::with_capacity(profile_entries);
    append_bootstrap_provider_records(&mut records, input, store_prefix, &provider_metadata)?;
    append_bootstrap_profile_sequence(&mut records, BootstrapProfileSequenceRequest {
        paths: &input.bootstrap_sources,
        kind: SourceRecordKind::BootstrapArchive,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_BOOTSTRAP_SOURCE,
        store_prefix,
    })?;
    append_optional_bootstrap_profile_records(&mut records, input, store_prefix)?;
    append_lock_vendor_profile_records(&mut records, input, store_prefix)?;
    append_supplemental_profile_records(&mut records, input)?;
    append_bootstrap_profile_sequence(&mut records, BootstrapProfileSequenceRequest {
        paths: &input.proof_inputs,
        kind: SourceRecordKind::ProofInput,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_PROOF_INPUT,
        store_prefix,
    })?;
    assert!(records.len() <= profile_entries);
    assemble_source_bundle(records, store_prefix)
}

fn bootstrap_profile_records_capacity(input: &BootstrapSourceBundleProfileInput) -> Result<usize, RunError> {
    let mut profile_entries = BOOTSTRAP_BASE_RECORD_COUNT;
    profile_entries = profile_entries
        .checked_add(input.bootstrap_sources.len())
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    profile_entries = profile_entries
        .checked_add(input.proof_inputs.len())
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    profile_entries = profile_entries
        .checked_add(input.supplemental_records.len())
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    profile_entries = profile_entries
        .checked_add(usize::from(input.lock_vendor.is_some()) * 3)
        .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
    for is_present in [
        input.stagex_source_bundle.is_some(),
        input.mantle_source.is_some(),
        input.vendor_deps.is_some(),
        input.toolchain_source_root.is_some(),
    ] {
        if is_present {
            profile_entries = profile_entries
                .checked_add(1)
                .ok_or_else(|| RunError::Internal("bootstrap profile record capacity overflow".to_string()))?;
        }
    }
    if profile_entries > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("bootstrap profile source count exceeds {MAX_SOURCE_RECORDS}")));
    }
    assert!(profile_entries >= BOOTSTRAP_BASE_RECORD_COUNT);
    assert!(profile_entries <= MAX_SOURCE_RECORDS);
    Ok(profile_entries)
}

fn append_supplemental_profile_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
) -> Result<(), RunError> {
    let initial_len = records.len();
    records
        .try_reserve(input.supplemental_records.len())
        .map_err(|error| RunError::Internal(format!("reserving supplemental profile records: {error}")))?;
    records.extend(input.supplemental_records.iter().cloned());
    assert_eq!(records.len(), initial_len.saturating_add(input.supplemental_records.len()));
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(())
}

fn append_bootstrap_provider_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
    provider_metadata: &BootstrapProviderProfileMetadata,
) -> Result<(), RunError> {
    assert!(records.is_empty());
    let (archive_class, manifest_class) = input.mode.hydration_authority_classes();
    let archive_identity = if input.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        "stagex-seed"
    } else {
        "bootstrap-provider-archive"
    };
    let manifest_identity = if input.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        "stagex-lineage"
    } else {
        "bootstrap-provider-manifest"
    };
    records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::BootstrapArchive,
        identity: archive_identity.to_string(),
        path: &input.provider_archive,
        mode: input.mode,
        class: archive_class,
        provider_metadata: None,
        store_prefix,
    })?);
    records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::ProviderManifest,
        identity: manifest_identity.to_string(),
        path: &input.provider_manifest,
        mode: input.mode,
        class: manifest_class,
        provider_metadata: Some(provider_metadata),
        store_prefix,
    })?);
    assert_eq!(records.len(), BOOTSTRAP_BASE_RECORD_COUNT);
    Ok(())
}

fn append_bootstrap_profile_sequence(
    records: &mut Vec<SourceRecord>,
    request: BootstrapProfileSequenceRequest<'_>,
) -> Result<(), RunError> {
    let initial_records_len = records.len();
    records
        .try_reserve(request.paths.len())
        .map_err(|err| RunError::Internal(format!("reserving bootstrap profile records: {err}")))?;
    for (index, path) in request.paths.iter().enumerate() {
        records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
            kind: request.kind.clone(),
            identity: bootstrap_indexed_identity(request.class, index)?,
            path,
            mode: request.mode,
            class: request.class,
            provider_metadata: None,
            store_prefix: request.store_prefix,
        })?);
    }
    assert!(records.len() >= initial_records_len);
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(())
}

fn append_optional_bootstrap_profile_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<(), RunError> {
    let initial_records_len = records.len();
    let optional_records = [
        (
            SourceRecordKind::ProofInput,
            "stagex-source-bundle",
            input.stagex_source_bundle.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_STAGEX_SOURCE_BUNDLE,
        ),
        (
            SourceRecordKind::LocalPath,
            "mantle-source-tree",
            input.mantle_source.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
        ),
        (
            SourceRecordKind::PackageMirror,
            "vendored-cargo-inputs",
            input.vendor_deps.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
        ),
        (
            SourceRecordKind::ToolchainSourceRoot,
            "bootstrap-toolchain-source-root",
            input.toolchain_source_root.as_deref(),
            BOOTSTRAP_PROFILE_CLASS_TOOLCHAIN_SOURCE_ROOT,
        ),
    ];
    records
        .try_reserve(optional_records.len())
        .map_err(|err| RunError::Internal(format!("reserving optional bootstrap profile records: {err}")))?;
    for (kind, identity, path, class) in optional_records {
        let Some(path) = path else { continue };
        records.push(bootstrap_profile_record(BootstrapProfileRecordRequest {
            kind,
            identity: identity.to_string(),
            path,
            mode: input.mode,
            class,
            provider_metadata: None,
            store_prefix,
        })?);
    }
    assert!(records.len() >= initial_records_len);
    assert!(records.len() <= MAX_SOURCE_RECORDS);
    Ok(())
}

pub(super) fn read_lock_vendor_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, RunError> {
    let file = fs::File::open(path)
        .map_err(|error| RunError::Internal(format!("opening lock-vendor input {}: {error}", path.display())))?;
    let size = file
        .metadata()
        .map_err(|error| RunError::Internal(format!("reading lock-vendor input {} size: {error}", path.display())))?
        .len();
    let limit_u64 = u64::try_from(limit)
        .map_err(|_| RunError::Internal(format!("lock-vendor input {} byte limit exceeds u64", path.display())))?;
    if size > limit_u64 {
        return Err(RunError::Internal(format!("lock-vendor input {} exceeds {limit} bytes", path.display())));
    }
    let capacity = usize::try_from(size)
        .map_err(|_| RunError::Internal(format!("lock-vendor input {} exceeds usize capacity", path.display())))?;
    let mut bytes = Vec::with_capacity(capacity);
    let read_limit = limit_u64
        .checked_add(1)
        .ok_or_else(|| RunError::Internal(format!("lock-vendor input {} byte limit overflow", path.display())))?;
    file.take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|error| RunError::Internal(format!("reading lock-vendor input {}: {error}", path.display())))?;
    if bytes.len() > limit {
        return Err(RunError::Internal(format!("lock-vendor input {} grew beyond {limit} bytes", path.display())));
    }
    Ok(bytes)
}

struct LockVendorAcquisitionBindings<'a> {
    mode: BootstrapSourceBundleMode,
    store_prefix: &'a str,
    lock_content_blake3: &'a str,
    producer_identity: &'a str,
    selected_table_identity: &'a str,
}

fn validate_lock_vendor_selected_table(source: &Path, selected_table_path: &Path) -> Result<String, RunError> {
    let lock_path = source.join("Cargo.lock");
    let max_lock_bytes = usize::try_from(mantle_lock_vendor_core::MAX_LOCK_BYTES)
        .map_err(|_| RunError::Internal("lock-vendor MAX_LOCK_BYTES exceeds usize".to_string()))?;
    let max_table_bytes = usize::try_from(mantle_lock_vendor_core::shared_table::MAX_TABLE_BYTES)
        .map_err(|_| RunError::Internal("lock-vendor MAX_TABLE_BYTES exceeds usize".to_string()))?;
    let lock = read_lock_vendor_bounded(&lock_path, max_lock_bytes)?;
    let table = read_lock_vendor_bounded(selected_table_path, max_table_bytes)?;
    let parsed = mantle_lock_vendor_core::shared_table::SharedHashTable::parse(&table)
        .map_err(|error| RunError::Internal(format!("selected lock-vendor hash table: {error:?}")))?;
    let limits = mantle_lock_vendor_core::Limits {
        lock_bytes: mantle_lock_vendor_core::MAX_LOCK_BYTES,
        artifacts: mantle_lock_vendor_core::MAX_ARTIFACTS,
        plan_bytes: mantle_lock_vendor_core::MAX_PLAN_BYTES,
    };
    let planned = mantle_lock_vendor_core::plan_cargo_vendor_with_table(&lock, limits, Some(&parsed))
        .map_err(|error| RunError::Internal(format!("lock-vendor Cargo.lock: {error:?}")))?;
    let selected = planned
        .selected_shared_hashes(&parsed)
        .map_err(|error| RunError::Internal(format!("selecting lock-vendor hashes: {error:?}")))?;
    if selected.render().as_bytes() != table.as_slice() {
        return Err(RunError::Internal(
            "lock-vendor profile requires canonical selected table output, not the mutable full table".to_string(),
        ));
    }
    Ok(blake3::hash(&lock).to_hex().to_string())
}

fn build_lock_vendor_acquisition_record(
    lock_vendor: &LockVendorProfileInputs,
    source: &Path,
    bindings: &LockVendorAcquisitionBindings<'_>,
) -> Result<SourceRecord, RunError> {
    validate_lock_vendor_parent_identity(
        &lock_vendor.parent_drv_path,
        &lock_vendor.canonical_plan_digest,
        bindings.store_prefix,
    )?;
    let prior = lock_vendor_tree_receipt(&lock_vendor.excluded_vendor)?;
    let completed = lock_vendor_tree_receipt(&lock_vendor.output)?;
    crate::self_build::verify_checked_vendor_freshness(source, &lock_vendor.excluded_vendor)?;
    crate::self_build::verify_checked_vendor_freshness(source, &lock_vendor.output)?;
    if prior.content_blake3 != completed.content_blake3 {
        return Err(RunError::Internal(
            "lock-vendor producer output does not match excluded vendored tree content hashes".to_string(),
        ));
    }
    let name = lock_vendor
        .output
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| RunError::Internal("lock-vendor output has no UTF-8 store basename".to_string()))?;
    let logical_path = format!("{}/{name}", bindings.store_prefix);
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(
        logical_path.as_bytes(),
        bindings.store_prefix,
    )
    .map_err(|error| RunError::Internal(format!("lock-vendor output must be a store path: {error}")))?;
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_PROFILE_MODE_KEY.to_string(), bindings.mode.as_str().to_string());
    metadata.insert(
        RECORD_METADATA_PROFILE_CLASS_KEY.to_string(),
        BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION.to_string(),
    );
    metadata.insert(LOCK_VENDOR_PRODUCER_IDENTITY_KEY.to_string(), bindings.producer_identity.to_string());
    metadata.insert(LOCK_VENDOR_SELECTED_TABLE_IDENTITY_KEY.to_string(), bindings.selected_table_identity.to_string());
    metadata.insert(LOCK_VENDOR_PARENT_DRV_PATH_KEY.to_string(), lock_vendor.parent_drv_path.clone());
    metadata.insert(LOCK_VENDOR_PLAN_DIGEST_KEY.to_string(), lock_vendor.canonical_plan_digest.clone());
    metadata.insert(LOCK_VENDOR_LOCK_CONTENT_KEY.to_string(), bindings.lock_content_blake3.to_string());
    metadata.insert(LOCK_VENDOR_OUTPUT_STORE_PATH_KEY.to_string(), logical_path);
    metadata.insert(LOCK_VENDOR_OUTPUT_CONTENT_KEY.to_string(), completed.content_blake3);
    metadata.insert(LOCK_VENDOR_EXCLUDED_CONTENT_KEY.to_string(), prior.content_blake3);
    metadata.insert(LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY.to_string(), prior.payload_bytes.to_string());
    let kind = SourceRecordKind::PackageMirror;
    let digest = digest_source_record_content(&kind, &metadata, &[])?;
    Ok(SourceRecord {
        kind,
        identity: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION.to_string(),
        store_prefix: None,
        adapter: None,
        metadata,
        payload_bytes: 0,
        content_blake3: digest,
        files: Vec::new(),
        store_path_attestation: None,
    })
}

/// Bind producer and selected lock rows, but keep the completed vendor tree
/// outside the first-class source archive. The receipt records the omitted
/// payload and the producer's content identity, not a copy of vendor files.
fn append_lock_vendor_profile_records(
    records: &mut Vec<SourceRecord>,
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<(), RunError> {
    let Some(lock_vendor) = input.lock_vendor.as_ref() else {
        return Ok(());
    };
    let source = input
        .mantle_source
        .as_deref()
        .ok_or_else(|| RunError::Internal("lock-vendor profile is missing --mantle-source".to_string()))?;
    let lock_content_blake3 = validate_lock_vendor_selected_table(source, &lock_vendor.selected_table)?;
    let producer = bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::ProofInput,
        identity: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_PRODUCER.to_string(),
        path: &lock_vendor.producer,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_PRODUCER,
        provider_metadata: None,
        store_prefix,
    })?;
    let selected_table = bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::ProofInput,
        identity: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_SELECTED_TABLE.to_string(),
        path: &lock_vendor.selected_table,
        mode: input.mode,
        class: BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_SELECTED_TABLE,
        provider_metadata: None,
        store_prefix,
    })?;
    let bindings = LockVendorAcquisitionBindings {
        mode: input.mode,
        store_prefix,
        lock_content_blake3: &lock_content_blake3,
        producer_identity: &producer.content_blake3,
        selected_table_identity: &selected_table.content_blake3,
    };
    let acquisition = build_lock_vendor_acquisition_record(lock_vendor, source, &bindings)?;
    records.extend([producer, selected_table, acquisition]);
    Ok(())
}

pub fn bootstrap_source_bundle_profile_report(
    manifest: &SourceBundleManifest,
    mode: BootstrapSourceBundleMode,
) -> Result<BootstrapSourceBundleProfileReport, RunError> {
    // Every caller passes a manifest that either came from `read_source_bundle`
    // (which already ran full payload validation) or from the in-process
    // planner (which computes the payload digests it embeds). Decoding and
    // re-hashing every payload again here doubled the prepare-phase cost of
    // the source-built fixed-point proof on large profiles.
    validate_manifest_with_payload_mode(manifest, ManifestPayloadValidation::StructureOnly)?;
    assert_eq!(manifest.format, SOURCE_BUNDLE_FORMAT);
    assert_eq!(manifest.non_claim, SOURCE_BUNDLE_NON_CLAIM);
    let (_, manifest_class) = mode.hydration_authority_classes();
    let provider = manifest
        .records
        .iter()
        .find(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str) == Some(manifest_class)
        })
        .ok_or_else(|| RunError::Internal("bootstrap profile missing provider manifest record".to_string()))?;
    let provider_kind = provider
        .metadata
        .get(RECORD_METADATA_PROVIDER_KIND_KEY)
        .ok_or_else(|| RunError::Internal("bootstrap profile provider manifest missing provider kind".to_string()))?
        .clone();
    let (
        excluded_vendor_payload_bytes,
        lock_vendor_producer_identity,
        lock_vendor_parent_drv_path,
        lock_vendor_plan_digest,
    ) = if mode.is_lock_vendor() {
        let receipt = lock_vendor_acquisition_record(manifest)?;
        let payload = receipt.metadata[LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY]
            .parse::<u64>()
            .map_err(|error| RunError::Internal(format!("invalid excluded vendor payload bytes: {error}")))?;
        (
            Some(payload),
            Some(receipt.metadata[LOCK_VENDOR_PRODUCER_IDENTITY_KEY].clone()),
            Some(receipt.metadata[LOCK_VENDOR_PARENT_DRV_PATH_KEY].clone()),
            Some(receipt.metadata[LOCK_VENDOR_PLAN_DIGEST_KEY].clone()),
        )
    } else {
        (None, None, None, None)
    };
    Ok(BootstrapSourceBundleProfileReport {
        format: BOOTSTRAP_SOURCE_PROFILE_FORMAT,
        mode,
        manifest_blake3: manifest.manifest_blake3.clone(),
        required_record_count: checked_u32(manifest.records.len(), "bootstrap profile record count")?,
        provider_kind,
        excluded_vendor_payload_bytes,
        lock_vendor_producer_identity,
        lock_vendor_parent_drv_path,
        lock_vendor_plan_digest,
        non_claim: BOOTSTRAP_SOURCE_PROFILE_NON_CLAIM,
    })
}

// r[impl bootstrap_inventory.source_built_mantle_fixed_point]
pub fn plan_source_built_mantle_source_refresh(
    manifest: SourceBundleManifest,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError> {
    plan_source_built_profile_record_refresh(
        manifest,
        replacement,
        supplemental_records,
        SourceRecordKind::LocalPath,
        BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
    )
}

/// Replace exactly one classified profile record while preserving every other
/// record byte-for-byte. The vendor input record is refreshed by the same
/// machinery that refreshes the Mantle source record.
pub fn plan_source_built_vendor_inputs_refresh(
    manifest: SourceBundleManifest,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError> {
    plan_source_built_profile_record_refresh(
        manifest,
        replacement,
        supplemental_records,
        SourceRecordKind::PackageMirror,
        BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
    )
}

fn plan_source_built_profile_record_refresh(
    manifest: SourceBundleManifest,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
    kind: SourceRecordKind,
    class: &str,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError> {
    validate_source_built_refresh_profile(&manifest)?;
    let original = require_single_profile_record(&manifest, class)?.clone();
    validate_profile_record_replacement(&original, &replacement, kind, class)?;
    let input_manifest_blake3 = manifest.manifest_blake3.clone();
    let store_prefix = manifest.store_prefix.clone();
    let original_record_count = manifest.records.len();
    let preserved_record_count = original_record_count
        .checked_sub(1)
        .ok_or_else(|| RunError::Internal("source-built profile has no records to preserve".to_string()))?;
    let (records, added_record_count) = plan_source_built_refresh_records(
        manifest.records,
        &original.identity,
        replacement.clone(),
        supplemental_records,
        &store_prefix,
    )?;
    let refreshed = assemble_source_bundle(records, &store_prefix)?;
    validate_source_built_refresh_profile(&refreshed)?;
    let expected_record_count = original_record_count
        .checked_add(added_record_count)
        .ok_or_else(|| RunError::Internal("refreshed source record count overflow".to_string()))?;
    assert_eq!(refreshed.records.len(), expected_record_count);
    assert_ne!(original.content_blake3, "");
    assert_ne!(replacement.content_blake3, "");
    let report = MantleSourceRefreshReport {
        format: MANTLE_SOURCE_REFRESH_REPORT_FORMAT,
        input_manifest_blake3,
        output_manifest_blake3: refreshed.manifest_blake3.clone(),
        previous_mantle_source_blake3: original.content_blake3,
        replacement_mantle_source_blake3: replacement.content_blake3,
        preserved_record_count: checked_u32(preserved_record_count, "preserved source record count")?,
        added_record_count: checked_u32(added_record_count, "added source record count")?,
        non_claim: MANTLE_SOURCE_REFRESH_NON_CLAIM,
    };
    Ok((refreshed, report))
}

fn plan_source_built_refresh_records(
    records: Vec<SourceRecord>,
    mantle_source_identity: &str,
    replacement: SourceRecord,
    supplemental_records: Vec<SourceRecord>,
    store_prefix: &str,
) -> Result<(Vec<SourceRecord>, usize), RunError> {
    let mut replacement_count = 0usize;
    let mut refreshed = records
        .into_iter()
        .map(|record| {
            if record.identity == mantle_source_identity {
                replacement_count = replacement_count.saturating_add(1);
                replacement.clone()
            } else {
                record
            }
        })
        .collect::<Vec<_>>();
    if replacement_count != 1 {
        return Err(RunError::Internal(format!(
            "source-built profile refresh replaced {replacement_count} Mantle source records instead of one"
        )));
    }

    let mut record_indexes = refreshed
        .iter()
        .enumerate()
        .map(|(index, record)| (record.identity.clone(), index))
        .collect::<BTreeMap<_, _>>();
    let mut added_record_count = 0usize;
    for record in supplemental_records {
        validate_source_record(&record, ManifestPayloadValidation::VerifyPayloads)?;
        if record.store_prefix.as_deref().is_some_and(|prefix| prefix != store_prefix) {
            return Err(RunError::Internal(format!(
                "supplemental source record '{}' uses a different store prefix",
                record.identity
            )));
        }
        if record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY) || !source_record_is_fetcher_input(&record) {
            return Err(RunError::Internal(format!(
                "supplemental source record '{}' is not unclassified fetch-source authority",
                record.identity
            )));
        }
        if let Some(index) = record_indexes.get(&record.identity) {
            if refreshed[*index] != record {
                return Err(RunError::Internal(format!(
                    "supplemental source identity '{}' conflicts with the verified profile",
                    record.identity
                )));
            }
            continue;
        }
        if refreshed.len() >= MAX_SOURCE_RECORDS {
            return Err(RunError::Internal(format!("refreshed source record count exceeds {MAX_SOURCE_RECORDS}")));
        }
        record_indexes.insert(record.identity.clone(), refreshed.len());
        refreshed.push(record);
        added_record_count = added_record_count
            .checked_add(1)
            .ok_or_else(|| RunError::Internal("added source record count overflow".to_string()))?;
    }
    assert_eq!(refreshed.len(), record_indexes.len());
    Ok((refreshed, added_record_count))
}

fn validate_source_built_refresh_profile(manifest: &SourceBundleManifest) -> Result<(), RunError> {
    source_built_fixed_point_profile_records(manifest)?;
    for record in &manifest.records {
        if !record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY) {
            continue;
        }
        if record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str)
            != Some(BootstrapSourceBundleMode::SourceBuiltFixedPoint.as_str())
        {
            return Err(RunError::Internal(
                "source-built profile refresh requires every classified record to use source-built-fixed-point mode"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_profile_record_replacement(
    original: &SourceRecord,
    replacement: &SourceRecord,
    kind: SourceRecordKind,
    class: &str,
) -> Result<(), RunError> {
    validate_source_record(replacement, ManifestPayloadValidation::VerifyPayloads)?;
    if replacement.kind != original.kind
        || replacement.identity != original.identity
        || replacement.store_prefix != original.store_prefix
        || replacement.adapter != original.adapter
        || replacement.metadata != original.metadata
    {
        return Err(RunError::Internal(
            "profile record refresh replacement changes profile authority metadata".to_string(),
        ));
    }
    if replacement.files.is_empty() {
        return Err(RunError::Internal("profile record refresh replacement has no files".to_string()));
    }
    assert_eq!(replacement.kind, kind);
    assert_eq!(replacement.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str), Some(class));
    Ok(())
}

#[cfg(test)]
pub(super) fn source_built_mantle_source_record(
    source_path: &Path,
    identity: &str,
    store_prefix: &str,
) -> Result<SourceRecord, RunError> {
    bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::LocalPath,
        identity: identity.to_string(),
        path: source_path,
        mode: BootstrapSourceBundleMode::SourceBuiltFixedPoint,
        class: BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
        provider_metadata: None,
        store_prefix,
    })
}

pub(crate) struct SourceBuiltFixedPointProfileRecords<'a> {
    pub(crate) stagex_seed: &'a SourceRecord,
    pub(crate) stagex_lineage: &'a SourceRecord,
    pub(crate) native_source_manifest: &'a SourceRecord,
    pub(crate) stagex_source_bundle: &'a SourceRecord,
    pub(crate) mantle_source: &'a SourceRecord,
    pub(crate) vendor_inputs: &'a SourceRecord,
    pub(crate) rust_source_archive_set: &'a SourceRecord,
    pub(crate) native_source_records: Vec<&'a SourceRecord>,
}

pub(crate) fn source_built_fixed_point_profile_records(
    manifest: &SourceBundleManifest,
) -> Result<SourceBuiltFixedPointProfileRecords<'_>, RunError> {
    bootstrap_source_bundle_profile_report(manifest, BootstrapSourceBundleMode::SourceBuiltFixedPoint)?;
    let stagex_seed = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED)?;
    let stagex_lineage = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_STAGEX_LINEAGE)?;
    let native_source_manifest = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_BOOTSTRAP_SOURCE)?;
    let stagex_source_bundle = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_STAGEX_SOURCE_BUNDLE)?;
    let mantle_source = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)?;
    let vendor_inputs = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)?;
    let rust_source_archive_set = require_single_profile_record(manifest, BOOTSTRAP_PROFILE_CLASS_PROOF_INPUT)?;
    let native_source_records: Vec<&SourceRecord> = manifest
        .records
        .iter()
        .filter(|record| !record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY))
        .collect();
    if native_source_records.is_empty() {
        return Err(RunError::Internal(
            "source-built-fixed-point profile has no materialized native source records".to_string(),
        ));
    }
    assert!(native_source_records.iter().all(|record| !record.files.is_empty()));
    debug_assert_eq!(
        stagex_seed.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str),
        Some(BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED)
    );
    Ok(SourceBuiltFixedPointProfileRecords {
        stagex_seed,
        stagex_lineage,
        native_source_manifest,
        stagex_source_bundle,
        mantle_source,
        vendor_inputs,
        rust_source_archive_set,
        native_source_records,
    })
}

pub(super) fn require_single_profile_record<'a>(
    manifest: &'a SourceBundleManifest,
    class: &str,
) -> Result<&'a SourceRecord, RunError> {
    let mut matches = manifest
        .records
        .iter()
        .filter(|record| record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str) == Some(class));
    let Some(record) = matches.next() else {
        return Err(RunError::Internal(format!("source-built-fixed-point profile is missing record class {class}")));
    };
    if matches.next().is_some() {
        return Err(RunError::Internal(format!("source-built-fixed-point profile has duplicate record class {class}")));
    }
    assert!(!record.files.is_empty());
    debug_assert_eq!(record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str), Some(class));
    Ok(record)
}

pub(super) fn validate_lock_vendor_parent_identity(
    parent_drv_path: &str,
    plan_digest: &str,
    store_prefix: &str,
) -> Result<(), RunError> {
    let parent = nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(
        parent_drv_path.as_bytes(),
        store_prefix,
    )
    .map_err(|error| RunError::Internal(format!("invalid lock-vendor native parent derivation path: {error}")))?;
    if !parent.name().ends_with(".drv") {
        return Err(RunError::Internal(
            "lock-vendor native parent must be a derivation path ending in .drv".to_string(),
        ));
    }
    validate_blake3_hex(Blake3HexValidation {
        value: plan_digest,
        label: "lock-vendor accepted canonical plan digest",
    })
}

fn validate_lock_vendor_receipt_digests(receipt: &SourceRecord, store_prefix: &str) -> Result<(), RunError> {
    let logical = receipt
        .metadata
        .get(LOCK_VENDOR_OUTPUT_STORE_PATH_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no output store path".to_string()))?;
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(logical.as_bytes(), store_prefix)
        .map_err(|error| RunError::Internal(format!("lock-vendor receipt output is not a store path: {error}")))?;
    for key in [
        LOCK_VENDOR_OUTPUT_CONTENT_KEY,
        LOCK_VENDOR_EXCLUDED_CONTENT_KEY,
        LOCK_VENDOR_LOCK_CONTENT_KEY,
    ] {
        let value = receipt
            .metadata
            .get(key)
            .ok_or_else(|| RunError::Internal(format!("lock-vendor receipt missing {key}")))?;
        validate_blake3_hex(Blake3HexValidation {
            value,
            label: "lock-vendor tree content BLAKE3",
        })?;
    }
    receipt
        .metadata
        .get(LOCK_VENDOR_EXCLUDED_PAYLOAD_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt missing excluded payload bytes".to_string()))?
        .parse::<u64>()
        .map_err(|error| RunError::Internal(format!("invalid excluded payload byte count: {error}")))?;
    if receipt.metadata[LOCK_VENDOR_OUTPUT_CONTENT_KEY] != receipt.metadata[LOCK_VENDOR_EXCLUDED_CONTENT_KEY] {
        return Err(RunError::Internal("lock-vendor output differs from excluded tree content identity".to_string()));
    }
    Ok(())
}

pub(super) fn lock_vendor_acquisition_record(manifest: &SourceBundleManifest) -> Result<&SourceRecord, RunError> {
    let mut matches = manifest.records.iter().filter(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
    });
    let receipt = matches
        .next()
        .ok_or_else(|| RunError::Internal("lock-vendor profile is missing acquisition receipt".to_string()))?;
    if matches.next().is_some()
        || receipt.kind != SourceRecordKind::PackageMirror
        || !receipt.files.is_empty()
        || receipt.payload_bytes != 0
    {
        return Err(RunError::Internal(
            "lock-vendor acquisition receipt is not a unique virtual package record".to_string(),
        ));
    }
    let mode = receipt
        .metadata
        .get(RECORD_METADATA_PROFILE_MODE_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no profile mode".to_string()))
        .and_then(|value| BootstrapSourceBundleMode::parse(value))?;
    if !mode.is_lock_vendor() {
        return Err(RunError::Internal("lock-vendor receipt has wrong profile mode".to_string()));
    }
    let parent = receipt
        .metadata
        .get(LOCK_VENDOR_PARENT_DRV_PATH_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no admitted parent derivation".to_string()))?;
    let digest = receipt
        .metadata
        .get(LOCK_VENDOR_PLAN_DIGEST_KEY)
        .ok_or_else(|| RunError::Internal("lock-vendor receipt has no admitted canonical plan digest".to_string()))?;
    validate_lock_vendor_parent_identity(parent, digest, &manifest.store_prefix)?;
    for (class, key) in [
        (BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_PRODUCER, LOCK_VENDOR_PRODUCER_IDENTITY_KEY),
        (BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_SELECTED_TABLE, LOCK_VENDOR_SELECTED_TABLE_IDENTITY_KEY),
    ] {
        let index = unique_hydration_record_index(manifest, class, SourceRecordKind::ProofInput)?;
        let input = &manifest.records[index];
        if input.files.is_empty()
            || input.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str) != Some(mode.as_str())
            || receipt.metadata.get(key) != Some(&input.content_blake3)
        {
            return Err(RunError::Internal(format!("lock-vendor {class} identity differs from acquisition receipt")));
        }
    }
    validate_lock_vendor_receipt_digests(receipt, &manifest.store_prefix)?;
    Ok(receipt)
}

pub(super) fn plan_self_build_hydration(
    manifest: &SourceBundleManifest,
    expected_manifest_blake3: &str,
) -> Result<SelfBuildHydrationPlan, RunError> {
    validate_manifest(manifest)?;
    validate_blake3_hex(Blake3HexValidation {
        value: expected_manifest_blake3,
        label: "expected source bundle manifest BLAKE3",
    })?;
    if manifest.manifest_blake3 != expected_manifest_blake3 {
        return Err(RunError::Internal(format!(
            "source bundle manifest BLAKE3 mismatch: expected {expected_manifest_blake3}, got {}",
            manifest.manifest_blake3
        )));
    }
    let vendor_record_index =
        unique_hydration_record_index(manifest, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS, SourceRecordKind::PackageMirror)?;
    let mode = hydration_mode_from_vendor_record(manifest, vendor_record_index)?;
    let (archive_class, manifest_class) = mode.hydration_authority_classes();
    let provider_archive_record_index =
        unique_hydration_record_index(manifest, archive_class, SourceRecordKind::BootstrapArchive)?;
    let provider_manifest_record_index =
        unique_hydration_record_index(manifest, manifest_class, SourceRecordKind::ProviderManifest)?;
    let plan = SelfBuildHydrationPlan {
        vendor_record_index,
        provider_archive_record_index,
        provider_manifest_record_index,
    };
    validate_hydration_profile_linkage(manifest, &plan)?;
    assert!(plan.vendor_record_index < manifest.records.len());
    assert!(plan.provider_archive_record_index < manifest.records.len());
    Ok(plan)
}

pub(super) fn unique_hydration_record_index(
    manifest: &SourceBundleManifest,
    profile_class: &str,
    expected_kind: SourceRecordKind,
) -> Result<usize, RunError> {
    let matches = manifest
        .records
        .iter()
        .enumerate()
        .filter(|(_, record)| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str) == Some(profile_class)
        })
        .collect::<Vec<_>>();
    if matches.len() != REQUIRED_HYDRATION_RECORD_COUNT_PER_CLASS {
        return Err(RunError::Internal(format!(
            "self-build hydration requires exactly one {profile_class} record; found {}",
            matches.len()
        )));
    }
    let (index, record) = matches[0];
    if record.kind != expected_kind {
        return Err(RunError::Internal(format!(
            "self-build hydration {profile_class} record has wrong source kind: {:?}",
            record.kind
        )));
    }
    if record.files.is_empty() {
        return Err(RunError::Internal(format!(
            "self-build hydration {profile_class} record has no materialized payload"
        )));
    }
    assert!(index < manifest.records.len());
    assert!(!record.files.is_empty());
    Ok(index)
}

fn hydration_mode_from_vendor_record(
    manifest: &SourceBundleManifest,
    vendor_record_index: usize,
) -> Result<BootstrapSourceBundleMode, RunError> {
    let mode_text = manifest.records[vendor_record_index]
        .metadata
        .get(RECORD_METADATA_PROFILE_MODE_KEY)
        .ok_or_else(|| RunError::Internal("self-build hydration vendor record is missing profile mode".to_string()))?;
    let mode = BootstrapSourceBundleMode::parse(mode_text)?;
    assert!(vendor_record_index < manifest.records.len());
    assert_eq!(mode.as_str(), mode_text);
    Ok(mode)
}

fn validate_hydration_profile_linkage(
    manifest: &SourceBundleManifest,
    plan: &SelfBuildHydrationPlan,
) -> Result<(), RunError> {
    let records = [
        &manifest.records[plan.vendor_record_index],
        &manifest.records[plan.provider_archive_record_index],
        &manifest.records[plan.provider_manifest_record_index],
    ];
    let mode = hydration_mode_from_vendor_record(manifest, plan.vendor_record_index)?;
    if !matches!(
        mode,
        BootstrapSourceBundleMode::LegacySeed
            | BootstrapSourceBundleMode::SelfBuildProof
            | BootstrapSourceBundleMode::FreshCloneInputs
            | BootstrapSourceBundleMode::FreshCloneFixedPoint
            | BootstrapSourceBundleMode::SourceBuiltFixedPoint
    ) {
        return Err(RunError::Internal(format!("self-build hydration does not accept profile mode {}", mode.as_str())));
    }
    for record in records {
        if record.metadata.get(RECORD_METADATA_PROFILE_MODE_KEY).map(String::as_str) != Some(mode.as_str()) {
            return Err(RunError::Internal(
                "self-build hydration profile records do not share one profile mode".to_string(),
            ));
        }
    }
    let provider_kind = manifest.records[plan.provider_manifest_record_index]
        .metadata
        .get(RECORD_METADATA_PROVIDER_KIND_KEY)
        .ok_or_else(|| {
            RunError::Internal("self-build hydration provider manifest is missing provider kind".to_string())
        })?;
    validate_bootstrap_provider_kind(mode, provider_kind)?;
    assert_eq!(records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT);
    assert!(records.iter().all(|record| !record.files.is_empty()));
    Ok(())
}

fn validate_bootstrap_profile_input(
    input: &BootstrapSourceBundleProfileInput,
    store_prefix: &str,
) -> Result<(), RunError> {
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store prefix must be absolute: {store_prefix}")));
    }
    if input.mode.requires_bootstrap_sources() && input.bootstrap_sources.is_empty() {
        return Err(RunError::Internal("bootstrap profile requires at least one bootstrap source archive".to_string()));
    }
    if input.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        if input.bootstrap_sources.len() != 1 {
            return Err(RunError::Internal(
                "source-built-fixed-point profile requires exactly one original native --bootstrap-source manifest"
                    .to_string(),
            ));
        }
        if input.stagex_source_bundle.is_none() {
            return Err(RunError::Internal(
                "source-built-fixed-point profile requires --stagex-source-bundle".to_string(),
            ));
        }
        if input.proof_inputs.len() != 1 {
            return Err(RunError::Internal(
                "source-built-fixed-point profile requires exactly one Rust archive-set --proof-input".to_string(),
            ));
        }
    }
    if input.mode.requires_full_self_build_inputs() {
        if input.mantle_source.is_none() {
            return Err(RunError::Internal("self-build bootstrap profile requires --mantle-source".to_string()));
        }
        if input.proof_inputs.is_empty() {
            return Err(RunError::Internal(
                "self-build bootstrap profile requires at least one --proof-input".to_string(),
            ));
        }
    }
    if input.mode.requires_vendor_inputs() && input.vendor_deps.is_none() {
        return Err(RunError::Internal(format!("{} bootstrap profile requires --vendor-deps", input.mode.as_str())));
    }
    if input.mode.is_lock_vendor() {
        if input.vendor_deps.is_some() {
            return Err(RunError::Internal("lock-vendor profile excludes --vendor-deps payload; use --excluded-vendor-deps only for parity measurement".to_string()));
        }
        if input.mantle_source.is_none() {
            return Err(RunError::Internal(
                "lock-vendor profile requires --mantle-source containing Cargo.lock".to_string(),
            ));
        }
        if input.lock_vendor.is_none() {
            return Err(RunError::Internal(
                "lock-vendor profile requires producer, selected table, output and excluded vendor inputs".to_string(),
            ));
        }
    } else if input.lock_vendor.is_some() {
        return Err(RunError::Internal(
            "lock-vendor inputs require a fresh-clone-lock-vendor profile mode".to_string(),
        ));
    }
    if input.bootstrap_sources.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("bootstrap profile source count exceeds {MAX_SOURCE_RECORDS}")));
    }
    if input.proof_inputs.len() > MAX_SOURCE_RECORDS || input.supplemental_records.len() > MAX_SOURCE_RECORDS {
        return Err(RunError::Internal(format!("bootstrap profile source count exceeds {MAX_SOURCE_RECORDS}")));
    }
    validate_supplemental_profile_records(input)?;
    assert_bootstrap_profile_input_invariants(input, store_prefix);
    Ok(())
}

fn assert_bootstrap_profile_input_invariants(input: &BootstrapSourceBundleProfileInput, store_prefix: &str) {
    assert!(store_prefix.starts_with('/'));
    if input.mode.requires_bootstrap_sources() {
        assert!(!input.bootstrap_sources.is_empty());
    }
    if input.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        assert!(input.stagex_source_bundle.is_some());
    }
    if input.mode.requires_vendor_inputs() {
        assert!(input.vendor_deps.is_some());
    }
    if input.mode.requires_supplemental_fetch_closure() {
        assert!(!input.supplemental_records.is_empty());
    }
}

fn validate_supplemental_profile_records(input: &BootstrapSourceBundleProfileInput) -> Result<(), RunError> {
    if input.mode.requires_supplemental_fetch_closure() && input.supplemental_records.is_empty() {
        return Err(RunError::Internal(format!(
            "{} profile requires materialized --include-bundle fetch records",
            input.mode.as_str()
        )));
    }
    if !input.mode.requires_supplemental_fetch_closure() && !input.supplemental_records.is_empty() {
        return Err(RunError::Internal(format!(
            "{} profile does not accept supplemental source bundles",
            input.mode.as_str()
        )));
    }
    for record in &input.supplemental_records {
        if !source_record_is_fetcher_input(record) || record.files.is_empty() {
            return Err(RunError::Internal(format!(
                "supplemental full-proof record {} must be a materialized fixed fetcher input",
                record.identity
            )));
        }
        validate_source_record(record, ManifestPayloadValidation::VerifyPayloads)?;
    }
    Ok(())
}

pub(super) fn bootstrap_profile_record(request: BootstrapProfileRecordRequest<'_>) -> Result<SourceRecord, RunError> {
    let mut metadata = BTreeMap::new();
    metadata.insert(RECORD_METADATA_PROFILE_MODE_KEY.to_string(), request.mode.as_str().to_string());
    metadata.insert(RECORD_METADATA_PROFILE_CLASS_KEY.to_string(), request.class.to_string());
    if let Some(provider_metadata) = request.provider_metadata {
        metadata.insert(RECORD_METADATA_PROVIDER_KIND_KEY.to_string(), provider_metadata.provider_kind.clone());
        metadata.insert(RECORD_METADATA_PROVIDER_SCHEMA_KEY.to_string(), provider_metadata.schema_version.clone());
    }
    let is_mantle_source = request.class == BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE;
    let mantle_source_entries = crate::self_build::STAGED_SOURCE_TOP_LEVEL_ENTRIES
        .iter()
        .copied()
        .filter(|entry| *entry != VENDOR_DEPS_DIR_NAME)
        .collect::<Vec<_>>();
    let root_entry_allowlist = is_mantle_source.then_some(mantle_source_entries.as_slice());
    source_record_from_path(SourceRecordPathRequest {
        kind: request.kind,
        identity: request.identity,
        path: request.path,
        store_prefix: request.store_prefix,
        metadata,
        adapter: None,
        is_skipping_git_dir: is_mantle_source,
        allow_large_file_chunks: request.mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint,
        root_entry_allowlist,
        skip_lock_vendor_table: is_mantle_source && request.mode.is_lock_vendor(),
    })
}

fn bootstrap_indexed_identity(class: &str, index: usize) -> Result<String, RunError> {
    let display_index = index
        .checked_add(1)
        .ok_or_else(|| RunError::Internal("bootstrap profile index overflow".to_string()))?;
    let identity = format!("{class}-{display_index:0width$}", width = BOOTSTRAP_PROFILE_INDEX_WIDTH);
    validate_identity(&identity)?;
    Ok(identity)
}

fn read_bootstrap_provider_profile_metadata(
    mode: BootstrapSourceBundleMode,
    path: &Path,
) -> Result<BootstrapProviderProfileMetadata, RunError> {
    let bytes = fs::read(path)
        .map_err(|err| RunError::Internal(format!("reading bootstrap provider manifest {}: {err}", path.display())))?;
    if mode == BootstrapSourceBundleMode::SourceBuiltFixedPoint {
        return read_stagex_lineage_profile_metadata(path, &bytes);
    }
    let value = serde_json::from_slice::<serde_json::Value>(&bytes)
        .map_err(|err| RunError::Internal(format!("parsing bootstrap provider manifest {}: {err}", path.display())))?;
    let provider_kind = provider_kind_from_json(&value).ok_or_else(|| {
        RunError::Internal("bootstrap provider manifest missing provider_kind or provider.id".to_string())
    })?;
    let schema_version = provider_schema_from_json(&value);
    validate_provider_manifest_has_boundary_metadata(&value)?;
    Ok(BootstrapProviderProfileMetadata {
        provider_kind,
        schema_version,
    })
}

fn read_stagex_lineage_profile_metadata(
    path: &Path,
    bytes: &[u8],
) -> Result<BootstrapProviderProfileMetadata, RunError> {
    let lineage = serde_json::from_slice::<crunch_bootstrap_core::LineageManifest>(bytes)
        .map_err(|err| RunError::Internal(format!("parsing StageX lineage manifest {}: {err}", path.display())))?;
    crunch_bootstrap_core::admit_lineage_manifest(&lineage).map_err(|error| {
        RunError::Internal(format!("StageX lineage manifest {} is invalid: {error}", path.display()))
    })?;
    let metadata = BootstrapProviderProfileMetadata {
        provider_kind: BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE.to_string(),
        schema_version: "1".to_string(),
    };
    assert!(!lineage.stage_graph.is_empty());
    assert_eq!(metadata.provider_kind, BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE);
    Ok(metadata)
}

fn provider_kind_from_json(value: &serde_json::Value) -> Option<String> {
    value
        .get("provider_kind")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("provider_id").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("provider").and_then(|provider| provider.get("id")).and_then(serde_json::Value::as_str))
        .map(str::to_string)
}

fn provider_schema_from_json(value: &serde_json::Value) -> String {
    value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .map(|version| version.to_string())
        .unwrap_or_else(|| "1".to_string())
}

fn validate_provider_manifest_has_boundary_metadata(value: &serde_json::Value) -> Result<(), RunError> {
    if value.get("reduction").is_none() {
        return Err(RunError::Internal("bootstrap provider manifest missing reduced-provider provenance".to_string()));
    }
    if value.get("normalized_seed_contract").is_none() && value.get("target").is_none() {
        return Err(RunError::Internal(
            "bootstrap provider manifest missing normalized seed contract facts".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn validate_bootstrap_provider_kind(
    mode: BootstrapSourceBundleMode,
    provider_kind: &str,
) -> Result<(), RunError> {
    let expected = mode.expected_provider_kind();
    if provider_kind == expected {
        return Ok(());
    }
    Err(RunError::Internal(format!(
        "bootstrap provider kind mismatch for {}: expected {expected}, got {provider_kind}",
        mode.as_str()
    )))
}
