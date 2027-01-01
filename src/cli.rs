#![forbid(unsafe_code)]

// machine-artifact-public: eval.raw-json-output
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use crate::ambient_env;
use crate::artifact_cmd;
use crate::attest_cmd;
use crate::bootstrap;
use crate::bootstrap_operation;
use crate::bootstrap_parity;
use crate::bootstrap_pin_cmd;
use crate::bootstrap_source_root;
use crate::bootstrap_validate;
use crate::build_application;
use crate::build_cmd;
use crate::build_plan;
use crate::cache_substitution;
use crate::cargo_build_bundle_cmd;
use crate::cargo_free_self_build;
use crate::cargo_import;
use crate::cargo_import_cli;
use crate::catalog_cmd;
use crate::child_exec;
use crate::command_input;
use crate::compat_shims;
use crate::devshell_realise;
use crate::direnv_fast;
use crate::elf_dynamic_fixup_shell;
use crate::eval_daemon_cmd;
use crate::evaluation_cmd;
use crate::evaluator_budget;
use crate::expression_scratch;
use crate::filegen_cmd;
use crate::foreign_import_cmd;
use crate::full_source_provider;
use crate::full_source_rust_binding_shell;
use crate::generated_file_check;
use crate::host_environment;
use crate::iets_bridge;
use crate::log_cmd;
use crate::mantle_ux;
use crate::mantlepkgs_cmd;
use crate::native_toolchain_closure;
use crate::nickel_export;
use crate::nix_free_demo_cmd;
use crate::nix_index_db;
use crate::nixpkgs_adhoc;
use crate::operator_contract;
use crate::operator_diagnostics;
use crate::p2p_pool_offload;
use crate::pin_import;
use crate::portable_receipt;
use crate::presentation;
use crate::profile_cli;
use crate::project_build;
use crate::project_cmd;
use crate::protected_exec;
use crate::realization_routing;
use crate::release_cmd;
use crate::remote_build;
use crate::remote_failure_debug;
use crate::remote_failure_replay_identity;
use crate::remote_farm_config;
use crate::remote_service_secrets;
use crate::remote_telemetry_export;
use crate::remote_test_interruption;
use crate::remote_trace_context;
use crate::rust_plan;
use crate::rust_plan_execution;
use crate::rust_source_provider;
use crate::rust_source_provider_scratch;
use crate::self_build;
use crate::semantic_graph_cmd;
use crate::shared_rust_signing_key;
use crate::shell_cmd;
use crate::source_built_fixed_point_shell;
use crate::source_built_fixed_point_trust_report;
use crate::source_bundle;
use crate::source_root_capability;
use crate::source_root_provider_flow;
use crate::source_toolchain_closure;
use crate::stagex_provider;
use crate::store_cmd;
use crate::store_delta_cmd::StoreDeltaAction;
use crate::structured_refactor;
use crate::test_cli;
use crate::test_sentinel;
use crate::transcript_cmd;
use crate::trusted_keys;
use crate::wasm_component_cmd;
pub(crate) const EXPECTED_RUN_OUTCOME_COUNT: usize = 1;
const DEFAULT_SUBSTITUTER_COUNT: u32 = 0;
const EMPTY_TRUSTED_PUBLIC_KEY_COUNT: usize = 0;
const REMOTE_CLIENT_BUILD_REPORT_SCHEMA: &str = "mantle-remote-client-build-v1";
pub(crate) const BUILD_JSON_REPORT_SCHEMA: &str = "crunch-build-report-v1";
const REMOTE_BUILD_HERMETICITY_MODE: &str = "practical";
const REMOTE_TRANSFER_INTERRUPTION_REASON_FRAGMENT: &str = "transfer-interrupted-after-checkpoint";
const REMOTE_FAILURE_REPLAY_LEASE_SECS: u64 = 3_600;
const SOURCE_BUILT_FIXED_POINT_ELAPSED_SECONDS_MAX_DEFAULT: u64 = 86_400;
const SOURCE_BUILT_FIXED_POINT_DISK_BYTES_MAX_DEFAULT: u64 = 1_099_511_627_776;
const SOURCE_BUILT_FIXED_POINT_PROTECTED_EXEC_EVENTS_MAX_DEFAULT: u32 = 524_288;
const SOURCE_BUILT_FIXED_POINT_SOURCE_RECORDS_MAX_DEFAULT: u32 = 65_536;
const SOURCE_BUILT_FIXED_POINT_JOBS_DEFAULT: u32 = 4;
use clap::Command as ClapCommand;
use clap::CommandFactory;
use clap::Parser;
use mantle_application_contract::ApplicationOutcome;
use mantle_application_contract::CommandFamily;
use mantle_application_contract::EffectId;
use mantle_application_contract::EffectKind;
use mantle_application_contract::EffectMeasure;
use mantle_application_contract::EffectOutput;
use mantle_application_contract::EffectSpec;
use mantle_application_contract::ExpectedOutput;
use mantle_application_contract::Observation;
use mantle_application_contract::ObservationStatus;
use mantle_application_contract::ProjectOperation;
use mantle_application_contract::classify_observations;
use mantle_application_contract::plan_effects;

#[cfg(unix)]
pub(crate) use crate::build_cmd::BuildOutputMode;
use crate::build_cmd::admit_state_dir_with_observation;
use crate::build_cmd::build_import_paths;
use crate::errors::RunError;
use crate::foreign_import_cmd::ForeignImportAction;
use crate::operator_diagnostics::DoctorProfile;
use crate::operator_diagnostics::RuntimeFingerprintModeFields;

pub(crate) mod args;
mod compat_dispatch;
mod remote_dispatch;
mod ux_dispatch;

#[cfg(test)]
mod eval_cache_cli_tests;
#[cfg(test)]
mod remote_import_evidence_tests;
#[cfg(test)]
mod tests;

pub(crate) use args::Args;
pub use args::ArtifactAction;
pub(crate) use args::AspenMeshAction;
pub use args::AttestAction;
pub use args::AttestPolicyProfileArg;
pub use args::AttestVerifyAction;
pub(crate) use args::Blake3Action;
pub(crate) use args::BootstrapAction;
pub(crate) use args::BootstrapCommandArgs;
pub(crate) use args::BootstrapPinAction;
pub(crate) use args::BuildCommandArgs;
pub(crate) use args::BuildScriptPeAction;
pub(crate) use args::Command;
pub(crate) use args::CompatCommand;
pub(crate) use args::DaemonAction;
pub(crate) use args::DagAction;
pub(crate) use args::DevelopCommandArgs;
pub(crate) use args::DirenvCommand;
pub(crate) use args::ElfAction;
pub(crate) use args::EvalCommandArgs;
pub(crate) use args::FilegenCommandAction;
pub use args::GauntletReportKind;
pub(crate) use args::IdeAction;
pub(crate) use args::ImportAction;
pub(crate) use args::MountAction;
pub(crate) use args::NixIndexCommand;
pub(crate) use args::NixpkgsIndexCommand;
pub(crate) use args::OperatorContractMode;
pub(crate) use args::PinImportAction;
pub use args::ReceiptAction;
pub use args::ReceiptBundleAction;
pub(crate) use args::RefactorAction;
pub use args::ReleaseAction;
pub use args::ReleaseCreateArgs;
pub use args::ReleaseGauntletAction;
pub use args::ReleaseNixWitnessArgs;
pub use args::ReleaseReproduceArgs;
pub use args::ReleaseTransportAction;
pub use args::ReleaseVerifyArgs;
pub use args::ReleaseWitnessRebuildArgs;
pub use args::RemoteAction;
pub use args::RemoteFailureDebugAction;
pub use args::RemoteLiveAction;
pub use args::RemotePoolAction;
pub use args::RemoteServeBinding;
pub use args::RemoteServeExecutor;
pub use args::RemoteTicketAction;
pub(crate) use args::RustCacheAction;
pub(crate) use args::RustLocalCacheMode;
pub(crate) use args::RustPlanCommandArgs;
pub(crate) use args::RustSharedCacheMode;
pub(crate) use args::SelfBuildCommandArgs;
pub(crate) use args::ServeAction;
pub(crate) use args::ShellCommandArgs;
pub use args::SourceAction;
pub use args::SourceBundleAction;
pub use args::StoreAction;
pub use args::StoreArchiveAction;
pub use args::StoreArchiveFormat;
pub use args::StoreCompositionAction;
pub(crate) use args::TranscriptAction;
pub(crate) use args::WasmComponentAction;
pub(crate) use args::WatchAction;
use compat_dispatch::*;
pub(crate) use remote_dispatch::PreparedRemoteDispatch;
pub(crate) use remote_dispatch::RemoteBuildSelection;
pub(crate) use remote_dispatch::RemoteBuildSelectionInput;
pub(crate) use remote_dispatch::RemoteDispatchExecutionInput;
pub(crate) use remote_dispatch::RemoteDispatchPreparationInput;
pub(crate) use remote_dispatch::configure_remote_dispatch_diagnostics;
pub(crate) use remote_dispatch::empty_remote_telemetry_buffer;
pub(crate) use remote_dispatch::execute_remote_dispatch;
pub(crate) use remote_dispatch::open_remote_dispatch_store;
pub(crate) use remote_dispatch::prepare_remote_dispatch;
pub(crate) use remote_dispatch::remote_build_selection;
pub(crate) use remote_dispatch::remote_client_build_json_report;
pub(crate) use remote_dispatch::standard_remote_transfer_policy;
use remote_dispatch::*;
use ux_dispatch::*;

pub(crate) fn unix_time_now_s() -> Result<u64, RunError> {
    host_environment::unix_time_now_s()
}

fn try_rustc_wrapper_fast_path() -> Option<ExitCode> {
    if std::env::var_os("MANTLE_RUSTC_WRAP_ACTIVE").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.len() < 2 {
        return None;
    }
    let rustc_bin = &raw_args[1];
    let rustc_args = &raw_args[2..];
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let peers = std::env::var_os("MANTLE_RUSTC_WRAP_PEERS").filter(|v| !v.is_empty()).map(PathBuf::from);
    let host = std::env::var("MANTLE_RUSTC_WRAP_HOST").ok().filter(|v| !v.is_empty());
    let skip_local_cache = std::env::var_os("MANTLE_RUSTC_WRAP_SKIP_LOCAL")
        .as_deref()
        .is_some_and(|v| v == std::ffi::OsStr::new("1") || v == std::ffi::OsStr::new("true"));
    match crate::nix_accel_cmd::run_rustc_fleet_wrap(
        &cwd,
        rustc_bin,
        rustc_args,
        peers.as_deref(),
        host.as_deref(),
        None,
        skip_local_cache,
    ) {
        Ok(res) => {
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(&res.stdout);
            let _ = std::io::stderr().write_all(&res.stderr);
            Some(ExitCode::from(u8::try_from(res.exit_code).unwrap_or(1)))
        }
        Err(err) => {
            eprintln!("mantle rustc wrapper error: {err}");
            Some(ExitCode::from(1))
        }
    }
}

pub fn main() -> ExitCode {
    if let Some(code) = try_rustc_wrapper_fast_path() {
        return code;
    }
    if let Some(code) = try_fast_direnv_export_main() {
        return code;
    }
    if let Some(code) = crate::ca_store_cmd::try_main() {
        return code;
    }
    if let Some(code) = crate::ca_tree_cmd::try_dispatch_tree_cli() {
        return code;
    }
    if let Some(code) = crate::ca_hyperstore_cmd::try_hyperstore_cli_main() {
        return code;
    }
    if let Some(code) = crate::ca_receipt_cmd::try_dispatch_ca_receipt_cli() {
        return code;
    }
    if let Some(code) = crate::ca_root_cmd::try_dispatch_ca_root_main() {
        return code;
    }
    if let Some(code) = crate::ucan_cmd::try_ucan_cli_main() {
        return code;
    }
    let raw_args: Vec<String> = std::env::args().collect();
    let mut args = Args::parse();
    debug_assert!(std::env::args_os().len() >= 1);
    if !args.nix_compat && crate::ux_packages::should_auto_enable_nix_compat(&raw_args) {
        args.nix_compat = true;
    }
    if has_conflicting_machine_output_modes(&args) {
        eprintln!("error: '--evaluation-stream' cannot be used with '--json'");
        return ExitCode::from(2);
    }
    let _tracing_guard = init_tracing(&args);

    let is_json_error_output = args.json;
    debug_assert_eq!(is_json_error_output, args.json);

    match run(args) {
        Ok(()) => ExitCode::from(0),
        Err(error) => {
            let rendered = if is_json_error_output {
                error.format_json()
            } else {
                use std::io::IsTerminal as _;
                let system = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
                let index_path = crate::nix_index_db::default_nix_index_path(&system);
                let diag = crate::ux_diagnostics::diagnose_run_error(&error, index_path.as_deref());
                crate::ux_diagnostics::render_diagnostic(&diag, std::io::stderr().is_terminal())
            };
            if !rendered.is_empty() {
                eprintln!("{rendered}");
            }
            error.exit_code()
        }
    }
}

fn has_conflicting_machine_output_modes(args: &Args) -> bool {
    args.json && matches!(&args.command, Command::Build { opts, .. } if opts.evaluation_stream)
}

struct ComponentSpanLayer {
    collector: crunch_store::observability::ComponentSpanCollector,
}

impl ComponentSpanLayer {
    fn new(collector: crunch_store::observability::ComponentSpanCollector) -> Self {
        Self { collector }
    }
}

impl<S> tracing_subscriber::Layer<S> for ComponentSpanLayer
where S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let parent_raw_id = if let Some(parent) = attrs.parent() {
            Some(parent.into_u64())
        } else if attrs.is_contextual() {
            ctx.current_span().id().map(tracing::span::Id::into_u64)
        } else {
            None
        };
        self.collector.on_new_span(id.into_u64(), attrs, parent_raw_id);
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.collector.on_record(id.into_u64(), values);
    }

    fn on_enter(&self, id: &tracing::span::Id, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.collector.on_enter(id.into_u64());
    }

    fn on_exit(&self, id: &tracing::span::Id, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.collector.on_exit(id.into_u64());
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::ERROR
            && let Some(current_id) = ctx.current_span().id()
        {
            self.collector.mark_span_error(current_id.into_u64());
        }
    }

    fn on_close(&self, id: tracing::span::Id, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.collector.on_close(id.into_u64());
    }
}

fn resolve_tracing_level(args: &Args) -> tracing::Level {
    args.log_level
        .as_deref()
        .map(|value| value.parse().unwrap_or(tracing::Level::INFO))
        .unwrap_or(if args.verbose {
            tracing::Level::DEBUG
        } else {
            tracing::Level::WARN
        })
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes"))
}

fn build_otel_targets_filter(include_castore: bool) -> tracing_subscriber::filter::Targets {
    let mut targets = tracing_subscriber::filter::Targets::new()
        .with_default(tracing::Level::INFO)
        .with_target("crunch_build", tracing::Level::DEBUG)
        .with_target("crunch_pipeline", tracing::Level::DEBUG)
        .with_target("crunch_store", tracing::Level::DEBUG)
        .with_target("mantle", tracing::Level::DEBUG);
    if include_castore {
        targets = targets
            .with_target("snix_castore", tracing::Level::DEBUG)
            .with_target("snix_build", tracing::Level::DEBUG);
    }
    targets
}

fn init_tracing(args: &Args) -> Option<crunch_store::observability::OtelTraceGuard> {
    let otel_trace_out = std::env::var_os(crunch_store::observability::OTEL_TRACE_OUT_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let otel_summary = env_flag_enabled(crunch_store::observability::OTEL_SUMMARY_ENV);
    let emit_otel_summary = otel_summary && !args.json;
    let is_otel_requested = otel_trace_out.is_some() || emit_otel_summary;

    let is_log_requested = args.verbose || args.log_level.is_some() || ambient_env::is_rust_log_requested();
    let format = mantle_application_contract::output_format(args.json);
    let decision = mantle_application_contract::logging_decision(format, is_log_requested);
    if !decision.is_initialized && !is_otel_requested {
        return None;
    }

    let level = resolve_tracing_level(args);
    if !is_otel_requested {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env().add_directive(level.into()))
            .with_writer(std::io::stderr)
            .init();
        return None;
    }

    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let trace_headers = ambient_env::read_ambient_trace_headers();
    let collector =
        crunch_store::observability::ComponentSpanCollector::from_traceparent(trace_headers.traceparent.as_deref());
    let include_castore = env_flag_enabled(crunch_store::observability::OTEL_INCLUDE_CASTORE_ENV);
    let otel_filter = build_otel_targets_filter(include_castore);

    if decision.is_initialized {
        let fmt_filter = tracing_subscriber::EnvFilter::from_default_env().add_directive(level.into());
        let fmt_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr).with_filter(fmt_filter);
        let otel_layer = ComponentSpanLayer::new(collector.clone()).with_filter(otel_filter);
        let _ = tracing_subscriber::registry().with(fmt_layer).with(otel_layer).try_init();
    } else {
        let otel_layer = ComponentSpanLayer::new(collector.clone()).with_filter(otel_filter);
        let _ = tracing_subscriber::registry().with(otel_layer).try_init();
    }

    Some(crunch_store::observability::OtelTraceGuard::new(
        collector,
        otel_trace_out,
        otel_summary && !args.json,
    ))
}

#[derive(Debug, Clone)]
pub(crate) struct RunContext {
    pub(crate) store: PathBuf,
    pub(crate) resolved_state_dir: PathBuf,
    pub(crate) resolved_log_dir: PathBuf,
    pub(crate) store_prefix: String,
    pub(crate) store_backend: crunch_store::StoreBackend,
    pub(crate) remote_binding_config: Option<PathBuf>,
    pub(crate) remote_endpoint_admission:
        Option<std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>>,
    pub(crate) verbose: bool,
    pub(crate) json: bool,
    pub(crate) base_state_dirs: Vec<PathBuf>,
}

impl RunContext {
    pub(crate) fn store_source_admission(&self) -> Option<std::sync::Arc<dyn crunch_store::StoreSourceAdmission>> {
        self.remote_endpoint_admission
            .as_ref()
            .map(|config| std::sync::Arc::clone(config) as std::sync::Arc<dyn crunch_store::StoreSourceAdmission>)
    }

    pub(crate) fn required_remote_binding(
        &self,
    ) -> Result<&remote_build::endpoint_config::RemoteEndpointBindingConfig, RunError> {
        self.remote_endpoint_admission
            .as_deref()
            .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-config-required".into()))
    }

    /// Typed output format for the presentation boundary.
    pub(crate) fn output_format(&self) -> mantle_application_contract::OutputFormat {
        mantle_application_contract::output_format(self.json)
    }

    pub(crate) fn output_mode(&self) -> BuildOutputMode {
        if self.json {
            BuildOutputMode::Json
        } else {
            BuildOutputMode::Human
        }
    }
}

fn preflight_store_cli_capabilities(
    args: &Args,
    profile: crunch_store::StoreBackendCapabilityProfile,
) -> Result<(), RunError> {
    preflight_rust_wait_cli(args)?;
    let backend = args.store_backend.as_str();
    debug_assert!(!backend.is_empty());
    debug_assert_eq!(backend, args.store_backend.as_str());
    if matches!(&args.command, Command::Store {
        action: StoreAction::Archive {
            action: StoreArchiveAction::Import {
                format: StoreArchiveFormat::NarioV2,
                ..
            },
        },
    }) && !profile.atomic_batch_import
    {
        return Err(RunError::Build(format!("{backend}-atomic-batch-import-unsupported")));
    }
    if matches!(&args.command, Command::Store {
        action: StoreAction::RepairFinalNar { .. }
    }) && !profile.core.contains(&"store-repair-final-nar")
    {
        return Err(RunError::Build(format!("{backend}-repair-final-nar-unsupported")));
    }
    if !args.base_stores.is_empty() && !profile.overlay_composition {
        return Err(RunError::Build(format!("{backend}-overlay-unsupported")));
    }
    if matches!(&args.command, Command::RustCache { .. }) && !profile.rust_unit_cache {
        return Err(RunError::Build(format!("{backend}-rust-cache-unsupported")));
    }
    if let Command::RustPlan(rust_plan) = &args.command
        && !profile.rust_unit_cache
        && (rust_plan.local_rust_cache != RustLocalCacheMode::Off
            || rust_plan.shared_rust_cache != RustSharedCacheMode::Off)
    {
        return Err(RunError::Build(format!("{backend}-rust-cache-unsupported")));
    }
    let is_unsigned = match &args.command {
        Command::Build { opts, .. } => opts.trust_unsigned,
        Command::SelfBuild(sb) => sb.trust_unsigned,
        Command::Shell(sh) => sh.trust_unsigned,
        Command::Develop(dev) => dev.trust_unsigned,
        Command::Run { trust_unsigned, .. } => *trust_unsigned,
        Command::Store { action } => match action {
            StoreAction::Verify { trust_unsigned, .. }
            | StoreAction::Push { trust_unsigned, .. }
            | StoreAction::Pull { trust_unsigned, .. } => *trust_unsigned,
            StoreAction::Archive { action } => match action {
                StoreArchiveAction::Export { trust_unsigned, .. }
                | StoreArchiveAction::Import { trust_unsigned, .. } => *trust_unsigned,
                StoreArchiveAction::List { .. } => false,
            },
            _ => false,
        },
        Command::ForeignImport {
            action: ForeignImportAction::PrepareSources {
                nario_trust_unsigned, ..
            },
        } => *nario_trust_unsigned,
        _ => false,
    };
    if is_unsigned && !profile.unsigned_admission {
        return Err(RunError::Build(format!("{backend}-trust-unsigned-unsupported")));
    }
    Ok(())
}

fn preflight_build_rust_wait(command: &Command) -> Result<(Option<&Path>, Option<&Path>), RunError> {
    let Command::Build { opts, .. } = command else {
        return Ok((None, None));
    };
    let BuildCommandArgs {
        file,
        rust_wait_diagnostics,
        rust_wait_wrapper,
        plan,
        watch,
        builder,
        strict_hermetic,
        offline_source_manifest,
        offline_source_preflight,
        ..
    } = opts.as_ref();
    let has_proof_or_remote_flag = *plan
        || *watch
        || builder.is_some()
        || *strict_hermetic
        || offline_source_manifest.is_some()
        || *offline_source_preflight;
    if rust_wait_diagnostics.is_some() && has_proof_or_remote_flag {
        return Err(RunError::Build("Rust wait diagnostics require ordinary local non-proof execution".into()));
    }
    if rust_wait_wrapper.is_some() && rust_wait_diagnostics.is_none() {
        return Err(RunError::Build("--rust-wait-wrapper requires --rust-wait-diagnostics".into()));
    }
    if let Some(directory) = rust_wait_diagnostics {
        debug_assert!(rust_wait_diagnostics.is_some());
        let source_root = match file.as_deref() {
            Some(file) => absolute_wait_boundary(file)?.parent().map(Path::to_path_buf),
            None => Some(std::env::current_dir().map_err(|error| RunError::Internal(error.to_string()))?),
        };
        if source_root.is_some_and(|root| directory.starts_with(root)) {
            return Err(RunError::Build(
                "Rust wait diagnostics must remain outside the local recipe/source root".into(),
            ));
        }
    }
    debug_assert!(rust_wait_wrapper.is_none() || rust_wait_diagnostics.is_some());
    Ok((rust_wait_diagnostics.as_deref(), rust_wait_wrapper.as_deref()))
}

fn preflight_rust_plan_wait(command: &Command) -> Result<Option<&Path>, RunError> {
    let Command::RustPlan(rust_plan) = command else {
        return Ok(None);
    };
    let RustPlanCommandArgs {
        rust_wait_diagnostics: Some(directory),
        compiler_policy_mode,
        root,
        rustc,
        execution_output_root,
        execute_first_supported_unit,
        execute_first_dependency_chain,
        execute_target_topology,
        execute_host_artifact_topology,
        execute_topology,
        execute_dev_dependency_test_topology,
        execute_workspace_dependency_topology,
        execute_patch_source_topology,
        ..
    } = rust_plan.as_ref()
    else {
        return Ok(None);
    };
    let is_executing = *execute_first_supported_unit
        || *execute_first_dependency_chain
        || *execute_target_topology
        || *execute_host_artifact_topology
        || *execute_topology
        || *execute_dev_dependency_test_topology
        || *execute_workspace_dependency_topology
        || *execute_patch_source_topology;
    if compiler_policy_mode != "plain" || !is_executing {
        return Err(RunError::Build(
            "Native wait diagnostics require explicit absolute rustc and plain local execution".into(),
        ));
    }
    if execution_output_root.is_none() || !rustc.is_absolute() {
        return Err(RunError::Build(
            "Native wait diagnostics require explicit absolute rustc and plain local execution".into(),
        ));
    }
    debug_assert_eq!(compiler_policy_mode, "plain");
    debug_assert!(rustc.is_absolute());
    let workspace = root
        .clone()
        .unwrap_or(std::env::current_dir().map_err(|error| RunError::Internal(error.to_string()))?);
    for boundary in std::iter::once(workspace.as_path()).chain(execution_output_root.as_deref()) {
        let absolute = absolute_wait_boundary(boundary)?;
        if directory.starts_with(absolute) {
            return Err(RunError::Build(
                "Rust wait diagnostics must remain outside source and execution outputs".into(),
            ));
        }
    }
    Ok(Some(directory.as_path()))
}

fn preflight_rust_wait_cli(args: &Args) -> Result<(), RunError> {
    let (directory, wrapper) = match &args.command {
        Command::Build { .. } => preflight_build_rust_wait(&args.command)?,
        Command::RustPlan(_) => (preflight_rust_plan_wait(&args.command)?, None),
        _ => (None, None),
    };
    if let Some(directory) = directory {
        debug_assert!(!args.store.as_os_str().is_empty());
        let runtime = crunch_rustc_wrapper::waits::RuntimeOptions {
            directory: directory.to_path_buf(),
            wrapper: wrapper.map(Path::to_path_buf),
            native_units: None,
        };
        crunch_build::rust_waits::validate_runtime(&runtime).map_err(|error| RunError::Build(error.to_string()))?;
        if directory.starts_with(absolute_wait_boundary(&args.store)?) {
            return Err(RunError::Build("Rust wait diagnostics must remain outside the store".into()));
        }
        debug_assert!(!directory.starts_with(absolute_wait_boundary(&args.store)?));
    }
    Ok(())
}

fn absolute_wait_boundary(path: &Path) -> Result<PathBuf, RunError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|root| root.join(path))
            .map_err(|error| RunError::Internal(error.to_string()))?
    };
    let mut normalized = PathBuf::from("/");
    debug_assert!(normalized.is_absolute());
    for component in absolute.components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            _ => {}
        }
    }
    for ancestor in normalized.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(base) => {
                debug_assert!(base.is_absolute());
                return Ok(base
                    .join(normalized.strip_prefix(ancestor).map_err(|error| RunError::Internal(error.to_string()))?));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(RunError::Internal(error.to_string())),
        }
    }
    Err(RunError::Internal("absolute wait boundary has no filesystem root".into()))
}

fn native_wait_runtime(
    directory: Option<&Path>,
    rustc: &Path,
    policy: &rust_plan::RustCompilerPolicySelection,
) -> Result<Option<std::sync::Arc<std::sync::Mutex<rust_plan::NativeWaitRuntime>>>, RunError> {
    let Some(directory) = directory else {
        return Ok(None);
    };
    debug_assert!(!directory.as_os_str().is_empty());
    if policy.mode != rust_plan::RustCompilerPolicyMode::Plain {
        return Err(RunError::Build("Rust wait diagnostics do not support compiler-policy providers".into()));
    }
    debug_assert_eq!(policy.mode, rust_plan::RustCompilerPolicyMode::Plain);
    let options = crunch_rustc_wrapper::waits::RuntimeOptions {
        directory: directory.to_path_buf(),
        wrapper: None,
        native_units: None,
    };
    match rust_plan::NativeWaitRuntime::start(&options, rustc) {
        Ok(runtime) => Ok(Some(std::sync::Arc::new(std::sync::Mutex::new(runtime)))),
        Err(error) => {
            tracing::warn!(%error, "native Rust wait observation unavailable; ordinary execution is unchanged");
            Ok(None)
        }
    }
}

fn run(args: Args) -> Result<(), RunError> {
    run_for_platform(args, current_platform_family())
}

fn run_for_platform(args: Args, platform: mantle_portable_client_core::PlatformFamily) -> Result<(), RunError> {
    // Sub-5ms warm fast path: `mantle direnv export` / `mantle direnv hook` MUST NOT construct
    // or open any store/state/project evaluator on a cache hit. Only on a cache miss inside the
    // `compute_env` closure does `run_direnv_command` call `build_run_context`.
    if let Command::Direnv { command } = &args.command {
        return run_direnv_command(&args, command);
    }
    let ctx = build_run_context(&args)?;
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::EvaluatorWorker => return evaluator_budget::worker_main(),
        Command::EvaluatorWorkerFixture { behavior } => {
            return evaluator_budget::worker_fixture_main(behavior);
        }
        _ => {}
    }
    enforce_portable_command_admission(platform, &args.command)?;
    preflight_store_cli_capabilities(&args, args.store_backend.profile())?;
    if let Command::RemoteSecretWorker {
        manifest,
        profile,
        provider,
    } = &args.command
    {
        command_input::admit_remote_secret_worker(manifest, profile)?;
        return remote_service_secrets::run_remote_secret_worker(manifest, profile, provider);
    }
    apply_state_dir_override(&args)?;
    if !ctx.base_state_dirs.is_empty()
        && matches!(
            &args.command,
            Command::Run { .. } | Command::Shell(_) | Command::Develop(_) | Command::SelfBuild(_)
        )
    {
        crunch_store::StoreConfig::preflight_backend_identity_for(
            ctx.store_backend,
            &ctx.resolved_state_dir,
            &ctx.store_prefix,
            &ctx.base_state_dirs,
            ctx.store_source_admission().as_deref(),
        )
        .map_err(|error| RunError::Internal(format!("opening store: {error}")))?;
    }
    let physical_store_dir = ctx.store.display().to_string();
    let state_dir = ctx.resolved_state_dir.display().to_string();
    let fingerprint_request = presentation::runtime_fingerprint::RuntimeFingerprintRequest {
        is_verbose: args.verbose,
        log_level: args.log_level.as_deref(),
        format: ctx.output_format(),
        command_label: command_label(&args.command),
        logical_store_prefix: &ctx.store_prefix,
        physical_store_dir: &physical_store_dir,
        state_dir: &state_dir,
        modes: runtime_fingerprint_mode_fields(&args),
    };
    presentation::runtime_fingerprint::emit_runtime_fingerprint(&fingerprint_request)?;
    dispatch_command(&args, &ctx)
}

