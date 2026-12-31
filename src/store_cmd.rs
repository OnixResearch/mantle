// machine-artifact-public: store.command-reports
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use crunch_store::store_prefix::CanonicalStorePrefix;
use crunch_store::store_prefix::NIX_STORE_ROOT;
use mantle_application_contract::store_administration::StoreExecutionPort;
use mantle_application_contract::store_administration::StoreFactFailure;
use mantle_application_contract::store_administration::StoreFacts;
use mantle_application_contract::store_administration::StoreLeaf;
use mantle_application_contract::store_administration::StorePlan;
use mantle_application_contract::store_administration::classify_store_facts;
use serde::Serialize;

const PATHINFO_SCAN_COUNT_MAX: u32 = 1_000_000;
const PATHINFO_SCAN_COUNT_MAX_USIZE: usize = 1_000_000;
pub(crate) const MAX_STORE_INFO_BATCH_PATHS: usize = 1_024;
const STORE_INFO_SCHEMA: &str = "mantle-store-info-v3";
const STORE_INFO_BATCH_SCHEMA: &str = "mantle-store-info-batch-v1";
const STORE_INFO_MEMBERS_SCHEMA: &str = "mantle-store-info-members-v1";
const MAX_CLOSURE_MEMBERS_NODES_COUNT: u32 = PATHINFO_SCAN_COUNT_MAX;
const MAX_CLOSURE_MEMBERS_EDGES_COUNT: u32 = 16_777_216;
const MAX_CLOSURE_MEMBERS_DEPTH_COUNT: u32 = 4_096;
const MAX_FOREIGN_RECEIPT_ROOT_PATHS: usize = 64;
const MAX_FOREIGN_REALIZATION_RECEIPT_BYTES: u64 = 16_777_216;
const FOREIGN_REALIZATION_RECEIPT_READ_LIMIT: u64 = MAX_FOREIGN_REALIZATION_RECEIPT_BYTES + 1;
const COMPOSITION_REQUEST_BYTES_MAX: u64 = 1_048_576;
const COMPOSITION_REQUEST_READ_LIMIT: u64 = COMPOSITION_REQUEST_BYTES_MAX + 1;
const COMPOSITION_REQUEST_INITIAL_CAPACITY: usize = 8_192;
const NAR_SHA256_BYTES: usize = 32;
const NAR_SHA256_HEX_BYTES: usize = NAR_SHA256_BYTES * 2;
const BLAKE3_HEX_BYTES: usize = 64;
const STORE_CMD_LOCK_WAIT_TIMEOUT_MS: u64 = 300_000;

use crate::errors::RunError;
use crate::signing_key::load_configured_trusted_public_keys;
use crate::signing_key::load_or_generate_signing_keypair;

#[derive(Clone, Copy)]
struct StoreCommandPlan {
    operation: StorePlan,
    selection: Option<StorePlan>,
}

fn store_leaf_for_archive(action: &crate::StoreArchiveAction) -> StoreLeaf {
    match action {
        crate::StoreArchiveAction::Export { to, .. } => StoreLeaf::ArchiveExport {
            stdio: is_stdio_path(to),
        },
        crate::StoreArchiveAction::Import { format, from, .. } => StoreLeaf::ArchiveImport {
            nario: *format == crate::StoreArchiveFormat::NarioV2,
            stdio: is_stdio_path(from),
        },
        crate::StoreArchiveAction::List { format, from } => StoreLeaf::ArchiveList {
            nario: *format == crate::StoreArchiveFormat::NarioV2,
            stdio: is_stdio_path(from),
        },
    }
}

fn store_leaf_for_action(action: &crate::StoreAction) -> Result<StoreLeaf, RunError> {
    use crate::StoreAction as Action;
    let leaf = match action {
        Action::List => StoreLeaf::List,
        Action::Info { .. } => StoreLeaf::Info,
        Action::Roots { migrate } => StoreLeaf::Roots { migrate: *migrate },
        Action::Usage => StoreLeaf::Usage,
        Action::Pin { .. } => StoreLeaf::Pin,
        Action::Unpin { .. } => StoreLeaf::Unpin,
        Action::Gc { execute, .. } => StoreLeaf::Gc { execute: *execute },
        Action::Verify { .. } => StoreLeaf::Verify,
        Action::Sign { .. } => StoreLeaf::Sign,
        Action::RepairFinalNar { execute, .. } => StoreLeaf::Repair { execute: *execute },
        Action::Push { .. } => StoreLeaf::Push,
        Action::Pull { from, closure, .. } => StoreLeaf::Pull {
            closure: *closure,
            http: from.iter().any(|u| u.starts_with("http://") || u.starts_with("https://") || u.starts_with("s3://")),
        },
        Action::ServeNixCache { .. }
        | Action::ServeGrpc { .. }
        | Action::ServeNixDaemon { .. }
        | Action::LazyHydrate { .. }
        | Action::LazyMount { .. }
        | Action::OmnibinMount { .. }
        | Action::SandboxHash { .. }
        | Action::ElfShrinkwrap { .. }
        | Action::ElfStampProvenance { .. }
        | Action::ElfReadProvenance { .. }
        | Action::AddPath { .. }
        | Action::Adopt { .. }
        | Action::Relocate { .. }
        | Action::GraduateClosure { .. }
        | Action::VerifyTcb { .. }
        | Action::VerifyGuestImage { .. }
        | Action::PublishUserStore { .. } => StoreLeaf::List,
        Action::Composition { action } => match action {
            crate::StoreCompositionAction::Plan { .. } => StoreLeaf::CompositionPlan,
            crate::StoreCompositionAction::Realize { .. } => StoreLeaf::CompositionRealize,
        },
        Action::Archive { action } => store_leaf_for_archive(action),
        Action::Delta {
            action: crate::store_delta_cmd::StoreDeltaAction::Sync { import_store: true, .. },
        } => StoreLeaf::Pull {
            closure: false,
            http: true,
        },
        Action::Delta {
            action:
                crate::store_delta_cmd::StoreDeltaAction::Sync {
                    basis_from_store: true, ..
                }
                | crate::store_delta_cmd::StoreDeltaAction::Serve {
                    from_catalog: Some(_), ..
                },
        } => StoreLeaf::List,
        Action::Delta { .. } => {
            return Err(RunError::Internal("store delta does not require a store handle plan".to_string()));
        }
    };
    Ok(leaf)
}

fn selection_plan_for_leaf(leaf: StoreLeaf) -> Option<StorePlan> {
    match leaf {
        StoreLeaf::Push => Some(StorePlan::new(StoreLeaf::PushSelection)),
        StoreLeaf::ArchiveExport { .. } => Some(StorePlan::new(StoreLeaf::ArchiveSelection)),
        StoreLeaf::List
        | StoreLeaf::Info
        | StoreLeaf::Roots { .. }
        | StoreLeaf::Usage
        | StoreLeaf::Pin
        | StoreLeaf::Unpin
        | StoreLeaf::Gc { .. }
        | StoreLeaf::Verify
        | StoreLeaf::Repair { .. }
        | StoreLeaf::Sign
        | StoreLeaf::PushSelection
        | StoreLeaf::Pull { .. }
        | StoreLeaf::CompositionPlan
        | StoreLeaf::CompositionRealize
        | StoreLeaf::ArchiveSelection
        | StoreLeaf::ArchiveImport { .. }
        | StoreLeaf::ArchiveList { .. } => None,
    }
}

fn plan_store_command(action: &crate::StoreAction) -> Result<StoreCommandPlan, RunError> {
    let leaf = store_leaf_for_action(action)?;
    let selection = selection_plan_for_leaf(leaf);
    Ok(StoreCommandPlan {
        operation: StorePlan::new(leaf),
        selection,
    })
}

struct StoreCapability<F> {
    leaf: StoreLeaf,
    operation: F,
}

impl<F, T> StoreExecutionPort for StoreCapability<F>
where F: core::future::Future<Output = Result<T, RunError>>
{
    type Output = T;
    type Error = RunError;

    async fn execute(self, plan: &StorePlan) -> Result<T, RunError> {
        if self.leaf != plan.leaf {
            return Err(RunError::Internal(format!("store execution port does not match plan: {:?}", plan.leaf)));
        }
        self.operation.await
    }
}

async fn execute_store_port<T>(
    plan: StorePlan,
    leaf: StoreLeaf,
    operation: impl core::future::Future<Output = Result<T, RunError>>,
) -> Result<T, RunError> {
    StoreCapability { leaf, operation }.execute(&plan).await
}

fn classify_store_result(plan: StorePlan, facts: StoreFacts) -> Result<(), RunError> {
    classify_store_facts(plan, facts)
        .map_err(|error| RunError::Internal(format!("store {:?} observations were inconsistent: {error:?}", plan.leaf)))
}

fn try_run_sync_verify_action(
    action: crate::StoreAction,
    output_dir: &Path,
    is_json_output: bool,
) -> Result<Option<crate::StoreAction>, RunError> {
    if let crate::StoreAction::VerifyTcb {
        ca_dir,
        expected_manifest_blake3,
        emit_rising_tide_receipt,
        provenance_class,
        host,
        repo_rev,
    } = action
    {
        cmd_store_verify_tcb_sync(
            &ca_dir,
            expected_manifest_blake3.as_deref(),
            VerifyReceiptEmitRequest {
                path: emit_rising_tide_receipt.as_deref(),
                provenance_class: provenance_class.as_deref(),
                host: host.as_deref(),
                repo_rev: repo_rev.as_deref(),
            },
            is_json_output,
        )?;
        return Ok(None);
    }
    if let crate::StoreAction::VerifyGuestImage {
        manifest,
        store_root,
        emit_rising_tide_receipt,
        provenance_class,
        host,
        repo_rev,
    } = action
    {
        let effective_store_root = resolve_guest_image_store_root(store_root.as_deref(), output_dir);
        cmd_store_verify_guest_image_sync(
            &manifest,
            effective_store_root,
            VerifyReceiptEmitRequest {
                path: emit_rising_tide_receipt.as_deref(),
                provenance_class: provenance_class.as_deref(),
                host: host.as_deref(),
                repo_rev: repo_rev.as_deref(),
            },
            is_json_output,
        )?;
        return Ok(None);
    }
    Ok(Some(action))
}

fn try_run_sync_store_action(
    action: crate::StoreAction,
    output_dir: &Path,
    is_json_output: bool,
) -> Result<Option<crate::StoreAction>, RunError> {
    if let crate::StoreAction::Delta {
        action: ref delta_action,
    } = action
        && !matches!(
            delta_action,
            crate::store_delta_cmd::StoreDeltaAction::Sync { import_store: true, .. }
                | crate::store_delta_cmd::StoreDeltaAction::Sync {
                    basis_from_store: true,
                    ..
                }
                | crate::store_delta_cmd::StoreDeltaAction::Serve {
                    from_catalog: Some(_),
                    ..
                }
        )
    {
        crate::store_delta_cmd::run(delta_action.clone(), is_json_output)?;
        return Ok(None);
    }
    if let crate::StoreAction::PublishUserStore {
        paths,
        cache_dir,
        signing_key,
    } = action
    {
        cmd_store_publish_user_store_sync(&paths, &cache_dir, signing_key.as_deref(), is_json_output)?;
        return Ok(None);
    }
    try_run_sync_verify_action(action, output_dir, is_json_output)
}

pub fn cmd_store(
    action: crate::StoreAction,
    paths: (&Path, &Path, &[PathBuf]),
    store_backend: (crunch_store::StoreBackend, &str),
    source_admission: Option<&std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    is_json_output: bool,
) -> Result<(), RunError> {
    let (output_dir, state_dir, base_state_dirs) = paths;
    let (backend, store_dir) = store_backend;
    crate::command_input::admit_store_action_or_block(&action)?;
    let Some(action) = try_run_sync_store_action(action, output_dir, is_json_output)? else {
        return Ok(());
    };
    let plan = plan_store_command(&action)?;
    let rt = tokio::runtime::Runtime::new().map_err(|e| RunError::Internal(format!("tokio runtime: {e}")))?;
    rt.block_on(async {
        cmd_store_async(action, StoreCommandContext {
            output_dir,
            state_dir,
            backend,
            store_dir,
            base_state_dirs,
            source_admission,
            view: None,
            is_json_output,
            plan,
        })
        .await
    })
}

#[derive(Clone, Copy)]
struct StoreCommandContext<'a> {
    output_dir: &'a Path,
    state_dir: &'a Path,
    backend: crunch_store::StoreBackend,
    store_dir: &'a str,
    base_state_dirs: &'a [PathBuf],
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    /// Receiver-owned restriction. `None` is the unrestricted local operator
    /// command surface; a restricted view allows only an exact `store info`.
    view: Option<&'a std::sync::Arc<dyn crunch_store::LogicalPathView>>,
    is_json_output: bool,
    plan: StoreCommandPlan,
}

/// Refuse every command a restricted view cannot serve BEFORE the store opens
/// or any record is scanned. Only an exact `store info` has a restricted form:
/// filtering an unrestricted listing afterwards is not a restricted view.
// r[impl mantle.authority_attenuation.attenuated_store_view]
fn deny_unrestricted_command_under_view(
    action: &crate::StoreAction,
    view: Option<&std::sync::Arc<dyn crunch_store::LogicalPathView>>,
) -> Result<(), RunError> {
    let is_restricted = view.is_some();
    let is_exact_info = matches!(action, crate::StoreAction::Info {
        closure_members_only: false,
        ..
    });
    debug_assert!(!crunch_store::RESTRICTED_VIEW_DENIED.is_empty());
    debug_assert!(view.is_none() || is_restricted);
    if is_restricted && !is_exact_info {
        return Err(RunError::Internal(crunch_store::RESTRICTED_VIEW_DENIED.to_string()));
    }
    Ok(())
}

async fn cmd_store_async(action: crate::StoreAction, context: StoreCommandContext<'_>) -> Result<(), RunError> {
    deny_unrestricted_command_under_view(&action, context.view)?;
    match action {
        crate::StoreAction::List => {
            let store = open_store(context).await?;
            cmd_store_list(&store, context.plan.operation, context.is_json_output).await
        }
        crate::StoreAction::Info {
            batch,
            closure_members_only,
            paths,
        } => cmd_store_info_action(batch, closure_members_only, &paths, context).await,
        crate::StoreAction::Roots { migrate } => {
            let _guard = if migrate {
                Some(store_mutation_guard(context, "store-roots-migrate")?)
            } else {
                None
            };
            let mut store = if let Some(guard) = _guard.as_ref() {
                open_store_under_guard(context, guard).await?
            } else {
                open_store(context).await?
            };
            cmd_store_roots(&mut store, migrate, context).await
        }
        crate::StoreAction::Usage => {
            preflight_store_backend(context)?;
            let _guard = if context.backend == crunch_store::StoreBackend::Casita {
                Some(
                    crunch_store::StoreMutationGuard::try_acquire_for(context.state_dir, "store-usage")
                        .map_err(|error| RunError::Build(format!("{error}")))?,
                )
            } else {
                None
            };
            let casita_store = if context.backend == crunch_store::StoreBackend::Casita {
                let mut store = open_store(context).await?;
                recover_pending_casita_gc(&mut store, context, _guard.as_ref()).await?;
                Some(store)
            } else {
                None
            };
            // Snix's cache handle must close its writable directory DB before
            // the command store opens; Casita recovery must precede verification.
            let rust_retention = plan_rust_cache_retention(context).await?;
            let mut store = match casita_store {
                Some(store) => store,
                None => open_store(context).await?,
            };
            cmd_store_usage(
                &mut store,
                context.plan.operation,
                _guard.as_ref(),
                rust_retention.as_ref(),
                context.is_json_output,
            )
            .await
        }
        other => cmd_store_mutation_or_transfer(other, context).await,
    }
}

async fn cmd_store_mutation_or_transfer(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    match action {
        crate::StoreAction::Pin { .. } => dispatch_store_pin_action(action, context).await,
        crate::StoreAction::Unpin { .. } => dispatch_store_unpin_action(action, context).await,
        crate::StoreAction::Gc {
            execute,
            plan_id,
            legacy_dry_run,
        } => {
            debug_assert!(!legacy_dry_run || !execute);
            cmd_store_gc_action(context, execute, plan_id.as_deref()).await
        }
        crate::StoreAction::Verify { .. } => dispatch_store_verify_action(action, context).await,
        crate::StoreAction::Sign { .. } => dispatch_store_sign_action(action, context).await,
        crate::StoreAction::RepairFinalNar { .. } => dispatch_store_repair_final_nar_action(action, context).await,
        crate::StoreAction::Push { .. } => dispatch_store_push_action(action, context).await,
        crate::StoreAction::Pull { .. } => dispatch_store_pull_action(action, context).await,
        crate::StoreAction::ServeNixCache { .. } => dispatch_store_serve_nix_cache_action(action, context).await,
        crate::StoreAction::ServeGrpc { .. } => dispatch_store_serve_grpc_action(action, context).await,
        crate::StoreAction::ServeNixDaemon { .. } => dispatch_store_serve_nix_daemon_action(action, context).await,
        crate::StoreAction::LazyHydrate { .. } => dispatch_store_lazy_hydrate_action(action, context).await,
        crate::StoreAction::LazyMount { .. } => dispatch_store_lazy_mount_action(action, context).await,
        crate::StoreAction::OmnibinMount { .. } => dispatch_store_omnibin_mount_action(action, context).await,
        crate::StoreAction::SandboxHash {
            sandbox_mode,
            network_mode,
            mounted_host_paths,
        } => cmd_store_sandbox_hash_action(context, &sandbox_mode, &network_mode, &mounted_host_paths),
        crate::StoreAction::ElfShrinkwrap {
            elf_path,
            store_prefix,
            storeld,
        } => cmd_store_elf_shrinkwrap_action(context, &elf_path, &store_prefix, storeld),
        crate::StoreAction::ElfStampProvenance {
            elf_path,
            payload,
            payload_file,
        } => cmd_store_elf_stamp_provenance_action(context, &elf_path, payload.as_deref(), payload_file.as_deref()),
        crate::StoreAction::ElfReadProvenance { elf_path } => cmd_store_elf_read_provenance_action(context, &elf_path),
        crate::StoreAction::AddPath { .. } => dispatch_store_add_path_action(action, context).await,
        crate::StoreAction::Adopt {
            zero_copy,
            closure,
            paths_file,
            paths,
        } => {
            cmd_store_adopt_action(context, StoreAdoptCliRequest {
                paths: &paths,
                paths_file: paths_file.as_deref(),
                zero_copy,
                closure,
            })
            .await
        }
        crate::StoreAction::Relocate { .. } => dispatch_store_relocate_action(action, context).await,
        crate::StoreAction::GraduateClosure { .. } => dispatch_store_graduate_closure_action(action, context).await,
        crate::StoreAction::VerifyTcb { .. } => dispatch_store_verify_tcb_action(action, context),
        crate::StoreAction::VerifyGuestImage { .. } => dispatch_store_verify_guest_image_action(action, context),
        crate::StoreAction::PublishUserStore { .. } => dispatch_store_publish_user_store_action(action, context).await,
        crate::StoreAction::Archive { action } => cmd_store_archive(action, context).await,
        crate::StoreAction::Composition { action } => cmd_store_composition(action, context).await,
        crate::StoreAction::Delta { action } => dispatch_store_delta_action(action, context).await,
        crate::StoreAction::List
        | crate::StoreAction::Info { .. }
        | crate::StoreAction::Roots { .. }
        | crate::StoreAction::Usage => {
            Err(RunError::Internal("mutation dispatcher received a read-only store action".to_string()))
        }
    }
}

async fn dispatch_store_pin_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::Pin { path, owner, reason } = action else {
        return Err(RunError::Internal("expected store pin action".to_string()));
    };
    let _guard = store_mutation_guard(context, "store-pin")?;
    let store = open_store_under_guard(context, &_guard).await?;
    cmd_store_pin(&store, context.plan.operation, &path, &owner, &reason).await
}

async fn dispatch_store_unpin_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::Unpin { path, owner, reason } = action else {
        return Err(RunError::Internal("expected store unpin action".to_string()));
    };
    let _guard = store_mutation_guard(context, "store-unpin")?;
    let store = open_store_under_guard(context, &_guard).await?;
    cmd_store_unpin(&store, context.plan.operation, &path, &owner, reason.as_deref()).await
}

async fn dispatch_store_verify_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::Verify {
        path,
        signing_key,
        trusted_public_keys,
        trust_unsigned,
    } = action
    else {
        return Err(RunError::Internal("expected store verify action".to_string()));
    };
    cmd_store_verify_action(context, StoreVerifyAction {
        path_filter: path,
        signing_key_path: signing_key,
        trusted_public_keys,
        is_trust_unsigned: trust_unsigned,
    })
    .await
}

async fn dispatch_store_sign_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::Sign { path, all, signing_key } = action else {
        return Err(RunError::Internal("expected store sign action".to_string()));
    };
    let _guard = store_mutation_guard(context, "store-sign")?;
    let mut store = open_store_under_guard(context, &_guard).await?;
    let admin = store.store_admin();
    cmd_store_sign(&admin, StoreSignRequest {
        plan: context.plan.operation,
        path_filter: path.as_deref(),
        is_sign_all: all,
        signing_key_path: signing_key.as_deref(),
        state_dir: context.state_dir,
    })
    .await
}

async fn dispatch_store_repair_final_nar_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::RepairFinalNar {
        path,
        execute,
        signing_key,
    } = action
    else {
        return Err(RunError::Internal("expected store repair-final-nar action".to_string()));
    };
    if !context.backend.profile().core.contains(&"store-repair-final-nar") {
        return Err(RunError::Build(format!("{}-repair-final-nar-unsupported", context.backend.as_str())));
    }
    let _guard = store_mutation_guard(context, "store-repair-final-nar")?;
    let store = open_store_under_guard(context, &_guard).await?;
    cmd_store_repair_final_nar(&store, StoreRepairFinalNarRequest {
        plan: context.plan.operation,
        logical_store_path: &path,
        is_execute: execute,
        signing_key_path: signing_key.as_deref(),
        state_dir: context.state_dir,
        is_json_output: context.is_json_output,
    })
    .await
}

async fn dispatch_store_push_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::Push {
        to,
        all,
        trust_unsigned,
        compression,
        bearer_token,
        signing_key,
        emit_listings,
        force,
        paths,
    } = action
    else {
        return Err(RunError::Internal("expected store push action".to_string()));
    };
    cmd_store_push_action(context, StorePushAction {
        destination: to,
        is_all: all,
        is_trust_unsigned: trust_unsigned,
        compression,
        bearer_token,
        signing_key,
        emit_listings,
        force,
        paths,
    })
    .await
}

async fn dispatch_store_pull_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::Pull {
        from,
        all,
        closure,
        trust_unsigned,
        trusted_public_keys,
        netrc,
        bearer_token,
        foreign_realization_receipt,
        paths,
    } = action
    else {
        return Err(RunError::Internal("expected store pull action".to_string()));
    };
    cmd_store_pull_action(context, StorePullAction {
        source_urls: from,
        is_all: all,
        is_closure: closure,
        is_trust_unsigned: trust_unsigned,
        trusted_public_keys,
        netrc,
        bearer_tokens: bearer_token,
        foreign_realization_receipt,
        paths,
    })
    .await
}

async fn dispatch_store_serve_nix_cache_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::ServeNixCache {
        bind,
        priority,
        compression,
        signing_key,
        allow_upload,
        upload_bearer_token,
        log_dir,
        realisations_dir,
    } = action
    else {
        return Err(RunError::Internal("expected store serve-nix-cache action".to_string()));
    };
    cmd_store_serve_nix_cache_action(context, StoreServeNixCacheAction {
        bind,
        priority,
        compression,
        signing_key,
        allow_upload,
        upload_bearer_token,
        log_dir,
        realisations_dir,
    })
    .await
}

async fn dispatch_store_serve_grpc_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::ServeGrpc {
        bind,
        host_store,
        substituters,
        trusted_public_keys,
        trusted,
        build_logs_dir,
        emit_systemd_user,
        quorum_threshold,
        quorum_peers,
        offload_mode,
        peer_timeout_secs,
    } = action
    else {
        return Err(RunError::Internal("expected store serve-grpc action".to_string()));
    };
    cmd_store_serve_grpc_action(context, StoreServeGrpcAction {
        bind,
        host_store,
        substituters,
        trusted_public_keys,
        trusted,
        build_logs_dir,
        emit_systemd_user,
        quorum_threshold,
        quorum_peers,
        offload_mode: offload_mode.into_mesh_offload_mode(),
        peer_timeout_secs,
    })
    .await
}

async fn dispatch_store_serve_nix_daemon_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::ServeNixDaemon {
        socket,
        host_store,
        substituters,
        trusted_public_keys,
        trusted,
        build_logs_dir,
        quorum_threshold,
        quorum_peers,
        offload_mode,
        peer_timeout_secs,
    } = action
    else {
        return Err(RunError::Internal("expected store serve-nix-daemon action".to_string()));
    };
    cmd_store_serve_nix_daemon_action(context, StoreServeNixDaemonAction {
        socket,
        host_store,
        substituters,
        trusted_public_keys,
        trusted,
        build_logs_dir,
        quorum_threshold,
        quorum_peers,
        offload_mode: offload_mode.into_mesh_offload_mode(),
        peer_timeout_secs,
    })
    .await
}

async fn dispatch_store_lazy_hydrate_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::LazyHydrate {
        store_paths,
        substituters,
        trusted_public_keys,
        mount_plan,
    } = action
    else {
        return Err(RunError::Internal("expected store lazy-hydrate action".to_string()));
    };
    cmd_store_lazy_hydrate_action(context, StoreLazyHydrateAction {
        store_paths,
        substituters,
        trusted_public_keys,
        mount_plan,
    })
    .await
}

async fn dispatch_store_lazy_mount_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::LazyMount {
        mountpoint,
        store_paths,
        substituters,
        trusted_public_keys,
        threads,
        prefetch_background,
    } = action
    else {
        return Err(RunError::Internal("expected store lazy-mount action".to_string()));
    };
    cmd_store_lazy_mount_action(context, StoreLazyMountAction {
        mountpoint,
        store_paths,
        substituters,
        trusted_public_keys,
        threads,
        prefetch_background,
    })
    .await
}

async fn dispatch_store_omnibin_mount_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::OmnibinMount {
        mountpoint,
        index,
        mantle_bin,
        store_prefix,
        threads,
    } = action
    else {
        return Err(RunError::Internal("expected store omnibin-mount action".to_string()));
    };
    cmd_store_omnibin_mount_action(context, StoreOmnibinMountAction {
        mountpoint,
        index,
        mantle_bin,
        store_prefix,
        threads,
    })
    .await
}

async fn dispatch_store_add_path_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::AddPath {
        name,
        export,
        assert_static_elf64,
        verify_elf_arch,
        stamp_provenance,
        path,
    } = action
    else {
        return Err(RunError::Internal("expected store add-path action".to_string()));
    };
    cmd_store_add_path_action(context, StoreAddPathOptions {
        explicit_name: name.as_deref(),
        export,
        assert_static_elf64,
        verify_elf_arch,
        stamp_provenance,
        source_path: &path,
    })
    .await
}

async fn dispatch_store_relocate_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::Relocate {
        source_path,
        dest_store,
        stamp_hw_kind,
        hw_digest,
        signing_key_file,
        preserve_basename,
        adopt,
    } = action
    else {
        return Err(RunError::Internal("expected store relocate action".to_string()));
    };
    cmd_store_relocate_async(StoreRelocateCliRequest {
        source_path: &source_path,
        dest_store: &dest_store,
        stamp_hw_kind: stamp_hw_kind.as_deref(),
        hw_digest: hw_digest.as_deref(),
        signing_key_file: signing_key_file.as_deref(),
        preserve_basename,
        adopt_state_dir: adopt.then_some(context.state_dir),
        backend: context.backend,
        base_state_dirs: context.base_state_dirs,
        source_admission: context.source_admission,
        is_json_output: context.is_json_output,
    })
    .await
}

async fn dispatch_store_graduate_closure_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::GraduateClosure {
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
    } = action
    else {
        return Err(RunError::Internal("expected store graduate-closure action".to_string()));
    };
    cmd_store_graduate_closure_async(StoreGraduateClosureCliRequest {
        root_paths: &root_paths,
        dest_store: &dest_store,
        source_stores: &source_stores,
        stamp_hw_kind: stamp_hw_kind.as_deref(),
        hw_digest: hw_digest.as_deref(),
        signing_key_file: signing_key_file.as_deref(),
        allowlist_out: allowlist_out.as_deref(),
        max_jobs: jobs.unwrap_or_else(crate::closure_graduate::default_worker_jobs),
        max_entries,
        max_allowlist_digests,
        adopt_state_dir: adopt.then_some(context.state_dir),
        verify_zero_source_refs,
        backend: context.backend,
        base_state_dirs: context.base_state_dirs,
        source_admission: context.source_admission,
        is_json_output: context.is_json_output,
    })
    .await
}

fn dispatch_store_verify_tcb_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::VerifyTcb {
        ca_dir,
        expected_manifest_blake3,
        emit_rising_tide_receipt,
        provenance_class,
        host,
        repo_rev,
    } = action
    else {
        return Err(RunError::Internal("expected store verify-tcb action".to_string()));
    };
    cmd_store_verify_tcb_sync(
        &ca_dir,
        expected_manifest_blake3.as_deref(),
        VerifyReceiptEmitRequest {
            path: emit_rising_tide_receipt.as_deref(),
            provenance_class: provenance_class.as_deref(),
            host: host.as_deref(),
            repo_rev: repo_rev.as_deref(),
        },
        context.is_json_output,
    )
}

fn dispatch_store_verify_guest_image_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::VerifyGuestImage {
        manifest,
        store_root,
        emit_rising_tide_receipt,
        provenance_class,
        host,
        repo_rev,
    } = action
    else {
        return Err(RunError::Internal("expected store verify-guest-image action".to_string()));
    };
    let effective_store_root = resolve_guest_image_store_root(store_root.as_deref(), context.output_dir);
    cmd_store_verify_guest_image_sync(
        &manifest,
        effective_store_root,
        VerifyReceiptEmitRequest {
            path: emit_rising_tide_receipt.as_deref(),
            provenance_class: provenance_class.as_deref(),
            host: host.as_deref(),
            repo_rev: repo_rev.as_deref(),
        },
        context.is_json_output,
    )
}

async fn dispatch_store_publish_user_store_action(
    action: crate::StoreAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let crate::StoreAction::PublishUserStore {
        paths,
        cache_dir,
        signing_key,
    } = action
    else {
        return Err(RunError::Internal("expected store publish-user-store action".to_string()));
    };
    let is_json = context.is_json_output;
    tokio::task::spawn_blocking(move || {
        cmd_store_publish_user_store_sync(&paths, &cache_dir, signing_key.as_deref(), is_json)
    })
    .await
    .map_err(|err| RunError::Internal(format!("publish-user-store task failed: {err}")))?
}

async fn dispatch_store_delta_action(
    action: crate::store_delta_cmd::StoreDeltaAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let store_target = matches!(
        &action,
        crate::store_delta_cmd::StoreDeltaAction::Sync { import_store: true, .. }
            | crate::store_delta_cmd::StoreDeltaAction::Sync {
                basis_from_store: true,
                ..
            }
            | crate::store_delta_cmd::StoreDeltaAction::Serve {
                from_catalog: Some(_),
                ..
            }
    )
    .then(|| crate::store_delta_cmd::StoreImportTarget {
        output_dir: context.output_dir.to_path_buf(),
        state_dir: context.state_dir.to_path_buf(),
        backend: context.backend,
        store_dir: context.store_dir.to_string(),
        base_state_dirs: context.base_state_dirs.to_vec(),
        source_admission: context.source_admission.cloned(),
    });
    crate::store_delta_cmd::run_async_with_store_target(action, store_target.as_ref(), context.is_json_output).await
}

async fn cmd_store_gc_action(
    context: StoreCommandContext<'_>,
    execute: bool,
    accepted_plan_id: Option<&str>,
) -> Result<(), RunError> {
    if execute != accepted_plan_id.is_some() {
        return Err(RunError::Build("store gc execution requires both --execute and --plan-id".to_string()));
    }
    preflight_store_backend(context)?;
    let _guard = if execute || context.backend == crunch_store::StoreBackend::Casita {
        Some(
            crunch_store::StoreMutationGuard::try_acquire_for(context.state_dir, "store-gc")
                .map_err(|error| RunError::Build(format!("{error}")))?,
        )
    } else {
        None
    };
    let casita_store = if context.backend == crunch_store::StoreBackend::Casita {
        let mut store = open_store(context).await?;
        recover_pending_casita_gc(&mut store, context, _guard.as_ref()).await?;
        Some(store)
    } else {
        None
    };
    // Snix's cache handle must close its writable directory DB before the
    // command store opens; Casita recovery must precede verification.
    let rust_retention = plan_rust_cache_retention(context).await?;
    let mut store = match casita_store {
        Some(store) => store,
        None => open_store(context).await?,
    };
    cmd_store_gc(&mut store, StoreGcRequest {
        plan: context.plan.operation,
        guard: _guard.as_ref(),
        rust_retention: rust_retention.as_ref(),
        accepted_plan_id,
        is_json_output: context.is_json_output,
    })
    .await
}

fn casita_gc_recovery_pending(context: StoreCommandContext<'_>) -> Result<bool, RunError> {
    if context.backend != crunch_store::StoreBackend::Casita {
        return Ok(false);
    }
    crunch_store::StoreHandle::casita_gc_fence_pending(context.state_dir)
        .map_err(|error| RunError::Build(format!("inspecting Casita GC recovery fence: {error}")))
}

async fn recover_pending_casita_gc(
    store: &mut crunch_store::StoreHandle,
    context: StoreCommandContext<'_>,
    guard: Option<&crunch_store::StoreMutationGuard>,
) -> Result<(), RunError> {
    if !casita_gc_recovery_pending(context)? {
        return Ok(());
    }
    let guard = guard.ok_or_else(|| {
        RunError::Build(
            "Casita GC recovery fence appeared during an unguarded plan; retry under the mutation guard".to_string(),
        )
    })?;
    store
        .recover_casita_gc_under_guard(guard)
        .await
        .map_err(|error| RunError::Build(format!("recovering Casita GC: {error}")))
}

