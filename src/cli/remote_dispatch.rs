#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use super::*;

#[derive(Clone)]
pub(crate) struct RemoteBuildSelection {
    pub(crate) options: remote_build::RemoteClientBuildOptions,
    pub(crate) endpoint_binding_config: std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>,
    pub(crate) worker_generation: u64,
    pub(crate) worker_concurrency: u32,
    pub(crate) resource_inventory: Option<crunch_build::distributed::RemoteWorkerResourceInventory>,
    pub(crate) resource_requirements: Option<remote_build::RemoteResourceRequirements>,
    pub(crate) telemetry: remote_telemetry_export::RemoteTelemetryExportConfig,
    pub(crate) failure_debug: crunch_build::distributed::RemoteFailureDebugPolicy,
    pub(crate) trace_context: Option<remote_trace_context::RemoteTraceContext>,
    pub(crate) trace_health: remote_trace_context::RemoteTraceContextHealth,
}

pub(super) fn remote_plan_facts_for_cli(
    builder: Option<&str>,
    is_ticket_fd_present: bool,
    trusted_builder_keys: &[String],
) -> Result<Option<realization_routing::RemoteBuilderPlanFacts>, RunError> {
    let trusted_output_key_count = u32::try_from(trusted_builder_keys.len()).map_err(|_| {
        RunError::Internal(format!(
            "trusted remote builder key count does not fit in u32: {}",
            trusted_builder_keys.len()
        ))
    })?;
    Ok(realization_routing::RemoteBuilderPlanFacts::cli_configured(
        builder,
        is_ticket_fd_present,
        trusted_output_key_count,
    ))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RemoteBuildSelectionInput<'a> {
    pub(crate) builder: Option<&'a str>,
    pub(crate) ticket_fd: Option<i32>,
    pub(crate) builder_program: Option<&'a Path>,
    pub(crate) builder_args: &'a [String],
    pub(crate) trusted_builder_keys: &'a [String],
    pub(crate) secret_request: &'a remote_service_secrets::RemoteServiceSecretRequest,
    pub(crate) build_time_limit_secs: u64,
    pub(crate) remote_delta: bool,
    pub(crate) observability_config_path: Option<&'a Path>,
}

impl RemoteBuildSelectionInput<'_> {
    fn is_disabled(self) -> bool {
        [
            self.builder.is_none(),
            self.ticket_fd.is_none(),
            self.builder_program.is_none(),
            self.builder_args.is_empty(),
        ]
        .into_iter()
        .all(|is_absent| is_absent)
    }
}

pub(super) struct RemoteSelectionAssemblyInput<'a> {
    input: RemoteBuildSelectionInput<'a>,
    ctx: &'a RunContext,
    builder: &'a str,
    endpoint_binding_config: std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>,
    endpoint_binding: crunch_remote_core::endpoint::EndpointBinding,
    ticket: remote_build::RemoteTicketCredential,
}

pub(super) fn assemble_remote_build_selection(
    assembly: RemoteSelectionAssemblyInput<'_>,
) -> Result<RemoteBuildSelection, RunError> {
    let RemoteSelectionAssemblyInput {
        input,
        ctx,
        builder,
        endpoint_binding_config,
        endpoint_binding,
        ticket,
    } = assembly;
    debug_assert!(!builder.is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let (program, args) =
        remote_stdio_builder_command(builder, input.builder_program, input.builder_args, input.secret_request, ctx)?;
    let trusted_output_keys =
        remote_trusted_builder_keys(input.trusted_builder_keys, input.builder_program, input.secret_request)?;
    let transfer_capabilities = if input.remote_delta {
        remote_build::RemoteTransferCapabilities::delta_and_full().with_streaming()
    } else {
        remote_build::RemoteTransferCapabilities::full_only().with_streaming()
    };
    let farm_config = input
        .observability_config_path
        .map(remote_farm_config::load_remote_build_farm_config)
        .transpose()
        .map_err(RunError::Internal)?
        .unwrap_or_default();
    let selected_profile = select_remote_builder_profile(&farm_config, builder)?;
    let worker_generation = selected_profile
        .as_ref()
        .map_or(crunch_remote_core::attempt::RemoteFenceGeneration::INITIAL.get(), |profile| {
            profile.worker_generation
        });
    let worker_concurrency = selected_profile
        .as_ref()
        .map_or(remote_build::DEFAULT_REMOTE_CONCURRENCY, |profile| profile.max_concurrency);
    let resource_inventory = selected_profile.and_then(|profile| profile.resource_inventory);
    let headers = ambient_env::read_ambient_trace_headers();
    let (trace_context, trace_health) = remote_trace_context::accept_remote_trace_context(
        farm_config.trace_context.enabled,
        headers.traceparent.as_deref(),
        headers.tracestate.as_deref(),
    );
    let options = remote_build::RemoteClientBuildOptions {
        store_prefix: ctx.store_prefix.clone(),
        endpoint_binding: Some(endpoint_binding),
        ticket,
        builder: remote_build::RemoteStdioBuilderCommand {
            endpoint_id: builder.to_string(),
            program,
            args,
        },
        trusted_output_keys,
        now_unix_s: remote_build::remote_cli_now_unix_s(builder).map_err(RunError::Internal)?,
        build_time_limit_secs: input.build_time_limit_secs,
        client_endpoint: None,
        transfer_capabilities,
    };
    Ok(RemoteBuildSelection {
        options,
        endpoint_binding_config,
        worker_generation,
        worker_concurrency,
        resource_inventory,
        resource_requirements: None,
        telemetry: farm_config.telemetry,
        failure_debug: farm_config.failure_debug,
        trace_context,
        trace_health,
    })
}

pub(crate) fn remote_build_selection(
    input: RemoteBuildSelectionInput<'_>,
    ctx: &RunContext,
    override_binding: Option<std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>>,
) -> Result<Option<RemoteBuildSelection>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    if input.is_disabled() {
        return Ok(None);
    }
    let builder = input
        .builder
        .ok_or_else(|| RunError::Internal("remote build dispatch requires --builder".to_string()))?;
    if builder.is_empty() {
        return Err(RunError::Internal("remote builder identity must not be empty".to_string()));
    }
    let endpoint_binding_config = override_binding
        .or_else(|| ctx.remote_endpoint_admission.clone())
        .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-config-required".into()))?;
    let endpoint_binding = endpoint_binding_config.verify_build(unix_time_now_s()?, &ctx.store_prefix)?;
    if endpoint_binding.spec.name != builder {
        return Err(RunError::Internal("remote-production-endpoint-binding-mismatch".into()));
    }
    let ticket_fd = input
        .ticket_fd
        .ok_or_else(|| RunError::Internal("remote build dispatch requires --ticket-fd".to_string()))?;
    let ticket = remote_build::read_remote_ticket_credential_from_owned_fd(ticket_fd).map_err(RunError::Internal)?;
    let selection = assemble_remote_build_selection(RemoteSelectionAssemblyInput {
        input,
        ctx,
        builder,
        endpoint_binding_config,
        endpoint_binding,
        ticket,
    })?;
    Ok(Some(selection))
}

pub(super) fn select_remote_builder_profile(
    farm_config: &remote_farm_config::RemoteBuildFarmConfig,
    builder: &str,
) -> Result<Option<remote_farm_config::RemoteCapabilityProfile>, RunError> {
    let mut matching_profiles = farm_config
        .pools
        .iter()
        .flat_map(|pool| pool.endpoints.iter())
        .filter(|endpoint| endpoint.endpoint_id == builder)
        .map(|endpoint| endpoint.profile.clone());
    let selected = matching_profiles.next();
    if matching_profiles.next().is_some() {
        return Err(RunError::Internal(format!("remote builder {builder:?} has ambiguous capability profiles")));
    }
    Ok(selected)
}

pub(super) fn remote_stdio_builder_command(
    builder: &str,
    builder_program: Option<&Path>,
    builder_args: &[String],
    secret_request: &remote_service_secrets::RemoteServiceSecretRequest,
    ctx: &RunContext,
) -> Result<(PathBuf, Vec<String>), RunError> {
    if builder.is_empty() {
        return Err(RunError::Internal("remote builder identity must not be empty".to_string()));
    }
    debug_assert!(!builder.is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    if let Some(program) = builder_program {
        return Ok((program.to_path_buf(), builder_args.to_vec()));
    }
    if !builder_args.is_empty() {
        return Err(RunError::Internal(
            "--builder-arg requires --builder-program; default local builder args are generated automatically"
                .to_string(),
        ));
    }
    let program = host_environment::current_executable()?;
    let worker_root = local_remote_worker_root(ctx, builder);
    let worker_state_dir = worker_root.join("state");
    let worker_store_dir = worker_root.join("store");
    let mut args = vec![
        "--state-dir".to_string(),
        ctx.resolved_state_dir.display().to_string(),
        "--store".to_string(),
        worker_store_dir.display().to_string(),
        "--store-prefix".to_string(),
        ctx.store_prefix.clone(),
        "--store-backend".to_string(),
        ctx.store_backend.as_str().to_string(),
        "remote".to_string(),
        "serve".to_string(),
        "--endpoint-id".to_string(),
        builder.to_string(),
        "--binding".to_string(),
        "stdio-once".to_string(),
        "--executor".to_string(),
        "local-build".to_string(),
        "--execution-state-dir".to_string(),
        worker_state_dir.display().to_string(),
        "--secret-manifest".to_string(),
        secret_request.manifest_path.display().to_string(),
        "--secret-profile".to_string(),
        secret_request.profile.clone(),
        "--secret-provider".to_string(),
        secret_request.provider.clone(),
    ];
    // The generated local receiver independently loads the operator's binding
    // file at startup; without it, a `local-build` receiver fails closed.
    if let Some(binding_config) = ctx.remote_binding_config.as_deref() {
        args.extend([
            "--remote-binding-config".to_string(),
            binding_config.display().to_string(),
        ]);
    }
    Ok((program, args))
}

pub(super) fn local_remote_worker_root(ctx: &RunContext, builder: &str) -> PathBuf {
    let identity = blake3::hash(builder.as_bytes()).to_hex().to_string();
    ctx.resolved_state_dir.join("remote-workers").join(identity)
}

pub(super) fn remote_trusted_builder_keys(
    trusted_builder_keys: &[String],
    builder_program: Option<&Path>,
    secret_request: &remote_service_secrets::RemoteServiceSecretRequest,
) -> Result<Vec<String>, RunError> {
    if !trusted_builder_keys.is_empty() {
        return Ok(trusted_builder_keys.to_vec());
    }
    if builder_program.is_some() {
        return Err(RunError::Internal(
            "remote build dispatch with --builder-program requires --trusted-builder-key".to_string(),
        ));
    }
    let service_keys = remote_service_secrets::resolve_remote_service_keys_bounded(secret_request)?;
    Ok(vec![service_keys.result_signing_key.verifying_key.name().to_string()])
}

pub(super) enum RemoteBuildSource<'a> {
    File(&'a Path),
    Expr(&'a str),
}

pub(super) struct RemoteBuildCommandRequest<'a> {
    pub(super) selection: &'a RemoteBuildSelection,
    pub(super) source: RemoteBuildSource<'a>,
    pub(super) import_entries: &'a [OsString],
    pub(super) ctx: &'a RunContext,
}

pub(super) fn run_remote_build_command(request: RemoteBuildCommandRequest<'_>) -> Result<(), RunError> {
    let operation_plan = remote_build::operation::plan(remote_build::operation::RemoteOperation::Build)?;
    debug_assert!(request.ctx.store_prefix.starts_with('/'));
    debug_assert!(!request.ctx.store.as_os_str().is_empty());
    let expression_file;
    let file = match request.source {
        RemoteBuildSource::File(file) => file,
        RemoteBuildSource::Expr(expr) => {
            expression_file = expression_scratch::InlineRoot::stage(expr)?;
            expression_file.path()
        }
    };
    let inputs = evaluate_remote_client_derivation_inputs(file, request.import_entries, &request.ctx.store_prefix)?;
    validate_portable_remote_inputs(request.selection, &inputs, &request.ctx.store_prefix)?;
    let expected_outputs = inputs.iter().map(|input| input.nix_derivation.outputs.len()).sum();
    let build_outcome = run_remote_build_dispatches(RemoteDispatchBatchInput {
        selection: request.selection,
        inputs,
        output_dir: &request.ctx.store,
        state_dir: &request.ctx.resolved_state_dir,
        store_prefix: &request.ctx.store_prefix,
        backend: request.ctx.store_backend,
    })?;
    classify_remote_build_imports(&build_outcome, &operation_plan, expected_outputs)?;
    presentation::remote_client::print_remote_client_build_report(
        &build_outcome,
        file,
        &request.ctx.store,
        &request.ctx.resolved_state_dir,
        request.ctx.output_mode(),
    )
}

pub(super) fn client_platform_label() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return "aarch64-darwin";
    }
    if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return "x86_64-darwin";
    }
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        return "aarch64-linux";
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return "x86_64-linux";
    }
    "other"
}

