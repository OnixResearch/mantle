#![forbid(unsafe_code)]

use super::*;

pub fn render_json(value: &impl Serialize) -> Result<String, RunError> {
    serde_json::to_string_pretty(value)
        .map_err(|err| RunError::Internal(format!("serializing source bundle report: {err}")))
}

#[derive(Debug, Clone, Copy)]
pub struct SourceCliContext<'a> {
    pub state_dir: &'a Path,
    pub output_dir: &'a Path,
    pub backend: crunch_store::StoreBackend,
    pub store_prefix: &'a str,
    pub is_json_output: bool,
}

impl<'a> SourceCliContext<'a> {
    pub const fn new(
        state_dir: &'a Path,
        output_dir: &'a Path,
        backend: crunch_store::StoreBackend,
        store_prefix: &'a str,
        is_json_output: bool,
    ) -> Self {
        Self {
            state_dir,
            output_dir,
            backend,
            store_prefix,
            is_json_output,
        }
    }
}

struct SourceBundleCommandRunner<'a, P: SourceBundleEffectPort> {
    context: &'a SourceBundleCliContext<'a>,
    plan: &'a mantle_application_contract::EffectPlan,
    port: &'a mut P,
}

struct SourcePortFailure<'a> {
    effect_id: &'a str,
    kind: mantle_application_contract::EffectKind,
    usage: mantle_application_contract::EffectMeasure,
    code: &'a str,
}

struct HydrateSelfBuildCliRequest<'a> {
    from: &'a Path,
    expected_manifest_blake3: &'a str,
    checkout: &'a Path,
    lock_vendor_output: Option<&'a Path>,
    parent_drv_path: Option<&'a str>,
    canonical_plan_digest: Option<&'a str>,
}

pub fn cmd_source(action: crate::SourceAction, cli: SourceCliContext<'_>) -> Result<(), RunError> {
    let trusted_input = match &action {
        crate::SourceAction::Bundle {
            action:
                crate::SourceBundleAction::ImportStorePath {
                    trusted_public_keys, ..
                }
                | crate::SourceBundleAction::Preflight {
                    trusted_public_keys, ..
                },
        } => trusted_public_keys.as_slice(),
        _ => &[],
    };
    let parsed_trusted = crate::trusted_keys::parse_trusted_public_keys(trusted_input)?.unwrap_or_default();
    let context = SourceBundleCliContext {
        state_dir: cli.state_dir,
        store_prefix: cli.store_prefix,
        is_json_output: cli.is_json_output,
        store_trust: Some(SourceStoreTrust {
            output_dir: cli.output_dir,
            backend: cli.backend,
            trusted_keys: &parsed_trusted,
        }),
    };
    match action {
        crate::SourceAction::Bundle { action } => cmd_source_bundle(action, &context),
    }
}

struct BootstrapProfileCliInput {
    mode: String,
    provider_archive: PathBuf,
    provider_manifest: PathBuf,
    bootstrap_sources: Vec<PathBuf>,
    stagex_source_bundle: Option<PathBuf>,
    mantle_source: Option<PathBuf>,
    vendor_deps: Option<PathBuf>,
    toolchain_source_root: Option<PathBuf>,
    lock_vendor_producer: Option<PathBuf>,
    lock_vendor_selected_table: Option<PathBuf>,
    lock_vendor_output: Option<PathBuf>,
    lock_vendor_parent_drv_path: Option<String>,
    lock_vendor_plan_digest: Option<String>,
    excluded_vendor_deps: Option<PathBuf>,
    proof_inputs: Vec<PathBuf>,
    include_bundles: Vec<PathBuf>,
    to: Option<PathBuf>,
    preflight: bool,
}

fn parse_lock_vendor_profile_inputs(
    input: &mut BootstrapProfileCliInput,
) -> Result<Option<LockVendorProfileInputs>, RunError> {
    match (
        input.lock_vendor_producer.take(),
        input.lock_vendor_selected_table.take(),
        input.lock_vendor_output.take(),
        input.excluded_vendor_deps.take(),
        input.lock_vendor_parent_drv_path.take(),
        input.lock_vendor_plan_digest.take(),
    ) {
        (None, None, None, None, None, None) => Ok(None),
        (
            Some(producer),
            Some(selected_table),
            Some(output),
            Some(excluded_vendor),
            Some(parent_drv_path),
            Some(canonical_plan_digest),
        ) => Ok(Some(LockVendorProfileInputs {
            producer,
            selected_table,
            output,
            excluded_vendor,
            parent_drv_path,
            canonical_plan_digest,
        })),
        _ => Err(RunError::Internal(
            "lock-vendor profile requires --lock-vendor-producer, --lock-vendor-selected-table, --lock-vendor-output, --excluded-vendor-deps, --lock-vendor-parent-drv-path and --lock-vendor-plan-digest together"
                .to_string(),
        )),
    }
}

fn cmd_bootstrap_profile(
    mut input: BootstrapProfileCliInput,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let mode = BootstrapSourceBundleMode::parse(&input.mode)?;
    let lock_vendor = parse_lock_vendor_profile_inputs(&mut input)?;
    let supplemental_records = runner.port.supplementary(&input.include_bundles, false)?;
    let profile_input = BootstrapSourceBundleProfileInput {
        mode,
        provider_archive: input.provider_archive,
        provider_manifest: input.provider_manifest,
        bootstrap_sources: input.bootstrap_sources,
        stagex_source_bundle: input.stagex_source_bundle,
        mantle_source: input.mantle_source,
        vendor_deps: input.vendor_deps,
        toolchain_source_root: input.toolchain_source_root,
        proof_inputs: input.proof_inputs,
        supplemental_records,
        lock_vendor,
    };
    let manifest = runner.port.bootstrap(&profile_input, runner.context.store_prefix)?;
    let (observations, preflight) =
        observe_bootstrap_profile_effects(&manifest, input.to.as_deref(), input.preflight, runner)?;
    let is_ready = preflight.as_ref().is_none_or(source_offline_preflight_is_ready);
    let terminal = classify_source_plan(runner.plan, &observations, (!is_ready).then_some(RunError::Reported(1)));
    if !matches!(&terminal, Ok(()) | Err(RunError::Reported(1))) {
        return terminal;
    }
    if let Some(report) = preflight {
        if runner.context.is_json_output {
            println!("{}", runner.port.render(&report)?);
        } else {
            print_offline_preflight_report(&report, false)?;
        }
        return terminal;
    }
    let report = bootstrap_source_bundle_profile_report(&manifest, mode)?;
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
    } else {
        print_bootstrap_profile_report(&report, false)?;
    }
    terminal
}

