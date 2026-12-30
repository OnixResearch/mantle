#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use super::*;

pub(super) fn run_shell_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    let Command::Shell(shell) = command else {
        return Err(RunError::Internal("shell helper requires a shell command".to_string()));
    };
    let ShellCommandArgs {
        name,
        packages,
        import_paths,
        jobs,
        no_substitute: _,
        signing_key,
        trust_unsigned,
        command: cmd_argv,
        run_script,
        with_paths,
        no_hook,
        strict_hooks,
        ignore_environment,
        keep_env,
        print_env,
        direnv_hook,
        direnv_install,
        profile,
        from_flake_lock,
        from_nix_dev_env,
        from_foreign_drv,
        from_devenv,
        auto,
        write_flake_lock,
        emit_crunch_ncl,
    } = shell.as_ref();
    shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
        name: name.as_deref(),
        packages,
        import_paths,
        jobs: *jobs,
        signing_key: signing_key.as_deref(),
        is_unsigned_trusted: *trust_unsigned,
        command_argv: cmd_argv,
        run_script: run_script.as_deref(),
        with_paths,
        hook_execution: shell_cmd::HookExecutionMode::from(*no_hook),
        strict_hooks: shell_cmd::StrictHookMode::from(*strict_hooks),
        ignore_environment: *ignore_environment,
        keep_env,
        print_env: print_env.as_deref(),
        direnv_hook: *direnv_hook,
        direnv_install: direnv_install.as_ref().map(|opt| opt.as_deref()),
        profile: profile.as_deref(),
        from_flake_lock: from_flake_lock.as_deref(),
        from_nix_dev_env: from_nix_dev_env.as_deref(),
        from_foreign_drv: from_foreign_drv.as_deref(),
        from_devenv: from_devenv.as_deref(),
        auto_discover: *auto,
        write_flake_lock: write_flake_lock.as_deref(),
        emit_crunch_ncl: *emit_crunch_ncl,
        output_dir: &ctx.store,
        state_dir: &ctx.resolved_state_dir,
        store_prefix: &ctx.store_prefix,
        backend: ctx.store_backend,
        is_verbose: ctx.verbose,
        source_admission: ctx.store_source_admission().as_ref(),
    })
}

pub(super) fn run_develop_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    let Command::Develop(develop) = command else {
        return Err(RunError::Internal("develop helper requires a develop command".to_string()));
    };
    let DevelopCommandArgs {
        name,
        packages,
        import_paths,
        jobs,
        no_substitute: _,
        signing_key,
        trust_unsigned,
        command: cmd_argv,
        run_script,
        with_paths,
        no_hook,
        strict_hooks,
        ignore_environment,
        keep_env,
        print_env,
        direnv_hook,
        direnv_install,
        profile,
        from_flake_lock,
        from_nix_dev_env,
        from_foreign_drv,
        from_devenv,
        auto,
        write_flake_lock,
        emit_crunch_ncl,
    } = develop.as_ref();
    shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
        name: name.as_deref(),
        packages,
        import_paths,
        jobs: *jobs,
        signing_key: signing_key.as_deref(),
        is_unsigned_trusted: *trust_unsigned,
        command_argv: cmd_argv,
        run_script: run_script.as_deref(),
        with_paths,
        hook_execution: shell_cmd::HookExecutionMode::from(*no_hook),
        strict_hooks: shell_cmd::StrictHookMode::from(*strict_hooks),
        ignore_environment: *ignore_environment,
        keep_env,
        print_env: print_env.as_deref(),
        direnv_hook: *direnv_hook,
        direnv_install: direnv_install.as_ref().map(|opt| opt.as_deref()),
        profile: profile.as_deref(),
        from_flake_lock: from_flake_lock.as_deref(),
        from_nix_dev_env: from_nix_dev_env.as_deref(),
        from_foreign_drv: from_foreign_drv.as_deref(),
        from_devenv: from_devenv.as_deref(),
        auto_discover: *auto,
        write_flake_lock: write_flake_lock.as_deref(),
        emit_crunch_ncl: *emit_crunch_ncl,
        output_dir: &ctx.store,
        state_dir: &ctx.resolved_state_dir,
        store_prefix: &ctx.store_prefix,
        backend: ctx.store_backend,
        is_verbose: ctx.verbose,
        source_admission: ctx.store_source_admission().as_ref(),
    })
}