fn mark_test_local_route_entry() -> Result<(), RunError> {
    let sentinel_path = ambient_env::read_test_sentinel_path();
    let decision =
        mantle_application_contract::test_sentinel_decision(&mantle_application_contract::TestSentinelFacts {
            is_debug_build: cfg!(debug_assertions),
            has_sentinel_path: sentinel_path.is_some(),
        });
    if !decision.is_active {
        debug_assert!(!cfg!(debug_assertions) || sentinel_path.is_none());
        return Ok(());
    }
    let Some(path) = sentinel_path else {
        let missing_path = RunError::Internal("local-route test sentinel path disappeared".to_string());
        return Err(missing_path);
    };
    test_sentinel::publish_local_route_marker(Path::new(&path), &decision.marker_text)?;
    Ok(())
}

fn current_platform_family() -> mantle_portable_client_core::PlatformFamily {
    if cfg!(target_os = "linux") {
        return mantle_portable_client_core::PlatformFamily::Linux;
    }
    if cfg!(target_os = "macos") {
        return mantle_portable_client_core::PlatformFamily::Darwin;
    }
    if cfg!(target_os = "windows") {
        return mantle_portable_client_core::PlatformFamily::Windows;
    }
    mantle_portable_client_core::PlatformFamily::Other
}

fn enforce_portable_command_admission(
    platform: mantle_portable_client_core::PlatformFamily,
    command: &Command,
) -> Result<(), RunError> {
    if matches!(
        command,
        Command::Catalog(_)
            | Command::EvalDaemon(_)
            | Command::Compat { .. }
            | Command::Direnv { .. }
            | Command::NixpkgsIndex { .. }
            | Command::NixIndex { .. }
            | Command::MigrateFlake { .. }
            | Command::Onboard { .. }
            | Command::FastDaemon { .. }
            | Command::Watch { .. }
            | Command::Try { .. }
            | Command::Search { .. }
            | Command::Add { .. }
            | Command::Rm { .. }
            | Command::Setup { .. }
            | Command::Status
            | Command::Tree { .. }
            | Command::Diff { .. }
            | Command::Mount { .. }
            | Command::Serve { .. }
            | Command::Share { .. }
            | Command::Pull { .. }
            | Command::Elf { .. }
            | Command::Dag { .. }
            | Command::Blake3 { .. }
            | Command::Completions { .. }
            | Command::InternalComplete { .. }
            | Command::Query { .. }
            | Command::Ide { .. }
            | Command::TestCached { .. }
            | Command::Verify { .. }
            | Command::Debug { .. }
            | Command::Platform { .. }
            | Command::Daemon { .. }
            | Command::Adopt { .. }
            | Command::AspenMesh { .. }
            | Command::Plumbing
    ) {
        return Ok(());
    }
    let root = command_root(command);
    let facts = command_admission_facts(command);
    mantle_portable_client_core::admit_command(platform, root, facts)
        .map(|_| ())
        .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.detail)))
}

/// Derive portable-admission facts from the parsed command through the policy.
fn command_admission_facts(command: &Command) -> mantle_portable_client_core::AdmissionFacts {
    let request = match command {
        Command::Build { opts, .. } => mantle_application_contract::RemoteAdmissionRequest {
            is_build_command: true,
            has_builder_selection: opts.builder.is_some(),
            is_plan_requested: opts.plan,
            is_remote_command: false,
            is_serve_action: false,
        },
        Command::Remote { action } => mantle_application_contract::RemoteAdmissionRequest {
            is_build_command: false,
            has_builder_selection: false,
            is_plan_requested: false,
            is_remote_command: true,
            is_serve_action: matches!(action.as_ref(), RemoteAction::Serve { .. }),
        },
        _ => mantle_application_contract::RemoteAdmissionRequest {
            is_build_command: false,
            has_builder_selection: false,
            is_plan_requested: false,
            is_remote_command: false,
            is_serve_action: false,
        },
    };
    let facts = mantle_application_contract::remote_admission_facts(&request);
    let admission = mantle_portable_client_core::AdmissionFacts {
        remote_route_selected: facts.is_remote_route_selected,
        remote_operation_is_client: facts.is_remote_operation_client,
    };
    debug_assert_eq!(admission.remote_route_selected, facts.is_remote_route_selected);
    debug_assert_eq!(admission.remote_operation_is_client, facts.is_remote_operation_client);
    admission
}

fn command_root(command: &Command) -> &'static str {
    match command {
        Command::Build { .. } => "build",
        Command::WasmComponent { .. } => "wasm-component",
        Command::Doctor { .. } => "doctor",
        Command::OperatorContract { .. } => "__operator-contract",
        Command::Import { .. } => "import",
        Command::Profile { .. } => "profile",
        Command::Test { .. } => "test",
        Command::CargoBuildBundle { .. } => "cargo-build-bundle",
        Command::Filegen { .. } => "filegen",
        Command::Graph { .. } => "graph",
        Command::Why { .. } => "why",
        Command::Dependents { .. } => "dependents",
        Command::Refactor { .. } => "refactor",
        Command::Transcript { .. } => "transcript",
        Command::Stage0Inventory { .. } => "stage0-inventory",
        Command::NixFreeDemo { .. } => "nix-free-demo",
        Command::ForeignImport { .. } => "foreign-import",
        Command::Mantlepkgs { .. } => "mantlepkgs",
        Command::AspenMesh { .. } => "aspen-mesh",
        Command::Catalog(_) => "catalog",
        Command::Eval(_) => "eval",
        Command::EvalDaemon(_) => "eval-daemon",
        Command::EvaluatorWorker => "__evaluator-worker",
        Command::EvaluatorWorkerFixture { .. } => "__evaluator-worker-fixture",
        Command::Export { .. } => "export",
        Command::Bootstrap(_) => "bootstrap",
        Command::BootstrapPin { .. } => "bootstrap-pin",
        Command::Log { .. } => "log",
        Command::Store { .. } => "store",
        Command::Source { .. } => "source",
        Command::Receipt { .. } => "receipt",
        Command::Remote { .. } => "remote",
        Command::RemoteSecretWorker { .. } => "__remote-secret-worker",
        Command::Artifact { .. } => "artifact",
        Command::Attest { .. } => "attest",
        Command::Release { .. } => "release",
        Command::Init => "init",
        Command::Check { .. } => "check",
        Command::Show => "show",
        Command::Refresh { .. } => "refresh",
        Command::ListStale { .. } => "list-stale",
        Command::Upgrade => "upgrade",
        Command::SelfBuild(_) => "self-build",
        Command::RustCache { .. } => "rust-cache",
        Command::RustPlan(_) => "rust-plan",
        Command::Shell(_) => "shell",
        Command::Develop(_) => "develop",
        Command::Run { .. } => "run",
        Command::Compat { .. } => "compat",
        Command::Direnv { .. } => "direnv",
        Command::NixpkgsIndex { .. } => "nixpkgs-index",
        Command::NixIndex { .. } => "nix-index",
        Command::MigrateFlake { .. } => "migrate-flake",
        Command::Onboard { .. } => "onboard",
        Command::FastDaemon { .. } => "fast-daemon",
        Command::Watch { .. } => "watch",
        Command::Try { .. } => "try",
        Command::Search { .. } => "search",
        Command::Add { .. } => "add",
        Command::Rm { .. } => "rm",
        Command::Setup { .. } => "setup",
        Command::Status => "status",
        Command::Tree { .. } => "tree",
        Command::Diff { .. } => "diff",
        Command::Mount { .. } => "mount",
        Command::Serve { .. } => "serve",
        Command::Share { .. } => "share",
        Command::Pull { .. } => "pull",
        Command::Elf { .. } => "elf",
        Command::Dag { .. } => "dag",
        Command::Blake3 { .. } => "blake3",
        Command::Completions { .. } => "completions",
        Command::InternalComplete { .. } => "_complete",
        Command::Query { .. } => "query",
        Command::Ide { .. } => "ide",
        Command::TestCached { .. } => "test-cached",
        Command::Verify { .. } => "verify",
        Command::Debug { .. } => "debug",
        Command::Platform { .. } => "platform",
        Command::Daemon { .. } => "daemon",
        Command::Adopt { .. } => "adopt",
        Command::Sbom(_) => "sbom",
        Command::Workflow(_) => "workflow",
        Command::Home(_) => "home",
        Command::Wrap(_) => "wrap",
        Command::Plumbing => "plumbing",
    }
}

fn apply_state_dir_override(args: &Args) -> Result<(), RunError> {
    if let Some(state_dir) = &args.state_dir {
        host_environment::export_state_dir(state_dir)?;
    }
    Ok(())
}

fn admit_root_state_dir(args: &Args, family: CommandFamily) -> Result<PathBuf, RunError> {
    const ROOT_STATE_ENV_EFFECT: &str = "root-state-directory-environment";
    let environment_plan = if args.state_dir.is_none() {
        Some(
            plan_effects(family, &[EffectSpec {
                effect_id: ROOT_STATE_ENV_EFFECT,
                kind: EffectKind::ReadEnvironment,
                limit: EffectMeasure::Calls(3),
                expected_output: ExpectedOutput::None,
            }])
            .map_err(|error| RunError::Internal(format!("{}: root state-directory effect plan", error.code())))?,
        )
    } else {
        None
    };
    let observed = admit_state_dir_with_observation(args.state_dir.as_deref());
    if let Some(plan) = environment_plan {
        let kind = observed
            .environment_kind
            .ok_or_else(|| RunError::Internal("root state-directory environment read was not observed".to_string()))?;
        if observed.environment_reads == 0 {
            return Err(RunError::Internal("root state-directory environment read count was zero".to_string()));
        }
        let outcome = classify_observations(&plan, &[Observation {
            effect_id: EffectId(ROOT_STATE_ENV_EFFECT.to_string()),
            kind,
            status: ObservationStatus::Succeeded,
            output: EffectOutput::None,
            usage: EffectMeasure::Calls(observed.environment_reads),
            diagnostics_code: None,
        }]);
        if outcome != ApplicationOutcome::Completed {
            return Err(RunError::Internal(format!(
                "root state-directory environment observations were inconsistent: {outcome:?}"
            )));
        }
        debug_assert_eq!(outcome, ApplicationOutcome::Completed);
    } else if observed.environment_kind.is_some() || observed.environment_reads != 0 {
        return Err(RunError::Internal("explicit state-directory override unexpectedly read environment".to_string()));
    }
    observed.resolved.map_err(|error| RunError::Internal(error.to_string()))
}

/// Plan the root environment read before the state-directory port executes.
/// An explicit CLI override performs no environment read and needs no such effect.
fn build_run_context(args: &Args) -> Result<RunContext, RunError> {
    let family = match &args.command {
        Command::OperatorContract { .. } => CommandFamily::Planning,
        Command::Catalog(_) => CommandFamily::Planning,
        Command::EvalDaemon(_) => CommandFamily::Evaluation,
        Command::EvaluatorWorker | Command::EvaluatorWorkerFixture { .. } => CommandFamily::Evaluation,
        Command::RemoteSecretWorker { .. } => CommandFamily::RemoteExecution,
        Command::BootstrapPin { .. } => CommandFamily::Bootstrap,
        Command::Compat { .. }
        | Command::Direnv { .. }
        | Command::NixpkgsIndex { .. }
        | Command::NixIndex { .. }
        | Command::MigrateFlake { .. }
        | Command::Onboard { .. }
        | Command::FastDaemon { .. }
        | Command::Watch { .. }
        | Command::Try { .. }
        | Command::Search { .. }
        | Command::Add { .. }
        | Command::Rm { .. }
        | Command::Setup { .. }
        | Command::Status
        | Command::Tree { .. }
        | Command::Diff { .. }
        | Command::Mount { .. }
        | Command::Serve { .. }
        | Command::Share { .. }
        | Command::Pull { .. }
        | Command::Elf { .. }
        | Command::Dag { .. }
        | Command::Blake3 { .. }
        | Command::Completions { .. }
        | Command::InternalComplete { .. }
        | Command::Query { .. }
        | Command::Ide { .. }
        | Command::TestCached { .. }
        | Command::Verify { .. }
        | Command::Debug { .. }
        | Command::Platform { .. }
        | Command::Daemon { .. }
        | Command::Adopt { .. }
        | Command::AspenMesh { .. }
        | Command::Sbom(_)
        | Command::Workflow(_)
        | Command::Home(_)
        | Command::Wrap(_)
        | Command::Plumbing => CommandFamily::Realization,
        command => CommandFamily::of_root(command_root(command))
            .ok_or_else(|| RunError::Internal("unclassified root environment command".to_string()))?,
    };
    let resolved_state_dir = admit_root_state_dir(args, family)?;
    let resolved_log_dir = admit_root_log_dir(&resolved_state_dir, family)?;
    let store_prefix = resolve_store_prefix(args);
    let remote_endpoint_admission = args
        .remote_binding_config
        .as_deref()
        .map(remote_build::endpoint_config::RemoteEndpointBindingConfig::load)
        .transpose()?
        .map(std::sync::Arc::new);
    debug_assert!(!store_prefix.is_empty(), "store_prefix must not be empty");
    debug_assert!(store_prefix.starts_with('/'), "store_prefix must be absolute");
    Ok(RunContext {
        store: args.store.clone(),
        resolved_state_dir,
        resolved_log_dir,
        store_prefix,
        store_backend: args.store_backend,
        remote_binding_config: args.remote_binding_config.clone(),
        remote_endpoint_admission,
        verbose: args.verbose,
        json: args.json,
        base_state_dirs: args.base_stores.clone(),
    })
}

/// Observe and classify the only CRUNCH_LOG_DIR read before command effects.
fn admit_root_log_dir(state_dir: &Path, family: CommandFamily) -> Result<PathBuf, RunError> {
    const ROOT_LOG_ENV_EFFECT: &str = "root-build-log-environment";
    debug_assert!(!state_dir.as_os_str().is_empty());
    let plan = plan_effects(family, &[EffectSpec {
        effect_id: ROOT_LOG_ENV_EFFECT,
        kind: EffectKind::ReadEnvironment,
        limit: EffectMeasure::Calls(1),
        expected_output: ExpectedOutput::None,
    }])
    .map_err(|error| RunError::Internal(format!("{}: root log-directory effect plan", error.code())))?;
    let observed = build_cmd::admit_log_dir_with_observation(state_dir);
    let kind = observed
        .environment_kind
        .ok_or_else(|| RunError::Internal("root log-directory environment read was not observed".to_string()))?;
    let outcome = classify_observations(&plan, &[Observation {
        effect_id: EffectId(ROOT_LOG_ENV_EFFECT.to_string()),
        kind,
        status: ObservationStatus::Succeeded,
        output: EffectOutput::None,
        usage: EffectMeasure::Calls(observed.environment_reads),
        diagnostics_code: None,
    }]);
    if outcome != ApplicationOutcome::Completed {
        return Err(RunError::Internal(format!(
            "root log-directory environment observations were inconsistent: {outcome:?}"
        )));
    }
    debug_assert_eq!(outcome, ApplicationOutcome::Completed);
    observed.resolved.map_err(|error| RunError::Internal(error.to_string()))
}

fn command_label(command: &Command) -> &'static str {
    match command {
        Command::Build { .. } => "build",
        Command::WasmComponent { .. } => "wasm-component.build",
        Command::Doctor { .. } => "doctor",
        Command::OperatorContract { .. } => "operator-contract",
        Command::Import { .. } => "import",
        Command::Profile { .. } => "profile",
        Command::Test { .. } => "test",
        Command::CargoBuildBundle { .. } => "cargo-build-bundle",
        Command::Filegen { action } => filegen_command_label(action),
        Command::Graph { .. } => "graph",
        Command::Why { .. } => "why",
        Command::Dependents { .. } => "dependents",
        Command::Refactor { .. } => "refactor",
        Command::Transcript { .. } => "transcript",
        Command::Stage0Inventory { .. } => "stage0-inventory",
        Command::NixFreeDemo { .. } => "nix-free-demo",
        Command::ForeignImport { .. } => "foreign-import",
        Command::Mantlepkgs { .. } => "mantlepkgs",
        Command::AspenMesh { .. } => "aspen-mesh",
        Command::Catalog(catalog_args) => catalog_cmd::command_label(catalog_args),
        Command::Eval(_) => "eval",
        Command::EvalDaemon(eval_daemon_args) => eval_daemon_cmd::command_label(eval_daemon_args),
        Command::EvaluatorWorker => "evaluator-worker",
        Command::EvaluatorWorkerFixture { .. } => "evaluator-worker-fixture",
        Command::Export { .. } => "export",
        Command::Bootstrap(bootstrap) => bootstrap_command_label(bootstrap.action.as_ref()),
        Command::BootstrapPin { action } => match action {
            BootstrapPinAction::Check { .. } => "bootstrap-pin.check",
            BootstrapPinAction::Apply { .. } => "bootstrap-pin.apply",
        },
        Command::Log { .. } => "log",
        Command::Store { action } => store_command_label(action),
        Command::Source { action } => source_command_label(action),
        Command::Receipt { action } => receipt_command_label(action),
        Command::Remote { action } => remote_command_label(action),
        Command::RemoteSecretWorker { .. } => "remote-secret-worker",
        Command::Artifact { .. } => "artifact",
        Command::Attest { .. } => "attest",
        Command::Release { .. } => "release",
        Command::Init => "init",
        Command::Check { .. } => "check",
        Command::Show => "show",
        Command::Refresh { .. } => "refresh",
        Command::ListStale { .. } => "list-stale",
        Command::Upgrade => "upgrade",
        Command::SelfBuild(_) => "self-build",
        Command::RustCache { .. } => "rust-cache",
        Command::RustPlan(_) => "rust-plan",
        Command::Shell(_) => "shell",
        Command::Develop(_) => "develop",
        Command::Run { .. } => "run",
        Command::Compat { .. } => "compat",
        Command::Direnv { .. } => "direnv",
        Command::NixpkgsIndex { .. } => "nixpkgs-index",
        Command::NixIndex { .. } => "nix-index",
        Command::MigrateFlake { .. } => "migrate-flake",
        Command::Onboard { .. } => "onboard",
        Command::FastDaemon { .. } => "fast-daemon",
        Command::Watch { .. } => "watch",
        Command::Try { .. } => "try",
        Command::Search { .. } => "search",
        Command::Add { .. } => "add",
        Command::Rm { .. } => "rm",
        Command::Setup { .. } => "setup",
        Command::Status => "status",
        Command::Tree { .. } => "tree",
        Command::Diff { .. } => "diff",
        Command::Mount { .. } => "mount",
        Command::Serve { .. } => "serve",
        Command::Share { .. } => "share",
        Command::Pull { .. } => "pull",
        Command::Elf { .. } => "elf",
        Command::Dag { .. } => "dag",
        Command::Blake3 { .. } => "blake3",
        Command::Completions { .. } => "completions",
        Command::InternalComplete { .. } => "_complete",
        Command::Query { .. } => "query",
        Command::Ide { .. } => "ide",
        Command::TestCached { .. } => "test-cached",
        Command::Verify { .. } => "verify",
        Command::Debug { .. } => "debug",
        Command::Platform { .. } => "platform",
        Command::Daemon { .. } => "daemon",
        Command::Adopt { .. } => "adopt",
        Command::Sbom(_) => "sbom",
        Command::Workflow(_) => "workflow",
        Command::Home(_) => "home",
        Command::Wrap(_) => "wrap",
        Command::Plumbing => "plumbing",
    }
}

fn collect_public_command_descriptors(
    root_command: &ClapCommand,
    descriptors: &mut Vec<operator_contract::CommandDescriptor>,
) -> Result<(), RunError> {
    const CLAP_GENERATED_HELP_SUBCOMMAND: &str = "help";
    let mut pending: Vec<(String, &ClapCommand)> = vec![(String::new(), root_command)];
    while let Some((parent_path, command)) = pending.pop() {
        let mut child_entries = Vec::with_capacity(operator_contract::COMMAND_SURFACE_COUNT_MAX);
        for child in command.get_subcommands() {
            if child.is_hide_set() || child.get_name() == CLAP_GENERATED_HELP_SUBCOMMAND {
                continue;
            }
            if descriptors.len() == operator_contract::COMMAND_SURFACE_COUNT_MAX {
                return Err(RunError::Internal("operator command graph reached its public command limit".to_string()));
            }
            let name = child.get_name();
            let path = if parent_path.is_empty() {
                name.to_string()
            } else {
                format!("{parent_path} {name}")
            };
            debug_assert!(!path.is_empty());
            let aliases = child
                .get_all_aliases()
                .map(|alias| {
                    if parent_path.is_empty() {
                        alias.to_string()
                    } else {
                        format!("{parent_path} {alias}")
                    }
                })
                .collect();
            let flags = public_command_flags(child);
            let is_json_enabled = flags.iter().any(|flag| flag == "--json");
            let help =
                child.get_about().map(ToString::to_string).unwrap_or_else(|| "No public help summary.".to_string());
            descriptors.push(operator_contract::CommandDescriptor {
                path: path.clone(),
                aliases,
                flags,
                help,
                supports_json: is_json_enabled,
            });
            child_entries.push((path, child));
        }
        debug_assert!(descriptors.len() <= operator_contract::COMMAND_SURFACE_COUNT_MAX);
        for entry in child_entries.into_iter().rev() {
            pending.push(entry);
        }
    }
    Ok(())
}

fn clap_command_descriptors() -> Result<Vec<operator_contract::CommandDescriptor>, RunError> {
    let mut root = Args::command();
    root.build();
    let mut descriptors = Vec::with_capacity(operator_contract::COMMAND_SURFACE_COUNT_MAX);
    collect_public_command_descriptors(&root, &mut descriptors)?;
    descriptors.sort_by(|left, right| left.path.cmp(&right.path));
    if descriptors.is_empty() {
        return Err(RunError::Internal("operator command graph has no public commands".to_string()));
    }
    if descriptors.len() > operator_contract::COMMAND_SURFACE_COUNT_MAX {
        return Err(RunError::Internal(format!(
            "operator command graph exceeds {} public commands",
            operator_contract::COMMAND_SURFACE_COUNT_MAX
        )));
    }
    Ok(descriptors)
}

fn public_command_flags(command: &ClapCommand) -> Vec<String> {
    let mut flags = Vec::with_capacity(operator_contract::COMMAND_FLAG_COUNT_MAX);
    for argument in command.get_arguments() {
        if argument.is_hide_set() {
            continue;
        }
        if let Some(long) = argument.get_long() {
            flags.push(format!("--{long}"));
        }
        if let Some(short) = argument.get_short() {
            flags.push(format!("-{short}"));
        }
    }
    flags.sort();
    flags.dedup();
    flags
}

enum OperatorCatalogMode {
    Catalog,
    Reference,
    Workflow,
    Check,
}

fn run_operator_contract(mode: OperatorContractMode) -> Result<(), RunError> {
    let descriptors = clap_command_descriptors()?;
    debug_assert!(!descriptors.is_empty());
    let catalog_mode = match mode {
        OperatorContractMode::RawDescriptors => {
            return presentation::reports::print_operator_json(&descriptors, "operator command descriptors");
        }
        OperatorContractMode::Catalog => OperatorCatalogMode::Catalog,
        OperatorContractMode::Reference => OperatorCatalogMode::Reference,
        OperatorContractMode::Workflow => OperatorCatalogMode::Workflow,
        OperatorContractMode::Check => OperatorCatalogMode::Check,
    };

    let inventory: operator_contract::OperatorInventory =
        serde_json::from_str(include_str!("../config/operator-surfaces.json"))
            .map_err(|error| RunError::Internal(format!("parsing checked operator inventory: {error}")))?;
    let catalog = operator_contract::build_command_catalog(&descriptors, &inventory)
        .map_err(|error| RunError::Internal(format!("operator command contract: {error}")))?;
    debug_assert!(!catalog.entries.is_empty());
    match catalog_mode {
        OperatorCatalogMode::Catalog => {
            presentation::reports::print_operator_json(&catalog, "operator command catalog")
        }
        OperatorCatalogMode::Reference => presentation::reports::print_operator_text(
            operator_contract::render_command_reference(&catalog),
            "operator command reference",
        ),
        OperatorCatalogMode::Workflow => {
            let workflow = operator_contract::render_canonical_workflow(&catalog)
                .map_err(|error| RunError::Internal(format!("operator workflow: {error}")))?;
            presentation::reports::print_operator_text(&workflow, "operator workflow")
        }
        OperatorCatalogMode::Check => check_operator_generated_files(&catalog),
    }
}

fn check_operator_generated_files(catalog: &operator_contract::CommandCatalog) -> Result<(), RunError> {
    debug_assert!(!catalog.entries.is_empty());
    let expected_catalog = serde_json::to_string_pretty(catalog)
        .map_err(|error| RunError::Internal(format!("rendering operator command catalog: {error}")))?
        + "\n";
    let expected_reference = operator_contract::render_command_reference(catalog);
    let expected_workflow = operator_contract::render_canonical_workflow(catalog)
        .map_err(|error| RunError::Internal(format!("operator workflow: {error}")))?;
    debug_assert!(!expected_reference.is_empty());
    generated_file_check::check_generated_file(Path::new("config/operator-command-catalog.json"), &expected_catalog)?;
    generated_file_check::check_generated_file(
        Path::new("docs/generated/operator-command-reference.md"),
        &expected_reference,
    )?;
    generated_file_check::check_generated_file(
        Path::new("docs/generated/canonical-operator-workflow.md"),
        &expected_workflow,
    )?;
    presentation::reports::print_operator_text(
        format_args!("operator command contract: PASS (commands={})\n", catalog.entries.len()),
        "operator command contract check",
    )
}

fn filegen_command_label(action: &FilegenCommandAction) -> &'static str {
    match action {
        FilegenCommandAction::Plan { .. } => "filegen.plan",
        FilegenCommandAction::Apply { .. } => "filegen.apply",
    }
}

fn bootstrap_command_label(action: Option<&BootstrapAction>) -> &'static str {
    match action {
        Some(BootstrapAction::ElfRelocate { .. }) => "bootstrap.elf-relocate",
        Some(BootstrapAction::Capabilities) => "bootstrap.capabilities",
        Some(BootstrapAction::TrustReport { .. }) => "bootstrap.trust-report",
        Some(BootstrapAction::SourceBuiltReplay { .. }) => "bootstrap.source-built-replay",
        Some(BootstrapAction::ParityReport { .. }) => "bootstrap.parity-report",
        Some(BootstrapAction::RustSourceProvider { .. }) => "bootstrap.rust-source-provider",
        Some(BootstrapAction::FullSourceRustHostTools { .. }) => "bootstrap.full-source-rust-host-tools",
        Some(BootstrapAction::FullSourceProviderAdmit { .. }) => "bootstrap.full-source-provider-admit",
        Some(BootstrapAction::NativeToolchainClosure { .. }) => "bootstrap.native-toolchain-closure",
        Some(BootstrapAction::Validate { .. }) => "bootstrap.validate",
        None => "bootstrap",
    }
}

fn remote_command_label(action: &RemoteAction) -> &'static str {
    match action {
        RemoteAction::Ticket { action } => remote_ticket_command_label(action),
        RemoteAction::Status { .. } => "remote.status",
        RemoteAction::Debug { action } => match action {
            RemoteFailureDebugAction::Inspect { .. } => "remote.debug.inspect",
            RemoteFailureDebugAction::ReplayPlan { .. } => "remote.debug.replay-plan",
            RemoteFailureDebugAction::Replay { .. } => "remote.debug.replay",
            RemoteFailureDebugAction::Gc { .. } => "remote.debug.gc",
        },
        RemoteAction::Live { action } => match action {
            RemoteLiveAction::Serve { .. } => "remote.live.serve",
            RemoteLiveAction::Subscribe { .. } => "remote.live.subscribe",
        },
        RemoteAction::Pool { action } => match action {
            RemotePoolAction::Plan { .. } => "remote.pool.plan",
            RemotePoolAction::Check { .. } => "remote.pool.check",
        },
        #[cfg(target_os = "linux")]
        RemoteAction::Gateway { .. } => "remote.gateway",
        RemoteAction::UsageExecutor => "remote.usage-executor",
        RemoteAction::Serve { .. } => "remote.serve",
    }
}

fn remote_ticket_command_label(action: &RemoteTicketAction) -> &'static str {
    match action {
        RemoteTicketAction::Create { .. } => "remote.ticket.create",
        RemoteTicketAction::List => "remote.ticket.list",
        RemoteTicketAction::Inspect { .. } => "remote.ticket.inspect",
        RemoteTicketAction::Revoke { .. } => "remote.ticket.revoke",
        RemoteTicketAction::MigrateLegacy { .. } => "remote.ticket.migrate-legacy",
        RemoteTicketAction::RotateKeys { .. } => "remote.ticket.rotate-keys",
    }
}

fn receipt_command_label(action: &ReceiptAction) -> &'static str {
    match action {
        ReceiptAction::Bundle { action } => receipt_bundle_command_label(action),
    }
}

fn receipt_bundle_command_label(action: &ReceiptBundleAction) -> &'static str {
    match action {
        ReceiptBundleAction::Export { .. } => "receipt.bundle.export",
        ReceiptBundleAction::List { .. } => "receipt.bundle.list",
        ReceiptBundleAction::Verify { .. } => "receipt.bundle.verify",
        ReceiptBundleAction::Import { .. } => "receipt.bundle.import",
    }
}

fn source_command_label(action: &SourceAction) -> &'static str {
    match action {
        SourceAction::Bundle { action } => source_bundle_command_label(action),
    }
}