fn rust_cache_state_present(state_dir: &Path) -> Result<bool, std::io::Error> {
    match std::fs::symlink_metadata(state_dir.join(crunch_rust_cache::RUST_CACHE_STATE_DIRECTORY)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

async fn plan_rust_cache_retention(
    context: StoreCommandContext<'_>,
) -> Result<Option<crunch_rust_cache::RustCacheRetentionPlan>, RunError> {
    if !rust_cache_state_present(context.state_dir)
        .map_err(|error| RunError::Build(format!("inspecting Rust cache state: {error}")))?
    {
        return Ok(None);
    }
    let rust_cache = crunch_rust_cache::RustCache::open_async(crunch_store::StoreConfig {
        backend: context.backend,
        state_dir: context.state_dir.to_path_buf(),
        output_dir: context.output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: context.store_dir.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: None,
    })
    .await
    .map_err(|error| RunError::Build(format!("planning Rust cache retention: {error}")))?;
    let plan = if context.backend == crunch_store::StoreBackend::Casita {
        rust_cache.plan_retention_gc_verified().await
    } else {
        rust_cache.plan_retention_gc()
    }
    .map_err(|error| RunError::Build(format!("planning Rust cache retention: {error}")))?;
    drop(rust_cache);
    Ok(Some(plan))
}

fn preflight_store_backend(context: StoreCommandContext<'_>) -> Result<(), RunError> {
    crunch_store::StoreConfig::preflight_backend_identity_for(
        context.backend,
        context.state_dir,
        context.store_dir,
        context.base_state_dirs,
        context.source_admission.map(std::sync::Arc::as_ref),
    )
    .map_err(|error| RunError::Internal(format!("opening store: {error}")))
}

fn store_mutation_guard(
    context: StoreCommandContext<'_>,
    role: &str,
) -> Result<crunch_store::StoreMutationGuard, RunError> {
    assert!(!role.is_empty(), "store mutation lock role must not be empty");
    preflight_store_backend(context)?;
    crunch_store::StoreMutationGuard::acquire_wait_bounded(context.state_dir, role, STORE_CMD_LOCK_WAIT_TIMEOUT_MS)
        .map_err(|e| RunError::Internal(format!("acquiring store mutation lock: {e}")))
}

async fn open_store_under_guard(
    context: StoreCommandContext<'_>,
    guard: &crunch_store::StoreMutationGuard,
) -> Result<crunch_store::StoreHandle, RunError> {
    let mut store = open_store(context).await?;
    if context.backend == crunch_store::StoreBackend::Casita {
        store
            .recover_casita_gc_under_guard(guard)
            .await
            .map_err(|error| RunError::Build(format!("recovering Casita GC before store mutation: {error}")))?;
    }
    Ok(store)
}

struct StoreVerifyAction {
    path_filter: Option<String>,
    signing_key_path: Option<PathBuf>,
    trusted_public_keys: Vec<String>,
    is_trust_unsigned: bool,
}

struct StorePushAction {
    destination: String,
    is_all: bool,
    is_trust_unsigned: bool,
    compression: String,
    bearer_token: Option<String>,
    signing_key: Option<PathBuf>,
    emit_listings: bool,
    force: bool,
    paths: Vec<String>,
}

struct StorePullAction {
    source_urls: Vec<String>,
    is_all: bool,
    is_closure: bool,
    is_trust_unsigned: bool,
    trusted_public_keys: Vec<String>,
    netrc: Option<PathBuf>,
    bearer_tokens: Vec<String>,
    foreign_realization_receipt: Option<PathBuf>,
    paths: Vec<String>,
}

struct StoreServeNixCacheAction {
    bind: std::net::SocketAddr,
    priority: u32,
    compression: String,
    signing_key: Option<PathBuf>,
    allow_upload: bool,
    upload_bearer_token: Option<String>,
    log_dir: Option<PathBuf>,
    realisations_dir: Option<PathBuf>,
}

struct StoreServeGrpcAction {
    bind: std::net::SocketAddr,
    host_store: Option<PathBuf>,
    substituters: Vec<String>,
    trusted_public_keys: Vec<String>,
    trusted: bool,
    build_logs_dir: Option<PathBuf>,
    emit_systemd_user: bool,
    quorum_threshold: usize,
    quorum_peers: Vec<String>,
    offload_mode: crate::nix_grpc_builder::MeshOffloadMode,
    peer_timeout_secs: u64,
}

struct StoreServeNixDaemonAction {
    socket: Option<PathBuf>,
    host_store: Option<PathBuf>,
    substituters: Vec<String>,
    trusted_public_keys: Vec<String>,
    trusted: bool,
    build_logs_dir: Option<PathBuf>,
    quorum_threshold: usize,
    quorum_peers: Vec<String>,
    offload_mode: crate::nix_grpc_builder::MeshOffloadMode,
    peer_timeout_secs: u64,
}

struct StoreLazyHydrateAction {
    store_paths: Vec<String>,
    substituters: Vec<String>,
    trusted_public_keys: Vec<String>,
    mount_plan: Option<PathBuf>,
}

struct StoreLazyMountAction {
    mountpoint: PathBuf,
    store_paths: Vec<String>,
    substituters: Vec<String>,
    trusted_public_keys: Vec<String>,
    threads: usize,
    prefetch_background: bool,
}

struct StoreOmnibinMountAction {
    mountpoint: PathBuf,
    index: Option<PathBuf>,
    mantle_bin: Option<PathBuf>,
    store_prefix: String,
    threads: usize,
}

async fn cmd_store_verify_action(context: StoreCommandContext<'_>, action: StoreVerifyAction) -> Result<(), RunError> {
    let mut store = open_store(context).await?;
    let admin = store.store_admin();
    cmd_store_verify(&admin, StoreVerifyRequest {
        plan: context.plan.operation,
        path_filter: action.path_filter.as_deref(),
        signing_key_path: action.signing_key_path.as_deref(),
        explicit_trusted_public_keys: &action.trusted_public_keys,
        backend: context.backend,
        is_trust_unsigned: action.is_trust_unsigned,
        state_dir: context.state_dir,
        physical_output_dir: context.output_dir,
    })
    .await
}

fn parse_push_compression(raw: &str) -> Result<crunch_store::PushCompression, RunError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(crunch_store::PushCompression::None),
        "zstd" | "zst" => Ok(crunch_store::PushCompression::Zstd { level: 3 }),
        "xz" => Ok(crunch_store::PushCompression::Xz { level: 6 }),
        other => Err(RunError::Internal(format!(
            "unsupported push compression '{other}'; expected one of: none, zstd, xz"
        ))),
    }
}

fn parse_serve_compression(raw: &str) -> Result<crunch_store::nix_cache_server::ServeCompression, RunError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(crunch_store::nix_cache_server::ServeCompression::None),
        "zstd" | "zst" => Ok(crunch_store::nix_cache_server::ServeCompression::Zstd { level: 3 }),
        other => {
            Err(RunError::Internal(format!("unsupported serve compression '{other}'; expected one of: zstd, none")))
        }
    }
}

fn build_cache_auth_config(
    netrc: Option<&Path>,
    bearer_tokens: &[String],
) -> Result<crunch_store::CacheAuthConfig, RunError> {
    let mut auth = crunch_store::CacheAuthConfig::from_env()
        .map_err(|e| RunError::Internal(format!("loading cache auth from env: {e}")))?;
    if let Some(netrc_path) = netrc {
        auth.load_netrc_file(netrc_path)
            .map_err(|e| RunError::Internal(format!("loading netrc {}: {e}", netrc_path.display())))?;
    }
    for entry in bearer_tokens {
        let Some((target, token)) = entry.split_once('=') else {
            return Err(RunError::Internal(format!(
                "invalid --bearer-token entry '{entry}'; expected HOST=TOKEN or URL=TOKEN"
            )));
        };
        auth = auth.with_bearer_token(target.trim(), token.trim());
    }
    Ok(auth)
}

fn default_http_closure_limits() -> crunch_store::HttpClosureLimits {
    crunch_store::HttpClosureLimits {
        max_members: crunch_store::MAX_HTTP_CLOSURE_MEMBERS,
        max_references: crunch_store::MAX_HTTP_CLOSURE_REFERENCES,
        max_depth: crunch_store::MAX_HTTP_CLOSURE_DEPTH,
        max_narinfo_bytes: crunch_store::MAX_HTTP_CLOSURE_NARINFO_BYTES,
        max_total_nar_bytes: crunch_store::MAX_HTTP_CLOSURE_TOTAL_NAR_BYTES,
    }
}