pub(super) fn validate_portable_remote_inputs(
    selection: &RemoteBuildSelection,
    inputs: &[remote_build::RemoteClientDerivationInput],
    store_prefix: &str,
) -> Result<(), RunError> {
    let trusted_builder_key_count = u32::try_from(selection.options.trusted_output_keys.len())
        .map_err(|_| RunError::Internal("trusted remote builder key count exceeds u32".to_string()))?;
    for input in inputs {
        mantle_portable_client_core::plan_portable_build(mantle_portable_client_core::PortableBuildFacts {
            client_platform: client_platform_label(),
            target_platform: &input.crunch_derivation.system,
            store_prefix,
            remote_capability_id: Some(&selection.options.builder.endpoint_id),
            trusted_builder_key_count,
            payload_kinds: &mantle_portable_client_core::FRONTEND_PAYLOAD_KINDS,
        })
        .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.detail)))?;
    }
    Ok(())
}

pub(super) fn evaluate_remote_client_derivation_inputs(
    file: &Path,
    import_paths: &[OsString],
    store_prefix: &str,
) -> Result<Vec<remote_build::RemoteClientDerivationInput>, RunError> {
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal("remote build store prefix must be absolute".to_string()));
    }
    debug_assert!(store_prefix.starts_with('/'));
    debug_assert!(!store_prefix.is_empty());
    let mut session = crunch_eval::session::EvaluationSession::open_file(file, import_paths)
        .map_err(|err| RunError::Eval(format!("{err}")))?;
    let derivations = session
        .force_all_roots::<crunch_glue::CrunchDerivation>()
        .map_err(|err| RunError::Eval(format!("{err}")))?;
    let derivation_count = derivations.len();
    let mut cache = crunch_glue::ConversionCache::new(store_prefix);
    let mut inputs = Vec::with_capacity(derivation_count);
    for (label, crunch_derivation) in derivations {
        let (drv_path, nix_derivation) = crunch_glue::convert(&crunch_derivation, &mut cache)
            .map_err(|err| RunError::Build(format!("{label}: {err}")))?;
        inputs.push(remote_build::RemoteClientDerivationInput {
            label,
            drv_path,
            crunch_derivation,
            nix_derivation,
        });
    }
    debug_assert_eq!(inputs.len(), derivation_count);
    Ok(inputs)
}

pub(super) struct RemoteDispatchBatchInput<'a> {
    selection: &'a RemoteBuildSelection,
    inputs: Vec<remote_build::RemoteClientDerivationInput>,
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
}

pub(super) fn run_remote_build_dispatches(
    batch: RemoteDispatchBatchInput<'_>,
) -> Result<remote_build::RemoteClientBuildReport, RunError> {
    let rt = tokio::runtime::Runtime::new().map_err(|err| RunError::Internal(format!("tokio runtime: {err}")))?;
    rt.block_on(run_remote_build_dispatches_async(batch))
}

#[derive(Debug, Clone)]
pub(super) struct RemoteFailureReplayCommandInput<'a> {
    pub(super) bundle_selector: &'a str,
    pub(super) builder: &'a str,
    pub(super) ticket_fd: i32,
    pub(super) builder_program: Option<&'a Path>,
    pub(super) builder_args: &'a [String],
    pub(super) trusted_builder_keys: &'a [String],
    pub(super) secret_request: remote_service_secrets::RemoteServiceSecretRequest,
    pub(super) build_time_limit_secs: u64,
}

pub(super) fn build_remote_failure_replay_options(
    input: &RemoteFailureReplayCommandInput<'_>,
    ctx: &RunContext,
    request_id: &str,
    now_unix_s: u64,
) -> Result<remote_build::RemoteClientBuildOptions, RunError> {
    debug_assert!(!input.builder.is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let parsed_ticket =
        remote_build::read_remote_ticket_credential_from_owned_fd(input.ticket_fd).map_err(RunError::Internal)?;
    let (program, args) = remote_stdio_builder_command(
        input.builder,
        input.builder_program,
        input.builder_args,
        &input.secret_request,
        ctx,
    )?;
    let trusted_output_keys =
        remote_trusted_builder_keys(input.trusted_builder_keys, input.builder_program, &input.secret_request)?;
    let binding_config = ctx.required_remote_binding()?;
    let binding_now = remote_build::remote_cli_now_unix_s(request_id).map_err(RunError::Internal)?;
    let endpoint_binding = binding_config.verify_build(binding_now, &ctx.store_prefix)?;
    if endpoint_binding.spec.name != input.builder {
        return Err(RunError::Internal("remote-production-endpoint-binding-mismatch".into()));
    }
    let _endpoint_admission = binding_config.admit_build(&endpoint_binding, binding_now, &ctx.store_prefix)?;
    Ok(remote_build::RemoteClientBuildOptions {
        store_prefix: ctx.store_prefix.clone(),
        endpoint_binding: Some(endpoint_binding),
        ticket: parsed_ticket,
        builder: remote_build::RemoteStdioBuilderCommand {
            endpoint_id: input.builder.to_string(),
            program,
            args,
        },
        trusted_output_keys,
        now_unix_s,
        build_time_limit_secs: input.build_time_limit_secs,
        client_endpoint: None,
        transfer_capabilities: remote_build::RemoteTransferCapabilities::full_only().with_streaming(),
    })
}

pub(super) fn cmd_remote_failure_debug_replay(
    input: RemoteFailureReplayCommandInput<'_>,
    ctx: &RunContext,
) -> Result<(), RunError> {
    let operation_plan = remote_build::operation::plan(remote_build::operation::RemoteOperation::Replay)?;
    if input.bundle_selector.is_empty() {
        return Err(RunError::Internal("remote failure replay bundle selector must not be empty".to_string()));
    }
    if input.builder.is_empty() {
        return Err(RunError::Internal("remote failure replay builder must not be empty".to_string()));
    }
    debug_assert!(!input.bundle_selector.is_empty());
    debug_assert!(!input.builder.is_empty());
    let bundle_dir = remote_failure_debug::resolve_bundle_selector(&ctx.resolved_state_dir, input.bundle_selector)?;
    let (bundle, policy) =
        remote_failure_debug::load_and_validate_remote_failure_debug_bundle(&bundle_dir).map_err(RunError::Internal)?;
    let now_unix_s = remote_build::remote_cli_now_unix_s(bundle.bundle_blake3.as_str()).map_err(RunError::Internal)?;
    let _lease = remote_failure_debug::acquire_remote_failure_debug_lease(
        &bundle_dir,
        now_unix_s,
        REMOTE_FAILURE_REPLAY_LEASE_SECS,
    )
    .map_err(RunError::Internal)?;
    let mut request =
        remote_failure_debug::load_remote_failure_replay_request(&bundle_dir).map_err(RunError::Internal)?;
    request.failure_replay = Some(remote_build::RemoteFailureReplayBinding {
        source_bundle_blake3: bundle.bundle_blake3.clone(),
        execution_blake3: remote_failure_replay_identity::new_identity(&bundle.bundle_blake3)?,
    });
    let options = build_remote_failure_replay_options(&input, ctx, &request.request_id, now_unix_s)?;
    let rt = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("remote failure replay tokio runtime: {error}")))?;
    let result = rt.block_on(run_remote_failure_debug_replay_async(
        RemoteFailureReplayExecutionInput {
            bundle,
            policy,
            request,
            options,
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            store_prefix: &ctx.store_prefix,
            backend: ctx.store_backend,
        },
        &operation_plan,
    ))?;
    presentation::reports::emit_remote_failure_replay_result(&result, ctx.output_format())
}

pub(super) struct RemoteFailureReplayExecutionInput<'a> {
    bundle: crunch_build::distributed::RemoteFailureDebugBundle,
    policy: crunch_build::distributed::RemoteFailureDebugPolicy,
    request: remote_build::ConcreteBuildRequest,
    options: remote_build::RemoteClientBuildOptions,
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
}

pub(super) struct RemoteFailureReplayRuntime {
    store: crunch_store::StoreHandle,
    coordinator: remote_build::RemoteCoordinatorState,
    dispatch: remote_build::RemoteClientDispatchPlan,
    attempt: remote_build::RemoteProductionAttemptBinding,
    replay_request: remote_build::ConcreteBuildRequest,
    now_unix_s: u64,
}

pub(super) struct CompletedRemoteFailureReplay {
    admission: remote_build::RemoteOutputAdmissionReport,
    output_admission: remote_build::RemoteOutputImportReport,
}