fn source_bundle_command_label(action: &SourceBundleAction) -> &'static str {
    match action {
        SourceBundleAction::Plan { .. } => "source.bundle.plan",
        SourceBundleAction::Export { .. } => "source.bundle.export",
        SourceBundleAction::BootstrapProfile(_) => "source.bundle.bootstrap-profile",
        SourceBundleAction::RefreshMantleSource { .. } => "source.bundle.refresh-mantle-source",
        SourceBundleAction::RefreshVendorInputs { .. } => "source.bundle.refresh-vendor-inputs",
        SourceBundleAction::List { .. } => "source.bundle.list",
        SourceBundleAction::Import { .. } => "source.bundle.import",
        SourceBundleAction::ImportStorePath { .. } => "source.bundle.import-store-path",
        SourceBundleAction::HydrateSelfBuild { .. } => "source.bundle.hydrate-self-build",
        SourceBundleAction::Verify { .. } => "source.bundle.verify",
        SourceBundleAction::Preflight { .. } => "source.bundle.preflight",
    }
}

fn store_command_label(action: &StoreAction) -> &'static str {
    match action {
        StoreAction::List => "store.list",
        StoreAction::Info { .. } => "store.info",
        StoreAction::Roots { .. } => "store.roots",
        StoreAction::Usage => "store.usage",
        StoreAction::Pin { .. } => "store.pin",
        StoreAction::Unpin { .. } => "store.unpin",
        StoreAction::Gc { .. } => "store.gc",
        StoreAction::Verify { .. } => "store.verify",
        StoreAction::Sign { .. } => "store.sign",
        StoreAction::RepairFinalNar { .. } => "store.repair-final-nar",
        StoreAction::Push { .. } => "store.push",
        StoreAction::Pull { .. } => "store.pull",
        StoreAction::ServeNixCache { .. } => "store.serve-nix-cache",
        StoreAction::ServeGrpc { .. } => "store.serve-grpc",
        StoreAction::ServeNixDaemon { .. } => "store.serve-nix-daemon",
        StoreAction::LazyHydrate { .. } => "store.lazy-hydrate",
        StoreAction::LazyMount { .. } => "store.lazy-mount",
        StoreAction::OmnibinMount { .. } => "store.omnibin-mount",
        StoreAction::SandboxHash { .. } => "store.sandbox-hash",
        StoreAction::ElfShrinkwrap { .. } => "store.elf-shrinkwrap",
        StoreAction::ElfStampProvenance { .. } => "store.elf-stamp-provenance",
        StoreAction::ElfReadProvenance { .. } => "store.elf-read-provenance",
        StoreAction::AddPath { .. } => "store.add-path",
        StoreAction::Adopt { .. } => "store.adopt",
        StoreAction::Relocate { .. } => "store.relocate",
        StoreAction::GraduateClosure { .. } => "store.graduate-closure",
        StoreAction::VerifyTcb { .. } => "store.verify-tcb",
        StoreAction::VerifyGuestImage { .. } => "store.verify-guest-image",
        StoreAction::PublishUserStore { .. } => "store.publish-user-store",
        StoreAction::Archive { action } => store_archive_command_label(action),
        StoreAction::Composition { action } => store_composition_command_label(action),
        StoreAction::Delta { action } => store_delta_command_label(action),
    }
}

fn store_delta_command_label(action: &StoreDeltaAction) -> &'static str {
    match action {
        StoreDeltaAction::Plan { .. } => "store.delta.plan",
        StoreDeltaAction::Apply { .. } => "store.delta.apply",
        StoreDeltaAction::Verify { .. } => "store.delta.verify",
        StoreDeltaAction::Serve { .. } => "store.delta.serve",
        StoreDeltaAction::Pull { .. } => "store.delta.pull",
        StoreDeltaAction::Sync { .. } => "store.delta.sync",
    }
}

fn store_composition_command_label(action: &StoreCompositionAction) -> &'static str {
    match action {
        StoreCompositionAction::Plan { .. } => "store.composition.plan",
        StoreCompositionAction::Realize { .. } => "store.composition.realize",
    }
}

fn store_archive_command_label(action: &StoreArchiveAction) -> &'static str {
    match action {
        StoreArchiveAction::Export { .. } => "store.archive.export",
        StoreArchiveAction::Import { .. } => "store.archive.import",
        StoreArchiveAction::List { .. } => "store.archive.list",
    }
}

#[derive(Debug, Clone, Copy)]
struct HermeticitySelection {
    strict_hermetic: bool,
    impure: bool,
}

#[derive(Debug, Clone, Copy)]
struct RuntimeBuildModeInput<'a> {
    hermeticity: HermeticitySelection,
    no_substitute: bool,
    substituters: Option<&'a str>,
    signing_key_selected: bool,
    trusted_public_key_count: usize,
    trust_unsigned: bool,
}

fn runtime_fingerprint_mode_fields(args: &Args) -> RuntimeFingerprintModeFields {
    let mut modes = RuntimeFingerprintModeFields {
        nix_compat_mode: args.nix_compat.then_some(true),
        ..RuntimeFingerprintModeFields::default()
    };
    apply_runtime_fingerprint_command_fields(&mut modes, args);
    modes
}

fn apply_runtime_fingerprint_command_fields(modes: &mut RuntimeFingerprintModeFields, args: &Args) {
    debug_assert_eq!(modes.nix_compat_mode.is_some(), args.nix_compat);
    debug_assert!(modes.substituter_count.is_none());
    if apply_primary_build_fingerprint_fields(modes, &args.command) {
        return;
    }
    if apply_interactive_build_fingerprint_fields(modes, &args.command) {
        return;
    }
    apply_remaining_fingerprint_fields(modes, &args.command);
}

fn apply_primary_build_fingerprint_fields(modes: &mut RuntimeFingerprintModeFields, command: &Command) -> bool {
    debug_assert!(modes.hermeticity_mode.is_none());
    debug_assert!(modes.substitution_mode.is_none());
    match command {
        Command::Build { opts, .. } => {
            let BuildCommandArgs {
                substituters,
                no_substitute,
                signing_key,
                trusted_public_keys,
                trust_unsigned,
                strict_hermetic,
                impure,
                builder,
                ticket_fd,
                ..
            } = opts.as_ref();
            apply_build_mode_fields(modes, RuntimeBuildModeInput {
                hermeticity: HermeticitySelection {
                    strict_hermetic: *strict_hermetic,
                    impure: *impure,
                },
                no_substitute: *no_substitute,
                substituters: Some(substituters),
                signing_key_selected: signing_key.is_some(),
                trusted_public_key_count: trusted_public_keys.len(),
                trust_unsigned: *trust_unsigned,
            });
            if builder.is_some() || ticket_fd.is_some() {
                modes.bearer_ticket_count =
                    Some(operator_diagnostics::bounded_runtime_count(usize::from(ticket_fd.is_some())));
            }
            true
        }
        Command::SelfBuild(self_build) => {
            let SelfBuildCommandArgs {
                no_substitute,
                signing_key,
                trusted_public_keys,
                trust_unsigned,
                strict_hermetic,
                impure,
                ..
            } = self_build.as_ref();
            apply_build_mode_fields(modes, RuntimeBuildModeInput {
                hermeticity: HermeticitySelection {
                    strict_hermetic: *strict_hermetic,
                    impure: *impure,
                },
                no_substitute: *no_substitute,
                substituters: None,
                signing_key_selected: signing_key.is_some(),
                trusted_public_key_count: trusted_public_keys.len(),
                trust_unsigned: *trust_unsigned,
            });
            true
        }
        _ => false,
    }
}

fn apply_interactive_build_fingerprint_fields(modes: &mut RuntimeFingerprintModeFields, command: &Command) -> bool {
    debug_assert!(modes.hermeticity_mode.is_none());
    debug_assert!(modes.substitution_mode.is_none());
    let (no_substitute, signing_key_selected, trust_unsigned) = match command {
        Command::Shell(shell) => (shell.no_substitute, shell.signing_key.is_some(), shell.trust_unsigned),
        Command::Develop(develop) => (develop.no_substitute, develop.signing_key.is_some(), develop.trust_unsigned),
        Command::Run {
            no_substitute,
            signing_key,
            trust_unsigned,
            ..
        } => (*no_substitute, signing_key.is_some(), *trust_unsigned),
        _ => return false,
    };
    apply_build_mode_fields(modes, RuntimeBuildModeInput {
        hermeticity: HermeticitySelection {
            strict_hermetic: false,
            impure: false,
        },
        no_substitute,
        substituters: None,
        signing_key_selected,
        trusted_public_key_count: EMPTY_TRUSTED_PUBLIC_KEY_COUNT,
        trust_unsigned,
    });
    true
}

fn apply_remaining_fingerprint_fields(modes: &mut RuntimeFingerprintModeFields, command: &Command) {
    match command {
        Command::Bootstrap(bootstrap) => {
            if let Some(BootstrapAction::Validate {
                strict_hermetic,
                impure,
                ..
            }) = &bootstrap.action
            {
                modes.hermeticity_mode = Some(
                    selected_hermeticity_mode_label(HermeticitySelection {
                        strict_hermetic: *strict_hermetic,
                        impure: *impure,
                    })
                    .to_string(),
                );
            }
        }
        Command::Store { action } => apply_store_mode_fields(modes, action),
        _ => {}
    }
}

fn selected_hermeticity_mode_label(selection: HermeticitySelection) -> &'static str {
    match (selection.strict_hermetic, selection.impure) {
        (true, false) => "strict",
        (false, true) => "impure",
        (false, false) => "practical",
        (true, true) => "conflicting",
    }
}

fn apply_build_mode_fields(modes: &mut RuntimeFingerprintModeFields, input: RuntimeBuildModeInput<'_>) {
    modes.hermeticity_mode = Some(selected_hermeticity_mode_label(input.hermeticity).to_string());
    modes.substitution_mode = Some(substitution_mode_label(input.no_substitute).to_string());
    modes.substituter_count = Some(substituter_count_for_mode(input.no_substitute, input.substituters));
    modes.signing_key_selected = Some(input.signing_key_selected);
    modes.trusted_public_key_count = Some(operator_diagnostics::bounded_runtime_count(input.trusted_public_key_count));
    modes.trust_unsigned = Some(input.trust_unsigned);
}

fn substitution_mode_label(no_substitute: bool) -> &'static str {
    if no_substitute { "disabled" } else { "enabled" }
}

fn substituter_count_for_mode(no_substitute: bool, substituters: Option<&str>) -> u32 {
    if no_substitute {
        return Default::default();
    }
    substituters.map(operator_diagnostics::count_substituters).unwrap_or(DEFAULT_SUBSTITUTER_COUNT)
}

fn apply_store_mode_fields(modes: &mut RuntimeFingerprintModeFields, action: &StoreAction) {
    match action {
        StoreAction::Verify {
            signing_key,
            trusted_public_keys,
            trust_unsigned,
            ..
        } => {
            modes.signing_key_selected = Some(signing_key.is_some());
            modes.trusted_public_key_count =
                Some(operator_diagnostics::bounded_runtime_count(trusted_public_keys.len()));
            modes.trust_unsigned = Some(*trust_unsigned);
        }
        StoreAction::Sign { signing_key, .. } | StoreAction::RepairFinalNar { signing_key, .. } => {
            modes.signing_key_selected = Some(signing_key.is_some());
        }
        StoreAction::Push {
            trust_unsigned,
            signing_key,
            ..
        } => {
            modes.trust_unsigned = Some(*trust_unsigned);
            modes.signing_key_selected = Some(signing_key.is_some());
        }
        StoreAction::ServeNixCache { signing_key, .. } => {
            modes.signing_key_selected = Some(signing_key.is_some());
        }
        StoreAction::Pull {
            trust_unsigned,
            trusted_public_keys,
            ..
        } => {
            modes.trusted_public_key_count =
                Some(operator_diagnostics::bounded_runtime_count(trusted_public_keys.len()));
            modes.trust_unsigned = Some(*trust_unsigned);
        }
        StoreAction::Archive { action } => apply_store_archive_mode_fields(modes, action),
        _ => {}
    }
}

fn apply_store_archive_mode_fields(modes: &mut RuntimeFingerprintModeFields, action: &StoreArchiveAction) {
    match action {
        StoreArchiveAction::Export { trust_unsigned, .. } => modes.trust_unsigned = Some(*trust_unsigned),
        StoreArchiveAction::Import {
            trust_unsigned,
            trusted_public_keys,
            ..
        } => {
            modes.trusted_public_key_count =
                Some(operator_diagnostics::bounded_runtime_count(trusted_public_keys.len()));
            modes.trust_unsigned = Some(*trust_unsigned);
        }
        StoreArchiveAction::List { .. } => {}
    }
}

fn graph_query_kind<'a>(
    path_to: Option<&'a str>,
    compare_configuration: Option<&'a str>,
    is_dependencies: bool,
) -> (mantle_application_contract::GraphQueryKind, Option<&'a str>) {
    if let Some(target) = path_to {
        return (mantle_application_contract::GraphQueryKind::Path, Some(target));
    }
    if let Some(target) = compare_configuration {
        return (mantle_application_contract::GraphQueryKind::CompareConfiguration, Some(target));
    }
    if is_dependencies {
        return (mantle_application_contract::GraphQueryKind::Dependencies, None);
    }
    (mantle_application_contract::GraphQueryKind::Graph, None)
}

fn dispatch_adapter_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::Dependents {
            target,
            graph_file,
            transitive,
            bounds,
        } => {
            let kind = if *transitive {
                mantle_application_contract::GraphQueryKind::ReverseDependencies
            } else {
                mantle_application_contract::GraphQueryKind::Dependents
            };
            semantic_graph_cmd::run(
                ctx,
                command_input::SemanticGraphCommandInput::new(
                    kind,
                    target,
                    None,
                    (*bounds).into(),
                    graph_file.as_deref(),
                ),
            )
        }
        Command::Refactor { action } => run_refactor_command(ctx, action.clone()),
        Command::Transcript { action } => run_transcript_command(action.clone(), ctx),
        Command::Stage0Inventory { output } => run_stage0_inventory_command(ctx, output),
        Command::NixFreeDemo { action } => nix_free_demo_cmd::cmd_nix_free_demo(action.clone(), ctx.json),
        Command::ForeignImport { action } => {
            foreign_import_cmd::cmd_foreign_import(action.clone(), foreign_import_cmd::ForeignImportContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                source_bundle_bytes_max: foreign_import_cmd::DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX,
                verbose: ctx.verbose,
                json: ctx.json,
            })
        }
        Command::Mantlepkgs { action } => {
            mantlepkgs_cmd::cmd_mantlepkgs(action.clone(), mantlepkgs_cmd::MantlepkgsContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                verbose: ctx.verbose,
                json: ctx.json,
            })
        }
        Command::AspenMesh { action } => match action {
            AspenMeshAction::DataspaceEmit {
                peers,
                host,
                timeout_ms,
                minify_plan,
                out,
            } => crate::aspen_mesh_cmd::run_aspen_dataspace_emit(crate::aspen_mesh_cmd::DataspaceEmitRequest {
                peers_path: peers,
                local_host: host,
                timeout_ms: *timeout_ms,
                minify_plan: minify_plan.as_deref(),
                out: out.as_deref(),
                is_json: ctx.json,
            })
            .map(|_| ()),
            AspenMeshAction::DagPlan {
                minify_plan,
                dataspace,
                out,
            } => crate::aspen_mesh_cmd::run_aspen_dag_plan(crate::aspen_mesh_cmd::DagPlanRequest {
                minify_plan,
                dataspace,
                out: out.as_deref(),
                is_json: ctx.json,
            })
            .map(|_| ()),
            AspenMeshAction::CanaryAdmit {
                dataspace,
                witnesses,
                min_live_peers,
                out,
            } => crate::aspen_mesh_cmd::run_aspen_canary_admit(crate::aspen_mesh_cmd::CanaryAdmitRequest {
                dataspace,
                witnesses,
                min_live_peers: *min_live_peers,
                out: out.as_deref(),
                is_json: ctx.json,
            })
            .map(|_| ()),
        },
        _ => Err(RunError::Internal("unexpected command in graph/adapter dispatcher".to_string())),
    }
}

fn dispatch_graph_or_adapter_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    match &args.command {
        Command::Doctor {
            profile,
            readiness_socket,
            repair,
        } => run_doctor_command(ctx, *profile, readiness_socket.as_deref(), *repair),
        Command::OperatorContract { mode } => run_operator_contract(*mode),
        Command::Graph {
            root,
            graph_file,
            dependencies,
            path_to,
            compare_configuration,
            bounds,
        } => {
            let (kind, other) = graph_query_kind(path_to.as_deref(), compare_configuration.as_deref(), *dependencies);
            semantic_graph_cmd::run(
                ctx,
                command_input::SemanticGraphCommandInput::new(
                    kind,
                    root,
                    other,
                    (*bounds).into(),
                    graph_file.as_deref(),
                ),
            )
        }
        Command::Why {
            target,
            graph_file,
            compare_action,
            bounds,
        } => {
            let kind = if compare_action.is_some() {
                mantle_application_contract::GraphQueryKind::CompareAction
            } else {
                mantle_application_contract::GraphQueryKind::Why
            };
            semantic_graph_cmd::run(
                ctx,
                command_input::SemanticGraphCommandInput::new(
                    kind,
                    target,
                    compare_action.as_deref(),
                    (*bounds).into(),
                    graph_file.as_deref(),
                ),
            )
        }
        _ => dispatch_adapter_command(args, ctx),
    }
}

fn dispatch_bootstrap_pin_action(action: &BootstrapPinAction) -> Result<(), RunError> {
    match action {
        BootstrapPinAction::Check { root, cache_dir, plan } => {
            let is_pending = bootstrap_pin_cmd::check(root, cache_dir, plan).map_err(RunError::Internal)?;
            if is_pending {
                Err(RunError::Internal("bootstrap source updates pending or resolution failed".into()))
            } else {
                Ok(())
            }
        }
        BootstrapPinAction::Apply { root, plan, reviewed } => {
            bootstrap_pin_cmd::apply(root, plan, *reviewed).map_err(RunError::Internal)
        }
    }
}

fn dispatch_execution_or_store_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    match &args.command {
        Command::Eval(eval) => {
            let EvalCommandArgs {
                file,
                field,
                fields,
                import_paths,
                allow_roots,
                cache_dir,
                no_cache,
                peers,
                host,
                receipt,
                budget_policy,
                budget_report,
                roots,
                all_roots,
                eval_cache_dir,
            } = eval.as_ref();
            command_input::admit_evaluation(&command_input::evaluation_command(file, roots))?;
            if budget_policy.is_some() || budget_report.is_some() || eval_cache_dir.is_some() {
                run_eval(EvalCommandInput {
                    file,
                    import_paths,
                    budget_policy: budget_policy.as_deref(),
                    budget_report: budget_report.as_deref(),
                    roots,
                    is_all_roots: *all_roots,
                    eval_cache_dir: eval_cache_dir.as_deref(),
                })
            } else {
                crate::nickel_fast_eval::run_cli_eval(&crate::nickel_fast_eval::NickelFastEvalRequest {
                    file,
                    field: field.as_deref(),
                    fields,
                    import_paths,
                    allow_roots,
                    cache_dir: cache_dir.as_deref(),
                    is_no_cache: *no_cache,
                    peers: peers.as_deref(),
                    host: host.as_deref(),
                    is_receipt: *receipt,
                    stdlib_dir_override: None,
                    ram_cache: None,
                    projection_ram_cache: None,
                    existing_cas_session: None,
                })
            }
        }
        Command::EvaluatorWorker => evaluator_budget::worker_main(),
        Command::EvaluatorWorkerFixture { behavior } => evaluator_budget::worker_fixture_main(behavior),
        Command::Export { .. } => run_nickel_export_from_command(ctx, &args.command),
        Command::Build { .. } => run_build_from_command(ctx, &args.command),
        Command::WasmComponent { action } => run_wasm_component_command(ctx, action),
        Command::Bootstrap(_) => run_bootstrap_from_command(ctx, &args.command),
        Command::BootstrapPin { action } => dispatch_bootstrap_pin_action(action),
        Command::Release { action } => run_release_command(ctx, action.clone()),
        Command::Log { query, list } => log_cmd::cmd_log(&ctx.resolved_log_dir, query.as_deref(), *list),
        Command::Store { action } => match action {
            StoreAction::Relocate {
                source_path,
                dest_store,
                stamp_hw_kind,
                hw_digest,
                signing_key_file,
                preserve_basename,
                adopt,
            } => store_cmd::cmd_store_relocate(store_cmd::StoreRelocateCliRequest {
                source_path,
                dest_store,
                stamp_hw_kind: stamp_hw_kind.as_deref(),
                hw_digest: hw_digest.as_deref(),
                signing_key_file: signing_key_file.as_deref(),
                preserve_basename: *preserve_basename,
                adopt_state_dir: if args.state_dir.is_some() || *adopt {
                    Some(&ctx.resolved_state_dir)
                } else {
                    None
                },
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                is_json_output: ctx.json,
            }),
            StoreAction::GraduateClosure {
                root_paths,
                dest_store,
                source_stores,
                stamp_hw_kind,
                hw_digest,
                signing_key_file,
                allowlist_out,
                jobs,
                max_entries,
                max_allowlist_digests,
                adopt,
                verify_zero_source_refs,
            } => store_cmd::cmd_store_graduate_closure(store_cmd::StoreGraduateClosureCliRequest {
                root_paths,
                dest_store,
                source_stores,
                stamp_hw_kind: stamp_hw_kind.as_deref(),
                hw_digest: hw_digest.as_deref(),
                signing_key_file: signing_key_file.as_deref(),
                allowlist_out: allowlist_out.as_deref(),
                max_jobs: jobs.unwrap_or_else(crate::closure_graduate::default_worker_jobs),
                max_entries: *max_entries,
                max_allowlist_digests: *max_allowlist_digests,
                adopt_state_dir: if args.state_dir.is_some() || *adopt {
                    Some(&ctx.resolved_state_dir)
                } else {
                    None
                },
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                is_json_output: ctx.json,
                verify_zero_source_refs: *verify_zero_source_refs,
            }),
            _ => store_cmd::cmd_store(
                action.clone(),
                (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
                (ctx.store_backend, &ctx.store_prefix),
                ctx.store_source_admission().as_ref(),
                ctx.json,
            ),
        },
        Command::Source { action } => {
            command_input::admit_source_action_or_block(action)?;
            let source = source_bundle::SourceCliContext::new(
                &ctx.resolved_state_dir,
                &ctx.store,
                ctx.store_backend,
                &ctx.store_prefix,
                ctx.json,
            );
            source_bundle::cmd_source(action.as_ref().clone(), source)
        }
        Command::Receipt { action } => {
            portable_receipt::cmd_receipt(action.clone(), &ctx.resolved_state_dir, &ctx.store_prefix, ctx.json)
        }
        Command::Remote { action } => {
            command_input::admit_remote_action(action);
            run_remote_command(ctx, action.as_ref().clone())
        }
        Command::RemoteSecretWorker {
            manifest,
            profile,
            provider,
        } => remote_service_secrets::run_remote_secret_worker(manifest, profile, provider),
        _ => dispatch_tail_command(args, ctx),
    }
}

fn dispatch_tail_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::Artifact { action } => artifact_cmd::cmd_artifact(
            action.as_ref().clone(),
            &current_dir_or_error()?,
            &ctx.resolved_state_dir,
            ctx.json,
        ),
        Command::Attest { action } => run_attest_command(ctx, action.clone()),
        Command::Import { action } => run_import_command(ctx, action.clone()),
        Command::Test { request } => test_cli::run(request, ctx),
        Command::Catalog(catalog_args) => catalog_cmd::run(catalog_args, &ctx.store),
        Command::EvalDaemon(eval_daemon_args) => eval_daemon_cmd::run(eval_daemon_args, ctx.json),
        Command::Profile { request } => profile_cli::run(request, crunch_store::StoreConfig {
            source_admission: ctx.store_source_admission(),
            ..crunch_store::StoreConfig::new(
                ctx.store_backend,
                ctx.resolved_state_dir.clone(),
                std::path::absolute(&ctx.store).map_err(|error| RunError::Internal(error.to_string()))?,
                ctx.store_prefix.clone(),
            )
            .with_base_state_dirs(ctx.base_state_dirs.clone())
        }),
        Command::CargoBuildBundle { action } => {
            let runtime = tokio::runtime::Runtime::new()
                .map_err(|error| RunError::Internal(format!("bundle runtime: {error}")))?;
            runtime.block_on(cargo_build_bundle_cmd::cmd_cargo_build_bundle(action.clone()))
        }
        Command::Filegen { action } => run_filegen_command(ctx, action.clone()),
        Command::Init
        | Command::Check { .. }
        | Command::Show
        | Command::Refresh { .. }
        | Command::ListStale { .. }
        | Command::Upgrade => run_project_command(ctx, &args.command),
        Command::SelfBuild(_) => run_self_build_from_command(ctx, &args.command),
        Command::RustCache { action } => run_rust_cache_command(ctx, action),
        Command::RustPlan(_) => run_rust_plan_command(ctx, &args.command),
        Command::Shell(shell) => {
            command_input::admit_shell_realization(shell.name.as_deref(), shell.jobs)?;
            run_shell_from_command(ctx, &args.command)
        }
        Command::Develop(develop) => {
            command_input::admit_develop_realization(develop.name.as_deref(), develop.jobs)?;
            run_develop_from_command(ctx, &args.command)
        }
        Command::Run { name, jobs, .. } => {
            command_input::admit_run_realization(name.as_deref(), *jobs)?;
            run_run_from_command(ctx, &args.command)
        }
        Command::Compat { command } => run_compat_command(ctx, command),
        Command::Direnv { command } => run_direnv_command(args, command),
        Command::NixpkgsIndex { command } => run_nixpkgs_index_command(ctx, command),
        Command::NixIndex { command } => run_nix_index_command(ctx, command),
        Command::MigrateFlake {
            output,
            name,
            dual_envrc,
            emit_flake_shim,
            force,
        } => run_migrate_flake_command(ctx, output.as_deref(), name.as_deref(), *dual_envrc, *emit_flake_shim, *force),
        Command::Onboard {
            dir,
            rosetta,
            apply,
            stage,
            force,
        } => {
            let target_dir = match dir {
                Some(path) => path.clone(),
                None => current_dir_or_error()?,
            };
            crate::nix_onramp_cmd::run_nix_onramp_command(crate::nix_onramp_cmd::OnboardRequest {
                dir: &target_dir,
                show_rosetta: *rosetta,
                apply: *apply,
                target_stage: *stage,
                force: *force,
                is_json: ctx.json,
            })
            .map(|_| ())
        }
        Command::FastDaemon {
            socket,
            substituter_port,
            peers,
            host,
        } => crate::fast_daemon_cmd::run_fast_daemon_with_options(
            socket.as_deref(),
            *substituter_port,
            peers.as_deref(),
            host.as_deref(),
        ),
        Command::Watch { action } => match action {
            WatchAction::Query { root, force_full: _ } => {
                let summary = crate::build_singularity_cmd::run_watch_query_cold(root)?;
                let line = serde_json::to_string(&summary)
                    .map_err(|err| RunError::Internal(format!("serializing watch query summary: {err}")))?;
                println!("{line}");
                Ok(())
            }
        },
        Command::Try { packages, command } => run_ux_try_command(ctx, packages, command),
        Command::Search { query, limit } => run_ux_search_command(ctx, query, *limit),
        Command::Add { packages, file, init } => {
            run_ux_manifest_pkg_command(ctx, crate::ux_packages::ManifestPkgOp::Add, packages, file.as_deref(), *init)
        }
        Command::Rm { packages, file } => run_ux_manifest_pkg_command(
            ctx,
            crate::ux_packages::ManifestPkgOp::Remove,
            packages,
            file.as_deref(),
            false,
        ),
        Command::Setup {
            apply,
            shell,
            omnibin,
            eval_daemon,
            nix_daemon,
            rust_cache,
            rebuild_index,
        } => run_ux_setup_command(ctx, &crate::ux_setup_status::SetupOptions {
            apply: *apply,
            shell: shell.clone(),
            enable_omnibin: *omnibin,
            enable_eval_daemon: *eval_daemon,
            enable_nix_daemon: *nix_daemon,
            enable_rust_cache: *rust_cache,
            rebuild_index: *rebuild_index,
            home_override: None,
            mantle_bin: std::env::current_exe().ok(),
        }),
        Command::Status => run_ux_status_command(ctx),
        Command::Tree { path, depth } => run_ux_tree_command(ctx, path, *depth),
        Command::Diff { before, after } => {
            crate::ux_packages::with_diff_state_dir(&ctx.resolved_state_dir, || run_ux_diff_command(ctx, before, after))
        }
        Command::Mount { action } => run_ux_mount_command(ctx, action),
        Command::Serve { action } => run_ux_serve_command(ctx, action),
        Command::Share { path } => run_ux_share_command(ctx, path),
        Command::Pull {
            ticket,
            out,
            range,
            repeats,
        } => run_ux_pull_command(ctx, ticket, out, range.as_deref(), *repeats),
        Command::Elf { action } => run_ux_elf_command(ctx, action),
        Command::Dag { action } => match action {
            DagAction::Build { manifest, out_dir } => {
                let report = crate::polyglot_dag::execute_polyglot_dag_manifest_file(manifest, out_dir)?;
                if ctx.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                    );
                } else {
                    println!(
                        "dag build: executed={} cas_hits={} skipped_cutoff={} skipped_unchanged={} elapsed_ms={}",
                        report.executed_actions,
                        report.cas_hits,
                        report.skipped_via_early_cutoff,
                        report.skipped_unchanged,
                        report.elapsed_ms,
                    );
                }
                Ok(())
            }
        },
        Command::Blake3 { action } => run_ux_blake3_command(ctx, action),
        Command::Completions { shell } => run_ux_completions_command(shell),
        Command::InternalComplete { kind, prefix, limit } => run_ux_internal_complete_command(kind, prefix, *limit),
        Command::Query {
            expr,
            workspace,
            graph,
            dot,
        } => run_ux_query_command(ctx, expr, workspace.as_deref(), graph.as_deref(), *dot),
        Command::Ide { action } => run_ux_ide_command(ctx, action),
        Command::TestCached {
            name,
            cache_dir,
            replay_dir,
            shards,
            retries,
            command,
        } => run_ux_test_cached_command(
            ctx,
            name.as_deref(),
            cache_dir.as_deref(),
            replay_dir.as_deref(),
            *shards,
            *retries,
            command,
        ),
        Command::Verify {
            binary,
            trusted_pubkeys,
            min_quorum,
            expected_sandbox_hash,
            expected_source_blake3,
        } => run_ux_verify_command(
            ctx,
            binary,
            trusted_pubkeys,
            *min_quorum,
            expected_sandbox_hash.as_deref(),
            expected_source_blake3.as_deref(),
        ),
        Command::Debug {
            bundle,
            work_dir,
            run,
            command,
        } => run_ux_debug_command(ctx, bundle, work_dir.as_deref(), *run, command),
        Command::Platform {
            audit_crate,
            service_manifest,
        } => run_ux_platform_command(ctx, audit_crate.as_deref(), service_manifest.as_deref()),
        Command::Daemon { socket, action } => run_ux_daemon_client_command(ctx, socket.as_deref(), action),
        Command::Adopt {
            source,
            kind,
            name,
            dest_store,
            hw_kind,
            hw_digest,
            signing_key_file,
            verify_only,
            trusted_pubkeys,
        } => run_ux_adopt_command(ctx, AdoptCliArgs {
            source,
            kind_str: kind,
            package_name: name.as_deref(),
            dest_store,
            hw_kind_str: hw_kind,
            hw_digest_opt: hw_digest.as_deref(),
            signing_key_file: signing_key_file.as_deref(),
            verify_only: *verify_only,
            trusted_pubkeys,
        }),
        Command::Sbom(sbom_args) => run_ux_sbom_command(ctx, sbom_args),
        Command::Workflow(workflow_args) => crate::workflow_cmd::run(workflow_args, ctx.json),
        Command::Home(home_args) => crate::home_cmd::run(
            home_args,
            args.state_dir.as_deref(),
            Some(Path::new(&ctx.store_prefix)),
            ctx.output_format(),
        ),
        Command::Wrap(wrap_args) => crate::wrap_cmd::run(wrap_args, ctx.output_format()),
        Command::Plumbing => run_ux_plumbing_command(),
        _ => Err(RunError::Internal("unexpected command in tail dispatcher".to_string())),
    }
}