fn print_extended_push_summary(summary: &crunch_store::PushSummary, is_json_output: bool) -> Result<(), RunError> {
    for pushed in &summary.paths {
        println!("PUSH {}", pushed.store_path);
    }
    if is_json_output {
        let payload = serde_json::json!({
            "uploaded": summary.uploaded,
            "skipped_present": summary.skipped_present,
            "skipped_unsigned": summary.skipped_unsigned,
            "compressed_bytes": summary.compressed_bytes,
            "nar_bytes": summary.nar_bytes,
            "listings_emitted": summary.listings_emitted,
            "realisations_emitted": summary.realisations_emitted,
            "paths": summary.paths.iter().map(|p| serde_json::json!({
                "store_path": p.store_path,
                "nar_hash_hex": p.nar_hash_hex,
                "nar_size": p.nar_size,
            })).collect::<Vec<_>>(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| RunError::Internal(format!("serializing push summary: {e}")))?
        );
    } else {
        eprintln!(
            "uploaded={} skipped_present={} skipped_unsigned={} compressed_bytes={} nar_bytes={} listings={}",
            summary.uploaded,
            summary.skipped_present,
            summary.skipped_unsigned,
            summary.compressed_bytes,
            summary.nar_bytes,
            summary.listings_emitted,
        );
    }
    Ok(())
}

async fn execute_extended_or_remote_push(
    store: &crunch_store::StoreHandle,
    context: StoreCommandContext<'_>,
    action: StorePushAction,
    compression: crunch_store::PushCompression,
    is_remote: bool,
) -> Result<(), RunError> {
    if action.paths.is_empty() && !action.is_all {
        return Err(RunError::Internal("provide store paths or use --all".to_string()));
    }
    let selected = if action.is_all {
        collect_all_pathinfos(store).await?
    } else {
        collect_matching_pathinfos(store, &action.paths).await?
    };
    if selected.is_empty() {
        eprintln!("no matching paths found");
        return Ok(());
    }
    let signing_key = if let Some(ref key_path) = action.signing_key {
        Some(load_or_generate_signing_keypair(Some(key_path), context.state_dir, false)?.signing_key)
    } else {
        None
    };
    let s3_credentials = if action.destination.starts_with("s3://") {
        crunch_store::cache_auth::S3Credentials::from_env().map(|c| crunch_store::S3Credentials {
            access_key_id: c.access_key_id,
            secret_access_key: c.secret_access_key,
            session_token: c.session_token,
        })
    } else {
        None
    };
    let http_options = crunch_store::HttpPushOptions {
        trust_unsigned: action.is_trust_unsigned,
        compression,
        force: action.force,
        emit_listings: action.emit_listings,
        bearer_token: action.bearer_token,
        s3_credentials,
        signing_key,
        realisations: Vec::new(),
        priority: 40,
    };
    let summary = if is_remote {
        crunch_store::push_paths_to_http_cache(store, &selected, &action.destination, &http_options)
            .await
            .map_err(|e| RunError::Internal(format!("push: {e}")))?
    } else {
        crunch_store::export_paths_to_cache_dir_with_options(
            store,
            &selected,
            Path::new(&action.destination),
            &http_options,
        )
        .await
        .map_err(|e| RunError::Internal(format!("push: {e}")))?
    };
    print_extended_push_summary(&summary, context.is_json_output)
}

async fn cmd_store_push_action(context: StoreCommandContext<'_>, action: StorePushAction) -> Result<(), RunError> {
    let _guard = store_mutation_guard(context, "mantle store push")?;
    let store = open_store_under_guard(context, &_guard).await?;
    let compression = parse_push_compression(&action.compression)?;
    let is_remote = action.destination.starts_with("http://")
        || action.destination.starts_with("https://")
        || action.destination.starts_with("s3://");
    let should_use_extended_dir = !is_remote
        && (compression != crunch_store::PushCompression::None
            || action.emit_listings
            || action.signing_key.is_some()
            || action.force);

    if is_remote || should_use_extended_dir {
        return execute_extended_or_remote_push(&store, context, action, compression, is_remote).await;
    }

    cmd_store_push(&store, context.plan, StorePushRequest {
        destination_dir: Path::new(&action.destination),
        is_all: action.is_all,
        is_trust_unsigned: action.is_trust_unsigned,
        paths: &action.paths,
    })
    .await
}

fn print_multi_cache_closure_report(
    report: &crunch_store::MultiCacheClosurePullReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    for item in &report.pull.paths {
        println!("PULL {} (from {})", item.store_path, item.source_cache);
    }
    if is_json_output {
        let payload = serde_json::json!({
            "imported": report.pull.imported_count,
            "skipped_present": report.pull.skipped_already_present_count,
            "reused_complete": report.reused_complete_count,
            "roots_admitted": report.roots_admitted,
            "members": report.ingestion_order.len(),
            "caches_queried": report.resolved_caches.len(),
            "negative_404_hits": report.pull.negative_cache_hits,
            "nar_bytes": report.pull.total_nar_bytes,
            "paths": report.pull.paths.iter().map(|p| serde_json::json!({
                "store_path": p.store_path,
                "source_cache": p.source_cache,
                "nar_size": p.nar_size,
            })).collect::<Vec<_>>(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| RunError::Internal(format!("serializing multi-cache closure report: {e}")))?
        );
    } else {
        eprintln!(
            "imported={} skipped_present={} members={} caches_queried={} negative_404_hits={} nar_bytes={}",
            report.pull.imported_count,
            report.pull.skipped_already_present_count,
            report.ingestion_order.len(),
            report.resolved_caches.len(),
            report.pull.negative_cache_hits,
            report.pull.total_nar_bytes,
        );
    }
    Ok(())
}

fn print_multi_cache_pull_report(
    report: &crunch_store::MultiCachePullReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    for item in &report.paths {
        println!("PULL {} (from {})", item.store_path, item.source_cache);
    }
    if is_json_output {
        let payload = serde_json::json!({
            "imported": report.imported_count,
            "skipped_present": report.skipped_already_present_count,
            "missing": report.skipped_missing_count,
            "caches_queried": report.resolved_caches.len(),
            "negative_404_hits": report.negative_cache_hits,
            "nar_bytes": report.total_nar_bytes,
            "paths": report.paths.iter().map(|p| serde_json::json!({
                "store_path": p.store_path,
                "source_cache": p.source_cache,
                "nar_size": p.nar_size,
            })).collect::<Vec<_>>(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| RunError::Internal(format!("serializing multi-cache pull report: {e}")))?
        );
    } else {
        eprintln!(
            "imported={} skipped_present={} missing={} caches_queried={} negative_404_hits={} nar_bytes={}",
            report.imported_count,
            report.skipped_already_present_count,
            report.skipped_missing_count,
            report.resolved_caches.len(),
            report.negative_cache_hits,
            report.total_nar_bytes,
        );
    }
    Ok(())
}

async fn execute_multi_cache_pull(
    store: &crunch_store::StoreHandle,
    context: StoreCommandContext<'_>,
    action: &StorePullAction,
    paths: &[String],
) -> Result<(), RunError> {
    if action.is_all {
        return Err(RunError::Internal(
            "--all is only supported for a single local directory cache; specify explicit store paths".to_string(),
        ));
    }
    if paths.is_empty() {
        return Err(RunError::Internal("provide one or more explicit store paths to pull".to_string()));
    }
    let parsed_paths = parse_http_pull_paths(paths, store.store_dir())?;
    let auth = build_cache_auth_config(action.netrc.as_deref(), &action.bearer_tokens)?;
    let pull_opts = resolve_pull_options(
        &StorePullRequest {
            source_url: &action.source_urls[0],
            is_all: action.is_all,
            is_closure: action.is_closure,
            is_trust_unsigned: action.is_trust_unsigned,
            explicit_trusted_public_keys: &action.trusted_public_keys,
            paths,
            state_dir: context.state_dir,
        },
        store.backend(),
    )?;
    let multi_opts = crunch_store::MultiCachePullOptions {
        cache_urls: action.source_urls.clone(),
        trusted_public_keys: pull_opts.trusted_public_keys,
        auth,
        trust_unsigned: action.is_trust_unsigned,
        store_prefix: store.store_dir().to_string(),
    };
    if action.is_closure {
        let report =
            crunch_store::import_multi_cache_closures(store, &parsed_paths, multi_opts, default_http_closure_limits())
                .await
                .map_err(|e| RunError::Build(format!("multi-cache closure pull: {e}")))?;
        return print_multi_cache_closure_report(&report, context.is_json_output);
    }
    let report = crunch_store::import_paths_from_multi_cache(store, &parsed_paths, multi_opts)
        .await
        .map_err(|e| RunError::Build(format!("multi-cache pull: {e}")))?;
    print_multi_cache_pull_report(&report, context.is_json_output)
}

async fn cmd_store_pull_action(context: StoreCommandContext<'_>, action: StorePullAction) -> Result<(), RunError> {
    if action.source_urls.is_empty() {
        return Err(RunError::Internal("at least one --from binary cache source is required".to_string()));
    }
    let paths = resolve_foreign_receipt_pull_paths(
        &action.paths,
        action.foreign_realization_receipt.as_deref(),
        context.store_dir,
    )?;
    let _guard = store_mutation_guard(context, "mantle store pull")?;
    let store = open_store_under_guard(context, &_guard).await?;

    let should_use_multi_cache = action.source_urls.len() > 1
        || action.source_urls.iter().any(|u| u.starts_with("s3://") || u.starts_with("file://"))
        || action.netrc.is_some()
        || !action.bearer_tokens.is_empty();

    if should_use_multi_cache {
        return execute_multi_cache_pull(&store, context, &action, &paths).await;
    }

    cmd_store_pull(&store, context.plan.operation, StorePullRequest {
        source_url: &action.source_urls[0],
        is_all: action.is_all,
        is_closure: action.is_closure,
        is_trust_unsigned: action.is_trust_unsigned,
        explicit_trusted_public_keys: &action.trusted_public_keys,
        paths: &paths,
        state_dir: context.state_dir,
    })
    .await
}

async fn cmd_store_serve_nix_cache_action(
    context: StoreCommandContext<'_>,
    action: StoreServeNixCacheAction,
) -> Result<(), RunError> {
    let compression = parse_serve_compression(&action.compression)?;
    let signing_key = if let Some(ref key_path) = action.signing_key {
        Some(load_or_generate_signing_keypair(Some(key_path), context.state_dir, false)?.signing_key)
    } else {
        None
    };
    let _guard = if action.allow_upload {
        Some(store_mutation_guard(context, "mantle store serve-nix-cache --allow-upload")?)
    } else {
        None
    };
    let store = if let Some(ref g) = _guard {
        open_store_under_guard(context, g).await?
    } else {
        open_store(context).await?
    };
    let config = crunch_store::nix_cache_server::NixCacheServerConfig {
        bind: action.bind,
        store_dir: store.store_dir().to_string(),
        priority: action.priority,
        compression,
        signing_key,
        allow_upload: action.allow_upload,
        upload_bearer_token: action.upload_bearer_token,
        log_dir: action.log_dir,
        realisations_dir: action.realisations_dir,
    };
    let handle = crunch_store::nix_cache_server::spawn_nix_cache_server(std::sync::Arc::new(store), config)
        .await
        .map_err(|e| RunError::Build(format!("starting Nix HTTP binary cache server: {e}")))?;
    eprintln!(
        "serving Nix binary cache on http://{} (StoreDir={}, Priority={}, allow_upload={})",
        handle.addr(),
        context.store_dir,
        action.priority,
        action.allow_upload,
    );
    let _ = tokio::signal::ctrl_c().await;
    handle
        .shutdown()
        .await
        .map_err(|e| RunError::Build(format!("shutting down Nix HTTP binary cache server: {e}")))?;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;
        use tokio::signal::unix::signal;

        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn emit_grpc_systemd_user_units(
    context: StoreCommandContext<'_>,
    action: &StoreServeGrpcAction,
) -> Result<(), RunError> {
    let mantle_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mantle"));
    let host_store = action.host_store.clone().unwrap_or_else(|| PathBuf::from(context.store_dir));
    let (socket_unit, service_unit) =
        crate::nix_grpc_builder::render_grpc_systemd_user_units(&mantle_bin, &action.bind.to_string(), &host_store);
    if context.is_json_output {
        let payload = serde_json::json!({
            "socket_unit_name": crate::nix_grpc_builder::GRPC_STORE_SOCKET_UNIT,
            "socket_unit": socket_unit,
            "service_unit_name": crate::nix_grpc_builder::GRPC_STORE_SERVICE_UNIT,
            "service_unit": service_unit,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing systemd user units: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "# ~/.config/systemd/user/{}\n{socket_unit}\n# ~/.config/systemd/user/{}\n{service_unit}",
            crate::nix_grpc_builder::GRPC_STORE_SOCKET_UNIT,
            crate::nix_grpc_builder::GRPC_STORE_SERVICE_UNIT,
        );
    }
    Ok(())
}

fn build_grpc_server_config_and_hook(
    store: &std::sync::Arc<crunch_store::StoreHandle>,
    action: StoreServeGrpcAction,
) -> (
    crunch_store::nix_grpc_server::NixGrpcServerConfig,
    std::sync::Arc<dyn crunch_store::nix_grpc_server::BuildDerivationHook>,
    std::net::SocketAddr,
) {
    let mut trusted_public_keys = action.trusted_public_keys;
    if trusted_public_keys.is_empty() && action.substituters.iter().any(|u| u.contains("cache.nixos.org")) {
        trusted_public_keys.push(crate::devshell_realise::DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY.to_string());
    }
    let config = crunch_store::nix_grpc_server::NixGrpcServerConfig {
        store_dir: store.store_dir().to_string(),
        trusted: action.trusted,
        substituters: action.substituters,
        trusted_public_keys,
        host_store_root: action.host_store,
        build_logs_dir: action.build_logs_dir,
    };
    let user_store_dir = crate::nixpkgs_adhoc::default_user_store_dir();
    let quorum_cfg = crate::nix_grpc_builder::QuorumMeshConfig {
        peers: action.quorum_peers,
        quorum_threshold: action.quorum_threshold,
        offload_mode: action.offload_mode,
        require_bit_exact_quorum: true,
        peer_timeout_secs: action.peer_timeout_secs,
    };
    let hook: std::sync::Arc<dyn crunch_store::nix_grpc_server::BuildDerivationHook> = std::sync::Arc::new(
        crate::nix_grpc_builder::MantleBuildDerivationHook::from_grpc_config(
            std::sync::Arc::clone(store),
            &config,
            user_store_dir,
        )
        .with_quorum_mesh(quorum_cfg),
    );
    (config, hook, action.bind)
}

async fn cmd_store_serve_grpc_action(
    context: StoreCommandContext<'_>,
    action: StoreServeGrpcAction,
) -> Result<(), RunError> {
    if action.emit_systemd_user {
        return emit_grpc_systemd_user_units(context, &action);
    }

    let store = std::sync::Arc::new(open_store(context).await?);
    let is_trusted = action.trusted;
    let (config, hook, bind) = build_grpc_server_config_and_hook(&store, action);
    let adopted_listener = crate::nix_grpc_builder::take_systemd_activation_listener()
        .map_err(|e| RunError::Build(format!("adopting systemd socket-activated listener: {e}")))?;
    if let Some(listener) = adopted_listener {
        let handle = crate::nix_grpc_builder::start_nix_grpc_server_on_listener(store, config, listener, Some(hook))
            .await
            .map_err(|e| RunError::Build(format!("starting socket-activated Nix remote gRPC server: {e}")))?;
        eprintln!(
            "serving Nix remote gRPC store on {} (systemd socket-activated, StoreDir={}, trusted={})",
            handle.grpc_url(),
            context.store_dir,
            is_trusted,
        );
        wait_for_shutdown_signal().await;
        handle
            .shutdown()
            .await
            .map_err(|e| RunError::Build(format!("shutting down Nix remote gRPC server: {e}")))?;
        return Ok(());
    }

    let handle = crunch_store::nix_grpc_server::start_nix_grpc_server_with_hook(store, config, bind, hook)
        .await
        .map_err(|e| RunError::Build(format!("starting Nix remote gRPC server: {e}")))?;
    eprintln!(
        "serving Nix remote gRPC store on {} (StoreDir={}, trusted={})",
        handle.grpc_url(),
        context.store_dir,
        is_trusted,
    );
    wait_for_shutdown_signal().await;
    handle
        .shutdown()
        .await
        .map_err(|e| RunError::Build(format!("shutting down Nix remote gRPC server: {e}")))?;
    Ok(())
}

async fn cmd_store_serve_nix_daemon_action(
    context: StoreCommandContext<'_>,
    action: StoreServeNixDaemonAction,
) -> Result<(), RunError> {
    let store = std::sync::Arc::new(open_store(context).await?);
    let mut trusted_public_keys = action.trusted_public_keys;
    if trusted_public_keys.is_empty() && action.substituters.iter().any(|u| u.contains("cache.nixos.org")) {
        trusted_public_keys.push(crate::devshell_realise::DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY.to_string());
    }
    let raw_socket = action
        .socket
        .unwrap_or_else(crunch_store::nix_daemon_server::NixDaemonServerConfig::default_socket_path);
    let socket_path = if raw_socket.is_absolute() {
        raw_socket
    } else {
        std::env::current_dir()
            .map_err(|e| RunError::Internal(format!("reading current directory for daemon socket: {e}")))?
            .join(raw_socket)
    };
    let config = crunch_store::nix_daemon_server::NixDaemonServerConfig {
        socket_path,
        store_dir: store.store_dir().to_string(),
        trusted: action.trusted,
        substituters: action.substituters,
        trusted_public_keys,
        host_store_root: action.host_store,
        build_logs_dir: action.build_logs_dir,
    };
    let user_store_dir = crate::nixpkgs_adhoc::default_user_store_dir();
    let quorum_cfg = crate::nix_grpc_builder::QuorumMeshConfig {
        peers: action.quorum_peers,
        quorum_threshold: action.quorum_threshold,
        offload_mode: action.offload_mode,
        require_bit_exact_quorum: true,
        peer_timeout_secs: action.peer_timeout_secs,
    };
    let hook: std::sync::Arc<dyn crunch_store::nix_grpc_server::BuildDerivationHook> = std::sync::Arc::new(
        crate::nix_grpc_builder::MantleBuildDerivationHook::from_grpc_config(
            std::sync::Arc::clone(&store),
            &config.grpc_config(),
            user_store_dir,
        )
        .with_quorum_mesh(quorum_cfg),
    );
    let handle = crunch_store::nix_daemon_server::start_nix_daemon_server_with_arc(store, config, Some(hook))
        .await
        .map_err(|e| RunError::Build(format!("starting Nix worker-protocol daemon server: {e}")))?;
    eprintln!(
        "serving Nix worker-protocol daemon on {} (StoreDir={}, trusted={})",
        handle.unix_url(),
        context.store_dir,
        action.trusted,
    );
    wait_for_shutdown_signal().await;
    handle
        .shutdown()
        .await
        .map_err(|e| RunError::Build(format!("shutting down Nix worker-protocol daemon server: {e}")))?;
    Ok(())
}

fn resolve_lazy_effective_store_dir(configured_store_dir: &str, store_paths: &[String]) -> String {
    if CanonicalStorePrefix::from_configured_root(configured_store_dir) == Some(CanonicalStorePrefix::Mantle)
        && store_paths
            .iter()
            .all(|p| CanonicalStorePrefix::from_path(p) == Some(CanonicalStorePrefix::Nix) || !p.starts_with('/'))
    {
        NIX_STORE_ROOT.to_string()
    } else {
        configured_store_dir.to_string()
    }
}

async fn cmd_store_lazy_hydrate_action(
    context: StoreCommandContext<'_>,
    action: StoreLazyHydrateAction,
) -> Result<(), RunError> {
    let effective_store_dir = resolve_lazy_effective_store_dir(context.store_dir, &action.store_paths);
    let substituters = if action.substituters.is_empty() {
        vec!["https://cache.nixos.org".to_string()]
    } else {
        action.substituters
    };
    let mut trusted_public_keys = action.trusted_public_keys;
    if trusted_public_keys.is_empty() && substituters.iter().any(|u| u.contains("cache.nixos.org")) {
        trusted_public_keys.push(crate::devshell_realise::DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY.to_string());
    }
    let config = crunch_store::lazy_store::LazyStoreConfig {
        store_dir: effective_store_dir,
        host_store_root: context.output_dir.to_path_buf(),
        user_store_dir: crate::nixpkgs_adhoc::default_user_store_dir(),
        metadata_cache_dir: context.state_dir.join("lazy-metadata"),
        substituters,
        trusted_public_keys,
        prefetch_background: false,
    };
    let report = crunch_store::lazy_store::hydrate_lazy_closure_metadata(&action.store_paths, &config)
        .await
        .map_err(|e| RunError::Build(format!("lazy closure metadata hydration failed: {e}")))?;
    let is_fuse_available = crunch_store::lazy_store::check_fuse_available();
    let mount_plan_rendered = action.mount_plan.as_deref().map(|mountpoint| {
        crunch_store::lazy_store::render_lazy_mount_plan(&config, &report, mountpoint, is_fuse_available)
    });
    if context.is_json_output {
        let payload = serde_json::json!({
            "store_dir": config.store_dir,
            "metadata_cache_dir": config.metadata_cache_dir,
            "total_paths": report.total_paths,
            "already_local": report.already_local,
            "lazy_hydrated": report.lazy_hydrated,
            "metadata_cache_hits": report.metadata_cache_hits,
            "metadata_bytes_fetched": report.metadata_bytes_fetched,
            "nar_bytes_fetched": report.nar_bytes_fetched,
            "deferred_nar_bytes": report.deferred_nar_bytes,
            "elapsed_ms": report.elapsed_ms,
            "local_paths": report.local_paths,
            "lazy_paths": report.paths.iter().map(|p| serde_json::json!({
                "store_path": p.store_path,
                "nar_hash": p.nar_hash,
                "nar_size": p.nar_size,
                "references": p.references,
                "substituter": p.substituter,
            })).collect::<Vec<_>>(),
            "fuse_available": is_fuse_available,
            "mount_plan": mount_plan_rendered,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing lazy hydration report: {err}")))?;
        println!("{json}");
        return Ok(());
    }
    println!(
        "lazy-hydrated {} path(s) ({} lazy, {} already local, {} metadata cache hits; {} metadata bytes fetched in {} ms, {} NAR bytes deferred)",
        report.total_paths,
        report.lazy_hydrated,
        report.already_local,
        report.metadata_cache_hits,
        report.metadata_bytes_fetched,
        report.elapsed_ms,
        report.deferred_nar_bytes,
    );
    if let Some(plan_text) = mount_plan_rendered {
        print!("{plan_text}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn print_lazy_mount_status(
    mountpoint: &Path,
    report: &crunch_store::lazy_store::LazyHydrationReport,
    action: &StoreLazyMountAction,
    is_json_output: bool,
) -> Result<(), RunError> {
    if is_json_output {
        let payload = serde_json::json!({
            "mountpoint": mountpoint,
            "total_paths": report.total_paths,
            "already_local": report.already_local,
            "lazy_hydrated": report.lazy_hydrated,
            "metadata_cache_hits": report.metadata_cache_hits,
            "metadata_bytes_fetched": report.metadata_bytes_fetched,
            "deferred_nar_bytes": report.deferred_nar_bytes,
            "elapsed_ms": report.elapsed_ms,
            "threads": action.threads.max(1),
            "prefetch_background": action.prefetch_background,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing lazy mount status: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "mounted lazy FUSE 3 store at {} ({} path(s): {} lazy, {} already local; {} metadata bytes fetched in {} ms, {} NAR bytes deferred, {} worker thread(s), prefetch_background={})",
            mountpoint.display(),
            report.total_paths,
            report.lazy_hydrated,
            report.already_local,
            report.metadata_bytes_fetched,
            report.elapsed_ms,
            report.deferred_nar_bytes,
            action.threads.max(1),
            action.prefetch_background,
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn cmd_store_lazy_mount_action(
    context: StoreCommandContext<'_>,
    action: StoreLazyMountAction,
) -> Result<(), RunError> {
    let effective_store_dir = resolve_lazy_effective_store_dir(context.store_dir, &action.store_paths);
    let substituters = if action.substituters.is_empty() {
        vec!["https://cache.nixos.org".to_string()]
    } else {
        action.substituters.clone()
    };
    let mut trusted_public_keys = action.trusted_public_keys.clone();
    if trusted_public_keys.is_empty() && substituters.iter().any(|u| u.contains("cache.nixos.org")) {
        trusted_public_keys.push(crate::devshell_realise::DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY.to_string());
    }
    let config = crunch_store::lazy_store::LazyStoreConfig {
        store_dir: effective_store_dir,
        host_store_root: context.output_dir.to_path_buf(),
        user_store_dir: crate::nixpkgs_adhoc::default_user_store_dir(),
        metadata_cache_dir: context.state_dir.join("lazy-metadata"),
        substituters,
        trusted_public_keys,
        prefetch_background: action.prefetch_background,
    };
    let report = crunch_store::lazy_store::hydrate_lazy_closure_metadata(&action.store_paths, &config)
        .await
        .map_err(|e| RunError::Build(format!("lazy closure metadata hydration failed: {e}")))?;
    let backend = std::sync::Arc::new(
        crunch_store::lazy_store::LazyStoreBackend::from_report(config, &report)
            .map_err(|e| RunError::Build(format!("initializing lazy store backend: {e}")))?,
    );
    let _prefetch_handle = if action.prefetch_background {
        backend.start_configured_prefetch()
    } else {
        None
    };
    std::fs::create_dir_all(&action.mountpoint)
        .map_err(|e| RunError::Build(format!("creating lazy FUSE mountpoint {}: {e}", action.mountpoint.display())))?;
    let handle = crunch_store::lazy_fuse::mount_lazy_fuse_store(
        std::sync::Arc::clone(&backend),
        &action.mountpoint,
        tokio::runtime::Handle::current(),
        action.threads,
    )
    .map_err(|e| RunError::Build(format!("mounting lazy FUSE 3 store: {e}")))?;

    print_lazy_mount_status(handle.mountpoint(), &report, &action, context.is_json_output)?;

    wait_for_shutdown_signal().await;
    handle.unmount().map_err(|e| RunError::Build(format!("unmounting lazy FUSE 3 store: {e}")))?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn cmd_store_lazy_mount_action(
    _context: StoreCommandContext<'_>,
    _action: StoreLazyMountAction,
) -> Result<(), RunError> {
    Err(RunError::Build("store lazy-mount requires Linux FUSE 3 support".to_string()))
}

#[cfg(target_os = "linux")]
async fn cmd_store_omnibin_mount_action(
    context: StoreCommandContext<'_>,
    action: StoreOmnibinMountAction,
) -> Result<(), RunError> {
    use std::io::Write as _;

    let system = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let index_path = match action.index {
        Some(path) => path,
        None => crate::nix_index_db::default_nix_index_path(&system).ok_or_else(|| {
            RunError::Build("could not resolve default nix-index path; pass --index <PATH>".to_string())
        })?,
    };
    let mantle_bin = match action.mantle_bin {
        Some(path) => path,
        None => std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mantle")),
    };
    let config = crate::omnibin_fuse::OmnibinConfig {
        index_path: index_path.clone(),
        mantle_bin: mantle_bin.clone(),
        store_prefix: action.store_prefix.clone(),
        num_threads: action.threads.max(1),
    };
    std::fs::create_dir_all(&action.mountpoint).map_err(|e| {
        RunError::Build(format!("creating omnibin FUSE mountpoint {}: {e}", action.mountpoint.display()))
    })?;
    let handle = crate::omnibin_fuse::mount_omnibin_fuse(config, &action.mountpoint)?;

    if context.is_json_output {
        let payload = serde_json::json!({
            "mountpoint": handle.mountpoint(),
            "index_path": index_path,
            "mantle_bin": mantle_bin,
            "store_prefix": action.store_prefix,
            "entry_count": handle.entry_count(),
            "threads": action.threads.max(1),
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing omnibin mount status: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "mounted omnibin FUSE 3 $PATH directory at {} ({} binary(ies) from {}, {} worker thread(s))",
            handle.mountpoint().display(),
            handle.entry_count(),
            index_path.display(),
            action.threads.max(1),
        );
    }
    let _ = std::io::stdout().flush();

    wait_for_shutdown_signal().await;
    handle.unmount()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn cmd_store_omnibin_mount_action(
    _context: StoreCommandContext<'_>,
    _action: StoreOmnibinMountAction,
) -> Result<(), RunError> {
    Err(RunError::Build("store omnibin-mount requires Linux FUSE 3 support".to_string()))
}

fn cmd_store_sandbox_hash_action(
    context: StoreCommandContext<'_>,
    sandbox_mode: &str,
    network_mode: &str,
    mounted_host_paths: &[PathBuf],
) -> Result<(), RunError> {
    let profile = crate::sandbox_profile_hash::detect_current_sandbox_profile(
        context.store_dir,
        sandbox_mode,
        network_mode,
        mounted_host_paths,
    );
    let digest = crate::sandbox_profile_hash::compute_sandbox_profile_hash(&profile);
    if context.is_json_output {
        let payload = serde_json::json!({
            "domain": crate::sandbox_profile_hash::SANDBOX_PROFILE_DOMAIN,
            "digest": digest,
            "profile": profile,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing sandbox hash output: {err}")))?;
        println!("{json}");
    } else {
        println!("{digest}");
        println!(
            "mode={} network={} store={} mounts={} env_keys={} seccomp={}",
            profile.sandbox_mode,
            profile.network_mode,
            profile.store_prefix,
            profile.mounted_host_paths.len(),
            profile.exposed_env_keys.len(),
            profile.seccomp_profile.as_deref().unwrap_or("none"),
        );
    }
    Ok(())
}

fn cmd_store_elf_shrinkwrap_action(
    context: StoreCommandContext<'_>,
    elf_path: &Path,
    store_prefix: &str,
    include_storeld: bool,
) -> Result<(), RunError> {
    let plan = crate::elf_shrinkwrap::inspect_and_plan_shrinkwrap_file(elf_path, store_prefix)?;
    let storeld = if include_storeld {
        Some(crate::elf_shrinkwrap::build_storeld_table_for_elf64(elf_path, store_prefix)?)
    } else {
        None
    };
    if context.is_json_output {
        let payload = serde_json::json!({
            "shrinkwrap": plan,
            "storeld": storeld,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing elf-shrinkwrap output: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "elf={} resolved_needed={} unresolved_needed={} runpath_dirs={} eliminated_probes={}",
            plan.elf_path.display(),
            plan.resolved_needed.len(),
            plan.unresolved_needed.len(),
            plan.runpath_dirs.len(),
            plan.eliminated_runpath_probes,
        );
        for entry in &plan.resolved_needed {
            println!("  {} -> {}", entry.original_needed, entry.resolved_store_path);
        }
        if let Some(table) = storeld {
            println!(
                "storeld schema={} libraries={} resolved_symbols={}",
                table.schema,
                table.libraries.len(),
                table.symbol_count,
            );
        }
    }
    Ok(())
}

fn cmd_store_elf_stamp_provenance_action(
    context: StoreCommandContext<'_>,
    elf_path: &Path,
    payload: Option<&str>,
    payload_file: Option<&Path>,
) -> Result<(), RunError> {
    let bytes = match (payload, payload_file) {
        (Some(inline), None) => inline.as_bytes().to_vec(),
        (None, Some(path)) => std::fs::read(path)
            .map_err(|err| RunError::Internal(format!("reading provenance payload file {}: {err}", path.display())))?,
        (None, None) => {
            return Err(RunError::Build(
                "elf-stamp-provenance requires either --payload <STRING> or --payload-file <PATH>".to_string(),
            ));
        }
        (Some(_), Some(_)) => {
            return Err(RunError::Build("--payload and --payload-file are mutually exclusive".to_string()));
        }
    };
    let report = crate::elf_shrinkwrap::stamp_elf_provenance_constant_memory(elf_path, &bytes)?;
    if context.is_json_output {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing elf-stamp-provenance report: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "stamped {} section={} payload_bytes={} note_offset={} size={}->{}",
            report.elf_path.display(),
            report.section_name,
            report.payload_bytes,
            report.note_offset,
            report.file_size_before,
            report.file_size_after,
        );
    }
    Ok(())
}

fn cmd_store_elf_read_provenance_action(context: StoreCommandContext<'_>, elf_path: &Path) -> Result<(), RunError> {
    let maybe_bytes = crate::elf_shrinkwrap::read_elf_provenance_constant_memory(elf_path)?;
    if context.is_json_output {
        let payload = match &maybe_bytes {
            Some(bytes) => serde_json::json!({
                "elf_path": elf_path,
                "section_name": crate::elf_shrinkwrap::PROVENANCE_NOTE_SECTION,
                "found": true,
                "payload_bytes": bytes.len(),
                "payload_utf8": String::from_utf8(bytes.clone()).ok(),
            }),
            None => serde_json::json!({
                "elf_path": elf_path,
                "section_name": crate::elf_shrinkwrap::PROVENANCE_NOTE_SECTION,
                "found": false,
            }),
        };
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing elf-read-provenance output: {err}")))?;
        println!("{json}");
    } else {
        match maybe_bytes {
            Some(bytes) => match String::from_utf8(bytes) {
                Ok(text) => println!("{text}"),
                Err(err) => println!("<{} raw binary bytes>", err.into_bytes().len()),
            },
            None => println!(
                "no {} section found in {}",
                crate::elf_shrinkwrap::PROVENANCE_NOTE_SECTION,
                elf_path.display()
            ),
        }
    }
    Ok(())
}

fn cmd_store_publish_user_store_sync(
    paths: &[String],
    cache_dir: &Path,
    signing_key: Option<&Path>,
    is_json_output: bool,
) -> Result<(), RunError> {
    let user_store = crate::nixpkgs_adhoc::default_user_store_dir();
    let published =
        crate::mantle_ux::publish_user_store_paths_to_cache_dir(&user_store, paths, cache_dir, signing_key)?;
    if is_json_output {
        let payload = serde_json::json!({
            "user_store": user_store,
            "cache_dir": cache_dir,
            "published_paths": published,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing publish-user-store report: {err}")))?;
        println!("{json}");
    } else {
        println!("published {published} user-store path(s) from {} to {}", user_store.display(), cache_dir.display(),);
    }
    Ok(())
}

fn resolve_foreign_receipt_pull_paths(
    explicit_paths: &[String],
    receipt_path: Option<&Path>,
    store_dir: &str,
) -> Result<Vec<String>, RunError> {
    let Some(receipt_path) = receipt_path else {
        return Ok(explicit_paths.to_vec());
    };
    if !explicit_paths.is_empty() {
        return Err(RunError::Internal(
            "foreign realization receipt cannot be combined with explicit store paths".to_string(),
        ));
    }
    let receipt_bytes = read_bounded_foreign_realization_receipt(receipt_path)?;
    let receipt: crate::foreign_realization_receipt::ForeignRealizationReceipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|error| {
            RunError::Internal(format!("parsing foreign realization receipt {}: {error}", receipt_path.display()))
        })?;
    let paths = validate_foreign_receipt_pull_paths(&receipt)?;
    for path in &paths {
        nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(path.as_bytes(), store_dir)
            .map_err(|error| {
                RunError::Internal(format!(
                    "foreign realization receipt selected root is outside {store_dir}: {path}: {error}"
                ))
            })?;
    }
    Ok(paths)
}

fn read_bounded_foreign_realization_receipt(receipt_path: &Path) -> Result<Vec<u8>, RunError> {
    let file = fs::File::open(receipt_path).map_err(|error| {
        RunError::Internal(format!("opening foreign realization receipt {}: {error}", receipt_path.display()))
    })?;
    let mut receipt_bytes = Vec::new();
    file.take(FOREIGN_REALIZATION_RECEIPT_READ_LIMIT).read_to_end(&mut receipt_bytes).map_err(|error| {
        RunError::Internal(format!("reading foreign realization receipt {}: {error}", receipt_path.display()))
    })?;
    let receipt_len = u64::try_from(receipt_bytes.len())
        .map_err(|_| RunError::Internal("foreign realization receipt byte length exceeds u64".to_string()))?;
    if receipt_len > MAX_FOREIGN_REALIZATION_RECEIPT_BYTES {
        return Err(RunError::Internal(format!(
            "foreign realization receipt exceeds {MAX_FOREIGN_REALIZATION_RECEIPT_BYTES} bytes"
        )));
    }
    Ok(receipt_bytes)
}

fn validate_foreign_receipt_pull_paths(
    receipt: &crate::foreign_realization_receipt::ForeignRealizationReceipt,
) -> Result<Vec<String>, RunError> {
    use crate::foreign_realization_receipt::FOREIGN_REALIZATION_COMPLETE_STATUS;
    use crate::foreign_realization_receipt::FOREIGN_REALIZATION_REALIZED_STATE;
    use crate::foreign_realization_receipt::FOREIGN_REALIZATION_RECEIPT_SCHEMA;
    use crate::foreign_realization_receipt::foreign_realization_receipt_digest;

    if receipt.schema != FOREIGN_REALIZATION_RECEIPT_SCHEMA {
        return Err(RunError::Internal(format!("unsupported foreign realization receipt schema: {}", receipt.schema)));
    }
    if receipt.status != FOREIGN_REALIZATION_COMPLETE_STATUS
        || receipt.strongest_state != FOREIGN_REALIZATION_REALIZED_STATE
        || receipt.failure.is_some()
    {
        return Err(RunError::Internal("foreign realization receipt is not complete".to_string()));
    }
    let expected_digest = foreign_realization_receipt_digest(receipt)
        .map_err(|error| RunError::Internal(format!("hashing foreign realization receipt: {error}")))?;
    if receipt.receipt_blake3 != expected_digest {
        return Err(RunError::Internal("foreign realization receipt digest mismatch".to_string()));
    }
    if !foreign_receipt_selected_paths_are_bound(receipt) {
        return Err(RunError::Internal(
            "foreign realization receipt selected roots are not bound to unit outputs".to_string(),
        ));
    }
    if receipt.selected_root_paths.is_empty() || receipt.selected_root_paths.len() > MAX_FOREIGN_RECEIPT_ROOT_PATHS {
        return Err(RunError::Internal(format!(
            "foreign realization receipt root count must be between 1 and {MAX_FOREIGN_RECEIPT_ROOT_PATHS}"
        )));
    }
    if receipt.selected_root_paths.len() != 1 {
        return Err(RunError::Internal(
            "store pull --closure requires exactly one selected foreign realization root".to_string(),
        ));
    }
    Ok(receipt.selected_root_paths.clone())
}

fn foreign_receipt_selected_paths_are_bound(
    receipt: &crate::foreign_realization_receipt::ForeignRealizationReceipt,
) -> bool {
    let selected_root_ids = receipt.selected_root_node_ids.iter().map(String::as_str).collect::<BTreeSet<_>>();
    if selected_root_ids.is_empty() || selected_root_ids.len() != receipt.selected_root_node_ids.len() {
        return false;
    }
    let bound_paths = receipt
        .units
        .iter()
        .filter(|unit| selected_root_ids.contains(unit.node_id.as_str()) && unit.failure.is_none())
        .flat_map(|unit| unit.outputs.iter().map(|output| output.target_path.as_str()))
        .collect::<BTreeSet<_>>();
    !bound_paths.is_empty()
        && receipt.selected_root_paths.iter().all(|selected_path| bound_paths.contains(selected_path.as_str()))
}

async fn open_store(context: StoreCommandContext<'_>) -> Result<crunch_store::StoreHandle, RunError> {
    if context.store_dir.is_empty() || !Path::new(context.store_dir).is_absolute() {
        return Err(RunError::Internal(format!(
            "logical store directory must be absolute and non-empty: {:?}",
            context.store_dir
        )));
    }
    debug_assert!(!context.store_dir.is_empty());
    debug_assert!(Path::new(context.store_dir).is_absolute());
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: context.backend,
        state_dir: context.state_dir.to_path_buf(),
        output_dir: context.output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: context.store_dir.to_string(),
        base_state_dirs: context.base_state_dirs.to_vec(),
        source_admission: context.source_admission.cloned(),
    })
    .await
    .map_err(|e| RunError::Internal(format!("opening store: {e}")))
}

async fn cmd_store_list(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    is_json_output: bool,
) -> Result<(), RunError> {
    let entries = execute_store_port(plan, StoreLeaf::List, async {
        store.list_pathinfos_with_layer().await.map_err(|error| RunError::Internal(format!("{error}")))
    })
    .await?;
    debug_assert!(entries.iter().all(|entry| !entry.value.store_path.to_string().is_empty()));
    debug_assert!(u32::try_from(entries.len()).is_ok());
    let overlay = store
        .overlay_report()
        .map_err(|error| RunError::Internal(format!("building overlay report: {error}")))?;
    classify_store_result(plan, StoreFacts::Rows {
        rows: entries.len(),
        invalid_rows: entries.iter().filter(|entry| entry.value.store_path.name().is_empty()).count(),
    })?;
    if is_json_output {
        let paths = entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "store_path": entry.value.store_path.to_string(),
                    "layer": entry.layer,
                    "shadows": entry.shadows,
                    "deriver": entry.value.deriver.as_ref().map(ToString::to_string),
                    "nar_size": entry.value.nar_size,
                })
            })
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": "mantle-store-list-v2",
                "overlay": overlay,
                "paths": paths,
            }))
            .map_err(|error| RunError::Internal(format!("serializing store list: {error}")))?
        );
        return Ok(());
    }
    print_overlay_summary(overlay.as_ref());
    if entries.is_empty() {
        eprintln!("No paths in the composed store.");
    } else {
        for entry in &entries {
            let deriver =
                entry.value.deriver.as_ref().map_or_else(|| "-".to_string(), |value| value.name().to_string());
            println!(
                "{}  layer={}  deriver={}  nar_size={}  shadows={:?}",
                entry.value.store_path, entry.layer, deriver, entry.value.nar_size, entry.shadows
            );
        }
        eprintln!("{} path(s)", entries.len());
    }
    Ok(())
}

/// Parse and gate one exact logical store path against the view without any
/// store access. A malformed, outside or non-exact path yields only the constant
/// refusal, identically for existing and absent paths.
// r[impl mantle.authority_attenuation.attenuated_store_view]
fn gate_restricted_info_path(
    path: &str,
    store_dir: &str,
    view: &std::sync::Arc<dyn crunch_store::LogicalPathView>,
) -> Result<nix_compat::store_path::StorePath<String>, RunError> {
    let denied = || RunError::Internal(crunch_store::RESTRICTED_VIEW_DENIED.to_string());
    if path.len() > crunch_store::MAX_LOGICAL_PATH_BYTES {
        return Err(denied());
    }
    let parsed = nix_compat::store_path::StorePath::from_absolute_path_with_prefix(path.as_bytes(), store_dir)
        .map_err(|_| denied())?;
    let logical = parsed.to_absolute_path_with_prefix(store_dir);
    if logical != path || !view.admits(&logical) {
        return Err(denied());
    }
    debug_assert!(logical.starts_with('/'));
    Ok(parsed)
}

/// Exact lookup of one logical store path through a restricted view. The path is
/// gated before any PathInfo read; a malformed or outside path yields only the
/// constant refusal. Returns the matching basename used by the printer.
// r[impl mantle.authority_attenuation.attenuated_store_view]
async fn restricted_info_entries(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    path: &str,
    view: &std::sync::Arc<dyn crunch_store::LogicalPathView>,
) -> Result<(Vec<crunch_store::layer::Layered<snix_store::path_info::PathInfo>>, String), RunError> {
    let parsed = gate_restricted_info_path(path, store.store_dir(), view)?;
    let lookup = crunch_store::RestrictedOutputLookup::new(store.output_lookup(), std::sync::Arc::clone(view));
    let found = execute_store_port(plan, StoreLeaf::Info, async {
        lookup.find_with_layer(&parsed).await.map_err(|error| RunError::Internal(format!("{error}")))
    })
    .await?;
    let entries: Vec<_> = found.into_iter().collect();
    debug_assert!(entries.len() <= 1);
    debug_assert!(entries.iter().all(|entry| entry.value.store_path == parsed));
    Ok((entries, parsed.to_string()))
}

fn build_store_info_closure_options(
    store: &crunch_store::StoreHandle,
    base_state_dirs: &[PathBuf],
) -> Result<crunch_store::RuntimeClosureQueryOptions, RunError> {
    assert!(!store.store_dir().is_empty());
    debug_assert!(!store.state_dir().as_os_str().is_empty());
    let options = crunch_store::RuntimeClosureQueryOptions::for_store(store)
        .and_then(|opts| opts.with_base_state_dirs(base_state_dirs))
        .map_err(|error| RunError::Internal(format!("configuring runtime closure query: {error}")))?;
    if store.backend() == crunch_store::StoreBackend::Casita {
        return Ok(options);
    }
    let Some(configured_keys) = load_configured_trusted_public_keys(None, store.state_dir())? else {
        return Ok(options);
    };
    Ok(options.with_trusted_public_keys(&configured_keys))
}

struct StoreInfoSingleEntry {
    details: Vec<crunch_store::layer::Layered<snix_store::path_info::PathInfo>>,
    runtime_closure: Option<crunch_store::RuntimeClosureExplanation>,
}

struct StoreInfoSingleReport {
    backend: crunch_store::StoreBackend,
    store_dir: String,
    overlay: Option<crunch_store::StoreOverlayReport>,
    interests: Vec<crunch_store::GcPathInterests>,
    entry: StoreInfoSingleEntry,
}

enum StoreInfoBatchOutcome {
    Ok(Box<StoreInfoSingleEntry>),
    NotFound(String),
    Error(String),
}

struct StoreInfoBatchEntry {
    query: String,
    outcome: StoreInfoBatchOutcome,
}

struct StoreInfoBatchReport {
    backend: crunch_store::StoreBackend,
    store_dir: String,
    overlay: Option<crunch_store::StoreOverlayReport>,
    interests: Vec<crunch_store::GcPathInterests>,
    results: Vec<StoreInfoBatchEntry>,
}

struct StoreInfoEntryIndex<'a> {
    entries: &'a [crunch_store::layer::Layered<snix_store::path_info::PathInfo>],
    basenames: Vec<String>,
    by_store_path: std::collections::HashMap<String, usize>,
}

impl<'a> StoreInfoEntryIndex<'a> {
    fn new(entries: &'a [crunch_store::layer::Layered<snix_store::path_info::PathInfo>]) -> Self {
        let mut basenames = Vec::with_capacity(entries.len());
        let mut by_store_path = std::collections::HashMap::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let basename = entry.value.store_path.to_string();
            by_store_path.insert(basename.clone(), index);
            basenames.push(basename);
        }
        debug_assert_eq!(basenames.len(), entries.len());
        debug_assert!(by_store_path.len() <= entries.len());
        Self {
            entries,
            basenames,
            by_store_path,
        }
    }

    fn match_indices(&self, query: &str, store_dir: &str) -> (Vec<usize>, String) {
        debug_assert!(!query.is_empty());
        debug_assert!(!store_dir.is_empty());
        if let Ok(parsed) =
            nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(query.as_bytes(), store_dir)
            && parsed.to_absolute_path_with_prefix(store_dir) == query
        {
            let key = parsed.to_string();
            let matched = self.by_store_path.get(&key).copied().into_iter().collect();
            return (matched, key);
        }
        let matched = self
            .basenames
            .iter()
            .enumerate()
            .filter(|(_, basename)| basename.contains(query))
            .map(|(index, _)| index)
            .collect();
        (matched, query.to_string())
    }

    fn match_entries(
        &self,
        query: &str,
        store_dir: &str,
    ) -> (Vec<crunch_store::layer::Layered<snix_store::path_info::PathInfo>>, String) {
        let (indices, key) = self.match_indices(query, store_dir);
        let matched = indices.into_iter().map(|index| self.entries[index].clone()).collect();
        (matched, key)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct StoreInfoClosureMembers {
    schema: &'static str,
    store_path: String,
    completeness: &'static str,
    unknown_reference_member_count: u32,
    members: Vec<String>,
}

enum StoreInfoClosureMembersOutcome {
    Ok(StoreInfoClosureMembers),
    NotFound(String),
    Error(String),
}

struct StoreInfoClosureMembersBatchEntry {
    query: String,
    outcome: StoreInfoClosureMembersOutcome,
}

struct StoreInfoClosureMembersBatchReport {
    results: Vec<StoreInfoClosureMembersBatchEntry>,
}

#[derive(Serialize)]
struct StoreInfoClosureMembersBatchJson<'a> {
    schema: &'static str,
    results: Vec<StoreInfoClosureMembersBatchEntryJson<'a>>,
}

#[derive(Serialize)]
struct StoreInfoClosureMembersBatchEntryJson<'a> {
    query: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    info: Option<&'a StoreInfoClosureMembers>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

struct StoreInfoClosureGraph<'a> {
    entries: &'a [crunch_store::layer::Layered<snix_store::path_info::PathInfo>],
    by_store_path: std::collections::HashMap<&'a nix_compat::store_path::StorePath<String>, usize>,
    logical_paths: Vec<Option<String>>,
    store_dir: &'a str,
}

impl<'a> StoreInfoClosureGraph<'a> {
    fn new(entries: &'a [crunch_store::layer::Layered<snix_store::path_info::PathInfo>], store_dir: &'a str) -> Self {
        assert!(!store_dir.is_empty());
        assert!(store_dir.starts_with('/'));
        let mut by_store_path = std::collections::HashMap::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            by_store_path.insert(&entry.value.store_path, index);
        }
        debug_assert!(by_store_path.len() <= entries.len());
        Self {
            entries,
            by_store_path,
            logical_paths: vec![None; entries.len()],
            store_dir,
        }
    }

    fn logical_path(&mut self, index: usize) -> &str {
        assert!(index < self.entries.len());
        let store_dir = self.store_dir;
        let entry = &self.entries[index];
        let slot = &mut self.logical_paths[index];
        let path = slot.get_or_insert_with(|| entry.value.store_path.to_absolute_path_with_prefix(store_dir));
        debug_assert!(path.starts_with(store_dir));
        path.as_str()
    }

    fn traverse_root(&mut self, root_index: usize) -> Result<StoreInfoClosureMembers, String> {
        assert!(root_index < self.entries.len());
        debug_assert!(!self.store_dir.is_empty());
        let (visited_indices, unknown_reference_member_count) = self.walk_closure_indices(root_index)?;
        let mut members = Vec::with_capacity(visited_indices.len());
        for index in visited_indices {
            members.push(self.logical_path(index).to_string());
        }
        members.sort();
        members.dedup();
        let store_path = self.logical_path(root_index).to_string();
        let completeness = if unknown_reference_member_count == 0 {
            "complete"
        } else {
            "incomplete"
        };
        debug_assert!(!members.is_empty());
        debug_assert!(members.binary_search(&store_path).is_ok());
        Ok(StoreInfoClosureMembers {
            schema: STORE_INFO_MEMBERS_SCHEMA,
            store_path,
            completeness,
            unknown_reference_member_count,
            members,
        })
    }

    fn walk_closure_indices(&self, root_index: usize) -> Result<(Vec<usize>, u32), String> {
        assert!(root_index < self.entries.len());
        let max_nodes_usize = usize::try_from(MAX_CLOSURE_MEMBERS_NODES_COUNT)
            .map_err(|_| "closure node limit exceeds platform usize".to_string())?;
        let mut visited = std::collections::HashSet::with_capacity(64);
        let mut missing_refs = std::collections::HashSet::new();
        let mut queue = std::collections::VecDeque::with_capacity(64);
        let mut visited_order = Vec::with_capacity(64);
        visited.insert(root_index);
        queue.push_back((root_index, 0_u32));

        let mut examined_edges_count: u32 = 0;
        let max_steps = MAX_CLOSURE_MEMBERS_NODES_COUNT.saturating_add(1);
        for _step in 0..max_steps {
            let Some((current_index, depth_count)) = queue.pop_front() else {
                break;
            };
            visited_order.push(current_index);
            let references = &self.entries[current_index].value.references;
            if !references.is_empty() && depth_count >= MAX_CLOSURE_MEMBERS_DEPTH_COUNT {
                return Err(format!("closure traversal exceeded maximum depth {MAX_CLOSURE_MEMBERS_DEPTH_COUNT}"));
            }
            let next_depth = depth_count.saturating_add(1);
            for reference in references {
                if examined_edges_count >= MAX_CLOSURE_MEMBERS_EDGES_COUNT {
                    return Err(format!(
                        "closure traversal exceeded maximum edge count {MAX_CLOSURE_MEMBERS_EDGES_COUNT}"
                    ));
                }
                examined_edges_count = examined_edges_count.saturating_add(1);
                if let Some(&target_index) = self.by_store_path.get(reference) {
                    if visited.insert(target_index) {
                        if visited.len() > max_nodes_usize {
                            return Err(format!(
                                "closure traversal exceeded maximum node count {MAX_CLOSURE_MEMBERS_NODES_COUNT}"
                            ));
                        }
                        queue.push_back((target_index, next_depth));
                    }
                } else {
                    missing_refs.insert(reference);
                }
            }
        }
        if !queue.is_empty() {
            return Err(format!("closure traversal exceeded maximum node count {MAX_CLOSURE_MEMBERS_NODES_COUNT}"));
        }
        let unknown_count = u32::try_from(missing_refs.len())
            .map_err(|_| "unknown reference count exceeds u32 capacity".to_string())?;
        debug_assert!(!visited_order.is_empty());
        Ok((visited_order, unknown_count))
    }
}

fn validate_store_info_paths(paths: &[String]) -> Result<(), RunError> {
    if paths.is_empty() {
        return Err(RunError::Internal("store info requires at least one path".to_string()));
    }
    if paths.len() > MAX_STORE_INFO_BATCH_PATHS {
        return Err(RunError::Internal(format!(
            "store info batch path count {} exceeds maximum {MAX_STORE_INFO_BATCH_PATHS}",
            paths.len()
        )));
    }
    debug_assert!(!paths.is_empty());
    debug_assert!(paths.len() <= MAX_STORE_INFO_BATCH_PATHS);
    Ok(())
}

async fn cmd_store_info_action(
    is_batch: bool,
    is_closure_members_only: bool,
    paths: &[String],
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    validate_store_info_paths(paths)?;
    let is_batch_mode = is_batch || paths.len() > 1;
    debug_assert!(is_batch_mode || paths.len() == 1);
    debug_assert!(!paths.is_empty());
    if is_closure_members_only {
        if context.view.is_some() {
            return Err(RunError::Internal(crunch_store::RESTRICTED_VIEW_DENIED.to_string()));
        }
        if !is_batch_mode {
            let report = collect_store_info_closure_members_single(&paths[0], context).await?;
            return render_store_info_closure_members_single(&report, context.is_json_output);
        }
        let report = collect_store_info_closure_members_batch(paths, context).await?;
        return render_store_info_closure_members_batch(&report, context.is_json_output);
    }
    if !is_batch_mode {
        let path = &paths[0];
        // A restricted view gates the exact path BEFORE the backend opens, so
        // a refused path causes no store startup effect.
        if let Some(view) = context.view {
            gate_restricted_info_path(path, context.store_dir, view)?;
        }
        let store = open_store(context).await?;
        let report =
            collect_store_info_single(&store, context.plan.operation, path, context.view, context.base_state_dirs)
                .await?;
        return render_store_info_single(&report, context.is_json_output);
    }
    let report = collect_store_info_batch(paths, context).await?;
    render_store_info_batch(&report, context.is_json_output)
}

async fn collect_store_info_closure_members_single(
    path: &str,
    context: StoreCommandContext<'_>,
) -> Result<StoreInfoClosureMembers, RunError> {
    if context.view.is_some() {
        return Err(RunError::Internal(crunch_store::RESTRICTED_VIEW_DENIED.to_string()));
    }
    if path.is_empty() {
        return Err(RunError::Internal("store info path filter must not be empty".to_string()));
    }
    let store = open_store(context).await?;
    let entries = execute_store_port(context.plan.operation, StoreLeaf::Info, async {
        store.list_pathinfos_with_layer().await.map_err(|error| RunError::Internal(format!("{error}")))
    })
    .await?;
    let index = StoreInfoEntryIndex::new(&entries);
    let (indices, match_filter) = index.match_indices(path, store.store_dir());
    if indices.is_empty() {
        return Err(RunError::Internal(format!("no PathInfo matching '{match_filter}'")));
    }
    if indices.len() > 1 {
        return Err(RunError::Internal(format!("ambiguous PathInfo query '{path}' matched {} entries", indices.len())));
    }
    let mut graph = StoreInfoClosureGraph::new(&entries, store.store_dir());
    let info = graph.traverse_root(indices[0]).map_err(RunError::Internal)?;
    debug_assert!(!info.store_path.is_empty());
    debug_assert!(!info.members.is_empty());
    classify_store_result(context.plan.operation, StoreFacts::Rows {
        rows: 1,
        invalid_rows: usize::from(info.members.is_empty()),
    })?;
    Ok(info)
}

async fn collect_store_info_closure_members_batch(
    paths: &[String],
    context: StoreCommandContext<'_>,
) -> Result<StoreInfoClosureMembersBatchReport, RunError> {
    validate_store_info_paths(paths)?;
    if context.view.is_some() {
        return Err(RunError::Internal(crunch_store::RESTRICTED_VIEW_DENIED.to_string()));
    }
    let store = open_store(context).await?;
    let entries = execute_store_port(context.plan.operation, StoreLeaf::Info, async {
        store.list_pathinfos_with_layer().await.map_err(|error| RunError::Internal(format!("{error}")))
    })
    .await?;
    let index = StoreInfoEntryIndex::new(&entries);
    let mut graph = StoreInfoClosureGraph::new(&entries, store.store_dir());
    let mut results = Vec::with_capacity(paths.len());
    for query in paths {
        let outcome = resolve_closure_members_batch_entry(&index, &mut graph, store.store_dir(), query);
        results.push(StoreInfoClosureMembersBatchEntry {
            query: query.clone(),
            outcome,
        });
    }
    debug_assert_eq!(results.len(), paths.len());
    debug_assert!(u32::try_from(results.len()).is_ok());
    let invalid_rows = results
        .iter()
        .filter(|entry| match &entry.outcome {
            StoreInfoClosureMembersOutcome::Ok(info) => info.members.is_empty() || info.store_path.is_empty(),
            StoreInfoClosureMembersOutcome::NotFound(error) | StoreInfoClosureMembersOutcome::Error(error) => {
                error.is_empty()
            }
        })
        .count();
    classify_store_result(context.plan.operation, StoreFacts::Rows {
        rows: results.len(),
        invalid_rows,
    })?;
    Ok(StoreInfoClosureMembersBatchReport { results })
}

fn resolve_closure_members_batch_entry(
    index: &StoreInfoEntryIndex<'_>,
    graph: &mut StoreInfoClosureGraph<'_>,
    store_dir: &str,
    query: &str,
) -> StoreInfoClosureMembersOutcome {
    assert!(!store_dir.is_empty());
    if query.is_empty() {
        return StoreInfoClosureMembersOutcome::Error("store info path filter must not be empty".to_string());
    }
    let (indices, _) = index.match_indices(query, store_dir);
    debug_assert!(u32::try_from(indices.len()).is_ok());
    if indices.is_empty() {
        return StoreInfoClosureMembersOutcome::NotFound(format!("no PathInfo matching '{query}'"));
    }
    if indices.len() > 1 {
        return StoreInfoClosureMembersOutcome::Error(format!(
            "ambiguous PathInfo query '{query}' matched {} entries",
            indices.len()
        ));
    }
    match graph.traverse_root(indices[0]) {
        Ok(info) => StoreInfoClosureMembersOutcome::Ok(info),
        Err(error) => StoreInfoClosureMembersOutcome::Error(error),
    }
}

fn build_closure_members_batch_json<'a>(
    report: &'a StoreInfoClosureMembersBatchReport,
) -> StoreInfoClosureMembersBatchJson<'a> {
    assert!(!report.results.is_empty());
    assert!(report.results.len() <= MAX_STORE_INFO_BATCH_PATHS);
    let results = report
        .results
        .iter()
        .map(|item| match &item.outcome {
            StoreInfoClosureMembersOutcome::Ok(info) => StoreInfoClosureMembersBatchEntryJson {
                query: item.query.as_str(),
                status: "ok",
                info: Some(info),
                error: None,
            },
            StoreInfoClosureMembersOutcome::NotFound(error) => StoreInfoClosureMembersBatchEntryJson {
                query: item.query.as_str(),
                status: "not_found",
                info: None,
                error: Some(error.as_str()),
            },
            StoreInfoClosureMembersOutcome::Error(error) => StoreInfoClosureMembersBatchEntryJson {
                query: item.query.as_str(),
                status: "error",
                info: None,
                error: Some(error.as_str()),
            },
        })
        .collect();
    StoreInfoClosureMembersBatchJson {
        schema: STORE_INFO_BATCH_SCHEMA,
        results,
    }
}

fn render_store_info_closure_members_single(
    info: &StoreInfoClosureMembers,
    is_json_output: bool,
) -> Result<(), RunError> {
    assert!(!info.store_path.is_empty());
    assert!(!info.members.is_empty());
    if is_json_output {
        let encoded = serde_json::to_string(info)
            .map_err(|error| RunError::Internal(format!("serializing store info closure members: {error}")))?;
        println!("{encoded}");
        return Ok(());
    }
    print_store_info_closure_members(info);
    Ok(())
}

fn render_store_info_closure_members_batch(
    report: &StoreInfoClosureMembersBatchReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    assert!(!report.results.is_empty());
    assert!(report.results.len() <= MAX_STORE_INFO_BATCH_PATHS);
    if is_json_output {
        let payload = build_closure_members_batch_json(report);
        let encoded = serde_json::to_string(&payload)
            .map_err(|error| RunError::Internal(format!("serializing store info closure members batch: {error}")))?;
        println!("{encoded}");
        return Ok(());
    }
    for item in &report.results {
        match &item.outcome {
            StoreInfoClosureMembersOutcome::Ok(info) => {
                println!("--- query: {} (status=ok) ---", item.query);
                print_store_info_closure_members(info);
            }
            StoreInfoClosureMembersOutcome::NotFound(error) => {
                println!("--- query: {} (status=not_found) ---", item.query);
                println!("error:      {error}");
            }
            StoreInfoClosureMembersOutcome::Error(error) => {
                println!("--- query: {} (status=error) ---", item.query);
                println!("error:      {error}");
            }
        }
    }
    Ok(())
}

fn print_store_info_closure_members(info: &StoreInfoClosureMembers) {
    assert!(!info.store_path.is_empty());
    assert!(!info.members.is_empty());
    println!("store_path:   {}", info.store_path);
    println!("completeness: {}", info.completeness);
    println!("unknown_reference_member_count: {}", info.unknown_reference_member_count);
    println!("members ({}):", info.members.len());
    for member in &info.members {
        println!("  {member}");
    }
}

async fn collect_store_info_single(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    path: &str,
    view: Option<&std::sync::Arc<dyn crunch_store::LogicalPathView>>,
    base_state_dirs: &[std::path::PathBuf],
) -> Result<StoreInfoSingleReport, RunError> {
    if path.is_empty() {
        return Err(RunError::Internal("store info path filter must not be empty".to_string()));
    }
    let (details, match_filter) = if let Some(view) = view {
        let (entries, filter) = restricted_info_entries(store, plan, path, view).await?;
        let filtered: Vec<_> =
            entries.into_iter().filter(|entry| entry.value.store_path.to_string().contains(&filter)).collect();
        (filtered, filter)
    } else {
        let entries = execute_store_port(plan, StoreLeaf::Info, async {
            store.list_pathinfos_with_layer().await.map_err(|error| RunError::Internal(format!("{error}")))
        })
        .await?;
        let index = StoreInfoEntryIndex::new(&entries);
        index.match_entries(path, store.store_dir())
    };
    if details.is_empty() {
        return Err(RunError::Internal(format!("no PathInfo matching '{match_filter}'")));
    }
    debug_assert!(u32::try_from(details.len()).is_ok());
    // Overlay composition and retention interests describe paths and state beyond
    // one exact path, so a restricted view reads neither.
    let (overlay, interests, runtime_closure) = if view.is_some() {
        (None, Vec::new(), None)
    } else {
        let overlay = store
            .overlay_report()
            .map_err(|error| RunError::Internal(format!("building overlay report: {error}")))?;
        let interests = crunch_store::list_interest_reports(store.state_dir())
            .map_err(|error| RunError::Internal(format!("listing retention interests: {error}")))?;
        let runtime_closure = if details.len() == 1 {
            let options = build_store_info_closure_options(store, base_state_dirs)?;
            let explanation =
                crunch_store::store_runtime_closure(store, &[details[0].value.store_path.clone()], options)
                    .await
                    .map_err(|error| RunError::Internal(format!("explaining runtime closure: {error}")))?;
            Some(explanation)
        } else {
            None
        };
        (overlay, interests, runtime_closure)
    };
    classify_store_result(plan, StoreFacts::Rows {
        rows: details.len(),
        invalid_rows: details
            .iter()
            .filter(|entry| !entry.value.store_path.to_string().contains(&match_filter))
            .count(),
    })?;
    Ok(StoreInfoSingleReport {
        backend: store.backend(),
        store_dir: store.store_dir().to_string(),
        overlay,
        interests,
        entry: StoreInfoSingleEntry {
            details,
            runtime_closure,
        },
    })
}

async fn collect_store_info_batch(
    paths: &[String],
    context: StoreCommandContext<'_>,
) -> Result<StoreInfoBatchReport, RunError> {
    validate_store_info_paths(paths)?;
    let report = if let Some(view) = context.view {
        collect_restricted_store_info_batch(paths, context, view).await?
    } else {
        collect_unrestricted_store_info_batch(paths, context).await?
    };
    debug_assert_eq!(report.results.len(), paths.len());
    debug_assert!(u32::try_from(report.results.len()).is_ok());
    let invalid_rows = report
        .results
        .iter()
        .filter(|entry| match &entry.outcome {
            StoreInfoBatchOutcome::Ok(single) => single.details.is_empty(),
            StoreInfoBatchOutcome::NotFound(error) | StoreInfoBatchOutcome::Error(error) => error.is_empty(),
        })
        .count();
    classify_store_result(context.plan.operation, StoreFacts::Rows {
        rows: report.results.len(),
        invalid_rows,
    })?;
    Ok(report)
}

// r[impl mantle.authority_attenuation.attenuated_store_view]
async fn collect_restricted_store_info_batch(
    paths: &[String],
    context: StoreCommandContext<'_>,
    view: &std::sync::Arc<dyn crunch_store::LogicalPathView>,
) -> Result<StoreInfoBatchReport, RunError> {
    validate_store_info_paths(paths)?;
    let mut gated = Vec::with_capacity(paths.len());
    let mut admitted_count: usize = 0;
    for query in paths {
        match gate_restricted_info_path(query, context.store_dir, view) {
            Ok(parsed) => {
                admitted_count = admitted_count.saturating_add(1);
                gated.push(Ok(parsed));
            }
            Err(_) => {
                gated.push(Err(crunch_store::RESTRICTED_VIEW_DENIED.to_string()));
            }
        }
    }
    if admitted_count == 0 {
        let results = paths
            .iter()
            .zip(gated)
            .map(|(query, gate)| StoreInfoBatchEntry {
                query: query.clone(),
                outcome: StoreInfoBatchOutcome::Error(
                    gate.err().unwrap_or_else(|| crunch_store::RESTRICTED_VIEW_DENIED.to_string()),
                ),
            })
            .collect();
        return Ok(StoreInfoBatchReport {
            backend: context.backend,
            store_dir: context.store_dir.to_string(),
            overlay: None,
            interests: Vec::new(),
            results,
        });
    }
    let store = open_store(context).await?;
    let lookup = crunch_store::RestrictedOutputLookup::new(store.output_lookup(), std::sync::Arc::clone(view));
    let results = execute_store_port(context.plan.operation, StoreLeaf::Info, async {
        let mut results = Vec::with_capacity(paths.len());
        for (query, gate) in paths.iter().zip(gated) {
            let outcome = match gate {
                Err(denied) => StoreInfoBatchOutcome::Error(denied),
                Ok(parsed) => match lookup.find_with_layer(&parsed).await {
                    Ok(Some(entry)) => StoreInfoBatchOutcome::Ok(Box::new(StoreInfoSingleEntry {
                        details: vec![entry],
                        runtime_closure: None,
                    })),
                    Ok(None) => StoreInfoBatchOutcome::NotFound(format!("no PathInfo matching '{parsed}'")),
                    Err(error) => return Err(RunError::Internal(format!("{error}"))),
                },
            };
            results.push(StoreInfoBatchEntry {
                query: query.clone(),
                outcome,
            });
        }
        Ok(results)
    })
    .await?;
    debug_assert_eq!(results.len(), paths.len());
    Ok(StoreInfoBatchReport {
        backend: store.backend(),
        store_dir: store.store_dir().to_string(),
        overlay: None,
        interests: Vec::new(),
        results,
    })
}

async fn collect_unrestricted_store_info_batch(
    paths: &[String],
    context: StoreCommandContext<'_>,
) -> Result<StoreInfoBatchReport, RunError> {
    validate_store_info_paths(paths)?;
    let store = open_store(context).await?;
    let entries = execute_store_port(context.plan.operation, StoreLeaf::Info, async {
        store.list_pathinfos_with_layer().await.map_err(|error| RunError::Internal(format!("{error}")))
    })
    .await?;
    let overlay = store
        .overlay_report()
        .map_err(|error| RunError::Internal(format!("building overlay report: {error}")))?;
    let interests = crunch_store::list_interest_reports(store.state_dir())
        .map_err(|error| RunError::Internal(format!("listing retention interests: {error}")))?;
    let closure_options = build_store_info_closure_options(&store, context.base_state_dirs)?;
    let index = StoreInfoEntryIndex::new(&entries);
    let mut results = Vec::with_capacity(paths.len());
    for query in paths {
        let outcome = resolve_unrestricted_batch_entry(&store, &index, &closure_options, query).await;
        results.push(StoreInfoBatchEntry {
            query: query.clone(),
            outcome,
        });
    }
    debug_assert_eq!(results.len(), paths.len());
    Ok(StoreInfoBatchReport {
        backend: store.backend(),
        store_dir: store.store_dir().to_string(),
        overlay,
        interests,
        results,
    })
}

async fn resolve_unrestricted_batch_entry(
    store: &crunch_store::StoreHandle,
    index: &StoreInfoEntryIndex<'_>,
    closure_options: &crunch_store::RuntimeClosureQueryOptions,
    query: &str,
) -> StoreInfoBatchOutcome {
    if query.is_empty() {
        return StoreInfoBatchOutcome::Error("store info path filter must not be empty".to_string());
    }
    let (details, _) = index.match_entries(query, store.store_dir());
    if details.is_empty() {
        return StoreInfoBatchOutcome::NotFound(format!("no PathInfo matching '{query}'"));
    }
    debug_assert!(u32::try_from(details.len()).is_ok());
    let runtime_closure = if details.len() == 1 {
        match crunch_store::store_runtime_closure(
            store,
            &[details[0].value.store_path.clone()],
            closure_options.clone(),
        )
        .await
        {
            Ok(explanation) => Some(explanation),
            Err(error) => {
                return StoreInfoBatchOutcome::Error(format!("explaining runtime closure: {error}"));
            }
        }
    } else {
        None
    };
    StoreInfoBatchOutcome::Ok(Box::new(StoreInfoSingleEntry {
        details,
        runtime_closure,
    }))
}

fn store_info_entry_to_json(
    backend: crunch_store::StoreBackend,
    store_dir: &str,
    overlay: Option<&crunch_store::StoreOverlayReport>,
    interests: &[crunch_store::GcPathInterests],
    entry: &StoreInfoSingleEntry,
) -> serde_json::Value {
    debug_assert!(!store_dir.is_empty());
    debug_assert!(!entry.details.is_empty());
    let paths = entry
        .details
        .iter()
        .map(|detail| {
            let path_info = &detail.value;
            let logical_path = path_info.store_path.to_absolute_path_with_prefix(store_dir);
            let retention_interests = interests.iter().find(|item| item.logical_path == logical_path);
            serde_json::json!({
                "store_path": path_info.store_path.to_string(),
                "layer": detail.layer,
                "shadows": detail.shadows,
                "nar_size": path_info.nar_size,
                "nar_sha256": data_encoding::HEXLOWER.encode(path_info.nar_sha256.as_ref()),
                "deriver": path_info.deriver.as_ref().map(ToString::to_string),
                "references": path_info.references.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "signatures": path_info.signatures.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "ca": path_info.ca.as_ref().map(|value| format!("{value:?}")),
                "node": format!("{:?}", path_info.node),
                "retention_interests": retention_interests,
            })
        })
        .collect::<Vec<_>>();
    let runtime_closure_json = entry.runtime_closure.as_ref().map(runtime_closure_to_json);
    serde_json::json!({
        "schema": STORE_INFO_SCHEMA,
        "backend": backend.as_str(),
        "backend_capabilities": backend.profile(),
        "overlay": overlay,
        "paths": paths,
        "runtime_closure": runtime_closure_json,
    })
}

fn store_info_single_to_json(report: &StoreInfoSingleReport) -> serde_json::Value {
    debug_assert!(!report.store_dir.is_empty());
    debug_assert!(!report.entry.details.is_empty());
    store_info_entry_to_json(
        report.backend,
        &report.store_dir,
        report.overlay.as_ref(),
        &report.interests,
        &report.entry,
    )
}

fn store_info_batch_to_json(report: &StoreInfoBatchReport) -> serde_json::Value {
    debug_assert!(!report.results.is_empty());
    debug_assert!(report.results.len() <= MAX_STORE_INFO_BATCH_PATHS);
    let results: Vec<serde_json::Value> = report
        .results
        .iter()
        .map(|item| match &item.outcome {
            StoreInfoBatchOutcome::Ok(entry) => serde_json::json!({
                "query": item.query,
                "status": "ok",
                "info": store_info_entry_to_json(
                    report.backend,
                    &report.store_dir,
                    report.overlay.as_ref(),
                    &report.interests,
                    entry,
                ),
            }),
            StoreInfoBatchOutcome::NotFound(error) => serde_json::json!({
                "query": item.query,
                "status": "not_found",
                "error": error,
            }),
            StoreInfoBatchOutcome::Error(error) => serde_json::json!({
                "query": item.query,
                "status": "error",
                "error": error,
            }),
        })
        .collect();
    serde_json::json!({
        "schema": STORE_INFO_BATCH_SCHEMA,
        "results": results,
    })
}

fn render_store_info_single(report: &StoreInfoSingleReport, is_json_output: bool) -> Result<(), RunError> {
    if is_json_output {
        let value = store_info_single_to_json(report);
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|error| RunError::Internal(format!("serializing store info: {error}")))?
        );
        return Ok(());
    }
    print_store_info_header(report.backend, report.overlay.as_ref());
    print_store_info_entry(&report.store_dir, &report.interests, &report.entry);
    Ok(())
}

fn render_store_info_batch(report: &StoreInfoBatchReport, is_json_output: bool) -> Result<(), RunError> {
    if is_json_output {
        let value = store_info_batch_to_json(report);
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|error| RunError::Internal(format!("serializing store info batch: {error}")))?
        );
        return Ok(());
    }
    print_store_info_header(report.backend, report.overlay.as_ref());
    for item in &report.results {
        match &item.outcome {
            StoreInfoBatchOutcome::Ok(entry) => {
                println!("--- query: {} (status=ok) ---", item.query);
                print_store_info_entry(&report.store_dir, &report.interests, entry);
            }
            StoreInfoBatchOutcome::NotFound(error) => {
                println!("--- query: {} (status=not_found) ---", item.query);
                println!("error:      {error}");
            }
            StoreInfoBatchOutcome::Error(error) => {
                println!("--- query: {} (status=error) ---", item.query);
                println!("error:      {error}");
            }
        }
    }
    Ok(())
}