fn observe_bootstrap_profile_effects(
    manifest: &SourceBundleManifest,
    published_path: Option<&Path>,
    is_running_preflight: bool,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(Vec<mantle_application_contract::Observation>, Option<SourceOfflinePreflightReport>), RunError> {
    let mut observations = vec![source_manifest_observation(manifest, None)?];
    if let Some(path) = published_path {
        runner.port.publish(path, manifest, true)?;
        let bytes = runner.port.published_bytes(path)?;
        observations.push(source_observation(
            "source-publication",
            mantle_application_contract::EffectKind::WriteFiles,
            Some("source-bundle"),
            mantle_application_contract::EffectMeasure::Bytes(bytes),
            None,
        ));
    }
    let preflight = if is_running_preflight {
        let report =
            runner
                .port
                .preflight_manifest(manifest, runner.context.state_dir, runner.context.store_trust.as_ref())?;
        let is_ready = source_offline_preflight_is_ready(&report);
        observations.push(source_observation(
            "source-state",
            mantle_application_contract::EffectKind::ReadFiles,
            is_ready.then_some("source-state"),
            mantle_application_contract::EffectMeasure::Items(
                report
                    .record_count
                    .saturating_sub(checked_u32(report.missing_records.len(), "missing source records")?),
            ),
            (!is_ready).then_some(SOURCE_PREFLIGHT_NOT_READY_CODE),
        ));
        Some(report)
    } else {
        None
    };
    if let Some(path) = published_path {
        let bytes = runner.port.confirm_bundle(path, manifest).map_err(|error| {
            classified_source_port_failure(
                runner.plan,
                &observations,
                SourcePortFailure {
                    effect_id: "source-readback",
                    kind: mantle_application_contract::EffectKind::ReadFiles,
                    usage: mantle_application_contract::EffectMeasure::Bytes(0),
                    code: "source-bundle-readback-mismatch",
                },
                error,
            )
        })?;
        observations.push(source_observation(
            "source-readback",
            mantle_application_contract::EffectKind::ReadFiles,
            Some("source-bundle"),
            mantle_application_contract::EffectMeasure::Bytes(bytes),
            None,
        ));
    }
    Ok((observations, preflight))
}

type ProfileRecordRefresh = fn(
    SourceBundleManifest,
    SourceRecord,
    Vec<SourceRecord>,
) -> Result<(SourceBundleManifest, MantleSourceRefreshReport), RunError>;

fn cmd_refresh_mantle_source(
    from: &Path,
    mantle_source: &Path,
    include_bundles: &[PathBuf],
    to: &Path,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    cmd_refresh_profile_record(
        RefreshProfileRecordRequest {
            from,
            replacement_path: mantle_source,
            profile: SourceRecordRefreshProfile {
                kind: SourceRecordKind::LocalPath,
                class: BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE,
                planner: plan_source_built_mantle_source_refresh,
            },
            include_bundles,
            to,
            context: runner.context,
            plan: runner.plan,
        },
        runner.port,
    )
}

fn cmd_refresh_vendor_inputs(
    from: &Path,
    vendor_inputs: &Path,
    include_bundles: &[PathBuf],
    to: &Path,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    cmd_refresh_profile_record(
        RefreshProfileRecordRequest {
            from,
            replacement_path: vendor_inputs,
            profile: SourceRecordRefreshProfile {
                kind: SourceRecordKind::PackageMirror,
                class: BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
                planner: plan_source_built_vendor_inputs_refresh,
            },
            include_bundles,
            to,
            context: runner.context,
            plan: runner.plan,
        },
        runner.port,
    )
}

struct SourceRecordRefreshProfile {
    kind: SourceRecordKind,
    class: &'static str,
    planner: ProfileRecordRefresh,
}

struct RefreshProfileRecordRequest<'a> {
    from: &'a Path,
    replacement_path: &'a Path,
    profile: SourceRecordRefreshProfile,
    include_bundles: &'a [PathBuf],
    to: &'a Path,
    context: &'a SourceBundleCliContext<'a>,
    plan: &'a mantle_application_contract::EffectPlan,
}

fn cmd_refresh_profile_record(
    request: RefreshProfileRecordRequest<'_>,
    port: &mut impl SourceBundleEffectPort,
) -> Result<(), RunError> {
    let RefreshProfileRecordRequest {
        from,
        replacement_path,
        profile,
        include_bundles,
        to,
        context,
        plan,
    } = request;
    if from == to {
        return Err(RunError::Internal("source-built profile refresh input and output paths must differ".to_string()));
    }
    let (manifest, input_bytes, source_records_dir) = port.read_with_records_dir(from)?;
    let input = source_manifest_observation(&manifest, Some(input_bytes))?;
    let original = require_single_profile_record(&manifest, profile.class)?;
    let replacement = port.refreshed_record(
        replacement_path,
        profile.kind.clone(),
        &original.identity,
        profile.class,
        &manifest.store_prefix,
    )?;
    let supplemental_records = port.supplementary(include_bundles, true)?;
    let (refreshed, report) = (profile.planner)(manifest, replacement, supplemental_records)?;
    let target_records_dir = source_records_dir.unwrap_or_else(|| {
        let parent = to.parent().filter(|candidate| !candidate.as_os_str().is_empty()).unwrap_or(Path::new("."));
        parent.join(SHARED_SOURCE_RECORDS_DIR_NAME)
    });
    let write_stats = port.publish_shared(to, &target_records_dir, &refreshed, false)?;
    let bytes = write_stats.bytes_written.max(port.published_bytes(to)?);
    let published = source_observation(
        "source-publication",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(bytes),
        None,
    );
    let readback_bytes = port.confirm_bundle(to, &refreshed).map_err(|error| {
        classified_source_port_failure(
            plan,
            &[input.clone(), published.clone()],
            SourcePortFailure {
                effect_id: "source-readback",
                kind: mantle_application_contract::EffectKind::ReadFiles,
                usage: mantle_application_contract::EffectMeasure::Bytes(0),
                code: "source-bundle-readback-mismatch",
            },
            error,
        )
    })?;
    let readback = source_observation(
        "source-readback",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(readback_bytes),
        None,
    );
    classify_source_plan(plan, &[input, published, readback], None)?;
    if context.is_json_output {
        println!("{}", port.render(&report)?);
        return Ok(());
    }
    print_mantle_source_refresh_report(&report, false)
}

pub(super) fn read_refresh_supplemental_bundle_records(paths: &[PathBuf]) -> Result<Vec<SourceRecord>, RunError> {
    let mut records = Vec::new();
    for path in paths {
        let manifest = read_source_bundle(path)?;
        records
            .try_reserve(manifest.records.len())
            .map_err(|error| RunError::Internal(format!("reserving refresh source records: {error}")))?;
        for record in manifest.records {
            if record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY) {
                return Err(RunError::Internal(format!(
                    "refresh bundle {} contains classified authority '{}'",
                    path.display(),
                    record.identity
                )));
            }
            if source_record_is_fetcher_input(&record) {
                records.push(record);
            }
        }
    }
    merge_identical_source_records(records)
}

pub(super) fn read_supplemental_bundle_records(paths: &[PathBuf]) -> Result<Vec<SourceRecord>, RunError> {
    let mut records = Vec::new();
    for path in paths {
        let manifest = read_source_bundle(path)?;
        records
            .try_reserve(manifest.records.len())
            .map_err(|error| RunError::Internal(format!("reserving supplemental source records: {error}")))?;
        records.extend(manifest.records.into_iter().filter(source_record_is_fetcher_input));
    }
    merge_identical_source_records(records)
}

pub(super) fn merge_identical_source_records(records: Vec<SourceRecord>) -> Result<Vec<SourceRecord>, RunError> {
    let mut records_by_identity = BTreeMap::new();
    for record in records {
        if let Some(existing) = records_by_identity.get(&record.identity) {
            if existing != &record {
                return Err(RunError::Internal(format!(
                    "supplemental source identity '{}' has conflicting records",
                    record.identity
                )));
            }
            continue;
        }
        if records_by_identity.len() >= MAX_SOURCE_RECORDS {
            return Err(RunError::Internal(format!("supplemental source record count exceeds {MAX_SOURCE_RECORDS}")));
        }
        records_by_identity.insert(record.identity.clone(), record);
    }
    let merged = records_by_identity.into_values().collect::<Vec<_>>();
    assert!(merged.len() <= MAX_SOURCE_RECORDS);
    debug_assert!(merged.windows(2).all(|pair| pair[0].identity < pair[1].identity));
    Ok(merged)
}