async fn run_remote_failure_debug_replay_async(
    input: RemoteFailureReplayExecutionInput<'_>,
    operation_plan: &remote_build::operation::RemoteOperationPlan,
) -> Result<serde_json::Value, RunError> {
    debug_assert!(input.store_prefix.starts_with('/'));
    debug_assert!(!input.state_dir.as_os_str().is_empty());
    if input.request.store_prefix != input.store_prefix {
        return Err(RunError::Internal("remote failure replay store-prefix mismatch".to_string()));
    }
    crunch_store::StoreConfig::new(
        input.backend,
        input.state_dir.to_path_buf(),
        input.output_dir.to_path_buf(),
        input.store_prefix.to_string(),
    )
    .preflight_backend_identity()
    .map_err(|error| RunError::Internal(format!("opening replay store: {error}")))?;
    let state_dir = input.state_dir;
    let coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(state_dir).map_err(RunError::Internal)?;
    let bundle = input.bundle.clone();
    let mut runtime = prepare_remote_failure_replay_runtime(input).await?;
    drop(coordinator_guard);
    execute_remote_failure_replay(&mut runtime, operation_plan, bundle, state_dir).await
}

async fn open_remote_failure_replay_store(
    input: &RemoteFailureReplayExecutionInput<'_>,
) -> Result<crunch_store::StoreHandle, RunError> {
    debug_assert!(input.store_prefix.starts_with('/'));
    debug_assert!(!input.state_dir.as_os_str().is_empty());
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: input.backend,
        state_dir: input.state_dir.to_path_buf(),
        output_dir: input.output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: input.store_prefix.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: None,
    })
    .await
    .map_err(|error| RunError::Internal(format!("opening replay store: {error}")))
}

async fn prepare_remote_failure_replay_runtime(
    input: RemoteFailureReplayExecutionInput<'_>,
) -> Result<RemoteFailureReplayRuntime, RunError> {
    debug_assert!(input.store_prefix.starts_with('/'));
    debug_assert_eq!(input.request.store_prefix, input.store_prefix);
    let store = open_remote_failure_replay_store(&input).await?;
    let mut coordinator = remote_build::load_coordinator_state(input.state_dir)?;
    let mut dispatch =
        remote_build::plan_remote_stdio_replay_dispatch(input.request, &input.options).map_err(RunError::Internal)?;
    let replay_worker = coordinator
        .workers
        .get(&input.options.builder.endpoint_id)
        .cloned()
        .ok_or_else(|| RunError::Internal("remote failure replay worker registration missing".to_string()))?;
    let attempt = remote_build::admit_remote_production_dispatch(
        &mut coordinator,
        &dispatch.client.request,
        &input.options.builder.endpoint_id,
        replay_worker.worker_generation,
        replay_worker.concurrency,
        replay_worker.resource_inventory,
        &dispatch.client.trusted_output_keys,
        input.options.now_unix_s,
    )
    .map_err(|error| {
        publish_unplaced_remote_demand(&mut coordinator, &dispatch.client.request.request_id);
        RunError::Internal(format!("remote failure replay assignment: {error}"))
    })?;
    if let Err(error) = remote_build::bind_remote_production_dispatch(
        &mut dispatch,
        attempt.clone(),
        standard_remote_transfer_policy(),
        input.policy,
        input.state_dir,
    ) {
        return Err(fail_remote_failure_replay(
            &mut coordinator,
            &attempt,
            input.options.now_unix_s,
            format!("remote failure replay dispatch binding: {error}"),
        ));
    }
    let replay_request = dispatch.client.request.clone();
    if let Err(error) = remote_build::prepare_remote_production_input_transfer(
        &store.owned_transfer_objects(),
        &mut dispatch.command,
        &replay_request,
        input.state_dir,
    )
    .await
    {
        return Err(fail_remote_failure_replay(
            &mut coordinator,
            &attempt,
            input.options.now_unix_s,
            format!("remote failure replay input transfer: {error}"),
        ));
    }
    Ok(RemoteFailureReplayRuntime {
        store,
        coordinator,
        dispatch,
        attempt,
        replay_request,
        now_unix_s: input.options.now_unix_s,
    })
}

async fn admit_and_import_replay_outputs(
    runtime: &mut RemoteFailureReplayRuntime,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    transcript: &remote_build::RemoteStdioTranscript,
) -> Result<CompletedRemoteFailureReplay, RunError> {
    debug_assert_eq!(runtime.dispatch.client.request.request_id, runtime.replay_request.request_id);
    debug_assert!(!runtime.dispatch.client.trusted_output_keys.is_empty());
    let admission = remote_build::admit_fenced_remote_stdio_output(
        &mut runtime.coordinator,
        &runtime.attempt,
        true,
        &runtime.replay_request,
        &runtime.dispatch.client.trusted_output_keys,
        transcript,
        runtime.now_unix_s,
    )
    .map_err(|error| {
        fail_remote_failure_replay(
            &mut runtime.coordinator,
            &runtime.attempt,
            runtime.now_unix_s,
            format!("remote failure replay output admission: {error}"),
        )
    })?;
    let output_admission =
        remote_build::import_admitted_remote_stdio_outputs(remote_build::AdmittedRemoteStdioOutputImportInput {
            session,
            store: &mut runtime.store,
            request: &runtime.replay_request,
            admission: &admission,
            transcript,
            is_root: true,
            root_source: Some(crunch_store::GcRootSource::Build),
        })
        .await
        .map_err(|error| {
            fail_remote_failure_replay(
                &mut runtime.coordinator,
                &runtime.attempt,
                runtime.now_unix_s,
                format!("remote failure replay output import: {error}"),
            )
        })?;
    Ok(CompletedRemoteFailureReplay {
        admission,
        output_admission,
    })
}

async fn execute_remote_failure_replay(
    runtime: &mut RemoteFailureReplayRuntime,
    operation_plan: &remote_build::operation::RemoteOperationPlan,
    bundle: crunch_build::distributed::RemoteFailureDebugBundle,
    state_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    debug_assert_eq!(runtime.dispatch.client.request.request_id, runtime.replay_request.request_id);
    debug_assert!(!runtime.dispatch.client.trusted_output_keys.is_empty());
    let replay_request_id = runtime.replay_request.request_id.clone();
    let replay_job_id = runtime.attempt.job_id.clone();
    let replay_attempt_id = runtime.attempt.attempt_id.clone();
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        &replay_request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &replay_job_id,
            attempt_id: &replay_attempt_id,
            fence_generation: runtime.attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Client,
    )
    .map_err(|reason| RunError::Internal(format!("remote replay effect identity: {reason:?}")))?;
    // Receiver execution and cancellation use the same durable coordinator.
    // Release the preparation transaction before transport, then reload under
    // a fresh transaction before recording either success or failure.
    let transcript = remote_build::run_stdio_remote_child(&runtime.dispatch.command, &replay_request_id, &mut session);
    let _coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(state_dir).map_err(RunError::Internal)?;
    runtime.coordinator = remote_build::load_coordinator_state(state_dir)?;
    let transcript = transcript.map_err(|error| {
        fail_remote_failure_replay(
            &mut runtime.coordinator,
            &runtime.attempt,
            runtime.now_unix_s,
            format!("remote failure replay child: {error}"),
        )
    })?;
    let completed = admit_and_import_replay_outputs(runtime, &mut session, &transcript).await?;
    remote_build::operation::classify(operation_plan, remote_build::operation::RemoteOperationFacts::Outputs {
        expected: runtime.replay_request.expected_outputs.len(),
        admitted: completed.output_admission.outputs.len(),
        unevidenced: completed
            .output_admission
            .outputs
            .iter()
            .filter(|output| !is_evidenced_remote_output(output))
            .count(),
    })?;
    complete_remote_failure_replay_attempt(runtime, &completed.admission)?;
    complete_remote_failure_replay_report(bundle, runtime, completed)
}

pub(super) fn complete_remote_failure_replay_attempt(
    runtime: &mut RemoteFailureReplayRuntime,
    admission: &remote_build::RemoteOutputAdmissionReport,
) -> Result<(), RunError> {
    debug_assert_eq!(admission.request_id, runtime.replay_request.request_id);
    debug_assert!(!admission.output_digest_blake3.is_empty());
    if let Err(error) = remote_build::complete_remote_production_attempt(
        &mut runtime.coordinator,
        &runtime.attempt,
        &admission.output_digest_blake3,
        runtime.now_unix_s.saturating_add(1),
    ) {
        return Err(fail_remote_failure_replay(
            &mut runtime.coordinator,
            &runtime.attempt,
            runtime.now_unix_s,
            format!("remote failure replay completion: {error}"),
        ));
    }
    Ok(())
}

pub(super) fn complete_remote_failure_replay_report(
    bundle: crunch_build::distributed::RemoteFailureDebugBundle,
    runtime: &mut RemoteFailureReplayRuntime,
    completed: CompletedRemoteFailureReplay,
) -> Result<serde_json::Value, RunError> {
    debug_assert_eq!(completed.admission.request_id, runtime.replay_request.request_id);
    debug_assert!(!completed.output_admission.outputs.is_empty());
    let comparison = compare_completed_remote_failure_replay(&bundle, &completed.admission)?;
    let attempt_identity = format!(
        "{}:{}:{}",
        runtime.attempt.job_id.as_str(),
        runtime.attempt.attempt_id.as_str(),
        runtime.attempt.fence_generation.get()
    );
    let status = remote_build::RemoteFailureDebugStatus {
        bundle_ref: format!("remote-failure-debug:{}", bundle.bundle_blake3.as_str()),
        capture_outcome_code: bundle.capture_outcome_code.clone(),
        cleanup_status_code: bundle.cleanup_status_code.clone(),
        immutable_log_available: bundle.immutable_log.is_some(),
        non_claim: crunch_build::distributed::REMOTE_FAILURE_DEBUG_NON_CLAIM.to_string(),
        worker_bundle_ref: None,
        replay_attempt_identity: Some(attempt_identity.clone()),
        replay_comparison_class: Some(format!("{:?}", comparison.class).to_ascii_lowercase()),
    };
    remote_build::record_remote_failure_debug_status(&mut runtime.coordinator, &runtime.attempt, status)
        .map_err(RunError::Internal)?;
    Ok(serde_json::json!({
        "schema": "mantle-remote-failure-replay-report-v1",
        "source_bundle_blake3": bundle.bundle_blake3,
        "replay_attempt_identity": attempt_identity,
        "admitted_output_digest_blake3": completed.admission.output_digest_blake3,
        "admitted_output_count": completed.output_admission.outputs.len(),
        "comparison": comparison,
        "original_result_immutable": true,
        "ordinary_output_admission_applied": true,
        "non_claim": crunch_build::distributed::REMOTE_FAILURE_DEBUG_NON_CLAIM,
    }))
}

pub(super) fn fail_remote_failure_replay(
    coordinator: &mut remote_build::RemoteCoordinatorState,
    attempt: &remote_build::RemoteProductionAttemptBinding,
    now_unix_s: u64,
    reason: String,
) -> RunError {
    match remote_build::fail_remote_production_attempt(coordinator, attempt, now_unix_s.saturating_add(1)) {
        Ok(()) => RunError::Internal(reason),
        Err(failure_error) => RunError::Internal(format!(
            "{reason}; remote failure replay failure-state persistence degraded: {failure_error}"
        )),
    }
}