fn print_store_info_header(backend: crunch_store::StoreBackend, overlay: Option<&crunch_store::StoreOverlayReport>) {
    print_overlay_summary(overlay);
    let profile = backend.profile();
    println!("backend:    {}", backend.as_str());
    println!("capabilities:");
    for capability in profile.core {
        println!("  {capability}");
    }
    println!("  overlay-composition: {}", profile.overlay_composition);
    println!("  atomic-batch-import: {}", profile.atomic_batch_import);
    println!("  rust-unit-cache: {}", profile.rust_unit_cache);
    println!("  unsigned-admission: {}", profile.unsigned_admission);
    match profile.max_root_changes {
        Some(bound) => println!("  max-root-changes: {bound}"),
        None => println!("  max-root-changes: unbounded-by-backend"),
    }
}

fn print_store_info_entry(store_dir: &str, interests: &[crunch_store::GcPathInterests], entry: &StoreInfoSingleEntry) {
    debug_assert!(!store_dir.is_empty());
    debug_assert!(!entry.details.is_empty());
    for detail in &entry.details {
        let path_info = &detail.value;
        println!("store_path: {}", path_info.store_path);
        println!("layer:      {}", detail.layer);
        println!("shadows:    {:?}", detail.shadows);
        println!("nar_size:   {}", path_info.nar_size);
        println!("nar_sha256: {}", data_encoding::HEXLOWER.encode(path_info.nar_sha256.as_ref()));
        if let Some(deriver) = path_info.deriver.as_ref() {
            println!("deriver:    {deriver}");
        }
        if !path_info.references.is_empty() {
            println!("references:");
            for reference in &path_info.references {
                println!("  {reference}");
            }
        }
        if let Some(ca) = path_info.ca.as_ref() {
            println!("ca:         {ca:?}");
        }
        if path_info.signatures.is_empty() {
            println!("signatures: (none)");
        } else {
            println!("signatures:");
            for signature in &path_info.signatures {
                println!("  {signature}");
            }
        }
        println!("node:       {:?}", path_info.node);
        let logical_path = path_info.store_path.to_absolute_path_with_prefix(store_dir);
        if let Some(path_interests) = interests.iter().find(|item| item.logical_path == logical_path) {
            println!("retention_record_count: {}", path_interests.record_count);
            println!("retention_legacy_unmanaged: {}", path_interests.legacy_unmanaged);
            for fact in &path_interests.interests {
                println!(
                    "  retention owner={} reason={} identity={}",
                    fact.owner,
                    fact.reason,
                    fact.record_id.as_deref().unwrap_or("-")
                );
            }
        }
    }
    if let Some(closure) = entry.runtime_closure.as_ref() {
        print_runtime_closure_summary(closure);
    }
}

fn print_runtime_closure_summary(closure: &crunch_store::RuntimeClosureExplanation) {
    assert!(!closure.roots.is_empty());
    assert!(!closure.snapshot_blake3.is_empty());
    println!(
        "runtime_closure: root={} snapshot={} completeness={} complete_size_total={} observed_known_nar_bytes={} members={} has_cycle={}",
        closure.roots[0],
        closure.snapshot_blake3,
        closure.completeness.as_str(),
        closure.is_complete_size_total,
        closure.observed_known_nar_bytes,
        closure.observed_member_count,
        closure.has_cycle,
    );
    for contributor in &closure.largest_members {
        println!(
            "  LARGEST_MEMBER path={} nar_size_bytes={:?} closure_exclusive_bytes={:?} depth={}",
            contributor.path_id,
            contributor.nar_size_bytes,
            contributor.closure_exclusive_bytes,
            contributor.min_depth_count,
        );
    }
    for member in &closure.members {
        for why in &member.why_present {
            println!("  WHY_PRESENT path={} hops={}", member.path_id, why.hops.join(" -> "));
        }
    }
    for issue in &closure.issues {
        println!(
            "  CLOSURE_ISSUE code={} path={} detail={}",
            issue.code.as_str(),
            issue.path_id.as_deref().unwrap_or("-"),
            issue.detail,
        );
    }
    for non_claim in &closure.non_claims {
        println!("  CLOSURE_NON_CLAIM {non_claim}");
    }
}

fn runtime_closure_to_json(closure: &crunch_store::RuntimeClosureExplanation) -> serde_json::Value {
    assert!(!closure.schema.is_empty());
    assert!(!closure.snapshot_blake3.is_empty());
    let issues: Vec<serde_json::Value> = closure
        .issues
        .iter()
        .map(|issue| {
            serde_json::json!({
                "code": issue.code.as_str(),
                "path_id": issue.path_id,
                "detail": issue.detail,
            })
        })
        .collect();
    let largest_members: Vec<serde_json::Value> = closure
        .largest_members
        .iter()
        .map(|member| {
            serde_json::json!({
                "path_id": member.path_id,
                "nar_size_bytes": member.nar_size_bytes,
                "closure_exclusive_bytes": member.closure_exclusive_bytes,
                "min_depth_count": member.min_depth_count,
                "source": runtime_closure_source_to_json(&member.source),
            })
        })
        .collect();
    let members: Vec<serde_json::Value> = closure.members.iter().map(runtime_closure_member_to_json).collect();
    serde_json::json!({
        "schema": closure.schema,
        "snapshot_blake3": closure.snapshot_blake3,
        "store_prefix": closure.store_prefix,
        "roots": closure.roots,
        "completeness": closure.completeness.as_str(),
        "is_complete_size_total": closure.is_complete_size_total,
        "observed_known_nar_bytes": closure.observed_known_nar_bytes,
        "observed_member_count": closure.observed_member_count,
        "known_size_member_count": closure.known_size_member_count,
        "unknown_size_member_count": closure.unknown_size_member_count,
        "unknown_reference_member_count": closure.unknown_reference_member_count,
        "examined_edge_count": closure.examined_edge_count,
        "has_cycle": closure.has_cycle,
        "issues": issues,
        "largest_members": largest_members,
        "members": members,
        "non_claims": closure.non_claims,
    })
}

fn runtime_closure_member_to_json(member: &crunch_store::RuntimeClosureMemberReport) -> serde_json::Value {
    assert!(!member.path_id.is_empty());
    assert!(!member.exclusive_bytes_meaning.is_empty());
    let why_present: Vec<serde_json::Value> = member
        .why_present
        .iter()
        .map(|why| {
            serde_json::json!({
                "root_id": why.root_id,
                "hops": why.hops,
                "is_truncated": why.is_truncated,
            })
        })
        .collect();
    serde_json::json!({
        "path_id": member.path_id,
        "is_root": member.is_root,
        "min_depth_count": member.min_depth_count,
        "nar_sha256_hex": member.nar_sha256_hex,
        "nar_size_bytes": member.nar_size_bytes,
        "size_unavailable_reason": member.size_unavailable_reason,
        "closure_inclusive_bytes": member.closure_inclusive_bytes,
        "closure_exclusive_bytes": member.closure_exclusive_bytes,
        "exclusive_bytes_meaning": member.exclusive_bytes_meaning,
        "references": member.references,
        "references_unavailable_reason": member.references_unavailable_reason,
        "why_present": why_present,
        "is_why_paths_truncated": member.is_why_paths_truncated,
        "source": runtime_closure_source_to_json(&member.source),
        "trust": runtime_closure_trust_to_json(&member.trust),
        "state": member.state.as_str(),
        "detail": member.detail,
    })
}

fn runtime_closure_source_to_json(source: &crunch_store::RuntimeClosureSourceKind) -> serde_json::Value {
    assert!(!source.as_kind_str().is_empty());
    debug_assert!(matches!(
        source,
        crunch_store::RuntimeClosureSourceKind::LocalOverlay
            | crunch_store::RuntimeClosureSourceKind::LocalBase { .. }
            | crunch_store::RuntimeClosureSourceKind::RemoteSubstituter { .. }
            | crunch_store::RuntimeClosureSourceKind::Unavailable
    ));
    match source {
        crunch_store::RuntimeClosureSourceKind::LocalOverlay => serde_json::json!({ "kind": "local-overlay" }),
        crunch_store::RuntimeClosureSourceKind::LocalBase { layer_index } => serde_json::json!({
            "kind": "local-base",
            "layer_index": layer_index,
        }),
        crunch_store::RuntimeClosureSourceKind::RemoteSubstituter { source_id } => serde_json::json!({
            "kind": "remote-substituter",
            "source_id": source_id,
        }),
        crunch_store::RuntimeClosureSourceKind::Unavailable => serde_json::json!({ "kind": "unavailable" }),
    }
}

fn runtime_closure_trust_to_json(trust: &crunch_store::RuntimeClosureTrustStatus) -> serde_json::Value {
    assert!(!trust.as_kind_str().is_empty());
    debug_assert!(matches!(
        trust,
        crunch_store::RuntimeClosureTrustStatus::Trusted { .. }
            | crunch_store::RuntimeClosureTrustStatus::Untrusted { .. }
            | crunch_store::RuntimeClosureTrustStatus::Unsigned
            | crunch_store::RuntimeClosureTrustStatus::NotVerified { .. }
    ));
    match trust {
        crunch_store::RuntimeClosureTrustStatus::Trusted {
            trusted_signature_count,
            total_signature_count,
        } => serde_json::json!({
            "kind": "trusted",
            "trusted_signature_count": trusted_signature_count,
            "total_signature_count": total_signature_count,
        }),
        crunch_store::RuntimeClosureTrustStatus::Untrusted { total_signature_count } => serde_json::json!({
            "kind": "untrusted",
            "total_signature_count": total_signature_count,
        }),
        crunch_store::RuntimeClosureTrustStatus::Unsigned => serde_json::json!({ "kind": "unsigned" }),
        crunch_store::RuntimeClosureTrustStatus::NotVerified { reason } => serde_json::json!({
            "kind": "not-verified",
            "reason": reason,
        }),
    }
}

fn print_overlay_summary(report: Option<&crunch_store::StoreOverlayReport>) {
    let Some(report) = report else {
        eprintln!("store composition: single writable store");
        return;
    };
    eprintln!(
        "store composition: overlay plan={} no_backfill={} bases={}",
        report.plan_blake3,
        report.no_backfill,
        report.bases.len()
    );
    for base in &report.bases {
        eprintln!(
            "  base[{}] descriptor={} generation={} trust={} signers={}",
            base.declaration_index.saturating_add(1),
            base.descriptor_blake3,
            base.generation_blake3,
            base.trust_policy_id,
            base.accepted_signer_names.join(",")
        );
    }
}

async fn cmd_store_roots(
    store: &mut crunch_store::StoreHandle,
    migrate: bool,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    let plan = context.plan.operation;
    let roots = execute_store_port(plan, StoreLeaf::Roots { migrate }, async {
        if migrate {
            store
                .store_admin()
                .migrate_legacy_root_registry()
                .map_err(|error| RunError::Internal(format!("{error}")))
        } else {
            store.list_retained_roots().map_err(|error| RunError::Internal(format!("{error}")))
        }
    })
    .await?;
    let interests = crunch_store::list_interest_reports(context.state_dir)
        .map_err(|error| RunError::Internal(format!("listing retention interests: {error}")))?;
    let readback = store.list_retained_roots().map_err(|error| RunError::Internal(format!("{error}")))?;
    classify_store_result(plan, StoreFacts::Roots {
        rows: roots.len(),
        invalid_rows: roots.iter().filter(|root| root.logical_path.is_empty() || root.owner_scope.is_empty()).count(),
        readback_matches: roots == readback,
    })?;
    if context.is_json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": "mantle-store-roots-v1",
                "roots": roots,
                "retention_interests": interests,
            }))
            .map_err(|error| RunError::Internal(format!("serializing root report: {error}")))?
        );
        return Ok(());
    }
    if roots.is_empty() {
        eprintln!("No retained GC roots.");
        return Ok(());
    }
    for root in &roots {
        println!(
            "{}  class={}  owner={}  policy={}  source={}  created_unix_s={}  transition={}  transition_reason={}",
            root.logical_path,
            root.root_class,
            root.owner_scope,
            root.policy_blake3,
            root.source,
            root.created_unix_s,
            root.last_transition_id,
            root.last_transition_reason,
        );
        if let Some(path) = interests.iter().find(|entry| entry.logical_path == root.logical_path) {
            println!("  record_count={} legacy_unmanaged={}", path.record_count, path.legacy_unmanaged);
            for fact in &path.interests {
                println!(
                    "  INTEREST owner={} reason={} identity={}",
                    fact.owner,
                    fact.reason,
                    fact.record_id.as_deref().unwrap_or("-")
                );
            }
        }
    }
    eprintln!("{} retained root(s)", roots.len());
    Ok(())
}

#[derive(Serialize)]
struct StoreUsageOutput<'a> {
    schema: &'static str,
    retention_interests: &'a [crunch_store::GcPathInterests],
    usage: &'a crunch_store::GcUsageReport,
    reclaim_observations: &'a [crunch_store::GcReclaimObservation],
}

async fn cmd_store_usage(
    store: &mut crunch_store::StoreHandle,
    plan: StorePlan,
    guard: Option<&crunch_store::StoreMutationGuard>,
    rust_retention: Option<&crunch_rust_cache::RustCacheRetentionPlan>,
    is_json_output: bool,
) -> Result<(), RunError> {
    let report = execute_store_port(
        plan,
        StoreLeaf::Usage,
        run_store_gc_plan(store, guard, None, rust_retention.map_or(&[][..], |plan| plan.live_nodes())),
    )
    .await?;
    let interests = crunch_store::list_interest_reports(store.state_dir())
        .map_err(|error| RunError::Internal(format!("listing retention interests: {error}")))?;
    let usage = &report.usage;
    classify_store_result(plan, StoreFacts::Usage {
        observed: usage.observed_bytes,
        classified: usage
            .retained_bytes
            .checked_add(usage.reclaimable_bytes)
            .and_then(|bytes| bytes.checked_add(usage.quarantined_bytes))
            .and_then(|bytes| bytes.checked_add(usage.unclassified_bytes)),
    })?;
    if is_json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&StoreUsageOutput {
                schema: "mantle-store-usage-v1",
                retention_interests: &interests,
                usage: &report.usage,
                reclaim_observations: &report.reclaim_observations,
            })
            .map_err(|error| RunError::Internal(format!("serializing usage report: {error}")))?
        );
        return Ok(());
    }
    println!(
        "observed_bytes={}  retained_bytes={}  reclaimable_bytes={}  quarantined_bytes={}  unclassified_bytes={}  shared_bytes={}  unknown_objects={}",
        report.usage.observed_bytes,
        report.usage.retained_bytes,
        report.usage.reclaimable_bytes,
        report.usage.quarantined_bytes,
        report.usage.unclassified_bytes,
        report.usage.shared_bytes,
        report.usage.unknown_object_count,
    );
    for root in &report.usage.roots {
        println!(
            "ROOT {}  inclusive_bytes={}  unique_bytes={}  unknown_objects={}",
            root.root, root.inclusive_bytes, root.unique_bytes, root.unknown_object_count,
        );
    }
    for interest in &interests {
        println!(
            "INTERESTS {} record_count={} legacy_unmanaged={}",
            interest.logical_path, interest.record_count, interest.legacy_unmanaged
        );
        for fact in &interest.interests {
            println!(
                "  owner={} reason={} identity={}",
                fact.owner,
                fact.reason,
                fact.record_id.as_deref().unwrap_or("-")
            );
        }
    }
    for observation in &report.reclaim_observations {
        if let Some(blocker) = observation.blocker.as_deref() {
            println!("UNKNOWN_BYTES {}  category={}  blocker={}", observation.path, observation.category, blocker,);
        }
    }
    Ok(())
}
async fn cmd_store_pin(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    path: &str,
    owner: &str,
    reason: &str,
) -> Result<(), RunError> {
    let root = execute_store_port(plan, StoreLeaf::Pin, async {
        store.pin_retained_root(path, owner, reason).await.map_err(|e| RunError::Build(format!("{e}")))
    })
    .await?;
    let interests = crunch_store::list_interest_reports(store.state_dir())
        .map_err(|error| RunError::Internal(format!("listing retention interests: {error}")))?;
    let matching_after = interests
        .iter()
        .filter(|entry| entry.logical_path == root.logical_path)
        .flat_map(|entry| &entry.interests)
        .filter(|fact| fact.owner == root.owner_scope && fact.reason == reason)
        .count();
    classify_store_result(plan, StoreFacts::Retention {
        found: root.logical_path == path,
        matching_after,
    })?;
    println!("PINNED {}  source={}  created_unix_s={}", root.logical_path, root.source, root.created_unix_s);
    Ok(())
}

async fn cmd_store_unpin(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    path: &str,
    owner: &str,
    reason: Option<&str>,
) -> Result<(), RunError> {
    let removed = execute_store_port(plan, StoreLeaf::Unpin, async {
        store.unpin_retained_root(path, owner, reason).map_err(|e| RunError::Build(format!("{e}")))
    })
    .await?;
    let Some(root) = removed else {
        return match classify_store_facts(plan, StoreFacts::Retention {
            found: false,
            matching_after: 0,
        }) {
            Err(StoreFactFailure::MissingRoot) => Err(RunError::Build(format!("retained root not found: {path}"))),
            other => Err(RunError::Internal(format!("store unpin observations were inconsistent: {other:?}"))),
        };
    };
    let interests = crunch_store::list_interest_reports(store.state_dir())
        .map_err(|error| RunError::Internal(format!("listing retention interests: {error}")))?;
    let matching_after = interests
        .iter()
        .filter(|entry| entry.logical_path == root.logical_path)
        .flat_map(|entry| &entry.interests)
        .filter(|fact| fact.owner == root.owner_scope && reason.is_none_or(|reason| fact.reason == reason))
        .count();
    classify_store_result(plan, StoreFacts::Retention {
        found: root.logical_path == path,
        matching_after,
    })?;
    println!("UNPINNED {}", root.logical_path);
    Ok(())
}

async fn run_store_gc_plan(
    store: &mut crunch_store::StoreHandle,
    guard: Option<&crunch_store::StoreMutationGuard>,
    accepted_plan_id: Option<&str>,
    retained_nodes: &[snix_castore::Node],
) -> Result<crunch_store::GcReport, RunError> {
    let report = if store.backend() == crunch_store::StoreBackend::Casita {
        let guard = guard
            .ok_or_else(|| RunError::Internal("Casita GC requires a selected store mutation guard".to_string()))?;
        store.garbage_collect_with_castore_roots_under_guard(guard, accepted_plan_id, retained_nodes).await
    } else {
        store.store_admin().garbage_collect_with_castore_roots(accepted_plan_id, retained_nodes).await
    };
    report.map_err(|error| RunError::Build(format!("{error}")))
}

struct StoreGcRequest<'a> {
    plan: StorePlan,
    guard: Option<&'a crunch_store::StoreMutationGuard>,
    rust_retention: Option<&'a crunch_rust_cache::RustCacheRetentionPlan>,
    accepted_plan_id: Option<&'a str>,
    is_json_output: bool,
}

async fn cmd_store_gc(store: &mut crunch_store::StoreHandle, request: StoreGcRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!store.store_dir().is_empty());
    debug_assert!(Path::new(store.store_dir()).is_absolute());
    let is_plan_only = request.accepted_plan_id.is_none();
    let gc_evidence = execute_store_port(
        request.plan,
        StoreLeaf::Gc { execute: !is_plan_only },
        run_store_gc_plan(
            store,
            request.guard,
            request.accepted_plan_id,
            request.rust_retention.map_or(&[][..], |plan| plan.live_nodes()),
        ),
    )
    .await?;
    if let Some(plan) = request.rust_retention.filter(|_| is_plan_only || gc_evidence.execution_complete) {
        plan.apply(is_plan_only)
            .map_err(|error| RunError::Build(format!("applying Rust cache retention: {error}")))?;
    }
    let classification = classify_store_facts(request.plan, StoreFacts::Gc {
        dry_run: gc_evidence.is_dry_run,
        plan_matches: request
            .accepted_plan_id
            .map_or(!gc_evidence.plan_id.is_empty(), |accepted| accepted == gc_evidence.plan_id),
        candidates: gc_evidence.candidate_path_count,
        candidate_rows: gc_evidence.candidate_paths.len(),
        complete: gc_evidence.execution_complete,
        failures: gc_evidence.failed_operations.len(),
    });
    let failure = match classification {
        Ok(()) => None,
        Err(StoreFactFailure::IncompleteGc) => Some(RunError::Build(format!(
            "GC execution completed {} operation(s) with {} failure(s); first failure: {}",
            gc_evidence.operations.len(),
            gc_evidence.failed_operations.len(),
            gc_evidence.failed_operation.as_deref().unwrap_or("unknown operation failure"),
        ))),
        Err(error) => return Err(RunError::Internal(format!("store GC observations were inconsistent: {error:?}"))),
    };
    if request.is_json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&gc_evidence)
                .map_err(|error| RunError::Internal(format!("serializing GC report: {error}")))?
        );
    } else {
        print_human_gc_report(&gc_evidence, request.rust_retention);
    }
    failure.map_or(Ok(()), Err)
}

fn print_human_gc_footer(
    report: &crunch_store::GcReport,
    rust_retention: Option<&crunch_rust_cache::RustCacheRetentionPlan>,
) {
    if report.is_dry_run {
        eprintln!("plan only: no changes made; execute with --execute --plan-id {}", report.plan_id);
    } else if report.execution_complete {
        eprintln!(
            "gc: removed {} candidate path(s) and {} stale Rust result record(s)",
            report.candidate_path_count,
            rust_retention.map_or(0, |plan| plan.stale_result_count()),
        );
    } else {
        eprintln!(
            "gc: incomplete after {} completed operation(s) and {} failure(s)",
            report.operations.len(),
            report.failed_operations.len(),
        );
        for failure in &report.failed_operations {
            eprintln!("gc operation failed: {failure}");
        }
    }
}