// r[impl application_architecture.effect_observation_boundary]
/// Admit all phases from the CLI declaration, before any source read or write.
fn source_action_declaration(
    action: &crate::SourceBundleAction,
) -> (mantle_application_contract::SourceBundleEffectAction, usize) {
    use mantle_application_contract::SourceBundleEffectAction as Action;
    match action {
        crate::SourceBundleAction::Plan {
            sources,
            build_roots,
            import_paths,
        } => (Action::Plan, sources.len().saturating_add(build_roots.len()).saturating_add(import_paths.len())),

        crate::SourceBundleAction::Export {
            sources,
            build_roots,
            import_paths,
            cached_fetches,
            fetch_missing,
            ..
        } => (
            Action::Export {
                fetch_missing: *fetch_missing,
            },
            sources
                .len()
                .saturating_add(build_roots.len())
                .saturating_add(import_paths.len())
                .saturating_add(cached_fetches.len()),
        ),
        crate::SourceBundleAction::BootstrapProfile(args) => (
            Action::BootstrapProfile {
                publish: args.to.is_some(),
                preflight: args.preflight,
            },
            2usize
                .saturating_add(args.bootstrap_sources.len())
                .saturating_add(args.proof_inputs.len())
                .saturating_add(args.include_bundles.len())
                .saturating_add(
                    [
                        &args.stagex_source_bundle,
                        &args.mantle_source,
                        &args.vendor_deps,
                        &args.toolchain_source_root,
                        &args.lock_vendor_producer,
                        &args.lock_vendor_selected_table,
                        &args.lock_vendor_output,
                        &args.excluded_vendor_deps,
                    ]
                    .iter()
                    .filter(|path| path.is_some())
                    .count(),
                ),
        ),
        crate::SourceBundleAction::RefreshMantleSource { include_bundles, .. }
        | crate::SourceBundleAction::RefreshVendorInputs { include_bundles, .. } => {
            (Action::Refresh, 2usize.saturating_add(include_bundles.len()))
        }
        crate::SourceBundleAction::List { .. } => (Action::List, 1),
        crate::SourceBundleAction::Import { pin, .. } => (Action::Import { pin: *pin }, 1),
        crate::SourceBundleAction::ImportStorePath { pin, .. } => (Action::Import { pin: *pin }, 2),
        crate::SourceBundleAction::HydrateSelfBuild { lock_vendor_output, .. } => {
            (Action::Hydrate, 1 + usize::from(lock_vendor_output.is_some()))
        }
        crate::SourceBundleAction::Verify { imported, .. } => (Action::Verify { imported: *imported }, 1),
        crate::SourceBundleAction::Preflight {
            build_roots,
            import_paths,
            ..
        } => (Action::Preflight, build_roots.len().saturating_add(import_paths.len())),
    }
}

fn source_cli_effect_plan(
    action: &crate::SourceBundleAction,
) -> Result<mantle_application_contract::EffectPlan, RunError> {
    let (operation, declared_count) = source_action_declaration(action);
    let declared_input_count = u32::try_from(declared_count)
        .map_err(|_| RunError::Internal("source effect declared input count exceeds u32".to_string()))?;
    mantle_application_contract::plan_source_bundle_effects(mantle_application_contract::SourceBundleEffectRequest {
        action: operation,
        declared_input_count,
    })
    .map_err(|blocker| match blocker {
        mantle_application_contract::SourceProvenanceBlocker::Domain(domain) => {
            RunError::Internal(format!("source effect plan {}: {}", domain.code, domain.message))
        }
        other => RunError::Internal(format!("source effect plan blocked: {other:?}")),
    })
}

fn source_observation(
    effect_id: &str,
    kind: mantle_application_contract::EffectKind,
    output: Option<&str>,
    usage: mantle_application_contract::EffectMeasure,
    failure_code: Option<&str>,
) -> mantle_application_contract::Observation {
    mantle_application_contract::Observation {
        effect_id: mantle_application_contract::EffectId(effect_id.to_string()),
        kind,
        status: if failure_code.is_some() {
            mantle_application_contract::ObservationStatus::Failed
        } else {
            mantle_application_contract::ObservationStatus::Succeeded
        },
        output: match output {
            Some(identity) => mantle_application_contract::EffectOutput::Identity(identity.to_string()),
            None => mantle_application_contract::EffectOutput::None,
        },
        usage,
        diagnostics_code: failure_code.map(str::to_string),
    }
}

fn source_manifest_observation(
    manifest: &SourceBundleManifest,
    read_bytes: Option<u64>,
) -> Result<mantle_application_contract::Observation, RunError> {
    let observed_bytes = if let Some(bytes) = read_bytes {
        bytes
    } else {
        manifest.records.iter().try_fold(0u64, |sum, record| {
            sum.checked_add(record.payload_bytes)
                .ok_or_else(|| RunError::Internal("source manifest observed payload bytes overflow".to_string()))
        })?
    };
    Ok(source_observation(
        "source-input",
        mantle_application_contract::EffectKind::ReadFiles,
        Some(&manifest.format),
        mantle_application_contract::EffectMeasure::Bytes(observed_bytes),
        None,
    ))
}

fn classify_source_plan(
    plan: &mantle_application_contract::EffectPlan,
    observations: &[mantle_application_contract::Observation],
    recorded_failure: Option<RunError>,
) -> Result<(), RunError> {
    match mantle_application_contract::classify_observations(plan, observations) {
        mantle_application_contract::ApplicationOutcome::Completed if recorded_failure.is_none() => Ok(()),
        mantle_application_contract::ApplicationOutcome::Failed { .. } => Err(recorded_failure.unwrap_or_else(|| {
            RunError::Internal("source effect failed without a recorded adapter failure".to_string())
        })),
        other => Err(RunError::Internal(format!("source effect observations contradict plan: {other:?}"))),
    }
}

/// A failed adapter observation can end a partial plan, but must never be
/// translated into successful evidence. Preserve the adapter's CLI diagnostic.
fn classified_source_port_failure(
    plan: &mantle_application_contract::EffectPlan,
    prior: &[mantle_application_contract::Observation],
    failure: SourcePortFailure<'_>,
    error: RunError,
) -> RunError {
    let mut observed = Vec::with_capacity(prior.len().saturating_add(1));
    observed.extend_from_slice(prior);
    observed.push(source_observation(failure.effect_id, failure.kind, None, failure.usage, Some(failure.code)));
    match mantle_application_contract::classify_observations(plan, &observed) {
        mantle_application_contract::ApplicationOutcome::Completed => {
            RunError::Internal(format!("source {} adapter failure classified as success", failure.effect_id))
        }
        _ => error,
    }
}

fn dispatch_bootstrap_profile_action(
    action: crate::SourceBundleAction,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let crate::SourceBundleAction::BootstrapProfile(args) = action else {
        return Err(RunError::Internal("expected bootstrap-profile source bundle action".to_string()));
    };
    cmd_bootstrap_profile(
        BootstrapProfileCliInput {
            mode: args.mode,
            provider_archive: args.provider_archive,
            provider_manifest: args.provider_manifest,
            bootstrap_sources: args.bootstrap_sources,
            stagex_source_bundle: args.stagex_source_bundle,
            mantle_source: args.mantle_source,
            vendor_deps: args.vendor_deps,
            toolchain_source_root: args.toolchain_source_root,
            lock_vendor_producer: args.lock_vendor_producer,
            lock_vendor_selected_table: args.lock_vendor_selected_table,
            lock_vendor_output: args.lock_vendor_output,
            lock_vendor_parent_drv_path: args.lock_vendor_parent_drv_path,
            lock_vendor_plan_digest: args.lock_vendor_plan_digest,
            excluded_vendor_deps: args.excluded_vendor_deps,
            proof_inputs: args.proof_inputs,
            include_bundles: args.include_bundles,
            to: args.to,
            preflight: args.preflight,
        },
        runner,
    )
}

