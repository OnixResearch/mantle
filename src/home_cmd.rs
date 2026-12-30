#![forbid(unsafe_code)]

//! Transactional pure-Rust Home Manager replacement (`mantle home`).
//!
//! Pure validation, 3-tier planning (`immutable` / `reactive` / `seeded`),
//! fail-closed conflict detection, early-cutoff reactive hook selection, and
//! deterministic rollback planning live in `mantle-home-core`. This module
//! provides the thin imperative shell and CLI rendering.

mod apply;
mod doctor;
mod import_hm;
mod manifest_io;
mod profile;
mod storage;
mod systemd;
mod watch;

use std::path::Path;

use mantle_application_contract::OutputFormat;
use mantle_home_core::ConflictPolicy;
use mantle_home_core::GenerationExpectation;
use mantle_home_core::GenerationSummary;
use mantle_home_core::HomeApplyPlan;
use mantle_home_core::HomeDiffReport;
use mantle_home_core::HomeLedger;
use mantle_home_core::HomeStatusReport;
use mantle_home_core::PlanAction;
use mantle_home_core::parse_generation_expectation;
use mantle_home_core::plan_home_apply;
use mantle_home_core::plan_home_diff;
use mantle_home_core::plan_home_status;
use mantle_home_core::summarize_generations;
use serde::Serialize;

use crate::cli::args::HomeAction;
use crate::cli::args::HomeArgs;
use crate::errors::RunError;
use crate::home_cmd::apply::ApplyOutcome;
use crate::home_cmd::apply::ApplyRequest;
use crate::home_cmd::apply::CredentialsPolicy;
use crate::home_cmd::apply::HooksPolicy;
use crate::home_cmd::apply::PreflightPolicy;
use crate::home_cmd::apply::RollbackOutcome;
use crate::home_cmd::apply::execute_apply;
use crate::home_cmd::apply::execute_rollback;
use crate::home_cmd::doctor::run_doctor;
use crate::home_cmd::import_hm::ImportHmOpts;
use crate::home_cmd::import_hm::run_import_hm;
use crate::home_cmd::manifest_io::collect_active_snapshot;
use crate::home_cmd::manifest_io::collect_manifest_snapshot;
use crate::home_cmd::manifest_io::load_and_validate_manifest;
use crate::home_cmd::manifest_io::resolve_home_dir;
use crate::home_cmd::manifest_io::resolve_home_state_dir;
use crate::home_cmd::storage::read_optional_ledger;
use crate::home_cmd::watch::WatchCliOpts;
use crate::home_cmd::watch::run_watch;

pub const HOME_PLAN_SCHEMA: &str = "mantle.home-plan.v1";
pub const HOME_DIFF_SCHEMA: &str = "mantle.home-diff.v1";
pub const HOME_APPLY_SCHEMA: &str = "mantle.home-apply.v1";
pub const HOME_ROLLBACK_SCHEMA: &str = "mantle.home-rollback.v1";
pub const HOME_GENERATIONS_SCHEMA: &str = "mantle.home-generations.v1";
pub const HOME_STATUS_SCHEMA: &str = "mantle.home-status.v1";

struct ApplyCliOpts<'a> {
    manifest_path: &'a Path,
    cli_home: Option<&'a Path>,
    explicit_state_dir: Option<&'a Path>,
    runtime_dir: Option<&'a Path>,
    store_prefix: Option<&'a Path>,
    expectation: GenerationExpectation,
    conflict_policy: ConflictPolicy,
    preflight_policy: PreflightPolicy,
    hooks_policy: HooksPolicy,
    credentials_policy: CredentialsPolicy,
    output_format: OutputFormat,
}