fn print_human_gc_report(
    report: &crunch_store::GcReport,
    rust_retention: Option<&crunch_rust_cache::RustCacheRetentionPlan>,
) {
    println!("plan_id={}  retention_plan_id={}", report.plan_id, report.retention_plan_id);
    if let Some(overlay_plan_blake3) = report.overlay_plan_blake3.as_deref() {
        println!("overlay_plan={}  retained_base_paths={}", overlay_plan_blake3, report.base_reachability.len());
        for path in &report.base_reachability {
            println!(
                "base_reachable: layer=base[{}] path={} retained_by={}",
                path.layer_index,
                path.path,
                path.retaining_roots.join(",")
            );
        }
    }
    println!(
        "retained_roots={}  retained_rust_results={}  stale_rust_results={}  candidate_paths={}  reclaimable_bytes={}",
        report.retained_root_count,
        report.retained_castore_root_count,
        rust_retention.map_or(0, |plan| plan.stale_result_count()),
        report.candidate_path_count,
        report.reclaimable_bytes_total,
    );
    println!(
        "observed_bytes={}  retained_bytes={}  shared_bytes={}  unknown_objects={}  unknown_reclaim_observations={}",
        report.usage.observed_bytes,
        report.usage.retained_bytes,
        report.usage.shared_bytes,
        report.usage.unknown_object_count,
        report.reclaim_observations.iter().filter(|observation| observation.bytes.is_none()).count(),
    );
    for explanation in &report.retention_explanations {
        println!(
            "ROOT {}  class={}  owner={}  policy={}  project={}  selector={}  generation={}  lease={}  transition={}  transition_reason={}  decision={}  reason={}",
            explanation.path,
            explanation.root_class,
            explanation.owner_scope,
            explanation.policy_blake3,
            explanation.project_identity.as_deref().unwrap_or("-"),
            explanation.selector.as_deref().unwrap_or("-"),
            explanation.generation.map_or_else(|| "-".to_string(), |value| value.to_string()),
            explanation.lease_id.as_deref().unwrap_or("-"),
            explanation.transition_id,
            explanation.transition_reason,
            explanation.disposition,
            explanation.reason,
        );
    }
    for path in &report.candidate_paths {
        println!("CANDIDATE {path}  reason=unreachable-from-retained-root");
    }
    for observation in &report.reclaim_observations {
        if let Some(blocker) = observation.blocker.as_deref() {
            println!("UNKNOWN_BYTES {}  category={}  blocker={}", observation.path, observation.category, blocker,);
        }
    }
    print_human_gc_footer(report, rust_retention);
}

struct StoreVerifyRequest<'a> {
    plan: StorePlan,
    path_filter: Option<&'a str>,
    signing_key_path: Option<&'a Path>,
    explicit_trusted_public_keys: &'a [String],
    backend: crunch_store::StoreBackend,
    is_trust_unsigned: bool,
    state_dir: &'a Path,
    /// Physical CLI output directory; unlike the logical fingerprint prefix,
    /// it may not be representable as UTF-8.
    physical_output_dir: &'a Path,
}

async fn cmd_store_verify(
    admin: &crunch_store::StoreAdmin<'_>,
    request: StoreVerifyRequest<'_>,
) -> Result<(), RunError> {
    let trusted_keys = resolve_store_verify_keys(
        request.signing_key_path,
        request.explicit_trusted_public_keys,
        request.state_dir,
        request.backend,
    )?;
    let (hash_results, signature_results) = execute_store_port(request.plan, StoreLeaf::Verify, async {
        let hashes = admin
            .verify_exported_pathinfos(request.path_filter, request.physical_output_dir)
            .await
            .map_err(|e| RunError::Internal(format!("{e}")))?;
        let signatures = admin
            .verify_pathinfo_signatures(request.path_filter, &trusted_keys)
            .await
            .map_err(|e| RunError::Internal(format!("{e}")))?;
        Ok((hashes, signatures))
    })
    .await?;
    let signature_by_path = index_signature_results(signature_results)?;
    let summary = summarize_store_verify_results(&hash_results, &signature_by_path, request.is_trust_unsigned)?;
    let failure = match classify_store_verify(request.plan, &summary, signature_by_path.len()) {
        Ok(()) => None,
        Err(error @ RunError::Build(_)) => Some(error),
        Err(error) => return Err(error),
    };
    print_store_verify_results(&hash_results, &signature_by_path, request.is_trust_unsigned)?;
    eprintln!("{} checked, {} mismatches", summary.checked, summary.mismatches);
    failure.map_or(Ok(()), Err)
}

fn classify_store_verify(plan: StorePlan, summary: &VerifySummary, signatures: usize) -> Result<(), RunError> {
    match classify_store_facts(plan, StoreFacts::Verify {
        checked: summary.checked,
        signatures,
        mismatches: summary.mismatches,
    }) {
        Ok(()) => Ok(()),
        Err(StoreFactFailure::VerificationMismatch) => {
            Err(RunError::Build(format!("{} path(s) failed verification", summary.mismatches)))
        }
        Err(other) => Err(RunError::Internal(format!("store verify observations were inconsistent: {other:?}"))),
    }
}

fn summarize_store_verify_results(
    hash_results: &[crunch_store::VerifyResult],
    signatures: &std::collections::HashMap<String, crunch_store::SignatureVerifyResult>,
    trust_unsigned: bool,
) -> Result<VerifySummary, RunError> {
    let checked = u32::try_from(hash_results.len())
        .map_err(|_| RunError::Internal("store verification result count exceeds u32".to_string()))?;
    let mut mismatches = 0;
    for result in hash_results {
        let is_mismatched = match result {
            crunch_store::VerifyResult::Ok(path) => {
                let signature = signatures
                    .get(path)
                    .ok_or_else(|| RunError::Internal(format!("missing signature result for {path}")))?;
                !trust_unsigned && !signature.is_trusted()
            }
            crunch_store::VerifyResult::Missing(_) | crunch_store::VerifyResult::Mismatch { .. } => true,
        };
        if is_mismatched {
            mismatches += 1;
        }
    }
    Ok(VerifySummary { checked, mismatches })
}

struct VerifySummary {
    checked: u32,
    mismatches: u32,
}

fn nar_hash_matches(hash: &[u8; NAR_SHA256_BYTES], encoded: &str) -> bool {
    let mut expected = [0_u8; NAR_SHA256_HEX_BYTES];
    data_encoding::HEXLOWER.encode_mut(hash, &mut expected);
    encoded.as_bytes() == expected.as_slice()
}

async fn readback_path_metadata<'a>(
    lookup: &crunch_store::OutputLookup,
    build_service: &crunch_store::BuildServiceStore,
    paths: impl IntoIterator<Item = (&'a str, u64, &'a str)>,
) -> Result<bool, RunError> {
    for (identity, nar_size, nar_hash) in paths {
        let parsed = if identity.starts_with('/') {
            nix_compat::store_path::StorePath::from_absolute_path_with_prefix(identity.as_bytes(), lookup.store_dir())
        } else {
            nix_compat::store_path::StorePath::from_bytes(identity.as_bytes())
        };
        let Ok(path) = parsed else {
            return Ok(false);
        };
        let persisted = lookup
            .find(&path)
            .await
            .map_err(|error| RunError::Internal(format!("reading store result {identity}: {error}")))?;
        let Some(persisted) = persisted else {
            return Ok(false);
        };
        if persisted.store_path != path
            || persisted.nar_size != nar_size
            || !nar_hash_matches(&persisted.nar_sha256, nar_hash)
        {
            return Ok(false);
        }
        if !build_service
            .has_complete_content(&persisted)
            .await
            .map_err(|error| RunError::Internal(format!("reading store content {identity}: {error}")))?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn resolve_store_verify_keys(
    signing_key_path: Option<&std::path::Path>,
    explicit_trusted_public_keys: &[String],
    state_dir: &Path,
    backend: crunch_store::StoreBackend,
) -> Result<Vec<nix_compat::narinfo::VerifyingKey>, RunError> {
    let parsed_explicit_keys = parse_trusted_public_keys(explicit_trusted_public_keys)?;
    let configured_trusted_keys = load_configured_trusted_public_keys(parsed_explicit_keys.as_deref(), state_dir)?;
    if backend == crunch_store::StoreBackend::Casita && signing_key_path.is_none() {
        return Ok(configured_trusted_keys.unwrap_or_default());
    }
    let keypair = load_or_generate_signing_keypair(signing_key_path, state_dir, true)?;
    Ok(crunch_build::build_trusted_keys(&keypair, configured_trusted_keys.as_deref()))
}

pub(crate) fn parse_trusted_public_keys(
    explicit_trusted_public_keys: &[String],
) -> Result<Option<Vec<nix_compat::narinfo::VerifyingKey>>, RunError> {
    if explicit_trusted_public_keys.len() > PATHINFO_SCAN_COUNT_MAX_USIZE {
        return Err(RunError::Internal(format!("trusted key count exceeds {PATHINFO_SCAN_COUNT_MAX_USIZE} entries")));
    }
    debug_assert!(u32::try_from(explicit_trusted_public_keys.len()).is_ok());
    debug_assert!(explicit_trusted_public_keys.len() <= PATHINFO_SCAN_COUNT_MAX_USIZE);
    if explicit_trusted_public_keys.is_empty() {
        return Ok(None);
    }
    let mut keys = Vec::with_capacity(explicit_trusted_public_keys.len());
    for key_str in explicit_trusted_public_keys {
        let key = nix_compat::narinfo::VerifyingKey::parse(key_str)
            .map_err(|e| RunError::Internal(format!("invalid trusted public key '{key_str}': {e}")))?;
        keys.push(key);
    }
    Ok(Some(keys))
}

fn index_signature_results(
    signature_results: Vec<crunch_store::SignatureVerifyResult>,
) -> Result<std::collections::HashMap<String, crunch_store::SignatureVerifyResult>, RunError> {
    let mut signature_by_path = std::collections::HashMap::with_capacity(signature_results.len());
    for result in signature_results {
        let replaced = signature_by_path.insert(result.path.clone(), result);
        if replaced.is_some() {
            return Err(RunError::Internal("duplicate signature verification result for store path".to_string()));
        }
    }
    Ok(signature_by_path)
}

fn print_store_verify_results(
    hash_results: &[crunch_store::VerifyResult],
    signature_by_path: &std::collections::HashMap<String, crunch_store::SignatureVerifyResult>,
    is_trust_unsigned: bool,
) -> Result<(), RunError> {
    for result in hash_results {
        print_store_verify_result(result, signature_by_path, is_trust_unsigned)?;
    }
    Ok(())
}

fn print_store_verify_result(
    result: &crunch_store::VerifyResult,
    signature_by_path: &std::collections::HashMap<String, crunch_store::SignatureVerifyResult>,
    is_trust_unsigned: bool,
) -> Result<(), RunError> {
    match result {
        crunch_store::VerifyResult::Ok(path) => print_verified_ok(path, signature_by_path, is_trust_unsigned),
        crunch_store::VerifyResult::Missing(path) => {
            println!("MISSING {path}");
            Ok(())
        }
        crunch_store::VerifyResult::Mismatch {
            path,
            stored_hash,
            actual_hash,
            stored_size,
            actual_size,
        } => {
            println!("MISMATCH {path}  stored={stored_hash}:{stored_size}  actual={actual_hash}:{actual_size}");
            Ok(())
        }
    }
}

fn print_verified_ok(
    path: &str,
    signature_by_path: &std::collections::HashMap<String, crunch_store::SignatureVerifyResult>,
    is_trust_unsigned: bool,
) -> Result<(), RunError> {
    let sig_result = signature_by_path
        .get(path)
        .ok_or_else(|| RunError::Internal(format!("missing signature result for {path}")))?;
    debug_assert_eq!(sig_result.path, path);
    debug_assert!(sig_result.trusted_count <= sig_result.total_signatures);
    if is_trust_unsigned {
        println!("OK {path}  signatures=skipped");
        return Ok(());
    }
    if sig_result.is_trusted() {
        println!("OK {path}  trusted_signatures={}/{}", sig_result.trusted_count, sig_result.total_signatures);
        return Ok(());
    }
    if sig_result.total_signatures == 0 {
        println!("UNSIGNED {path}");
        return Ok(());
    }
    let untrusted = sig_result.untrusted_names.join(",");
    println!("UNTRUSTED {path}  trusted_signatures=0/{}  signers={}", sig_result.total_signatures, untrusted);
    Ok(())
}

struct StoreRepairFinalNarRequest<'a> {
    plan: StorePlan,
    logical_store_path: &'a str,
    is_execute: bool,
    signing_key_path: Option<&'a Path>,
    state_dir: &'a Path,
    is_json_output: bool,
}

async fn cmd_store_repair_final_nar(
    store: &crunch_store::StoreHandle,
    request: StoreRepairFinalNarRequest<'_>,
) -> Result<(), RunError> {
    assert!(!request.logical_store_path.is_empty(), "repair path must not be empty");
    assert!(!store.store_dir().is_empty(), "logical store prefix must not be empty");
    let report_and_required = execute_store_port(
        request.plan,
        StoreLeaf::Repair {
            execute: request.is_execute,
        },
        async {
            let inspection = crunch_store::inspect_final_nar_repair(store, request.logical_store_path)
                .await
                .map_err(|error| RunError::Internal(error.to_string()))?;
            let is_required = inspection.is_repair_required();
            let report = if request.is_execute && is_required {
                let keypair = load_or_generate_signing_keypair(request.signing_key_path, request.state_dir, true)?;
                crunch_store::execute_final_nar_repair(store, inspection, &keypair.signing_key)
                    .await
                    .map_err(|error| RunError::Internal(error.to_string()))?
            } else {
                inspection.report(request.is_execute)
            };
            Ok((report, is_required))
        },
    )
    .await?;
    let (report, is_required) = report_and_required;
    let readback = crunch_store::inspect_final_nar_repair(store, request.logical_store_path)
        .await
        .map_err(|error| RunError::Internal(error.to_string()))?;
    classify_store_result(request.plan, StoreFacts::Repair {
        path_matches: report.store_path == request.logical_store_path,
        execution_requested: report.execution_requested,
        required: is_required,
        mutated: report.mutated,
        readback_required: readback.is_repair_required(),
        signatures_match: readback.report(false).old_signature_count == report.new_signature_count,
    })?;
    print_final_nar_repair_report(&report, request.is_json_output)
}

fn print_final_nar_repair_report(
    report: &crunch_store::FinalNarRepairReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    if is_json_output {
        return print_json_report(report, "serializing final NAR repair report");
    }
    println!(
        "FINAL_NAR_REPAIR status={} path={} recorded_size={} recorded_sha256={} observed_size={} observed_sha256={} signatures={}->{} attestation={} execution_requested={} mutated={}",
        report.status.as_str(),
        report.store_path,
        report.recorded_nar_size,
        report.recorded_nar_sha256,
        report.observed_nar_size,
        report.observed_nar_sha256,
        report.old_signature_count,
        report.new_signature_count,
        report.artifact_attestation.as_str(),
        report.execution_requested,
        report.mutated,
    );
    if let Some(signer) = report.signer.as_deref() {
        eprintln!("repaired final NAR metadata with signer {signer}");
    }
    Ok(())
}

struct StoreSignRequest<'a> {
    plan: StorePlan,
    path_filter: Option<&'a str>,
    is_sign_all: bool,
    signing_key_path: Option<&'a std::path::Path>,
    state_dir: &'a Path,
}

async fn cmd_store_sign(admin: &crunch_store::StoreAdmin<'_>, request: StoreSignRequest<'_>) -> Result<(), RunError> {
    if request.path_filter.is_none() && !request.is_sign_all {
        return Err(RunError::Internal("provide a store path or use --all to sign all entries".to_string()));
    }
    debug_assert!(request.path_filter.is_some() || request.is_sign_all);
    debug_assert!(request.state_dir.components().next().is_some());

    let keypair =
        crate::signing_key::load_or_generate_signing_keypair(request.signing_key_path, request.state_dir, true)?;

    let results = execute_store_port(request.plan, StoreLeaf::Sign, async {
        admin
            .sign_pathinfos(&keypair.signing_key, request.path_filter, request.is_sign_all)
            .await
            .map_err(|e| RunError::Internal(format!("{e}")))
    })
    .await?;
    let signatures = admin
        .verify_pathinfo_signatures(request.path_filter, std::slice::from_ref(&keypair.verifying_key))
        .await
        .map_err(|e| RunError::Internal(format!("{e}")))?;
    let trusted_paths: std::collections::HashSet<_> = signatures
        .into_iter()
        .filter(|signature| signature.is_trusted())
        .map(|signature| signature.path)
        .collect();
    let trusted_after = results.iter().filter(|result| trusted_paths.contains(&result.store_path)).count();
    let transitions = results
        .iter()
        .filter(|result| {
            usize::from(result.newly_signed) + usize::from(result.appended) + usize::from(result.replaced) == 1
        })
        .count();
    classify_store_result(request.plan, StoreFacts::Sign {
        rows: results.len(),
        transitions,
        trusted_after,
    })?;

    let mut signed: u32 = 0;
    let mut appended: u32 = 0;
    let mut replaced: u32 = 0;
    for result in &results {
        if result.newly_signed {
            println!("SIGNED  {}", result.store_path);
            signed = signed.saturating_add(1);
            continue;
        }

        if result.appended {
            println!("APPEND  {}", result.store_path);
            appended = appended.saturating_add(1);
            continue;
        }

        if result.replaced {
            println!("REPLACE {}", result.store_path);
            replaced = replaced.saturating_add(1);
        }
    }

    eprintln!("{} signed, {} appended, {} replaced, {} total", signed, appended, replaced, results.len());
    Ok(())
}

struct StorePushRequest<'a> {
    destination_dir: &'a Path,
    is_all: bool,
    is_trust_unsigned: bool,
    paths: &'a [String],
}

fn print_push_evidence(push_evidence: &crunch_store::PushReport) {
    for pushed in &push_evidence.paths {
        println!("PUSH {}", pushed.store_path);
    }
    if push_evidence.skipped_unsigned_count > 0 {
        eprintln!(
            "warning: {} unsigned path(s) skipped (use --trust-unsigned to include)",
            push_evidence.skipped_unsigned_count
        );
    }
    eprintln!(
        "pushed={} skipped_unsigned={} skipped_present={} nar_bytes={} narinfo_bytes={}",
        push_evidence.pushed_count,
        push_evidence.skipped_unsigned_count,
        push_evidence.skipped_already_present_count,
        push_evidence.total_nar_bytes,
        push_evidence.total_narinfo_bytes,
    );
}

async fn cmd_store_push(
    store: &crunch_store::StoreHandle,
    plans: StoreCommandPlan,
    request: StorePushRequest<'_>,
) -> Result<(), RunError> {
    if request.paths.is_empty() && !request.is_all {
        return Err(RunError::Internal("provide store paths or use --all".to_string()));
    }
    debug_assert!(request.is_all || !request.paths.is_empty());
    debug_assert!(Path::new(store.store_dir()).is_absolute());

    let selection = plans.selection.ok_or_else(|| RunError::Internal("push selection plan missing".to_string()))?;
    let selected = execute_store_port(selection, StoreLeaf::PushSelection, async {
        if request.is_all {
            collect_all_pathinfos(store).await
        } else {
            collect_matching_pathinfos(store, request.paths).await
        }
    })
    .await?;
    classify_store_result(selection, StoreFacts::Rows {
        rows: selected.len(),
        invalid_rows: selected.iter().filter(|path| path.store_path.name().is_empty()).count(),
    })?;

    if selected.is_empty() {
        eprintln!("no matching paths found");
        return Ok(());
    }

    let options = crunch_store::PushOptions {
        trust_unsigned: request.is_trust_unsigned,
    };
    let push_evidence = execute_store_port(plans.operation, StoreLeaf::Push, async {
        crunch_store::export_paths_to_cache_dir(store, &selected, request.destination_dir, &options)
            .await
            .map_err(|e| RunError::Internal(format!("push: {e}")))
    })
    .await?;
    let selected_by_digest: std::collections::HashMap<_, _> =
        selected.iter().map(|path| (path.store_path.digest(), path)).collect();
    classify_store_result(plans.operation, StoreFacts::Push {
        selected: selected.len(),
        pushed: push_evidence.pushed_count,
        skipped_unsigned: push_evidence.skipped_unsigned_count,
        skipped_present: push_evidence.skipped_already_present_count,
        rows: push_evidence.paths.len(),
        invalid_rows: push_evidence
            .paths
            .iter()
            .filter(|row| {
                let Ok(path) = nix_compat::store_path::StorePath::from_bytes(row.store_path.as_bytes()) else {
                    return true;
                };
                let Some(selected) = selected_by_digest.get(&path.digest()) else {
                    return true;
                };
                selected.store_path != path
                    || selected.nar_size != row.nar_size
                    || !nar_hash_matches(&selected.nar_sha256, &row.nar_hash_hex)
            })
            .count(),
    })?;

    print_push_evidence(&push_evidence);
    Ok(())
}

fn parse_pull_source(source: &str) -> Result<crunch_store::PullSource, RunError> {
    let is_http_source = source.starts_with("http://") || source.starts_with("https://");
    if is_http_source {
        let url = url::Url::parse(source)
            .map_err(|e| RunError::Internal(format!("invalid HTTP pull source '{source}': {e}")))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(RunError::Internal(format!("HTTP pull source must not include URL credentials: {source}")));
        }
        return Ok(crunch_store::PullSource::Http(url));
    }
    if source.contains("://") {
        return Err(RunError::Internal(format!(
            "unsupported pull source URL scheme in '{source}'; only http:// and https:// are supported"
        )));
    }
    Ok(crunch_store::PullSource::Directory(std::path::PathBuf::from(source)))
}

fn parse_http_pull_paths(
    path_selectors: &[String],
    store_dir: &str,
) -> Result<Vec<nix_compat::store_path::StorePath<String>>, RunError> {
    let mut parsed_paths = Vec::with_capacity(path_selectors.len());
    for selector in path_selectors {
        let store_path =
            nix_compat::store_path::StorePath::from_absolute_path_with_prefix(selector.as_bytes(), store_dir).map_err(
                |_| {
                    RunError::Internal(format!(
                        "HTTP pull requires explicit logical store paths under {store_dir}; got '{selector}'"
                    ))
                },
            )?;
        parsed_paths.push(store_path);
    }
    Ok(parsed_paths)
}

struct StorePullRequest<'a> {
    source_url: &'a str,
    is_all: bool,
    is_closure: bool,
    is_trust_unsigned: bool,
    explicit_trusted_public_keys: &'a [String],
    paths: &'a [String],
    state_dir: &'a Path,
}

async fn cmd_store_pull(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    request: StorePullRequest<'_>,
) -> Result<(), RunError> {
    let pull_source = validate_pull_request(&request)?;
    let options = resolve_pull_options(&request, store.backend())?;
    let leaf = StoreLeaf::Pull {
        closure: request.is_closure,
        http: matches!(&pull_source, crunch_store::PullSource::Http(_)),
    };
    let pull_evidence = execute_store_port(plan, leaf, execute_pull(store, pull_source, &request, &options)).await?;
    let (report, root_admitted, expected_paths) = match &pull_evidence {
        StorePullEvidence::Explicit(report) => {
            (report, None, matches!(leaf, StoreLeaf::Pull { http: true, .. }).then_some(request.paths.len()))
        }
        StorePullEvidence::Closure(report) => {
            (&report.pull, Some(report.roots_admitted), Some(report.plan.members.len()))
        }
    };
    let is_readback_matching = readback_path_metadata(
        &store.output_lookup(),
        &store.build_service_store(),
        report
            .paths
            .iter()
            .map(|path| (path.store_path.as_str(), path.nar_size, path.nar_hash_hex.as_str())),
    )
    .await?;
    let classification = classify_store_facts(plan, StoreFacts::Pull {
        imported: report.imported_count,
        rows: report.paths.len(),
        skipped: u64::from(report.skipped_already_present_count)
            + u64::from(report.skipped_untrusted_count)
            + u64::from(report.skipped_hash_mismatch_count)
            + u64::from(report.skipped_missing_nar_count)
            + u64::from(report.skipped_parse_error_count)
            + u64::from(report.skipped_store_dir_mismatch_count),
        expected_paths,
        payload_bytes: report.total_nar_bytes,
        row_bytes: report.paths.iter().try_fold(0_u64, |sum, path| sum.checked_add(path.nar_size)),
        invalid_rows: report.paths.iter().filter(|path| path.store_path.is_empty()).count(),
        readback_matches: is_readback_matching,
        root_admitted,
    });
    let failure = match classification {
        Ok(()) => None,
        Err(StoreFactFailure::ClosureRootNotAdmitted) => match &pull_evidence {
            StorePullEvidence::Closure(report) => Some(RunError::Build(format!(
                "closure pull did not admit every seed root: {}",
                report.plan.roots.join(",")
            ))),
            StorePullEvidence::Explicit(_) => {
                return Err(RunError::Internal("explicit pull cannot produce a closure classification".to_string()));
            }
        },
        Err(error) => return Err(RunError::Internal(format!("store pull observations were inconsistent: {error:?}"))),
    };
    print_pull_evidence(&pull_evidence);
    failure.map_or(Ok(()), Err)
}

fn validate_pull_request(request: &StorePullRequest<'_>) -> Result<crunch_store::PullSource, RunError> {
    let pull_source = parse_pull_source(request.source_url)?;
    if matches!(&pull_source, crunch_store::PullSource::Http(_)) && request.is_all {
        return Err(RunError::Internal("--all is not supported for HTTP caches; specify paths explicitly".to_string()));
    }
    if request.is_closure && !matches!(&pull_source, crunch_store::PullSource::Http(_)) {
        return Err(RunError::Internal("--closure is supported only for HTTP caches".to_string()));
    }
    if request.is_closure && request.paths.is_empty() {
        return Err(RunError::Internal("--closure requires at least one explicit logical store path".to_string()));
    }
    if request.paths.is_empty() && !request.is_all {
        let detail = if matches!(&pull_source, crunch_store::PullSource::Http(_)) {
            "HTTP pull requires explicit store path selectors"
        } else {
            "provide store paths or use --all"
        };
        return Err(RunError::Internal(detail.to_string()));
    }
    if let crunch_store::PullSource::Directory(source_dir) = &pull_source
        && !source_dir.exists()
    {
        return Err(RunError::Internal(format!("pull source directory does not exist: {}", source_dir.display())));
    }
    debug_assert!(request.is_all || !request.paths.is_empty());
    debug_assert!(request.state_dir.components().next().is_some());
    Ok(pull_source)
}

fn resolve_pull_options(
    request: &StorePullRequest<'_>,
    backend: crunch_store::StoreBackend,
) -> Result<crunch_store::PullOptions, RunError> {
    let parsed_explicit = parse_trusted_public_keys(request.explicit_trusted_public_keys)?;
    let configured_keys = load_configured_trusted_public_keys(parsed_explicit.as_deref(), request.state_dir)?;
    let trusted_public_keys = if backend == crunch_store::StoreBackend::Casita {
        configured_keys.unwrap_or_default()
    } else {
        let keypair = load_or_generate_signing_keypair(None, request.state_dir, true)?;
        crunch_build::build_trusted_keys(&keypair, configured_keys.as_deref())
    };
    Ok(crunch_store::PullOptions {
        trust_unsigned: request.is_trust_unsigned,
        trusted_public_keys,
    })
}

enum StorePullEvidence {
    Explicit(crunch_store::PullReport),
    Closure(Box<crunch_store::HttpClosurePullReport>),
}

async fn execute_pull(
    store: &crunch_store::StoreHandle,
    pull_source: crunch_store::PullSource,
    request: &StorePullRequest<'_>,
    options: &crunch_store::PullOptions,
) -> Result<StorePullEvidence, RunError> {
    match pull_source {
        crunch_store::PullSource::Directory(source_dir) => {
            let paths_filter = (!request.is_all).then(|| request.paths.to_vec());
            crunch_store::import_paths_from_cache_dir(store, &source_dir, paths_filter.as_deref(), options)
                .await
                .map(StorePullEvidence::Explicit)
                .map_err(|error| RunError::Internal(format!("pull: {error}")))
        }
        crunch_store::PullSource::Http(cache_url) => {
            let requested_paths = parse_http_pull_paths(request.paths, store.store_dir())?;
            execute_http_pull(store, &cache_url, &requested_paths, request.is_closure, options).await
        }
    }
}

async fn execute_http_pull(
    store: &crunch_store::StoreHandle,
    cache_url: &url::Url,
    requested_paths: &[nix_compat::store_path::StorePath<String>],
    is_closure: bool,
    options: &crunch_store::PullOptions,
) -> Result<StorePullEvidence, RunError> {
    if is_closure {
        if requested_paths.is_empty() {
            return Err(RunError::Internal("closure roots disappeared after validation".to_string()));
        }
        return crunch_store::import_http_cache_closures(
            store,
            cache_url,
            requested_paths,
            options,
            default_http_closure_limits(),
        )
        .await
        .map(Box::new)
        .map(StorePullEvidence::Closure)
        .map_err(|error| RunError::Internal(format!("pull closure: {error}")));
    }
    crunch_store::import_paths_from_http_cache(store, cache_url, requested_paths, options)
        .await
        .map(StorePullEvidence::Explicit)
        .map_err(|error| RunError::Internal(format!("pull: {error}")))
}

fn print_pull_evidence(evidence: &StorePullEvidence) {
    match evidence {
        StorePullEvidence::Explicit(report) => print_pull_report(report),
        StorePullEvidence::Closure(report) => {
            println!(
                "CLOSURE plan_blake3={} members={} reused={} roots={} admitted={}",
                report.plan.plan_blake3,
                report.plan.members.len(),
                report.reused_complete_count,
                report.plan.roots.join(","),
                report.roots_admitted,
            );
            print_pull_report(&report.pull);
        }
    }
}

fn print_pull_report(report: &crunch_store::PullReport) {
    debug_assert_eq!(u32::try_from(report.paths.len()).ok(), Some(report.imported_count));
    debug_assert!(report.paths.iter().all(|path| !path.store_path.is_empty()));
    for pulled in &report.paths {
        println!("PULL {}", pulled.store_path);
    }
    if report.skipped_untrusted_count > 0 {
        eprintln!(
            "warning: {} path(s) skipped (untrusted signature, use --trust-unsigned to include)",
            report.skipped_untrusted_count
        );
    }
    if report.skipped_store_dir_mismatch_count > 0 {
        eprintln!(
            "warning: {} path(s) skipped (store directory prefix mismatch)",
            report.skipped_store_dir_mismatch_count
        );
    }
    eprintln!(
        "imported={} skipped_present={} skipped_untrusted={} skipped_hash_mismatch={} skipped_missing_nar={} skipped_parse_error={} nar_bytes={}",
        report.imported_count,
        report.skipped_already_present_count,
        report.skipped_untrusted_count,
        report.skipped_hash_mismatch_count,
        report.skipped_missing_nar_count,
        report.skipped_parse_error_count,
        report.total_nar_bytes,
    );
}

async fn cmd_store_composition(
    action: crate::StoreCompositionAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    match action {
        crate::StoreCompositionAction::Plan { from } => {
            let plan = context.plan.operation;
            let (request, prepared) = execute_store_port(plan, StoreLeaf::CompositionPlan, async {
                let request = read_composition_request(&from)?;
                let prepared = crunch_store::plan_composition_request(&request)
                    .map_err(|error| RunError::Internal(error.to_string()))?;
                Ok((request, prepared))
            })
            .await?;
            classify_store_result(plan, StoreFacts::Composition {
                requested_bindings: request.plan.bindings.len(),
                bindings: prepared.bindings.len(),
                requested_decisions: request.plan.collision_decisions.len(),
                decisions: prepared.collision_decisions.len(),
                identity_matches: !prepared.plan_ref.is_empty() && !prepared.realization_policy_ref.is_empty(),
                readback_matches: prepared.realization_policy == request.realization_policy,
            })?;
            print_composition_plan(&prepared, context.is_json_output)
        }
        crate::StoreCompositionAction::Realize { from, receipt_out } => {
            let plan = context.plan.operation;
            let request = read_composition_request(&from)?;
            let prepared = crunch_store::plan_composition_request(&request)
                .map_err(|error| RunError::Internal(error.to_string()))?;
            let _guard = store_mutation_guard(context, "mantle store composition realize")?;
            let store = open_store_under_guard(context, &_guard).await?;
            let receipt = execute_store_port(plan, StoreLeaf::CompositionRealize, async {
                let receipt = crunch_store::realize_composition(&store, &request)
                    .await
                    .map_err(|error| RunError::Internal(error.to_string()))?;
                crate::source_bundle::write_json_atomically(&receipt_out, &receipt, "composition realization receipt")?;
                Ok(receipt)
            })
            .await?;
            let receipt_bytes = fs::read(&receipt_out)
                .map_err(|error| RunError::Internal(format!("reading composition realization receipt: {error}")))?;
            let persisted: crunch_composition_core::RealizationReceipt = serde_json::from_slice(&receipt_bytes)
                .map_err(|error| RunError::Internal(format!("parsing composition realization receipt: {error}")))?;
            let digest_bytes = data_encoding::HEXLOWER
                .decode(receipt.resulting_root.digest_blake3.as_bytes())
                .map_err(|error| RunError::Internal(format!("reading composition root digest: {error}")))?;
            let digest = snix_castore::B3Digest::try_from(digest_bytes.as_slice())
                .map_err(|error| RunError::Internal(format!("reading composition root digest: {error}")))?;
            let root = snix_castore::Node::Directory {
                digest,
                size: receipt.resulting_root.size,
            };
            let is_complete = store
                .castore_has_complete_content(&root)
                .await
                .map_err(|error| RunError::Internal(format!("reading composition root: {error}")))?;
            classify_store_result(plan, StoreFacts::Composition {
                requested_bindings: request.plan.bindings.len(),
                bindings: prepared.bindings.len(),
                requested_decisions: request.plan.collision_decisions.len(),
                decisions: prepared.collision_decisions.len(),
                identity_matches: receipt.plan_ref == prepared.plan_ref
                    && receipt.realization_policy_ref == prepared.realization_policy_ref,
                readback_matches: receipt == persisted && is_complete,
            })?;
            print_composition_receipt(&receipt, context.is_json_output)
        }
    }
}

fn read_composition_request(path: &Path) -> Result<crunch_composition_core::CompositionRequest, RunError> {
    let file = fs::File::open(path)
        .map_err(|error| RunError::Internal(format!("opening composition request {}: {error}", path.display())))?;
    let mut bytes = Vec::with_capacity(COMPOSITION_REQUEST_INITIAL_CAPACITY);
    file.take(COMPOSITION_REQUEST_READ_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|error| RunError::Internal(format!("reading composition request {}: {error}", path.display())))?;
    let byte_len = u64::try_from(bytes.len())
        .map_err(|_| RunError::Internal("composition request byte length exceeds u64".to_string()))?;
    if byte_len > COMPOSITION_REQUEST_BYTES_MAX {
        return Err(RunError::Internal(format!("composition request exceeds {COMPOSITION_REQUEST_BYTES_MAX} bytes")));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| RunError::Internal(format!("parsing composition request {}: {error}", path.display())))
}

fn print_composition_plan(
    prepared: &crunch_composition_core::PreparedComposition,
    is_json_output: bool,
) -> Result<(), RunError> {
    if is_json_output {
        return print_json_report(prepared, "serializing composition plan");
    }
    println!(
        "COMPOSITION_PLAN plan_ref={} policy_ref={} bindings={} decisions={} experimental=true",
        prepared.plan_ref,
        prepared.realization_policy_ref,
        prepared.bindings.len(),
        prepared.collision_decisions.len(),
    );
    Ok(())
}

fn print_composition_receipt(
    receipt: &crunch_composition_core::RealizationReceipt,
    is_json_output: bool,
) -> Result<(), RunError> {
    if is_json_output {
        return print_json_report(receipt, "serializing composition receipt");
    }
    println!(
        "COMPOSITION_ROOT plan_ref={} policy_ref={} root={} receipt_ref={} experimental=true",
        receipt.plan_ref, receipt.realization_policy_ref, receipt.resulting_root.digest_blake3, receipt.receipt_ref,
    );
    Ok(())
}