fn dispatch_export_action(
    action: crate::SourceBundleAction,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let crate::SourceBundleAction::Export {
        sources,
        build_roots,
        import_paths,
        cached_fetches,
        to,
        fetch_missing,
    } = action
    else {
        return Err(RunError::Internal("expected export source bundle action".to_string()));
    };
    let request = SourceBundleExportRequest {
        sources: &sources,
        roots: &build_roots,
        imports: &import_paths,
        cached_fetches: &cached_fetches,
        is_fetching_missing: fetch_missing,
    };
    cmd_export_source_bundle(&request, &to, runner)
}

fn dispatch_hydrate_self_build_action(
    action: crate::SourceBundleAction,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let crate::SourceBundleAction::HydrateSelfBuild {
        from,
        expected_manifest_blake3,
        checkout,
        lock_vendor_output,
        lock_vendor_parent_drv_path,
        lock_vendor_plan_digest,
    } = action
    else {
        return Err(RunError::Internal("expected hydrate-self-build source bundle action".to_string()));
    };
    cmd_hydrate_self_build_source_bundle(
        HydrateSelfBuildCliRequest {
            from: &from,
            expected_manifest_blake3: &expected_manifest_blake3,
            checkout: &checkout,
            lock_vendor_output: lock_vendor_output.as_deref(),
            parent_drv_path: lock_vendor_parent_drv_path.as_deref(),
            canonical_plan_digest: lock_vendor_plan_digest.as_deref(),
        },
        runner,
    )
}

fn cmd_source_bundle(action: crate::SourceBundleAction, context: &SourceBundleCliContext<'_>) -> Result<(), RunError> {
    let plan = source_cli_effect_plan(&action)?;
    let mut port = SourceBundleFilePort;
    let mut runner = SourceBundleCommandRunner {
        context,
        plan: &plan,
        port: &mut port,
    };
    match action {
        crate::SourceBundleAction::Plan {
            sources,
            build_roots,
            import_paths,
        } => cmd_plan_source_bundle(&sources, &build_roots, &import_paths, &mut runner),
        action @ crate::SourceBundleAction::Export { .. } => dispatch_export_action(action, &mut runner),
        action @ crate::SourceBundleAction::HydrateSelfBuild { .. } => {
            dispatch_hydrate_self_build_action(action, &mut runner)
        }
        action @ crate::SourceBundleAction::BootstrapProfile(_) => {
            dispatch_bootstrap_profile_action(action, &mut runner)
        }
        crate::SourceBundleAction::RefreshMantleSource {
            from,
            mantle_source,
            include_bundles,
            to,
        } => cmd_refresh_mantle_source(&from, &mantle_source, &include_bundles, &to, &mut runner),
        crate::SourceBundleAction::RefreshVendorInputs {
            from,
            vendor_inputs,
            include_bundles,
            to,
        } => cmd_refresh_vendor_inputs(&from, &vendor_inputs, &include_bundles, &to, &mut runner),
        crate::SourceBundleAction::List { from } => cmd_list_source_bundle(&from, &mut runner),
        crate::SourceBundleAction::Import { from, pin } => cmd_import_source_bundle(&from, pin, &mut runner),
        crate::SourceBundleAction::ImportStorePath {
            logical, physical, pin, ..
        } => cmd_import_signed_store_path(&logical, &physical, pin, &mut runner),
        crate::SourceBundleAction::Verify { from, imported } => cmd_verify_source_bundle(&from, imported, &mut runner),
        crate::SourceBundleAction::Preflight {
            build_roots,
            import_paths,
            ..
        } => cmd_preflight_source_bundle(&build_roots, &import_paths, &mut runner),
    }
}

fn cmd_plan_source_bundle(
    sources: &[String],
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let manifest = runner.port.capture(sources, build_roots, import_paths, runner.context.store_prefix)?;
    let observation = source_manifest_observation(&manifest, None)?;
    let report = plan_report(&manifest)?;
    classify_source_plan(runner.plan, &[observation], None)?;
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
        return Ok(());
    }
    print_plan_report(&report, false)
}

fn cmd_export_source_bundle(
    request: &SourceBundleExportRequest<'_>,
    to: &Path,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let (manifest, fetch_calls) = runner.port.export(request, runner.context)?;
    let mut observations = Vec::with_capacity(runner.plan.effects.len());
    observations.push(source_manifest_observation(&manifest, None)?);
    if request.is_fetching_missing {
        observations.push(source_observation(
            "source-connected-fetch",
            mantle_application_contract::EffectKind::UseNetwork,
            None,
            mantle_application_contract::EffectMeasure::Calls(fetch_calls),
            None,
        ));
    }
    runner.port.publish(to, &manifest, true)?;
    let written_bytes = runner.port.published_bytes(to)?;
    observations.push(source_observation(
        "source-publication",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(written_bytes),
        None,
    ));
    let readback_bytes = runner.port.confirm_bundle(to, &manifest).map_err(|error| {
        classified_source_port_failure(
            runner.plan,
            &observations,
            SourcePortFailure {
                effect_id: "source-readback",
                kind: mantle_application_contract::EffectKind::ReadFiles,
                usage: mantle_application_contract::EffectMeasure::Bytes(0),
                code: "source-bundle-readback-mismatch",
            },
            error,
        )
    })?;
    observations.push(source_observation(
        "source-readback",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-bundle"),
        mantle_application_contract::EffectMeasure::Bytes(readback_bytes),
        None,
    ));
    let report = plan_report(&manifest)?;
    classify_source_plan(runner.plan, &observations, None)?;
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
        return Ok(());
    }
    print_plan_report(&report, false)
}

fn cmd_list_source_bundle(
    from: &Path,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = runner.port.read(from)?;
    let observation = source_manifest_observation(&manifest, Some(input_bytes))?;
    let report = list_source_bundle(&manifest)?;
    classify_source_plan(runner.plan, &[observation], None)?;
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
        return Ok(());
    }
    print_plan_report(&report, false)
}

fn cmd_import_source_bundle(
    from: &Path,
    pin: bool,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = runner.port.read(from)?;
    if manifest.records.iter().any(|record| record.store_path_attestation.is_some()) {
        return Err(RunError::Internal(
            "attested store roots require import-store-path with explicit trusted public keys and physical output"
                .to_string(),
        ));
    }
    import_verified_source_manifest(&manifest, input_bytes, pin, runner)
}

fn cmd_import_signed_store_path(
    logical: &str,
    physical: &Path,
    pin: bool,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let trust =
        runner.context.store_trust.as_ref().ok_or_else(|| {
            RunError::Internal("signed store path requires explicit trusted store authority".to_string())
        })?;
    let expected_physical = offline_cache_physical_path(logical, trust.output_dir, runner.context.store_prefix)?;
    if physical != expected_physical {
        return Err(RunError::Internal(format!(
            "signed store path physical location must be {}",
            expected_physical.display()
        )));
    }
    let attestation = verify_signed_store_root(logical, runner.context.state_dir, runner.context.store_prefix, trust)?;
    let mut record = store_path_source_record(StorePathSourceRequest {
        source_path: logical,
        store_prefix: runner.context.store_prefix,
    })?;
    record.content_blake3 = digest_attested_store_path_record(&record.kind, &record.metadata, &attestation)?;
    record.store_path_attestation = Some(attestation.clone());
    let manifest = assemble_source_bundle(vec![record], runner.context.store_prefix)?;
    import_verified_source_manifest(&manifest, attestation.nar_size, pin, runner)
}