/// Entry point dispatched from `mantle home <subcommand>`.
pub(crate) fn run(
    args: &HomeArgs,
    explicit_state_dir: Option<&Path>,
    store_prefix: Option<&Path>,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    match &args.action {
        HomeAction::Plan { manifest, home, adopt } => {
            let policy = if *adopt {
                ConflictPolicy::Adopt
            } else {
                ConflictPolicy::FailClosed
            };
            run_plan(manifest, home.as_deref(), explicit_state_dir, policy, output_format)
        }
        HomeAction::Diff { manifest, home } => run_diff(manifest, home.as_deref(), explicit_state_dir, output_format),
        HomeAction::Apply {
            manifest,
            home,
            expect_generation,
            skip_preflight,
            skip_hooks,
            skip_credentials,
            runtime_dir,
            adopt,
        } => {
            let policy = if *adopt {
                ConflictPolicy::Adopt
            } else {
                ConflictPolicy::FailClosed
            };
            let preflight = if *skip_preflight {
                PreflightPolicy::Skip
            } else {
                PreflightPolicy::Run
            };
            let hooks_policy = if *skip_hooks {
                HooksPolicy::Skip
            } else {
                HooksPolicy::Run
            };
            let credentials_policy = if *skip_credentials {
                CredentialsPolicy::Skip
            } else {
                CredentialsPolicy::Materialize
            };
            let expectation = match expect_generation {
                Some(raw) => parse_generation_expectation(raw).map_err(|err| RunError::Eval(err.to_string()))?,
                None => GenerationExpectation::Any,
            };
            run_apply(&ApplyCliOpts {
                manifest_path: manifest,
                cli_home: home.as_deref(),
                explicit_state_dir,
                runtime_dir: runtime_dir.as_deref(),
                store_prefix,
                expectation,
                conflict_policy: policy,
                preflight_policy: preflight,
                hooks_policy,
                credentials_policy,
                output_format,
            })
        }
        HomeAction::Rollback { to, home, adopt } => {
            let policy = if *adopt {
                ConflictPolicy::Adopt
            } else {
                ConflictPolicy::FailClosed
            };
            run_rollback(*to, home.as_deref(), explicit_state_dir, policy, output_format)
        }
        HomeAction::Generations { home } => run_generations(home.as_deref(), explicit_state_dir, output_format),
        HomeAction::Status { home } => run_status(home.as_deref(), explicit_state_dir, output_format),
        HomeAction::ImportHm {
            generation_dir,
            user,
            out,
            format,
        } => run_import_hm(&ImportHmOpts {
            generation_dir: generation_dir.as_deref(),
            user: user.as_deref(),
            out_path: out.as_deref(),
            format: *format,
            output_format,
        }),
        HomeAction::Doctor { home, fix } => run_doctor(home.as_deref(), explicit_state_dir, *fix, output_format),
        HomeAction::Watch {
            manifest,
            home,
            watch_dir,
            debounce_ms,
            poll_ms,
            max_events,
            once,
            adopt,
            skip_preflight,
            skip_hooks,
            skip_credentials,
            runtime_dir,
        } => run_watch(&WatchCliOpts {
            manifest_path: manifest,
            watch_dir: watch_dir.as_deref(),
            cli_home: home.as_deref(),
            explicit_state_dir,
            runtime_dir: runtime_dir.as_deref(),
            store_prefix,
            debounce_ms: *debounce_ms,
            poll_ms: *poll_ms,
            max_events: *max_events,
            once: *once,
            conflict_policy: if *adopt {
                ConflictPolicy::Adopt
            } else {
                ConflictPolicy::FailClosed
            },
            preflight_policy: if *skip_preflight {
                PreflightPolicy::Skip
            } else {
                PreflightPolicy::Run
            },
            hooks_policy: if *skip_hooks {
                HooksPolicy::Skip
            } else {
                HooksPolicy::Run
            },
            credentials_policy: if *skip_credentials {
                CredentialsPolicy::Skip
            } else {
                CredentialsPolicy::Materialize
            },
            output_format,
        }),
    }
}

fn run_plan(
    manifest_path: &Path,
    cli_home: Option<&Path>,
    explicit_state_dir: Option<&Path>,
    conflict_policy: ConflictPolicy,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    let loaded = load_and_validate_manifest(manifest_path)?;
    let home_dir = resolve_home_dir(cli_home, loaded.manifest.home_dir.as_deref())?;
    let state_dir = resolve_home_state_dir(explicit_state_dir, &home_dir)?;
    let ledger = read_optional_ledger(&state_dir)?;
    let snapshot = collect_manifest_snapshot(&home_dir, &loaded.manifest, ledger.as_ref())?;
    let plan = plan_home_apply(&loaded.manifest, ledger.as_ref(), &snapshot, conflict_policy)
        .map_err(|err| RunError::Eval(err.to_string()))?;

    if output_format == OutputFormat::Json {
        let payload = serde_json::json!({
            "schema": HOME_PLAN_SCHEMA,
            "home_dir": home_dir.display().to_string(),
            "state_dir": state_dir.display().to_string(),
            "plan": plan,
        });
        return emit_json(&payload, "mantle home plan");
    }
    print!("{}", render_plan_human(&home_dir, &plan));
    Ok(())
}