pub(super) fn compare_completed_remote_failure_replay(
    bundle: &crunch_build::distributed::RemoteFailureDebugBundle,
    admission: &remote_build::RemoteOutputAdmissionReport,
) -> Result<crunch_build::distributed::RemoteFailureReplayComparison, RunError> {
    debug_assert!(!bundle.bundle_blake3.as_str().is_empty());
    debug_assert!(!admission.output_digest_blake3.is_empty());
    let original_log = bundle
        .immutable_log
        .as_ref()
        .and_then(|log| log.head_record_blake3.as_ref())
        .map(|digest| crunch_build::distributed::RemoteFailureDebugDigest::new(digest.as_str().to_string()))
        .transpose()
        .map_err(|reason| RunError::Internal(reason.as_str().to_string()))?;
    let replay_output =
        crunch_build::distributed::RemoteFailureDebugDigest::new(admission.output_digest_blake3.clone())
            .map_err(|reason| RunError::Internal(reason.as_str().to_string()))?;
    crunch_build::distributed::compare_remote_failure_replay(
        &crunch_build::distributed::RemoteFailureExecutionSummary {
            failure_phase: Some(bundle.failure_phase),
            failure_reason_code: Some(bundle.failure_reason_code.clone()),
            exit_status_class: "failure".to_string(),
            admitted_output_digests: Vec::new(),
            log_head_blake3: original_log,
            captured_manifest_blake3: bundle
                .captured_artifact_manifest_ref
                .as_ref()
                .map(|reference| reference.digest_blake3.clone()),
        },
        &crunch_build::distributed::RemoteFailureExecutionSummary {
            failure_phase: None,
            failure_reason_code: None,
            exit_status_class: "success".to_string(),
            admitted_output_digests: vec![replay_output],
            log_head_blake3: None,
            captured_manifest_blake3: None,
        },
    )
    .map_err(|reason| RunError::Internal(reason.as_str().to_string()))
}

#[derive(Debug)]
pub(super) struct RemoteFailureObservabilityOutcome {
    pub(super) immutable_log: Result<remote_build::RemoteAttemptLogControlSummary, String>,
    pub(super) exporters: remote_telemetry_export::RemoteTelemetryExportReport,
    pub(super) failure_debug: Option<Result<remote_failure_debug::RemoteFailureDebugPublishOutcome, String>>,
    pub(super) worker_debug: Option<remote_failure_debug::RemoteWorkerFailureDebugReport>,
}

pub(super) struct RemoteFailureDebugEmissionContext<'a> {
    policy: &'a crunch_build::distributed::RemoteFailureDebugPolicy,
    request: &'a remote_build::ConcreteBuildRequest,
    route_class: &'a str,
    created_unix_s: u64,
    worker_debug: Option<remote_failure_debug::RemoteWorkerFailureDebugReport>,
}

pub(super) fn remote_protocol_failure_fact(reason: &str) -> remote_build::RemoteProductionTelemetryFact {
    if reason.contains(crunch_remote_core::attempt::RemoteAttemptReasonCode::StaleReportRejected.as_str()) {
        return remote_build::RemoteProductionTelemetryFact::StaleFenceRejected;
    }
    if reason.contains(REMOTE_TRANSFER_INTERRUPTION_REASON_FRAGMENT) {
        return remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false };
    }
    remote_build::RemoteProductionTelemetryFact::ExecutionFailed
}

pub(super) struct RemoteFailureObservabilityInput<'a> {
    pub(super) export_config: &'a remote_telemetry_export::RemoteTelemetryExportConfig,
    pub(super) telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
    pub(super) state_dir: &'a Path,
    pub(super) coordinator: &'a mut remote_build::RemoteCoordinatorState,
    pub(super) attempt: &'a remote_build::RemoteProductionAttemptBinding,
    pub(super) telemetry: &'a mut crunch_build::distributed::RemoteTelemetryBuffer,
    pub(super) fact: remote_build::RemoteProductionTelemetryFact,
    pub(super) debug_context: Option<RemoteFailureDebugEmissionContext<'a>>,
}

pub(super) struct FailureImmutableLogInput<'a> {
    request_id: &'a str,
    binding: crunch_remote_core::effect::RemoteEffectBinding<'a>,
    state_dir: &'a Path,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    attempt: &'a remote_build::RemoteProductionAttemptBinding,
    telemetry: &'a crunch_build::distributed::RemoteTelemetryBuffer,
    fact: remote_build::RemoteProductionTelemetryFact,
}

pub(super) fn append_failure_immutable_log(
    input: FailureImmutableLogInput<'_>,
) -> Result<remote_build::RemoteAttemptLogControlSummary, String> {
    debug_assert!(!input.request_id.is_empty());
    debug_assert!(!input.state_dir.as_os_str().is_empty());
    let mut log_session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        input.request_id,
        input.binding,
        crunch_remote_core::effect::EffectActor::FailureObservability,
    )
    .map_err(|reason| format!("validated remote failure observability identity: {reason:?}"))?;
    if input.fact == remote_build::RemoteProductionTelemetryFact::StaleFenceRejected {
        remote_build::append_remote_rejected_production_observability_log(
            &mut log_session,
            input.request_id,
            input.state_dir,
            input.attempt,
            input.telemetry,
        )
    } else {
        remote_build::append_remote_production_observability_log(
            &mut log_session,
            input.request_id,
            input.coordinator,
            input.attempt,
            input.telemetry,
        )
    }
}

pub(super) fn export_failure_telemetry(
    request_id: &str,
    binding: crunch_remote_core::effect::RemoteEffectBinding<'_>,
    export_config: &remote_telemetry_export::RemoteTelemetryExportConfig,
    telemetry: &crunch_build::distributed::RemoteTelemetryBuffer,
) -> remote_telemetry_export::RemoteTelemetryExportReport {
    debug_assert!(!request_id.is_empty());
    let delivery_state = match crunch_remote_core::effect::EffectSession::for_actor_attempt(
        request_id,
        binding,
        crunch_remote_core::effect::EffectActor::TelemetryExport,
    ) {
        Ok(mut telemetry_sender) => remote_build::export_remote_production_telemetry(
            &mut telemetry_sender,
            request_id,
            export_config,
            &telemetry.events,
        ),
        Err(reason) => {
            let reason_code = format!("effect-identity-unavailable:{reason:?}");
            let failed_health = remote_telemetry_export::RemoteTelemetryAdapterHealth {
                status: remote_telemetry_export::RemoteTelemetryAdapterStatus::Failed,
                reason_code,
            };
            remote_telemetry_export::RemoteTelemetryExportReport {
                schema: "mantle-remote-telemetry-export-v1".to_string(),
                events_received: telemetry.accepted_events,
                metrics_admitted: 0,
                metrics_rejected: 0,
                events_dropped: telemetry.accepted_events,
                intake: failed_health.clone(),
                prometheus: failed_health.clone(),
                otlp: failed_health,
                non_claim: remote_build::REMOTE_OBSERVABILITY_NON_CLAIM.to_string(),
            }
        }
    };
    debug_assert!(!delivery_state.schema.is_empty());
    delivery_state
}

pub(super) struct FailureDebugStatusPublishInput<'a> {
    state_dir: &'a Path,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    attempt: &'a remote_build::RemoteProductionAttemptBinding,
    immutable_log: Option<remote_build::RemoteAttemptLogControlSummary>,
    fact: remote_build::RemoteProductionTelemetryFact,
    context: RemoteFailureDebugEmissionContext<'a>,
}

pub(super) fn publish_failure_debug_status(
    input: FailureDebugStatusPublishInput<'_>,
) -> Result<remote_failure_debug::RemoteFailureDebugPublishOutcome, String> {
    let FailureDebugStatusPublishInput {
        state_dir,
        coordinator,
        attempt,
        immutable_log,
        fact,
        context,
    } = input;
    debug_assert!(!state_dir.as_os_str().is_empty());
    debug_assert!(!attempt.attempt_id.as_str().is_empty());
    let worker_debug = context.worker_debug.clone();
    let result = publish_remote_failure_debug_observability(state_dir, attempt, immutable_log, fact, context);
    if let Ok(outcome) = &result {
        let status = remote_build::RemoteFailureDebugStatus {
            bundle_ref: outcome.bundle_ref.clone(),
            capture_outcome_code: worker_debug
                .as_ref()
                .map_or_else(|| outcome.capture_outcome_code.clone(), |worker| worker.capture_outcome_code.clone()),
            cleanup_status_code: worker_debug
                .as_ref()
                .map_or_else(|| outcome.cleanup_status_code.clone(), |worker| worker.cleanup_status_code.clone()),
            immutable_log_available: outcome.immutable_log_available,
            non_claim: outcome.non_claim.clone(),
            worker_bundle_ref: worker_debug.as_ref().map(|worker| worker.bundle_ref.clone()),
            replay_attempt_identity: None,
            replay_comparison_class: None,
        };
        let _diagnostic_status = remote_build::record_remote_failure_debug_status(coordinator, attempt, status);
    }
    result
}

pub(super) fn record_remote_failure_observability(
    input: RemoteFailureObservabilityInput<'_>,
) -> RemoteFailureObservabilityOutcome {
    let RemoteFailureObservabilityInput {
        export_config,
        telemetry_policy,
        state_dir,
        coordinator,
        attempt,
        telemetry,
        fact,
        debug_context,
    } = input;
    assert!(matches!(
        fact,
        remote_build::RemoteProductionTelemetryFact::StaleFenceRejected
            | remote_build::RemoteProductionTelemetryFact::ExecutionFailed
            | remote_build::RemoteProductionTelemetryFact::OutputRejected
            | remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
    ));
    let accepted_events_before = telemetry.accepted_events;
    *telemetry = remote_build::record_remote_production_telemetry(telemetry, fact, telemetry_policy);
    let request_id = debug_context
        .as_ref()
        .map_or(attempt.attempt_id.as_str(), |context| context.request.request_id.as_str());
    let binding = crunch_remote_core::effect::RemoteEffectBinding {
        job_id: &attempt.job_id,
        attempt_id: &attempt.attempt_id,
        fence_generation: attempt.fence_generation,
    };
    let immutable_log = append_failure_immutable_log(FailureImmutableLogInput {
        request_id,
        binding,
        state_dir,
        coordinator,
        attempt,
        telemetry,
        fact,
    });
    let telemetry_delivery = export_failure_telemetry(request_id, binding, export_config, telemetry);
    let worker_debug = debug_context.as_ref().and_then(|context| context.worker_debug.clone());
    let failure_debug = debug_context.map(|context| {
        publish_failure_debug_status(FailureDebugStatusPublishInput {
            state_dir,
            coordinator,
            attempt,
            immutable_log: immutable_log.as_ref().ok().cloned(),
            fact,
            context,
        })
    });
    let _attempt_failure = fail_remote_attempt_after_observability(coordinator, attempt, telemetry, fact);
    debug_assert!(telemetry.accepted_events >= accepted_events_before);
    RemoteFailureObservabilityOutcome {
        immutable_log,
        exporters: telemetry_delivery,
        failure_debug,
        worker_debug,
    }
}