fn import_verified_source_manifest(
    manifest: &SourceBundleManifest,
    input_bytes: u64,
    pin: bool,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let input_observation = source_manifest_observation(manifest, Some(input_bytes))?;
    let report = runner.port.import(manifest, runner.context.state_dir, pin)?;
    let accounted = validated_import_accounting(&report)?;
    let publication = source_observation(
        "source-publication",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("source-state"),
        mantle_application_contract::EffectMeasure::Items(accounted),
        None,
    );
    let recorded = runner.port.confirm_state(manifest, runner.context.state_dir, pin).map_err(|error| {
        classified_source_port_failure(
            runner.plan,
            &[input_observation.clone(), publication.clone()],
            SourcePortFailure {
                effect_id: "source-state",
                kind: mantle_application_contract::EffectKind::ReadFiles,
                usage: mantle_application_contract::EffectMeasure::Items(0),
                code: "source-bundle-import-incomplete",
            },
            error,
        )
    })?;
    let readback = source_observation(
        "source-state",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-state"),
        mantle_application_contract::EffectMeasure::Items(recorded),
        None,
    );
    classify_source_plan(runner.plan, &[input_observation, publication, readback], None)?;
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
        return Ok(());
    }
    print_import_report(&report, false)
}

pub(super) fn validated_import_accounting(report: &SourceBundleImportReport) -> Result<u32, RunError> {
    let declared_records = u32::try_from(report.records.len())
        .map_err(|_| RunError::Internal("source bundle declares more records than u32".to_string()))?;
    let accounted_records = report.imported_count.saturating_add(report.skipped_present_count);
    if accounted_records != declared_records {
        return Err(RunError::Internal(format!(
            "source bundle import accounted for {accounted_records} of {declared_records} declared records"
        )));
    }
    Ok(accounted_records)
}

/// Diagnostic code reported when a preflight is not ready.
const SOURCE_PREFLIGHT_NOT_READY_CODE: &str = "source-preflight-not-ready";

fn execute_self_build_hydration(
    manifest: &SourceBundleManifest,
    request: &HydrateSelfBuildCliRequest<'_>,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<SelfBuildHydrationReport, RunError> {
    let is_lock_vendor_manifest = manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
    });
    if !is_lock_vendor_manifest {
        if request.lock_vendor_output.is_some()
            || request.parent_drv_path.is_some()
            || request.canonical_plan_digest.is_some()
        {
            return Err(RunError::Internal(
                "lock-vendor hydration flags require a lock-vendor profile manifest".to_string(),
            ));
        }
        return runner.port.hydrate(
            manifest,
            request.expected_manifest_blake3,
            request.checkout,
            runner.context.state_dir,
        );
    }
    let producer_output = request.lock_vendor_output.ok_or_else(|| {
        RunError::Internal(
            "lock-vendor hydration requires --lock-vendor-output (the separately realized producer output)".to_string(),
        )
    })?;
    let (Some(parent_drv_path), Some(canonical_plan_digest)) = (request.parent_drv_path, request.canonical_plan_digest)
    else {
        return Err(RunError::Internal(
            "lock-vendor hydration requires --lock-vendor-parent-drv-path and --lock-vendor-plan-digest".to_string(),
        ));
    };
    runner.port.hydrate_lock_vendor(LockVendorHydrationRequest {
        manifest,
        expected_manifest_blake3: request.expected_manifest_blake3,
        checkout: request.checkout,
        state_dir: runner.context.state_dir,
        producer_output,
        parent_drv_path,
        canonical_plan_digest,
    })
}

fn cmd_hydrate_self_build_source_bundle(
    request: HydrateSelfBuildCliRequest<'_>,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = runner.port.read(request.from)?;
    let input = source_manifest_observation(&manifest, Some(input_bytes))?;
    let report = execute_self_build_hydration(&manifest, &request, runner)?;
    let vendor_bytes = runner.port.confirm_vendor(&manifest, request.checkout).map_err(|error| {
        classified_source_port_failure(
            runner.plan,
            std::slice::from_ref(&input),
            SourcePortFailure {
                effect_id: "source-vendor-hydration",
                kind: mantle_application_contract::EffectKind::WriteFiles,
                usage: mantle_application_contract::EffectMeasure::Bytes(0),
                code: "source-bundle-hydration-incomplete",
            },
            error,
        )
    })?;
    let vendor = source_observation(
        "source-vendor-hydration",
        mantle_application_contract::EffectKind::WriteFiles,
        Some("vendor-deps"),
        mantle_application_contract::EffectMeasure::Bytes(vendor_bytes),
        None,
    );
    let recorded = runner.port.confirm_state(&manifest, runner.context.state_dir, true).map_err(|error| {
        classified_source_port_failure(
            runner.plan,
            &[input.clone(), vendor.clone()],
            SourcePortFailure {
                effect_id: "source-state",
                kind: mantle_application_contract::EffectKind::ReadFiles,
                usage: mantle_application_contract::EffectMeasure::Items(0),
                code: "source-bundle-hydration-incomplete",
            },
            error,
        )
    })?;
    let state = source_observation(
        "source-state",
        mantle_application_contract::EffectKind::ReadFiles,
        Some("source-state"),
        mantle_application_contract::EffectMeasure::Items(recorded),
        None,
    );
    classify_source_plan(runner.plan, &[input, vendor, state], None)?;
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
        return Ok(());
    }
    print_self_build_hydration_report(&report, false)
}

fn cmd_verify_source_bundle(
    from: &Path,
    imported: bool,
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let (manifest, input_bytes) = runner.port.read(from)?;
    let input = source_manifest_observation(&manifest, Some(input_bytes))?;
    let report = if imported {
        runner.port.verify_state(&manifest, runner.context.state_dir)?
    } else {
        SourceBundleVerifyReport {
            manifest_blake3: manifest.manifest_blake3.clone(),
            ready_class: SourceReadiness::Ready,
            missing_records: Vec::new(),
            stale_records: Vec::new(),
            unsupported_records: Vec::new(),
            untrusted_records: Vec::new(),
            non_claim: SOURCE_BUNDLE_NON_CLAIM,
        }
    };
    let mut observations = vec![input];
    if imported {
        // Missing or stale state is readiness, not an exit failure.
        let present = manifest.records.len().saturating_sub(report.missing_records.len());
        observations.push(source_observation(
            "source-state",
            mantle_application_contract::EffectKind::ReadFiles,
            Some("source-state"),
            mantle_application_contract::EffectMeasure::Items(checked_u32(present, "observed source state")?),
            None,
        ));
    }
    classify_source_plan(runner.plan, &observations, None)?;
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
        return Ok(());
    }
    print_verify_report(&report, false)
}