fn run_diff(
    manifest_path: &Path,
    cli_home: Option<&Path>,
    explicit_state_dir: Option<&Path>,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    let loaded = load_and_validate_manifest(manifest_path)?;
    let home_dir = resolve_home_dir(cli_home, loaded.manifest.home_dir.as_deref())?;
    let state_dir = resolve_home_state_dir(explicit_state_dir, &home_dir)?;
    let ledger = read_optional_ledger(&state_dir)?;
    let snapshot = collect_manifest_snapshot(&home_dir, &loaded.manifest, ledger.as_ref())?;
    let report =
        plan_home_diff(&loaded.manifest, ledger.as_ref(), &snapshot).map_err(|err| RunError::Eval(err.to_string()))?;

    if output_format == OutputFormat::Json {
        let payload = serde_json::json!({
            "schema": HOME_DIFF_SCHEMA,
            "home_dir": home_dir.display().to_string(),
            "state_dir": state_dir.display().to_string(),
            "diff": report,
        });
        return emit_json(&payload, "mantle home diff");
    }
    print!("{}", render_diff_human(&home_dir, &report));
    Ok(())
}

fn run_apply(opts: &ApplyCliOpts<'_>) -> Result<(), RunError> {
    let loaded = load_and_validate_manifest(opts.manifest_path)?;
    let home_dir = resolve_home_dir(opts.cli_home, loaded.manifest.home_dir.as_deref())?;
    let state_dir = resolve_home_state_dir(opts.explicit_state_dir, &home_dir)?;
    let req = ApplyRequest {
        manifest: &loaded.manifest,
        manifest_dir: &loaded.manifest_dir,
        home_dir: &home_dir,
        state_dir: &state_dir,
        runtime_dir: opts.runtime_dir,
        store_prefix: opts.store_prefix,
        expectation: opts.expectation,
        conflict_policy: opts.conflict_policy,
        preflight_policy: opts.preflight_policy,
        hooks_policy: opts.hooks_policy,
        credentials_policy: opts.credentials_policy,
    };
    let outcome = execute_apply(&req)?;
    emit_apply_outcome(&home_dir, &state_dir, &outcome, opts.output_format)
}

fn run_rollback(
    target_gen: Option<u64>,
    cli_home: Option<&Path>,
    explicit_state_dir: Option<&Path>,
    conflict_policy: ConflictPolicy,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    let home_dir = resolve_home_dir(cli_home, None)?;
    let state_dir = resolve_home_state_dir(explicit_state_dir, &home_dir)?;
    let outcome = execute_rollback(&home_dir, &state_dir, target_gen, conflict_policy)?;
    emit_rollback_outcome(&home_dir, &state_dir, &outcome, output_format)
}

fn run_generations(
    cli_home: Option<&Path>,
    explicit_state_dir: Option<&Path>,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    let state_dir = match explicit_state_dir {
        Some(dir) => resolve_home_state_dir(Some(dir), Path::new("/"))?,
        None => {
            let home_dir = resolve_home_dir(cli_home, None)?;
            resolve_home_state_dir(None, &home_dir)?
        }
    };
    let ledger = read_optional_ledger(&state_dir)?.unwrap_or_else(HomeLedger::empty);
    let generations = summarize_generations(&ledger).map_err(|err| RunError::Internal(err.to_string()))?;

    if output_format == OutputFormat::Json {
        let payload = serde_json::json!({
            "schema": HOME_GENERATIONS_SCHEMA,
            "state_dir": state_dir.display().to_string(),
            "active_generation": ledger.active_generation,
            "count": generations.len(),
            "generations": generations,
        });
        return emit_json(&payload, "mantle home generations");
    }
    print!("{}", render_generations_human(&state_dir, &generations));
    Ok(())
}