pub(super) fn fail_remote_attempt_after_observability(
    coordinator: &mut remote_build::RemoteCoordinatorState,
    attempt: &remote_build::RemoteProductionAttemptBinding,
    telemetry: &crunch_build::distributed::RemoteTelemetryBuffer,
    fact: remote_build::RemoteProductionTelemetryFact,
) -> Option<Result<(), String>> {
    debug_assert!(!attempt.job_id.as_str().is_empty());
    debug_assert!(!attempt.attempt_id.as_str().is_empty());
    if matches!(
        fact,
        remote_build::RemoteProductionTelemetryFact::StaleFenceRejected
            | remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
    ) {
        return None;
    }
    let fail = if fact == remote_build::RemoteProductionTelemetryFact::OutputRejected {
        remote_build::fail_remote_production_attempt_terminal
    } else {
        remote_build::fail_remote_production_attempt
    };
    Some(fail(coordinator, attempt, telemetry.accepted_events.saturating_add(1)))
}

pub(super) fn annotate_remote_failure_error(
    error: RunError,
    observability: &RemoteFailureObservabilityOutcome,
) -> RunError {
    debug_assert!(!observability.exporters.schema.is_empty());
    debug_assert!(observability.exporters.events_received >= observability.exporters.events_dropped);
    if let Err(log_error) = &observability.immutable_log {
        tracing::debug!(error = %log_error, "remote failure immutable log unavailable");
    }
    let Some(Ok(debug)) = observability.failure_debug.as_ref() else {
        return error;
    };
    let worker = observability
        .worker_debug
        .as_ref()
        .map_or_else(String::new, remote_failure_debug::RemoteWorkerFailureDebugReport::render_fields);
    RunError::Internal(format!(
        "{error}; bundle_ref={}; capture_outcome={}; cleanup_status={}; immutable_log_available={}; non_claim={}{}",
        debug.bundle_ref,
        debug.capture_outcome_code,
        debug.cleanup_status_code,
        debug.immutable_log_available,
        debug.non_claim,
        worker,
    ))
}

pub(super) fn publish_remote_failure_debug_observability(
    state_dir: &Path,
    attempt: &remote_build::RemoteProductionAttemptBinding,
    immutable_log: Option<remote_build::RemoteAttemptLogControlSummary>,
    fact: remote_build::RemoteProductionTelemetryFact,
    context: RemoteFailureDebugEmissionContext<'_>,
) -> Result<remote_failure_debug::RemoteFailureDebugPublishOutcome, String> {
    debug_assert!(!context.route_class.is_empty());
    debug_assert!(context.created_unix_s > 0);
    let (failure_phase, failure_reason_code, transfer_status_class, admission_status_class) =
        remote_failure_debug_fact_classes(fact);
    remote_failure_debug::publish_remote_failure_debug_bundle(remote_failure_debug::RemoteFailureDebugPublishRequest {
        state_dir,
        capture_root: None,
        facts: remote_failure_debug::RemoteFailureDebugSourceFacts {
            request: context.request.clone(),
            attempt: attempt.clone(),
            immutable_log,
            route_class: context.route_class.to_string(),
            worker_capability_classes: vec!["fenced-output-admission".to_string(), "framed-stdio".to_string()],
            sandbox_policy_class: "remote-builder-policy".to_string(),
            network_policy_class: "remote-builder-policy".to_string(),
            transfer_status_class: transfer_status_class.to_string(),
            admission_status_class: admission_status_class.to_string(),
            workspace_mode: crunch_build::distributed::RemoteFailureWorkspaceMode::Ephemeral,
            failure_phase,
            failure_reason_code: failure_reason_code.to_string(),
            cleanup_status_code: "cleanup-not-observed".to_string(),
            created_unix_s: context.created_unix_s,
        },
        policy: context.policy.clone(),
    })
}

pub(crate) fn standard_remote_transfer_policy() -> crunch_build::distributed::RemoteTransferPolicy {
    crunch_build::distributed::RemoteTransferPolicy {
        chunk_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHUNK_BYTES,
        in_flight_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IN_FLIGHT_BYTES,
        in_flight_chunks_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IN_FLIGHT_CHUNKS,
        buffered_chunks_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_BUFFERED_CHUNKS,
        artifact_count_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_ARTIFACTS,
        chunk_count_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHUNKS,
        total_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_TOTAL_BYTES,
        checkpoint_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHECKPOINT_BYTES,
        idle_progress_steps_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IDLE_PROGRESS_STEPS,
        replay_rounds_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_REPLAY_ROUNDS,
        control_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CONTROL_BYTES,
    }
}

pub(super) fn standard_scheduling_policy() -> crunch_build::scheduling::SchedulingPolicy {
    crunch_build::scheduling::SchedulingPolicy {
        schema: crunch_build::scheduling::SCHEDULING_POLICY_SCHEMA.to_string(),
        policy_id: crunch_build::scheduling::DEFAULT_SCHEDULING_POLICY_ID.to_string(),
        preference_order: vec![
            crunch_build::scheduling::PreferenceField::KnownGraph,
            crunch_build::scheduling::PreferenceField::ResourceFit,
            crunch_build::scheduling::PreferenceField::LocalityTransfer,
        ],
        aged_after_epochs: crunch_build::scheduling::DEFAULT_AGED_AFTER_EPOCHS,
        protected_after_epochs: crunch_build::scheduling::DEFAULT_PROTECTED_AFTER_EPOCHS,
    }
}

pub(crate) fn empty_remote_telemetry_buffer() -> crunch_build::distributed::RemoteTelemetryBuffer {
    crunch_build::distributed::RemoteTelemetryBuffer {
        events: Vec::new(),
        accepted_events: 0,
        dropped_events: 0,
        last_drop_reason: None,
    }
}

pub(super) fn remote_failure_debug_fact_classes(
    fact: remote_build::RemoteProductionTelemetryFact,
) -> (crunch_build::distributed::RemoteFailureDebugPhase, &'static str, &'static str, &'static str) {
    use crunch_build::distributed::RemoteFailureDebugPhase;
    match fact {
        remote_build::RemoteProductionTelemetryFact::StaleFenceRejected => {
            (RemoteFailureDebugPhase::OutputAdmission, "stale-fence-rejected", "not-available", "rejected")
        }
        remote_build::RemoteProductionTelemetryFact::ExecutionFailed => {
            (RemoteFailureDebugPhase::Execution, "execution-failed", "complete", "not-admitted")
        }
        remote_build::RemoteProductionTelemetryFact::OutputRejected => {
            (RemoteFailureDebugPhase::OutputAdmission, "output-rejected", "complete", "rejected")
        }
        remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false } => {
            (RemoteFailureDebugPhase::InputTransfer, "transfer-cutoff", "interrupted", "not-available")
        }
        _ => (RemoteFailureDebugPhase::Route, "unsupported-failure-fact", "not-available", "not-available"),
    }
}

pub(crate) struct PreparedRemoteDispatch {
    pub(crate) plan: remote_build::RemoteClientDispatchPlan,
    pub(crate) attempt: remote_build::RemoteProductionAttemptBinding,
    pub(crate) telemetry: crunch_build::distributed::RemoteTelemetryBuffer,
    pub(crate) telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
    pub(crate) request: remote_build::ConcreteBuildRequest,
    pub(crate) _endpoint_admission: remote_build::endpoint::EndpointAdmissionGuard,
}

pub(crate) struct RemoteDispatchPreparationInput<'a> {
    pub(crate) selection: &'a RemoteBuildSelection,
    pub(crate) state_dir: &'a Path,
    pub(crate) coordinator: &'a mut remote_build::RemoteCoordinatorState,
    pub(crate) input: remote_build::RemoteClientDerivationInput,
    pub(crate) priority_competing_goal_count: Option<u32>,
    pub(crate) resource_requirements: Option<&'a remote_build::RemoteResourceRequirements>,
}

pub(crate) struct RemoteDispatchExecutionInput<'a> {
    pub(crate) selection: &'a RemoteBuildSelection,
    pub(crate) state_dir: &'a Path,
    pub(crate) store: &'a mut crunch_store::StoreHandle,
    pub(crate) coordinator: &'a mut remote_build::RemoteCoordinatorState,
    pub(crate) prepared: &'a mut PreparedRemoteDispatch,
}

pub(super) struct RemoteLiveBuildObservation {
    owner_run_id: String,
    owned_jobs: std::collections::BTreeSet<crunch_remote_core::attempt::RemoteJobId>,
    owned_requests: std::collections::BTreeSet<String>,
    present_workers: std::collections::BTreeSet<String>,
    publisher: remote_build::live_state::producer::BestEffortLivePublisher,
    degraded_reported: bool,
}

impl RemoteLiveBuildObservation {
    fn start() -> Result<Option<Self>, RunError> {
        let Some(socket) = build_cmd::configured_live_socket()? else {
            return Ok(None);
        };
        let nonce = match remote_build::remote_live_owner_nonce() {
            Ok(nonce) => nonce,
            Err(error) => {
                eprintln!("live build observation degraded: owner nonce unavailable: {error}");
                return Ok(None);
            }
        };
        let owner_run_id = format!("remote-{}-{nonce}", std::process::id());
        let publisher =
            match remote_build::live_state::producer::BestEffortLivePublisher::new_empty(socket, owner_run_id.as_str())
            {
                Ok(publisher) => publisher,
                Err(error) => {
                    eprintln!("live build observation degraded: invalid owner: {error:?}");
                    return Ok(None);
                }
            };
        Ok(Some(Self {
            owner_run_id,
            owned_jobs: std::collections::BTreeSet::new(),
            owned_requests: std::collections::BTreeSet::new(),
            // Configured registration is not evidence of an active worker session.
            present_workers: std::collections::BTreeSet::new(),
            publisher,
            degraded_reported: false,
        }))
    }

    fn observe(&mut self, state: &remote_build::RemoteCoordinatorState) {
        if self.degraded_reported {
            return;
        }
        let snapshot = remote_build::live_state::normalize_remote_live_facts_for_requests(
            &self.owner_run_id,
            state,
            &self.present_workers,
            &self.owned_jobs,
            &self.owned_requests,
        );
        let observation = snapshot.and_then(|snapshot| self.publisher.observe(snapshot));
        match observation {
            Ok(remote_build::live_state::producer::LivePublisherObservation::Degraded(reason)) => {
                eprintln!("live build observation degraded: {reason:?}");
                self.degraded_reported = true;
            }
            Err(error) => {
                eprintln!("live build observation degraded: {error:?}");
                self.publisher.finish();
                self.degraded_reported = true;
            }
            _ => {}
        }
    }

    fn report_degraded(&mut self) {
        if self.degraded_reported {
            return;
        }
        if let remote_build::live_state::producer::LivePublisherStatus::Degraded(reason) = self.publisher.status() {
            eprintln!("live build observation degraded: {reason:?}");
            self.degraded_reported = true;
        }
    }
}