fn cmd_preflight_source_bundle(
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    runner: &mut SourceBundleCommandRunner<'_, impl SourceBundleEffectPort>,
) -> Result<(), RunError> {
    let report = runner.port.preflight_roots(build_roots, import_paths, runner.context)?;
    let observed_bytes = report.records.iter().try_fold(0u64, |sum, record| {
        sum.checked_add(record.payload_bytes)
            .ok_or_else(|| RunError::Internal("preflight observed payload bytes overflow".to_string()))
    })?;
    let read = source_observation(
        "source-input",
        mantle_application_contract::EffectKind::ReadFiles,
        Some(report.format),
        mantle_application_contract::EffectMeasure::Bytes(observed_bytes),
        None,
    );
    let is_ready = source_offline_preflight_is_ready(&report);
    let state = source_observation(
        "source-state",
        mantle_application_contract::EffectKind::ReadFiles,
        is_ready.then_some("source-state"),
        mantle_application_contract::EffectMeasure::Items(
            report
                .record_count
                .saturating_sub(checked_u32(report.missing_records.len(), "missing source records")?),
        ),
        (!is_ready).then_some(SOURCE_PREFLIGHT_NOT_READY_CODE),
    );
    let terminal = classify_source_plan(runner.plan, &[read, state], (!is_ready).then_some(RunError::Reported(1)));
    if !matches!(&terminal, Ok(()) | Err(RunError::Reported(1))) {
        return terminal;
    }
    if runner.context.is_json_output {
        println!("{}", runner.port.render(&report)?);
    } else {
        print_offline_preflight_report(&report, false)?;
    }
    terminal
}

pub(super) fn plan_from_cli_inputs(
    sources: &[String],
    build_roots: &[PathBuf],
    import_paths: &[PathBuf],
    store_prefix: &str,
) -> Result<SourceBundleManifest, RunError> {
    let specs = sources.iter().map(|source| parse_source_spec(source)).collect::<Result<Vec<_>, _>>()?;
    if build_roots.is_empty() {
        return plan_source_bundle(&specs, store_prefix);
    }
    let evaluation_paths = crate::build_cmd::build_import_paths(import_paths)?;
    let mut records = canonicalize_source_specs(&specs, store_prefix)?;
    records.extend(collect_build_source_records_from_files(build_roots, &evaluation_paths, store_prefix)?);
    assemble_source_bundle(records, store_prefix)
}

pub(super) fn export_from_cli_inputs(
    request: &SourceBundleExportRequest<'_>,
    store_prefix: &str,
    state_dir: &Path,
) -> Result<(SourceBundleManifest, u32), RunError> {
    let specs = request.sources.iter().map(|source| parse_source_spec(source)).collect::<Result<Vec<_>, _>>()?;
    if request.is_fetching_missing && !request.cached_fetches.is_empty() {
        return Err(RunError::Internal("--cached-fetch cannot be combined with --fetch-missing".to_string()));
    }
    if request.roots.is_empty() {
        if !request.cached_fetches.is_empty() {
            return Err(RunError::Internal(
                "--cached-fetch requires --build-root with pinned fetch records".to_string(),
            ));
        }
        return Ok((plan_source_bundle(&specs, store_prefix)?, 0));
    }
    let evaluation_paths = crate::build_cmd::build_import_paths(request.imports)?;
    let derived_records = collect_build_source_records_from_files(request.roots, &evaluation_paths, store_prefix)?;
    let mut available_sources = read_imported_source_records(state_dir)?;
    let mut records = canonicalize_source_specs(&specs, store_prefix)?;
    let expected = normalize_source_records(derived_records)?;
    apply_cached_fetch_overrides(&expected, request.cached_fetches, &mut available_sources)?;
    let mut fetch_calls = 0;
    if request.is_fetching_missing {
        records.extend(materialize_export_records_with_connected_fetch(
            &expected,
            &available_sources,
            &mut fetch_calls,
        )?);
    } else {
        records.extend(materialize_export_records(&expected, &available_sources)?);
    }
    Ok((assemble_source_bundle(records, store_prefix)?, fetch_calls))
}

fn apply_cached_fetch_overrides(
    expected: &[SourceRecord],
    cached_fetches: &[String],
    available_sources: &mut Vec<SourceRecord>,
) -> Result<(), RunError> {
    if cached_fetches.is_empty() {
        return Ok(());
    }
    let expected_urls = expected
        .iter()
        .filter(|record| record.kind == SourceRecordKind::FixedUrl)
        .filter_map(|record| record.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str))
        .collect::<BTreeSet<_>>();
    let mut cached = BTreeMap::<String, PathBuf>::new();
    for mapping in cached_fetches {
        if cached.len() >= cached_fetches.len() {
            return Err(RunError::Internal("cached fetch mapping set exceeded input count".to_string()));
        }
        let (url, filename) = resolve_cached_fetch_mapping(mapping, &expected_urls)?;
        let parsed =
            Url::parse(url).map_err(|error| RunError::Internal(format!("invalid cached fetch URL {url}: {error}")))?;
        if parsed.scheme() != "https" {
            return Err(RunError::Internal(format!(
                "cached fetch requires a pinned HTTPS URL and an absolute local file: {mapping}"
            )));
        }
        if cached.insert(url.to_string(), PathBuf::from(filename)).is_some() {
            return Err(RunError::Internal(format!("duplicate cached fetch URL: {url}")));
        }
    }
    let mut used_cached = BTreeSet::<String>::new();
    for record in expected {
        let Some(url) = record.metadata.get(RECORD_METADATA_URL_KEY) else {
            continue;
        };
        let Some(path) = cached.get(url) else {
            continue;
        };
        if record.kind != SourceRecordKind::FixedUrl {
            return Err(RunError::Internal(format!(
                "cached fetch URL {url} does not identify a fixed-output URL source"
            )));
        }
        if used_cached.len() >= cached.len() && !used_cached.contains(url) {
            return Err(RunError::Internal("used cached fetch set exceeded declared count".to_string()));
        }
        used_cached.insert(url.clone());
        let materialized = materialize_cached_fetch_record(record, path)?;
        available_sources.retain(|existing| existing.identity != record.identity);
        if available_sources.len() >= MAX_SOURCE_RECORDS {
            return Err(RunError::Internal(format!("available source records exceed {MAX_SOURCE_RECORDS}")));
        }
        available_sources.push(materialized);
    }
    if let Some(unmatched) = cached.keys().find(|url| !used_cached.contains(*url)) {
        return Err(RunError::Internal(format!(
            "cached fetch URL does not match a pinned fixed-output source in --build-root: {unmatched}"
        )));
    }
    Ok(())
}

fn resolve_cached_fetch_mapping<'a>(
    mapping: &'a str,
    expected_urls: &BTreeSet<&str>,
) -> Result<(&'a str, &'a str), RunError> {
    let mut matched = None;
    let mut has_invalid_path = false;
    for (separator, _) in mapping.match_indices('=') {
        let url = &mapping[..separator];
        if !expected_urls.contains(url) {
            continue;
        }
        let filename = &mapping[separator + 1..];
        if filename.is_empty() || !Path::new(filename).is_absolute() {
            has_invalid_path = true;
            continue;
        }
        if matched.is_some() {
            return Err(RunError::Internal(format!("ambiguous --cached-fetch mapping: {mapping}")));
        }
        matched = Some((url, filename));
    }
    matched.ok_or_else(|| {
        if has_invalid_path {
            RunError::Internal(format!(
                "cached fetch requires a pinned HTTPS URL and an absolute local file: {mapping}"
            ))
        } else if !mapping.contains('=') {
            RunError::Internal(format!("invalid --cached-fetch mapping (expected URL=ABSOLUTE_FILE): {mapping}"))
        } else {
            RunError::Internal(format!(
                "cached fetch URL does not match a pinned fixed-output source in --build-root: {mapping}"
            ))
        }
    })
}