fn run_status(
    cli_home: Option<&Path>,
    explicit_state_dir: Option<&Path>,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    let home_dir = resolve_home_dir(cli_home, None)?;
    let state_dir = resolve_home_state_dir(explicit_state_dir, &home_dir)?;
    let ledger = read_optional_ledger(&state_dir)?;
    let snapshot = collect_active_snapshot(&home_dir, ledger.as_ref())?;
    let status = plan_home_status(ledger.as_ref(), &snapshot).map_err(|err| RunError::Internal(err.to_string()))?;

    if output_format == OutputFormat::Json {
        let payload = serde_json::json!({
            "schema": HOME_STATUS_SCHEMA,
            "home_dir": home_dir.display().to_string(),
            "state_dir": state_dir.display().to_string(),
            "status": status,
        });
        return emit_json(&payload, "mantle home status");
    }
    print!("{}", render_status_human(&home_dir, &state_dir, &status));
    Ok(())
}

fn emit_apply_outcome(
    home_dir: &Path,
    state_dir: &Path,
    outcome: &ApplyOutcome,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    if output_format == OutputFormat::Json {
        let payload = serde_json::json!({
            "schema": HOME_APPLY_SCHEMA,
            "home_dir": home_dir.display().to_string(),
            "state_dir": state_dir.display().to_string(),
            "ok": outcome.ok,
            "applied": outcome.applied,
            "rolled_back": outcome.rolled_back,
            "from_generation": outcome.from_generation,
            "active_generation": outcome.active_generation,
            "manifest_blake3": outcome.manifest_blake3,
            "preflight_ran": outcome.preflight_ran,
            "plan": outcome.plan,
            "hooks_executed": outcome.hooks_executed,
            "hooks_skipped": outcome.hooks_skipped,
            "units_reloaded": outcome.units_reloaded,
            "units_skipped": outcome.units_skipped,
            "profile_dir": outcome.profile_dir,
            "profile_bins_count": outcome.profile_bins_count,
            "credentials_materialized": outcome.credentials_materialized,
            "credentials_skipped": outcome.credentials_skipped,
            "error": outcome.error,
        });
        emit_json(&payload, "mantle home apply")?;
        if outcome.ok {
            return Ok(());
        }
        return Err(RunError::Reported(1));
    }

    if outcome.ok {
        let gen_label = outcome.active_generation.map_or_else(|| String::from("none"), |id| id.to_string());
        if outcome.applied {
            println!(
                "mantle home apply: generation {gen_label} active (blake3:{}, hooks_run={}, hooks_skipped={})",
                short_digest(&outcome.manifest_blake3),
                outcome.hooks_executed.len(),
                outcome.hooks_skipped.len(),
            );
        } else {
            println!("mantle home apply: already in sync at generation {gen_label} (0 mutations, 0 hooks)");
        }
        return Ok(());
    }

    if let Some(err) = &outcome.error {
        eprintln!("error: {err}");
    }
    for conflict in &outcome.plan.conflicts {
        eprintln!("  conflict [{}]: {:?}", conflict.path, conflict.reason);
    }
    Err(RunError::Reported(1))
}

fn emit_rollback_outcome(
    home_dir: &Path,
    state_dir: &Path,
    outcome: &RollbackOutcome,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    if output_format == OutputFormat::Json {
        let payload = serde_json::json!({
            "schema": HOME_ROLLBACK_SCHEMA,
            "home_dir": home_dir.display().to_string(),
            "state_dir": state_dir.display().to_string(),
            "ok": outcome.ok,
            "rolled_back": outcome.rolled_back,
            "from_generation": outcome.from_generation,
            "active_generation": outcome.active_generation,
            "is_noop": outcome.is_noop,
            "plan": outcome.plan,
            "hooks_executed": outcome.hooks_executed,
            "units_reloaded": outcome.units_reloaded,
            "units_skipped": outcome.units_skipped,
            "profile_dir": outcome.profile_dir,
            "error": outcome.error,
        });
        emit_json(&payload, "mantle home rollback")?;
        if outcome.ok {
            return Ok(());
        }
        return Err(RunError::Reported(1));
    }

    if outcome.ok {
        if outcome.is_noop {
            println!("mantle home rollback: already at generation {}", outcome.active_generation);
        } else {
            println!(
                "mantle home rollback: {} -> {} (hooks_run={})",
                outcome.from_generation,
                outcome.active_generation,
                outcome.hooks_executed.len()
            );
        }
        return Ok(());
    }
    if let Some(err) = &outcome.error {
        eprintln!("error: {err}");
    }
    for conflict in &outcome.plan.conflicts {
        eprintln!("  conflict [{}]: {:?}", conflict.path, conflict.reason);
    }
    Err(RunError::Reported(1))
}