pub(super) fn try_fast_direnv_export_main() -> Option<ExitCode> {
    let raw_args: Vec<String> =
        std::env::args_os().skip(1).map(|arg| arg.into_string().ok()).collect::<Option<Vec<_>>>()?;

    let mut idx = 0usize;
    let mut nix_compat = false;
    if raw_args.get(idx).map(String::as_str) == Some("--nix-compat") {
        nix_compat = true;
        idx += 1;
    }
    if raw_args.get(idx).map(String::as_str) != Some("direnv")
        || raw_args.get(idx + 1).map(String::as_str) != Some("export")
    {
        return None;
    }
    idx += 2;

    let mut format = String::from("sh");
    let mut selector: Option<String> = None;
    let mut from_flake_lock: Option<PathBuf> = None;
    let mut from_devenv: Option<PathBuf> = None;
    let mut extra_args: Vec<String> = Vec::new();

    while idx < raw_args.len() {
        let tok = raw_args[idx].as_str();
        if tok == "-h" || tok == "--help" || tok == "--no-cache" {
            return None;
        }
        if !extra_args.is_empty() {
            extra_args.push(raw_args[idx].clone());
            idx += 1;
            continue;
        }
        if tok == "--format" {
            format = raw_args.get(idx + 1)?.clone();
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--format=") {
            format = val.to_string();
            idx += 1;
        } else if tok == "--selector" {
            selector = Some(raw_args.get(idx + 1)?.clone());
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--selector=") {
            selector = Some(val.to_string());
            idx += 1;
        } else if tok == "--from-flake-lock" {
            from_flake_lock = Some(PathBuf::from(raw_args.get(idx + 1)?));
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--from-flake-lock=") {
            from_flake_lock = Some(PathBuf::from(val));
            idx += 1;
        } else if tok == "--from-devenv" {
            from_devenv = Some(PathBuf::from(raw_args.get(idx + 1)?));
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--from-devenv=") {
            from_devenv = Some(PathBuf::from(val));
            idx += 1;
        } else if tok == "--nix-compat" {
            nix_compat = true;
            idx += 1;
        } else if tok == "--verbose"
            || tok == "-v"
            || tok == "--json"
            || tok == "--store"
            || tok == "--store-prefix"
            || tok == "--state-dir"
        {
            return None;
        } else {
            extra_args.push(raw_args[idx].clone());
            idx += 1;
        }
    }

    let fmt: direnv_fast::DirenvShellFormat = format.parse().ok()?;
    let cfg = direnv_fast::DirenvFastCacheConfig::from_env();
    if cfg.no_cache {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let effective_selector = selector.clone().or_else(|| extra_args.first().filter(|s| !s.starts_with('-')).cloned());

    let mut cache_extra_args = extra_args;
    if let Some(lock_path) = from_flake_lock {
        cache_extra_args.push(format!("--from-flake-lock={}", lock_path.display()));
    }
    if let Some(devenv_path) = from_devenv {
        cache_extra_args.push(format!("--from-devenv={}", devenv_path.display()));
    }
    if nix_compat {
        cache_extra_args.push("--nix-compat".to_string());
    }

    let hit =
        direnv_fast::try_direnv_cache_hit(&cwd, fmt, effective_selector.as_deref(), &cache_extra_args, &cfg).ok()??;
    print!("{}", hit.output);
    Some(ExitCode::from(0))
}

pub(super) fn run_direnv_command(args: &Args, command: &DirenvCommand) -> Result<(), RunError> {
    match command {
        DirenvCommand::Hook { shell } => {
            let fmt: direnv_fast::DirenvShellFormat = shell.parse()?;
            let hook = direnv_fast::render_native_shell_hook(fmt)?;
            print!("{hook}");
            Ok(())
        }
        DirenvCommand::Export {
            format,
            selector,
            from_flake_lock,
            from_devenv,
            no_cache,
            extra_args,
        } => {
            let fmt: direnv_fast::DirenvShellFormat = format.parse()?;
            let cwd = current_dir_or_error()?;
            let mut cfg = direnv_fast::DirenvFastCacheConfig::from_env();
            if *no_cache {
                cfg.no_cache = true;
            }
            let effective_selector = selector
                .as_deref()
                .or_else(|| extra_args.first().map(String::as_str).filter(|s| !s.starts_with('-')));

            let mut cache_extra_args = extra_args.clone();
            if let Some(lock_path) = from_flake_lock {
                cache_extra_args.push(format!("--from-flake-lock={}", lock_path.display()));
            }
            if let Some(devenv_path) = from_devenv {
                cache_extra_args.push(format!("--from-devenv={}", devenv_path.display()));
            }
            if args.nix_compat {
                cache_extra_args.push("--nix-compat".to_string());
            }

            let result =
                direnv_fast::direnv_export_cached(&cwd, fmt, effective_selector, &cache_extra_args, &cfg, || {
                    let host_env = shell_cmd::snapshot_host_env_fast();
                    if from_flake_lock.is_none()
                        && from_devenv.is_none()
                        && let Some(rendered) = direnv_fast::try_export_native_mantle_devshell(&cwd, &host_env, fmt)?
                    {
                        return Ok(rendered);
                    }
                    let ctx = build_run_context(args)?;
                    let sidecar =
                        shell_cmd::compute_bridged_or_project_sidecar_for_direnv(&shell_cmd::DirenvResolveRequest {
                            project_dir: &cwd,
                            selector: effective_selector,
                            from_flake_lock: from_flake_lock.as_deref(),
                            from_devenv: from_devenv.as_deref(),
                            output_dir: &ctx.store,
                            state_dir: &ctx.resolved_state_dir,
                            store_prefix: &ctx.store_prefix,
                            backend: ctx.store_backend,
                            is_verbose: ctx.verbose,
                            source_admission: ctx.store_source_admission().as_ref(),
                        })?;
                    direnv_fast::render_sidecar_for_shell(&sidecar, &host_env, fmt)
                })?;
            print!("{}", result.output);
            Ok(())
        }
    }
}

pub(super) fn exit_if_nonzero(code: i32) -> Result<(), RunError> {
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

pub(super) fn run_nixpkgs_index_command(ctx: &RunContext, command: &NixpkgsIndexCommand) -> Result<(), RunError> {
    match command {
        NixpkgsIndexCommand::Sync {
            system,
            catalogs,
            output,
            offline,
            attrs,
        } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let effective_store_prefix = if ctx.store_prefix == "/mantle/store" && Path::new("/nix/store").is_dir() {
                "/nix/store"
            } else {
                ctx.store_prefix.as_str()
            };
            let mut opts = nixpkgs_adhoc::default_adhoc_resolve_options(effective_store_prefix, &effective_system);
            if *offline {
                opts.offline = true;
            }
            if let Some(out_path) = output {
                opts.cache_index_path = Some(out_path.clone());
            }
            let report = nixpkgs_adhoc::sync_nixpkgs_index(&effective_system, attrs, catalogs, &opts)?;
            if ctx.json {
                let json = serde_json::to_string_pretty(&report)
                    .map_err(|err| RunError::Internal(format!("serializing nixpkgs index sync report: {err}")))?;
                println!("{json}");
            } else {
                println!(
                    "synced nixpkgs index {} (system={}, seeded_from_catalogs={}, resolved_from_hydra={}, total_entries={})",
                    report.index_path.display(),
                    report.system,
                    report.seeded_from_catalogs,
                    report.resolved_from_hydra,
                    report.total_entries,
                );
                for (attr, err) in &report.failed_attrs {
                    eprintln!("warning: failed to resolve nixpkgs attr '{attr}': {err}");
                }
            }
            Ok(())
        }
    }
}

pub(super) fn run_nix_index_command(ctx: &RunContext, command: &NixIndexCommand) -> Result<(), RunError> {
    match command {
        NixIndexCommand::Locate { system, index, binary } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let matches = nix_index_db::lookup_binary_in_nix_index(binary, &effective_system, index.as_deref())?;
            if ctx.json {
                let json = serde_json::to_string_pretty(&matches)
                    .map_err(|err| RunError::Internal(format!("serializing nix-index locate matches: {err}")))?;
                println!("{json}");
            } else {
                print!("{}", nix_index_db::render_locate_output(&matches));
            }
            Ok(())
        }
        NixIndexCommand::Build {
            store_dir,
            catalog,
            output,
            system,
        } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let out_path = output
                .clone()
                .or_else(|| nix_index_db::default_nix_index_path(&effective_system))
                .ok_or_else(|| {
                    RunError::Internal(
                        "cannot determine default nix-index output path: set HOME/XDG_CACHE_HOME or pass --output"
                            .to_string(),
                    )
                })?;
            let store_dirs = if store_dir.is_empty() {
                vec![PathBuf::from("/nix/store"), nixpkgs_adhoc::default_user_store_dir()]
            } else {
                store_dir.clone()
            };
            let count = nix_index_db::build_local_nix_index(&store_dirs, catalog, &out_path)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "output": out_path,
                    "system": effective_system,
                    "entries": count,
                });
                let json = serde_json::to_string_pretty(&payload)
                    .map_err(|err| RunError::Internal(format!("serializing nix-index build report: {err}")))?;
                println!("{json}");
            } else {
                println!("built nix-index {} ({count} entries)", out_path.display());
            }
            Ok(())
        }
        NixIndexCommand::Sync { url, output, system } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let out_path = output
                .clone()
                .or_else(|| nix_index_db::default_nix_index_path(&effective_system))
                .ok_or_else(|| {
                    RunError::Internal(
                        "cannot determine default nix-index output path: set HOME/XDG_CACHE_HOME or pass --output"
                            .to_string(),
                    )
                })?;
            let installed = nix_index_db::sync_upstream_nix_index_db(&effective_system, url.as_deref(), &out_path)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "output": installed,
                    "system": effective_system,
                    "url": url.clone().unwrap_or_else(|| nix_index_db::default_upstream_nix_index_url(&effective_system)),
                });
                let json = serde_json::to_string_pretty(&payload)
                    .map_err(|err| RunError::Internal(format!("serializing nix-index sync report: {err}")))?;
                println!("{json}");
            } else {
                println!("synced nix-index database to {}", installed.display());
            }
            Ok(())
        }
        NixIndexCommand::Hook { shell } => {
            let rendered = nix_index_db::render_command_not_found_hook(shell)?;
            print!("{rendered}");
            Ok(())
        }
    }
}