pub(super) struct RemoteDispatchStepInput<'a> {
    selection: &'a RemoteBuildSelection,
    state_dir: &'a Path,
    store: &'a mut crunch_store::StoreHandle,
    live: &'a mut Option<RemoteLiveBuildObservation>,
    input: remote_build::RemoteClientDerivationInput,
    priority_competing_goal_count: Option<u32>,
}

async fn run_single_remote_dispatch_step(
    step: RemoteDispatchStepInput<'_>,
) -> Result<remote_build::RemoteClientImportedBuild, RunError> {
    let RemoteDispatchStepInput {
        selection,
        state_dir,
        store,
        live,
        input,
        priority_competing_goal_count,
    } = step;
    debug_assert!(!state_dir.as_os_str().is_empty());
    debug_assert!(!selection.options.builder.endpoint_id.is_empty());
    let coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(state_dir).map_err(RunError::Internal)?;
    let mut coordinator = remote_build::load_coordinator_state(state_dir)?;
    let mut prepared = prepare_remote_dispatch(RemoteDispatchPreparationInput {
        selection,
        state_dir,
        coordinator: &mut coordinator,
        input,
        priority_competing_goal_count,
        resource_requirements: selection.resource_requirements.as_ref(),
    })?;
    if let Some(observer) = live.as_mut() {
        observer.owned_jobs.insert(prepared.attempt.job_id.clone());
        observer.owned_requests.insert(prepared.request.request_id.clone());
        observer.observe(&coordinator);
    }
    drop(coordinator_guard);
    let accepted_build = execute_remote_dispatch(RemoteDispatchExecutionInput {
        selection,
        state_dir,
        store,
        coordinator: &mut coordinator,
        prepared: &mut prepared,
    })
    .await;
    if let Some(observer) = live.as_mut() {
        observer.observe(&coordinator);
    }
    accepted_build
}

async fn run_remote_build_dispatches_async(
    batch: RemoteDispatchBatchInput<'_>,
) -> Result<remote_build::RemoteClientBuildReport, RunError> {
    let RemoteDispatchBatchInput {
        selection,
        inputs,
        output_dir,
        state_dir,
        store_prefix,
        backend,
    } = batch;
    assert!(store_prefix.starts_with('/'));
    assert_eq!(store_prefix, selection.options.store_prefix);
    crunch_store::StoreConfig::new(
        backend,
        state_dir.to_path_buf(),
        output_dir.to_path_buf(),
        store_prefix.to_string(),
    )
    .preflight_backend_identity()
    .map_err(|error| RunError::Internal(format!("opening local store for remote build dispatch: {error}")))?;
    let mut store = open_remote_dispatch_store(output_dir, state_dir, store_prefix, backend).await?;
    let priority_plan = plan_remote_dispatch_priority(selection, &inputs)?;
    let competing_goal_count = priority_plan.evidence.competing_goal_count;
    let mut live = RemoteLiveBuildObservation::start()?;
    let mut input_slots = inputs.into_iter().map(Some).collect::<Vec<_>>();
    let mut accepted_builds = Vec::with_capacity(input_slots.len());
    for (priority_index, selected_input_index) in priority_plan.ordered_input_indices.iter().enumerate() {
        let selected_slot = usize::try_from(*selected_input_index)
            .map_err(|_| RunError::Internal("remote root index does not fit in usize".to_string()))?;
        let input = input_slots
            .get_mut(selected_slot)
            .and_then(Option::take)
            .ok_or_else(|| RunError::Internal("remote priority selected missing input".to_string()))?;
        let accepted_build = run_single_remote_dispatch_step(RemoteDispatchStepInput {
            selection,
            state_dir,
            store: &mut store,
            live: &mut live,
            input,
            priority_competing_goal_count: (priority_index == 0).then_some(competing_goal_count),
        })
        .await?;
        accepted_builds.push(accepted_build);
    }
    if let Some(observer) = live.as_mut() {
        observer.report_degraded();
    }
    assert_eq!(accepted_builds.len(), input_slots.len());
    assert!(input_slots.iter().all(Option::is_none));
    Ok(remote_build::RemoteClientBuildReport {
        schema: REMOTE_CLIENT_BUILD_REPORT_SCHEMA.to_string(),
        builder: selection.options.builder.endpoint_id.clone(),
        store_prefix: store_prefix.to_string(),
        priority_decisions: vec![priority_plan.evidence],
        imported: accepted_builds,
    })
}

/// Whether one imported remote output carries the evidence an import claims.
///
/// An imported output is only worth reporting when it has a logical path, a
/// signing key that bound its PathInfo, and the artifact attestation digest the
/// import recorded. An import that admitted an unsigned or unattested output
/// would otherwise report a successful remote build.
pub(super) fn is_evidenced_remote_output(output: &remote_build::RemoteImportedOutput) -> bool {
    !output.logical_path.is_empty()
        && !output.path_info_signing_key_id.is_empty()
        && !output.artifact_attestation_digest_blake3.is_empty()
}

pub(super) fn classify_remote_build_imports(
    report: &remote_build::RemoteClientBuildReport,
    plan: &remote_build::operation::RemoteOperationPlan,
    expected_outputs: usize,
) -> Result<(), RunError> {
    let admitted = report.imported.iter().map(|build| build.imported.outputs.len()).sum();
    let unevidenced = report
        .imported
        .iter()
        .flat_map(|build| &build.imported.outputs)
        .filter(|output| !is_evidenced_remote_output(output))
        .count();
    remote_build::operation::classify(plan, remote_build::operation::RemoteOperationFacts::Outputs {
        expected: expected_outputs,
        admitted,
        unevidenced,
    })
}

pub(crate) async fn open_remote_dispatch_store(
    output_dir: &Path,
    state_dir: &Path,
    store_prefix: &str,
    backend: crunch_store::StoreBackend,
) -> Result<crunch_store::StoreHandle, RunError> {
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend,
        state_dir: state_dir.to_path_buf(),
        output_dir: output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: store_prefix.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: None,
    })
    .await
    .map_err(|err| RunError::Internal(format!("opening local store for remote build dispatch: {err}")))
}

pub(super) fn plan_remote_dispatch_priority(
    selection: &RemoteBuildSelection,
    inputs: &[remote_build::RemoteClientDerivationInput],
) -> Result<remote_build::RemoteRootPriorityPlan, RunError> {
    debug_assert!(selection.options.store_prefix.starts_with('/'));
    debug_assert!(!inputs.is_empty());
    let ready_roots = inputs
        .iter()
        .enumerate()
        .map(|(input_index, input)| {
            let input_index = u32::try_from(input_index)
                .map_err(|_| RunError::Internal("remote root index does not fit in u32".to_string()))?;
            let root_identity_blake3 = remote_build::remote_root_priority_identity(
                &input.label,
                &input.drv_path,
                &selection.options.store_prefix,
            )
            .map_err(RunError::Internal)?;
            Ok(remote_build::RemoteRootPriorityCandidate {
                input_index,
                root_identity_blake3,
            })
        })
        .collect::<Result<Vec<_>, RunError>>()?;
    remote_build::plan_remote_root_priority(&standard_scheduling_policy(), &ready_roots).map_err(RunError::Internal)
}

/// A fail-fast request has only this synchronous unmet-demand lifetime. Keep
/// the original admission error authoritative even if observation is absent.
pub(super) fn publish_unplaced_remote_demand(
    coordinator: &mut remote_build::RemoteCoordinatorState,
    request_id: &str,
) -> Option<crunch_remote_core::demand::WorkerDemand> {
    debug_assert!(!request_id.is_empty());
    let demand = coordinator.worker_demands.facts().find(|fact| fact.job_id == request_id)?;
    let demand = demand.clone();
    debug_assert_eq!(demand.job_id, request_id);
    let mut live = match RemoteLiveBuildObservation::start() {
        Ok(live) => live,
        Err(error) => {
            eprintln!("live build observation degraded: {error}");
            None
        }
    };
    if let Some(observer) = live.as_mut() {
        observer.owned_requests.insert(request_id.to_owned());
        observer.observe(coordinator);
    }
    remote_build::demand::retract_worker_demand(
        coordinator,
        request_id,
        crunch_remote_core::demand::Retraction::OwnerStopped,
    );
    if let Some(observer) = live.as_mut() {
        observer.observe(coordinator);
        observer.report_degraded();
    }
    Some(demand)
}

pub(super) struct RemoteDispatchAdmissionInput<'a> {
    selection: &'a RemoteBuildSelection,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    priority_competing_goal_count: Option<u32>,
    resource_requirements: Option<&'a remote_build::RemoteResourceRequirements>,
}

pub(super) fn admit_remote_dispatch_attempt(
    input: RemoteDispatchAdmissionInput<'_>,
    plan: &mut remote_build::RemoteClientDispatchPlan,
    telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
) -> Result<(remote_build::RemoteProductionAttemptBinding, crunch_build::distributed::RemoteTelemetryBuffer), RunError>
{
    debug_assert!(!input.selection.options.builder.endpoint_id.is_empty());
    debug_assert!(input.selection.worker_concurrency > 0);
    let mut telemetry = empty_remote_telemetry_buffer();
    if let Some(competing_goal_count) = input.priority_competing_goal_count {
        telemetry = remote_build::record_remote_production_telemetry(
            &telemetry,
            remote_build::RemoteProductionTelemetryFact::PrioritySelected { competing_goal_count },
            telemetry_policy,
        );
    }
    telemetry = remote_build::record_remote_production_telemetry(
        &telemetry,
        remote_build::RemoteProductionTelemetryFact::RouteSelected,
        telemetry_policy,
    );
    if let Some(requirements) = input.resource_requirements {
        plan.client.request.resource_requirements = Some(requirements.clone());
    }
    let attempt = remote_build::admit_remote_production_dispatch(
        input.coordinator,
        &plan.client.request,
        &input.selection.options.builder.endpoint_id,
        input.selection.worker_generation,
        input.selection.worker_concurrency,
        input.selection.resource_inventory.clone(),
        &plan.client.trusted_output_keys,
        input.selection.options.now_unix_s,
    )
    .map_err(|err| {
        let message = format!("remote coordinator dispatch failed: {err}");
        match publish_unplaced_remote_demand(input.coordinator, &plan.client.request.request_id) {
            Some(demand) => RunError::UnmetWorkerDemand {
                message,
                demand: Box::new(demand),
            },
            None => RunError::Internal(message),
        }
    })?;
    for fact in [
        remote_build::RemoteProductionTelemetryFact::QueueAdmitted,
        remote_build::RemoteProductionTelemetryFact::WorkerAssigned,
        remote_build::RemoteProductionTelemetryFact::FenceAccepted,
    ] {
        telemetry = remote_build::record_remote_production_telemetry(&telemetry, fact, telemetry_policy);
    }
    Ok((attempt, telemetry))
}