pub(super) fn materialize_cached_fetch_record(record: &SourceRecord, path: &Path) -> Result<SourceRecord, RunError> {
    let url = record
        .metadata
        .get(RECORD_METADATA_URL_KEY)
        .ok_or_else(|| RunError::Internal(format!("cached fetch {} is missing its pinned URL", record.identity)))?;
    if record.kind != SourceRecordKind::FixedUrl
        || record.metadata.get(RECORD_METADATA_HASH_MODE_KEY).map(String::as_str) != Some("flat")
    {
        return Err(RunError::Internal(format!("cached fetch URL {url} requires a pinned flat fixed-output URL")));
    }
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| RunError::Internal(format!("reading cached fetch {}: {error}", path.display())))?;
    if !metadata.is_file() {
        return Err(RunError::Internal(format!("cached fetch must be a regular file: {}", path.display())));
    }
    let materialized = materialize_source_record_from_path(record, path, false)?;
    // Hash the captured record, not the caller's path: a changing archive must
    // not be pinned under the immutable upstream URL after capture.
    verify_imported_record_fixed_output(record, &materialized)?;
    Ok(materialized)
}

pub(super) fn collect_build_source_records_from_files(
    build_roots: &[PathBuf],
    resolved_import_paths: &[OsString],
    store_prefix: &str,
) -> Result<Vec<SourceRecord>, RunError> {
    if build_roots.is_empty() || build_roots.len() > MAX_DERIVED_SOURCE_WALK_NODES {
        return Err(RunError::Internal(format!(
            "source bundle build-root count must be within 1..={MAX_DERIVED_SOURCE_WALK_NODES}"
        )));
    }
    let mut walker = DerivationFileSourceWalker::new(resolved_import_paths, store_prefix);
    for build_root in build_roots {
        walker.walk_root_file(build_root)?;
    }
    assert!(walker.visiting.is_empty());
    assert!(walker.records.len() <= MAX_SOURCE_RECORDS);
    Ok(walker.records)
}

impl<'a> DerivationFileSourceWalker<'a> {
    fn new(import_paths: &'a [OsString], store_prefix: &'a str) -> Self {
        assert!(store_prefix.starts_with('/'));
        const { assert!(DERIVATION_FILE_COUNT_MAX > 1) };
        Self {
            import_paths,
            store_prefix,
            records: Vec::new(),
            visiting: BTreeSet::new(),
            completed_outputs: BTreeMap::new(),
            visited_derivation_count: 0,
            resolved_file_count: 0,
        }
    }

    fn walk_root_file(&mut self, root_file: &Path) -> Result<(), RunError> {
        let canonical_root = root_file.canonicalize().map_err(|error| {
            RunError::Internal(format!("canonicalizing source-bundle root {}: {error}", root_file.display()))
        })?;
        let root_dir = canonical_root
            .parent()
            .ok_or_else(|| {
                RunError::Internal(format!("source-bundle root has no parent: {}", canonical_root.display()))
            })?
            .to_path_buf();
        let roots = evaluate_build_root_with_import_paths(&canonical_root, self.import_paths)?;
        for (_, derivation) in roots {
            self.walk_derivation(&root_dir, &canonical_root, &derivation, 0)?;
        }
        assert!(canonical_root.starts_with(&root_dir));
        debug_assert!(self.visiting.is_empty());
        Ok(())
    }

    fn walk_derivation(
        &mut self,
        root_dir: &Path,
        owner_file: &Path,
        derivation: &crunch_glue::CrunchDerivation,
        depth: u32,
    ) -> Result<(), RunError> {
        self.require_depth_and_node_capacity(depth)?;
        if let Some(record) = fixed_fetcher_source_record(derivation)? {
            push_bounded_source_record(&mut self.records, record)?;
        }
        for input in &derivation.inputs {
            self.walk_input(root_dir, owner_file, input, depth.saturating_add(1))?;
        }
        assert!(self.visited_derivation_count <= MAX_DERIVED_SOURCE_WALK_NODES);
        debug_assert!(self.records.len() <= MAX_SOURCE_RECORDS);
        Ok(())
    }

    fn walk_input(
        &mut self,
        root_dir: &Path,
        owner_file: &Path,
        input: &crunch_glue::Input,
        depth: u32,
    ) -> Result<(), RunError> {
        match input {
            crunch_glue::Input::Source(source_path) => {
                let record = store_path_source_record(StorePathSourceRequest {
                    source_path,
                    store_prefix: self.store_prefix,
                })?;
                push_bounded_source_record(&mut self.records, record)
            }
            crunch_glue::Input::DerivationFile(reference) => {
                self.walk_derivation_file(root_dir, owner_file, reference, depth)
            }
            crunch_glue::Input::ResolvedDerivation(reference) => Err(RunError::Internal(format!(
                "source-bundle walk cannot recover sources from resolved derivation {}",
                reference.drv_path
            ))),
            crunch_glue::Input::OutputSelection(output) => {
                self.walk_derivation(root_dir, owner_file, &output.drv, depth)
            }
            crunch_glue::Input::PlanOutput(reference) => {
                self.walk_derivation(root_dir, owner_file, &reference.producer, depth)
            }
            crunch_glue::Input::Derivation(derivation) => self.walk_derivation(root_dir, owner_file, derivation, depth),
        }
    }

    fn walk_derivation_file(
        &mut self,
        root_dir: &Path,
        owner_file: &Path,
        reference: &crunch_glue::DerivationFileRef,
        depth: u32,
    ) -> Result<(), RunError> {
        self.require_file_capacity(depth)?;
        let path = resolve_source_derivation_file(root_dir, owner_file, &reference.path)?;
        if let Some(outputs) = self.completed_outputs.get(&path) {
            return validate_source_derivation_output(&path, reference.output.as_deref(), outputs);
        }
        if !self.visiting.insert(path.clone()) {
            return Err(RunError::Internal(format!(
                "source-bundle derivation-file cycle detected at {}",
                path.display()
            )));
        }
        self.resolved_file_count = self.resolved_file_count.saturating_add(1);
        let roots = evaluate_build_root_with_import_paths(&path, self.import_paths)?;
        if roots.len() != SINGLE_DERIVATION_FILE_ROOT_COUNT {
            return Err(RunError::Internal(format!(
                "source-bundle derivation-file {} must evaluate to exactly one root, observed {}",
                path.display(),
                roots.len()
            )));
        }
        let (_, derivation) = roots.into_iter().next().ok_or_else(|| {
            RunError::Internal(format!("source-bundle derivation-file {} returned no root", path.display()))
        })?;
        let outputs = derivation.outputs.iter().cloned().collect::<BTreeSet<_>>();
        validate_source_derivation_output(&path, reference.output.as_deref(), &outputs)?;
        let result = self.walk_derivation(root_dir, &path, &derivation, depth.saturating_add(1));
        let was_removed = self.visiting.remove(&path);
        assert!(was_removed, "visited source-bundle derivation file must be removed");
        result?;
        self.completed_outputs.insert(path, outputs);
        Ok(())
    }

    fn require_depth_and_node_capacity(&mut self, depth: u32) -> Result<(), RunError> {
        if depth > DERIVATION_FILE_DEPTH_MAX {
            return Err(RunError::Internal(format!(
                "source-bundle derivation depth exceeds {DERIVATION_FILE_DEPTH_MAX}"
            )));
        }
        self.visited_derivation_count = self
            .visited_derivation_count
            .checked_add(1)
            .ok_or_else(|| RunError::Internal("source-bundle derivation count overflow".to_string()))?;
        if self.visited_derivation_count > MAX_DERIVED_SOURCE_WALK_NODES {
            return Err(RunError::Internal(format!(
                "source-bundle derivation walk exceeds {MAX_DERIVED_SOURCE_WALK_NODES} nodes"
            )));
        }
        Ok(())
    }