pub(super) fn run_migrate_flake_command(
    ctx: &RunContext,
    output: Option<&Path>,
    name: Option<&str>,
    dual_envrc: bool,
    emit_flake_shim: bool,
    force: bool,
) -> Result<(), RunError> {
    let cwd = current_dir_or_error()?;
    let lock = shell_cmd::resolve_project_devshell_lock_for_migration(&cwd, name, force, ctx.verbose)?;
    let out_path = output.unwrap_or_else(|| Path::new("mantle.ncl"));
    let written = mantle_ux::migrate_devshell_to_crunch_ncl(&cwd, &lock, out_path, force)?;
    let envrc_written = if dual_envrc {
        Some(crate::nix_onramp_cmd::write_dual_stack_envrc(&cwd, force)?)
    } else {
        None
    };
    let flake_shim_written = if emit_flake_shim {
        let rel = out_path.to_string_lossy();
        Some(crate::nix_onramp_cmd::write_flake_mantle_compat_shim(&cwd, &rel, force)?)
    } else {
        None
    };
    if ctx.json {
        let payload = serde_json::json!({
            "output": written,
            "devshell": lock.name,
            "system": lock.system,
            "store_paths": lock.store_paths.len(),
            "env_vars": lock.sidecar.env.len(),
            "path_entries": lock.sidecar.path_entries.len(),
            "dual_envrc": envrc_written,
            "flake_shim": flake_shim_written,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing migrate-flake report: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "migrated devShell '{}' ({} store path(s), {} env var(s)) to {}",
            lock.name,
            lock.store_paths.len(),
            lock.sidecar.env.len(),
            written.display(),
        );
        if let Some(path) = envrc_written {
            println!("wrote dual-stack .envrc: {}", path.display());
        }
        if let Some(path) = flake_shim_written {
            println!("wrote bidirectional flake compat shim: {}", path.display());
        }
    }
    Ok(())
}

pub(super) fn resolve_compat_bin_dir(bin_dir: Option<&Path>) -> Result<PathBuf, RunError> {
    match bin_dir {
        Some(dir) => Ok(dir.to_path_buf()),
        None => {
            let home = std::env::var_os("HOME").ok_or_else(|| {
                RunError::Internal(
                    "cannot determine default compat shim directory: HOME is not set; pass --bin-dir <DIR>".to_string(),
                )
            })?;
            Ok(PathBuf::from(home).join(".local").join("bin"))
        }
    }
}

pub(super) fn run_compat_command(ctx: &RunContext, command: &CompatCommand) -> Result<(), RunError> {
    match command {
        CompatCommand::Devenv { args } => {
            let cwd = current_dir_or_error()?;
            let system = shell_cmd::current_host_system();
            exit_if_nonzero(compat_shims::cmd_compat_devenv(args, &cwd, &system)?)
        }
        CompatCommand::Nix { args } => dispatch_nix_compat(ctx, "nix", args),
        CompatCommand::NixShell { args } => dispatch_nix_compat(ctx, "nix-shell", args),
        CompatCommand::NixStore { args } => dispatch_nix_compat(ctx, "nix-store", args),
        CompatCommand::NixPrefetchUrl { args } => dispatch_nix_compat(ctx, "nix-prefetch-url", args),
        CompatCommand::Install { bin_dir, mode, force } => {
            let target_dir = resolve_compat_bin_dir(bin_dir.as_deref())?;
            let compat_mode = mantlepkgs_core::CompatMode::parse(mode)
                .map_err(|err| RunError::Build(format!("compat install: {:?}", err.diagnostics)))?;
            let mantle_bin = std::env::current_exe()
                .map_err(|err| RunError::Internal(format!("resolving current mantle executable: {err}")))?;
            let installed =
                crate::nix_onramp_cmd::install_compat_shims_with_mode(&target_dir, &mantle_bin, compat_mode, *force)?;
            for shim_path in &installed {
                println!("installed compat shim ({}): {}", compat_mode.as_str(), shim_path.display());
            }
            Ok(())
        }
        CompatCommand::Uninstall { bin_dir } => {
            let target_dir = resolve_compat_bin_dir(bin_dir.as_deref())?;
            let removed = crate::nix_onramp_cmd::uninstall_compat_shims(&target_dir)?;
            if removed.is_empty() {
                println!("no Mantle-managed compat shims found in {}", target_dir.display());
            } else {
                for shim_path in &removed {
                    println!("removed compat shim: {}", shim_path.display());
                }
            }
            Ok(())
        }
    }
}

pub(super) fn normalize_nix_compat_flake_ref(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed == "." {
        return None;
    }
    if let Some((_, frag)) = trimmed.split_once('#') {
        let leaf = frag.rsplit('.').next().unwrap_or(frag).trim();
        if leaf.is_empty() { None } else { Some(leaf.to_string()) }
    } else {
        Some(trimmed.to_string())
    }
}

pub(super) fn dispatch_compat_nix_eval(args: &[OsString]) -> Result<(), RunError> {
    let cwd = current_dir_or_error()?;
    let mut expr: Option<String> = None;
    let mut raw = false;
    let mut json = false;
    let mut has_file = false;
    let mut installables: Vec<String> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--expr" => {
                if let Some(val) = args.get(idx + 1) {
                    expr = Some(val.to_string_lossy().into_owned());
                }
                idx += 2;
            }
            "--file" | "-f" => {
                has_file = true;
                idx += 2;
            }
            "--raw" => {
                raw = true;
                idx += 1;
            }
            "--json" => {
                json = true;
                idx += 1;
            }
            "--extra-experimental-features" | "--experimental-features" | "--store" | "--apply" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            _ if arg.starts_with("--expr=") => {
                expr = arg.strip_prefix("--expr=").map(str::to_string);
                idx += 1;
            }
            _ if arg.starts_with("--file=") => {
                has_file = true;
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                installables.push(arg.into_owned());
                idx += 1;
            }
        }
    }

    let iets_available = iets_bridge::resolve_iets_bin().is_some() && std::env::var_os("MANTLE_NO_IETS").is_none();

    if let Some(expr_src) = expr.as_deref()
        && installables.is_empty()
        && !has_file
        && let Ok(rendered) = compat_shims::render_nix_eval_expr(expr_src, raw, json)
    {
        print!("{rendered}");
        return Ok(());
    }

    let str_args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if let Ok(cached) = crate::nix_accel_cmd::eval_nix_cached(&cwd, &str_args, None, None) {
        use std::io::Write as _;
        let _ = std::io::stdout().write_all(&cached.stdout);
        let _ = std::io::stderr().write_all(&cached.stderr);
        return exit_if_nonzero(cached.exit_code);
    }

    if iets_available
        && !has_file
        && expr.is_none()
        && installables.len() == 1
        && let Ok(out) = iets_bridge::eval_flake_attr_via_iets(&installables[0], json, raw, &cwd)
    {
        print!("{out}");
        return Ok(());
    }

    if iets_available
        && has_file
        && let Some(iets_bin) = iets_bridge::resolve_iets_bin()
    {
        let status = std::process::Command::new(&iets_bin)
            .arg("eval")
            .args(args)
            .current_dir(&cwd)
            .status()
            .map_err(|err| RunError::Internal(format!("spawning '{}' eval: {err}", iets_bin.display())))?;
        if status.success() {
            return Ok(());
        }
    }

    exit_if_nonzero(compat_shims::cmd_compat_nix_eval(args)?)
}