pub(crate) fn prepare_remote_dispatch(
    input: RemoteDispatchPreparationInput<'_>,
) -> Result<PreparedRemoteDispatch, RunError> {
    debug_assert!(!input.selection.options.builder.endpoint_id.is_empty());
    debug_assert!(input.selection.worker_concurrency > 0);
    let endpoint_binding = input
        .selection
        .options
        .endpoint_binding
        .as_ref()
        .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-config-required".into()))?;
    let endpoint_admission = input.selection.endpoint_binding_config.admit_build(
        endpoint_binding,
        unix_time_now_s()?,
        &input.selection.options.store_prefix,
    )?;
    let telemetry_policy = input.selection.telemetry.telemetry;
    let mut plan = remote_build::plan_remote_stdio_client_dispatch(input.input, &input.selection.options)
        .map_err(RunError::Internal)?;
    let (attempt, telemetry) = admit_remote_dispatch_attempt(
        RemoteDispatchAdmissionInput {
            selection: input.selection,
            coordinator: input.coordinator,
            priority_competing_goal_count: input.priority_competing_goal_count,
            resource_requirements: input.resource_requirements,
        },
        &mut plan,
        telemetry_policy,
    )?;
    remote_build::bind_remote_production_dispatch(
        &mut plan,
        attempt.clone(),
        standard_remote_transfer_policy(),
        input.selection.failure_debug.clone(),
        input.state_dir,
    )
    .map_err(|err| RunError::Internal(format!("remote production transfer binding failed: {err}")))?;
    configure_remote_dispatch_diagnostics(input.selection, &mut plan)?;
    let request = plan.client.request.clone();
    Ok(PreparedRemoteDispatch {
        plan,
        attempt,
        telemetry,
        telemetry_policy,
        request,
        _endpoint_admission: endpoint_admission,
    })
}

pub(crate) fn configure_remote_dispatch_diagnostics(
    selection: &RemoteBuildSelection,
    plan: &mut remote_build::RemoteClientDispatchPlan,
) -> Result<(), RunError> {
    remote_build::set_remote_production_telemetry_policy(&mut plan.command, selection.telemetry.telemetry)
        .map_err(RunError::Internal)?;
    if selection.trace_health.status != remote_trace_context::RemoteTraceContextStatus::Disabled {
        remote_build::set_remote_diagnostic_trace_context(&mut plan.command, selection.trace_context.clone())
            .map_err(RunError::Internal)?;
    }
    remote_test_interruption::configure_interruption(
        &mut plan.command,
        remote_test_interruption::AFTER_INPUT_CHUNKS_ENV,
        true,
    )?;
    remote_test_interruption::configure_interruption(
        &mut plan.command,
        remote_test_interruption::AFTER_OUTPUT_CHUNKS_ENV,
        false,
    )
}

pub(super) struct RemoteDispatchEffectPorts<'a> {
    selection: &'a RemoteBuildSelection,
    state_dir: &'a Path,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    attempt: &'a remote_build::RemoteProductionAttemptBinding,
    request: &'a remote_build::ConcreteBuildRequest,
    telemetry: &'a mut crunch_build::distributed::RemoteTelemetryBuffer,
    telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
}

pub(crate) async fn execute_remote_dispatch(
    input: RemoteDispatchExecutionInput<'_>,
) -> Result<remote_build::RemoteClientImportedBuild, RunError> {
    debug_assert_eq!(input.prepared.request.request_id, input.prepared.plan.client.request.request_id);
    debug_assert!(!input.prepared.plan.client.trusted_output_keys.is_empty());
    remote_build::prepare_remote_production_input_transfer(
        &input.store.owned_transfer_objects(),
        &mut input.prepared.plan.command,
        &input.prepared.request,
        input.state_dir,
    )
    .await
    .map_err(|err| RunError::Internal(format!("remote input stream preparation failed: {err}")))?;
    let prepared = &mut *input.prepared;
    let request_id = &prepared.request.request_id;
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &prepared.attempt.job_id,
            attempt_id: &prepared.attempt.attempt_id,
            fence_generation: prepared.attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Client,
    )
    .map_err(|reason| RunError::Internal(format!("remote dispatch effect identity: {reason:?}")))?;
    let mut effect_ctx = RemoteDispatchEffectPorts {
        selection: input.selection,
        state_dir: input.state_dir,
        coordinator: input.coordinator,
        attempt: &prepared.attempt,
        request: &prepared.request,
        telemetry: &mut prepared.telemetry,
        telemetry_policy: prepared.telemetry_policy,
    };
    // The transport may block for the entire build. Durable observers and
    // cancellation must be able to transact while it runs.
    let transcript = run_remote_dispatch_child(&mut effect_ctx, &prepared.plan.command, &mut session)?;
    for event in &transcript.telemetry.events {
        *effect_ctx.telemetry = crunch_build::distributed::record_remote_telemetry(
            effect_ctx.telemetry,
            event.clone(),
            effect_ctx.telemetry_policy,
        );
    }
    let _coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(input.state_dir).map_err(RunError::Internal)?;
    *effect_ctx.coordinator = remote_build::load_coordinator_state(input.state_dir)?;
    let (admission, output_admission) = admit_remote_dispatch_outputs(
        &mut effect_ctx,
        input.store,
        &prepared.plan.client.trusted_output_keys,
        &mut session,
        &transcript,
    )
    .await?;
    finalize_remote_dispatch(FinalizeRemoteDispatchInput {
        effect_ctx,
        label: &prepared.plan.label,
        session: &mut session,
        transcript,
        admission,
        output_admission,
    })
}

pub(super) fn run_remote_dispatch_child(
    effect_ctx: &mut RemoteDispatchEffectPorts<'_>,
    command: &remote_build::RemoteStdioCommand,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<remote_build::RemoteStdioTranscript, RunError> {
    match remote_build::run_stdio_remote_child(command, &effect_ctx.request.request_id, session) {
        Ok(transcript) => Ok(transcript),
        Err(error) => {
            let _coordinator_guard = remote_build::RemoteCoordinatorMutationGuard::acquire_wait(effect_ctx.state_dir)
                .map_err(RunError::Internal)?;
            *effect_ctx.coordinator = remote_build::load_coordinator_state(effect_ctx.state_dir)?;
            let failure_fact = remote_protocol_failure_fact(&error.to_string());
            let failure_observability = record_remote_failure_observability(RemoteFailureObservabilityInput {
                export_config: &effect_ctx.selection.telemetry,
                telemetry_policy: effect_ctx.telemetry_policy,
                state_dir: effect_ctx.state_dir,
                coordinator: effect_ctx.coordinator,
                attempt: effect_ctx.attempt,
                telemetry: effect_ctx.telemetry,
                fact: failure_fact,
                debug_context: Some(RemoteFailureDebugEmissionContext {
                    policy: &effect_ctx.selection.failure_debug,
                    request: effect_ctx.request,
                    route_class: &effect_ctx.selection.options.builder.endpoint_id,
                    created_unix_s: effect_ctx.selection.options.now_unix_s,
                    worker_debug: remote_failure_debug::parse_remote_worker_failure_debug_report(&error.to_string()),
                }),
            });
            Err(annotate_remote_failure_error(error, &failure_observability))
        }
    }
}

pub(super) fn record_output_rejection_observability(
    effect_ctx: &mut RemoteDispatchEffectPorts<'_>,
    message: String,
) -> RunError {
    debug_assert!(!message.is_empty());
    debug_assert!(!effect_ctx.request.request_id.is_empty());
    let failure_observability = record_remote_failure_observability(RemoteFailureObservabilityInput {
        export_config: &effect_ctx.selection.telemetry,
        telemetry_policy: effect_ctx.telemetry_policy,
        state_dir: effect_ctx.state_dir,
        coordinator: effect_ctx.coordinator,
        attempt: effect_ctx.attempt,
        telemetry: effect_ctx.telemetry,
        fact: remote_build::RemoteProductionTelemetryFact::OutputRejected,
        debug_context: Some(RemoteFailureDebugEmissionContext {
            policy: &effect_ctx.selection.failure_debug,
            request: effect_ctx.request,
            route_class: &effect_ctx.selection.options.builder.endpoint_id,
            created_unix_s: effect_ctx.selection.options.now_unix_s,
            worker_debug: None,
        }),
    });
    annotate_remote_failure_error(RunError::Internal(message), &failure_observability)
}

async fn admit_remote_dispatch_outputs(
    effect_ctx: &mut RemoteDispatchEffectPorts<'_>,
    store: &mut crunch_store::StoreHandle,
    trusted_output_keys: &[String],
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    transcript: &remote_build::RemoteStdioTranscript,
) -> Result<(remote_build::RemoteOutputAdmissionReport, remote_build::RemoteOutputImportReport), RunError> {
    debug_assert!(!trusted_output_keys.is_empty());
    let admission = match remote_build::admit_fenced_remote_stdio_output(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        true,
        effect_ctx.request,
        trusted_output_keys,
        transcript,
        effect_ctx.selection.options.now_unix_s,
    ) {
        Ok(admission) => admission,
        Err(error) => {
            return Err(record_output_rejection_observability(
                effect_ctx,
                format!("remote output import admission failed: {error}"),
            ));
        }
    };
    let output_admission =
        match remote_build::import_admitted_remote_stdio_outputs(remote_build::AdmittedRemoteStdioOutputImportInput {
            session,
            store,
            request: effect_ctx.request,
            admission: &admission,
            transcript,
            is_root: true,
            root_source: Some(crunch_store::GcRootSource::Build),
        })
        .await
        {
            Ok(output_admission) => output_admission,
            Err(error) => {
                return Err(record_output_rejection_observability(
                    effect_ctx,
                    format!("remote output import failed: {error}"),
                ));
            }
        };
    debug_assert_eq!(admission.request_id, effect_ctx.request.request_id);
    debug_assert_eq!(output_admission.request_id, effect_ctx.request.request_id);
    Ok((admission, output_admission))
}

pub(super) struct FinalizeRemoteDispatchInput<'a> {
    effect_ctx: RemoteDispatchEffectPorts<'a>,
    label: &'a str,
    session: &'a mut crunch_remote_core::effect::EffectSession<'a>,
    transcript: remote_build::RemoteStdioTranscript,
    admission: remote_build::RemoteOutputAdmissionReport,
    output_admission: remote_build::RemoteOutputImportReport,
}

pub(super) fn export_final_dispatch_telemetry(
    effect_ctx: &mut RemoteDispatchEffectPorts<'_>,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    telemetry: &crunch_build::distributed::RemoteTelemetryBuffer,
) -> Result<
    (
        Option<remote_build::RemoteAttemptLogControlSummary>,
        remote_telemetry_export::RemoteTelemetryAdapterHealth,
        remote_telemetry_export::RemoteTelemetryExportReport,
    ),
    RunError,