async fn cmd_store_archive(
    action: crate::StoreArchiveAction,
    context: StoreCommandContext<'_>,
) -> Result<(), RunError> {
    match action {
        crate::StoreArchiveAction::Export {
            format,
            to,
            all,
            trust_unsigned,
            paths,
        } => {
            if format == crate::StoreArchiveFormat::NarioV2 {
                return Err(RunError::Internal(
                    "nario-v2 export is unsupported; list and import are read-only compatibility operations"
                        .to_string(),
                ));
            }
            let store = open_store(context).await?;
            cmd_store_archive_export(&store, context.plan, StoreArchiveExportRequest {
                destination: &to,
                is_all: all,
                is_trust_unsigned: trust_unsigned,
                paths: &paths,
                is_json_output: context.is_json_output,
            })
            .await
        }
        crate::StoreArchiveAction::Import {
            format,
            from,
            trust_unsigned,
            trusted_public_keys,
            no_materialize,
        } => {
            let _guard = store_mutation_guard(context, "mantle store archive import")?;
            let store = open_store_under_guard(context, &_guard).await?;
            cmd_store_archive_import(&store, context.plan.operation, StoreArchiveImportRequest {
                format,
                source: &from,
                is_trust_unsigned: trust_unsigned,
                explicit_trusted_public_keys: &trusted_public_keys,
                is_materialize: !no_materialize,
                state_dir: context.state_dir,
                is_json_output: context.is_json_output,
            })
            .await
        }
        crate::StoreArchiveAction::List { format, from } => {
            cmd_store_archive_list(context.plan.operation, format, &from, context.is_json_output).await
        }
    }
}

struct StoreArchiveExportRequest<'a> {
    destination: &'a Path,
    is_all: bool,
    is_trust_unsigned: bool,
    paths: &'a [String],
    is_json_output: bool,
}

async fn write_store_archive_to_destination(
    store: &crunch_store::StoreHandle,
    selected: &[crunch_store::PathInfo],
    destination: &Path,
    is_archive_stdout: bool,
    options: &crunch_store::ArchiveExportOptions,
) -> Result<crunch_store::ArchiveExportReport, RunError> {
    if is_archive_stdout {
        let mut stdout = tokio::io::stdout();
        return crunch_store::export_store_archive(store, selected, &mut stdout, options)
            .await
            .map_err(|e| RunError::Internal(format!("archive export: {e}")));
    }
    let file = tokio::fs::File::create(destination)
        .await
        .map_err(|e| RunError::Internal(format!("creating archive {}: {e}", destination.display())))?;
    let mut writer = tokio::io::BufWriter::new(file);
    crunch_store::export_store_archive(store, selected, &mut writer, options)
        .await
        .map_err(|e| RunError::Internal(format!("archive export: {e}")))
}

fn classify_archive_export_result(
    plan: StorePlan,
    selected: &[crunch_store::PathInfo],
    archive_write_summary: &crunch_store::ArchiveExportReport,
) -> Result<(), RunError> {
    // The exporter flushes its writer before returning. Reconcile its actual
    // record/payload accounting with the selected inputs; do not reopen output
    // streams or impose a new read-permission requirement on write-only files.
    let exported_paths: std::collections::HashMap<_, _> =
        archive_write_summary.paths.iter().map(|path| (path.store_path.as_str(), path)).collect();
    let is_selected_content_matching = selected.iter().all(|selected| {
        exported_paths.get(selected.store_path.to_string().as_str()).is_some_and(|exported| {
            exported.nar_size == selected.nar_size && nar_hash_matches(&selected.nar_sha256, &exported.nar_sha256_hex)
        })
    });
    classify_store_result(plan, StoreFacts::Archive {
        reported: archive_write_summary.exported_count,
        rows: archive_write_summary.paths.len(),
        invalid_rows: archive_write_summary.paths.iter().filter(|path| path.store_path.is_empty()).count(),
        payload_bytes: archive_write_summary.total_payload_bytes,
        row_bytes: archive_write_summary.paths.iter().try_fold(0_u64, |sum, path| sum.checked_add(path.nar_size)),
        content_matches: is_selected_content_matching,
    })
}

async fn cmd_store_archive_export(
    store: &crunch_store::StoreHandle,
    plans: StoreCommandPlan,
    request: StoreArchiveExportRequest<'_>,
) -> Result<(), RunError> {
    if request.paths.is_empty() && !request.is_all {
        return Err(RunError::Internal("provide store paths or use --all".to_string()));
    }
    let selection = plans.selection.ok_or_else(|| RunError::Internal("archive selection plan missing".to_string()))?;
    let selected = execute_store_port(selection, StoreLeaf::ArchiveSelection, async {
        if request.is_all {
            collect_all_pathinfos(store).await
        } else {
            collect_matching_pathinfos(store, request.paths).await
        }
    })
    .await?;
    classify_store_result(selection, StoreFacts::Rows {
        rows: selected.len(),
        invalid_rows: selected.iter().filter(|path| path.store_path.name().is_empty()).count(),
    })?;
    if selected.is_empty() {
        return Err(RunError::Internal("no matching paths found".to_string()));
    }
    debug_assert!(request.is_all || !request.paths.is_empty());
    debug_assert!(!selected.is_empty());
    let options = crunch_store::ArchiveExportOptions {
        trust_unsigned: request.is_trust_unsigned,
    };
    let is_archive_stdout = is_stdio_path(request.destination);
    if is_archive_stdout && request.is_json_output {
        return Err(RunError::Internal("--json cannot be combined with archive export --to -".to_string()));
    }
    let archive_write_summary = execute_store_port(
        plans.operation,
        StoreLeaf::ArchiveExport {
            stdio: is_archive_stdout,
        },
        write_store_archive_to_destination(store, &selected, request.destination, is_archive_stdout, &options),
    )
    .await?;
    classify_archive_export_result(plans.operation, &selected, &archive_write_summary)?;
    if is_archive_stdout {
        eprintln!(
            "exported={} payload_bytes={}",
            archive_write_summary.exported_count, archive_write_summary.total_payload_bytes
        );
        return Ok(());
    }
    print_archive_export_report(&archive_write_summary, request.is_json_output)
}

struct StoreArchiveImportRequest<'a> {
    format: crate::StoreArchiveFormat,
    source: &'a Path,
    is_trust_unsigned: bool,
    explicit_trusted_public_keys: &'a [String],
    is_materialize: bool,
    state_dir: &'a Path,
    is_json_output: bool,
}

async fn cmd_store_archive_import_nario(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    request: &StoreArchiveImportRequest<'_>,
    trusted_public_keys: Vec<nix_compat::narinfo::VerifyingKey>,
) -> Result<(), RunError> {
    if trusted_public_keys.len() > crunch_store::NARIO_V2_TRUSTED_KEYS_MAX {
        return Err(RunError::Internal(format!(
            "Nario trusted key count exceeds {}",
            crunch_store::NARIO_V2_TRUSTED_KEYS_MAX
        )));
    }
    let options = crunch_store::NarioV2ImportOptions {
        trust_unsigned: request.is_trust_unsigned,
        trusted_public_keys,
        materialize: request.is_materialize,
    };
    let report = execute_store_port(
        plan,
        StoreLeaf::ArchiveImport {
            nario: true,
            stdio: is_stdio_path(request.source),
        },
        async {
            let result = if is_stdio_path(request.source) {
                let mut stdin = tokio::io::stdin();
                crunch_store::import_nario_v2(store, &mut stdin, &options).await
            } else {
                let file = tokio::fs::File::open(request.source)
                    .await
                    .map_err(|e| RunError::Internal(format!("opening archive {}: {e}", request.source.display())))?;
                let mut reader = tokio::io::BufReader::new(file);
                crunch_store::import_nario_v2(store, &mut reader, &options).await
            };
            result.map_err(|e| RunError::Internal(format!("nario-v2 archive import: {e}")))
        },
    )
    .await?;
    let is_readback_matching = readback_path_metadata(
        &store.output_lookup(),
        &store.build_service_store(),
        report
            .paths
            .iter()
            .map(|path| (path.store_path.as_str(), path.nar_size, path.nar_sha256_hex.as_str())),
    )
    .await?;
    let reported = report
        .imported_count
        .checked_add(report.skipped_already_present_count)
        .ok_or_else(|| RunError::Internal("Nario import count overflow".to_string()))?;
    classify_store_result(plan, StoreFacts::Archive {
        reported,
        rows: report.paths.len(),
        invalid_rows: report.paths.iter().filter(|path| !path.store_path.starts_with(report.store_prefix)).count(),
        payload_bytes: report.total_nar_bytes,
        row_bytes: report.paths.iter().try_fold(0_u64, |sum, path| sum.checked_add(path.nar_size)),
        content_matches: is_readback_matching,
    })?;
    print_nario_import_report(&report, request.is_json_output)
}

async fn cmd_store_archive_import_mantle(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    request: &StoreArchiveImportRequest<'_>,
    trusted_public_keys: Vec<nix_compat::narinfo::VerifyingKey>,
) -> Result<(), RunError> {
    let options = crunch_store::ArchiveImportOptions {
        trust_unsigned: request.is_trust_unsigned,
        trusted_public_keys,
        materialize: request.is_materialize,
    };
    let report = execute_store_port(
        plan,
        StoreLeaf::ArchiveImport {
            nario: false,
            stdio: is_stdio_path(request.source),
        },
        async {
            let result = if is_stdio_path(request.source) {
                let mut stdin = tokio::io::stdin();
                crunch_store::import_store_archive(store, &mut stdin, &options).await
            } else {
                let file = tokio::fs::File::open(request.source)
                    .await
                    .map_err(|e| RunError::Internal(format!("opening archive {}: {e}", request.source.display())))?;
                let mut reader = tokio::io::BufReader::new(file);
                crunch_store::import_store_archive(store, &mut reader, &options).await
            };
            result.map_err(|e| RunError::Internal(format!("archive import: {e}")))
        },
    )
    .await?;
    let is_readback_matching = readback_path_metadata(
        &store.output_lookup(),
        &store.build_service_store(),
        report
            .paths
            .iter()
            .map(|path| (path.store_path.as_str(), path.nar_size, path.nar_sha256_hex.as_str())),
    )
    .await?;
    classify_store_result(plan, StoreFacts::Archive {
        reported: report.imported_count,
        rows: report.paths.len(),
        invalid_rows: report.paths.iter().filter(|path| path.store_path.is_empty()).count(),
        payload_bytes: report.total_payload_bytes,
        row_bytes: report.paths.iter().try_fold(0_u64, |sum, path| sum.checked_add(path.nar_size)),
        content_matches: is_readback_matching,
    })?;
    print_archive_import_report(&report, request.is_json_output)
}

async fn cmd_store_archive_import(
    store: &crunch_store::StoreHandle,
    plan: StorePlan,
    request: StoreArchiveImportRequest<'_>,
) -> Result<(), RunError> {
    let trusted_public_keys =
        resolve_store_verify_keys(None, request.explicit_trusted_public_keys, request.state_dir, store.backend())?;
    debug_assert!(u32::try_from(trusted_public_keys.len()).is_ok());
    if request.format == crate::StoreArchiveFormat::NarioV2 {
        return cmd_store_archive_import_nario(store, plan, &request, trusted_public_keys).await;
    }
    cmd_store_archive_import_mantle(store, plan, &request, trusted_public_keys).await
}

async fn cmd_store_archive_list_nario(plan: StorePlan, source: &Path, is_json_output: bool) -> Result<(), RunError> {
    let report = execute_store_port(
        plan,
        StoreLeaf::ArchiveList {
            nario: true,
            stdio: is_stdio_path(source),
        },
        async {
            let result = if is_stdio_path(source) {
                let mut stdin = tokio::io::stdin();
                crunch_store::list_nario_v2(&mut stdin).await
            } else {
                let file = tokio::fs::File::open(source)
                    .await
                    .map_err(|e| RunError::Internal(format!("opening archive {}: {e}", source.display())))?;
                let mut reader = tokio::io::BufReader::new(file);
                crunch_store::list_nario_v2(&mut reader).await
            };
            result.map_err(|e| RunError::Internal(format!("nario-v2 archive list: {e}")))
        },
    )
    .await?;
    classify_store_result(plan, StoreFacts::Archive {
        reported: report.record_count,
        rows: report.paths.len(),
        invalid_rows: report.paths.iter().filter(|path| !path.store_path.starts_with(report.store_prefix)).count(),
        payload_bytes: report.total_nar_bytes,
        row_bytes: report.paths.iter().try_fold(0_u64, |sum, path| sum.checked_add(path.nar_size)),
        content_matches: report.archive_blake3.len() == BLAKE3_HEX_BYTES,
    })?;
    print_nario_list_report(&report, is_json_output)
}

async fn cmd_store_archive_list(
    plan: StorePlan,
    format: crate::StoreArchiveFormat,
    source: &Path,
    is_json_output: bool,
) -> Result<(), RunError> {
    if format == crate::StoreArchiveFormat::NarioV2 {
        return cmd_store_archive_list_nario(plan, source, is_json_output).await;
    }
    let report = execute_store_port(
        plan,
        StoreLeaf::ArchiveList {
            nario: false,
            stdio: is_stdio_path(source),
        },
        async {
            let result = if is_stdio_path(source) {
                let mut stdin = tokio::io::stdin();
                crunch_store::list_store_archive(&mut stdin).await
            } else {
                let file = tokio::fs::File::open(source)
                    .await
                    .map_err(|e| RunError::Internal(format!("opening archive {}: {e}", source.display())))?;
                let mut reader = tokio::io::BufReader::new(file);
                crunch_store::list_store_archive(&mut reader).await
            };
            result.map_err(|e| RunError::Internal(format!("archive list: {e}")))
        },
    )
    .await?;
    classify_store_result(plan, StoreFacts::Archive {
        reported: report.record_count,
        rows: report.paths.len(),
        invalid_rows: report
            .paths
            .iter()
            .filter(|path| {
                path.store_path.is_empty()
                    || usize::try_from(path.reference_count).ok() != Some(path.references.len())
                    || usize::try_from(path.signature_count).ok() != Some(path.signatures.len())
            })
            .count(),
        payload_bytes: report.total_payload_bytes,
        row_bytes: report.paths.iter().try_fold(0_u64, |sum, path| sum.checked_add(path.nar_size)),
        content_matches: !report.store_prefix.is_empty(),
    })?;
    print_archive_list_report(&report, is_json_output)
}

fn print_archive_export_report(
    report: &crunch_store::ArchiveExportReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    if is_json_output {
        return print_json_report(report, "serializing archive export report");
    }
    for path in &report.paths {
        println!("ARCHIVE_EXPORT {} nar_size={} nar_sha256={}", path.store_path, path.nar_size, path.nar_sha256_hex);
    }
    eprintln!("exported={} payload_bytes={}", report.exported_count, report.total_payload_bytes);
    Ok(())
}

fn print_archive_import_report(
    report: &crunch_store::ArchiveImportReport,
    is_json_output: bool,
) -> Result<(), RunError> {
    if is_json_output {
        return print_json_report(report, "serializing archive import report");
    }
    for path in &report.paths {
        println!("ARCHIVE_IMPORT {} nar_size={} nar_sha256={}", path.store_path, path.nar_size, path.nar_sha256_hex);
    }
    eprintln!(
        "imported={} skipped_present={} payload_bytes={}",
        report.imported_count, report.skipped_already_present_count, report.total_payload_bytes
    );
    Ok(())
}

fn print_nario_import_report(report: &crunch_store::NarioV2ImportReport, is_json_output: bool) -> Result<(), RunError> {
    if is_json_output {
        return print_json_report(report, "serializing Nario v2 import report");
    }
    for path in &report.paths {
        println!("NARIO_IMPORT {} nar_size={} nar_sha256={}", path.store_path, path.nar_size, path.nar_sha256_hex);
    }
    eprintln!(
        "format={} producer_revision={} imported={} skipped_present={} nar_bytes={} archive_blake3={}",
        report.format,
        report.producer_revision,
        report.imported_count,
        report.skipped_already_present_count,
        report.total_nar_bytes,
        report.archive_blake3
    );
    Ok(())
}

fn print_nario_list_report(report: &crunch_store::NarioV2ListReport, is_json_output: bool) -> Result<(), RunError> {
    if is_json_output {
        return print_json_report(report, "serializing Nario v2 list report");
    }
    println!(
        "format={} producer={} revision={} direction={} store_prefix={} records={} nar_bytes={} archive_blake3={}",
        report.format,
        report.producer_version,
        report.producer_revision,
        report.supported_direction,
        report.store_prefix,
        report.record_count,
        report.total_nar_bytes,
        report.archive_blake3
    );
    for path in &report.paths {
        println!(
            "NARIO_PATH {} nar_size={} refs={} signatures={} ca={}",
            path.store_path,
            path.nar_size,
            path.references.len(),
            path.signatures.len(),
            path.ca.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

fn print_archive_list_report(report: &crunch_store::ArchiveListReport, is_json_output: bool) -> Result<(), RunError> {
    debug_assert!(!report.store_prefix.is_empty());
    debug_assert!(u32::try_from(report.paths.len()).is_ok());
    if is_json_output {
        return print_json_report(report, "serializing archive list report");
    }
    println!(
        "format={} store_prefix={} records={} payload_bytes={} compatibility={}",
        crunch_store::ARCHIVE_FORMAT_NAME,
        report.store_prefix,
        report.record_count,
        report.total_payload_bytes,
        report.compatibility
    );
    for path in &report.paths {
        println!(
            "ARCHIVE_PATH {} nar_size={} refs={} signatures={} ca={} root={} blake3={}",
            path.store_path,
            path.nar_size,
            path.reference_count,
            path.signature_count,
            path.ca.as_deref().unwrap_or("-"),
            path.root,
            path.payload_blake3
        );
    }
    Ok(())
}

fn print_json_report(report: &impl Serialize, context: &str) -> Result<(), RunError> {
    let rendered = serde_json::to_string_pretty(report).map_err(|e| RunError::Internal(format!("{context}: {e}")))?;
    println!("{rendered}");
    Ok(())
}

fn is_stdio_path(path: &Path) -> bool {
    path == Path::new("-")
}

async fn collect_all_pathinfos(
    store: &crunch_store::StoreHandle,
) -> Result<Vec<snix_store::path_info::PathInfo>, RunError> {
    store
        .store_list_pathinfos_bounded(PATHINFO_SCAN_COUNT_MAX)
        .await
        .map_err(|err| RunError::Internal(err.to_string()))
}

async fn collect_matching_pathinfos(
    store: &crunch_store::StoreHandle,
    selectors: &[String],
) -> Result<Vec<snix_store::path_info::PathInfo>, RunError> {
    if selectors.is_empty() || selectors.iter().any(String::is_empty) {
        return Err(RunError::Internal("matching path selectors must be non-empty".to_string()));
    }
    debug_assert!(!selectors.is_empty());
    debug_assert!(selectors.iter().all(|selector| !selector.is_empty()));
    let all = collect_all_pathinfos(store).await?;
    let results = all
        .into_iter()
        .filter(|path_info| {
            let store_path = path_info.store_path.to_string();
            selectors.iter().any(|selector| store_path.contains(selector.as_str()))
        })
        .collect();
    Ok(results)
}

struct StoreAddPathOptions<'a> {
    explicit_name: Option<&'a str>,
    export: bool,
    assert_static_elf64: bool,
    verify_elf_arch: Option<crunch_store::Elf64TargetArch>,
    stamp_provenance: bool,
    source_path: &'a Path,
}

const ADD_PATH_PROVENANCE_SANDBOX_PROFILE: &str = "mantle-store-add-path-ingest-v1";
const ADD_PATH_HASH_BUFFER_BYTES: usize = 65_536;

async fn cmd_store_add_path_action(
    context: StoreCommandContext<'_>,
    options: StoreAddPathOptions<'_>,
) -> Result<(), RunError> {
    crunch_store::validate_source_path_no_traversal(options.source_path)
        .map_err(|error| RunError::Build(format!("{error}")))?;
    let resolved_name = resolve_add_path_name(options.explicit_name, options.source_path)?;
    crunch_store::validate_nix_store_name(&resolved_name).map_err(|error| RunError::Build(format!("{error}")))?;
    if options.assert_static_elf64 {
        let _report = crunch_store::verify_static_elf64_staged_path(options.source_path)
            .map_err(|error| RunError::Build(format!("store add-path --assert-static-elf64 failed: {error}")))?;
    }
    if let Some(expected_arch) = options.verify_elf_arch {
        let _report = crunch_store::verify_elf_arch_staged_path(options.source_path, expected_arch)
            .map_err(|error| RunError::Build(format!("store add-path --verify-elf-arch failed: {error}")))?;
    }

    let staged_copy = if options.stamp_provenance {
        Some(stage_and_stamp_provenance_copy(options.source_path, &resolved_name, context.state_dir)?)
    } else {
        None
    };
    let ingest_source_path = staged_copy.as_ref().map_or(options.source_path, |(_, path)| path.as_path());

    let guard = store_mutation_guard(context, "store-add-path")?;
    let store = open_store_under_guard(context, &guard).await?;
    let result = crunch_store::add_path_to_store(&store, &crunch_store::AddPathRequest {
        source_path: ingest_source_path,
        name: &resolved_name,
        export: options.export,
        assert_static_elf64: options.assert_static_elf64,
        verify_elf_arch: options.verify_elf_arch,
        signing_key: None,
    })
    .await
    .map_err(|error| RunError::Build(format!("store add-path failed: {error}")))?;

    if context.is_json_output {
        let json = serde_json::to_string_pretty(&result)
            .map_err(|error| RunError::Internal(format!("serializing store add-path JSON: {error}")))?;
        println!("{json}");
    } else {
        println!("{}", result.store_path);
    }
    Ok(())
}

fn stage_and_stamp_provenance_copy(
    source_path: &Path,
    resolved_name: &str,
    state_dir: &Path,
) -> Result<(tempfile::TempDir, PathBuf), RunError> {
    let meta = std::fs::symlink_metadata(source_path).map_err(|error| {
        RunError::Build(format!(
            "store add-path --stamp-provenance cannot inspect '{}': {error}",
            source_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(RunError::Build(format!(
            "store add-path --stamp-provenance rejected root symlink '{}'",
            source_path.display()
        )));
    }
    let temp_dir = tempfile::Builder::new()
        .prefix("mantle-add-path-stamp-")
        .tempdir()
        .map_err(|error| RunError::Internal(format!("creating staging copy for --stamp-provenance: {error}")))?;
    let staged_root = temp_dir.path().join("staged");

    if meta.file_type().is_file() {
        copy_file_preserving_mode(source_path, &staged_root)?;
    } else if meta.file_type().is_dir() {
        copy_dir_tree_contained(source_path, &staged_root)?;
    } else {
        return Err(RunError::Build(format!(
            "store add-path --stamp-provenance requires a regular file or directory: '{}'",
            source_path.display()
        )));
    }

    let keypair = crate::signing_key::load_or_generate_signing_keypair(None, state_dir, false)?;
    let built_at_unix_s = crate::binary_provenance_verify::resolve_deterministic_built_at_unix_s();
    let stamped_count = stamp_staged_elf64_binaries(&staged_root, resolved_name, &keypair, built_at_unix_s)?;
    if stamped_count == 0 {
        return Err(RunError::Build(format!(
            "store add-path --stamp-provenance found zero ELF64 binaries to stamp in '{}'",
            source_path.display()
        )));
    }
    Ok((temp_dir, staged_root))
}

fn copy_file_preserving_mode(src: &Path, dst: &Path) -> Result<(), RunError> {
    std::fs::copy(src, dst).map_err(|error| {
        RunError::Build(format!("staging copy '{}' -> '{}': {error}", src.display(), dst.display()))
    })?;
    let perms = std::fs::metadata(src)
        .map_err(|error| RunError::Build(format!("reading mode of '{}': {error}", src.display())))?
        .permissions();
    std::fs::set_permissions(dst, perms)
        .map_err(|error| RunError::Build(format!("setting mode on '{}': {error}", dst.display())))?;
    Ok(())
}

fn copy_dir_tree_contained(src_root: &Path, dst_root: &Path) -> Result<(), RunError> {
    let canonical_root = std::fs::canonicalize(src_root).map_err(|error| {
        RunError::Build(format!("canonicalizing '{}' for --stamp-provenance: {error}", src_root.display()))
    })?;
    std::fs::create_dir_all(dst_root)
        .map_err(|error| RunError::Internal(format!("creating staging dir '{}': {error}", dst_root.display())))?;

    let mut stack: Vec<(PathBuf, PathBuf, usize)> = vec![(src_root.to_path_buf(), dst_root.to_path_buf(), 0)];
    let mut visited: usize = 0;
    while let Some((src_dir, dst_dir, depth)) = stack.pop() {
        if depth > crunch_store::MAX_ELF64_WALK_DEPTH {
            return Err(RunError::Build(format!(
                "store add-path --stamp-provenance exceeded directory depth limit {}",
                crunch_store::MAX_ELF64_WALK_DEPTH
            )));
        }
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&src_dir)
            .map_err(|error| RunError::Build(format!("reading '{}': {error}", src_dir.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| RunError::Build(format!("reading entry in '{}': {error}", src_dir.display())))?
            .into_iter()
            .map(|entry| entry.path())
            .collect();
        entries.sort();

        for src_entry in entries {
            visited = visited.saturating_add(1);
            if visited > crunch_store::MAX_ELF64_WALK_ENTRIES {
                return Err(RunError::Build(format!(
                    "store add-path --stamp-provenance exceeded entry limit {}",
                    crunch_store::MAX_ELF64_WALK_ENTRIES
                )));
            }
            let Some(file_name) = src_entry.file_name() else {
                continue;
            };
            let dst_entry = dst_dir.join(file_name);
            let meta = std::fs::symlink_metadata(&src_entry)
                .map_err(|error| RunError::Build(format!("inspecting '{}': {error}", src_entry.display())))?;
            if meta.file_type().is_symlink() {
                crunch_store::validate_symlink_stays_within_root(&src_entry, src_root, &canonical_root)
                    .map_err(|error| RunError::Build(format!("store add-path --stamp-provenance failed: {error}")))?;
                let target = std::fs::read_link(&src_entry)
                    .map_err(|error| RunError::Build(format!("reading symlink '{}': {error}", src_entry.display())))?;
                recreate_symlink(&target, &dst_entry)?;
            } else if meta.file_type().is_dir() {
                std::fs::create_dir_all(&dst_entry)
                    .map_err(|error| RunError::Internal(format!("creating '{}': {error}", dst_entry.display())))?;
                stack.push((src_entry, dst_entry, depth.saturating_add(1)));
            } else if meta.file_type().is_file() {
                copy_file_preserving_mode(&src_entry, &dst_entry)?;
            } else {
                return Err(RunError::Build(format!(
                    "store add-path --stamp-provenance rejected unsupported special file '{}'",
                    src_entry.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn recreate_symlink(target: &Path, dst_entry: &Path) -> Result<(), RunError> {
    std::os::unix::fs::symlink(target, dst_entry)
        .map_err(|error| RunError::Internal(format!("staging symlink '{}': {error}", dst_entry.display())))
}

#[cfg(not(unix))]
fn recreate_symlink(_target: &Path, dst_entry: &Path) -> Result<(), RunError> {
    Err(RunError::Build(format!(
        "staging symlinks for --stamp-provenance is unsupported on this platform: '{}'",
        dst_entry.display()
    )))
}

fn stamp_staged_elf64_binaries(
    staged_root: &Path,
    resolved_name: &str,
    keypair: &crunch_build::KeyPair,
    built_at_unix_s: u64,
) -> Result<u32, RunError> {
    let meta = std::fs::symlink_metadata(staged_root)
        .map_err(|error| RunError::Internal(format!("inspecting staged root '{}': {error}", staged_root.display())))?;
    if meta.file_type().is_file() {
        if file_is_elf64_le(staged_root)? {
            stamp_single_staged_elf64(staged_root, resolved_name, resolved_name, keypair, built_at_unix_s)?;
            return Ok(1);
        }
        return Ok(0);
    }

    let mut stamped_count: u32 = 0;
    let mut stack: Vec<PathBuf> = vec![staged_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|error| RunError::Internal(format!("reading staged dir '{}': {error}", dir.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| RunError::Internal(format!("reading staged entry in '{}': {error}", dir.display())))?
            .into_iter()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            let entry_meta = std::fs::symlink_metadata(&entry)
                .map_err(|error| RunError::Internal(format!("inspecting staged '{}': {error}", entry.display())))?;
            if entry_meta.file_type().is_symlink() {
                continue;
            }
            if entry_meta.file_type().is_dir() {
                stack.push(entry);
            } else if entry_meta.file_type().is_file() && file_is_elf64_le(&entry)? {
                let rel = entry
                    .strip_prefix(staged_root)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| entry.display().to_string());
                let output_name = format!("{resolved_name}/{rel}");
                stamp_single_staged_elf64(&entry, resolved_name, &output_name, keypair, built_at_unix_s)?;
                stamped_count = stamped_count.saturating_add(1);
            }
        }
    }
    Ok(stamped_count)
}

fn file_is_elf64_le(path: &Path) -> Result<bool, RunError> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)
        .map_err(|error| RunError::Internal(format!("opening '{}' for ELF64 check: {error}", path.display())))?;
    let mut header = [0u8; 6];
    let mut filled = 0usize;
    while filled < header.len() {
        let read_len = file
            .read(&mut header[filled..])
            .map_err(|error| RunError::Internal(format!("reading '{}': {error}", path.display())))?;
        if read_len == 0 {
            return Ok(false);
        }
        filled += read_len;
    }
    Ok(header[0..4] == crunch_store::ELF64_MAGIC
        && header[4] == crunch_store::ELFCLASS64
        && header[5] == crunch_store::ELFDATA2LSB)
}

fn hash_file_blake3_streaming(path: &Path) -> Result<String, RunError> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)
        .map_err(|error| RunError::Internal(format!("opening '{}' for BLAKE3: {error}", path.display())))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; ADD_PATH_HASH_BUFFER_BYTES];
    loop {
        let read_len = file
            .read(&mut buf)
            .map_err(|error| RunError::Internal(format!("reading '{}' for BLAKE3: {error}", path.display())))?;
        if read_len == 0 {
            break;
        }
        hasher.update(&buf[..read_len]);
    }
    Ok(format!("blake3:{}", hasher.finalize().to_hex()))
}

#[cfg(unix)]
fn make_staged_file_writable(staged_elf: &Path, original: &std::fs::Permissions) -> Result<(), RunError> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut perms = original.clone();
    perms.set_mode(original.mode() | 0o200);
    std::fs::set_permissions(staged_elf, perms)
        .map_err(|error| RunError::Internal(format!("making staged '{}' writable: {error}", staged_elf.display())))
}

#[cfg(not(unix))]
fn make_staged_file_writable(staged_elf: &Path, _original: &std::fs::Permissions) -> Result<(), RunError> {
    Err(RunError::Build(format!(
        "updating owner-writable permissions for --stamp-provenance is unsupported on this platform: '{}'",
        staged_elf.display()
    )))
}

fn stamp_single_staged_elf64(
    staged_elf: &Path,
    resolved_name: &str,
    output_name: &str,
    keypair: &crunch_build::KeyPair,
    built_at_unix_s: u64,
) -> Result<(), RunError> {
    let original_perms = std::fs::metadata(staged_elf)
        .map_err(|error| RunError::Internal(format!("stat '{}': {error}", staged_elf.display())))?
        .permissions();
    make_staged_file_writable(staged_elf, &original_perms)?;

    let source_blake3 = hash_file_blake3_streaming(staged_elf)?;
    let elf_load_segments_blake3 = crate::binary_provenance_verify::compute_elf_load_segments_blake3(staged_elf)?;
    let mut action_hasher = blake3::Hasher::new();
    action_hasher.update(b"mantle.store-add-path.v1\0");
    action_hasher.update(resolved_name.as_bytes());
    action_hasher.update(b"\0");
    action_hasher.update(output_name.as_bytes());
    action_hasher.update(b"\0");
    action_hasher.update(source_blake3.as_bytes());
    let action_digest = format!("blake3:{}", action_hasher.finalize().to_hex());

    let claims = crate::binary_provenance_verify::MantleProvenanceClaims {
        schema: crate::binary_provenance_verify::SLSA_PROVENANCE_SCHEMA_V2.to_string(),
        action_digest,
        sandbox_profile_hash: ADD_PATH_PROVENANCE_SANDBOX_PROFILE.to_string(),
        source_blake3: source_blake3.clone(),
        output_name: output_name.to_string(),
        builder_endpoint_id: format!("mantle-store-add-path:{}", keypair.verifying_key.name()),
        built_at_unix_s,
        elf_load_segments_blake3,
    };
    let signed = crate::binary_provenance_verify::sign_provenance_claims_with_narinfo_keypair(&claims, keypair)?;
    crate::binary_provenance_verify::stamp_signed_provenance_on_elf(staged_elf, &signed)?;

    let pubkey_hex = data_encoding::HEXLOWER.encode(&keypair.verifying_key.public_key_bytes());
    let verify_report = crate::binary_provenance_verify::verify_elf_provenance_offline(
        staged_elf,
        &crate::binary_provenance_verify::BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![pubkey_hex],
            min_quorum: 1,
            expected_sandbox_hash: Some(ADD_PATH_PROVENANCE_SANDBOX_PROFILE.to_string()),
            expected_source_blake3: Some(source_blake3),
        },
    )?;
    if !verify_report.verified {
        return Err(RunError::Build(format!(
            "store add-path --stamp-provenance failed post-stamp verification on '{}': {}",
            staged_elf.display(),
            verify_report.failure_reasons.join("; ")
        )));
    }

    std::fs::set_permissions(staged_elf, original_perms)
        .map_err(|error| RunError::Internal(format!("restoring mode on '{}': {error}", staged_elf.display())))?;
    Ok(())
}

fn resolve_add_path_name(explicit_name: Option<&str>, source_path: &Path) -> Result<String, RunError> {
    if let Some(name) = explicit_name {
        return Ok(name.to_string());
    }
    let derived = source_path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
        RunError::Build(format!(
            "store add-path requires --name when '{}' has no UTF-8 basename",
            source_path.display()
        ))
    })?;
    assert!(!derived.is_empty(), "derived basename must not be empty");
    Ok(derived.to_string())
}

const MAX_ADOPT_PATHS_FILE_BYTES: u64 = 16 * 1024 * 1024;
const ADOPT_PATHS_FILE_READ_LIMIT: u64 = MAX_ADOPT_PATHS_FILE_BYTES + 1;

struct StoreAdoptCliRequest<'a> {
    paths: &'a [String],
    paths_file: Option<&'a Path>,
    zero_copy: bool,
    closure: bool,
}

fn collect_adopt_paths_from_cli(positional: &[String], paths_file: Option<&Path>) -> Result<Vec<String>, RunError> {
    let mut combined = Vec::with_capacity(positional.len());
    combined.extend(positional.iter().cloned());

    if let Some(file_path) = paths_file {
        let mut raw = String::new();
        if file_path == Path::new("-") {
            std::io::stdin()
                .take(ADOPT_PATHS_FILE_READ_LIMIT)
                .read_to_string(&mut raw)
                .map_err(|error| RunError::Build(format!("reading store adopt paths from stdin: {error}")))?;
        } else {
            let file = fs::File::open(file_path).map_err(|error| {
                RunError::Build(format!("opening store adopt --paths-file '{}': {error}", file_path.display()))
            })?;
            file.take(ADOPT_PATHS_FILE_READ_LIMIT).read_to_string(&mut raw).map_err(|error| {
                RunError::Build(format!("reading store adopt --paths-file '{}': {error}", file_path.display()))
            })?;
        }
        let observed_bytes =
            u64::try_from(raw.len()).map_err(|_| RunError::Build("store adopt --paths-file size overflow".into()))?;
        if observed_bytes > MAX_ADOPT_PATHS_FILE_BYTES {
            return Err(RunError::Build(format!(
                "store adopt --paths-file exceeds {MAX_ADOPT_PATHS_FILE_BYTES}-byte limit"
            )));
        }
        for line in raw.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                combined.push(trimmed.to_string());
            }
        }
    }

    if combined.is_empty() {
        return Err(RunError::Build(
            "store adopt requires at least one store path (positional or via --paths-file)".to_string(),
        ));
    }
    Ok(combined)
}