fn dispatch_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::Doctor { .. }
        | Command::OperatorContract { .. }
        | Command::Graph { .. }
        | Command::Why { .. }
        | Command::Dependents { .. }
        | Command::Refactor { .. }
        | Command::Transcript { .. }
        | Command::Stage0Inventory { .. }
        | Command::NixFreeDemo { .. }
        | Command::ForeignImport { .. }
        | Command::Mantlepkgs { .. }
        | Command::AspenMesh { .. } => dispatch_graph_or_adapter_command(args, ctx),
        _ => dispatch_execution_or_store_command(args, ctx),
    }
}

type SharedDaemonPublisher =
    Arc<std::sync::Mutex<Option<(remote_build::live_state::daemon::ReadinessPublisher, bool)>>>;

fn run_rust_cache_serve(ctx: &RunContext, policy: &Path, receipt_dir: &Path, is_once: bool) -> Result<(), RunError> {
    debug_assert!(ctx.store_backend.profile().rust_unit_cache);
    debug_assert!(!policy.as_os_str().is_empty());
    let gate = rust_plan_execution::RustOperationGate::plan(
        mantle_application_contract::rust_operations::RustOperation::ServeCache,
    )?;
    let options = crunch_rustc_wrapper::DaemonOptions {
        policy_path: policy.to_path_buf(),
        backend: ctx.store_backend,
        state_dir: ctx.resolved_state_dir.clone(),
        store_output_dir: ctx.store.clone(),
        receipt_dir: receipt_dir.to_path_buf(),
        run_once: is_once,
    };
    let socket = build_cmd::configured_live_socket()?;
    let publisher: SharedDaemonPublisher = Arc::new(std::sync::Mutex::new(None));
    let listener_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let response_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_listener = Arc::clone(&listener_seen);
    let observed_response = Arc::clone(&response_count);
    let started = Arc::clone(&publisher);
    let response = Arc::clone(&publisher);
    let result = crunch_rustc_wrapper::run_daemon_with_response_observer(
        options,
        Arc::new(move || {
            observed_listener.store(true, std::sync::atomic::Ordering::Relaxed);
            let Some(socket) = socket.as_ref() else {
                return;
            };
            let Ok(nonce) = unix_time_now_s() else {
                return;
            };
            let id = format!("rust-cache-{}-{nonce}", std::process::id());
            if let Ok(reporter) = remote_build::live_state::daemon::ReadinessPublisher::start_service(
                socket,
                id,
                crunch_service_readiness_core::RestartPolicy::Never,
            ) {
                *started.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((reporter, false));
            }
        }),
        Arc::new(move || {
            observed_response.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut guard = response.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((reporter, acknowledged)) = guard.as_mut()
                && !*acknowledged
                && reporter.ready_after_successful_request().is_ok()
            {
                *acknowledged = true;
            }
        }),
    )
    .map_err(|error| RunError::Internal(format!("serving Rust compiler cache requests: {error}")));
    let classification = match &result {
        Ok(()) => gate.classify(&mantle_application_contract::rust_operations::RustEvidence::Daemon {
            listener_started: listener_seen.load(std::sync::atomic::Ordering::Relaxed),
            responses_flushed: response_count.load(std::sync::atomic::Ordering::Relaxed),
        }),
        Err(_) => gate.classify(&mantle_application_contract::rust_operations::RustEvidence::Failed),
    };
    if let Some((mut reporter, _)) = publisher.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        && let Err(error) = reporter.exited(result.is_ok() && classification.is_ok())
    {
        tracing::warn!(%error, "reporting rust cache daemon exit failed");
    }
    result?;
    classification
}

fn run_rust_cache_command(ctx: &RunContext, action: &RustCacheAction) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    if !ctx.store_backend.profile().rust_unit_cache {
        return Err(RunError::Build(format!("{}-rust-cache-unsupported", ctx.store_backend.as_str())));
    }
    debug_assert!(ctx.store_backend.profile().rust_unit_cache);
    match action {
        RustCacheAction::Serve {
            policy,
            receipt_dir,
            once,
        } => run_rust_cache_serve(ctx, policy, receipt_dir, *once),
        RustCacheAction::CasServe {
            bind,
            store,
            iroh_bind,
            iroh_secret_key,
            peers,
            host,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_serve(crate::rust_cache_cas_cmd::CasServeInput {
            bind: *bind,
            store,
            iroh_bind: *iroh_bind,
            iroh_secret_key: iroh_secret_key.as_deref(),
            peers: peers.as_deref(),
            host: host.as_deref(),
        }),
        RustCacheAction::CasFetch {
            peers,
            host,
            object,
            out,
            capability,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_fetch(crate::rust_cache_cas_cmd::CasFetchInput {
            peers,
            host,
            object,
            out,
            capability: capability.as_deref(),
        }),
        RustCacheAction::CasPullThrough {
            store_hash,
            peers,
            host,
            upstream,
            out,
            skip_local_store,
        } => {
            let summary = crate::nix_accel_cmd::pull_through_nix_cache_to_aspen(
                store_hash,
                upstream,
                peers,
                host,
                out.as_deref(),
                *skip_local_store,
                None,
            )?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cas-pull-through summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::RustcWrap {
            peers,
            host,
            skip_local_cache,
            command,
        } => {
            let cwd = current_dir_or_error()?;
            let Some((rustc_bin, rest)) = command.split_first() else {
                return Err(RunError::Internal("rustc-wrap requires compiler binary".to_string()));
            };
            let res = crate::nix_accel_cmd::run_rustc_fleet_wrap(
                &cwd,
                rustc_bin,
                rest,
                peers.as_deref(),
                host.as_deref(),
                None,
                *skip_local_cache,
            )?;
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(&res.stdout);
            let _ = std::io::stderr().write_all(&res.stderr);
            exit_if_nonzero(res.exit_code)
        }
        RustCacheAction::CasPush {
            peers,
            host,
            file,
            peer,
            capability,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_push(crate::rust_cache_cas_cmd::CasPushInput {
            peers,
            host,
            file,
            peer: peer.as_deref(),
            capability: capability.as_deref(),
        }),
        RustCacheAction::CasPushStore {
            to,
            peers,
            host,
            peer,
            capability,
            trust_unsigned,
            paths,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_push_store(crate::rust_cache_cas_cmd::CasStorePushInput {
            store: crate::rust_cache_cas_cmd::CasStoreContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                store_dir: &ctx.store_prefix,
                base_state_dirs: &ctx.base_state_dirs,
            },
            to: to.as_deref(),
            peers: peers.as_deref(),
            host: host.as_deref(),
            peer: peer.as_deref(),
            capability: capability.as_deref(),
            is_trust_unsigned: *trust_unsigned,
            paths,
        }),
        RustCacheAction::CasPullStore {
            from,
            peers,
            host,
            object,
            capability,
            trusted_public_keys,
            trust_unsigned,
            no_materialize,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_pull_store(crate::rust_cache_cas_cmd::CasStorePullInput {
            store: crate::rust_cache_cas_cmd::CasStoreContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                store_dir: &ctx.store_prefix,
                base_state_dirs: &ctx.base_state_dirs,
            },
            from: from.as_deref(),
            peers: peers.as_deref(),
            host: host.as_deref(),
            object,
            capability: capability.as_deref(),
            explicit_trusted_public_keys: trusted_public_keys,
            is_trust_unsigned: *trust_unsigned,
            is_materialize: !*no_materialize,
        }),
        RustCacheAction::Activate {
            format,
            peers,
            no_early_cutoff,
            no_canonical_elf,
            quorum_peers,
        } => {
            let wrapper_bin = crate::rust_cache_fleet::resolve_rustc_wrapper_bin()
                .unwrap_or_else(|| PathBuf::from(crate::rust_cache_fleet::RUSTC_WRAPPER_BIN_NAME));
            let cfg = crate::rust_cache_fleet::RustCacheFleetConfig {
                wrapper_bin,
                state_dir: ctx.resolved_state_dir.join("rust-cache"),
                peers: peers.clone(),
                enable_early_cutoff: !*no_early_cutoff,
                enable_canonical_elf: !*no_canonical_elf,
                quorum_peers: *quorum_peers,
            };
            let rendered = crate::rust_cache_fleet::render_rust_cache_activation_env(&cfg, format)?;
            if rendered.ends_with('\n') {
                print!("{rendered}");
            } else {
                println!("{rendered}");
            }
            Ok(())
        }
        RustCacheAction::FleetStatus { peers } => {
            let state_dir = ctx.resolved_state_dir.join("rust-cache");
            let status = crate::rust_cache_fleet::inspect_rust_cache_fleet_status(&state_dir, peers);
            if ctx.json {
                println!("{}", status.to_json_pretty()?);
            } else {
                print!("{}", status.format_human_table());
            }
            Ok(())
        }
        RustCacheAction::MeshProbe {
            peers,
            host,
            timeout_ms,
            out,
        } => crate::aspen_mesh_cmd::run_mesh_probe(crate::aspen_mesh_cmd::MeshProbeRequest {
            peers_path: peers,
            local_host: host,
            timeout_ms: *timeout_ms,
            out: out.as_deref(),
            is_json: ctx.json,
        })
        .map(|_| ()),
        RustCacheAction::AbiCutoff { key, file, salt } => {
            let summary = crate::build_singularity_cmd::run_abi_cutoff_check(key, file, salt, None)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing abi-cutoff summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::Materialize {
            src,
            dst,
            immutable,
            deferred,
        } => {
            let summary = crate::build_singularity_cmd::materialize_tree_zero_copy(src, dst, *immutable, *deferred)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing materialize summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::CdcSync { file, key, peers, host } => {
            let summary = crate::fleet_exec_cmd::run_cdc_delta_sync(file, key, peers, host, None)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cdc-sync summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::CdcHydrate { key, out, peers, host } => {
            let summary = crate::fleet_exec_cmd::run_cdc_delta_hydrate(key, out, peers, host, None)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cdc-hydrate summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::FleetBuild {
            workspace,
            out_dir,
            rustc,
            peers,
            host,
            skip_local_cache,
            abi_cutoff,
            pipelined,
            no_sandbox,
            remote_exec,
        } => {
            let summary = crate::fleet_exec_cmd::run_fleet_workspace_build(crate::fleet_exec_cmd::FleetBuildOptions {
                workspace_dir: workspace,
                rustc_bin: rustc,
                peers: peers.as_deref(),
                host: host.as_deref(),
                existing_session: None,
                skip_local_cache: *skip_local_cache,
                abi_cutoff: *abi_cutoff,
                pipelined: *pipelined,
                out_dir,
                hermetic_sandbox: !*no_sandbox,
                remote_exec: *remote_exec,
            })?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing fleet-build summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::ReproVerify {
            workspace,
            out_dir,
            rustc,
            no_sandbox,
            peers,
            host,
        } => {
            let summary = crate::fleet_exec_cmd::run_repro_verify(
                workspace,
                rustc.as_deref().unwrap_or("rustc"),
                out_dir,
                !*no_sandbox,
                peers.as_deref(),
                host.as_deref(),
                None,
            )?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing repro-verify summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::CargoAccel {
            workspace,
            peers,
            host,
            skip_local_cache,
            cargo_args,
        } => {
            let mantle_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mantle"));
            let summary = crate::fleet_exec_cmd::run_cargo_accel(
                workspace,
                cargo_args,
                peers.as_deref(),
                host.as_deref(),
                *skip_local_cache,
                &mantle_bin,
            )?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cargo-accel summary: {err}")))?;
            println!("{line}");
            exit_if_nonzero(summary.exit_code)
        }
        RustCacheAction::BuildScriptPe { action } => match action {
            BuildScriptPeAction::Capture {
                crate_name,
                crate_version,
                manifest_dir,
                build_script_bin,
                target,
                host,
                profile,
                opt_level,
                features,
                out_dir,
                cas_dir,
                entry_out,
                peers,
                peer_host,
            } => crate::rust_cache_build_script_pe_cmd::run_build_script_capture(
                crate::rust_cache_build_script_pe_cmd::BuildScriptCaptureRequest {
                    crate_name,
                    crate_version,
                    manifest_dir,
                    build_script_bin,
                    target_triple: target,
                    host_triple: host,
                    profile,
                    opt_level,
                    features,
                    out_dir,
                    cas_dir,
                    entry_out,
                    peers_path: peers.as_deref(),
                    peer_host: peer_host.as_deref(),
                    is_json: ctx.json,
                },
            ),
            BuildScriptPeAction::Replay {
                entry,
                manifest_dir,
                out_dir,
                cas_dir,
                peers,
                peer_host,
                emit_stdout,
            } => crate::rust_cache_build_script_pe_cmd::run_build_script_replay(
                crate::rust_cache_build_script_pe_cmd::BuildScriptReplayRequest {
                    entry_path: entry,
                    manifest_dir,
                    out_dir,
                    cas_dir,
                    peers_path: peers.as_deref(),
                    peer_host: peer_host.as_deref(),
                    emit_stdout: *emit_stdout,
                    is_json: ctx.json,
                },
            ),
            BuildScriptPeAction::Verify {
                crate_name,
                crate_version,
                manifest_dir,
                build_script_bin,
                target,
                host,
                profile,
                opt_level,
                features,
                cas_dir,
                witness_out,
            } => {
                let _ = crate::rust_cache_build_script_pe_cmd::run_build_script_verify(
                    crate::rust_cache_build_script_pe_cmd::BuildScriptVerifyRequest {
                        crate_name,
                        crate_version,
                        manifest_dir,
                        build_script_bin,
                        target_triple: target,
                        host_triple: host,
                        profile,
                        opt_level,
                        features,
                        cas_dir,
                        witness_out: witness_out.as_deref(),
                        is_json: ctx.json,
                    },
                )?;
                Ok(())
            }
        },
    }
}

pub(crate) fn run_remote_live_command(ctx: &RunContext, action: RemoteLiveAction) -> Result<(), RunError> {
    match action {
        RemoteLiveAction::Serve { socket } => {
            let state_dir = ctx.resolved_state_dir.clone();
            let runtime = tokio::runtime::Runtime::new()
                .map_err(|error| RunError::Internal(format!("creating live daemon runtime: {error}")))?;
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server_stop = Arc::clone(&stop);
            runtime.block_on(async move {
                let mut termination = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .map_err(|error| {
                        RunError::Internal(format!("registering live daemon termination signal: {error}"))
                    })?;
                let mut server = tokio::task::spawn_blocking(move || {
                    remote_build::live_state::daemon::serve_with_state(&socket, &state_dir, &server_stop)
                });
                let completed = tokio::select! {
                    result = &mut server => Some(result),
                    _ = tokio::signal::ctrl_c() => None,
                    _ = termination.recv() => None,
                };
                let result = match completed {
                    Some(result) => result,
                    None => {
                        stop.store(true, std::sync::atomic::Ordering::Release);
                        server.await
                    }
                };
                result
                    .map_err(|error| RunError::Internal(format!("joining live daemon: {error}")))?
                    .map_err(|error| RunError::Internal(format!("serving live build state: {error}")))
            })
        }
        RemoteLiveAction::Subscribe {
            socket,
            owner_run_ids,
            job_ids,
            kinds,
        } => {
            let filter = remote_build::live_state::daemon::LiveFilter {
                owner_run_ids,
                job_ids,
                kinds,
            };
            remote_build::live_state::daemon::subscribe(&socket, filter, &mut std::io::stdout().lock())
                .map_err(|error| RunError::Internal(format!("subscribing to live build state: {error}")))
        }
    }
}

fn run_remote_command(ctx: &RunContext, action: RemoteAction) -> Result<(), RunError> {
    match action {
        RemoteAction::Debug {
            action:
                RemoteFailureDebugAction::Replay {
                    bundle,
                    builder,
                    ticket_fd,
                    builder_program,
                    builder_args,
                    trusted_builder_keys,
                    remote_build_time_secs,
                    remote_secret_manifest,
                    remote_secret_profile,
                    remote_secret_provider,
                },
        } => cmd_remote_failure_debug_replay(
            RemoteFailureReplayCommandInput {
                bundle_selector: &bundle,
                builder: &builder,
                ticket_fd,
                builder_program: builder_program.as_deref(),
                builder_args: &builder_args,
                trusted_builder_keys: &trusted_builder_keys,
                secret_request: remote_service_secrets::RemoteServiceSecretRequest {
                    manifest_path: remote_secret_manifest,
                    profile: remote_secret_profile,
                    provider: remote_secret_provider,
                },
                build_time_limit_secs: remote_build_time_secs,
            },
            ctx,
        ),
        other => remote_build::cmd_remote(other, ctx, ctx.remote_binding_config.as_deref()),
    }
}

fn run_wasm_component_command(ctx: &RunContext, action: &WasmComponentAction) -> Result<(), RunError> {
    command_input::admit_component_action(action)?;
    match action {
        WasmComponentAction::Build {
            request,
            out,
            import_paths,
            scratch_parent,
        } => wasm_component_cmd::cmd_wasm_component_build(wasm_component_cmd::WasmComponentBuildOptions {
            request_path: request,
            import_paths,
            output_dir: out,
            scratch_parent: scratch_parent.as_deref(),
            json: ctx.json,
        }),
    }
}

fn run_filegen_command(ctx: &RunContext, action: FilegenCommandAction) -> Result<(), RunError> {
    command_input::admit_filegen_action(&action)?;
    let root = current_dir_or_error()?;
    debug_assert!(root.is_absolute());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    match action {
        FilegenCommandAction::Plan { manifest, plan_out } => {
            filegen_cmd::cmd_filegen_plan(filegen_cmd::FilegenPlanOptions {
                root: &root,
                manifest: &manifest,
                plan_out: plan_out.as_deref(),
                json: ctx.json,
            })
        }
        FilegenCommandAction::Apply { manifest, plan } => {
            filegen_cmd::cmd_filegen_apply(filegen_cmd::FilegenApplyOptions {
                root: &root,
                manifest: &manifest,
                reviewed_plan: &plan,
                json: ctx.json,
            })
        }
    }
}

fn run_import_command(ctx: &RunContext, action: ImportAction) -> Result<(), RunError> {
    match action {
        ImportAction::Pins { action } => run_pin_import_command(ctx, action),
        ImportAction::Cargo {
            plan,
            apply,
            package,
            binary,
            project_file,
            inputs_file,
            target,
            profile,
            acquisition,
        } => {
            if plan && apply {
                return Err(RunError::Internal("cargo import accepts either --plan or --apply, not both".to_string()));
            }
            let root = current_dir_or_error()?;
            let acquired = match cargo_import_cli::prepare(&root, ctx, &acquisition)? {
                cargo_import_cli::Acquisition::Inspected => return Ok(()),
                cargo_import_cli::Acquisition::Import(vendor) => vendor,
            };
            cargo_import::run_cargo_import(cargo_import::CargoImportShellOptions {
                root: &root,
                selected_package: package.as_deref(),
                selected_binary: binary.as_deref(),
                project_file: &project_file,
                inputs_file: &inputs_file,
                target_triple: &target,
                profile: &profile,
                apply,
                acquired_vendor: acquired.as_ref(),
                json: ctx.json,
            })
        }
    }
}

fn run_pin_import_command(ctx: &RunContext, action: PinImportAction) -> Result<(), RunError> {
    let root = current_dir_or_error()?;
    debug_assert!(root.is_absolute());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    match action {
        PinImportAction::Plan {
            importer,
            pins_file,
            project_file,
            lock_file,
            inputs_file,
        } => pin_import::run_pin_import(pin_import::PinImportShellOptions {
            root: &root,
            importer: importer.as_str(),
            pins_file: &pins_file,
            project_file: &project_file,
            lock_file: &lock_file,
            inputs_file: &inputs_file,
            apply: false,
            json: ctx.json,
        }),
        PinImportAction::Apply {
            importer,
            pins_file,
            project_file,
            lock_file,
            inputs_file,
        } => pin_import::run_pin_import(pin_import::PinImportShellOptions {
            root: &root,
            importer: importer.as_str(),
            pins_file: &pins_file,
            project_file: &project_file,
            lock_file: &lock_file,
            inputs_file: &inputs_file,
            apply: true,
            json: ctx.json,
        }),
    }
}

fn run_refactor_command(ctx: &RunContext, action: RefactorAction) -> Result<(), RunError> {
    match action {
        RefactorAction::List => {
            let session = structured_refactor::crunch_to_mantle_session();
            if ctx.json {
                let rendered =
                    serde_json::to_string_pretty(&vec![session]).map_err(|err| RunError::Internal(err.to_string()))?;
                println!("{rendered}");
            } else {
                println!("{} — {}", session.id, session.risk_summary);
            }
            Ok(())
        }
        RefactorAction::Plan {
            session,
            root,
            store_prefixes,
        } => {
            let root = match root {
                Some(root) => root,
                None => current_dir_or_error()?,
            };
            let plan = plan_refactor_session(&session, &root, &store_prefixes)?;
            presentation::refactor::print_refactor_plan(&plan, ctx.output_format())?;
            Ok(())
        }
        RefactorAction::Check {
            session,
            root,
            store_prefixes,
        } => {
            let root = match root {
                Some(root) => root,
                None => current_dir_or_error()?,
            };
            let plan = plan_refactor_session(&session, &root, &store_prefixes)?;
            presentation::refactor::print_refactor_plan(&plan, ctx.output_format())?;
            if plan.has_conflicts() {
                return Err(RunError::Reported(1));
            }
            Ok(())
        }
        RefactorAction::Apply {
            session,
            root,
            store_prefixes,
        } => {
            let session = session.ok_or_else(|| {
                RunError::Internal(
                    structured_refactor::RefactorError::MissingExplicitSession {
                        available: vec![structured_refactor::CRUNCH_TO_MANTLE_SESSION_ID],
                    }
                    .to_string(),
                )
            })?;
            let root = match root {
                Some(root) => root,
                None => current_dir_or_error()?,
            };
            match session.as_str() {
                structured_refactor::CRUNCH_TO_MANTLE_SESSION_ID => {
                    let plan = structured_refactor::apply_crunch_to_mantle(&root, &store_prefixes)
                        .map_err(|err| RunError::Internal(err.to_string()))?;
                    presentation::refactor::print_refactor_plan(&plan, ctx.output_format())
                }
                _ => Err(RunError::Internal(structured_refactor::RefactorError::UnknownSession(session).to_string())),
            }
        }
    }
}

fn plan_refactor_session(
    session: &str,
    root: &Path,
    store_prefixes: &[String],
) -> Result<structured_refactor::RefactorPlan, RunError> {
    match session {
        structured_refactor::CRUNCH_TO_MANTLE_SESSION_ID => {
            structured_refactor::plan_crunch_to_mantle(root, store_prefixes)
                .map_err(|error| RunError::Internal(error.to_string()))
        }
        _ => Err(RunError::Internal(
            structured_refactor::RefactorError::UnknownSession(session.to_string()).to_string(),
        )),
    }
}

fn run_transcript_command(action: TranscriptAction, ctx: &RunContext) -> Result<(), RunError> {
    match action {
        TranscriptAction::Run {
            transcript,
            output,
            mantle_bin,
            allow_in_place,
        } => transcript_cmd::cmd_transcript_run(transcript_cmd::TranscriptRunOptions {
            transcript,
            output,
            mantle_bin,
            allow_in_place,
            backend: ctx.store_backend,
            state_dir: &ctx.resolved_state_dir,
        }),
    }
}

fn run_doctor_command(
    ctx: &RunContext,
    profile: DoctorProfile,
    readiness_socket: Option<&Path>,
    repair: bool,
) -> Result<(), RunError> {
    let stale_fuse_repair =
        repair.then(|| crate::stale_fuse_reaper::reap_stale_sandbox_mounts(&ctx.resolved_state_dir));
    let mut doctor_result = operator_diagnostics::collect_doctor_report(operator_diagnostics::DoctorRequest {
        profile,
        store_dir: &ctx.store,
        state_dir: &ctx.resolved_state_dir,
    })
    .map_err(|error| RunError::Internal(format!("{}: {}", error.code, error.detail)))?;
    if let Some(repair_report) = stale_fuse_repair {
        if !repair_report.failed_unmounts.is_empty() {
            doctor_result.ok = false;
        }
        doctor_result.stale_fuse_repair = Some(repair_report);
    }
    let readiness = readiness_socket.map(remote_build::operation::query_readiness).transpose()?;
    let rendered_readiness = readiness
        .map(|report| serde_json::to_string(&report))
        .transpose()
        .map_err(|error| RunError::Internal(format!("rendering live service readiness: {error}")))?;
    presentation::diagnostics::emit_doctor_report(&doctor_result, ctx.output_format())?;
    if let Some(rendered) = rendered_readiness {
        eprintln!("{rendered}");
    }
    doctor_report_result(doctor_result.ok)
}

fn doctor_report_result(is_ok: bool) -> Result<(), RunError> {
    if is_ok { Ok(()) } else { Err(RunError::Reported(3)) }
}

fn run_stage0_inventory_command(ctx: &RunContext, output: &Path) -> Result<(), RunError> {
    let (output_path, inventory, risks) = bootstrap_operation::generate_inventory(output)?;
    let inventory_digest_blake3 = protected_exec::stage0_inventory_digest_blake3(&inventory);
    debug_assert!(output_path.is_absolute());
    debug_assert_eq!(inventory_digest_blake3.len(), blake3::OUT_LEN.saturating_mul(HEX_CHARS_PER_BYTE));
    if ctx.json {
        let risk_json = risks
            .iter()
            .map(|risk| {
                serde_json::json!({
                    "entry_id": risk.entry_id,
                    "path": risk.executable_path,
                    "risk": risk.risk.to_string(),
                })
            })
            .collect::<Vec<_>>();
        let rendered = serde_json::json!({
            "schema": "crunch-stage0-inventory-preflight-v1",
            "inventory_path": output_path,
            "inventory_digest_blake3": inventory_digest_blake3,
            "executable_entries": inventory.executable_entries.len(),
            "source_entries": inventory.source_entries.len(),
            "closure_risks": risk_json,
            "seed_input_policy": "explicit CRUNCH_STAGE0_SEED_* paths only; no PATH or /nix/store discovery",
        });
        println!("{}", serde_json::to_string_pretty(&rendered).map_err(|err| RunError::Internal(err.to_string()))?);
        return Ok(());
    }
    println!("stage0 inventory written: {}", output_path.display());
    println!("stage0 inventory digest: {inventory_digest_blake3}");
    println!("seed input policy: explicit CRUNCH_STAGE0_SEED_* paths only; no PATH or /nix/store discovery");
    println!("executable seed entries: {}", inventory.executable_entries.len());
    println!("source seed entries: {}", inventory.source_entries.len());
    for risk in risks {
        println!("seed closure risk: id={} path={} risk={}", risk.entry_id, risk.executable_path.display(), risk.risk,);
    }
    Ok(())
}

struct EvalCommandInput<'a> {
    file: &'a Path,
    import_paths: &'a [PathBuf],
    budget_policy: Option<&'a Path>,
    budget_report: Option<&'a Path>,
    roots: &'a [String],
    is_all_roots: bool,
    eval_cache_dir: Option<&'a Path>,
}

fn run_eval(input: EvalCommandInput<'_>) -> Result<(), RunError> {
    evaluation_cmd::run(&evaluation_cmd::EvalRunRequest {
        file: input.file,
        import_paths: input.import_paths,
        budget_policy: input.budget_policy,
        budget_report: input.budget_report,
        roots: input.roots,
        is_all_roots: input.is_all_roots,
        eval_cache_dir: input.eval_cache_dir,
    })
}

#[derive(Debug, Clone, Copy)]
struct NickelExportCommandInput<'a> {
    file: &'a Path,
    deps: &'a [PathBuf],
    import_paths: &'a [PathBuf],
    format: &'a str,
    out: Option<&'a Path>,
    evaluator_id: &'a str,
    evaluator_version: &'a str,
}

fn run_nickel_export_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let Command::Export {
        file,
        deps,
        import_paths,
        format,
        out,
        evaluator_id,
        evaluator_version,
    } = command
    else {
        return Err(RunError::Internal("Nickel export helper requires an export command".to_string()));
    };
    run_nickel_export_command(ctx, NickelExportCommandInput {
        file,
        deps,
        import_paths,
        format,
        out: out.as_deref(),
        evaluator_id,
        evaluator_version,
    })
}

fn run_nickel_export_command(ctx: &RunContext, input: NickelExportCommandInput<'_>) -> Result<(), RunError> {
    let root = current_dir_or_error()?;
    nickel_export::cmd_nickel_export(nickel_export::NickelExportOptions {
        root: &root,
        file: input.file,
        deps: input.deps,
        import_paths: input.import_paths,
        format: input.format,
        out: input.out,
        evaluator_id: input.evaluator_id,
        evaluator_version: input.evaluator_version,
        json: ctx.json,
    })
}

#[derive(Debug, Clone)]
struct BuildCommandInput<'a> {
    file: Option<&'a Path>,
    import_paths: &'a [PathBuf],
    fix: bool,
    fix_hashes: bool,
    plan: bool,
    watch: bool,
    incremental: bool,
    offline_source_preflight: bool,
    interchange_dir: Option<&'a Path>,
    offline_source_manifest: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    causal_trace: bool,
    compile_driver_runtime: Option<&'a Path>,
    rust_wait_diagnostics: Option<&'a Path>,
    rust_wait_wrapper: Option<&'a Path>,
    output_mode: BuildOutputMode,
    jobs: Option<u32>,
    substituters: &'a str,
    no_substitute: bool,
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    hermeticity: HermeticitySelection,
    remote_builder: Option<&'a str>,
    remote_ticket_fd: Option<i32>,
    remote_builder_program: Option<&'a Path>,
    remote_builder_args: &'a [String],
    trusted_builder_keys: &'a [String],
    remote_resource_requirements: Option<&'a Path>,
    remote_secret_request: remote_service_secrets::RemoteServiceSecretRequest,
    remote_build_time_secs: u64,
    remote_delta: bool,
    remote_observability_config: Option<&'a Path>,
    builder_pool: Option<&'a str>,
    builder_config: Option<&'a Path>,
    builder_ticket_fds: &'a [String],
    p2p_offload: p2p_pool_offload::P2pOffloadMode,
    p2p_pool_socket: &'a Path,
}

struct ParsedBuildRemoteFlags<'a> {
    offline_source_manifest: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    compile_driver_runtime: Option<&'a Path>,
    rust_wait_diagnostics: Option<&'a Path>,
    rust_wait_wrapper: Option<&'a Path>,
    remote_builder: Option<&'a str>,
    remote_ticket_fd: Option<i32>,
    remote_builder_program: Option<&'a Path>,
    remote_builder_args: &'a [String],
    trusted_builder_keys: &'a [String],
    remote_resource_requirements: Option<&'a Path>,
    remote_secret_request: remote_service_secrets::RemoteServiceSecretRequest,
    remote_build_time_secs: u64,
    remote_delta: bool,
    remote_observability_config: Option<&'a Path>,
    builder_pool: Option<&'a str>,
    builder_config: Option<&'a Path>,
    builder_ticket_fds: &'a [String],
}

fn parse_build_remote_flags(command: &Command) -> Result<ParsedBuildRemoteFlags<'_>, RunError> {
    let Command::Build { opts, .. } = command else {
        return Err(RunError::Internal("build helper requires a build command".to_string()));
    };
    let BuildCommandArgs {
        offline_source_manifest,
        offline_source_manifest_blake3,
        compile_driver_runtime,
        rust_wait_diagnostics,
        rust_wait_wrapper,
        builder,
        ticket_fd,
        builder_program,
        builder_args,
        trusted_builder_keys,
        remote_resource_requirements,
        remote_secret_manifest,
        remote_secret_profile,
        remote_secret_provider,
        remote_build_time_secs,
        remote_delta,
        remote_observability_config,
        builder_pool,
        builder_config,
        builder_ticket_fds,
        ..
    } = opts.as_ref();
    if remote_secret_manifest.as_os_str().is_empty() {
        return Err(RunError::Build("--remote-secret-manifest must not be empty".to_string()));
    }
    if remote_secret_profile.is_empty() {
        return Err(RunError::Build("--remote-secret-profile must not be empty".to_string()));
    }
    if remote_secret_provider.is_empty() {
        return Err(RunError::Build("--remote-secret-provider must not be empty".to_string()));
    }
    let parsed = ParsedBuildRemoteFlags {
        offline_source_manifest: offline_source_manifest.as_deref(),
        offline_source_manifest_blake3: offline_source_manifest_blake3.as_deref(),
        compile_driver_runtime: compile_driver_runtime.as_deref(),
        rust_wait_diagnostics: rust_wait_diagnostics.as_deref(),
        rust_wait_wrapper: rust_wait_wrapper.as_deref(),
        remote_builder: builder.as_deref(),
        remote_ticket_fd: *ticket_fd,
        remote_builder_program: builder_program.as_deref(),
        remote_builder_args: builder_args,
        trusted_builder_keys,
        remote_resource_requirements: remote_resource_requirements.as_deref(),
        remote_secret_request: remote_service_secrets::RemoteServiceSecretRequest {
            manifest_path: remote_secret_manifest.clone(),
            profile: remote_secret_profile.clone(),
            provider: remote_secret_provider.clone(),
        },
        remote_build_time_secs: *remote_build_time_secs,
        remote_delta: *remote_delta,
        remote_observability_config: remote_observability_config.as_deref(),
        builder_pool: builder_pool.as_deref(),
        builder_config: builder_config.as_deref(),
        builder_ticket_fds,
    };
    debug_assert!(!parsed.remote_secret_request.manifest_path.as_os_str().is_empty());
    debug_assert!(!parsed.remote_secret_request.profile.is_empty());
    debug_assert!(!parsed.remote_secret_request.provider.is_empty());
    Ok(parsed)
}

struct ParsedBuildTrustFlags<'a> {
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    hermeticity: HermeticitySelection,
}

fn parse_build_trust_flags(command: &Command) -> Result<ParsedBuildTrustFlags<'_>, RunError> {
    let Command::Build { opts, .. } = command else {
        return Err(RunError::Internal("build helper requires a build command".to_string()));
    };
    let BuildCommandArgs {
        signing_key,
        trusted_public_keys,
        trust_unsigned,
        strict_hermetic,
        impure,
        ..
    } = opts.as_ref();
    let parsed = ParsedBuildTrustFlags {
        signing_key: signing_key.as_deref(),
        trusted_public_keys,
        trust_unsigned: *trust_unsigned,
        hermeticity: HermeticitySelection {
            strict_hermetic: *strict_hermetic,
            impure: *impure,
        },
    };
    debug_assert!(matches!(command, Command::Build { .. }));
    debug_assert_eq!(parsed.trust_unsigned, *trust_unsigned);
    Ok(parsed)
}

fn build_command_input<'a>(ctx: &'a RunContext, command: &'a Command) -> Result<BuildCommandInput<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let remote = parse_build_remote_flags(command)?;
    let trust = parse_build_trust_flags(command)?;
    let Command::Build {
        p2p_offload,
        p2p_pool_socket,
        opts,
    } = command
    else {
        return Err(RunError::Internal("build helper requires a build command".to_string()));
    };
    let BuildCommandArgs {
        file,
        import_paths,
        fix,
        fix_hashes,
        plan,
        watch,
        incremental,
        offline_source_preflight,
        interchange_dir,
        causal_trace,
        evaluation_stream,
        jobs,
        substituters,
        no_substitute,
        ..
    } = opts.as_ref();
    let output_mode = if *evaluation_stream {
        BuildOutputMode::EvaluationStream
    } else {
        ctx.output_mode()
    };
    Ok(BuildCommandInput {
        file: file.as_deref(),
        import_paths,
        fix: *fix,
        fix_hashes: *fix_hashes,
        plan: *plan,
        watch: *watch,
        incremental: *incremental,
        offline_source_preflight: *offline_source_preflight,
        offline_source_manifest: remote.offline_source_manifest,
        offline_source_manifest_blake3: remote.offline_source_manifest_blake3,
        interchange_dir: interchange_dir.as_deref(),
        causal_trace: *causal_trace,
        compile_driver_runtime: remote.compile_driver_runtime,
        rust_wait_diagnostics: remote.rust_wait_diagnostics,
        rust_wait_wrapper: remote.rust_wait_wrapper,
        output_mode,
        jobs: *jobs,
        substituters,
        no_substitute: *no_substitute,
        signing_key: trust.signing_key,
        trusted_public_keys: trust.trusted_public_keys,
        trust_unsigned: trust.trust_unsigned,
        hermeticity: trust.hermeticity,
        remote_builder: remote.remote_builder,
        remote_ticket_fd: remote.remote_ticket_fd,
        remote_builder_program: remote.remote_builder_program,
        remote_builder_args: remote.remote_builder_args,
        trusted_builder_keys: remote.trusted_builder_keys,
        remote_resource_requirements: remote.remote_resource_requirements,
        remote_secret_request: remote.remote_secret_request,
        remote_build_time_secs: remote.remote_build_time_secs,
        remote_delta: remote.remote_delta,
        remote_observability_config: remote.remote_observability_config,
        builder_pool: remote.builder_pool,
        builder_config: remote.builder_config,
        builder_ticket_fds: remote.builder_ticket_fds,
        p2p_offload: *p2p_offload,
        p2p_pool_socket: p2p_pool_socket.as_path(),
    })
}