> {
    debug_assert!(!effect_ctx.request.request_id.is_empty());
    let immutable_log_result = remote_build::append_remote_production_observability_log(
        session,
        &effect_ctx.request.request_id,
        effect_ctx.coordinator,
        effect_ctx.attempt,
        telemetry,
    );
    let is_root_session_used = immutable_log_result.is_ok();
    let (immutable_log, immutable_log_health) = remote_immutable_log_health(immutable_log_result);
    let telemetry_delivery = if is_root_session_used {
        remote_build::export_remote_production_telemetry(
            session,
            &effect_ctx.request.request_id,
            &effect_ctx.selection.telemetry,
            &telemetry.events,
        )
    } else {
        let mut telemetry_sender = crunch_remote_core::effect::EffectSession::for_actor_attempt(
            &effect_ctx.request.request_id,
            crunch_remote_core::effect::RemoteEffectBinding {
                job_id: &effect_ctx.attempt.job_id,
                attempt_id: &effect_ctx.attempt.attempt_id,
                fence_generation: effect_ctx.attempt.fence_generation,
            },
            crunch_remote_core::effect::EffectActor::TelemetryExport,
        )
        .map_err(|reason| RunError::Internal(format!("validated remote completed telemetry identity: {reason:?}")))?;
        remote_build::export_remote_production_telemetry(
            &mut telemetry_sender,
            &effect_ctx.request.request_id,
            &effect_ctx.selection.telemetry,
            &telemetry.events,
        )
    };
    debug_assert!(!telemetry_delivery.schema.is_empty());
    Ok((immutable_log, immutable_log_health, telemetry_delivery))
}

pub(super) fn finalize_remote_dispatch(
    input: FinalizeRemoteDispatchInput<'_>,
) -> Result<remote_build::RemoteClientImportedBuild, RunError> {
    let FinalizeRemoteDispatchInput {
        mut effect_ctx,
        label,
        session,
        transcript,
        admission,
        output_admission,
    } = input;
    debug_assert_eq!(admission.request_id, effect_ctx.request.request_id);
    debug_assert_eq!(output_admission.request_id, effect_ctx.request.request_id);
    debug_assert!(!output_admission.outputs.is_empty());
    let telemetry = remote_build::record_remote_production_telemetry(
        effect_ctx.telemetry,
        remote_build::RemoteProductionTelemetryFact::OutputAdmitted,
        effect_ctx.telemetry_policy,
    );
    let completed_unix_s =
        remote_build::remote_cli_now_unix_s(&effect_ctx.request.request_id).map_err(RunError::Internal)?;
    remote_build::gateway::record_result(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        &admission.output_digest_blake3,
        &admission.outputs,
        completed_unix_s,
    )
    .map_err(RunError::Internal)?;
    remote_build::gateway::record_usage(effect_ctx.coordinator, effect_ctx.attempt, &transcript);
    remote_build::complete_remote_production_attempt(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        &admission.output_digest_blake3,
        completed_unix_s,
    )
    .map_err(|err| RunError::Internal(format!("remote coordinator completion failed: {err}")))?;
    let (immutable_log, immutable_log_health, telemetry_delivery) =
        export_final_dispatch_telemetry(&mut effect_ctx, session, &telemetry)?;
    let health = remote_build::RemoteAttemptObservabilityHealth {
        telemetry: remote_build::remote_telemetry_buffer_health(&telemetry),
        exporters: telemetry_delivery,
        trace_context: production_trace_health(effect_ctx.selection, &transcript),
        immutable_log: immutable_log_health,
        non_claim: remote_build::REMOTE_OBSERVABILITY_NON_CLAIM.to_string(),
    };
    let _health_persistence = remote_build::update_remote_production_observability_health(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        health.clone(),
    );
    Ok(remote_build::RemoteClientImportedBuild {
        label: label.to_string(),
        request_id: effect_ctx.request.request_id.clone(),
        imported: output_admission,
        observability: remote_build::RemoteAttemptObservabilityReport {
            events: telemetry.events,
            health,
            immutable_log,
        },
    })
}

pub(super) fn remote_immutable_log_health(
    result: Result<remote_build::RemoteAttemptLogControlSummary, String>,
) -> (
    Option<remote_build::RemoteAttemptLogControlSummary>,
    remote_telemetry_export::RemoteTelemetryAdapterHealth,
) {
    match result {
        Ok(summary) => (
            Some(summary),
            remote_build::remote_observability_adapter_health(
                remote_telemetry_export::RemoteTelemetryAdapterStatus::Succeeded,
                "remote-observability-log-persisted",
            ),
        ),
        Err(reason) => (
            None,
            remote_build::remote_observability_adapter_health(
                remote_telemetry_export::RemoteTelemetryAdapterStatus::Failed,
                &reason,
            ),
        ),
    }
}

pub(super) fn production_trace_health(
    selection: &RemoteBuildSelection,
    transcript: &remote_build::RemoteStdioTranscript,
) -> remote_trace_context::RemoteTraceContextHealth {
    if selection.trace_health.status != remote_trace_context::RemoteTraceContextStatus::Accepted {
        return selection.trace_health.clone();
    }
    let Some(server_health) = transcript.trace_context_health.as_ref() else {
        return remote_trace_context::RemoteTraceContextHealth {
            status: remote_trace_context::RemoteTraceContextStatus::Dropped,
            reason_code: "remote-trace-context-ack-missing".to_string(),
            context_digest_blake3: None,
            non_claim: remote_trace_context::REMOTE_TRACE_CONTEXT_NON_CLAIM.to_string(),
        };
    };
    if server_health.status != remote_trace_context::RemoteTraceContextStatus::Accepted
        || server_health.context_digest_blake3 != selection.trace_health.context_digest_blake3
    {
        return remote_trace_context::RemoteTraceContextHealth {
            status: remote_trace_context::RemoteTraceContextStatus::Dropped,
            reason_code: "remote-trace-context-ack-mismatch".to_string(),
            context_digest_blake3: None,
            non_claim: remote_trace_context::REMOTE_TRACE_CONTEXT_NON_CLAIM.to_string(),
        };
    }
    debug_assert_eq!(server_health.context_digest_blake3, selection.trace_health.context_digest_blake3);
    debug_assert_eq!(server_health.status, remote_trace_context::RemoteTraceContextStatus::Accepted);
    server_health.clone()
}

pub(crate) fn remote_client_build_json_report(
    report: &remote_build::RemoteClientBuildReport,
    file: &Path,
    output_dir: &Path,
    state_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    debug_assert!(report.store_prefix.starts_with('/'));
    debug_assert!(!file.as_os_str().is_empty());
    let outcomes = report
        .imported
        .iter()
        .map(|build| remote_client_build_outcome_json(report, build, output_dir))
        .collect::<Result<Vec<_>, _>>()?;
    let succeeded_total = remote_report_count(outcomes.len())?;
    let telemetry_take_count = usize::try_from(crunch_build::distributed::MAX_REMOTE_TELEMETRY_EVENT_CAPACITY)
        .map_err(|_| RunError::Internal("remote telemetry event capacity does not fit in usize".to_string()))?;
    let telemetry_events = report
        .imported
        .iter()
        .flat_map(|build| build.observability.events.iter().cloned())
        .take(telemetry_take_count)
        .collect::<Vec<_>>();
    let remote_observability = report
        .imported
        .iter()
        .map(|build| {
            serde_json::json!({
                "health": &build.observability.health,
                "immutable_log": &build.observability.immutable_log,
            })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({
        "schema": BUILD_JSON_REPORT_SCHEMA,
        "file": file.display().to_string(),
        "output_dir": output_dir.display().to_string(),
        "state_dir": state_dir.display().to_string(),
        "store_dir": &report.store_prefix,
        "scheduler_policy": standard_scheduling_policy(),
        "hermeticity_mode": REMOTE_BUILD_HERMETICITY_MODE,
        "hermeticity_audit_events": [],
        "build_environment_reports": [],
        "network_policy_reports": [],
        "action_result_reports": [],
        "native_dynamic_plans": [],
        "scheduler_priority_decisions": &report.priority_decisions,
        "remote_telemetry_events": telemetry_events,
        "remote_observability": remote_observability,
        "frontend_artifact_attestations": [],
        "ast_grep_structural_evidence": [],
        "ast_grep_structural_evidence_diagnostics": [],
        "cargo_build_evidence": [],
        "cargo_build_evidence_diagnostics": [],
        "diagnostic_persistence_failures": [],
        "counts": {
            "succeeded_total": succeeded_total,
            "built_total": 0,
            "cached_total": succeeded_total,
            "failed_total": 0,
        },
        "outcomes": outcomes,
        "failed": [],
        "fod_mismatches": [],
    }))
}

pub(super) fn remote_client_build_outcome_json(
    report: &remote_build::RemoteClientBuildReport,
    build: &remote_build::RemoteClientImportedBuild,
    output_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    let outputs = build
        .imported
        .outputs
        .iter()
        .map(|output| remote_client_build_output_json(report, &build.imported.transfer, output, output_dir))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(serde_json::json!({
        "drv_key": &build.request_id,
        "label": &build.label,
        "cached": true,
        "log_file": null,
        "outputs": outputs,
    }))
}

pub(super) fn remote_client_build_output_json(
    report: &remote_build::RemoteClientBuildReport,
    transfer: &remote_build::RemoteTransferReport,
    output: &remote_build::RemoteImportedOutput,
    output_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    Ok(serde_json::json!({
        "name": &output.name,
        "path": remote_client_output_path(RemoteClientOutputPathRequest {
            logical_path: &output.logical_path,
            store_prefix: &report.store_prefix,
            output_dir,
        })?,
        "artifact_attestation": {
            "logical_path": &output.logical_path,
            "path": &output.artifact_attestation_path,
        },
        "substitution": remote_client_substitution_json(transfer),
    }))
}

pub(super) fn remote_client_substitution_json(transfer: &remote_build::RemoteTransferReport) -> serde_json::Value {
    let mut fields = serde_json::Map::new();
    fields.insert("mode".to_string(), serde_json::json!(&transfer.mode_label));
    fields.insert("transferred_bytes".to_string(), serde_json::json!(transfer.transferred_bytes));
    fields.insert("reused_bytes".to_string(), serde_json::json!(transfer.reused_bytes));
    if let Some(reason) = &transfer.fallback_reason {
        fields.insert("fallback_reason".to_string(), serde_json::json!(reason));
    }
    serde_json::Value::Object(fields)
}

pub(super) struct RemoteClientOutputPathRequest<'a> {
    logical_path: &'a str,
    store_prefix: &'a str,
    output_dir: &'a Path,
}

pub(super) fn remote_client_output_path(request: RemoteClientOutputPathRequest<'_>) -> Result<String, RunError> {
    let suffix = request
        .logical_path
        .strip_prefix(request.store_prefix)
        .ok_or_else(|| RunError::Internal("remote output path has wrong store prefix".to_string()))?;
    let suffix = suffix.strip_prefix('/').unwrap_or(suffix);
    Ok(request.output_dir.join(suffix).display().to_string())
}

pub(super) fn remote_report_count(count: usize) -> Result<u32, RunError> {
    u32::try_from(count).map_err(|_| RunError::Internal("remote build report count overflow".to_string()))
}