pub(super) fn dispatch_compat_store_passthrough(
    ctx: &RunContext,
    effective_store_prefix: &str,
    source_admission: Option<&Arc<dyn crunch_store::StoreSourceAdmission>>,
    subcommand: &str,
    args: &[OsString],
) -> Result<(), RunError> {
    let action = match subcommand {
        "verify" => {
            let mut path: Option<String> = None;
            let mut signing_key: Option<PathBuf> = None;
            let mut trusted_public_keys: Vec<String> = Vec::new();
            let mut trust_unsigned = false;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "--no-trust" | "--no-check-sigs" | "--trust-unsigned" => {
                        trust_unsigned = true;
                        idx += 1;
                    }
                    "--key-file" | "--signing-key" => {
                        if let Some(val) = args.get(idx + 1) {
                            signing_key = Some(PathBuf::from(val));
                        }
                        idx += 2;
                    }
                    "--trusted-public-keys" | "--trusted-public-key" => {
                        if let Some(val) = args.get(idx + 1) {
                            trusted_public_keys.extend(
                                val.to_string_lossy()
                                    .split(|c: char| c.is_ascii_whitespace() || c == ',')
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string),
                            );
                        }
                        idx += 2;
                    }
                    "--store" | "--sigs-needed" => {
                        idx += 2;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if path.is_none() {
                            path = Some(raw.into_owned());
                        }
                        idx += 1;
                    }
                }
            }
            StoreAction::Verify {
                path,
                signing_key,
                trusted_public_keys,
                trust_unsigned,
            }
        }
        "sign" => {
            let mut path: Option<String> = None;
            let mut all = false;
            let mut signing_key: Option<PathBuf> = None;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "--all" => {
                        all = true;
                        idx += 1;
                    }
                    "-k" | "--key-file" | "--signing-key" => {
                        if let Some(val) = args.get(idx + 1) {
                            signing_key = Some(PathBuf::from(val));
                        }
                        idx += 2;
                    }
                    "--store" => {
                        idx += 2;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if path.is_none() {
                            path = Some(raw.into_owned());
                        }
                        idx += 1;
                    }
                }
            }
            StoreAction::Sign { path, all, signing_key }
        }
        "gc" => {
            let mut execute = false;
            let mut plan_id: Option<String> = None;
            let mut legacy_dry_run = false;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "--execute" => {
                        execute = true;
                        idx += 1;
                    }
                    "--dry-run" => {
                        legacy_dry_run = true;
                        idx += 1;
                    }
                    "--plan-id" => {
                        if let Some(val) = args.get(idx + 1) {
                            plan_id = Some(val.to_string_lossy().into_owned());
                        }
                        idx += 2;
                    }
                    "--store" | "--max" => {
                        idx += 2;
                    }
                    _ => {
                        idx += 1;
                    }
                }
            }
            StoreAction::Gc {
                execute,
                plan_id,
                legacy_dry_run,
            }
        }
        "add-path" => {
            let mut name: Option<String> = None;
            let mut path: Option<PathBuf> = None;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "-n" | "--name" => {
                        if let Some(val) = args.get(idx + 1) {
                            name = Some(val.to_string_lossy().into_owned());
                        }
                        idx += 2;
                    }
                    "--store" | "--mode" | "--hash-algo" => {
                        idx += 2;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if path.is_none() {
                            path = Some(PathBuf::from(&args[idx]));
                        }
                        idx += 1;
                    }
                }
            }
            let Some(path) = path else {
                return Err(RunError::Internal("`nix store add-path` requires a PATH argument".to_string()));
            };
            StoreAction::AddPath {
                name,
                export: false,
                assert_static_elf64: false,
                verify_elf_arch: None,
                stamp_provenance: false,
                path,
            }
        }
        other => {
            return Err(RunError::Internal(format!(
                "unsupported `nix store {other}` passthrough subcommand; use `mantle store`"
            )));
        }
    };

    store_cmd::cmd_store(
        action,
        (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
        (ctx.store_backend, effective_store_prefix),
        source_admission,
        ctx.json,
    )
}