fn run_build_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.store.as_os_str().is_empty());
    let input = build_command_input(ctx, command)?;
    run_build_command(ctx, input)
}

fn select_hermeticity_mode(selection: HermeticitySelection) -> Result<crunch_pipeline::HermeticityMode, RunError> {
    match (selection.strict_hermetic, selection.impure) {
        (true, true) => Err(RunError::Internal("--strict-hermetic and --impure are mutually exclusive".to_string())),
        (true, false) => Ok(crunch_pipeline::HermeticityMode::Strict),
        (false, true) => Ok(crunch_pipeline::HermeticityMode::Impure),
        (false, false) => Ok(crunch_pipeline::HermeticityMode::Practical),
    }
}

struct PreparedBuildCommand<'a> {
    ctx: &'a RunContext,
    target: project_build::BuildTarget,
    import_path_args: &'a [PathBuf],
    fix: bool,
    fix_hashes: bool,
    watch: bool,
    incremental: bool,
    plan: bool,
    offline_source_preflight: bool,
    offline_source_manifest: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    interchange_dir: Option<&'a Path>,
    causal_trace: bool,
    compile_driver_runtime: Option<crunch_build::compile_driver::CompileDriverRuntime>,
    rust_wait_runtime: Option<crunch_rustc_wrapper::waits::RuntimeOptions>,
    output_mode: BuildOutputMode,
    max_jobs: u32,
    substituter_urls: Vec<String>,
    signing_key: Option<&'a Path>,
    parsed_trusted: Option<Vec<nix_compat::narinfo::VerifyingKey>>,
    trust_unsigned: bool,
    hermeticity_mode: crunch_pipeline::HermeticityMode,
    remote_plan_facts: Option<realization_routing::RemoteBuilderPlanFacts>,
    remote_selection: Option<RemoteBuildSelection>,
    pool_executor_factory: Option<std::sync::Arc<dyn crunch_pipeline::PoolExecutorFactory>>,
    p2p_offload: p2p_pool_offload::P2pOffloadMode,
    p2p_pool_socket: &'a Path,
}

fn validate_watch_build_input(input: &BuildCommandInput<'_>) -> Result<(), RunError> {
    if !input.watch {
        return Ok(());
    }
    debug_assert!(input.watch);
    let has_remote_builder_option = input.builder_pool.is_some()
        || input.remote_builder.is_some()
        || input.remote_ticket_fd.is_some()
        || input.remote_builder_program.is_some();
    let has_remote_auth_option = !input.remote_builder_args.is_empty()
        || !input.trusted_builder_keys.is_empty()
        || input.remote_observability_config.is_some()
        || input.remote_delta;
    let has_custom_remote_secret = input.remote_build_time_secs != remote_build::DEFAULT_TICKET_BUILD_TIME_SECS
        || input.remote_secret_request.manifest_path != Path::new("secretspec.toml")
        || input.remote_secret_request.profile != remote_service_secrets::REMOTE_SECRET_PRODUCTION_PROFILE
        || input.remote_secret_request.provider != remote_service_secrets::REMOTE_SYSTEMD_CREDENTIAL_PROVIDER;
    if has_remote_builder_option || has_remote_auth_option || has_custom_remote_secret {
        return Err(RunError::Build(
            "--watch requires local execution; remote builder options are unsupported".to_string(),
        ));
    }
    if input.hermeticity.impure {
        return Err(RunError::Build("--watch cannot use --impure host execution".to_string()));
    }
    let is_watch_mode_disallowed = input.fix
        || input.fix_hashes
        || input.plan
        || input.offline_source_preflight
        || input.interchange_dir.is_some();
    if is_watch_mode_disallowed || input.causal_trace || input.output_mode != BuildOutputMode::Human {
        return Err(RunError::Build("--watch supports only human, local file builds without --fix, --plan, source preflight, interchange, or causal trace".to_string()));
    }
    if !matches!(project_build::parse_build_target(input.file), project_build::BuildTarget::File(_)) {
        return Err(RunError::Build("--watch requires an explicit file-backed Nickel target".to_string()));
    }
    debug_assert_eq!(input.output_mode, BuildOutputMode::Human);
    Ok(())
}

fn validate_pool_build_input(
    input: &BuildCommandInput<'_>,
    resource_requirements: Option<&remote_build::RemoteResourceRequirements>,
) -> Result<(), RunError> {
    if input.builder_pool.is_some() {
        if input.hermeticity.impure {
            return Err(RunError::Build(
                "--builder-pool requires native immutable execution; --impure is unsupported".to_string(),
            ));
        }
        if input.output_mode == BuildOutputMode::EvaluationStream {
            return Err(RunError::Build("--builder-pool does not support --evaluation-stream".to_string()));
        }
    }
    if resource_requirements.is_some() && input.remote_builder.is_none() && input.builder_pool.is_none() {
        return Err(RunError::Build("--remote-resource-requirements requires --builder or --builder-pool".to_string()));
    }
    Ok(())
}

fn resolve_pool_executor_factory(
    ctx: &RunContext,
    input: &BuildCommandInput<'_>,
    resource_requirements: Option<remote_build::RemoteResourceRequirements>,
) -> Result<Option<std::sync::Arc<dyn crunch_pipeline::PoolExecutorFactory>>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    if input.plan {
        if let (Some(pool_id), Some(farm_path)) = (input.builder_pool, input.builder_config) {
            let bindings = ctx.required_remote_binding()?;
            crate::remote_build::pool_factory::plan_pool_selection(farm_path, pool_id, bindings)?;
        }
        return Ok(None);
    }
    debug_assert!(!input.plan);
    match (input.builder_pool, input.builder_config) {
        (Some(pool_id), Some(farm_path)) => {
            let bindings = ctx.required_remote_binding()?;
            let factory = crate::remote_build::pool_factory::plan_pool_factory(
                crate::remote_build::pool_factory::PoolFactoryInput {
                    farm_path,
                    pool_id,
                    bindings,
                    ticket_fds: input.builder_ticket_fds,
                    store_prefix: &ctx.store_prefix,
                    state_dir: &ctx.resolved_state_dir,
                    now_unix_s: unix_time_now_s()?,
                    build_time_limit_secs: input.remote_build_time_secs,
                    preferences: vec![
                        crunch_remote_core::resource::PlacementPreference::ResourceFit,
                        crunch_remote_core::resource::PlacementPreference::LocalityTransfer,
                    ],
                    resource_requirements,
                },
            )?;
            Ok(Some(std::sync::Arc::new(factory) as std::sync::Arc<dyn crunch_pipeline::PoolExecutorFactory>))
        }
        (None, None) => Ok(None),
        _ => Err(RunError::Build("--builder-pool requires --builder-config and --builder-ticket-fd".to_string())),
    }
}

fn run_build_command<'a>(ctx: &'a RunContext, input: BuildCommandInput<'a>) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.store.as_os_str().is_empty());
    validate_watch_build_input(&input)?;
    let resource_requirements = input
        .remote_resource_requirements
        .map(crate::remote_build::demand::load_declared_requirements)
        .transpose()
        .map_err(RunError::Internal)?;
    validate_pool_build_input(&input, resource_requirements.as_ref())?;
    build_application::preflight_backend(
        ctx.store_backend,
        &ctx.resolved_state_dir,
        &ctx.store_prefix,
        &ctx.base_state_dirs,
        ctx.store_source_admission().as_deref(),
    )?;
    let pool_executor_factory = resolve_pool_executor_factory(ctx, &input, resource_requirements)?;
    let mut prepared = prepare_build_command(ctx, input)?;
    prepared.pool_executor_factory = pool_executor_factory;
    prepared.rust_wait_runtime = prepared.rust_wait_runtime.take().and_then(|runtime| {
        match crunch_rustc_wrapper::observed_process::private_dir(&runtime.directory) {
            Ok(()) => Some(runtime),
            Err(error) => {
                tracing::warn!(%error, "Rust wait root unavailable; ordinary build is unchanged and old sidecars are not reused");
                None
            }
        }
    });
    let result = match &prepared.target {
        project_build::BuildTarget::File(path) => run_file_build_target(&prepared, path),
        project_build::BuildTarget::ProjectDefault | project_build::BuildTarget::Selector(_) => {
            run_project_build_target(&prepared)
        }
    };
    if let Some(runtime) = &prepared.rust_wait_runtime {
        finish_rust_wait_selection(runtime, &result);
    }
    result
}

fn finish_rust_wait_selection(runtime: &crunch_rustc_wrapper::waits::RuntimeOptions, result: &Result<(), RunError>) {
    debug_assert!(!runtime.directory.as_os_str().is_empty());
    let is_published = fs::read_dir(&runtime.directory).ok().is_some_and(|entries| {
        entries
            .take(crunch_rustc_wrapper::waits::MAX_UNITS.saturating_add(1))
            .filter_map(Result::ok)
            .any(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && fs::symlink_metadata(entry.path().join("rust-waits.json"))
                        .is_ok_and(|metadata| metadata.is_file())
            })
    });
    if is_published {
        return;
    }
    debug_assert!(!is_published);
    let observation = (|| -> Result<(), std::io::Error> {
        use rand::RngCore as _;
        let root = tempfile::Builder::new().prefix("unavailable-").tempdir_in(&runtime.directory)?;
        let mut nonce = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut nonce);
        let invocation = crunch_rustc_wrapper::waits::Digest::from_slice(&nonce);
        let mut collector =
            crunch_rustc_wrapper::waits::NativeWaitCollector::start(root.path(), invocation.clone(), invocation)?;
        collector.observation_lost();
        let outcome = match result {
            Ok(()) => crunch_rustc_wrapper::waits::RunOutcome::Success,
            Err(RunError::Build(_)) => crunch_rustc_wrapper::waits::RunOutcome::Rejected,
            Err(_) => crunch_rustc_wrapper::waits::RunOutcome::Infrastructure,
        };
        let wait_result = collector.finish(outcome);
        let retained = root.keep();
        tracing::warn!(directory = %retained.display(), "No current Rust process observation was available; cache reuse and unsupported roots do not mint compiler attempts");
        if wait_result.publication_error.is_some() {
            return Err(std::io::Error::other("unavailable Rust wait report publication failed"));
        }
        Ok(())
    })();
    if let Err(error) = observation {
        tracing::warn!(%error, "Rust wait diagnostics unavailable; ordinary build outcome is unchanged");
    }
}

fn validate_offline_vendor_build_input(ctx: &RunContext, input: &BuildCommandInput<'_>) -> Result<(), RunError> {
    if input.compile_driver_runtime.is_some()
        && (input.plan
            || input.watch
            || input.remote_builder.is_some()
            || input.hermeticity.strict_hermetic
            || input.offline_source_manifest.is_some())
    {
        return Err(RunError::Build(
            "--compile-driver-runtime requires local non-proof execution without --plan or --watch".into(),
        ));
    }
    if input.offline_source_manifest.is_some() != input.offline_source_manifest_blake3.is_some() {
        return Err(RunError::Internal(
            "offline vendor cache requires both manifest path and out-of-band BLAKE3".to_string(),
        ));
    }
    debug_assert_eq!(input.offline_source_manifest.is_some(), input.offline_source_manifest_blake3.is_some());
    if input.offline_source_manifest.is_none() {
        return Ok(());
    }
    debug_assert!(input.offline_source_manifest.is_some());
    let has_forbidden_offline_flag = !input.no_substitute
        || !input.hermeticity.strict_hermetic
        || input.trust_unsigned
        || input.signing_key.is_none()
        || input.trusted_public_keys.is_empty()
        || !ctx.base_state_dirs.is_empty()
        || input.fix
        || input.fix_hashes
        || input.plan
        || input.watch
        || input.remote_builder.is_some()
        || input.output_mode == BuildOutputMode::EvaluationStream;
    if has_forbidden_offline_flag {
        return Err(RunError::Internal(
            "offline vendor cache requires a local strict no-substitute build without unsigned state overlays, explicit signing and trusted public keys, and no unsigned escape hatch"
                .to_string(),
        ));
    }
    Ok(())
}

fn prepare_remote_build_selection_for_command(
    ctx: &RunContext,
    input: &BuildCommandInput<'_>,
) -> Result<(Option<realization_routing::RemoteBuilderPlanFacts>, Option<RemoteBuildSelection>), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let remote_plan_facts =
        remote_plan_facts_for_cli(input.remote_builder, input.remote_ticket_fd.is_some(), input.trusted_builder_keys)?;
    let requirements = input
        .remote_resource_requirements
        .map(remote_build::demand::load_declared_requirements)
        .transpose()
        .map_err(RunError::Internal)?;
    let mut remote_selection = if input.plan && requirements.is_none() {
        None
    } else {
        remote_build_selection(
            RemoteBuildSelectionInput {
                builder: input.remote_builder,
                ticket_fd: input.remote_ticket_fd,
                builder_program: input.remote_builder_program,
                builder_args: input.remote_builder_args,
                trusted_builder_keys: input.trusted_builder_keys,
                secret_request: &input.remote_secret_request,
                build_time_limit_secs: input.remote_build_time_secs,
                remote_delta: input.remote_delta,
                observability_config_path: input.remote_observability_config,
            },
            ctx,
            None,
        )?
    };
    if let Some(selection) = remote_selection.as_mut() {
        selection.resource_requirements = requirements;
    }
    if remote_selection.is_some() && (input.fix || input.fix_hashes) {
        return Err(RunError::Internal("remote build dispatch does not support --fix or --fix-hashes yet".to_string()));
    }
    debug_assert!(remote_selection.is_none() || (!input.fix && !input.fix_hashes));
    Ok((remote_plan_facts, remote_selection))
}

fn prepare_build_command<'a>(
    ctx: &'a RunContext,
    input: BuildCommandInput<'a>,
) -> Result<PreparedBuildCommand<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    validate_offline_vendor_build_input(ctx, &input)?;
    let compile_driver_runtime =
        input.compile_driver_runtime.map(build_application::read_compile_driver_runtime).transpose()?;
    let rust_wait_runtime = input.rust_wait_diagnostics.map(|directory| crunch_rustc_wrapper::waits::RuntimeOptions {
        directory: directory.to_path_buf(),
        wrapper: input.rust_wait_wrapper.map(Path::to_path_buf),
        native_units: input
            .rust_wait_wrapper
            .is_none()
            .then(|| std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()))),
    });
    let substituter_urls = if input.no_substitute {
        Vec::new()
    } else {
        cache_substitution::split_substituter_urls(input.substituters)
    };
    debug_assert!(!input.no_substitute || substituter_urls.is_empty());
    debug_assert!(substituter_urls.iter().all(|url| !url.is_empty() && url.trim() == url.as_str()));
    let (remote_plan_facts, remote_selection) = prepare_remote_build_selection_for_command(ctx, &input)?;
    Ok(PreparedBuildCommand {
        ctx,
        target: project_build::parse_build_target(input.file),
        import_path_args: input.import_paths,
        fix: input.fix,
        fix_hashes: input.fix_hashes,
        watch: input.watch,
        incremental: input.incremental,
        plan: input.plan,
        offline_source_preflight: input.offline_source_preflight,
        offline_source_manifest: input.offline_source_manifest,
        offline_source_manifest_blake3: input.offline_source_manifest_blake3,
        interchange_dir: input.interchange_dir,
        causal_trace: input.causal_trace,
        compile_driver_runtime,
        rust_wait_runtime,
        output_mode: input.output_mode,
        max_jobs: crunch_pipeline::resolve_max_jobs(input.jobs),
        substituter_urls,
        signing_key: input.signing_key,
        parsed_trusted: trusted_keys::parse_trusted_public_keys(input.trusted_public_keys)?,
        trust_unsigned: input.trust_unsigned,
        hermeticity_mode: select_hermeticity_mode(input.hermeticity)?,
        remote_plan_facts,
        remote_selection,
        pool_executor_factory: None,
        p2p_offload: input.p2p_offload,
        p2p_pool_socket: input.p2p_pool_socket,
    })
}

fn signed_offline_vendor_overrides(
    prepared: &PreparedBuildCommand<'_>,
) -> Result<Vec<crunch_build::FetchSourceOverride>, RunError> {
    let (Some(path), Some(digest)) = (prepared.offline_source_manifest, prepared.offline_source_manifest_blake3) else {
        return Ok(Vec::new());
    };
    let ctx = prepared.ctx;
    let keys = prepared.parsed_trusted.as_deref().unwrap_or(&[]);
    let trust = source_bundle::SourceStoreTrust::new(&ctx.store, ctx.store_backend, keys);
    source_bundle::offline_vendor_cache_overrides(path, digest, &ctx.resolved_state_dir, &ctx.store_prefix, trust)
}

fn run_file_build_target(prepared: &PreparedBuildCommand<'_>, path: &Path) -> Result<(), RunError> {
    debug_assert!(prepared.ctx.store_prefix.starts_with('/'));
    debug_assert!(!path.as_os_str().is_empty());
    let nickel_search_dirs = build_import_paths(prepared.import_path_args)?;
    let trust = source_bundle::SourceStoreTrust {
        output_dir: &prepared.ctx.store,
        backend: prepared.ctx.store_backend,
        trusted_keys: prepared.parsed_trusted.as_deref().unwrap_or(&[]),
    };
    let source_preflight = run_offline_source_preflight_if_requested(OfflineSourcePreflightRequest {
        enabled: prepared.offline_source_preflight,
        file: path,
        import_entries: &nickel_search_dirs,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_prefix: &prepared.ctx.store_prefix,
        trust: Some(&trust),
        output_mode: prepared.output_mode,
    })?;
    let source_fetch_plan =
        if prepared.offline_source_preflight && !prepared.plan && prepared.remote_selection.is_none() {
            Some(source_bundle::source_fetch_override_plan_for_file(
                path,
                &nickel_search_dirs,
                &prepared.ctx.resolved_state_dir,
                &prepared.ctx.store_prefix,
                Some(&trust),
            )?)
        } else {
            None
        };
    if prepared.plan {
        return run_file_build_plan(prepared, path, &nickel_search_dirs, source_preflight.as_ref());
    }
    if let Some(selection) = &prepared.remote_selection {
        return run_remote_build_command(RemoteBuildCommandRequest {
            selection,
            source: RemoteBuildSource::File(path),
            import_entries: &nickel_search_dirs,
            ctx: prepared.ctx,
        });
    }
    if prepared.p2p_offload != p2p_pool_offload::P2pOffloadMode::Never
        && !prepared.watch
        && !prepared.fix
        && !prepared.fix_hashes
        && prepared.pool_executor_factory.is_none()
        && let Some(report) = p2p_pool_offload::try_p2p_pool_offload(
            prepared.p2p_offload,
            prepared.p2p_pool_socket,
            path,
            &prepared.ctx.store,
        )?
    {
        return p2p_pool_offload::emit_p2p_offload_report(&report, prepared.output_mode);
    }
    run_local_file_build(prepared, path, &nickel_search_dirs, source_fetch_plan.as_ref())
}

fn run_file_build_plan(
    prepared: &PreparedBuildCommand<'_>,
    path: &Path,
    import_entries: &[OsString],
    source_preflight: Option<&source_bundle::SourceOfflinePreflightReport>,
) -> Result<(), RunError> {
    build_plan::cmd_build_plan(build_plan::BuildPlanConfig {
        file: path,
        import_paths: import_entries,
        output_dir: &prepared.ctx.store,
        state_dir: &prepared.ctx.resolved_state_dir,
        backend: prepared.ctx.store_backend,
        base_state_dirs: &prepared.ctx.base_state_dirs,
        source_admission: prepared.ctx.store_source_admission().as_ref(),
        store_dir: &prepared.ctx.store_prefix,
        substituter_urls: &prepared.substituter_urls,
        signing_key_path: prepared.signing_key,
        trusted_public_keys: prepared.parsed_trusted.as_deref(),
        trust_unsigned: prepared.trust_unsigned,
        hermeticity_mode: prepared.hermeticity_mode,
        remote_builder: prepared.remote_plan_facts.as_ref(),
        remote_placement: prepared.remote_selection.as_ref(),
        source_preflight,
        output_mode: prepared.output_mode,
    })
}

fn local_watch_build_config<'a>(
    prepared: &'a PreparedBuildCommand<'a>,
    path: &'a Path,
    import_entries: &'a [OsString],
) -> build_cmd::LocalBuildCommandConfig<'a> {
    build_cmd::LocalBuildCommandConfig {
        file: path,
        import_paths: import_entries,
        output_dir: &prepared.ctx.store,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_dir: &prepared.ctx.store_prefix,
        backend: prepared.ctx.store_backend,
        verbose: prepared.ctx.verbose,
        max_jobs: prepared.max_jobs,
        substituter_urls: &prepared.substituter_urls,
        signing_key_path: prepared.signing_key,
        trusted_public_keys: prepared.parsed_trusted.as_deref(),
        trust_unsigned: prepared.trust_unsigned,
        hermeticity_mode: prepared.hermeticity_mode,
        base_state_dirs: prepared.ctx.base_state_dirs.clone(),
        source_admission: prepared.ctx.store_source_admission(),
    }
}