async fn cmd_store_adopt_action(
    context: StoreCommandContext<'_>,
    request: StoreAdoptCliRequest<'_>,
) -> Result<(), RunError> {
    let resolved_paths = collect_adopt_paths_from_cli(request.paths, request.paths_file)?;
    let options = crunch_store::AdoptOptions {
        blob_mode: if request.zero_copy {
            crunch_store::AdoptBlobMode::ZeroCopy
        } else {
            crunch_store::AdoptBlobMode::CopyBlobs
        },
        closure: request.closure,
    };
    let guard = store_mutation_guard(context, "store-adopt")?;
    let store = open_store_under_guard(context, &guard).await?;
    let report = crunch_store::adopt_store_paths_with_options(&store, &resolved_paths, None, options)
        .await
        .map_err(|error| RunError::Build(format!("store adopt failed: {error}")))?;

    if context.is_json_output {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|error| RunError::Internal(format!("serializing store adopt JSON: {error}")))?;
        println!("{json}");
    } else {
        for entry in &report.paths {
            match entry.status {
                crunch_store::AdoptPathStatus::Adopted => {
                    println!(
                        "adopted {} (nar_size={}, refs={})",
                        entry.store_path,
                        entry.nar_size,
                        entry.references.len()
                    );
                }
                crunch_store::AdoptPathStatus::Skipped => {
                    println!("skipped {} (already present)", entry.store_path);
                }
            }
        }
    }
    Ok(())
}

pub(crate) struct StoreRelocateCliRequest<'a> {
    pub(crate) source_path: &'a Path,
    pub(crate) dest_store: &'a Path,
    pub(crate) stamp_hw_kind: Option<&'a str>,
    pub(crate) hw_digest: Option<&'a str>,
    pub(crate) signing_key_file: Option<&'a Path>,
    pub(crate) preserve_basename: bool,
    pub(crate) adopt_state_dir: Option<&'a Path>,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) base_state_dirs: &'a [PathBuf],
    pub(crate) source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    pub(crate) is_json_output: bool,
}

pub(crate) fn cmd_store_relocate(request: StoreRelocateCliRequest<'_>) -> Result<(), RunError> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| RunError::Internal(format!("tokio runtime: {e}")))?;
    rt.block_on(cmd_store_relocate_async(request))
}

async fn cmd_store_relocate_async(request: StoreRelocateCliRequest<'_>) -> Result<(), RunError> {
    let signing_key = if request.stamp_hw_kind.is_some() {
        let hint = request.source_path.to_string_lossy();
        Some(crate::store_relocate::load_or_derive_signing_key(request.signing_key_file, &hint)?)
    } else {
        None
    };
    let provenance = match (request.stamp_hw_kind, signing_key.as_ref()) {
        (Some(raw_kind), Some(key)) => Some(crate::store_relocate::RelocateProvenanceOptions {
            hw_attestation_kind: crate::store_relocate::parse_hw_attestation_kind(raw_kind)?,
            hw_attestation_digest: request.hw_digest,
            signing_key: key,
        }),
        _ => None,
    };

    let mut receipt =
        crate::store_relocate::relocate_store_entry_immutable(&crate::store_relocate::RelocateStoreEntryRequest {
            source_path: request.source_path,
            dest_store: request.dest_store,
            preserve_basename: request.preserve_basename,
            provenance,
        })?;

    if let Some(adopt_state_dir) = request.adopt_state_dir {
        let dest_store_str = receipt
            .dest_store
            .to_str()
            .ok_or_else(|| RunError::Internal("relocated dest_store is not valid UTF-8".to_string()))?;
        let dest_path_str = receipt
            .dest_path
            .to_str()
            .ok_or_else(|| RunError::Internal("relocated dest_path is not valid UTF-8".to_string()))?
            .to_string();
        let adopt_ctx = StoreCommandContext {
            output_dir: &receipt.dest_store,
            state_dir: adopt_state_dir,
            backend: request.backend,
            store_dir: dest_store_str,
            base_state_dirs: request.base_state_dirs,
            source_admission: request.source_admission,
            view: None,
            is_json_output: request.is_json_output,
            plan: StoreCommandPlan {
                operation: StorePlan::new(StoreLeaf::List),
                selection: None,
            },
        };
        let guard = store_mutation_guard(adopt_ctx, "store-relocate-adopt")?;
        let store = open_store_under_guard(adopt_ctx, &guard).await?;
        let report = crunch_store::adopt_store_paths(&store, &[dest_path_str], None)
            .await
            .map_err(|error| RunError::Build(format!("store relocate auto-adopt failed: {error}")))?;
        receipt.adopted = report.paths.into_iter().next();
    }

    if request.is_json_output {
        let json = serde_json::to_string_pretty(&receipt)
            .map_err(|error| RunError::Internal(format!("serializing store relocate JSON: {error}")))?;
        println!("{json}");
    } else {
        println!("{}", receipt.dest_path.display());
    }
    Ok(())
}

pub(crate) struct StoreGraduateClosureCliRequest<'a> {
    pub(crate) root_paths: &'a [PathBuf],
    pub(crate) dest_store: &'a Path,
    pub(crate) source_stores: &'a [PathBuf],
    pub(crate) stamp_hw_kind: Option<&'a str>,
    pub(crate) hw_digest: Option<&'a str>,
    pub(crate) signing_key_file: Option<&'a Path>,
    pub(crate) allowlist_out: Option<&'a Path>,
    pub(crate) max_jobs: usize,
    pub(crate) max_entries: usize,
    pub(crate) max_allowlist_digests: usize,
    pub(crate) adopt_state_dir: Option<&'a Path>,
    pub(crate) verify_zero_source_refs: bool,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) base_state_dirs: &'a [PathBuf],
    pub(crate) source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    pub(crate) is_json_output: bool,
}

#[derive(Serialize)]
struct GraduateClosureCliJsonReceipt<'a> {
    #[serde(flatten)]
    witness: &'a crate::closure_graduate::VerifiedClosureGraduation,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    adopted: Vec<crunch_store::AdoptPathEntry>,
}

pub(crate) fn cmd_store_graduate_closure(request: StoreGraduateClosureCliRequest<'_>) -> Result<(), RunError> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| RunError::Internal(format!("tokio runtime: {e}")))?;
    rt.block_on(cmd_store_graduate_closure_async(request))
}

fn resolve_graduate_signing_key(
    request: &StoreGraduateClosureCliRequest<'_>,
) -> Result<Option<crate::store_relocate::SigningKey>, RunError> {
    if request.stamp_hw_kind.is_none() {
        return Ok(None);
    }
    let mut hints: Vec<String> = request
        .root_paths
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string_lossy().into_owned())
        })
        .collect();
    hints.sort();
    hints.dedup();
    let hint = hints.join(",");
    Ok(Some(crate::store_relocate::load_or_derive_signing_key(request.signing_key_file, &hint)?))
}