pub(super) fn is_local_store_url(spec: &str) -> bool {
    let trimmed = spec.trim();
    trimmed.is_empty()
        || trimmed == "auto"
        || trimmed == "local"
        || trimmed == "daemon"
        || trimmed.starts_with("local?")
}

pub(super) fn dispatch_compat_nix_copy(
    ctx: &RunContext,
    effective_store_prefix: &str,
    source_admission: Option<&Arc<dyn crunch_store::StoreSourceAdmission>>,
    from: Option<String>,
    to: Option<String>,
    no_check_sigs: bool,
    paths: Vec<String>,
) -> Result<(), RunError> {
    let from_is_remote = from.as_deref().is_some_and(|s| !is_local_store_url(s));
    let to_is_remote = to.as_deref().is_some_and(|s| !is_local_store_url(s));

    let action = if to_is_remote && !from_is_remote {
        let target = to.unwrap_or_default();
        StoreAction::Push {
            to: target,
            all: paths.is_empty(),
            trust_unsigned: no_check_sigs,
            compression: "zstd".to_string(),
            bearer_token: None,
            signing_key: None,
            emit_listings: false,
            force: false,
            paths,
        }
    } else if let Some(source) = from.filter(|s| !is_local_store_url(s)) {
        StoreAction::Pull {
            from: vec![source],
            all: paths.is_empty(),
            closure: !paths.is_empty(),
            trust_unsigned: no_check_sigs,
            trusted_public_keys: Vec::new(),
            netrc: None,
            bearer_token: Vec::new(),
            foreign_realization_receipt: None,
            paths,
        }
    } else {
        return Err(RunError::Internal(
            "`nix copy` requires a remote `--from <URL>` (for pull) or `--to <URL>` (for push)".to_string(),
        ));
    };

    store_cmd::cmd_store(
        action,
        (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
        (ctx.store_backend, effective_store_prefix),
        source_admission,
        ctx.json,
    )
}

pub(super) fn dispatch_compat_build_drv(
    ctx: &RunContext,
    effective_store_prefix: &str,
    source_admission: Option<&Arc<dyn crunch_store::StoreSourceAdmission>>,
    drv_paths: &[String],
    args: &[OsString],
) -> Result<(), RunError> {
    let mut no_link = false;
    let mut out_link = PathBuf::from("result");
    let mut idx = 0usize;
    while idx < args.len() {
        let raw = args[idx].to_string_lossy();
        match raw.as_ref() {
            "--no-link" => {
                no_link = true;
                idx += 1;
            }
            "-o" | "--out-link" => {
                if let Some(val) = args.get(idx + 1) {
                    out_link = PathBuf::from(val);
                }
                idx += 2;
            }
            _ => {
                idx += 1;
            }
        }
    }

    let mut all_outputs: Vec<String> = Vec::new();
    let mut drv_mappings: Vec<String> = Vec::new();
    for raw_drv in drv_paths {
        let drv_file = Path::new(raw_drv);
        if !drv_file.is_file() {
            return Err(RunError::Internal(format!("derivation file '{raw_drv}' does not exist on disk")));
        }
        let bytes =
            fs::read(drv_file).map_err(|err| RunError::Internal(format!("reading derivation '{raw_drv}': {err}")))?;
        let parsed = nix_compat::derivation::Derivation::from_aterm_bytes(&bytes)
            .map_err(|err| RunError::Eval(format!("parsing ATerm derivation '{raw_drv}': {err:?}")))?;
        for output in parsed.outputs.values() {
            if let Some(path) = &output.path {
                all_outputs.push(path.to_absolute_path());
            }
        }
        let logical_drv = if raw_drv.starts_with(effective_store_prefix) {
            raw_drv.clone()
        } else {
            let fname = drv_file.file_name().and_then(|n| n.to_str()).unwrap_or("target.drv");
            format!("{}/{fname}", effective_store_prefix.trim_end_matches('/'))
        };
        drv_mappings.push(format!("{logical_drv}={}", drv_file.display()));
    }

    // Fast path: if all outputs exist locally or can be substituted cleanly from binary caches.
    if !all_outputs.is_empty() {
        let (substituters, trusted_keys) = devshell_realise::default_substituters_and_trusted_keys();
        let user_store = nixpkgs_adhoc::default_user_store_dir();
        let pull_req = devshell_realise::DeltaPullRequest {
            requested_paths: &all_outputs,
            store_prefix: effective_store_prefix,
            user_store_dir: Some(user_store.as_path()),
            substituters: &substituters,
            trusted_public_keys: &trusted_keys,
            gc_root_dir: None,
            verbose: ctx.verbose,
        };
        let _ = devshell_realise::pull_missing_store_paths_delta(&pull_req);

        let all_materialized = all_outputs.iter().all(|out| {
            let direct = Path::new(out);
            if direct.exists() {
                return true;
            }
            direct.file_name().is_some_and(|name| user_store.join(name).exists())
        });
        if all_materialized {
            for (i, out) in all_outputs.iter().enumerate() {
                println!("{out}");
                if !no_link {
                    let link_path = if i == 0 {
                        out_link.clone()
                    } else {
                        PathBuf::from(format!("{}-{i}", out_link.display()))
                    };
                    let _ = fs::remove_file(&link_path);
                    let physical_target = if Path::new(out).exists() {
                        PathBuf::from(out)
                    } else if let Some(name) = Path::new(out).file_name() {
                        user_store.join(name)
                    } else {
                        PathBuf::from(out)
                    };
                    let _ = std::os::unix::fs::symlink(&physical_target, &link_path);
                }
            }
            return Ok(());
        }
    }

    // Fallback: lower the `.drv` closure via Mantle's foreign-import ATerm pipeline.
    let root_drv = drv_mappings
        .first()
        .and_then(|m| m.split_once('=').map(|(logical, _)| logical.to_string()))
        .ok_or_else(|| RunError::Internal("no valid .drv targets provided to `nix build`".to_string()))?;
    let staging_dir = ctx.resolved_state_dir.join("compat-build-drv");
    fs::create_dir_all(&staging_dir).map_err(|err| {
        RunError::Internal(format!("creating compat build staging dir '{}': {err}", staging_dir.display()))
    })?;
    let system = shell_cmd::current_host_system();
    foreign_import_cmd::cmd_foreign_import(
        ForeignImportAction::ProduceAterm {
            source_prefix: effective_store_prefix.to_string(),
            drv_files: drv_mappings,
            drv_dir: Some(PathBuf::from(effective_store_prefix)),
            root_derivation: root_drv,
            producer_kind: "compat-nix-build".to_string(),
            package: "compat-target".to_string(),
            system,
            producer_identity: "mantle-compat-nix-build".to_string(),
            producer_revision: "compat".to_string(),
            cache_urls: vec![devshell_realise::DEFAULT_NIX_SUBSTITUTER.to_string()],
            cache_trust_scope: "trusted-binary-cache".to_string(),
            unsupported_metadata_classes: Vec::new(),
            out_dir: staging_dir,
        },
        foreign_import_cmd::ForeignImportContext {
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            backend: ctx.store_backend,
            base_state_dirs: &ctx.base_state_dirs,
            source_admission,
            source_bundle_bytes_max: foreign_import_cmd::DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX,
            verbose: ctx.verbose,
            json: ctx.json,
        },
    )
}

pub(super) fn dispatch_nix_compat(ctx: &RunContext, program: &str, args: &[OsString]) -> Result<(), RunError> {
    let action = compat_shims::translate_nix_compat_dispatch(program, args)?;
    let effective_store_prefix = if ctx.store_prefix == "/mantle/store" && Path::new("/nix/store").is_dir() {
        "/nix/store"
    } else {
        ctx.store_prefix.as_str()
    };
    let source_admission = ctx.store_source_admission();

    match action {
        compat_shims::NixCompatDispatch::Version => {
            println!("{}", compat_shims::NIX_COMPAT_VERSION);
            Ok(())
        }
        compat_shims::NixCompatDispatch::PassthroughError { subcommand, hint } => {
            exit_if_nonzero(crate::nix_onramp_cmd::try_hybrid_upstream_fallback(program, args, &subcommand, &hint)?)
        }
        compat_shims::NixCompatDispatch::Search { args: search_args } => exit_if_nonzero(
            crate::nix_onramp_cmd::run_compat_nix_search(&search_args, effective_store_prefix, ctx.json)?,
        ),
        compat_shims::NixCompatDispatch::WhyDepends { args: why_args } => {
            exit_if_nonzero(crate::nix_onramp_cmd::run_compat_nix_why_depends(&why_args)?)
        }
        compat_shims::NixCompatDispatch::DerivationShow { args: drv_args } => {
            exit_if_nonzero(crate::nix_onramp_cmd::run_compat_nix_derivation_show(&drv_args)?)
        }
        compat_shims::NixCompatDispatch::Hash { args: hash_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_hash(&hash_args)?)
        }
        compat_shims::NixCompatDispatch::Flake { args: flake_args } => {
            let cwd = current_dir_or_error()?;
            exit_if_nonzero(compat_shims::cmd_compat_nix_flake(&flake_args, &cwd)?)
        }
        compat_shims::NixCompatDispatch::Eval { args: eval_args } => dispatch_compat_nix_eval(&eval_args),
        compat_shims::NixCompatDispatch::StoreDirect { args: store_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_store_subcmd(&store_args)?)
        }
        compat_shims::NixCompatDispatch::StorePassthrough {
            subcommand,
            args: store_args,
        } => dispatch_compat_store_passthrough(
            ctx,
            effective_store_prefix,
            source_admission.as_ref(),
            &subcommand,
            &store_args,
        ),
        compat_shims::NixCompatDispatch::Copy {
            from,
            to,
            no_check_sigs,
            paths,
        } => dispatch_compat_nix_copy(
            ctx,
            effective_store_prefix,
            source_admission.as_ref(),
            from,
            to,
            no_check_sigs,
            paths,
        ),
        compat_shims::NixCompatDispatch::BuildDrv {
            drv_paths,
            args: build_args,
        } => dispatch_compat_build_drv(ctx, effective_store_prefix, source_admission.as_ref(), &drv_paths, &build_args),
        compat_shims::NixCompatDispatch::ClassicNixStore { args: store_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_store_cli(&store_args)?)
        }
        compat_shims::NixCompatDispatch::PrefetchUrl { args: prefetch_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_prefetch_url(&prefetch_args)?)
        }
        compat_shims::NixCompatDispatch::PrintDevEnv { json, flake_ref } => {
            let normalized_name = normalize_nix_compat_flake_ref(flake_ref.as_deref());
            let format = if json { "json" } else { "sh" };
            shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
                name: normalized_name.as_deref(),
                packages: &[],
                import_paths: &[],
                jobs: None,
                signing_key: None,
                is_unsigned_trusted: false,
                command_argv: &[],
                run_script: None,
                with_paths: &[],
                hook_execution: shell_cmd::HookExecutionMode::from(true),
                strict_hooks: shell_cmd::StrictHookMode::from(false),
                ignore_environment: false,
                keep_env: &[],
                print_env: Some(format),
                direnv_hook: false,
                direnv_install: None,
                profile: None,
                from_flake_lock: None,
                from_nix_dev_env: None,
                from_foreign_drv: None,
                from_devenv: None,
                auto_discover: false,
                write_flake_lock: None,
                emit_crunch_ncl: false,
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                store_prefix: effective_store_prefix,
                backend: ctx.store_backend,
                is_verbose: ctx.verbose,
                source_admission: source_admission.as_ref(),
            })
        }
        compat_shims::NixCompatDispatch::AdhocShell {
            packages,
            command,
            pure,
        } => shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
            name: None,
            packages: &packages,
            import_paths: &[],
            jobs: None,
            signing_key: None,
            is_unsigned_trusted: false,
            command_argv: &command,
            run_script: None,
            with_paths: &[],
            hook_execution: shell_cmd::HookExecutionMode::from(false),
            strict_hooks: shell_cmd::StrictHookMode::from(false),
            ignore_environment: pure,
            keep_env: &[],
            print_env: None,
            direnv_hook: false,
            direnv_install: None,
            profile: None,
            from_flake_lock: None,
            from_nix_dev_env: None,
            from_foreign_drv: None,
            from_devenv: None,
            auto_discover: false,
            write_flake_lock: None,
            emit_crunch_ncl: false,
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            store_prefix: effective_store_prefix,
            backend: ctx.store_backend,
            is_verbose: ctx.verbose,
            source_admission: source_admission.as_ref(),
        }),
        compat_shims::NixCompatDispatch::AdhocRun {
            package,
            args: run_args,
        } => run_adhoc_package(
            &shell_cmd::AdhocResolveContext {
                store_prefix: effective_store_prefix,
                output_dir: &ctx.store,
                is_unsigned_trusted: false,
                is_verbose: ctx.verbose,
            },
            &package,
            None,
            &run_args,
        ),
        compat_shims::NixCompatDispatch::Develop { args: dev_args } => {
            let mut flake_ref: Option<String> = None;
            let mut ignore_environment = false;
            let mut keep_env: Vec<String> = Vec::new();
            let mut profile: Option<PathBuf> = None;
            let mut command_argv: Vec<OsString> = Vec::new();
            let mut run_script: Option<String> = None;

            let mut idx = 0usize;
            while idx < dev_args.len() {
                let raw = dev_args[idx].to_string_lossy();
                match raw.as_ref() {
                    "-i" | "--ignore-environment" | "--pure" => {
                        ignore_environment = true;
                        idx += 1;
                    }
                    "-k" | "--keep" => {
                        if idx + 1 < dev_args.len() {
                            keep_env.push(dev_args[idx + 1].to_string_lossy().into_owned());
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    "--profile" => {
                        if idx + 1 < dev_args.len() {
                            profile = Some(PathBuf::from(&dev_args[idx + 1]));
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    "-c" | "--command" => {
                        command_argv.extend_from_slice(&dev_args[idx + 1..]);
                        break;
                    }
                    "--run" => {
                        if idx + 1 < dev_args.len() {
                            run_script = Some(dev_args[idx + 1].to_string_lossy().into_owned());
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    "--" => {
                        command_argv.extend_from_slice(&dev_args[idx + 1..]);
                        break;
                    }
                    "--extra-experimental-features" | "--experimental-features" | "--store" => {
                        idx += 2;
                    }
                    "--option" => {
                        idx += 3;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if flake_ref.is_none() {
                            flake_ref = Some(raw.into_owned());
                        }
                        idx += 1;
                    }
                }
            }

            let normalized_name = normalize_nix_compat_flake_ref(flake_ref.as_deref());
            shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
                name: normalized_name.as_deref(),
                packages: &[],
                import_paths: &[],
                jobs: None,
                signing_key: None,
                is_unsigned_trusted: false,
                command_argv: &command_argv,
                run_script: run_script.as_deref(),
                with_paths: &[],
                hook_execution: shell_cmd::HookExecutionMode::from(false),
                strict_hooks: shell_cmd::StrictHookMode::from(false),
                ignore_environment,
                keep_env: &keep_env,
                print_env: None,
                direnv_hook: false,
                direnv_install: None,
                profile: profile.as_deref(),
                from_flake_lock: None,
                from_nix_dev_env: None,
                from_foreign_drv: None,
                from_devenv: None,
                auto_discover: false,
                write_flake_lock: None,
                emit_crunch_ncl: false,
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                store_prefix: effective_store_prefix,
                backend: ctx.store_backend,
                is_verbose: ctx.verbose,
                source_admission: source_admission.as_ref(),
            })
        }
    }
}