fn run_local_file_build(
    prepared: &PreparedBuildCommand<'_>,
    path: &Path,
    import_entries: &[OsString],
    source_fetch_plan: Option<&source_bundle::SourceFetchOverridePlan>,
) -> Result<(), RunError> {
    mark_test_local_route_entry()?;
    debug_assert!(prepared.max_jobs > 0);
    debug_assert!(prepared.ctx.store_prefix.starts_with('/'));
    debug_assert!(!path.as_os_str().is_empty());
    if prepared.watch {
        return build_cmd::cmd_build_watch(
            local_watch_build_config(prepared, path, import_entries),
            prepared.incremental,
        );
    }
    let source_overrides = source_bundle::merge_source_fetch_overrides(
        source_fetch_plan.map(|plan| plan.overrides.clone()).unwrap_or_default(),
        signed_offline_vendor_overrides(prepared)?,
    )?;
    let fix_hashes_source = prepared.fix_hashes.then_some(path);
    build_cmd::cmd_build(build_cmd::BuildCommandRequest {
        local: local_watch_build_config(prepared, path, import_entries),
        logs_dir: &prepared.ctx.resolved_log_dir,
        is_fix: prepared.fix,
        fix_hashes_source,
        output_mode: prepared.output_mode,
        interchange_dir: prepared.interchange_dir,
        is_causal_trace: prepared.causal_trace,
        source_fetch_overrides: source_overrides,
        root_registration: None,
        compile_driver_runtime: prepared.compile_driver_runtime.clone(),
        rust_wait_runtime: prepared.rust_wait_runtime.clone(),
        pool_executor_factory: prepared.pool_executor_factory.clone(),
    })
}

fn run_project_build_target(prepared: &PreparedBuildCommand<'_>) -> Result<(), RunError> {
    debug_assert!(prepared.ctx.store_prefix.starts_with('/'));
    debug_assert!(!matches!(prepared.target, project_build::BuildTarget::File(_)));
    if prepared.p2p_offload == p2p_pool_offload::P2pOffloadMode::Always && !prepared.plan {
        return Err(RunError::Build("--p2p-offload=always requires an explicit .ncl file target".to_string()));
    }
    let cwd = current_dir_or_error()?;
    let resolved = build_application::resolve_project_target(&prepared.target, &cwd, prepared.import_path_args)?;
    let expr = project_build::generate_extraction_expr(&resolved.root_file, &resolved.target);
    let root_registration = build_application::project_output_root_registration(&resolved)?;
    let mut nickel_search_dirs = build_import_paths(&[])?;
    nickel_search_dirs.extend(resolved.import_paths);
    let trust = source_bundle::SourceStoreTrust {
        output_dir: &prepared.ctx.store,
        backend: prepared.ctx.store_backend,
        trusted_keys: prepared.parsed_trusted.as_deref().unwrap_or(&[]),
    };
    let source_preflight = run_offline_source_preflight_for_expr_if_requested(OfflineExprPreflightRequest {
        enabled: prepared.offline_source_preflight,
        expr: &expr,
        import_entries: &nickel_search_dirs,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_prefix: &prepared.ctx.store_prefix,
        trust: Some(&trust),
        output_mode: prepared.output_mode,
    })?;
    let source_fetch_plan = source_fetch_override_plan_for_expr_if_requested(ExprFetchOverridePlanRequest {
        is_enabled: prepared.offline_source_preflight && !prepared.plan && prepared.remote_selection.is_none(),
        expr: &expr,
        import_paths: &nickel_search_dirs,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_prefix: &prepared.ctx.store_prefix,
        trust: Some(&trust),
    })?;
    if prepared.plan {
        return build_plan_from_expr(InlineBuildPlanRequest {
            expr: &expr,
            import_entries: &nickel_search_dirs,
            prepared,
            source_preflight: source_preflight.as_ref(),
        });
    }
    if let Some(selection) = &prepared.remote_selection {
        return run_remote_build_command(RemoteBuildCommandRequest {
            selection,
            source: RemoteBuildSource::Expr(&expr),
            import_entries: &nickel_search_dirs,
            ctx: prepared.ctx,
        });
    }
    let source_overrides = source_bundle::merge_source_fetch_overrides(
        source_fetch_plan.as_ref().map(|plan| plan.overrides.clone()).unwrap_or_default(),
        signed_offline_vendor_overrides(prepared)?,
    )?;
    build_from_expr(InlineBuildRequest {
        expr: &expr,
        import_entries: &nickel_search_dirs,
        prepared,
        source_fetch_overrides: source_overrides,
        root_registration,
        fix_hashes_source: prepared.fix_hashes.then_some(resolved.root_file.as_path()),
    })
}

struct OfflineSourcePreflightRequest<'a> {
    enabled: bool,
    file: &'a Path,
    import_entries: &'a [OsString],
    state_dir: &'a Path,
    store_prefix: &'a str,
    trust: Option<&'a source_bundle::SourceStoreTrust<'a>>,
    output_mode: BuildOutputMode,
}

fn run_offline_source_preflight_if_requested(
    request: OfflineSourcePreflightRequest<'_>,
) -> Result<Option<source_bundle::SourceOfflinePreflightReport>, RunError> {
    debug_assert!(!request.store_prefix.is_empty());
    debug_assert!(request.store_prefix.starts_with('/'));
    if !request.enabled {
        return Ok(None);
    }
    let preflight = source_bundle::offline_preflight_for_file(
        request.file,
        request.import_entries,
        request.state_dir,
        request.store_prefix,
        request.trust,
    )?;
    if source_bundle::source_offline_preflight_is_ready(&preflight) {
        return Ok(Some(preflight));
    }
    if request.output_mode == BuildOutputMode::EvaluationStream {
        eprintln!(
            "error: offline source preflight failed before evaluation stream admission: readiness={:?}",
            preflight.ready_class
        );
    } else {
        source_bundle::print_offline_preflight_report(&preflight, request.output_mode == BuildOutputMode::Json)?;
    }
    Err(RunError::Reported(1))
}

struct OfflineExprPreflightRequest<'a> {
    enabled: bool,
    expr: &'a str,
    import_entries: &'a [OsString],
    state_dir: &'a Path,
    store_prefix: &'a str,
    trust: Option<&'a source_bundle::SourceStoreTrust<'a>>,
    output_mode: BuildOutputMode,
}

fn run_offline_source_preflight_for_expr_if_requested(
    request: OfflineExprPreflightRequest<'_>,
) -> Result<Option<source_bundle::SourceOfflinePreflightReport>, RunError> {
    if !request.enabled {
        return Ok(None);
    }
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    run_offline_source_preflight_if_requested(OfflineSourcePreflightRequest {
        enabled: true,
        file: root.path(),
        import_entries: request.import_entries,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        trust: request.trust,
        output_mode: request.output_mode,
    })
}

struct ExprFetchOverridePlanRequest<'a> {
    is_enabled: bool,
    expr: &'a str,
    import_paths: &'a [std::ffi::OsString],
    state_dir: &'a Path,
    store_prefix: &'a str,
    trust: Option<&'a source_bundle::SourceStoreTrust<'a>>,
}

fn source_fetch_override_plan_for_expr_if_requested(
    request: ExprFetchOverridePlanRequest<'_>,
) -> Result<Option<source_bundle::SourceFetchOverridePlan>, RunError> {
    if !request.is_enabled {
        return Ok(None);
    }
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    source_bundle::source_fetch_override_plan_for_file(
        root.path(),
        request.import_paths,
        request.state_dir,
        request.store_prefix,
        request.trust,
    )
    .map(Some)
}

const SOURCE_ROOT_STORE_DIGEST_BYTES: usize = 20;
#[cfg(test)]
const NIX_BASE32_STORE_HASH_CHARS: usize = 32;
#[cfg(test)]
const FIRST_SOURCE_ROOT_PATCH_ORDER: u32 = 1;
const HEX_CHARS_PER_BYTE: usize = 2;
const HEX_RADIX: u32 = 16;

pub(crate) fn source_root_provider_store_name(output_digest_hex: &str) -> Result<String, RunError> {
    let digest_bytes = decode_blake3_hex(output_digest_hex)?;
    let hash_part = nix_compat::nixbase32::encode(&digest_bytes[..SOURCE_ROOT_STORE_DIGEST_BYTES]);
    Ok(format!("{hash_part}-{}", bootstrap_source_root::PROVIDER_NAME))
}

fn decode_blake3_hex(value: &str) -> Result<[u8; blake3::OUT_LEN], RunError> {
    let expected_hex_chars = blake3::OUT_LEN
        .checked_mul(HEX_CHARS_PER_BYTE)
        .ok_or_else(|| RunError::Internal("BLAKE3 hex length overflowed usize".to_string()))?;
    if value.len() != expected_hex_chars {
        return Err(RunError::Internal(format!(
            "source-root provider output digest must be {expected_hex_chars} lowercase hex chars"
        )));
    }
    debug_assert_eq!(value.len(), expected_hex_chars);
    let mut bytes = [0u8; blake3::OUT_LEN];
    for (idx, byte) in bytes.iter_mut().enumerate() {
        let start = idx
            .checked_mul(HEX_CHARS_PER_BYTE)
            .ok_or_else(|| RunError::Internal("BLAKE3 hex byte offset overflowed usize".to_string()))?;
        let end = start
            .checked_add(HEX_CHARS_PER_BYTE)
            .ok_or_else(|| RunError::Internal("BLAKE3 hex byte end overflowed usize".to_string()))?;
        let pair = &value[start..end];
        if !pair.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err(RunError::Internal("source-root provider output digest must be lowercase hex".to_string()));
        }
        *byte = u8::from_str_radix(pair, HEX_RADIX).map_err(|err| {
            RunError::Internal(format!("parsing source-root provider output digest byte {idx}: {err}"))
        })?;
    }
    debug_assert!(value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    Ok(bytes)
}

struct LoadedStage0InventoryPolicy {
    policy: protected_exec::ProtectedExecPolicy,
    digest_blake3: String,
}

fn load_stage0_inventory_policy(path: &Path) -> Result<LoadedStage0InventoryPolicy, RunError> {
    let nickel_search_dirs: Vec<OsString> = Vec::new();
    let inventory: protected_exec::Stage0Inventory = bootstrap_operation::capability(
        mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
        || {
            crunch_eval::evaluate_and_deserialize(path, &nickel_search_dirs)
                .map_err(|e| RunError::Eval(format!("loading stage0 inventory {}: {e}", path.display())))
        },
    )?;
    let policy = protected_exec::ProtectedExecPolicy::from_inventory(inventory)
        .map_err(|e| RunError::Internal(format!("validating stage0 inventory {}: {e}", path.display())))?;
    let digest_blake3 = policy.inventory_digest_blake3().to_string();
    Ok(LoadedStage0InventoryPolicy { policy, digest_blake3 })
}

fn run_bootstrap_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    let Command::Bootstrap(bootstrap) = command else {
        return Err(RunError::Internal("bootstrap helper requires a bootstrap command".to_string()));
    };
    let BootstrapCommandArgs {
        action,
        output,
        fetch,
        source_root,
        stagex_lineage,
        stagex_transition_root,
        offline_source_preflight,
        packages,
    } = bootstrap.as_ref();
    if let Some(action) = action {
        return run_bootstrap_action(ctx, action);
    }
    run_bootstrap_command(BootstrapCommandRequest {
        ctx,
        output,
        fetch: *fetch,
        source_root: source_root.as_deref(),
        stagex_lineage: stagex_lineage.as_deref(),
        stagex_transition_root: stagex_transition_root.as_deref(),
        offline_source_preflight: *offline_source_preflight,
        packages,
    })
}

fn run_bootstrap_full_source_host_tools(action: &BootstrapAction) -> Result<(), RunError> {
    let BootstrapAction::FullSourceRustHostTools {
        admission_report,
        make_root,
        make_attestation,
        cmake_root,
        cmake_attestation,
        python_root,
        python_attestation,
        perl_root,
        perl_attestation,
        busybox_root,
        busybox_attestation,
        linux_headers_root,
        linux_headers_attestation,
        output_dir,
    } = action
    else {
        return Err(RunError::Internal("expected FullSourceRustHostTools action".to_string()));
    };
    debug_assert!(!admission_report.as_os_str().is_empty());
    debug_assert!(!output_dir.as_os_str().is_empty());
    let manifest = full_source_rust_binding_shell::materialize_full_source_rust_host_tools(
        full_source_rust_binding_shell::FullSourceRustHostToolMaterializationRequest {
            admission_report_path: admission_report,
            make_root,
            make_attestation_path: make_attestation,
            cmake_root,
            cmake_attestation_path: cmake_attestation,
            python_root,
            python_attestation_path: python_attestation,
            perl_root,
            perl_attestation_path: perl_attestation,
            busybox_root,
            busybox_attestation_path: busybox_attestation,
            linux_headers_root,
            linux_headers_attestation_path: linux_headers_attestation,
            output_dir,
        },
    )
    .map_err(|error| RunError::Build(format!("full-source Rust host-tool evidence: {error}")))?;
    eprintln!("Materialized full-source Rust host-tool manifest {}", manifest.display());
    Ok(())
}

fn run_bootstrap_full_source_admit(ctx: &RunContext, action: &BootstrapAction) -> Result<(), RunError> {
    let BootstrapAction::FullSourceProviderAdmit {
        provider_dir,
        expected_output_blake3,
        source_closure,
        expected_source_closure_blake3,
        report,
        adopt_state,
    } = action
    else {
        return Err(RunError::Internal("expected FullSourceProviderAdmit action".to_string()));
    };
    debug_assert!(!provider_dir.as_os_str().is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let prepared = full_source_provider::cmd_admit_full_source_provider_deferred(
        provider_dir,
        expected_output_blake3,
        source_closure,
        expected_source_closure_blake3,
        report,
    )?;
    let adoption = (*adopt_state)
        .then(|| {
            full_source_provider::adopt_admitted_full_source_provider(
                &prepared.report,
                &ctx.store,
                &ctx.resolved_state_dir,
                &ctx.store_prefix,
                ctx.store_backend,
            )
        })
        .transpose()?;
    full_source_provider::render_full_source_provider_admission(&prepared, provider_dir, report, ctx.json)?;
    if let Some(logical_path) = adoption {
        eprintln!("Adopted admitted provider into local state: {logical_path}");
    }
    Ok(())
}

fn run_bootstrap_provider_or_validate_action(ctx: &RunContext, action: &BootstrapAction) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    match action {
        BootstrapAction::RustSourceProvider {
            recipe,
            route_plan,
            full_source_admission,
            full_source_host_tools,
            full_source_rust_sources,
            import_dir,
            smoke,
            smoke_evidence_dir,
            output_dir,
            scratch_dir,
        } => cmd_bootstrap_rust_source_provider(RustSourceProviderCommandRequest {
            recipe,
            route_plan: route_plan.as_deref(),
            full_source_admission: full_source_admission.as_deref(),
            full_source_host_tools: full_source_host_tools.as_deref(),
            full_source_rust_sources: full_source_rust_sources.as_deref(),
            import_dir: import_dir.as_deref(),
            output_dir,
            scratch_dir: scratch_dir.as_deref(),
            verbose: ctx.verbose,
            smoke: *smoke,
            smoke_evidence_dir: smoke_evidence_dir.as_deref(),
        }),
        BootstrapAction::FullSourceRustHostTools { .. } => run_bootstrap_full_source_host_tools(action),
        BootstrapAction::FullSourceProviderAdmit { .. } => run_bootstrap_full_source_admit(ctx, action),
        BootstrapAction::NativeToolchainClosure {
            rust_source_provider,
            host_root,
            target_root,
            output,
        } => native_toolchain_closure::cmd_materialize_native_toolchain_closure(
            native_toolchain_closure::NativeToolchainClosureOptions {
                rust_source_provider,
                host_root,
                target_root,
                output,
            },
        ),
        BootstrapAction::Validate {
            target,
            import_paths,
            evidence_dir,
            warmups,
            resume,
            jobs,
            strict_hermetic,
            impure,
        } => bootstrap_validate::cmd_bootstrap_validate(ctx, bootstrap_validate::BootstrapValidateOptions {
            target: target.clone(),
            import_paths: import_paths.clone(),
            evidence_dir: evidence_dir.clone(),
            warmups: warmups.clone(),
            resume: *resume,
            jobs: *jobs,
            strict_hermetic: *strict_hermetic,
            impure: *impure,
        }),
        _ => Err(RunError::Internal("unexpected bootstrap provider action".to_string())),
    }
}

fn run_bootstrap_action(ctx: &RunContext, action: &BootstrapAction) -> Result<(), RunError> {
    match action {
        BootstrapAction::ElfRelocate {
            file,
            depth,
            needed,
            runpath,
        } => {
            let count = elf_dynamic_fixup_shell::relocate_declared_file(file, *depth, needed, runpath)
                .map_err(|error| RunError::Build(error.to_string()))?;
            if ctx.json {
                println!("{}", serde_json::json!({ "file": file, "rewrite_count": count }));
            } else {
                println!("relocated {count} ELF dynamic references in {}", file.display());
            }
            Ok(())
        }
        BootstrapAction::Capabilities => source_root_capability::cmd_source_root_capabilities(ctx.json),
        BootstrapAction::TrustReport { proof_root } => {
            source_built_fixed_point_trust_report::cmd_bootstrap_trust_report(proof_root, ctx.json)
        }
        BootstrapAction::SourceBuiltReplay {
            proof_root,
            stage_id,
            capture_fd,
            expected_proof_digest,
            expected_action_plan_digest,
            host_mantle_digest,
            bwrap,
        } => source_built_fixed_point_shell::cmd_source_built_replay(
            proof_root,
            stage_id,
            *capture_fd,
            [expected_proof_digest, expected_action_plan_digest, host_mantle_digest],
            bwrap,
        ),
        BootstrapAction::ParityReport { require } => {
            bootstrap_parity::cmd_bootstrap_parity_report(Path::new("."), require, ctx.json)
        }
        _ => run_bootstrap_provider_or_validate_action(ctx, action),
    }
}

struct RustSourceProviderCommandRequest<'a> {
    recipe: &'a Path,
    route_plan: Option<&'a Path>,
    full_source_admission: Option<&'a Path>,
    full_source_host_tools: Option<&'a Path>,
    full_source_rust_sources: Option<&'a Path>,
    import_dir: Option<&'a Path>,
    output_dir: &'a Path,
    scratch_dir: Option<&'a Path>,
    verbose: bool,
    smoke: bool,
    smoke_evidence_dir: Option<&'a Path>,
}

fn cmd_bootstrap_rust_source_provider(request: RustSourceProviderCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.recipe.as_os_str().is_empty());
    debug_assert!(!request.output_dir.as_os_str().is_empty());
    if let Some(import_dir) = request.import_dir {
        return cmd_import_rust_source_provider(
            import_dir,
            request.output_dir,
            request.smoke,
            request.smoke_evidence_dir,
        );
    }
    let scratch = bootstrap_operation::capability(
        mantle_application_contract::bootstrap_effects::BootstrapEffect::WriteOutput,
        || rust_source_provider_scratch::prepare_rust_source_provider_scratch(request.scratch_dir),
    )?;
    match materialize_requested_rust_source_provider(&request, scratch.path()) {
        Ok(materialized) => {
            let prepared_smoke = if request.smoke {
                Some(bootstrap_operation::prepare_provider_smoke(
                    &materialized.output_path,
                    request.smoke_evidence_dir,
                )?)
            } else {
                None
            };
            eprintln!("Materialized Rust source provider {}", materialized.output_path.display());
            eprintln!("  recipe_digest_blake3: {}", materialized.recipe_digest_blake3);
            eprintln!("  metadata_path: {}", materialized.metadata_path.display());
            eprintln!("  metadata_digest_blake3: {}", materialized.metadata_digest_blake3);
            if matches!(&scratch, rust_source_provider_scratch::RustSourceProviderScratch::Persistent(_)) {
                eprintln!("  retained_scratch: {}", scratch.path().display());
            }
            if let Some(prepared) = prepared_smoke {
                render_rust_source_provider_smoke(prepared)?;
            }
            Ok(())
        }
        Err(err) => {
            let preserved_scratch = scratch.preserve();
            Err(RunError::Build(format!(
                "Rust source provider materialization failed closed: {err} preserved_scratch={}",
                preserved_scratch.display()
            )))
        }
    }
}

fn materialize_requested_rust_source_provider(
    request: &RustSourceProviderCommandRequest<'_>,
    scratch_dir: &Path,
) -> Result<rust_source_provider::RustSourceProviderMaterialization, rust_source_provider::RustSourceProviderError> {
    debug_assert!(!request.recipe.as_os_str().is_empty());
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    if request.full_source_admission.is_none() && request.full_source_host_tools.is_some() {
        return Err(rust_source_provider::RustSourceProviderError::Validate(
            "--full-source-host-tools requires --full-source-admission".to_string(),
        ));
    }
    if request.full_source_admission.is_none() && request.full_source_rust_sources.is_some() {
        return Err(rust_source_provider::RustSourceProviderError::Validate(
            "--full-source-rust-sources requires --full-source-admission".to_string(),
        ));
    }
    if let Some(admission_report_path) = request.full_source_admission {
        let err = |flag| {
            rust_source_provider::RustSourceProviderError::Validate(format!(
                "full-source native admission requires {flag}"
            ))
        };
        let bound = rust_source_provider::FullSourceBoundRustProviderRequest {
            recipe_path: request.recipe,
            route_plan_path: request.route_plan,
            admission_report_path,
            host_tool_manifest_path: request.full_source_host_tools.ok_or_else(|| err("--full-source-host-tools"))?,
            rust_source_archive_dir: request
                .full_source_rust_sources
                .ok_or_else(|| err("--full-source-rust-sources"))?,
            output_dir: request.output_dir,
            scratch_dir,
            verbose: request.verbose,
        };
        return rust_source_provider::materialize_full_source_bound_rust_provider_with_route_plan(bound);
    }
    rust_source_provider::materialize_rust_source_provider_with_route_plan(
        request.recipe,
        request.route_plan,
        request.output_dir,
        scratch_dir,
        request.verbose,
    )
}

fn cmd_import_rust_source_provider(
    import_dir: &Path,
    output_dir: &Path,
    smoke: bool,
    smoke_evidence_dir: Option<&Path>,
) -> Result<(), RunError> {
    let provider_copy = rust_source_provider::import_rust_source_provider(import_dir, output_dir)
        .map_err(|err| RunError::Build(format!("Rust source provider import failed closed: {err}")))?;
    let prepared_smoke = if smoke {
        Some(bootstrap_operation::prepare_provider_smoke(&provider_copy.output_path, smoke_evidence_dir)?)
    } else {
        None
    };
    eprintln!("Imported Rust source provider {}", provider_copy.output_path.display());
    eprintln!("  input: {}", provider_copy.input_path.display());
    eprintln!("  metadata_path: {}", provider_copy.validation.metadata_path.display());
    eprintln!("  metadata_digest_blake3: {}", provider_copy.validation.metadata_digest_blake3);
    eprintln!("  policy_digest_blake3: {}", provider_copy.validation.validation.policy_digest_blake3);
    if let Some(prepared) = prepared_smoke {
        render_rust_source_provider_smoke(prepared)?;
    }
    Ok(())
}

fn render_rust_source_provider_smoke(prepared: bootstrap_operation::PreparedProviderSmoke) -> Result<(), RunError> {
    let smoke = &prepared.smoke;
    let evidence = &prepared.evidence;
    debug_assert!(!smoke.target_triple.is_empty());
    debug_assert!(!smoke.output_digest_blake3.is_empty());
    eprintln!("Smoked Rust source provider {}", smoke.provider_path.display());
    eprintln!("  rustc_path: {}", smoke.rustc_path.display());
    eprintln!("  target_triple: {}", smoke.target_triple);
    eprintln!("  smoke_source: {}", smoke.source_path.display());
    eprintln!("  smoke_output: {}", smoke.output_path.display());
    eprintln!("  smoke_output_digest_blake3: {}", smoke.output_digest_blake3);
    if !smoke.stdout.is_empty() {
        eprintln!("  smoke_stdout: {}", smoke.stdout.trim_end());
    }
    if !smoke.stderr.is_empty() {
        eprintln!("  smoke_stderr: {}", smoke.stderr.trim_end());
    }
    if let Some(evidence) = evidence {
        eprintln!("  smoke_evidence_dir: {}", evidence.evidence_dir.display());
        eprintln!("  smoke_evidence_summary: {}", evidence.summary_path.display());
        eprintln!("  smoke_evidence_metadata_digest_blake3: {}", evidence.metadata_digest_blake3);
        eprintln!("  smoke_evidence_policy_digest_blake3: {}", evidence.policy_digest_blake3);
    }
    Ok(())
}

struct BootstrapCommandRequest<'a> {
    ctx: &'a RunContext,
    output: &'a Path,
    fetch: bool,
    source_root: Option<&'a Path>,
    stagex_lineage: Option<&'a Path>,
    stagex_transition_root: Option<&'a Path>,
    offline_source_preflight: bool,
    packages: &'a [String],
}

fn run_bootstrap_command(request: BootstrapCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.output.as_os_str().is_empty());
    debug_assert!(!request.ctx.store.as_os_str().is_empty());
    let mode =
        bootstrap_source_root::select_bootstrap_provider(request.fetch, request.source_root, request.stagex_lineage)
            .map_err(|err| RunError::Internal(err.to_string()))?;
    match mode {
        bootstrap_source_root::BootstrapProviderMode::LegacyFetch => cmd_bootstrap_fetch(BootstrapFetchRequest {
            output: request.output,
            store_dir: &request.ctx.store,
            state_dir: &request.ctx.resolved_state_dir,
            backend: request.ctx.store_backend,
            verbose: request.ctx.verbose,
            offline_source_preflight: request.offline_source_preflight,
        }),
        bootstrap_source_root::BootstrapProviderMode::SourceRoot => {
            let manifest_path = request
                .source_root
                .ok_or_else(|| RunError::Internal("source-root mode requires a manifest path".to_string()))?;
            source_root_provider_flow::materialize_source_root_provider(
                request.output,
                manifest_path,
                &request.ctx.store,
                request.ctx.verbose,
            )
        }
        bootstrap_source_root::BootstrapProviderMode::StagexLineage => {
            let manifest_path = request
                .stagex_lineage
                .ok_or_else(|| RunError::Internal("stagex-lineage mode requires a manifest path".to_string()))?;
            let transition_root = request.stagex_transition_root.ok_or_else(|| {
                RunError::Internal("stagex-lineage provider publication requires --stagex-transition-root".to_string())
            })?;
            cmd_bootstrap_stagex_lineage(request.output, manifest_path, transition_root)
        }
        bootstrap_source_root::BootstrapProviderMode::FullSource => Err(RunError::Internal(
            "full-source mode is selected by bootstrap/seed.ncl, not the compatibility bootstrap command".to_string(),
        )),
        bootstrap_source_root::BootstrapProviderMode::NixPackages => cmd_bootstrap(request.output, request.packages),
    }
}

fn cmd_bootstrap_stagex_lineage(output: &Path, manifest_path: &Path, transition_root: &Path) -> Result<(), RunError> {
    let provider_outcome = stagex_provider::materialize_stagex_provider(stagex_provider::StagexProviderRequest {
        lineage_manifest_path: manifest_path,
        transition_root,
        output_path: output,
    })
    .map_err(|error| RunError::Internal(error.to_string()))?;
    debug_assert!(!provider_outcome.output_digest_blake3.is_empty());
    debug_assert!(!provider_outcome.receipt_path.as_os_str().is_empty());
    eprintln!("StageX intermediate provider published:");
    eprintln!("  output: {}", provider_outcome.output_path.display());
    eprintln!("  receipt: {}", provider_outcome.receipt_path.display());
    eprintln!("  normalized_provider_digest_blake3: {}", provider_outcome.normalized_provider_digest_blake3);
    eprintln!("  output_digest_blake3: {}", provider_outcome.output_digest_blake3);
    eprintln!("  final_bundle_digest_blake3: {}", provider_outcome.final_bundle_digest_blake3);
    eprintln!(
        "  provider_validation_audit_digest_blake3: {}",
        provider_outcome.provider_validation_audit_digest_blake3
    );
    eprintln!(
        "  provider_validation_report_digest_blake3: {}",
        provider_outcome.provider_validation_report_digest_blake3
    );
    Ok(())
}

fn run_project_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    let cwd = current_dir_or_error()?;
    debug_assert!(!cwd.as_os_str().is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    match command {
        Command::Init => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Init, &cwd, &[])?;
            project_cmd::cmd_init(&cwd)
        }
        Command::Check { probes, trust } => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Check, &cwd, &[])?;
            let output = if ctx.json {
                project_cmd::ProjectCheckOutput::Json
            } else {
                project_cmd::ProjectCheckOutput::Human
            };
            project_cmd::cmd_check(&cwd, output, *probes, *trust)
        }
        Command::Show => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Show, &cwd, &[])?;
            project_cmd::cmd_show(&cwd)
        }
        Command::Refresh { no_network, names } => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Refresh, &cwd, names)?;
            project_cmd::cmd_refresh(&cwd, names, *no_network)
        }
        Command::ListStale { no_network } => {
            command_input::admit_project_lifecycle_for(ProjectOperation::ListStale, &cwd, &[])?;
            project_cmd::cmd_list_stale(&cwd, *no_network)
        }
        Command::Upgrade => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Upgrade, &cwd, &[])?;
            project_cmd::cmd_upgrade(&cwd)
        }
        _ => Err(RunError::Internal("project helper requires a project command".to_string())),
    }
}

fn run_release_command(ctx: &RunContext, action: ReleaseAction) -> Result<(), RunError> {
    release_cmd::cmd_release(action, &current_dir_or_error()?, &ctx.resolved_state_dir, ctx.json)
}

fn run_attest_command(ctx: &RunContext, action: AttestAction) -> Result<(), RunError> {
    let (current_dir, source_admission) = (current_dir_or_error()?, ctx.store_source_admission());
    attest_cmd::cmd_attest(action, attest_cmd::AttestCommandContext {
        current_dir: &current_dir,
        output_dir: &ctx.store,
        state_dir: &ctx.resolved_state_dir,
        backend: ctx.store_backend,
        store_dir: &ctx.store_prefix,
        base_state_dirs: &ctx.base_state_dirs,
        source_admission: source_admission.as_ref(),
        is_json: ctx.json,
    })
}