async fn adopt_graduated_closure_entries(
    request: &StoreGraduateClosureCliRequest<'_>,
    witness: &crate::closure_graduate::VerifiedClosureGraduation,
) -> Result<Vec<crunch_store::AdoptPathEntry>, RunError> {
    let Some(adopt_state_dir) = request.adopt_state_dir else {
        return Ok(Vec::new());
    };
    let adopt_paths: Vec<String> = witness
        .graduated_entries()
        .iter()
        .map(|rec| {
            rec.receipt
                .dest_path
                .to_str()
                .map(str::to_string)
                .ok_or_else(|| RunError::Internal("graduated dest_path is not valid UTF-8".to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if adopt_paths.is_empty() {
        return Ok(Vec::new());
    }
    let dest_store_str = witness
        .dest_store()
        .to_str()
        .ok_or_else(|| RunError::Internal("graduated dest_store is not valid UTF-8".to_string()))?;
    let adopt_ctx = StoreCommandContext {
        output_dir: witness.dest_store(),
        state_dir: adopt_state_dir,
        backend: request.backend,
        store_dir: dest_store_str,
        base_state_dirs: request.base_state_dirs,
        source_admission: request.source_admission,
        view: None,
        is_json_output: request.is_json_output,
        plan: StoreCommandPlan {
            operation: StorePlan::new(StoreLeaf::List),
            selection: None,
        },
    };
    let guard = store_mutation_guard(adopt_ctx, "store-graduate-closure-adopt")?;
    let store = open_store_under_guard(adopt_ctx, &guard).await?;
    let blob_mode = if matches!(request.backend, crunch_store::StoreBackend::Snix) {
        crunch_store::AdoptBlobMode::ZeroCopy
    } else {
        crunch_store::AdoptBlobMode::CopyBlobs
    };
    let report = crunch_store::adopt_store_paths_with_options(&store, &adopt_paths, None, crunch_store::AdoptOptions {
        blob_mode,
        closure: false,
    })
    .await
    .map_err(|error| RunError::Build(format!("store graduate-closure auto-adopt failed: {error}")))?;
    Ok(report.paths)
}

fn print_graduate_closure_output(
    witness: &crate::closure_graduate::VerifiedClosureGraduation,
    adopted: Vec<crunch_store::AdoptPathEntry>,
    is_json_output: bool,
) -> Result<(), RunError> {
    if is_json_output {
        let output = GraduateClosureCliJsonReceipt { witness, adopted };
        let json = serde_json::to_string_pretty(&output)
            .map_err(|error| RunError::Internal(format!("serializing store graduate-closure JSON: {error}")))?;
        println!("{json}");
    } else {
        println!(
            "graduated {} entries (skipped {} existing, {} total, {} ELF64 verified, {} stamped digests) into {}",
            witness.graduated_count(),
            witness.skipped_existing_count(),
            witness.total_entries(),
            witness.elf_files_verified(),
            witness.stamped_elf_digests().len(),
            witness.dest_store().display(),
        );
    }
    Ok(())
}

async fn cmd_store_graduate_closure_async(request: StoreGraduateClosureCliRequest<'_>) -> Result<(), RunError> {
    let signing_key = resolve_graduate_signing_key(&request)?;
    let provenance = match (request.stamp_hw_kind, signing_key.as_ref()) {
        (Some(raw_kind), Some(key)) => Some(crate::store_relocate::RelocateProvenanceOptions {
            hw_attestation_kind: crate::store_relocate::parse_hw_attestation_kind(raw_kind)?,
            hw_attestation_digest: request.hw_digest,
            signing_key: key,
        }),
        _ => None,
    };
    let witness = crate::closure_graduate::graduate_closure_with_options(
        &crate::closure_graduate::GraduateClosureRequest {
            root_paths: request.root_paths,
            dest_store: request.dest_store,
            extra_source_stores: request.source_stores,
            provenance,
            allowlist_out: request.allowlist_out,
            max_entries: request.max_entries,
            max_jobs: request.max_jobs,
            max_allowlist_digests: request.max_allowlist_digests,
        },
        crate::closure_graduate::GraduateClosureOptions {
            verify_zero_source_refs: request.verify_zero_source_refs,
        },
    )?;
    let adopted = adopt_graduated_closure_entries(&request, &witness).await?;
    print_graduate_closure_output(&witness, adopted, request.is_json_output)
}

struct VerifyReceiptEmitRequest<'a> {
    path: Option<&'a Path>,
    provenance_class: Option<&'a str>,
    host: Option<&'a str>,
    repo_rev: Option<&'a str>,
}

fn cmd_store_verify_tcb_sync(
    ca_dir: &Path,
    expected_manifest_blake3: Option<&str>,
    receipt_req: VerifyReceiptEmitRequest<'_>,
    is_json_output: bool,
) -> Result<(), RunError> {
    let report = crunch_store::verify_fleet_tcb_ca_dir_with_expected_manifest_blake3(ca_dir, expected_manifest_blake3)
        .map_err(|error| RunError::Build(format!("store verify-tcb failed: {error}")))?;

    if let Some(receipt_path) = receipt_req.path {
        let receipt =
            crunch_store::build_rising_tide_receipt_for_tcb(&report, &crunch_store::RisingTideReceiptParams {
                provenance_class: receipt_req.provenance_class,
                host: receipt_req.host,
                repo_rev: receipt_req.repo_rev,
            })
            .map_err(|error| RunError::Build(format!("building Rising-Tide receipt for verify-tcb: {error}")))?;
        crunch_store::write_rising_tide_receipt_atomic(receipt_path, &receipt)
            .map_err(|error| RunError::Build(format!("writing Rising-Tide receipt for verify-tcb: {error}")))?;
    }

    if is_json_output {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|error| RunError::Internal(format!("serializing store verify-tcb JSON: {error}")))?;
        println!("{json}");
    } else {
        println!(
            "PASS: verified {} Fleet Security TCB .npkg v3 bundles ({} dual-ISA kernels) in {}",
            report.bundle_count, report.total_dual_isa_kernels, report.ca_dir
        );
        for bundle in &report.bundles {
            println!(
                "  - {} (v{}, {} B, {} proof entries, {} dual-ISA kernels, blake3={})",
                bundle.filename,
                bundle.version,
                bundle.total_file_len,
                bundle.proof_entry_count,
                bundle.dual_isa_kernels,
                bundle.blake3
            );
        }
    }
    Ok(())
}

fn resolve_guest_image_store_root<'a>(explicit: Option<&'a Path>, output_dir: &'a Path) -> Option<&'a Path> {
    if explicit.is_some() {
        return explicit;
    }
    let is_canonical_root = output_dir.to_str().and_then(CanonicalStorePrefix::from_configured_root).is_some();
    if !is_canonical_root {
        return Some(output_dir);
    }
    None
}

fn cmd_store_verify_guest_image_sync(
    manifest_path: &Path,
    store_root: Option<&Path>,
    receipt_req: VerifyReceiptEmitRequest<'_>,
    is_json_output: bool,
) -> Result<(), RunError> {
    let report = crunch_store::verify_guest_image_manifest(manifest_path, store_root)
        .map_err(|error| RunError::Build(format!("store verify-guest-image failed: {error}")))?;

    if let Some(receipt_path) = receipt_req.path {
        let receipt =
            crunch_store::build_rising_tide_receipt_for_guest_image(&report, &crunch_store::RisingTideReceiptParams {
                provenance_class: receipt_req.provenance_class,
                host: receipt_req.host,
                repo_rev: receipt_req.repo_rev,
            })
            .map_err(|error| {
                RunError::Build(format!("building Rising-Tide receipt for verify-guest-image: {error}"))
            })?;
        crunch_store::write_rising_tide_receipt_atomic(receipt_path, &receipt)
            .map_err(|error| RunError::Build(format!("writing Rising-Tide receipt for verify-guest-image: {error}")))?;
    }

    if is_json_output {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|error| RunError::Internal(format!("serializing store verify-guest-image JSON: {error}")))?;
        println!("{json}");
    } else {
        println!(
            "PASS: verified zero-Nix guest image {} ({}, {}, closure_digest_blake3={})",
            report.manifest_path, report.profile, report.target_arch, report.closure_digest_blake3
        );
        for component in &report.components {
            println!(
                "  - {} {} ({} B, blake3={})",
                component.role, component.store_path, component.bytes, component.blake3
            );
        }
        if let Some(tcb) = &report.fleet_tcb {
            println!(
                "  - fleet_tcb: verified {} .npkg v3 bundles ({} dual-ISA kernels) in {}",
                tcb.bundle_count, tcb.total_dual_isa_kernels, tcb.ca_dir
            );
        }
        println!("  - non_claims: {}", report.non_claims.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_verification_changes_with_explicit_trust_policy() {
        let hashes = [
            crunch_store::VerifyResult::Ok("path".to_string()),
            crunch_store::VerifyResult::Missing("missing".to_string()),
        ];
        let signatures = std::collections::HashMap::from([("path".to_string(), crunch_store::SignatureVerifyResult {
            path: "path".to_string(),
            trusted_count: 0,
            total_signatures: 0,
            untrusted_names: Vec::new(),
        })]);
        let strict = summarize_store_verify_results(&hashes, &signatures, false).unwrap();
        let unsigned = summarize_store_verify_results(&hashes, &signatures, true).unwrap();
        assert_eq!((strict.checked, strict.mismatches), (2, 2));
        assert_eq!((unsigned.checked, unsigned.mismatches), (2, 1));
    }

    #[test]
    fn missing_signature_evidence_cannot_be_overridden_by_trust_unsigned() {
        let hashes = [crunch_store::VerifyResult::Ok("path".to_string())];
        let signatures = std::collections::HashMap::new();
        assert!(summarize_store_verify_results(&hashes, &signatures, true).is_err());
    }
    /// Admits exactly the listed absolute logical paths.
    struct ExactPaths(Vec<String>);

    impl crunch_store::LogicalPathView for ExactPaths {
        fn admits(&self, logical_path: &str) -> bool {
            self.0.iter().any(|path| path == logical_path)
        }
    }

    struct ViewFixture {
        state: tempfile::TempDir,
        output: tempfile::TempDir,
        inside: String,
        outside: String,
    }

    const VIEW_STORE_DIR: &str = "/mantle/store";

    fn view_context<'a>(
        fixture: &'a ViewFixture,
        store_dir: &'a str,
        view: Option<&'a std::sync::Arc<dyn crunch_store::LogicalPathView>>,
        action: &crate::StoreAction,
    ) -> StoreCommandContext<'a> {
        StoreCommandContext {
            output_dir: fixture.output.path(),
            state_dir: fixture.state.path(),
            backend: crunch_store::StoreBackend::Snix,
            store_dir,
            base_state_dirs: &[],
            source_admission: None,
            view,
            is_json_output: true,
            plan: plan_store_command(action).expect("test store action must have a store plan"),
        }
    }

    async fn view_fixture() -> ViewFixture {
        use nix_compat::store_path::StorePath;
        let fixture = ViewFixture {
            state: tempfile::tempdir().unwrap(),
            output: tempfile::tempdir().unwrap(),
            inside: String::new(),
            outside: String::new(),
        };
        let store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &crate::StoreAction::List)).await.unwrap();
        let mut absolute = Vec::new();
        for (name, fill) in [("inside-view", 3_u8), ("outside-view", 4_u8)] {
            let store_path = StorePath::<String>::from_name_and_digest_fixed(name, [fill; 20]).unwrap();
            absolute.push(store_path.to_absolute_path_with_prefix(VIEW_STORE_DIR));
            store
                .pathinfo_service()
                .put(snix_store::path_info::PathInfo {
                    store_path,
                    node: snix_castore::Node::Symlink {
                        target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
                    },
                    references: Vec::new(),
                    nar_size: 1,
                    nar_sha256: [7; 32],
                    signatures: Vec::new(),
                    deriver: None,
                    ca: None,
                })
                .await
                .unwrap();
        }
        drop(store);
        ViewFixture {
            outside: absolute.pop().unwrap(),
            inside: absolute.pop().unwrap(),
            ..fixture
        }
    }

    fn info(path: &str) -> crate::StoreAction {
        crate::StoreAction::Info {
            batch: false,
            closure_members_only: false,
            paths: vec![path.to_string()],
        }
    }

    fn info_batch(batch: bool, paths: &[&str]) -> crate::StoreAction {
        crate::StoreAction::Info {
            batch,
            closure_members_only: false,
            paths: paths.iter().map(|path| (*path).to_string()).collect(),
        }
    }

    fn parse_cli_args(argv: &[&str]) -> crate::cli::Args {
        use clap::Parser;
        let owned: Vec<String> = argv.iter().map(|arg| (*arg).to_string()).collect();
        std::thread::Builder::new()
            .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
            .spawn(move || crate::cli::Args::try_parse_from(owned))
            .expect("spawn CLI parser test thread")
            .join()
            .expect("join CLI parser test thread")
            .expect("store info CLI args parse")
    }

    // A restricted view serves one exact in-view path through `store info` and
    // refuses everything else with one constant message that names no path.
    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_store_info_serves_only_the_exact_view_path() {
        let fixture = view_fixture().await;
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone()]));
        let admitted = info(&fixture.inside);
        cmd_store_async(admitted.clone(), view_context(&fixture, VIEW_STORE_DIR, Some(&view), &admitted))
            .await
            .expect("exact in-view path is served");
        let fragment = "inside-view".to_string();
        let traversal = format!("{VIEW_STORE_DIR}/../etc");
        for requested in [&fixture.outside, &fragment, &traversal] {
            let action = info(requested);
            let error = cmd_store_async(action.clone(), view_context(&fixture, VIEW_STORE_DIR, Some(&view), &action))
                .await
                .expect_err("outside or non-exact request is refused");
            let message = error.to_string();
            assert!(message.contains(crunch_store::RESTRICTED_VIEW_DENIED), "{message}");
            assert!(!message.contains("outside-view"), "refusal disclosed the outside path: {message}");
        }
        // Without a view the legacy substring filter is unchanged.
        let legacy = info("outside-view");
        cmd_store_async(legacy.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &legacy))
            .await
            .expect("unrestricted operator info keeps its fragment match");
    }

    // A broad listing (or any scanning command) under a restricted view is
    // denied before the store is even opened: with an invalid store directory the
    // unrestricted command fails while opening, the restricted one never gets there.
    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_view_denies_broad_listing_before_opening_the_store() {
        let fixture = view_fixture().await;
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone()]));
        for action in [crate::StoreAction::List, crate::StoreAction::Roots { migrate: false }] {
            let unrestricted = cmd_store_async(action.clone(), view_context(&fixture, "", None, &action))
                .await
                .expect_err("an empty store directory cannot open");
            assert!(unrestricted.to_string().contains("logical store directory"), "{unrestricted}");
            let restricted = cmd_store_async(action.clone(), view_context(&fixture, "", Some(&view), &action))
                .await
                .expect_err("restricted view denies scanning commands");
            assert!(restricted.to_string().contains(crunch_store::RESTRICTED_VIEW_DENIED), "{restricted}");
            assert!(!restricted.to_string().contains("logical store directory"), "{restricted}");
        }
    }
    // A restricted `store info` parses and gates the exact path BEFORE the
    // backend opens: with an unopenable state directory an outside path is
    // refused with the constant message (no open attempted), while an admitted
    // path proceeds to the open and fails there.
    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_info_gates_the_path_before_the_store_opens() {
        let fixture = view_fixture().await;
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone()]));
        let blocker = fixture.state.path().join("not-a-directory");
        std::fs::write(&blocker, b"not a store").unwrap();
        for (requested, reaches_open) in [(&fixture.outside, false), (&fixture.inside, true)] {
            let action = info(requested);
            let mut context = view_context(&fixture, VIEW_STORE_DIR, Some(&view), &action);
            context.state_dir = &blocker;
            let message = cmd_store_async(action.clone(), context).await.expect_err("store cannot open").to_string();
            assert_eq!(message.contains("opening store"), reaches_open, "{message}");
            assert_eq!(message.contains(crunch_store::RESTRICTED_VIEW_DENIED), !reaches_open, "{message}");
        }
    }

    #[tokio::test]
    async fn unrestricted_store_info_explains_runtime_closure_without_mutating_roots() {
        use nix_compat::store_path::StorePath;
        let fixture = view_fixture().await;
        let store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &crate::StoreAction::List)).await.unwrap();
        let dep = StorePath::<String>::from_name_and_digest_fixed("closure-dep", [31_u8; 20]).unwrap();
        let app = StorePath::<String>::from_name_and_digest_fixed("closure-app", [32_u8; 20]).unwrap();
        for (sp, size, refs) in [(dep.clone(), 40_u64, vec![]), (app.clone(), 12_u64, vec![dep.clone()])] {
            store
                .pathinfo_service()
                .put(snix_store::path_info::PathInfo {
                    store_path: sp,
                    node: snix_castore::Node::Symlink {
                        target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
                    },
                    references: refs,
                    nar_size: size,
                    nar_sha256: [9; 32],
                    signatures: Vec::new(),
                    deriver: None,
                    ca: None,
                })
                .await
                .unwrap();
        }
        let options = crunch_store::RuntimeClosureQueryOptions::for_store(&store).unwrap();
        let explanation =
            crunch_store::store_runtime_closure(&store, std::slice::from_ref(&app), options).await.unwrap();
        assert_eq!(explanation.observed_member_count, 2);
        assert_eq!(explanation.observed_known_nar_bytes, 52);
        assert_eq!(explanation.completeness, crunch_store::RuntimeClosureCompleteness::Complete);
        assert!(store.list_retained_roots().unwrap().is_empty());
        drop(store);

        let action = info("closure-app");
        cmd_store_async(action.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &action))
            .await
            .expect("unrestricted store info with single match explains runtime closure");
    }

    #[tokio::test]
    async fn unrestricted_store_info_honors_configured_trusted_public_keys_alongside_local_signing_key() {
        use nix_compat::narinfo::SigningKey;
        use nix_compat::narinfo::VerifyingKey;
        use nix_compat::narinfo::fingerprint_with_store_dir;
        use nix_compat::store_path::StorePath;
        use nix_compat::store_path::StorePathRef;

        let fixture = view_fixture().await;
        let local_key_line =
            "local-store-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==";
        std::fs::write(fixture.state.path().join("signing-key"), format!("{local_key_line}\n")).unwrap();
        let (local_signing, _) = nix_compat::narinfo::parse_keypair(local_key_line).unwrap();

        let configured_raw = ed25519_dalek::SigningKey::from_bytes(&[61_u8; 32]);
        let configured_verifying = VerifyingKey::new("configured-extra-1".to_string(), configured_raw.verifying_key());
        let configured_signing = SigningKey::new("configured-extra-1".to_string(), configured_raw);
        std::fs::write(fixture.state.path().join("trusted-public-keys"), format!("{configured_verifying}\n")).unwrap();

        let other_raw = ed25519_dalek::SigningKey::from_bytes(&[62_u8; 32]);
        let other_signing = SigningKey::new("imported-other-1".to_string(), other_raw);

        let store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &crate::StoreAction::List)).await.unwrap();
        let sign_pi =
            |name: &str, seed: u8, refs: Vec<StorePath<String>>, signer: &SigningKey<ed25519_dalek::SigningKey>| {
                let sp = StorePath::<String>::from_name_and_digest_fixed(name, [seed; 20]).unwrap();
                let ref_refs: Vec<StorePathRef<'_>> = refs.iter().map(StorePath::as_ref).collect();
                let nar_sha256 = [9; 32];
                let nar_size = 16_u64;
                let fp =
                    fingerprint_with_store_dir(&sp.as_ref(), &nar_sha256, nar_size, ref_refs.iter(), VIEW_STORE_DIR);
                let sig = signer.sign(fp.as_bytes()).to_owned();
                snix_store::path_info::PathInfo {
                    store_path: sp,
                    node: snix_castore::Node::Symlink {
                        target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
                    },
                    references: refs,
                    nar_size,
                    nar_sha256,
                    signatures: vec![sig],
                    deriver: None,
                    ca: None,
                }
            };

        let other_dep = sign_pi("other-signed-dep", 91, vec![], &other_signing);
        let configured_dep = sign_pi("configured-signed-dep", 92, vec![], &configured_signing);
        let app = sign_pi(
            "signed-app",
            93,
            vec![other_dep.store_path.clone(), configured_dep.store_path.clone()],
            &local_signing,
        );
        for pi in [other_dep.clone(), configured_dep.clone(), app.clone()] {
            store.pathinfo_service().put(pi).await.unwrap();
        }

        let options = build_store_info_closure_options(&store, &[]).unwrap();
        let explanation = crunch_store::store_runtime_closure(&store, std::slice::from_ref(&app.store_path), options)
            .await
            .unwrap();
        assert_eq!(explanation.completeness, crunch_store::RuntimeClosureCompleteness::Complete);
        assert_eq!(explanation.observed_member_count, 3);
        let configured_member = explanation
            .members
            .iter()
            .find(|m| m.path_id == configured_dep.store_path.to_absolute_path_with_prefix(VIEW_STORE_DIR))
            .unwrap();
        assert!(matches!(configured_member.trust, crunch_store::RuntimeClosureTrustStatus::Trusted { .. }));
        let other_member = explanation
            .members
            .iter()
            .find(|m| m.path_id == other_dep.store_path.to_absolute_path_with_prefix(VIEW_STORE_DIR))
            .unwrap();
        assert!(matches!(other_member.trust, crunch_store::RuntimeClosureTrustStatus::Untrusted { .. }));
        drop(store);

        let action = info("signed-app");
        cmd_store_async(action.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &action))
            .await
            .expect("unrestricted store info succeeds with configured trusted keys and local signing key");
    }

    #[tokio::test]
    async fn single_path_store_info_without_batch_preserves_direct_schema() {
        use nix_compat::store_path::StorePath;

        let parsed = parse_cli_args(&["mantle", "--json", "store", "info", "compat-app"]);
        assert!(parsed.json);
        match parsed.command {
            crate::cli::Command::Store {
                action:
                    crate::StoreAction::Info {
                        batch,
                        closure_members_only,
                        paths,
                    },
            } => {
                assert!(!batch);
                assert!(!closure_members_only);
                assert_eq!(paths, vec!["compat-app".to_string()]);
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let fixture = view_fixture().await;
        let store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &crate::StoreAction::List)).await.unwrap();
        let dep = StorePath::<String>::from_name_and_digest_fixed("compat-dep", [41_u8; 20]).unwrap();
        let app = StorePath::<String>::from_name_and_digest_fixed("compat-app", [42_u8; 20]).unwrap();
        for (sp, size, refs) in [(dep.clone(), 24_u64, vec![]), (app.clone(), 16_u64, vec![dep.clone()])] {
            store
                .pathinfo_service()
                .put(snix_store::path_info::PathInfo {
                    store_path: sp,
                    node: snix_castore::Node::Symlink {
                        target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
                    },
                    references: refs,
                    nar_size: size,
                    nar_sha256: [11; 32],
                    signatures: Vec::new(),
                    deriver: None,
                    ca: None,
                })
                .await
                .unwrap();
        }
        let action = info("compat-app");
        let plan = plan_store_command(&action).unwrap().operation;
        let report = collect_store_info_single(&store, plan, "compat-app", None, &[]).await.unwrap();
        let json = store_info_single_to_json(&report);
        assert_eq!(json["schema"], STORE_INFO_SCHEMA);
        assert!(json.get("results").is_none());
        assert_eq!(json["backend"], "snix");
        assert_eq!(json["paths"][0]["store_path"], app.to_string());
        assert_eq!(json["paths"][0]["references"][0], dep.to_string());
        assert_eq!(json["runtime_closure"]["observed_member_count"], 2);
        assert_eq!(json["runtime_closure"]["completeness"], "complete");
        drop(store);

        cmd_store_async(action.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &action))
            .await
            .expect("single-path store info without --batch executes cleanly");
    }

    #[tokio::test]
    async fn batched_store_info_resolves_multiple_roots_and_reports_missing_in_order() {
        use nix_compat::store_path::StorePath;

        let parsed = parse_cli_args(&[
            "mantle",
            "--json",
            "store",
            "info",
            "--batch",
            "root-a",
            "root-b",
            "missing-root",
        ]);
        match parsed.command {
            crate::cli::Command::Store {
                action:
                    crate::StoreAction::Info {
                        batch,
                        closure_members_only,
                        paths,
                    },
            } => {
                assert!(batch);
                assert!(!closure_members_only);
                assert_eq!(paths, vec!["root-a", "root-b", "missing-root"]);
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let fixture = view_fixture().await;
        let store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &crate::StoreAction::List)).await.unwrap();
        let shared_dep = StorePath::<String>::from_name_and_digest_fixed("batch-shared-dep", [51_u8; 20]).unwrap();
        let root_one = StorePath::<String>::from_name_and_digest_fixed("batch-root-one", [52_u8; 20]).unwrap();
        let root_two = StorePath::<String>::from_name_and_digest_fixed("batch-root-two", [53_u8; 20]).unwrap();
        for (sp, size, refs) in [
            (shared_dep.clone(), 100_u64, vec![]),
            (root_one.clone(), 20_u64, vec![shared_dep.clone()]),
            (root_two.clone(), 30_u64, vec![root_one.clone()]),
        ] {
            store
                .pathinfo_service()
                .put(snix_store::path_info::PathInfo {
                    store_path: sp,
                    node: snix_castore::Node::Symlink {
                        target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
                    },
                    references: refs,
                    nar_size: size,
                    nar_sha256: [13; 32],
                    signatures: Vec::new(),
                    deriver: None,
                    ca: None,
                })
                .await
                .unwrap();
        }
        drop(store);

        let root_one_abs = root_one.to_absolute_path_with_prefix(VIEW_STORE_DIR);
        let root_two_basename = root_two.to_string();
        let missing_abs = format!("{VIEW_STORE_DIR}/00000000000000000000000000000000-not-in-store");
        let query_vec = vec![root_one_abs.clone(), root_two_basename.clone(), missing_abs.clone()];
        let action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: false,
            paths: query_vec.clone(),
        };
        let context = view_context(&fixture, VIEW_STORE_DIR, None, &action);
        let report = collect_store_info_batch(&query_vec, context).await.unwrap();
        let json = store_info_batch_to_json(&report);
        assert_eq!(json["schema"], STORE_INFO_BATCH_SCHEMA);
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);

        assert_eq!(results[0]["query"], root_one_abs);
        assert_eq!(results[0]["status"], "ok");
        assert!(results[0].get("error").is_none());
        assert_eq!(results[0]["info"]["schema"], STORE_INFO_SCHEMA);
        assert_eq!(results[0]["info"]["paths"][0]["store_path"], root_one.to_string());
        assert_eq!(results[0]["info"]["paths"][0]["references"][0], shared_dep.to_string());
        assert_eq!(results[0]["info"]["runtime_closure"]["observed_member_count"], 2);
        assert_eq!(results[0]["info"]["runtime_closure"]["observed_known_nar_bytes"], 120);
        assert_eq!(results[0]["info"]["runtime_closure"]["completeness"], "complete");

        assert_eq!(results[1]["query"], root_two_basename);
        assert_eq!(results[1]["status"], "ok");
        assert_eq!(results[1]["info"]["schema"], STORE_INFO_SCHEMA);
        assert_eq!(results[1]["info"]["paths"][0]["store_path"], root_two.to_string());
        assert_eq!(results[1]["info"]["paths"][0]["references"][0], root_one.to_string());
        assert_eq!(results[1]["info"]["runtime_closure"]["observed_member_count"], 3);
        assert_eq!(results[1]["info"]["runtime_closure"]["observed_known_nar_bytes"], 150);

        assert_eq!(results[2]["query"], missing_abs);
        assert_eq!(results[2]["status"], "not_found");
        assert!(results[2].get("info").is_none());
        assert!(results[2]["error"].as_str().unwrap().contains("no PathInfo matching"));

        cmd_store_async(action.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &action))
            .await
            .expect("batched store info exits Ok even when one entry is missing");

        // Human text rendering also succeeds cleanly for batch results with missing entries.
        let mut human_context = view_context(&fixture, VIEW_STORE_DIR, None, &action);
        human_context.is_json_output = false;
        cmd_store_async(action, human_context).await.expect("human-mode batched store info renders cleanly");
    }

    #[tokio::test]
    async fn single_path_with_batch_flag_emits_batch_envelope_matching_single_payload() {
        let parsed = parse_cli_args(&["mantle", "--json", "store", "info", "--batch", "inside-view"]);
        match parsed.command {
            crate::cli::Command::Store {
                action:
                    crate::StoreAction::Info {
                        batch,
                        closure_members_only,
                        paths,
                    },
            } => {
                assert!(batch);
                assert!(!closure_members_only);
                assert_eq!(paths, vec!["inside-view".to_string()]);
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let fixture = view_fixture().await;
        let single_action = info("inside-view");
        let batch_action = info_batch(true, &["inside-view"]);
        let single_store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &single_action)).await.unwrap();
        let single_plan = plan_store_command(&single_action).unwrap().operation;
        let single_report =
            collect_store_info_single(&single_store, single_plan, "inside-view", None, &[]).await.unwrap();
        let single_json = store_info_single_to_json(&single_report);
        drop(single_store);

        let batch_paths = vec!["inside-view".to_string()];
        let batch_report =
            collect_store_info_batch(&batch_paths, view_context(&fixture, VIEW_STORE_DIR, None, &batch_action))
                .await
                .unwrap();
        let batch_json = store_info_batch_to_json(&batch_report);
        assert_eq!(batch_json["schema"], STORE_INFO_BATCH_SCHEMA);
        let results = batch_json["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["query"], "inside-view");
        assert_eq!(results[0]["status"], "ok");
        assert_eq!(results[0]["info"], single_json);

        cmd_store_async(batch_action.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &batch_action))
            .await
            .expect("single-path --batch executes cleanly");
    }

    #[tokio::test]
    async fn store_info_batch_rejects_empty_and_over_limit_queries_fail_closed() {
        let fixture = view_fixture().await;
        assert!(validate_store_info_paths(&[]).is_err());

        let exact_limit: Vec<String> = (0..MAX_STORE_INFO_BATCH_PATHS).map(|index| format!("p-{index}")).collect();
        assert!(validate_store_info_paths(&exact_limit).is_ok());

        let over_limit: Vec<String> = (0..=MAX_STORE_INFO_BATCH_PATHS).map(|index| format!("p-{index}")).collect();
        let action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: false,
            paths: over_limit,
        };
        let blocker = fixture.state.path().join("not-a-directory-bound-check");
        std::fs::write(&blocker, b"not a store").unwrap();
        let mut context = view_context(&fixture, VIEW_STORE_DIR, None, &action);
        context.state_dir = &blocker;
        let error = cmd_store_async(action, context)
            .await
            .expect_err("batch exceeding MAX_STORE_INFO_BATCH_PATHS must fail closed before opening store");
        let message = error.to_string();
        assert!(message.contains("exceeds maximum"), "{message}");
        assert!(!message.contains("opening store"), "bounds check must precede store open: {message}");
    }

    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_view_batch_refuses_out_of_view_paths_per_entry_without_leaking_metadata() {
        use nix_compat::store_path::StorePath;

        let fixture = view_fixture().await;
        let admitted_absent = StorePath::<String>::from_name_and_digest_fixed("admitted-absent", [77_u8; 20])
            .unwrap()
            .to_absolute_path_with_prefix(VIEW_STORE_DIR);
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone(), admitted_absent.clone()]));
        let fragment = "inside-view".to_string();
        let traversal = format!("{VIEW_STORE_DIR}/../etc");
        let queries = vec![
            fixture.inside.clone(),
            fixture.outside.clone(),
            fragment.clone(),
            traversal.clone(),
            admitted_absent.clone(),
        ];
        let action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: false,
            paths: queries.clone(),
        };
        let report = collect_store_info_batch(&queries, view_context(&fixture, VIEW_STORE_DIR, Some(&view), &action))
            .await
            .unwrap();
        let json = store_info_batch_to_json(&report);
        assert_eq!(json["schema"], STORE_INFO_BATCH_SCHEMA);
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 5);

        assert_eq!(results[0]["query"], fixture.inside);
        assert_eq!(results[0]["status"], "ok");
        assert_eq!(results[0]["info"]["schema"], STORE_INFO_SCHEMA);
        assert!(results[0]["info"]["overlay"].is_null());
        assert!(results[0]["info"]["runtime_closure"].is_null());
        assert!(results[0]["info"]["paths"][0]["store_path"].as_str().unwrap().contains("inside-view"));

        for (index, expected_query) in [(1, &fixture.outside), (2, &fragment), (3, &traversal)] {
            assert_eq!(results[index]["query"], expected_query.as_str());
            assert_eq!(results[index]["status"], "error");
            assert!(results[index].get("info").is_none());
            let error = results[index]["error"].as_str().unwrap();
            assert_eq!(error, crunch_store::RESTRICTED_VIEW_DENIED);
            assert!(!error.contains("outside-view"), "refusal leaked outside path: {error}");
            assert!(!error.contains("inside-view"), "refusal leaked inside path: {error}");
        }

        assert_eq!(results[4]["query"], admitted_absent);
        assert_eq!(results[4]["status"], "not_found");
        assert!(results[4].get("info").is_none());

        // When every query in a restricted batch is refused, the store is never opened.
        let blocker = fixture.state.path().join("not-a-directory-restricted-batch");
        std::fs::write(&blocker, b"not a store").unwrap();
        let all_denied_queries = vec![fixture.outside.clone(), fragment];
        let all_denied_action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: false,
            paths: all_denied_queries.clone(),
        };
        let mut denied_context = view_context(&fixture, VIEW_STORE_DIR, Some(&view), &all_denied_action);
        denied_context.state_dir = &blocker;
        let denied_report = collect_store_info_batch(&all_denied_queries, denied_context)
            .await
            .expect("all-denied restricted batch returns per-entry denials without opening store");
        let denied_json = store_info_batch_to_json(&denied_report);
        assert_eq!(denied_json["results"][0]["status"], "error");
        assert_eq!(denied_json["results"][0]["error"], crunch_store::RESTRICTED_VIEW_DENIED);
        assert_eq!(denied_json["results"][1]["status"], "error");
        assert_eq!(denied_json["results"][1]["error"], crunch_store::RESTRICTED_VIEW_DENIED);
    }

    async fn put_test_pathinfo(
        store: &crunch_store::StoreHandle,
        store_path: nix_compat::store_path::StorePath<String>,
        nar_size: u64,
        references: Vec<nix_compat::store_path::StorePath<String>>,
    ) {
        store
            .pathinfo_service()
            .put(snix_store::path_info::PathInfo {
                store_path,
                node: snix_castore::Node::Symlink {
                    target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
                },
                references,
                nar_size,
                nar_sha256: [17; 32],
                signatures: Vec::new(),
                deriver: None,
                ca: None,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn closure_members_only_batch_resolves_complete_incomplete_ambiguous_and_missing() {
        use nix_compat::store_path::StorePath;

        let parsed = parse_cli_args(&[
            "mantle",
            "--json",
            "store",
            "info",
            "--batch",
            "--closure-members-only",
            "root-complete",
            "root-incomplete",
            "missing-root",
        ]);
        match parsed.command {
            crate::cli::Command::Store {
                action:
                    crate::StoreAction::Info {
                        batch,
                        closure_members_only,
                        paths,
                    },
            } => {
                assert!(batch);
                assert!(closure_members_only);
                assert_eq!(paths, vec!["root-complete", "root-incomplete", "missing-root"]);
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let fixture = view_fixture().await;
        let store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &crate::StoreAction::List)).await.unwrap();
        let leaf = StorePath::<String>::from_name_and_digest_fixed("cm-shared-leaf", [101_u8; 20]).unwrap();
        let mid_a = StorePath::<String>::from_name_and_digest_fixed("cm-mid-alpha", [102_u8; 20]).unwrap();
        let mid_b = StorePath::<String>::from_name_and_digest_fixed("cm-mid-beta", [103_u8; 20]).unwrap();
        let root_complete = StorePath::<String>::from_name_and_digest_fixed("cm-root-complete", [104_u8; 20]).unwrap();
        let missing_dep = StorePath::<String>::from_name_and_digest_fixed("cm-absent-dep", [105_u8; 20]).unwrap();
        let root_incomplete =
            StorePath::<String>::from_name_and_digest_fixed("cm-root-incomplete", [106_u8; 20]).unwrap();

        put_test_pathinfo(&store, leaf.clone(), 10, vec![]).await;
        put_test_pathinfo(&store, mid_a.clone(), 20, vec![leaf.clone()]).await;
        put_test_pathinfo(&store, mid_b.clone(), 30, vec![leaf.clone(), mid_a.clone()]).await;
        put_test_pathinfo(&store, root_complete.clone(), 40, vec![mid_a.clone(), mid_b.clone()]).await;
        // Reference the same absent dependency twice via root and mid_a-like duplicate to verify
        // deduplication.
        put_test_pathinfo(&store, root_incomplete.clone(), 50, vec![leaf.clone(), missing_dep.clone(), missing_dep])
            .await;
        drop(store);

        let complete_abs = root_complete.to_absolute_path_with_prefix(VIEW_STORE_DIR);
        let incomplete_abs = root_incomplete.to_absolute_path_with_prefix(VIEW_STORE_DIR);
        let missing_abs = format!("{VIEW_STORE_DIR}/00000000000000000000000000000000-not-in-store");
        let queries = vec![
            complete_abs.clone(),
            incomplete_abs.clone(),
            "cm-mid-".to_string(),
            missing_abs.clone(),
        ];
        let action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: true,
            paths: queries.clone(),
        };
        let report =
            collect_store_info_closure_members_batch(&queries, view_context(&fixture, VIEW_STORE_DIR, None, &action))
                .await
                .unwrap();
        let encoded = serde_json::to_string(&build_closure_members_batch_json(&report)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&encoded).unwrap();

        assert_eq!(json["schema"], STORE_INFO_BATCH_SCHEMA);
        let results = json["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);

        let mut expected_complete_members = vec![
            leaf.to_absolute_path_with_prefix(VIEW_STORE_DIR),
            mid_a.to_absolute_path_with_prefix(VIEW_STORE_DIR),
            mid_b.to_absolute_path_with_prefix(VIEW_STORE_DIR),
            complete_abs.clone(),
        ];
        expected_complete_members.sort();
        assert_eq!(results[0]["query"], complete_abs);
        assert_eq!(results[0]["status"], "ok");
        assert!(results[0].get("error").is_none());
        assert_eq!(results[0]["info"]["schema"], STORE_INFO_MEMBERS_SCHEMA);
        assert_eq!(results[0]["info"]["store_path"], complete_abs);
        assert_eq!(results[0]["info"]["completeness"], "complete");
        assert_eq!(results[0]["info"]["unknown_reference_member_count"], 0);
        assert_eq!(results[0]["info"]["members"], serde_json::json!(expected_complete_members));

        let mut expected_incomplete_members = vec![
            leaf.to_absolute_path_with_prefix(VIEW_STORE_DIR),
            incomplete_abs.clone(),
        ];
        expected_incomplete_members.sort();
        assert_eq!(results[1]["query"], incomplete_abs);
        assert_eq!(results[1]["status"], "ok");
        assert_eq!(results[1]["info"]["schema"], STORE_INFO_MEMBERS_SCHEMA);
        assert_eq!(results[1]["info"]["store_path"], incomplete_abs);
        assert_eq!(results[1]["info"]["completeness"], "incomplete");
        assert_eq!(results[1]["info"]["unknown_reference_member_count"], 1);
        assert_eq!(results[1]["info"]["members"], serde_json::json!(expected_incomplete_members));

        assert_eq!(results[2]["query"], "cm-mid-");
        assert_eq!(results[2]["status"], "error");
        assert!(results[2].get("info").is_none());
        assert!(results[2]["error"].as_str().unwrap().contains("ambiguous PathInfo query"));

        assert_eq!(results[3]["query"], missing_abs);
        assert_eq!(results[3]["status"], "not_found");
        assert!(results[3].get("info").is_none());
        assert!(results[3]["error"].as_str().unwrap().contains("no PathInfo matching"));

        // Single-path without --batch emits mantle-store-info-members-v1 directly.
        let single_action = crate::StoreAction::Info {
            batch: false,
            closure_members_only: true,
            paths: vec![complete_abs.clone()],
        };
        let single_info = collect_store_info_closure_members_single(
            &complete_abs,
            view_context(&fixture, VIEW_STORE_DIR, None, &single_action),
        )
        .await
        .unwrap();
        let single_json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&single_info).unwrap()).unwrap();
        assert_eq!(single_json["schema"], STORE_INFO_MEMBERS_SCHEMA);
        assert!(single_json.get("results").is_none());
        assert_eq!(single_json, results[0]["info"]);

        cmd_store_async(action.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &action))
            .await
            .expect("JSON batch --closure-members-only executes cleanly");
        let mut human_context = view_context(&fixture, VIEW_STORE_DIR, None, &action);
        human_context.is_json_output = false;
        cmd_store_async(action, human_context)
            .await
            .expect("human batch --closure-members-only renders cleanly");
        cmd_store_async(single_action.clone(), view_context(&fixture, VIEW_STORE_DIR, None, &single_action))
            .await
            .expect("single-path --closure-members-only executes cleanly");
    }

    #[tokio::test]
    async fn closure_members_only_matches_runtime_closure_parity_and_shrinks_json_payload() {
        use nix_compat::store_path::StorePath;

        let fixture = view_fixture().await;
        let store = open_store(view_context(&fixture, VIEW_STORE_DIR, None, &crate::StoreAction::List)).await.unwrap();

        // Build a diamond + cycle graph for complete parity, plus an incomplete root with a missing
        // transitive ref.
        let base = StorePath::<String>::from_name_and_digest_fixed("parity-base", [111_u8; 20]).unwrap();
        let cycle_a = StorePath::<String>::from_name_and_digest_fixed("parity-cycle-a", [112_u8; 20]).unwrap();
        let cycle_b = StorePath::<String>::from_name_and_digest_fixed("parity-cycle-b", [113_u8; 20]).unwrap();
        let complete_root =
            StorePath::<String>::from_name_and_digest_fixed("parity-complete-root", [114_u8; 20]).unwrap();
        let absent_ref = StorePath::<String>::from_name_and_digest_fixed("parity-missing-ref", [115_u8; 20]).unwrap();
        let broken_branch_a =
            StorePath::<String>::from_name_and_digest_fixed("parity-broken-branch-a", [116_u8; 20]).unwrap();
        let broken_branch_b =
            StorePath::<String>::from_name_and_digest_fixed("parity-broken-branch-b", [117_u8; 20]).unwrap();
        let incomplete_root =
            StorePath::<String>::from_name_and_digest_fixed("parity-incomplete-root", [118_u8; 20]).unwrap();

        put_test_pathinfo(&store, base.clone(), 128, vec![base.clone()]).await;
        put_test_pathinfo(&store, cycle_a.clone(), 256, vec![base.clone(), cycle_b.clone()]).await;
        put_test_pathinfo(&store, cycle_b.clone(), 512, vec![base.clone(), cycle_a.clone()]).await;
        put_test_pathinfo(&store, complete_root.clone(), 64, vec![cycle_a.clone(), cycle_b.clone()]).await;

        put_test_pathinfo(&store, broken_branch_a.clone(), 64, vec![base.clone(), absent_ref.clone()]).await;
        put_test_pathinfo(&store, broken_branch_b.clone(), 64, vec![absent_ref]).await;
        put_test_pathinfo(&store, incomplete_root.clone(), 32, vec![broken_branch_a.clone(), broken_branch_b.clone()])
            .await;
        drop(store);

        let complete_abs = complete_root.to_absolute_path_with_prefix(VIEW_STORE_DIR);
        let incomplete_abs = incomplete_root.to_absolute_path_with_prefix(VIEW_STORE_DIR);
        let queries = vec![complete_abs.clone(), incomplete_abs.clone()];

        let full_action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: false,
            paths: queries.clone(),
        };
        let full_report =
            collect_store_info_batch(&queries, view_context(&fixture, VIEW_STORE_DIR, None, &full_action))
                .await
                .unwrap();
        let full_json_bytes = serde_json::to_string_pretty(&store_info_batch_to_json(&full_report)).unwrap().len();

        let fast_action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: true,
            paths: queries.clone(),
        };
        let fast_report = collect_store_info_closure_members_batch(
            &queries,
            view_context(&fixture, VIEW_STORE_DIR, None, &fast_action),
        )
        .await
        .unwrap();
        let fast_json_bytes = serde_json::to_string(&build_closure_members_batch_json(&fast_report)).unwrap().len();

        assert_eq!(full_report.results.len(), fast_report.results.len());
        for (full_entry, fast_entry) in full_report.results.iter().zip(&fast_report.results) {
            let StoreInfoBatchOutcome::Ok(full_single) = &full_entry.outcome else {
                panic!("expected full ok outcome for {}", full_entry.query);
            };
            let StoreInfoClosureMembersOutcome::Ok(fast_info) = &fast_entry.outcome else {
                panic!("expected fast ok outcome for {}", fast_entry.query);
            };
            let explanation = full_single.runtime_closure.as_ref().expect("full runtime closure present");
            let expected_complete = explanation.completeness == crunch_store::RuntimeClosureCompleteness::Complete;
            assert_eq!(fast_info.completeness == "complete", expected_complete);
            assert_eq!(fast_info.unknown_reference_member_count, explanation.unknown_reference_member_count);
            let mut expected_present_members: Vec<String> = explanation
                .members
                .iter()
                .filter(|member| member.references.is_some())
                .map(|member| member.path_id.clone())
                .collect();
            expected_present_members.sort();
            expected_present_members.dedup();
            assert_eq!(fast_info.members, expected_present_members);
        }

        // Complete root has 4 present members and 0 unknown refs; incomplete root has 4 present members and
        // 1 unknown ref.
        let StoreInfoClosureMembersOutcome::Ok(complete_fast) = &fast_report.results[0].outcome else {
            panic!("complete root must be ok");
        };
        assert_eq!(complete_fast.completeness, "complete");
        assert_eq!(complete_fast.unknown_reference_member_count, 0);
        assert_eq!(complete_fast.members.len(), 4);

        let StoreInfoClosureMembersOutcome::Ok(incomplete_fast) = &fast_report.results[1].outcome else {
            panic!("incomplete root must be ok");
        };
        assert_eq!(incomplete_fast.completeness, "incomplete");
        assert_eq!(incomplete_fast.unknown_reference_member_count, 1);
        assert_eq!(incomplete_fast.members.len(), 4);

        // Compact members-only JSON must be dramatically smaller than full v3 JSON.
        eprintln!(
            "closure_members_only parity payload: fast={fast_json_bytes} bytes, full={full_json_bytes} bytes ({}x smaller)",
            full_json_bytes / fast_json_bytes.max(1)
        );
        assert!(
            fast_json_bytes * 5 < full_json_bytes,
            "expected >5x JSON reduction: fast={fast_json_bytes} bytes, full={full_json_bytes} bytes"
        );
    }

    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_view_refuses_closure_members_only_before_opening_store() {
        let fixture = view_fixture().await;
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone()]));
        let blocker = fixture.state.path().join("not-a-directory-closure-members-view");
        std::fs::write(&blocker, b"not a store").unwrap();

        for (batch, paths) in [
            (false, vec![fixture.inside.clone()]),
            (true, vec![fixture.inside.clone(), fixture.outside.clone()]),
        ] {
            let action = crate::StoreAction::Info {
                batch,
                closure_members_only: true,
                paths: paths.clone(),
            };
            let mut context = view_context(&fixture, VIEW_STORE_DIR, Some(&view), &action);
            context.state_dir = &blocker;
            let error = cmd_store_async(action.clone(), context)
                .await
                .expect_err("restricted view must refuse --closure-members-only before opening store");
            let message = error.to_string();
            assert!(message.contains(crunch_store::RESTRICTED_VIEW_DENIED), "{message}");
            assert!(!message.contains("opening store"), "refusal must precede store open: {message}");
            assert!(!message.contains("inside-view"), "refusal must not leak inside path: {message}");
            assert!(!message.contains("outside-view"), "refusal must not leak outside path: {message}");

            let direct_err = if batch {
                collect_store_info_closure_members_batch(&paths, context).await.err()
            } else {
                collect_store_info_closure_members_single(&paths[0], context).await.err()
            }
            .expect("direct closure-members helper must also fail closed under restricted view");
            assert!(direct_err.to_string().contains(crunch_store::RESTRICTED_VIEW_DENIED), "{direct_err}");
        }

        // Over-limit batch with --closure-members-only also fails closed before opening store.
        let over_limit: Vec<String> = (0..=MAX_STORE_INFO_BATCH_PATHS).map(|index| format!("p-{index}")).collect();
        let over_action = crate::StoreAction::Info {
            batch: true,
            closure_members_only: true,
            paths: over_limit,
        };
        let mut over_context = view_context(&fixture, VIEW_STORE_DIR, None, &over_action);
        over_context.state_dir = &blocker;
        let over_err = cmd_store_async(over_action, over_context)
            .await
            .expect_err("over-limit --closure-members-only batch must fail closed before opening store");
        assert!(over_err.to_string().contains("exceeds maximum"), "{over_err}");
        assert!(!over_err.to_string().contains("opening store"), "{over_err}");
    }

    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_view_refuses_delta_sync_import_store_before_opening_store() {
        let fixture = view_fixture().await;
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone()]));
        let blocker = fixture.state.path().join("not-a-directory-delta-sync-view");
        std::fs::write(&blocker, b"not a store").unwrap();

        let import_action = crate::StoreAction::Delta {
            action: crate::store_delta_cmd::StoreDeltaAction::Sync {
                addr: "127.0.0.1:9".to_string(),
                manifest: None,
                from_catalog: Some(fixture.state.path().join("catalog.json")),
                output_dir: Some(fixture.state.path().join("nars")),
                basis_dir: None,
                basis_from_store: false,
                system: None,
                packages: Vec::new(),
                transport: crate::store_delta_cmd::StoreDeltaTransport::Quic,
                endpoint_id: Some("0".repeat(64)),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 1,
                import_store: true,
            },
        };
        let planned = plan_store_command(&import_action).expect("delta sync --import-store must plan cleanly");
        assert_eq!(
            planned.operation,
            StorePlan::new(StoreLeaf::Pull {
                closure: false,
                http: true
            })
        );
        crate::command_input::admit_store_action_or_block(&import_action)
            .expect("delta sync --import-store must pass command_input admission");

        let mut context = view_context(&fixture, VIEW_STORE_DIR, Some(&view), &import_action);
        context.state_dir = &blocker;
        let error = cmd_store_async(import_action, context)
            .await
            .expect_err("restricted view must refuse delta sync --import-store before opening store");
        let message = error.to_string();
        assert!(message.contains(crunch_store::RESTRICTED_VIEW_DENIED), "{message}");
        assert!(!message.contains("opening store"), "refusal must precede store open: {message}");

        // Without --import-store, plan_store_command retains existing short-circuit behavior.
        let non_import_action = crate::StoreAction::Delta {
            action: crate::store_delta_cmd::StoreDeltaAction::Sync {
                addr: "127.0.0.1:9".to_string(),
                manifest: None,
                from_catalog: Some(fixture.state.path().join("catalog.json")),
                output_dir: Some(fixture.state.path().join("nars")),
                basis_dir: None,
                basis_from_store: false,
                system: None,
                packages: Vec::new(),
                transport: crate::store_delta_cmd::StoreDeltaTransport::Quic,
                endpoint_id: Some("0".repeat(64)),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 1,
                import_store: false,
            },
        };
        assert!(plan_store_command(&non_import_action).is_err());
    }

    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_view_refuses_delta_sync_basis_from_store_before_opening_store() {
        let fixture = view_fixture().await;
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone()]));
        let blocker = fixture.state.path().join("not-a-directory-delta-sync-basis-view");
        std::fs::write(&blocker, b"not a store").unwrap();

        // 1. --basis-from-store without --import-store plans as read-only StoreLeaf::List and is refused
        //    under a restricted view BEFORE opening the store.
        let basis_only_action = crate::StoreAction::Delta {
            action: crate::store_delta_cmd::StoreDeltaAction::Sync {
                addr: "127.0.0.1:9".to_string(),
                manifest: None,
                from_catalog: Some(fixture.state.path().join("catalog.json")),
                output_dir: Some(fixture.state.path().join("nars")),
                basis_dir: None,
                basis_from_store: true,
                system: None,
                packages: Vec::new(),
                transport: crate::store_delta_cmd::StoreDeltaTransport::Quic,
                endpoint_id: Some("0".repeat(64)),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 1,
                import_store: false,
            },
        };
        let planned_readonly =
            plan_store_command(&basis_only_action).expect("delta sync --basis-from-store must plan cleanly");
        assert_eq!(planned_readonly.operation, StorePlan::new(StoreLeaf::List));
        crate::command_input::admit_store_action_or_block(&basis_only_action)
            .expect("delta sync --basis-from-store must pass command_input admission");

        let mut context = view_context(&fixture, VIEW_STORE_DIR, Some(&view), &basis_only_action);
        context.state_dir = &blocker;
        let error = cmd_store_async(basis_only_action, context)
            .await
            .expect_err("restricted view must refuse delta sync --basis-from-store before opening store");
        let message = error.to_string();
        assert!(message.contains(crunch_store::RESTRICTED_VIEW_DENIED), "{message}");
        assert!(!message.contains("opening store"), "refusal must precede store open: {message}");

        // 2. --basis-from-store composed with --import-store plans as StoreLeaf::Pull and is likewise
        //    refused under a restricted view BEFORE opening the store.
        let combined_action = crate::StoreAction::Delta {
            action: crate::store_delta_cmd::StoreDeltaAction::Sync {
                addr: "127.0.0.1:9".to_string(),
                manifest: None,
                from_catalog: Some(fixture.state.path().join("catalog.json")),
                output_dir: Some(fixture.state.path().join("nars")),
                basis_dir: None,
                basis_from_store: true,
                system: None,
                packages: Vec::new(),
                transport: crate::store_delta_cmd::StoreDeltaTransport::Quic,
                endpoint_id: Some("0".repeat(64)),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: true,
            },
        };
        let planned_combined = plan_store_command(&combined_action)
            .expect("delta sync --basis-from-store --import-store must plan cleanly");
        assert_eq!(
            planned_combined.operation,
            StorePlan::new(StoreLeaf::Pull {
                closure: false,
                http: true
            })
        );
        crate::command_input::admit_store_action_or_block(&combined_action)
            .expect("delta sync --basis-from-store --import-store must pass command_input admission");

        let mut combined_context = view_context(&fixture, VIEW_STORE_DIR, Some(&view), &combined_action);
        combined_context.state_dir = &blocker;
        let combined_error = cmd_store_async(combined_action, combined_context)
            .await
            .expect_err("restricted view must refuse combined delta sync before opening store");
        let combined_message = combined_error.to_string();
        assert!(combined_message.contains(crunch_store::RESTRICTED_VIEW_DENIED), "{combined_message}");
        assert!(!combined_message.contains("opening store"), "refusal must precede store open: {combined_message}");
    }

    // r[verify mantle.authority_attenuation.attenuated_store_view]
    #[tokio::test]
    async fn restricted_view_refuses_delta_serve_from_catalog_before_opening_store() {
        let fixture = view_fixture().await;
        let view: std::sync::Arc<dyn crunch_store::LogicalPathView> =
            std::sync::Arc::new(ExactPaths(vec![fixture.inside.clone()]));
        let blocker = fixture.state.path().join("not-a-directory-delta-serve-view");
        std::fs::write(&blocker, b"not a store").unwrap();

        let catalog_serve_action = crate::StoreAction::Delta {
            action: crate::store_delta_cmd::StoreDeltaAction::Serve {
                listen: "127.0.0.1:0".to_string(),
                store_dir: None,
                from_catalog: Some(fixture.state.path().join("catalog.json")),
                system: None,
                transport: crate::store_delta_cmd::StoreDeltaTransport::Quic,
                secret_key_file: None,
                max_requests: Some(1),
                max_payload_bytes: None,
                min_savings_bps: None,
                nar_cache_mb: crate::store_delta_cmd::DEFAULT_SERVE_NAR_CACHE_MB,
                max_concurrent_peers: crate::store_delta_cmd::DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
                stats_interval_secs: Some(30),
            },
        };
        let planned = plan_store_command(&catalog_serve_action).expect("delta serve --from-catalog must plan cleanly");
        assert_eq!(planned.operation, StorePlan::new(StoreLeaf::List));
        crate::command_input::admit_store_action_or_block(&catalog_serve_action)
            .expect("delta serve --from-catalog must pass command_input admission");

        let mut context = view_context(&fixture, VIEW_STORE_DIR, Some(&view), &catalog_serve_action);
        context.state_dir = &blocker;
        let error = cmd_store_async(catalog_serve_action, context)
            .await
            .expect_err("restricted view must refuse delta serve --from-catalog before opening store");
        let message = error.to_string();
        assert!(message.contains(crunch_store::RESTRICTED_VIEW_DENIED), "{message}");
        assert!(!message.contains("opening store"), "refusal must precede store open: {message}");

        // Without --from-catalog, plan_store_command retains existing zero-store-open short-circuit.
        let legacy_serve_action = crate::StoreAction::Delta {
            action: crate::store_delta_cmd::StoreDeltaAction::Serve {
                listen: "127.0.0.1:0".to_string(),
                store_dir: Some(fixture.state.path().join("blobs")),
                from_catalog: None,
                system: None,
                transport: crate::store_delta_cmd::StoreDeltaTransport::Quic,
                secret_key_file: None,
                max_requests: Some(1),
                max_payload_bytes: None,
                min_savings_bps: None,
                nar_cache_mb: crate::store_delta_cmd::DEFAULT_SERVE_NAR_CACHE_MB,
                max_concurrent_peers: crate::store_delta_cmd::DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
                stats_interval_secs: Some(30),
            },
        };
        assert!(plan_store_command(&legacy_serve_action).is_err());
    }

    #[test]
    fn store_cmd_prefix_helpers_treat_mantle_store_first_class() {
        let mantle_paths = vec!["/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-pkg".to_string()];
        let nix_paths = vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-pkg".to_string()];

        assert_eq!(resolve_lazy_effective_store_dir("/mantle/store", &mantle_paths), "/mantle/store");
        assert_eq!(resolve_lazy_effective_store_dir("/mantle/store", &nix_paths), "/nix/store");
        assert_eq!(resolve_lazy_effective_store_dir("/opt/mantle", &nix_paths), "/opt/mantle");

        assert_eq!(resolve_guest_image_store_root(None, Path::new("/mantle/store")), None);
        assert_eq!(resolve_guest_image_store_root(None, Path::new("/nix/store")), None);
        assert_eq!(
            resolve_guest_image_store_root(None, Path::new("/opt/custom-store")),
            Some(Path::new("/opt/custom-store"))
        );
    }

    #[test]
    fn collect_adopt_paths_from_cli_merges_positional_and_file_and_rejects_empty() {
        let err = collect_adopt_paths_from_cli(&[], None).expect_err("empty adopt inputs must fail closed");
        assert!(err.to_string().contains("at least one store path"));

        let temp = tempfile::tempdir().expect("tempdir");
        let list_file = temp.path().join("paths.txt");
        fs::write(
            &list_file,
            "\n/mantle/store/00000000000000000000000000000002-b\n  /mantle/store/00000000000000000000000000000003-c  \n\n",
        )
        .expect("write paths file");
        let combined = collect_adopt_paths_from_cli(
            &["/mantle/store/00000000000000000000000000000001-a".to_string()],
            Some(&list_file),
        )
        .expect("collect merged paths");
        assert_eq!(combined, vec![
            "/mantle/store/00000000000000000000000000000001-a".to_string(),
            "/mantle/store/00000000000000000000000000000002-b".to_string(),
            "/mantle/store/00000000000000000000000000000003-c".to_string(),
        ]);

        let missing = temp.path().join("does-not-exist.txt");
        assert!(collect_adopt_paths_from_cli(&[], Some(&missing)).is_err());
    }

    #[test]
    fn cmd_store_zero_copy_closure_adopt_passes_store_list_and_store_info_with_zero_blobs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_root = temp.path().join("mantle-store");
        let state_dir = temp.path().join("state");
        fs::create_dir_all(&store_root).expect("mkdir store");
        let store_dir = store_root.to_str().expect("utf8 store dir");

        let dep_base = "00000000000000000000000000000001-dep";
        let app_base = "00000000000000000000000000000002-app";
        fs::write(store_root.join(dep_base), b"dep-payload-bytes").expect("write dep");
        fs::create_dir_all(store_root.join(app_base).join("bin")).expect("mkdir app/bin");
        fs::write(
            store_root.join(app_base).join("bin/run"),
            format!("#!/bin/sh\necho {store_dir}/{dep_base}\n").as_bytes(),
        )
        .expect("write app/bin/run");

        let paths_file = temp.path().join("roots.txt");
        fs::write(&paths_file, format!("{store_dir}/{app_base}\n")).expect("write roots.txt");

        cmd_store(
            crate::StoreAction::Adopt {
                zero_copy: true,
                closure: true,
                paths_file: Some(paths_file),
                paths: Vec::new(),
            },
            (&store_root, &state_dir, &[]),
            (crunch_store::StoreBackend::Snix, store_dir),
            None,
            true,
        )
        .expect("cmd_store zero-copy closure adopt must succeed");

        // Verify 0 regular blob files exist under <state_dir>/blobs.
        let blobs_root = state_dir.join("blobs");
        let mut blob_file_count = 0usize;
        let mut stack = vec![blobs_root];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Ok(meta) = fs::symlink_metadata(&path) {
                        if meta.file_type().is_dir() {
                            stack.push(path);
                        } else if meta.file_type().is_file() {
                            blob_file_count += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(blob_file_count, 0, "zero-copy adopt must not duplicate file payloads into <state_dir>/blobs");
        assert!(state_dir.join(crunch_store::STORE_BACKED_BLOBS_INDEX_FILENAME).is_file());

        // Verify `store list` succeeds.
        cmd_store(
            crate::StoreAction::List,
            (&store_root, &state_dir, &[]),
            (crunch_store::StoreBackend::Snix, store_dir),
            None,
            true,
        )
        .expect("cmd_store list must succeed after zero-copy adopt");

        // Verify `store info` succeeds for both the explicit root and the discovered transitive dep.
        cmd_store(
            crate::StoreAction::Info {
                paths: vec![format!("{store_dir}/{app_base}"), format!("{store_dir}/{dep_base}")],
                batch: true,
                closure_members_only: true,
            },
            (&store_root, &state_dir, &[]),
            (crunch_store::StoreBackend::Snix, store_dir),
            None,
            true,
        )
        .expect("cmd_store info batch closure-members-only must succeed after zero-copy adopt");
    }
}