fn emit_json<T: Serialize>(value: &T, label: &str) -> Result<(), RunError> {
    let rendered = serde_json::to_string_pretty(value)
        .map_err(|err| RunError::Internal(format!("{label}: serializing JSON: {err}")))?;
    println!("{rendered}");
    Ok(())
}

fn render_plan_human(home_dir: &Path, plan: &HomeApplyPlan) -> String {
    let mut out = format!(
        "mantle home plan: user={} home={} manifest=b3:{} gen={:?}->{}\n",
        plan.user,
        home_dir.display(),
        short_digest(&plan.manifest_blake3),
        plan.from_generation,
        plan.next_generation
    );
    for file in &plan.files {
        out.push_str(&format!(
            "  {:<9} [{:<9}] {}\n",
            action_tag(file.action),
            format!("{:?}", file.mode).to_ascii_lowercase(),
            file.path
        ));
    }
    for unit in &plan.user_units {
        out.push_str(&format!("  {:<9} [user-unit] {}\n", action_tag(unit.action), unit.path));
    }
    if !plan.reload_hooks_to_run.is_empty() {
        out.push_str("  reload_hooks:\n");
        for hook in &plan.reload_hooks_to_run {
            out.push_str(&format!("    - {} (triggers: {})\n", hook.name, hook.trigger_paths.join(", ")));
        }
    }
    if !plan.conflicts.is_empty() {
        out.push_str(&format!("  conflicts: {} (fail-closed)\n", plan.conflicts.len()));
    }
    out
}

fn render_diff_human(home_dir: &Path, report: &HomeDiffReport) -> String {
    let mut out = format!(
        "mantle home diff: home={} manifest=b3:{} in_sync={} drifted={} conflicts={}\n",
        home_dir.display(),
        short_digest(&report.manifest_blake3),
        report.in_sync,
        report.drifted_count,
        report.conflict_count
    );
    for entry in &report.entries {
        out.push_str(&format!("  {:<20} {} ({})\n", format!("{:?}", entry.drift), entry.path, entry.detail));
    }
    out
}

fn render_generations_human(state_dir: &Path, rows: &[GenerationSummary]) -> String {
    if rows.is_empty() {
        return format!("No mantle home generations recorded under {}.\n", state_dir.display());
    }
    let mut out = String::from("GEN  ACTIVE  USER      DIGEST        FILES (IMM/REA/SED)  UNITS\n");
    for row in rows {
        let marker = if row.active { "*" } else { " " };
        out.push_str(&format!(
            "{:<4} {:<6}  {:<8}  {}  {:>5} ({}/{}/{})        {}\n",
            row.generation,
            marker,
            row.user,
            short_digest(&row.manifest_blake3),
            row.file_count,
            row.immutable_count,
            row.reactive_count,
            row.seeded_count,
            row.unit_count
        ));
    }
    out
}

fn render_status_human(home_dir: &Path, state_dir: &Path, status: &HomeStatusReport) -> String {
    let gen_text = status.active_generation.map_or_else(|| String::from("none"), |id| id.to_string());
    let mut out = format!(
        "mantle home status: active_gen={gen_text} generations={} clean={} home={} state={}\n",
        status.generation_count,
        status.clean,
        home_dir.display(),
        state_dir.display()
    );
    out.push_str(&format!(
        "  tiers: immutable={} reactive={} seeded={} user_units={} packages={} credentials={} reload_hooks={}\n",
        status.tiers.immutable,
        status.tiers.reactive,
        status.tiers.seeded,
        status.tiers.user_units,
        status.tiers.packages,
        status.tiers.credentials,
        status.tiers.reload_hooks
    ));
    for item in &status.drifted {
        out.push_str(&format!("  drift: {} ({:?}: {})\n", item.path, item.drift, item.detail));
    }
    out
}

fn action_tag(action: PlanAction) -> &'static str {
    match action {
        PlanAction::Create => "CREATE",
        PlanAction::Update => "UPDATE",
        PlanAction::Keep => "KEEP",
        PlanAction::Remove => "REMOVE",
        PlanAction::SeedSkip => "SEED-SKIP",
        PlanAction::Conflict => "CONFLICT",
    }
}

fn short_digest(hex: &str) -> &str {
    hex.get(..12).unwrap_or(hex)
}