struct RustPlanCaptureRequest<'a> {
    root: PathBuf,
    cargo: &'a Path,
    rustc: &'a Path,
    compiler_policy_mode: &'a str,
    compiler_policy_provider_manifest: Option<&'a Path>,
    compiler_policy_provider_manifest_digest: Option<&'a str>,
    targets: &'a [String],
    profile: &'a str,
    features: &'a [String],
    all_features: bool,
    no_default_features: bool,
    no_cargo_oracle: bool,
    c_compiler_route_json: Option<&'a str>,
    deterministic_release_paths: bool,
    execution_output_root: Option<&'a Path>,
}

struct CapturedRustPlan {
    receipt: rust_plan::RustPlanReceipt,
    compiler_policy: rust_plan::RustCompilerPolicySelection,
    c_compiler_route: Option<source_toolchain_closure::ReceiptBoundCCompilerRoute>,
}

fn capture_rust_plan_command(request: RustPlanCaptureRequest<'_>) -> Result<CapturedRustPlan, RunError> {
    debug_assert!(!request.root.as_os_str().is_empty());
    debug_assert!(!request.cargo.as_os_str().is_empty());
    debug_assert!(!request.rustc.as_os_str().is_empty());
    rust_plan_execution::through_rust_port(
        mantle_application_contract::rust_operations::RustOperation::CapturePlan,
        || {
            let c_compiler_route =
                rust_plan::receipt_bound_c_compiler_route_from_cli_json(request.c_compiler_route_json)?;
            let path_remaps = if request.deterministic_release_paths {
                rust_plan::deterministic_release_path_remaps_with_c_compiler(
                    &request.root,
                    request.execution_output_root,
                    c_compiler_route.as_ref(),
                )
            } else {
                Vec::new()
            };
            let compiler_policy = rust_plan::rust_compiler_policy_selection(
                request.compiler_policy_mode,
                request.compiler_policy_provider_manifest.map(Path::to_path_buf),
                request.compiler_policy_provider_manifest_digest.map(str::to_string),
            )?;
            let profile_table = rust_plan::load_root_profile_table(&request.root)?;
            let options = rust_plan::RustPlanOptions {
                root: request.root,
                cargo: request.cargo.to_path_buf(),
                rustc: request.rustc.to_path_buf(),
                host_triple: rust_plan::host_target_triple(),
                targets: request.targets.to_vec(),
                profile: request.profile.to_string(),
                profile_table,
                workspace_members: std::collections::BTreeSet::new(),
                features: request.features.to_vec(),
                all_features: request.all_features,
                no_default_features: request.no_default_features,
                no_cargo_oracle: request.no_cargo_oracle,
                deterministic_release_paths: request.deterministic_release_paths,
                path_remaps,
            };
            let receipt = rust_plan::capture_rust_plan(&options)?;
            Ok(CapturedRustPlan {
                receipt,
                compiler_policy,
                c_compiler_route,
            })
        },
        |captured| mantle_application_contract::rust_operations::RustEvidence::Plan {
            receipt_hash: &captured.receipt.receipt_hash,
            workspace: &captured.receipt.workspace_root,
            packages: captured.receipt.source_closure.sources.len(),
            declared_packages: captured.receipt.package_count,
        },
    )
}

struct RustPlanDispatchContext<'a> {
    ctx: &'a RunContext,
    rustc: &'a Path,
    execution_mode: RustPlanExecutionMode,
    local_rust_cache: RustLocalCacheMode,
    shared_input: RustSharedCacheCliInput<'a>,
    execution_output_root: Option<&'a Path>,
    rust_wait_diagnostics: Option<&'a Path>,
    capture_request: RustPlanCaptureRequest<'a>,
}

fn execute_captured_rust_plan(dispatch: RustPlanDispatchContext<'_>) -> Result<(), RunError> {
    debug_assert!(!dispatch.rustc.as_os_str().is_empty());
    debug_assert!(dispatch.ctx.store_prefix.starts_with('/'));
    let captured = capture_rust_plan_command(dispatch.capture_request)?;
    rust_plan::set_receipt_bound_c_compiler_route_override(captured.c_compiler_route)?;
    let local_cache = prepare_rust_plan_local_cache(
        dispatch.ctx,
        dispatch.rustc,
        dispatch.local_rust_cache,
        dispatch.execution_mode,
        dispatch.shared_input,
    )?;
    let wait_diagnostics =
        native_wait_runtime(dispatch.rust_wait_diagnostics, dispatch.rustc, &captured.compiler_policy)?;
    rust_plan_execution::execute_rust_plan_receipt(RustPlanExecutionRequest {
        receipt: captured.receipt,
        rustc: dispatch.rustc,
        compiler_policy: captured.compiler_policy,
        output_root: dispatch.execution_output_root,
        mode: dispatch.execution_mode,
        local_cache,
        wait_diagnostics,
        json: dispatch.ctx.json,
    })
}

fn validate_rust_plan_cache_support(
    ctx: &RunContext,
    local_mode: RustLocalCacheMode,
    shared_mode: RustSharedCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<(), RunError> {
    validate_rust_local_cache_mode(local_mode, execution_mode)?;
    if !ctx.store_backend.profile().rust_unit_cache
        && (local_mode != RustLocalCacheMode::Off || shared_mode != RustSharedCacheMode::Off)
    {
        return Err(RunError::Build(format!("{}-rust-cache-unsupported", ctx.store_backend.as_str())));
    }
    Ok(())
}

fn build_rust_plan_dispatch_context<'a>(
    ctx: &'a RunContext,
    command: &'a Command,
    root: PathBuf,
    execution_mode: RustPlanExecutionMode,
) -> Result<RustPlanDispatchContext<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let Command::RustPlan(rust_plan) = command else {
        return Err(RunError::Internal("run_rust_plan_command called with non-RustPlan command".to_string()));
    };
    let RustPlanCommandArgs {
        cargo,
        rustc,
        compiler_policy_mode,
        compiler_policy_provider_manifest,
        compiler_policy_provider_manifest_digest,
        targets,
        profile,
        features,
        all_features,
        no_default_features,
        no_cargo_oracle,
        source_built_c_compiler_route_json,
        deterministic_release_paths,
        execution_output_root,
        rust_wait_diagnostics,
        local_rust_cache,
        shared_rust_cache,
        shared_rust_cache_sources,
        shared_rust_cache_publish_target,
        shared_rust_cache_trusted_keys,
        shared_rust_cache_producer_policies,
        shared_rust_cache_signing_key,
        shared_rust_cache_offline,
        ..
    } = rust_plan.as_ref();
    validate_rust_plan_cache_support(ctx, *local_rust_cache, *shared_rust_cache, execution_mode)?;
    Ok(RustPlanDispatchContext {
        ctx,
        rustc,
        execution_mode,
        local_rust_cache: *local_rust_cache,
        shared_input: RustSharedCacheCliInput {
            mode: *shared_rust_cache,
            sources: shared_rust_cache_sources,
            publish_target: shared_rust_cache_publish_target.as_deref(),
            trusted_keys: shared_rust_cache_trusted_keys,
            producer_policies: shared_rust_cache_producer_policies,
            signing_key: shared_rust_cache_signing_key.as_deref(),
            offline: *shared_rust_cache_offline,
        },
        execution_output_root: execution_output_root.as_deref(),
        rust_wait_diagnostics: rust_wait_diagnostics.as_deref(),
        capture_request: RustPlanCaptureRequest {
            root,
            cargo,
            rustc,
            compiler_policy_mode,
            compiler_policy_provider_manifest: compiler_policy_provider_manifest.as_deref(),
            compiler_policy_provider_manifest_digest: compiler_policy_provider_manifest_digest.as_deref(),
            targets,
            profile,
            features,
            all_features: *all_features,
            no_default_features: *no_default_features,
            no_cargo_oracle: *no_cargo_oracle,
            c_compiler_route_json: source_built_c_compiler_route_json.as_deref(),
            deterministic_release_paths: *deterministic_release_paths,
            execution_output_root: execution_output_root.as_deref(),
        },
    })
}

fn run_rust_plan_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let Command::RustPlan(rust_plan) = command else {
        return Err(RunError::Internal("run_rust_plan_command called with non-RustPlan command".to_string()));
    };
    let RustPlanCommandArgs {
        root,
        execute_first_supported_unit,
        execute_first_dependency_chain,
        execute_target_topology,
        execute_host_artifact_topology,
        execute_topology,
        execute_dev_dependency_test_topology,
        execute_workspace_dependency_topology,
        execute_patch_source_topology,
        ..
    } = rust_plan.as_ref();
    let execution_mode = select_rust_plan_execution_mode(RustPlanExecutionSelection {
        first_supported: *execute_first_supported_unit,
        first_dependency_chain: *execute_first_dependency_chain,
        target_topology: *execute_target_topology,
        host_artifact_topology: *execute_host_artifact_topology,
        topology: *execute_topology,
        dev_dependency_test_topology: *execute_dev_dependency_test_topology,
        workspace_dependency_topology: *execute_workspace_dependency_topology,
        patch_source_topology: *execute_patch_source_topology,
    });
    let root = match root {
        Some(root) => root.clone(),
        None => rust_plan_execution::current_workspace_directory()?,
    };
    let dispatch = build_rust_plan_dispatch_context(ctx, command, root, execution_mode)?;
    execute_captured_rust_plan(dispatch)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum RustPlanExecutionMode {
    FirstSupported,
    FirstDependencyChain,
    TargetTopology,
    HostArtifactTopology,
    Topology,
    DevDependencyTestTopology,
    WorkspaceDependencyTopology,
    PatchSourceTopology,
    PrintOnly,
}

#[derive(Debug, Clone, Copy)]
struct RustPlanExecutionSelection {
    first_supported: bool,
    first_dependency_chain: bool,
    target_topology: bool,
    host_artifact_topology: bool,
    topology: bool,
    dev_dependency_test_topology: bool,
    workspace_dependency_topology: bool,
    patch_source_topology: bool,
}

fn select_rust_plan_execution_mode(selection: RustPlanExecutionSelection) -> RustPlanExecutionMode {
    match selection {
        selected if selected.first_supported => RustPlanExecutionMode::FirstSupported,
        selected if selected.first_dependency_chain => RustPlanExecutionMode::FirstDependencyChain,
        selected if selected.target_topology => RustPlanExecutionMode::TargetTopology,
        selected if selected.host_artifact_topology => RustPlanExecutionMode::HostArtifactTopology,
        selected if selected.topology => RustPlanExecutionMode::Topology,
        selected if selected.dev_dependency_test_topology => RustPlanExecutionMode::DevDependencyTestTopology,
        selected if selected.workspace_dependency_topology => RustPlanExecutionMode::WorkspaceDependencyTopology,
        selected if selected.patch_source_topology => RustPlanExecutionMode::PatchSourceTopology,
        _ => RustPlanExecutionMode::PrintOnly,
    }
}

/// Validate the local Rust cache and execution-mode pairing through the application policy.
fn validate_rust_local_cache_mode(
    mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<(), RunError> {
    let is_cache_enabled = !matches!(mode, RustLocalCacheMode::Off);
    let is_execution_enabled = !matches!(execution_mode, RustPlanExecutionMode::PrintOnly);
    let request = mantle_application_contract::RustLocalCacheRequest {
        is_cache_enabled,
        is_execution_enabled,
    };
    mantle_application_contract::validate_rust_local_cache_input(&request)
        .map_err(|blocker| RunError::Internal(blocker.as_message().to_string()))
}

const SHARED_RUST_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const SHARED_RUST_PRODUCER_ID: &str = "mantle-rust-plan";

struct RustSharedCacheCliInput<'a> {
    mode: RustSharedCacheMode,
    sources: &'a [String],
    publish_target: Option<&'a str>,
    trusted_keys: &'a [String],
    producer_policies: &'a [String],
    signing_key: Option<&'a Path>,
    offline: bool,
}

fn prepare_rust_plan_local_cache(
    ctx: &RunContext,
    rustc: &Path,
    mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
    shared_input: RustSharedCacheCliInput<'_>,
) -> Result<Option<rust_plan::RustUnitLocalCacheSelection>, RunError> {
    validate_rust_local_cache_mode(mode, execution_mode)?;
    validate_rust_shared_cache_cli_input(&shared_input, mode, execution_mode)?;
    let (reads_enabled, writes_enabled, policy_id) = match mode {
        RustLocalCacheMode::Off => return Ok(None),
        RustLocalCacheMode::Read => (true, false, "mantle-rust-local-cache-read-v1"),
        RustLocalCacheMode::ReadWrite => (true, true, "mantle-rust-local-cache-read-write-v1"),
    };
    let max_candidates = u32::try_from(crunch_rust_cache_core::MAX_RESULT_CANDIDATES)
        .map_err(|_| RunError::Internal("local cache candidate limit exceeds u32".to_string()))?;
    let policy = crunch_rust_cache_core::LocalCachePolicy {
        schema: crunch_rust_cache_core::LOCAL_CACHE_POLICY_SCHEMA.to_string(),
        policy_id: policy_id.to_string(),
        reads_enabled,
        writes_enabled,
        execute_after_rejection: true,
        max_candidates,
        max_tree_entries: crunch_rust_cache_core::MAX_TREE_ENTRIES,
        max_tree_depth: crunch_rust_cache_core::MAX_TREE_DEPTH,
        max_tree_bytes: crunch_rust_cache_core::MAX_TREE_BYTES,
    };
    let mut selection = rust_plan_execution::through_rust_port(
        mantle_application_contract::rust_operations::RustOperation::OpenLocalCache,
        || {
            let cache = crunch_rust_cache::RustCache::open(crunch_store::StoreConfig {
                backend: ctx.store_backend,
                state_dir: ctx.resolved_state_dir.clone(),
                output_dir: ctx.store.clone(),
                remote_cache_urls: Vec::new(),
                fallback_mode: crunch_store::StoreFallbackMode::Strict,
                store_dir: ctx.store_prefix.clone(),
                base_state_dirs: Vec::new(),
                source_admission: None,
            })
            .map_err(|error| RunError::Internal(format!("opening local Rust unit cache: {error}")))?;
            rust_plan::rust_unit_local_cache_selection(Arc::new(cache), policy, rustc)
        },
        rust_plan::RustUnitLocalCacheSelection::application_evidence,
    )?;
    selection.shared = prepare_rust_plan_shared_cache(shared_input, mode, execution_mode)?;
    assert_eq!(selection.policy.reads_enabled, reads_enabled);
    assert_eq!(selection.policy.writes_enabled, writes_enabled);
    Ok(Some(selection))
}

/// Map the CLI shared-cache mode onto the application contract mode.
fn shared_cache_mode(mode: RustSharedCacheMode) -> mantle_application_contract::SharedCacheMode {
    match mode {
        RustSharedCacheMode::Off => mantle_application_contract::SharedCacheMode::Off,
        RustSharedCacheMode::Read => mantle_application_contract::SharedCacheMode::Read,
        RustSharedCacheMode::ReadWrite => mantle_application_contract::SharedCacheMode::ReadWrite,
    }
}

/// Validate the shared Rust cache input through the application policy.
fn validate_rust_shared_cache_cli_input(
    input: &RustSharedCacheCliInput<'_>,
    local_mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<(), RunError> {
    let request = mantle_application_contract::RustSharedCacheRequest {
        mode: shared_cache_mode(input.mode),
        is_execution_enabled: !matches!(execution_mode, RustPlanExecutionMode::PrintOnly),
        is_local_cache_enabled: !matches!(local_mode, RustLocalCacheMode::Off),
        is_local_cache_read_write: matches!(local_mode, RustLocalCacheMode::ReadWrite),
        has_sources: !input.sources.is_empty(),
        has_trusted_keys: !input.trusted_keys.is_empty(),
        has_producer_policies: !input.producer_policies.is_empty(),
        has_publish_target: input.publish_target.is_some(),
        has_signing_key: input.signing_key.is_some(),
        is_offline: input.offline,
    };
    mantle_application_contract::validate_rust_shared_cache_input(&request)
        .map_err(|blocker| RunError::Internal(blocker.as_message().to_string()))
}

struct SharedRustCachePolicyInput {
    policy_id: String,
    is_publish_enabled: bool,
    is_offline: bool,
}

fn build_shared_rust_cache_policy(
    input: SharedRustCachePolicyInput,
) -> Result<crunch_rust_cache::shared::SharedRustCachePolicy, RunError> {
    let SharedRustCachePolicyInput {
        policy_id,
        is_publish_enabled,
        is_offline,
    } = input;
    debug_assert!(!policy_id.is_empty());
    let max_sources = u32::try_from(crunch_rust_cache::shared::MAX_SHARED_SOURCES)
        .map_err(|_| RunError::Internal("shared cache max sources exceeds u32".to_string()))?;
    let max_candidates = u32::try_from(crunch_rust_cache::shared::MAX_SHARED_CANDIDATES)
        .map_err(|_| RunError::Internal("shared cache max candidates exceeds u32".to_string()))?;
    let policy = crunch_rust_cache::shared::SharedRustCachePolicy {
        schema: crunch_rust_cache::shared::SHARED_CACHE_POLICY_SCHEMA.to_string(),
        policy_id,
        reads_enabled: true,
        publishes_enabled: is_publish_enabled,
        offline: is_offline,
        execute_after_rejection: true,
        block_on_conflict: true,
        max_sources,
        max_candidates,
        max_metadata_bytes: crunch_rust_cache::shared::MAX_SHARED_METADATA_BYTES,
        max_transfer_bytes: crunch_rust_cache::shared::MAX_SHARED_TRANSFER_BYTES,
        max_redirects: 0,
        max_retries: 0,
    };
    crunch_rust_cache::shared::validate_shared_cache_policy(&policy)
        .map_err(|error| RunError::Internal(error.to_string()))?;
    debug_assert!(policy.reads_enabled);
    Ok(policy)
}

fn prepare_rust_plan_shared_cache(
    input: RustSharedCacheCliInput<'_>,
    local_mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<Option<rust_plan::RustUnitSharedCacheSelection>, RunError> {
    validate_rust_shared_cache_cli_input(&input, local_mode, execution_mode)?;
    let (policy_id, is_publish_enabled) = match input.mode {
        RustSharedCacheMode::Off => return Ok(None),
        RustSharedCacheMode::Read => ("mantle-shared-rust-read-v1".to_string(), false),
        RustSharedCacheMode::ReadWrite => ("mantle-shared-rust-read-write-v1".to_string(), true),
    };
    let sources = input.sources.iter().map(|source| open_rust_result_source(source)).collect::<Result<Vec<_>, _>>()?;
    let publication_source = input.publish_target.map(open_rust_result_source).transpose()?;
    let trusted_keys = trusted_keys::parse_shared_rust_result_keys(input.trusted_keys)?;
    let mut producer_policies = input.producer_policies.to_vec();
    producer_policies.sort();
    producer_policies.dedup();
    let trust_policy_id = trusted_keys::shared_rust_trust_policy_id(&producer_policies, &trusted_keys)?;
    let trust_policy = crunch_rust_cache_core::shared::RustResultTrustPolicy {
        schema: crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA.to_string(),
        policy_id: trust_policy_id,
        accepted_producer_policy_ids: producer_policies.clone(),
        trusted_keys,
    };
    crunch_rust_cache_core::shared::validate_trust_policy(&trust_policy)
        .map_err(|error| RunError::Internal(String::from(error.code())))?;
    let signing = input
        .signing_key
        .map(|path| {
            rust_plan_execution::through_rust_port(
                mantle_application_contract::rust_operations::RustOperation::ReadSigningKey,
                || shared_rust_signing_key::load_shared_rust_signing_key(path),
                |(signer, _)| mantle_application_contract::rust_operations::RustEvidence::SigningKey { signer },
            )
        })
        .transpose()?;
    let (signer_name, signing_key) = match signing {
        Some((name, key)) => (name, Some(Arc::new(key))),
        None => ("shared-rust-read-only".to_string(), None),
    };
    let policy = build_shared_rust_cache_policy(SharedRustCachePolicyInput {
        policy_id,
        is_publish_enabled,
        is_offline: input.offline,
    })?;
    let selection = rust_plan::RustUnitSharedCacheSelection {
        policy,
        trust_policy,
        sources,
        publication_source,
        producer: crunch_rust_cache_core::shared::RustResultProducerIdentity {
            producer_id: SHARED_RUST_PRODUCER_ID.to_string(),
            producer_policy_id: producer_policies[0].clone(),
        },
        signer_name,
        signing_key,
    };
    assert!(!selection.sources.is_empty());
    assert!(!selection.trust_policy.trusted_keys.is_empty());
    Ok(Some(selection))
}

fn open_rust_result_source(source: &str) -> Result<Arc<dyn crunch_rust_cache::shared::RustResultSource>, RunError> {
    if source.starts_with("http://") || source.starts_with("https://") {
        let http = crunch_rust_cache::shared::HttpRustResultSource::new(source, SHARED_RUST_HTTP_TIMEOUT)
            .map_err(|error| RunError::Internal(format!("opening shared Rust HTTP source: {error}")))?;
        return Ok(Arc::new(http));
    }
    rust_plan_execution::through_rust_port(
        mantle_application_contract::rust_operations::RustOperation::OpenSharedSource,
        || {
            let directory = crunch_rust_cache::shared::DirectoryRustResultSource::open(PathBuf::from(source), false)
                .map_err(|error| RunError::Internal(format!("opening shared Rust directory source: {error}")))?;
            Ok(Arc::new(directory) as Arc<dyn crunch_rust_cache::shared::RustResultSource>)
        },
        |directory| mantle_application_contract::rust_operations::RustEvidence::SharedSource {
            directory: directory.source_id(),
            exists: Path::new(source).is_dir(),
        },
    )
}

pub(crate) struct RustPlanExecutionRequest<'a> {
    pub(crate) receipt: rust_plan::RustPlanReceipt,
    pub(crate) rustc: &'a Path,
    pub(crate) compiler_policy: rust_plan::RustCompilerPolicySelection,
    pub(crate) output_root: Option<&'a Path>,
    pub(crate) mode: RustPlanExecutionMode,
    pub(crate) local_cache: Option<rust_plan::RustUnitLocalCacheSelection>,
    pub(crate) wait_diagnostics: Option<std::sync::Arc<std::sync::Mutex<rust_plan::NativeWaitRuntime>>>,
    pub(crate) json: bool,
}

fn run_adhoc_package(
    ctx: &shell_cmd::AdhocResolveContext<'_>,
    package: &str,
    explicit_bin: Option<&str>,
    args: &[OsString],
) -> Result<(), RunError> {
    let specs = vec![package.to_string()];
    let adhoc = shell_cmd::resolve_adhoc_packages_and_materialize(&specs, explicit_bin, ctx)?;
    let pkg = adhoc
        .pkgs
        .first()
        .ok_or_else(|| RunError::Internal(format!("package '{package}' resolved to empty package list")))?;
    if adhoc.report.used_user_store_overlay || pkg.needs_overlay {
        let user_store = pkg.overlay_store_dir.as_deref().unwrap_or(adhoc.user_store_dir.as_path());
        let (logical_bin, _physical_bin) = nixpkgs_adhoc::resolve_adhoc_run_binary_with_overlay(pkg, Some(user_store))?;
        let env = std::collections::BTreeMap::new();
        let code = nixpkgs_adhoc::exec_in_user_store_overlay(
            user_store,
            &adhoc.store_prefix,
            &logical_bin,
            args,
            &env,
            false,
        )?;
        return exit_if_nonzero(code);
    }
    let exe_path = nixpkgs_adhoc::resolve_adhoc_run_binary(pkg)?;
    let status = std::process::Command::new(&exe_path)
        .args(args)
        .status()
        .map_err(|err| RunError::Internal(format!("exec {}: {err}", exe_path.display())))?;
    exit_if_nonzero(child_exec::child_exit_code(status))
}

fn run_run_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    match command {
        Command::Run {
            name,
            import_paths,
            jobs,
            no_substitute: _,
            signing_key,
            trust_unsigned,
            bin,
            run_args,
        } => run_package_command(PackageCommandRequest {
            ctx,
            name: name.as_deref(),
            import_paths,
            jobs: *jobs,
            signing_key: signing_key.as_deref(),
            trust_unsigned: *trust_unsigned,
            bin: bin.as_deref(),
            run_args,
        }),
        _ => Err(RunError::Internal("run helper requires a run command".to_string())),
    }
}

struct PackageCommandRequest<'a> {
    ctx: &'a RunContext,
    name: Option<&'a str>,
    import_paths: &'a [PathBuf],
    jobs: Option<u32>,
    signing_key: Option<&'a Path>,
    trust_unsigned: bool,
    bin: Option<&'a str>,
    run_args: &'a [String],
}

fn run_package_command(request: PackageCommandRequest<'_>) -> Result<(), RunError> {
    cmd_run(RunCommandRequest {
        name: request.name,
        import_paths: request.import_paths,
        jobs: request.jobs,
        signing_key: request.signing_key,
        trust_unsigned: request.trust_unsigned,
        bin: request.bin,
        run_args: request.run_args,
        output_dir: &request.ctx.store,
        state_dir: &request.ctx.resolved_state_dir,
        store_prefix: &request.ctx.store_prefix,
        backend: request.ctx.store_backend,
        source_admission: request.ctx.store_source_admission().as_ref(),
        verbose: request.ctx.verbose,
    })
}

struct SelfBuildProofOptions<'a> {
    source_built_fixed_point: bool,
    prepare_source_programs: bool,
    reclaim_attempts: Option<&'a Path>,
    keep_cohorts: usize,
    source_profile: Option<&'a Path>,
    expected_source_profile_blake3: Option<&'a str>,
    expected_stagex_lineage_blake3: Option<&'a str>,
    expected_native_provider_blake3: Option<&'a str>,
    proof_bwrap: Option<&'a Path>,
    proof_sandbox_shell: Option<&'a Path>,
    proof_elapsed_seconds_max: u64,
    proof_disk_bytes_max: u64,
    proof_exec_events_max: u32,
    proof_source_records_max: u32,
    dev_provider_cache: Option<&'a Path>,
    dev_resume: bool,
    dev_fast_fail: bool,
    cargo_free: bool,
    fixed_point: bool,
    out: Option<&'a Path>,
    rustc: &'a Path,
    toolchain_closure: Option<&'a Path>,
    rust_source_provider: Option<&'a Path>,
    targets: &'a [String],
}

fn parse_self_build_proof_options(command: &Command) -> Result<SelfBuildProofOptions<'_>, RunError> {
    let Command::SelfBuild(self_build) = command else {
        return Err(RunError::Internal("self-build helper requires a self-build command".to_string()));
    };
    let SelfBuildCommandArgs {
        source_built_fixed_point,
        prepare_source_programs,
        reclaim_attempts,
        keep_cohorts,
        source_profile,
        expected_source_profile_blake3,
        expected_stagex_lineage_blake3,
        expected_native_provider_blake3,
        proof_bwrap,
        proof_sandbox_shell,
        proof_elapsed_seconds_max,
        proof_disk_bytes_max,
        proof_exec_events_max,
        proof_source_records_max,
        dev_provider_cache,
        dev_resume,
        dev_fast_fail,
        cargo_free,
        fixed_point,
        out,
        rustc,
        toolchain_closure,
        rust_source_provider,
        targets,
        ..
    } = self_build.as_ref();
    let options = SelfBuildProofOptions {
        source_built_fixed_point: *source_built_fixed_point,
        prepare_source_programs: *prepare_source_programs,
        reclaim_attempts: reclaim_attempts.as_deref(),
        keep_cohorts: *keep_cohorts,
        source_profile: source_profile.as_deref(),
        expected_source_profile_blake3: expected_source_profile_blake3.as_deref(),
        expected_stagex_lineage_blake3: expected_stagex_lineage_blake3.as_deref(),
        expected_native_provider_blake3: expected_native_provider_blake3.as_deref(),
        proof_bwrap: proof_bwrap.as_deref(),
        proof_sandbox_shell: proof_sandbox_shell.as_deref(),
        proof_elapsed_seconds_max: *proof_elapsed_seconds_max,
        proof_disk_bytes_max: *proof_disk_bytes_max,
        proof_exec_events_max: *proof_exec_events_max,
        proof_source_records_max: *proof_source_records_max,
        dev_provider_cache: dev_provider_cache.as_deref(),
        dev_resume: *dev_resume,
        dev_fast_fail: *dev_fast_fail,
        cargo_free: *cargo_free,
        fixed_point: *fixed_point,
        out: out.as_deref(),
        rustc,
        toolchain_closure: toolchain_closure.as_deref(),
        rust_source_provider: rust_source_provider.as_deref(),
        targets,
    };
    debug_assert!(matches!(command, Command::SelfBuild(_)));
    debug_assert_eq!(options.targets.len(), targets.len());
    Ok(options)
}