    fn require_file_capacity(&self, depth: u32) -> Result<(), RunError> {
        if depth > DERIVATION_FILE_DEPTH_MAX || self.resolved_file_count >= DERIVATION_FILE_COUNT_MAX {
            return Err(RunError::Internal(format!(
                "source-bundle derivation-file bounds exceeded: depth={depth}, files={}",
                self.resolved_file_count
            )));
        }
        assert!(self.resolved_file_count < DERIVATION_FILE_COUNT_MAX);
        debug_assert!(depth <= DERIVATION_FILE_DEPTH_MAX);
        Ok(())
    }
}

fn validate_source_derivation_output(
    path: &Path,
    requested_output: Option<&str>,
    outputs: &BTreeSet<String>,
) -> Result<(), RunError> {
    if outputs.is_empty() {
        return Err(RunError::Internal(format!("source-bundle derivation-file {} has no outputs", path.display())));
    }
    if let Some(output) = requested_output
        && !outputs.contains(output)
    {
        return Err(RunError::Internal(format!(
            "source-bundle derivation-file {} does not declare requested output {output}",
            path.display()
        )));
    }
    assert!(!outputs.is_empty());
    debug_assert!(requested_output.is_none_or(|output| outputs.contains(output)));
    Ok(())
}

fn resolve_source_derivation_file(root_dir: &Path, owner_file: &Path, reference: &str) -> Result<PathBuf, RunError> {
    let reference_path = Path::new(reference);
    let is_normalized = reference_path.components().all(|component| matches!(component, Component::Normal(_)));
    let has_expected_extension =
        reference_path.extension().and_then(|extension| extension.to_str()) == Some(DERIVATION_FILE_EXTENSION);
    if reference.is_empty()
        || reference.len() > DERIVATION_FILE_PATH_BYTES_MAX
        || reference_path.is_absolute()
        || !is_normalized
        || !has_expected_extension
    {
        return Err(RunError::Internal(format!(
            "source-bundle derivation-file input must be a bounded normalized relative .ncl path: {reference}"
        )));
    }
    let owner_dir = owner_file.parent().ok_or_else(|| {
        RunError::Internal(format!("source-bundle derivation-file owner has no parent: {}", owner_file.display()))
    })?;
    let candidate = owner_dir.join(reference_path);
    let canonical = candidate.canonicalize().map_err(|error| {
        RunError::Internal(format!("resolving source-bundle derivation-file {}: {error}", candidate.display()))
    })?;
    if !canonical.starts_with(root_dir) || !canonical.is_file() {
        return Err(RunError::Internal(format!(
            "source-bundle derivation-file escapes its root or is not a file: {}",
            canonical.display()
        )));
    }
    assert!(canonical.starts_with(root_dir));
    debug_assert_eq!(canonical.extension().and_then(|extension| extension.to_str()), Some(DERIVATION_FILE_EXTENSION));
    Ok(canonical)
}

fn evaluate_build_root_with_import_paths(
    build_root: &Path,
    resolved_import_paths: &[OsString],
) -> Result<Vec<(String, crunch_glue::CrunchDerivation)>, RunError> {
    let mut session = crunch_eval::session::EvaluationSession::open_file(build_root, resolved_import_paths)
        .map_err(|err| RunError::Eval(format!("opening build root {}: {err}", build_root.display())))?;
    session
        .force_all_roots::<crunch_glue::CrunchDerivation>()
        .map_err(|err| RunError::Eval(format!("evaluating source bundle build root {}: {err}", build_root.display())))
}

fn print_bootstrap_profile_report(
    report: &BootstrapSourceBundleProfileReport,
    json_output: bool,
) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} mode={} records={} manifest_blake3={} provider_kind={}",
        report.format,
        report.mode.as_str(),
        report.required_record_count,
        report.manifest_blake3,
        report.provider_kind
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_mantle_source_refresh_report(report: &MantleSourceRefreshReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} input_manifest_blake3={} output_manifest_blake3={} previous_mantle_source_blake3={} replacement_mantle_source_blake3={} preserved_records={} added_records={}",
        report.format,
        report.input_manifest_blake3,
        report.output_manifest_blake3,
        report.previous_mantle_source_blake3,
        report.replacement_mantle_source_blake3,
        report.preserved_record_count,
        report.added_record_count,
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_self_build_hydration_report(report: &SelfBuildHydrationReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} manifest_blake3={} vendor_blake3={} provider_archive_blake3={} imported={} existing={} pinned={}",
        report.format,
        report.manifest_blake3,
        report.vendor_content_blake3,
        report.provider_archive_content_blake3,
        report.imported_record_count,
        report.existing_record_count,
        report.pinned,
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_plan_report(report: &SourceBundlePlanReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} store_prefix={} records={} payload_bytes={} readiness={:?}",
        report.format, report.store_prefix, report.record_count, report.payload_bytes, report.ready_class
    );
    for record in &report.records {
        println!(
            "SOURCE_RECORD kind={:?} identity={} files={} payload_bytes={} blake3={}",
            record.kind, record.identity, record.file_count, record.payload_bytes, record.content_blake3
        );
    }
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_import_report(report: &SourceBundleImportReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    for record in &report.records {
        println!("SOURCE_IMPORT identity={} blake3={}", record.identity, record.content_blake3);
    }
    eprintln!(
        "imported={} skipped_present={} pinned={} manifest_blake3={}",
        report.imported_count, report.skipped_present_count, report.pinned, report.manifest_blake3
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

fn print_verify_report(report: &SourceBundleVerifyReport, json_output: bool) -> Result<(), RunError> {
    if json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "manifest_blake3={} readiness={:?} missing={} stale={} unsupported={} untrusted={}",
        report.manifest_blake3,
        report.ready_class,
        report.missing_records.len(),
        report.stale_records.len(),
        report.unsupported_records.len(),
        report.untrusted_records.len()
    );
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}

pub fn print_offline_preflight_report(
    report: &SourceOfflinePreflightReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    assert_eq!(report.format, SOURCE_OFFLINE_PREFLIGHT_FORMAT);
    assert_eq!(report.non_claim, SOURCE_BUNDLE_NON_CLAIM);
    if is_json_output {
        println!("{}", render_json(report)?);
        return Ok(());
    }
    println!(
        "format={} readiness={:?} records={} source_state_blake3={}",
        report.format, report.ready_class, report.record_count, report.source_state_blake3
    );
    if let Some(manifest_blake3) = &report.manifest_blake3 {
        println!("manifest_blake3={manifest_blake3}");
    }
    println!(
        "missing={} stale={} unsupported={} untrusted={} network_required={} unpinned={}",
        report.missing_records.len(),
        report.stale_records.len(),
        report.unsupported_records.len(),
        report.untrusted_records.len(),
        report.network_required_records.len(),
        report.unpinned_records.len()
    );
    for action in &report.next_actions {
        eprintln!(
            "next_action blocker_class={} command_hint={} description={}",
            action.blocker_class, action.command_hint, action.description
        );
    }
    for record in &report.records {
        println!(
            "SOURCE_PREFLIGHT_RECORD kind={:?} identity={} files={} payload_bytes={} blake3={}",
            record.kind, record.identity, record.file_count, record.payload_bytes, record.content_blake3
        );
    }
    eprintln!("non_claim={}", report.non_claim);
    Ok(())
}