fn self_build_request_from_command<'a>(
    ctx: &'a RunContext,
    command: &'a Command,
) -> Result<SelfBuildCommandRequest<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let proof_options = parse_self_build_proof_options(command)?;
    let Command::SelfBuild(self_build) = command else {
        return Err(RunError::Internal("self-build helper requires a self-build command".to_string()));
    };
    let SelfBuildCommandArgs {
        jobs,
        no_substitute,
        no_verify,
        signing_key,
        trusted_public_keys,
        trust_unsigned,
        strict_hermetic,
        impure,
        no_host_tools,
        stage0_inventory,
        source_store_path,
        bootstrap_bwrap_path,
        bootstrap_busybox_path,
        offline_source_manifest_blake3,
        offline_source_state_dir,
        ..
    } = self_build.as_ref();
    Ok(SelfBuildCommandRequest {
        ctx,
        jobs: *jobs,
        no_substitute: *no_substitute,
        no_verify: *no_verify,
        signing_key: signing_key.as_deref(),
        trusted_public_keys,
        trust_unsigned: *trust_unsigned,
        hermeticity: HermeticitySelection {
            strict_hermetic: *strict_hermetic,
            impure: *impure,
        },
        no_host_tools: *no_host_tools,
        stage0_inventory: stage0_inventory.as_deref(),
        source_store_path: source_store_path.as_deref(),
        bootstrap_bwrap_path: bootstrap_bwrap_path.as_deref(),
        bootstrap_busybox_path: bootstrap_busybox_path.as_deref(),
        offline_source_manifest_blake3: offline_source_manifest_blake3.as_deref(),
        offline_source_state_dir: offline_source_state_dir.as_deref(),
        source_built_fixed_point: proof_options.source_built_fixed_point,
        prepare_source_programs: proof_options.prepare_source_programs,
        reclaim_attempts: proof_options.reclaim_attempts,
        keep_cohorts: proof_options.keep_cohorts,
        source_profile: proof_options.source_profile,
        expected_source_profile_blake3: proof_options.expected_source_profile_blake3,
        expected_stagex_lineage_blake3: proof_options.expected_stagex_lineage_blake3,
        expected_native_provider_blake3: proof_options.expected_native_provider_blake3,
        proof_bwrap: proof_options.proof_bwrap,
        proof_sandbox_shell: proof_options.proof_sandbox_shell,
        proof_elapsed_seconds_max: proof_options.proof_elapsed_seconds_max,
        proof_disk_bytes_max: proof_options.proof_disk_bytes_max,
        proof_exec_events_max: proof_options.proof_exec_events_max,
        proof_source_records_max: proof_options.proof_source_records_max,
        dev_provider_cache: proof_options.dev_provider_cache,
        dev_resume: proof_options.dev_resume,
        dev_fast_fail: proof_options.dev_fast_fail,
        cargo_free: proof_options.cargo_free,
        fixed_point: proof_options.fixed_point,
        out: proof_options.out,
        rustc: proof_options.rustc,
        toolchain_closure: proof_options.toolchain_closure,
        rust_source_provider: proof_options.rust_source_provider,
        targets: proof_options.targets,
    })
}

fn run_self_build_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    let request = self_build_request_from_command(ctx, command)?;
    run_self_build_command(request)
}

struct SelfBuildCommandRequest<'a> {
    ctx: &'a RunContext,
    jobs: Option<u32>,
    no_substitute: bool,
    no_verify: bool,
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    hermeticity: HermeticitySelection,
    no_host_tools: bool,
    stage0_inventory: Option<&'a Path>,
    source_store_path: Option<&'a Path>,
    bootstrap_bwrap_path: Option<&'a Path>,
    bootstrap_busybox_path: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    offline_source_state_dir: Option<&'a Path>,
    source_built_fixed_point: bool,
    prepare_source_programs: bool,
    reclaim_attempts: Option<&'a Path>,
    keep_cohorts: usize,
    source_profile: Option<&'a Path>,
    expected_source_profile_blake3: Option<&'a str>,
    expected_stagex_lineage_blake3: Option<&'a str>,
    expected_native_provider_blake3: Option<&'a str>,
    proof_bwrap: Option<&'a Path>,
    proof_sandbox_shell: Option<&'a Path>,
    proof_elapsed_seconds_max: u64,
    proof_disk_bytes_max: u64,
    proof_exec_events_max: u32,
    proof_source_records_max: u32,
    dev_provider_cache: Option<&'a Path>,
    dev_resume: bool,
    dev_fast_fail: bool,
    cargo_free: bool,
    fixed_point: bool,
    out: Option<&'a Path>,
    rustc: &'a Path,
    toolchain_closure: Option<&'a Path>,
    rust_source_provider: Option<&'a Path>,
    targets: &'a [String],
}

fn run_self_build_command(request: SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(request.ctx.store_prefix.starts_with('/'));
    debug_assert!(!request.rustc.as_os_str().is_empty());
    if let Some(run_root) = request.reclaim_attempts {
        return source_built_fixed_point_shell::cmd_reclaim_attempts(run_root, request.keep_cohorts, request.ctx.json);
    }
    if request.source_built_fixed_point {
        return run_source_built_fixed_point(&request);
    }
    if request.cargo_free {
        return run_cargo_free_self_build(&request);
    }
    run_legacy_self_build(&request)
}

fn run_source_built_fixed_point(request: &SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    let source_profile = request
        .source_profile
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --source-profile".to_string()))?;
    let expected_source_profile_blake3 = request.expected_source_profile_blake3.ok_or_else(|| {
        RunError::Build("--source-built-fixed-point requires --expected-source-profile-blake3".to_string())
    })?;
    let expected_stagex_lineage_blake3 = request.expected_stagex_lineage_blake3.ok_or_else(|| {
        RunError::Build("--source-built-fixed-point requires --expected-stagex-lineage-blake3".to_string())
    })?;
    let expected_native_provider_blake3 = request.expected_native_provider_blake3.ok_or_else(|| {
        RunError::Build("--source-built-fixed-point requires --expected-native-provider-blake3".to_string())
    })?;
    let output_dir = request
        .out
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --out".to_string()))?;
    let proof_bwrap = request
        .proof_bwrap
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --proof-bwrap".to_string()))?;
    let proof_sandbox_shell = request
        .proof_sandbox_shell
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --proof-sandbox-shell".to_string()))?;
    debug_assert!(!source_profile.as_os_str().is_empty());
    debug_assert!(!output_dir.as_os_str().is_empty());
    if request.hermeticity.impure {
        return Err(RunError::Build("--source-built-fixed-point rejects --impure".to_string()));
    }
    if request.no_host_tools || request.no_verify || request.fixed_point {
        return Err(RunError::Build(
            "--source-built-fixed-point rejects legacy --no-host-tools, --no-verify, and --fixed-point flags"
                .to_string(),
        ));
    }
    let options = source_built_fixed_point_shell::SourceBuiltFixedPointOptions {
        source_profile,
        expected_source_profile_blake3,
        expected_stagex_lineage_blake3,
        expected_native_provider_blake3,
        output_dir,
        bwrap: proof_bwrap,
        sandbox_shell: proof_sandbox_shell,
        jobs: request.jobs.unwrap_or(SOURCE_BUILT_FIXED_POINT_JOBS_DEFAULT),
        elapsed_seconds_max: request.proof_elapsed_seconds_max,
        disk_bytes_max: request.proof_disk_bytes_max,
        protected_exec_events_max: request.proof_exec_events_max,
        source_records_max: request.proof_source_records_max,
        dev_provider_cache: request.dev_provider_cache,
        dev_resume: request.dev_resume,
        dev_fast_fail: request.dev_fast_fail,
        verbose: request.ctx.verbose,
        backend: request.ctx.store_backend,
        json: request.ctx.json,
    };
    if request.prepare_source_programs {
        source_built_fixed_point_shell::cmd_prepare_source_programs(options)
    } else {
        source_built_fixed_point_shell::cmd_source_built_fixed_point(options)
    }
}

fn run_cargo_free_self_build(request: &SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(request.cargo_free);
    debug_assert!(!request.rustc.as_os_str().is_empty());
    validate_cargo_free_legacy_self_build_args(CargoFreeLegacyOptions {
        jobs: request.jobs,
        no_substitute: request.no_substitute,
        no_verify: request.no_verify,
        signing_key: request.signing_key,
        trusted_public_keys: request.trusted_public_keys,
        trust_unsigned: request.trust_unsigned,
        impure: request.hermeticity.impure,
        no_host_tools: request.no_host_tools,
        stage0_inventory: request.stage0_inventory,
        source_store_path: request.source_store_path,
        bootstrap_bwrap_path: request.bootstrap_bwrap_path,
        bootstrap_busybox_path: request.bootstrap_busybox_path,
        offline_source_manifest_blake3: request.offline_source_manifest_blake3,
        offline_source_state_dir: request.offline_source_state_dir,
    })?;
    let out_dir = request.out.ok_or_else(|| RunError::Build("--cargo-free requires --out <dir>".to_string()))?;
    let root = rust_plan_execution::current_workspace_directory()?;
    let options = cargo_free_self_build::CargoFreeSelfBuildOptions {
        root: &root,
        out_dir,
        rustc: request.rustc,
        targets: request.targets,
        toolchain_closure: request.toolchain_closure,
        rust_source_provider: request.rust_source_provider,
        hermeticity_mode: select_hermeticity_mode(request.hermeticity)?,
        json: request.ctx.json,
    };
    if request.fixed_point {
        cargo_free_self_build::cmd_cargo_free_fixed_point_self_build(options)
    } else {
        cargo_free_self_build::cmd_cargo_free_self_build(options)
    }
}

fn run_legacy_self_build(request: &SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.cargo_free);
    debug_assert!(request.ctx.store_prefix.starts_with('/'));
    validate_stage0_inventory_args(request.no_host_tools, request.stage0_inventory)?;
    let (loaded_stage0_policy, parsed_trusted, source_override_plan, source_evidence) =
        rust_plan_execution::through_rust_port(
            mantle_application_contract::rust_operations::RustOperation::ReadSelfBuildInputs,
            || {
                let loaded_stage0_policy = request.stage0_inventory.map(load_stage0_inventory_policy).transpose()?;
                let parsed_trusted = trusted_keys::parse_trusted_public_keys(request.trusted_public_keys)?;
                let source_override_plan = request
                    .offline_source_manifest_blake3
                    .map(|manifest_blake3| {
                        let source_state_dir = request.offline_source_state_dir.ok_or_else(|| {
                            RunError::Build(
                                "--offline-source-manifest-blake3 requires --offline-source-state-dir".to_string(),
                            )
                        })?;
                        source_bundle::full_proof_source_fetch_override_plan(source_state_dir, manifest_blake3)
                    })
                    .transpose()?;
                let source_evidence = source_override_plan
                    .as_ref()
                    .map(|plan| {
                        self_build::SelfBuildSourceEvidence::from_override_plan(&plan.report, plan.overrides.len())
                    })
                    .transpose()?;
                Ok((loaded_stage0_policy, parsed_trusted, source_override_plan, source_evidence))
            },
            |(inventory, _, _, source)| mantle_application_contract::rust_operations::RustEvidence::SelfBuildInputs {
                inventory_digest: inventory.as_ref().map(|loaded| loaded.digest_blake3.as_str()),
                source_manifest: source.as_ref().map(|evidence| evidence.manifest_blake3.as_str()),
                source_state: source.as_ref().map(|evidence| evidence.source_state_blake3.as_str()),
                overrides: source
                    .as_ref()
                    .and_then(|evidence| usize::try_from(evidence.override_count).ok())
                    .unwrap_or(0),
                inventory_requested: request.stage0_inventory.is_some(),
                source_requested: request.offline_source_manifest_blake3.is_some(),
            },
        )?;
    let source_fetch_overrides = source_override_plan.as_ref().map(|plan| plan.overrides.as_slice()).unwrap_or(&[]);
    self_build::cmd_self_build(
        &request.ctx.store,
        &request.ctx.resolved_state_dir,
        &request.ctx.resolved_log_dir,
        &request.ctx.store_prefix,
        request.ctx.store_backend,
        request.ctx.verbose,
        crunch_pipeline::resolve_max_jobs(request.jobs),
        request.no_verify,
        request.signing_key,
        parsed_trusted.as_deref(),
        request.trust_unsigned,
        select_hermeticity_mode(request.hermeticity)?,
        request.source_store_path,
        loaded_stage0_policy.as_ref().map(|loaded| &loaded.policy),
        loaded_stage0_policy.as_ref().map(|loaded| loaded.digest_blake3.clone()),
        request.bootstrap_bwrap_path,
        request.bootstrap_busybox_path,
        bootstrap_source_root::BootstrapProviderMode::FullSource,
        source_fetch_overrides,
        source_evidence,
        request.ctx.store_source_admission(),
    )
    .map(|_report| ())
}

struct CargoFreeLegacyOptions<'a> {
    jobs: Option<u32>,
    no_substitute: bool,
    no_verify: bool,
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    impure: bool,
    no_host_tools: bool,
    stage0_inventory: Option<&'a Path>,
    source_store_path: Option<&'a Path>,
    bootstrap_bwrap_path: Option<&'a Path>,
    bootstrap_busybox_path: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    offline_source_state_dir: Option<&'a Path>,
}

/// Validate the cargo-free self-build option set through the application policy.
fn validate_cargo_free_legacy_self_build_args(options: CargoFreeLegacyOptions<'_>) -> Result<(), RunError> {
    let facts = mantle_application_contract::CargoFreeLegacyFacts {
        has_jobs: options.jobs.is_some(),
        is_no_substitute: options.no_substitute,
        is_no_verify: options.no_verify,
        has_signing_key: options.signing_key.is_some(),
        has_trusted_public_keys: !options.trusted_public_keys.is_empty(),
        is_trust_unsigned: options.trust_unsigned,
        is_impure: options.impure,
        is_no_host_tools: options.no_host_tools,
        has_stage0_inventory: options.stage0_inventory.is_some(),
        has_source_store_path: options.source_store_path.is_some(),
        has_bootstrap_bwrap_path: options.bootstrap_bwrap_path.is_some(),
        has_bootstrap_busybox_path: options.bootstrap_busybox_path.is_some(),
        has_offline_source_manifest: options.offline_source_manifest_blake3.is_some(),
        has_offline_source_state_dir: options.offline_source_state_dir.is_some(),
    };
    debug_assert_eq!(facts.is_no_substitute, options.no_substitute);
    debug_assert_eq!(facts.is_impure, options.impure);
    mantle_application_contract::validate_cargo_free_legacy_input(&facts)
        .map_err(|blocker| RunError::Build(blocker.as_message().to_string()))
}

/// Validate the StageX stage-zero inventory pairing through the application policy.
fn validate_stage0_inventory_args(no_host_tools: bool, stage0_inventory: Option<&Path>) -> Result<(), RunError> {
    let request = mantle_application_contract::StageInventoryRequest {
        is_no_host_tools: no_host_tools,
        has_inventory_path: stage0_inventory.is_some(),
    };
    mantle_application_contract::validate_stage_inventory_input(&request)
        .map_err(|blocker| RunError::Build(blocker.as_message().to_string()))
}

/// Resolve the logical store prefix through the application policy.
fn resolve_store_prefix(args: &Args) -> String {
    let request = mantle_application_contract::StorePrefixRequest {
        is_nix_compat: args.nix_compat,
        declared_prefix: args.store_prefix.clone(),
        default_prefix: String::from(mantle_application_contract::DEFAULT_STORE_PREFIX),
    };
    let decision = mantle_application_contract::resolve_store_prefix_policy(&request);
    if let Some(issue) = decision.issue {
        tracing::debug!(
            ?issue,
            resolved_prefix = %decision.resolved_prefix,
            "store prefix carries a structural issue"
        );
    }
    debug_assert!(!decision.resolved_prefix.is_empty());
    decision.resolved_prefix
}

pub(crate) fn current_dir_or_error() -> Result<PathBuf, RunError> {
    host_environment::working_directory()
}

struct InlineBuildRequest<'a> {
    expr: &'a str,
    import_entries: &'a [OsString],
    prepared: &'a PreparedBuildCommand<'a>,
    source_fetch_overrides: Vec<crunch_build::FetchSourceOverride>,
    root_registration: crunch_store::RootRegistration,
    fix_hashes_source: Option<&'a Path>,
}

/// Build from an inline Nickel expression string (for project selectors).
fn build_from_expr(request: InlineBuildRequest<'_>) -> Result<(), RunError> {
    mark_test_local_route_entry()?;
    debug_assert!(request.prepared.max_jobs > 0, "max_jobs must be positive");
    debug_assert!(request.prepared.ctx.store_prefix.starts_with('/'), "store prefix must be absolute");
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    let mut local = local_watch_build_config(request.prepared, root.path(), request.import_entries);
    local.base_state_dirs = Vec::new();
    build_cmd::cmd_build(build_cmd::BuildCommandRequest {
        local,
        logs_dir: &request.prepared.ctx.resolved_log_dir,
        is_fix: request.prepared.fix,
        fix_hashes_source: request.fix_hashes_source,
        output_mode: request.prepared.output_mode,
        interchange_dir: request.prepared.interchange_dir,
        is_causal_trace: request.prepared.causal_trace,
        source_fetch_overrides: request.source_fetch_overrides,
        root_registration: Some(request.root_registration),
        compile_driver_runtime: request.prepared.compile_driver_runtime.clone(),
        rust_wait_runtime: request.prepared.rust_wait_runtime.clone(),
        pool_executor_factory: request.prepared.pool_executor_factory.clone(),
    })
}

struct InlineBuildPlanRequest<'a> {
    expr: &'a str,
    import_entries: &'a [OsString],
    prepared: &'a PreparedBuildCommand<'a>,
    source_preflight: Option<&'a source_bundle::SourceOfflinePreflightReport>,
}

fn build_plan_from_expr(request: InlineBuildPlanRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.expr.is_empty());
    debug_assert!(request.prepared.ctx.store_prefix.starts_with('/'));
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    build_plan::cmd_build_plan(build_plan::BuildPlanConfig {
        file: root.path(),
        import_paths: request.import_entries,
        output_dir: &request.prepared.ctx.store,
        state_dir: &request.prepared.ctx.resolved_state_dir,
        backend: request.prepared.ctx.store_backend,
        base_state_dirs: &request.prepared.ctx.base_state_dirs,
        source_admission: request.prepared.ctx.store_source_admission().as_ref(),
        store_dir: &request.prepared.ctx.store_prefix,
        substituter_urls: &request.prepared.substituter_urls,
        signing_key_path: request.prepared.signing_key,
        trusted_public_keys: request.prepared.parsed_trusted.as_deref(),
        trust_unsigned: request.prepared.trust_unsigned,
        hermeticity_mode: request.prepared.hermeticity_mode,
        remote_builder: request.prepared.remote_plan_facts.as_ref(),
        remote_placement: request.prepared.remote_selection.as_ref(),
        source_preflight: request.source_preflight,
        output_mode: request.prepared.output_mode,
    })
}

struct RawInlineBuildRequest<'a> {
    expr: &'a str,
    import_entries: &'a [OsString],
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    verbose: bool,
    max_jobs: u32,
    substituter_urls: &'a [String],
    signing_key_path: Option<&'a Path>,
    trusted_public_keys: Option<&'a [nix_compat::narinfo::VerifyingKey]>,
    trust_unsigned: bool,
    hermeticity_mode: crunch_pipeline::HermeticityMode,
    root_registration: Option<crunch_store::RootRegistration>,
}

/// Build from an inline Nickel expression and return the pipeline result.
fn build_from_expr_raw(request: RawInlineBuildRequest<'_>) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.max_jobs > 0, "max_jobs must be positive");
    debug_assert!(request.store_prefix.starts_with('/'), "store prefix must be absolute");
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    let retention_source = request.root_registration.as_ref().map(|_| crunch_store::GcRootSource::Build);
    let mut config = build_cmd::prepare_local_build_config(
        build_cmd::LocalBuildCommandConfig {
            file: root.path(),
            import_paths: request.import_entries,
            output_dir: request.output_dir,
            state_dir: request.state_dir,
            store_dir: request.store_prefix,
            backend: request.backend,
            verbose: request.verbose,
            max_jobs: request.max_jobs,
            substituter_urls: request.substituter_urls,
            signing_key_path: request.signing_key_path,
            trusted_public_keys: request.trusted_public_keys,
            trust_unsigned: request.trust_unsigned,
            hermeticity_mode: request.hermeticity_mode,
            base_state_dirs: Vec::new(),
            source_admission: request.source_admission.cloned(),
        },
        BuildOutputMode::Human,
        None,
        Vec::new(),
        request.root_registration,
    )?;
    config.root_retention_source = retention_source;
    build_cmd::run_build(&config)
}

fn exec_run(out_path: &Path, bin: Option<&str>, args: &[String]) -> Result<(), RunError> {
    let exe_path = child_exec::select_binary(out_path, bin)?;
    eprintln!("running: {}", exe_path.display());

    let status = child_exec::run_child(&exe_path, args)?;

    std::process::exit(child_exec::child_exit_code(status));
}

fn explicit_run_file_target(target: &str) -> bool {
    target.starts_with("./") || target.starts_with("../") || target.starts_with('/') || target.ends_with(".ncl")
}

/// Resolve a CLI name argument into a run build target.
pub(crate) fn name_to_build_target(name: Option<&str>) -> project_build::BuildTarget {
    match name {
        None => project_build::BuildTarget::ProjectDefault,
        Some(s) if s.starts_with(".#") => project_build::parse_build_target(Some(Path::new(s))),
        Some(s) if explicit_run_file_target(s) => project_build::BuildTarget::File(PathBuf::from(s)),
        Some(s) => project_build::BuildTarget::Selector(project_build::Selector {
            segments: vec![s.to_string()],
        }),
    }
}

fn generate_run_project_expr(root_file: &Path, target: &project_build::ProjectTarget) -> String {
    match target {
        project_build::ProjectTarget::Default => {
            let root_path = root_file.to_string_lossy();
            format!(
                r#"let _proj = import "{root_path}" in
let _pkg_name = if std.record.has_field "default" _proj
  then (if std.record.has_field "package" _proj.default then _proj.default.package else null)
  else null
in
if _pkg_name != null then
  _proj.packages."%{{_pkg_name}}"
else
  std.fail_with "no default.package defined in crunch.ncl""#
            )
        }
        _ => project_build::generate_extraction_expr(root_file, target),
    }
}

struct RunBuildSettings<'a> {
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    verbose: bool,
    max_jobs: u32,
    signing_key_path: Option<&'a Path>,
    trust_unsigned: bool,
}

struct ProjectExprBuildRequest<'a> {
    expr: &'a str,
    resolved_import_entries: Vec<OsString>,
    settings: &'a RunBuildSettings<'a>,
    root_registration: Option<crunch_store::RootRegistration>,
}

fn build_project_expr_request(
    request: ProjectExprBuildRequest<'_>,
) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.settings.max_jobs > 0);
    debug_assert!(request.settings.store_prefix.starts_with('/'));
    let mut nickel_search_dirs = build_import_paths(&[])?;
    nickel_search_dirs.extend(request.resolved_import_entries);
    build_from_expr_raw(RawInlineBuildRequest {
        expr: request.expr,
        import_entries: &nickel_search_dirs,
        output_dir: request.settings.output_dir,
        state_dir: request.settings.state_dir,
        backend: request.settings.backend,
        source_admission: request.settings.source_admission,
        store_prefix: request.settings.store_prefix,
        verbose: request.settings.verbose,
        max_jobs: request.settings.max_jobs,
        substituter_urls: &[],
        signing_key_path: request.settings.signing_key_path,
        trusted_public_keys: None,
        trust_unsigned: request.settings.trust_unsigned,
        hermeticity_mode: crunch_pipeline::HermeticityMode::Practical,
        root_registration: request.root_registration,
    })
}

pub(crate) struct BuildProjectExprRequest<'a> {
    pub(crate) expr: &'a str,
    pub(crate) resolved_import_entries: Vec<OsString>,
    pub(crate) output_dir: &'a Path,
    pub(crate) state_dir: &'a Path,
    pub(crate) store_prefix: &'a str,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) is_verbose: bool,
    pub(crate) max_jobs: u32,
    pub(crate) signing_key_path: Option<&'a Path>,
    pub(crate) is_unsigned_trusted: bool,
    pub(crate) root_registration: Option<crunch_store::RootRegistration>,
    pub(crate) source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
}

pub(crate) fn build_project_expr(
    request: BuildProjectExprRequest<'_>,
) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.max_jobs > 0);
    debug_assert!(request.store_prefix.starts_with('/'));
    let settings = RunBuildSettings {
        output_dir: request.output_dir,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        backend: request.backend,
        source_admission: request.source_admission,
        verbose: request.is_verbose,
        max_jobs: request.max_jobs,
        signing_key_path: request.signing_key_path,
        trust_unsigned: request.is_unsigned_trusted,
    };
    build_project_expr_request(ProjectExprBuildRequest {
        expr: request.expr,
        resolved_import_entries: request.resolved_import_entries,
        settings: &settings,
        root_registration: request.root_registration,
    })
}

struct FileRawBuildRequest<'a> {
    file: &'a Path,
    import_paths: &'a [PathBuf],
    settings: &'a RunBuildSettings<'a>,
}

fn build_file_raw(request: FileRawBuildRequest<'_>) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.settings.max_jobs > 0);
    debug_assert!(request.settings.store_prefix.starts_with('/'));
    let nickel_search_dirs = build_import_paths(request.import_paths)?;
    let mut config = build_cmd::prepare_local_build_config(
        build_cmd::LocalBuildCommandConfig {
            file: request.file,
            import_paths: &nickel_search_dirs,
            output_dir: request.settings.output_dir,
            state_dir: request.settings.state_dir,
            store_dir: request.settings.store_prefix,
            backend: request.settings.backend,
            verbose: request.settings.verbose,
            max_jobs: request.settings.max_jobs,
            substituter_urls: &[],
            signing_key_path: request.settings.signing_key_path,
            trusted_public_keys: None,
            trust_unsigned: request.settings.trust_unsigned,
            hermeticity_mode: crunch_pipeline::HermeticityMode::Practical,
            base_state_dirs: Vec::new(),
            source_admission: request.settings.source_admission.cloned(),
        },
        BuildOutputMode::Human,
        None,
        Vec::new(),
        None,
    )?;
    config.root_retention_source = None;
    build_cmd::run_build(&config)
}

struct RunCommandRequest<'a> {
    name: Option<&'a str>,
    import_paths: &'a [PathBuf],
    jobs: Option<u32>,
    signing_key: Option<&'a Path>,
    trust_unsigned: bool,
    bin: Option<&'a str>,
    run_args: &'a [String],
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    verbose: bool,
}

fn is_explicit_adhoc_run_spec(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.contains('#') && !trimmed.starts_with(".#") && !explicit_run_file_target(trimmed)
}

fn cmd_run(request: RunCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(request.store_prefix.starts_with('/'));
    debug_assert!(!request.output_dir.as_os_str().is_empty());
    let cwd = current_dir_or_error()?;

    if let Some(raw_name) = request.name {
        let should_dispatch_adhoc = if is_explicit_adhoc_run_spec(raw_name) {
            true
        } else if !explicit_run_file_target(raw_name) && !raw_name.starts_with(".#") {
            let probe_target = name_to_build_target(Some(raw_name));
            build_application::resolve_project_target(&probe_target, &cwd, request.import_paths).is_err()
        } else {
            false
        };

        if should_dispatch_adhoc {
            let os_args: Vec<OsString> = request.run_args.iter().map(OsString::from).collect();
            return run_adhoc_package(
                &shell_cmd::AdhocResolveContext {
                    store_prefix: request.store_prefix,
                    output_dir: request.output_dir,
                    is_unsigned_trusted: request.trust_unsigned,
                    is_verbose: request.verbose,
                },
                raw_name,
                request.bin,
                &os_args,
            );
        }
    }

    let target = name_to_build_target(request.name);
    let target_label = request.name.unwrap_or("default").to_string();
    let settings = RunBuildSettings {
        output_dir: request.output_dir,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        backend: request.backend,
        source_admission: request.source_admission,
        verbose: request.verbose,
        max_jobs: crunch_pipeline::resolve_max_jobs(request.jobs),
        signing_key_path: request.signing_key,
        trust_unsigned: request.trust_unsigned,
    };
    let result = match &target {
        project_build::BuildTarget::File(path) => build_file_raw(FileRawBuildRequest {
            file: path,
            import_paths: request.import_paths,
            settings: &settings,
        })?,
        project_build::BuildTarget::ProjectDefault | project_build::BuildTarget::Selector(_) => {
            let resolved = build_application::resolve_project_target(&target, &cwd, request.import_paths)?;
            let expr = generate_run_project_expr(&resolved.root_file, &resolved.target);
            let root_registration = build_application::project_output_root_registration(&resolved)?;
            build_project_expr_request(ProjectExprBuildRequest {
                expr: &expr,
                resolved_import_entries: resolved.import_paths,
                settings: &settings,
                root_registration: Some(root_registration),
            })?
        }
    };
    let out_path = build_application::selected_run_output_path(build_application::SelectedRunOutputRequest {
        result: &result,
        output_dir: request.output_dir,
        store_prefix: request.store_prefix,
        target_label: &target_label,
    })?;
    exec_run(&out_path, request.bin, request.run_args)
}

struct BootstrapFetchRequest<'a> {
    output: &'a Path,
    store_dir: &'a Path,
    state_dir: &'a Path,
    backend: crunch_store::StoreBackend,
    verbose: bool,
    offline_source_preflight: bool,
}

fn cmd_bootstrap_fetch(request: BootstrapFetchRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.output.as_os_str().is_empty());
    debug_assert!(!request.store_dir.as_os_str().is_empty());
    let is_store_present = bootstrap_operation::capability(
        mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
        || Ok::<_, RunError>(request.store_dir.exists()),
    )?;
    if !is_store_present {
        return Err(RunError::Internal(format!(
            "store directory {} does not exist.\nCreate it with: sudo mkdir -p {0} && sudo chown $USER {0}",
            request.store_dir.display()
        )));
    }

    let source_fetch_plan = if request.offline_source_preflight {
        let provider_url = bootstrap_operation::capability(
            mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
            bootstrap::fetch_seed_provider_raw_url,
        )?;
        let plan = bootstrap_operation::capability(
            mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
            || source_bundle::bootstrap_legacy_seed_fetch_override_plan(request.state_dir, &provider_url),
        )?;
        eprintln!(
            "  offline bootstrap source profile ready: records={} source_state_blake3={}",
            plan.report.record_count, plan.report.source_state_blake3
        );
        Some(plan)
    } else {
        None
    };
    let source_fetch_overrides = source_fetch_plan.as_ref().map(|plan| plan.overrides.clone()).unwrap_or_default();
    let rt = tokio::runtime::Runtime::new().map_err(|e| RunError::Internal(format!("tokio runtime: {e}")))?;
    let result = rt.block_on(bootstrap::bootstrap_fetch(bootstrap::BootstrapSeedFetchRequest {
        store_dir: request.store_dir,
        state_dir: request.state_dir,
        backend: request.backend,
        output: request.output,
        is_verbose: request.verbose,
        source_fetch_overrides,
    }));
    drop(source_fetch_plan);
    result
}

fn cmd_bootstrap(output: &std::path::Path, packages: &[String]) -> Result<(), RunError> {
    bootstrap_operation::resolve_packages(output, packages)
}
