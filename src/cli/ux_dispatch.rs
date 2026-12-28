#![forbid(unsafe_code)]

use std::path::Path;
use std::path::PathBuf;

use super::*;

pub(super) struct AdoptCliArgs<'a> {
    pub(super) source: &'a Path,
    pub(super) kind_str: &'a str,
    pub(super) package_name: Option<&'a str>,
    pub(super) dest_store: &'a Path,
    pub(super) hw_kind_str: &'a str,
    pub(super) hw_digest_opt: Option<&'a str>,
    pub(super) signing_key_file: Option<&'a Path>,
    pub(super) verify_only: bool,
    pub(super) trusted_pubkeys: &'a [String],
}

pub(super) fn run_ux_adopt_command(ctx: &RunContext, args: AdoptCliArgs<'_>) -> Result<(), RunError> {
    let AdoptCliArgs {
        source,
        kind_str,
        package_name,
        dest_store,
        hw_kind_str,
        hw_digest_opt,
        signing_key_file,
        verify_only,
        trusted_pubkeys,
    } = args;
    use crate::adopt::AdoptRequest;
    use crate::adopt::AdoptSourceKind;
    use crate::adopt::HwAttestationKind;
    use crate::adopt::SigningKey;
    use crate::adopt::VerifyingKey;
    use crate::adopt::adopt_artifact;
    use crate::adopt::verify_adopted_store_entry;

    let receipt = if verify_only {
        if trusted_pubkeys.is_empty() {
            return Err(RunError::Internal(
                "--verify-only requires at least one --trusted-pubkey <64-hex>".to_string(),
            ));
        }
        let mut keys = Vec::with_capacity(trusted_pubkeys.len());
        for hex_str in trusted_pubkeys {
            let trimmed = hex_str.trim();
            if trimmed.len() != 64 {
                return Err(RunError::Internal(format!(
                    "trusted pubkey must be 64 hex chars, got {} chars",
                    trimmed.len()
                )));
            }
            let mut arr = [0u8; 32];
            for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                let s = std::str::from_utf8(chunk)
                    .map_err(|err| RunError::Internal(format!("trusted pubkey utf8 error: {err}")))?;
                arr[idx] = u8::from_str_radix(s, 16)
                    .map_err(|err| RunError::Internal(format!("trusted pubkey hex decode error: {err}")))?;
            }
            let vk = VerifyingKey::from_bytes(&arr)
                .map_err(|err| RunError::Internal(format!("invalid Ed25519 verifying key: {err}")))?;
            keys.push(vk);
        }
        verify_adopted_store_entry(source, &keys)?
    } else {
        let source_kind = match kind_str {
            "auto" => {
                if source.is_dir() {
                    AdoptSourceKind::NixStoreDir
                } else {
                    AdoptSourceKind::ElfBinary
                }
            }
            "elf-binary" => AdoptSourceKind::ElfBinary,
            "nix-store-dir" => AdoptSourceKind::NixStoreDir,
            "oci-layer-dir" => AdoptSourceKind::OciLayerDir,
            "cargo-target-binary" => AdoptSourceKind::CargoTargetBinary,
            other => {
                return Err(RunError::Internal(format!(
                    "unknown --kind {other:?}; expected auto|elf-binary|nix-store-dir|oci-layer-dir|cargo-target-binary"
                )));
            }
        };
        let hw_attestation_kind = match hw_kind_str {
            "tpm2" => HwAttestationKind::Tpm2,
            "apple_m1n1" => HwAttestationKind::AppleM1n1,
            "sw_ephemeral" => HwAttestationKind::SoftwareEphemeral,
            other => {
                return Err(RunError::Internal(format!(
                    "unknown --hw-kind {other:?}; expected tpm2|apple_m1n1|sw_ephemeral"
                )));
            }
        };
        let derived_hw_digest = hw_digest_opt.map(str::to_string).unwrap_or_else(|| {
            blake3::hash(format!("mantle-adopt:{}:{}", dest_store.display(), source.display()).as_bytes())
                .to_hex()
                .to_string()
        });
        let signing_key = if let Some(key_path) = signing_key_file {
            let raw = std::fs::read(key_path).map_err(|err| {
                RunError::Internal(format!("failed to read signing key {}: {err}", key_path.display()))
            })?;
            if raw.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&raw);
                SigningKey::from_bytes(&arr)
            } else {
                let trimmed = std::str::from_utf8(&raw)
                    .map_err(|err| RunError::Internal(format!("signing key utf8 error: {err}")))?
                    .trim();
                if trimmed.len() != 64 {
                    return Err(RunError::Internal(
                        "signing key file must be 32 raw bytes or 64 hex chars".to_string(),
                    ));
                }
                let mut arr = [0u8; 32];
                for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                    let s = std::str::from_utf8(chunk)
                        .map_err(|err| RunError::Internal(format!("signing key hex utf8: {err}")))?;
                    arr[idx] = u8::from_str_radix(s, 16)
                        .map_err(|err| RunError::Internal(format!("signing key hex decode: {err}")))?;
                }
                SigningKey::from_bytes(&arr)
            }
        } else {
            let seed = *blake3::hash(format!("mantle-adopt-ephemeral-key:{}", source.display()).as_bytes()).as_bytes();
            SigningKey::from_bytes(&seed)
        };
        let req = AdoptRequest {
            source_kind,
            source_path: source,
            package_name,
            dest_store,
            signing_key: &signing_key,
            hw_attestation_kind,
            hw_attestation_digest: &derived_hw_digest,
        };
        adopt_artifact(&req)?
    };

    if ctx.json {
        println!("{}", receipt.to_json_summary()?);
    } else {
        println!(
            "adopted {} -> {} (elf_verified={}, relocated={}, stamped={}, nix_refs={}, patchelf=0, readelf=0)",
            receipt.package_name(),
            receipt.store_entry_path().display(),
            receipt.elf_files_verified(),
            receipt.elf_files_relocated(),
            receipt.elf_executables_stamped(),
            receipt.nix_store_elf_refs_remaining(),
        );
    }
    Ok(())
}

pub(super) fn current_nix_system_string() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

pub(super) fn run_ux_try_command(ctx: &RunContext, packages: &[String], command: &[String]) -> Result<(), RunError> {
    let system = current_nix_system_string();
    let index_path = crate::nix_index_db::default_nix_index_path(&system);
    let store_dirs = vec![
        PathBuf::from("/nix/store"),
        crate::nixpkgs_adhoc::default_user_store_dir(),
    ];
    let cmd_hint = command.first().map(String::as_str);
    let resolved: Vec<crate::ux_packages::ResolvedTryPackage> = packages
        .iter()
        .map(|spec| {
            crate::ux_packages::resolve_try_spec_with_command_hint(spec, cmd_hint, index_path.as_deref(), &store_dirs)
        })
        .collect();
    let resolved_store_paths: Vec<PathBuf> = resolved.iter().filter_map(|r| r.local_store_path.clone()).collect();
    if resolved_store_paths.len() == resolved.len() && !resolved_store_paths.is_empty() && !command.is_empty() {
        let mut path_entries: Vec<PathBuf> = Vec::with_capacity(resolved_store_paths.len() + 1);
        for store_path in &resolved_store_paths {
            let bin_dir = store_path.join("bin");
            if bin_dir.is_dir() {
                path_entries.push(bin_dir);
            } else {
                path_entries.push(store_path.clone());
            }
        }
        if let Some(existing) = std::env::var_os("PATH") {
            path_entries.extend(std::env::split_paths(&existing));
        }
        let joined_path = std::env::join_paths(&path_entries)
            .map_err(|err| RunError::Internal(format!("mantle try: joining PATH: {err}")))?;
        let status = std::process::Command::new(&command[0])
            .args(&command[1..])
            .env("PATH", joined_path)
            .status()
            .map_err(|err| RunError::Build(format!("mantle try: exec '{}': {err}", command[0])))?;
        return exit_if_nonzero(status.code().unwrap_or(1));
    }

    let (resolved_attrs, with_paths): (Vec<String>, Vec<PathBuf>) =
        if resolved_store_paths.len() == resolved.len() && !resolved_store_paths.is_empty() {
            (Vec::new(), resolved_store_paths)
        } else {
            (resolved.into_iter().map(|r| r.attr).collect(), Vec::new())
        };
    let empty_paths: Vec<PathBuf> = Vec::new();
    let empty_strings: Vec<String> = Vec::new();
    let cmd_os: Vec<OsString> = command.iter().map(OsString::from).collect();
    shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
        name: None,
        packages: &resolved_attrs,
        import_paths: &empty_paths,
        jobs: None,
        signing_key: None,
        is_unsigned_trusted: false,
        command_argv: &cmd_os,
        run_script: None,
        with_paths: &with_paths,
        hook_execution: shell_cmd::HookExecutionMode::from(false),
        strict_hooks: shell_cmd::StrictHookMode::from(false),
        ignore_environment: false,
        keep_env: &empty_strings,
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
        store_prefix: "/nix/store",
        backend: ctx.store_backend,
        is_verbose: ctx.verbose,
        source_admission: ctx.store_source_admission().as_ref(),
    })
}

pub(super) fn run_ux_search_command(ctx: &RunContext, query: &str, limit: usize) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let system = current_nix_system_string();
    let index_path = crate::nix_index_db::default_nix_index_path(&system);
    let store_dirs = vec![
        PathBuf::from("/nix/store"),
        crate::nixpkgs_adhoc::default_user_store_dir(),
    ];
    let hits = crate::ux_packages::search_packages(query, index_path.as_deref(), &store_dirs, limit)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&hits)
            .map_err(|err| RunError::Internal(format!("serializing search hits: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_packages::render_search_results(&hits, query, std::io::stdout().is_terminal()));
    }
    Ok(())
}

pub(super) fn run_ux_manifest_pkg_command(
    ctx: &RunContext,
    op: crate::ux_packages::ManifestPkgOp,
    packages: &[String],
    file: Option<&Path>,
    create_if_missing: bool,
) -> Result<(), RunError> {
    let cwd =
        std::env::current_dir().map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?;
    let manifest_path = match file {
        Some(path) => path.to_path_buf(),
        None => crate::ux_packages::discover_project_manifest(&cwd).unwrap_or_else(|| cwd.join("mantle.ncl")),
    };
    let report = crate::ux_packages::edit_manifest_packages(&manifest_path, op, packages, create_if_missing)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing manifest edit report: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "updated {} (added={}, removed={}, unchanged={}, total={})",
            report.manifest_path.display(),
            report.added.len(),
            report.removed.len(),
            report.unchanged.len(),
            report.packages.len(),
        );
    }
    Ok(())
}

pub(super) fn run_ux_setup_command(
    ctx: &RunContext,
    opts: &crate::ux_setup_status::SetupOptions,
) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let report = crate::ux_setup_status::run_setup(opts)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing setup report: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_setup_status::render_setup_report(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

pub(super) fn run_ux_status_command(ctx: &RunContext) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let report = crate::ux_setup_status::collect_status_report(&cwd, &ctx.resolved_state_dir, &ctx.store_prefix);
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing status report: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_setup_status::render_status_dashboard(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

pub(super) fn run_ux_tree_command(ctx: &RunContext, path: &Path, depth: usize) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let report = crate::ux_packages::build_closure_tree(path, depth)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing closure tree: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_packages::render_closure_tree(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

pub(super) fn run_ux_diff_command(ctx: &RunContext, before: &Path, after: &Path) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let report = crate::ux_packages::diff_closure_paths(before, after)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing closure diff: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_packages::render_closure_diff(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

pub(super) fn run_ux_mount_command(ctx: &RunContext, action: &MountAction) -> Result<(), RunError> {
    let store_action = match action {
        MountAction::Store {
            mountpoint,
            substituters,
            trusted_public_keys,
            threads,
            prefetch_background,
            store_paths,
        } => StoreAction::LazyMount {
            mountpoint: mountpoint.clone(),
            substituters: substituters.clone(),
            trusted_public_keys: trusted_public_keys.clone(),
            threads: *threads,
            prefetch_background: *prefetch_background,
            store_paths: store_paths.clone(),
        },
        MountAction::Omnibin {
            mountpoint,
            index,
            mantle_bin,
            store_prefix,
            threads,
        } => StoreAction::OmnibinMount {
            mountpoint: mountpoint.clone(),
            index: index.clone(),
            mantle_bin: mantle_bin.clone(),
            store_prefix: store_prefix.clone(),
            threads: *threads,
        },
        MountAction::Virtual {
            manifest,
            mountpoint,
            cache_dir,
            threads,
        } => {
            return run_ux_mount_virtual_command(ctx, manifest, mountpoint, cache_dir.as_deref(), *threads);
        }
        MountAction::BaoRange {
            manifest,
            mountpoint,
            threads,
        } => {
            return run_ux_mount_bao_range_command(ctx, manifest, mountpoint, *threads);
        }
    };
    store_cmd::cmd_store(
        store_action,
        (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
        (ctx.store_backend, &ctx.store_prefix),
        ctx.store_source_admission().as_ref(),
        ctx.json,
    )
}

pub(super) fn run_ux_serve_command(ctx: &RunContext, action: &ServeAction) -> Result<(), RunError> {
    match action {
        ServeAction::Eval(eval_args) => eval_daemon_cmd::run(eval_args, ctx.json),
        ServeAction::Cache {
            bind,
            signing_key,
            priority,
        } => store_cmd::cmd_store(
            StoreAction::ServeNixCache {
                bind: *bind,
                priority: *priority,
                compression: "zstd".to_string(),
                signing_key: signing_key.clone(),
                allow_upload: false,
                upload_bearer_token: None,
                log_dir: None,
                realisations_dir: None,
            },
            (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
            (ctx.store_backend, &ctx.store_prefix),
            ctx.store_source_admission().as_ref(),
            ctx.json,
        ),
        ServeAction::Grpc {
            bind,
            quorum_threshold,
            quorum_peers,
            offload_mode,
        } => store_cmd::cmd_store(
            StoreAction::ServeGrpc {
                bind: *bind,
                host_store: Some(ctx.store.clone()),
                substituters: Vec::new(),
                trusted_public_keys: Vec::new(),
                trusted: true,
                build_logs_dir: None,
                emit_systemd_user: false,
                quorum_threshold: *quorum_threshold,
                quorum_peers: quorum_peers.clone(),
                offload_mode: *offload_mode,
                peer_timeout_secs: 120,
            },
            (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
            (ctx.store_backend, &ctx.store_prefix),
            ctx.store_source_admission().as_ref(),
            ctx.json,
        ),
        ServeAction::NixDaemon {
            socket,
            quorum_threshold,
            quorum_peers,
            offload_mode,
        } => store_cmd::cmd_store(
            StoreAction::ServeNixDaemon {
                socket: socket.clone(),
                host_store: Some(PathBuf::from("/nix/store")),
                substituters: Vec::new(),
                trusted_public_keys: Vec::new(),
                trusted: true,
                build_logs_dir: None,
                quorum_threshold: *quorum_threshold,
                quorum_peers: quorum_peers.clone(),
                offload_mode: *offload_mode,
                peer_timeout_secs: 120,
            },
            (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
            (ctx.store_backend, &ctx.store_prefix),
            ctx.store_source_admission().as_ref(),
            ctx.json,
        ),
        ServeAction::Mesh {
            bind_port,
            fleet_config,
            secret_key,
        } => run_ux_serve_mesh(ctx, *bind_port, fleet_config, secret_key.as_deref()),
        ServeAction::Daemon {
            socket,
            emit_systemd_user,
        } => run_ux_serve_daemon(ctx, socket.as_deref(), *emit_systemd_user),
    }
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

pub(super) fn run_ux_serve_mesh(
    ctx: &RunContext,
    bind_port: Option<u16>,
    fleet_config: &Path,
    secret_key_path: Option<&Path>,
) -> Result<(), RunError> {
    let secret_key = mantle_iroh_mesh::load_or_generate_secret_key(secret_key_path)
        .map_err(|err| RunError::Internal(err.to_string()))?;

    let (policy, fleet_source) = if fleet_config.is_file() {
        let raw = std::fs::read_to_string(fleet_config).map_err(|err| {
            RunError::Internal(format!("failed to read fleet config {}: {err}", fleet_config.display()))
        })?;
        let policy = mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy::from_fleet_json(&raw)
            .map_err(|err| RunError::Internal(err.to_string()))?;
        (policy, fleet_config.display().to_string())
    } else {
        let policy = mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy::from_endpoint_ids([secret_key.public()])
            .map_err(|err| RunError::Internal(err.to_string()))?;
        (policy, "self-only (fleet config absent)".to_string())
    };

    let config = mantle_iroh_mesh::UnifiedMeshConfig {
        bind_port,
        store_config: mantle_iroh_mesh::store_mesh::StoreMeshConfig::default(),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    rt.block_on(async move {
        let node = mantle_iroh_mesh::UnifiedMeshNode::bind_with_secret_key(secret_key, config, policy)
            .await
            .map_err(|err| RunError::Internal(err.to_string()))?;

        let endpoint_id = node.endpoint_id().to_string();
        let allowed_peers = node.policy().allowed_peers().len();
        let alpns = [
            std::str::from_utf8(mantle_iroh_mesh::store_mesh::STORE_BLOBS_ALPN).unwrap_or("/onix/store-blobs/1"),
            std::str::from_utf8(mantle_iroh_mesh::store_mesh::STORE_LOOKUP_ALPN).unwrap_or("/onix/store-lookup/1"),
            mantle_iroh_mesh::store_mesh::STORE_HAVE_SCHEMA,
            std::str::from_utf8(mantle_iroh_mesh::eval_cache_mesh::EVAL_CACHE_ALPN).unwrap_or("/onix/eval-cache/1"),
            std::str::from_utf8(mantle_iroh_mesh::remote_build_mesh::REMOTE_BUILD_ALPN)
                .unwrap_or("/onix/mantle-remote-build/1"),
            std::str::from_utf8(mantle_iroh_mesh::rust_cache_mesh::RUST_CACHE_MESH_ALPN)
                .unwrap_or("/onix/rust-cache/1"),
        ];

        if ctx.json {
            let payload = serde_json::json!({
                "status": "listening",
                "endpoint_id": endpoint_id,
                "allowed_peers": allowed_peers,
                "fleet_config": fleet_source,
                "alpns": alpns,
            });
            println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!("mantle serve mesh listening");
            println!("  endpoint_id:   {endpoint_id}");
            println!("  fleet_config:  {fleet_source} ({allowed_peers} allowlisted peers)");
            println!("  protocols:     {}", alpns.join(", "));
            println!("  press Ctrl-C or send SIGTERM to stop");
        }

        wait_for_shutdown_signal().await;
        node.shutdown().await;
        Ok(())
    })
}

pub(super) fn run_ux_share_command(ctx: &RunContext, path: &Path) -> Result<(), RunError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    rt.block_on(async move {
        let handle = mantle_iroh_mesh::start_sharing_file_ticket(path)
            .await
            .map_err(|err| RunError::Internal(err.to_string()))?;

        if ctx.json {
            let payload = serde_json::json!({
                "ticket": handle.ticket,
                "hash_hex": handle.hash_hex,
                "bytes": handle.bytes,
                "endpoint_id": handle.endpoint_id,
                "path": path,
            });
            println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!("{}", handle.ticket);
            eprintln!(
                "sharing {} ({} bytes, blake3:{}) — press Ctrl-C to stop",
                path.display(),
                handle.bytes,
                handle.hash_hex
            );
        }

        wait_for_shutdown_signal().await;
        handle.shutdown().await;
        Ok(())
    })
}

pub(super) fn parse_pull_byte_range(spec: &str) -> Result<(u64, usize), RunError> {
    let Some((offset_str, len_str)) = spec.split_once(':') else {
        return Err(RunError::Internal(format!(
            "invalid --range '{spec}': expected <offset>:<len> (e.g. 182538240:4096)"
        )));
    };
    if len_str.contains(':') {
        return Err(RunError::Internal(format!("invalid --range '{spec}': expected <offset>:<len>")));
    }
    let offset = offset_str
        .trim()
        .parse::<u64>()
        .map_err(|err| RunError::Internal(format!("invalid --range offset '{offset_str}': {err}")))?;
    let len = len_str
        .trim()
        .parse::<usize>()
        .map_err(|err| RunError::Internal(format!("invalid --range len '{len_str}': {err}")))?;
    if len == 0 {
        return Err(RunError::Internal("invalid --range: length must be greater than 0".to_string()));
    }
    Ok((offset, len))
}

pub(super) fn median_f64(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() & 1 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

pub(super) fn write_pull_bytes_atomic(out: &Path, data: &[u8]) -> Result<(), RunError> {
    use std::io::Write as _;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static PULL_RANGE_NONCE: AtomicU64 = AtomicU64::new(0);

    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("failed to create directory {}: {err}", parent.display())))?;

    let file_name = out.file_name().and_then(|n| n.to_str()).unwrap_or("mantle-pull-range");
    let pid = std::process::id();

    let (temp_path, mut temp_file) = loop {
        let nonce = PULL_RANGE_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.mantle-pull-range.{pid}.{nonce}.tmp"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(RunError::Internal(format!("failed to create temp file {}: {err}", candidate.display())));
            }
        }
    };

    if let Err(err) = temp_file.write_all(data).and_then(|()| temp_file.sync_all()) {
        drop(temp_file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(RunError::Internal(format!("failed to write temp file {}: {err}", temp_path.display())));
    }
    drop(temp_file);

    if let Err(err) = std::fs::rename(&temp_path, out) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(RunError::Internal(format!(
            "failed to rename {} to {}: {err}",
            temp_path.display(),
            out.display()
        )));
    }
    Ok(())
}

pub(super) fn run_ux_pull_command(
    ctx: &RunContext,
    ticket: &str,
    out: &Path,
    range: Option<&str>,
    repeats: usize,
) -> Result<(), RunError> {
    if repeats == 0 {
        return Err(RunError::Internal("--repeats must be >= 1".to_string()));
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    if let Some(range_spec) = range {
        use sha2::Digest as _;

        let (offset, len) = parse_pull_byte_range(range_spec)?;
        let parsed_ticket = mantle_iroh_mesh::bao_range_stream::parse_raw_blob_ticket(ticket)
            .map_err(|err| RunError::Internal(err.to_string()))?;

        let (endpoint_bind_ms, samples_ms, last_res) = rt.block_on(async {
            let bind_started = std::time::Instant::now();
            let has_direct_addrs = parsed_ticket.addr().ip_addrs().next().is_some();
            let endpoint = mantle_iroh_mesh::bao_range_stream::bind_range_client_endpoint(!has_direct_addrs, false)
                .await
                .map_err(|err| RunError::Internal(err.to_string()))?;
            let endpoint_bind_ms = bind_started.elapsed().as_secs_f64() * 1000.0;

            let mut samples_ms = Vec::with_capacity(repeats);
            let mut last_res = None;
            for _ in 0..repeats {
                let sample_started = std::time::Instant::now();
                let res = mantle_iroh_mesh::bao_range_stream::fetch_bao_verified_byte_range_with_endpoint(
                    &endpoint,
                    &parsed_ticket,
                    offset,
                    len,
                )
                .await;
                let elapsed_ms = sample_started.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok(fetched) => {
                        samples_ms.push(elapsed_ms);
                        last_res = Some(fetched);
                    }
                    Err(err) => {
                        endpoint.close().await;
                        return Err(RunError::Internal(err.to_string()));
                    }
                }
            }
            endpoint.close().await;

            let last_res = last_res.ok_or_else(|| RunError::Internal("no range fetch samples recorded".to_string()))?;
            Ok::<_, RunError>((endpoint_bind_ms, samples_ms, last_res))
        })?;

        write_pull_bytes_atomic(out, &last_res.bytes)?;

        let cold_fetch_ms = samples_ms[0];
        let warm_samples_ms = if samples_ms.len() > 1 {
            samples_ms[1..].to_vec()
        } else {
            vec![cold_fetch_ms]
        };
        let warm_p50_ms = median_f64(&warm_samples_ms);
        let wire_bytes = last_res.bao_verified_bytes_transferred;
        let blake3_hex = blake3::hash(&last_res.bytes).to_hex().to_string();
        let sha256_hex = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(&last_res.bytes));

        if ctx.json {
            let payload = serde_json::json!({
                "ticket": ticket,
                "out": out,
                "offset": offset,
                "len": last_res.bytes.len(),
                "wire_bytes": wire_bytes,
                "verified": true,
                "endpoint_bind_ms": endpoint_bind_ms,
                "cold_fetch_ms": cold_fetch_ms,
                "warm_samples_ms": warm_samples_ms,
                "warm_p50_ms": warm_p50_ms,
                "blake3": blake3_hex,
                "sha256": sha256_hex,
            });
            println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!(
                "pulled range {}:{} -> {} ({} bytes verified, {} wire bytes, bind={:.2}ms, cold={:.2}ms, warm_p50={:.2}ms, blake3:{})",
                offset,
                last_res.bytes.len(),
                out.display(),
                last_res.bytes.len(),
                wire_bytes,
                endpoint_bind_ms,
                cold_fetch_ms,
                warm_p50_ms,
                blake3_hex
            );
        }
        return Ok(());
    }

    if repeats == 1 {
        let report = rt
            .block_on(mantle_iroh_mesh::pull_blob_ticket_to_file(ticket, out))
            .map_err(|err| RunError::Internal(err.to_string()))?;

        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!(
                "pulled {} ({} bytes, blake3:{}) from {}",
                report.out_path.display(),
                report.bytes,
                report.hash_hex,
                report.endpoint_id
            );
        }
        return Ok(());
    }

    let parsed_ticket = mantle_iroh_mesh::bao_range_stream::parse_raw_blob_ticket(ticket)
        .map_err(|err| RunError::Internal(err.to_string()))?;
    let has_direct_addrs = parsed_ticket.addr().ip_addrs().next().is_some();
    let (samples_ms, report) = rt.block_on(async {
        let endpoint = mantle_iroh_mesh::ticket_share::bind_fast_pull_endpoint(!has_direct_addrs)
            .await
            .map_err(|err| RunError::Internal(err.to_string()))?;
        let mut samples_ms = Vec::with_capacity(repeats);
        let mut last_report = None;
        for _ in 0..repeats {
            let started = std::time::Instant::now();
            let res = mantle_iroh_mesh::ticket_share::pull_file_with_endpoint(&endpoint, &parsed_ticket, out)
                .await
                .map_err(|err| RunError::Internal(err.to_string()))?;
            samples_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            last_report = Some(res);
        }
        endpoint.close().await;
        let report = last_report.ok_or_else(|| RunError::Internal("no pull samples recorded".to_string()))?;
        Ok::<_, RunError>((samples_ms, report))
    })?;

    if ctx.json {
        let payload = serde_json::json!({
            "hash_hex": report.hash_hex,
            "bytes": report.bytes,
            "endpoint_id": report.endpoint_id,
            "out_path": report.out_path,
            "samples_ms": samples_ms,
        });
        println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
    } else {
        println!(
            "pulled {} ({} bytes, blake3:{}, {} repeats, p50={:.2}ms) from {}",
            report.out_path.display(),
            report.bytes,
            report.hash_hex,
            repeats,
            median_f64(&samples_ms),
            report.endpoint_id
        );
    }
    Ok(())
}

pub(super) fn run_ux_elf_command(ctx: &RunContext, action: &ElfAction) -> Result<(), RunError> {
    let store_action = match action {
        ElfAction::Shrinkwrap {
            elf_path,
            store_prefix,
            storeld,
            out_asm,
            out_c_loader,
            arch,
            origin_relative,
            stamp_binary,
        } => {
            if out_asm.is_some() || out_c_loader.is_some() {
                if !*storeld {
                    return Err(RunError::Build("--out-asm / --out-c-loader require --storeld".to_string()));
                }
                let (Some(asm_path), Some(loader_path)) = (out_asm, out_c_loader) else {
                    return Err(RunError::Build("--out-asm and --out-c-loader must be provided together".to_string()));
                };
                let plan = crate::elf_shrinkwrap::inspect_and_plan_shrinkwrap_file(elf_path, store_prefix)?;
                let table = crate::elf_shrinkwrap::build_storeld_table_for_elf64(elf_path, store_prefix)?;
                let opts = crate::storeld_codegen::StoreldEmitOptions {
                    arch: arch.unwrap_or_else(crate::storeld_codegen::host_elf64_arch),
                    origin_relative: *origin_relative,
                    origin_base_dir: elf_path.parent().map(Path::to_path_buf),
                    out_asm: asm_path.clone(),
                    out_c_loader: loader_path.clone(),
                    stamp_binary: stamp_binary.clone(),
                };
                let emit_report = crate::storeld_codegen::emit_storeld_table(&table, &opts)?;
                if ctx.json {
                    let payload = serde_json::json!({
                        "shrinkwrap": plan,
                        "storeld": table,
                        "storeld_emit": emit_report,
                    });
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                    );
                } else {
                    println!(
                        "elf={} storeld_emit arch={} libraries={} base_slots={} symbols={} asm={} loader={}",
                        plan.elf_path.display(),
                        emit_report.arch.as_str(),
                        emit_report.library_count,
                        emit_report.base_pointer_slots,
                        emit_report.symbol_count,
                        emit_report.out_asm.display(),
                        emit_report.out_c_loader.display(),
                    );
                }
                return Ok(());
            }
            StoreAction::ElfShrinkwrap {
                elf_path: elf_path.clone(),
                store_prefix: store_prefix.clone(),
                storeld: *storeld,
            }
        }
        ElfAction::MakeRelocatable {
            mode,
            dest_store,
            origin_up,
            dir,
            out,
            path,
        } => {
            let relocate_mode = match mode.as_str() {
                "origin" => crate::elf_relocate::RelocateMode::Origin {
                    origin_up_depth: *origin_up,
                },
                "prefix" => crate::elf_relocate::RelocateMode::Prefix {
                    dest_store: dest_store.clone(),
                },
                other => {
                    return Err(RunError::Build(format!(
                        "unsupported --mode '{other}' (expected 'origin' or 'prefix')"
                    )));
                }
            };
            let receipt = crate::elf_relocate::relocate_cli_target(
                path.as_deref(),
                dir.as_deref(),
                out.as_deref(),
                &relocate_mode,
            )?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&receipt).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "schema={} mode={} processed={} relocated={} skipped_non_elf={} target={}",
                    receipt.schema,
                    receipt.mode,
                    receipt.processed_files,
                    receipt.relocated_files,
                    receipt.skipped_non_elf,
                    receipt.target.display(),
                );
            }
            return Ok(());
        }
        ElfAction::StoreldEmit {
            libs,
            elf_binary,
            store_prefix,
            arch,
            origin_relative,
            origin_base_dir,
            out_asm,
            out_c_loader,
            stamp_binary,
        } => {
            let opts = crate::storeld_codegen::StoreldEmitOptions {
                arch: arch.unwrap_or_else(crate::storeld_codegen::host_elf64_arch),
                origin_relative: *origin_relative,
                origin_base_dir: origin_base_dir.clone(),
                out_asm: out_asm.clone(),
                out_c_loader: out_c_loader.clone(),
                stamp_binary: stamp_binary.clone(),
            };
            let report =
                crate::storeld_codegen::emit_storeld_from_inputs(libs, elf_binary.as_deref(), store_prefix, &opts)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "schema={} arch={} libraries={} base_slots={} symbols={} got_slots=0 dlsym_calls=0 asm={} loader={}",
                    report.schema,
                    report.arch.as_str(),
                    report.library_count,
                    report.base_pointer_slots,
                    report.symbol_count,
                    report.out_asm.display(),
                    report.out_c_loader.display(),
                );
            }
            return Ok(());
        }
        ElfAction::StoreldBench {
            libs,
            arch,
            store_prefix,
            synthetic_libs,
            symbols_per_lib,
            iterations,
            run_live,
        } => {
            let report = crate::storeld_codegen::run_storeld_bench(
                libs,
                arch.unwrap_or_else(crate::storeld_codegen::host_elf64_arch),
                store_prefix,
                *synthetic_libs,
                *symbols_per_lib,
                *iterations,
                *run_live,
            )?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "schema={} arch={} libraries={} base_slots={} symbols={} codegen_us={}",
                    report.schema,
                    report.arch.as_str(),
                    report.library_count,
                    report.base_pointer_slots,
                    report.symbol_count,
                    report.codegen_elapsed_us,
                );
                if let Some(live) = &report.live_run {
                    println!(
                        "  live iterations={} checksum={} storeld_us={} baseline_us={} speedup={:.2}x",
                        live.iterations,
                        live.storeld_checksum,
                        live.storeld_exec_us,
                        live.baseline_exec_us,
                        live.speedup_ratio,
                    );
                }
            }
            return Ok(());
        }
        ElfAction::StampProvenance {
            elf_path,
            out,
            store_path,
            hw_kind,
            hw_digest,
            signing_key_file,
            origin_relocatable,
        } => {
            use ed25519_dalek::SigningKey;

            use crate::elf_provenance::HwAttestationKind;
            use crate::elf_provenance::StampProvenanceRequest;
            use crate::elf_provenance::stamp_elf_provenance;
            let raw_bytes = std::fs::read(elf_path)
                .map_err(|err| RunError::Internal(format!("failed to read {}: {err}", elf_path.display())))?;
            let hw_attestation_kind = match hw_kind.as_str() {
                "tpm2" => HwAttestationKind::Tpm2,
                "apple_m1n1" => HwAttestationKind::AppleM1n1,
                _ => HwAttestationKind::SoftwareEphemeral,
            };
            let hw_attestation_digest =
                hw_digest.clone().unwrap_or_else(|| blake3::hash(store_path.as_bytes()).to_hex().to_string());
            let signing_key = if let Some(key_path) = signing_key_file {
                let raw = std::fs::read(key_path).map_err(|err| {
                    RunError::Internal(format!("failed to read signing key {}: {err}", key_path.display()))
                })?;
                if raw.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&raw);
                    SigningKey::from_bytes(&arr)
                } else {
                    let trimmed = std::str::from_utf8(&raw)
                        .map_err(|err| RunError::Internal(format!("signing key utf8 error: {err}")))?
                        .trim();
                    if trimmed.len() != 64 {
                        return Err(RunError::Internal(
                            "signing key file must be 32 raw bytes or 64 hex chars".to_string(),
                        ));
                    }
                    let mut arr = [0u8; 32];
                    for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                        let s = std::str::from_utf8(chunk)
                            .map_err(|err| RunError::Internal(format!("signing key hex utf8: {err}")))?;
                        arr[idx] = u8::from_str_radix(s, 16)
                            .map_err(|err| RunError::Internal(format!("signing key hex decode: {err}")))?;
                    }
                    SigningKey::from_bytes(&arr)
                }
            } else {
                let seed = *blake3::hash(format!("mantle-ephemeral-provenance-key:{store_path}").as_bytes()).as_bytes();
                SigningKey::from_bytes(&seed)
            };
            let req = StampProvenanceRequest {
                signing_key: &signing_key,
                hw_attestation_kind,
                hw_attestation_digest: &hw_attestation_digest,
                store_path,
                origin_relocatable: *origin_relocatable,
            };
            let (stamped_bytes, verified) = stamp_elf_provenance(&raw_bytes, &req)
                .map_err(|err| RunError::Internal(format!("stamp-provenance failed: {err}")))?;
            let target_out = out.as_deref().unwrap_or(elf_path.as_path());
            let tmp_out = target_out.with_extension("mantle-prov.tmp");
            std::fs::write(&tmp_out, &stamped_bytes)
                .map_err(|err| RunError::Internal(format!("failed to write {}: {err}", tmp_out.display())))?;
            if let Ok(meta) = std::fs::metadata(elf_path) {
                let _ = std::fs::set_permissions(&tmp_out, meta.permissions());
            }
            std::fs::rename(&tmp_out, target_out)
                .map_err(|err| RunError::Internal(format!("failed to rename {}: {err}", target_out.display())))?;
            if ctx.json {
                let payload = serde_json::json!({
                    "schema": verified.note().schema,
                    "path": target_out.display().to_string(),
                    "arch": verified.arch().as_str(),
                    "code_size_bytes": verified.code_size_bytes(),
                    "stamped_size_bytes": verified.stamped_size_bytes(),
                    "blake3_code_digest": verified.note().blake3_code_digest,
                    "signer_pubkey_hex": verified.note().signer_pubkey_hex,
                    "hw_attestation_kind": verified.note().hw_attestation_kind.as_str(),
                    "hw_attestation_digest": verified.note().hw_attestation_digest,
                    "store_path": verified.note().store_path,
                    "origin_relocatable": verified.note().origin_relocatable,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "stamped={} arch={} blake3={} signer={} hw={}",
                    target_out.display(),
                    verified.arch().as_str(),
                    verified.note().blake3_code_digest,
                    verified.note().signer_pubkey_hex,
                    verified.note().hw_attestation_kind.as_str(),
                );
            }
            return Ok(());
        }
        ElfAction::VerifyProvenance {
            elf_path,
            trusted_pubkeys,
        } => {
            use ed25519_dalek::VerifyingKey;

            use crate::elf_provenance::verify_elf_provenance;
            let raw_bytes = std::fs::read(elf_path)
                .map_err(|err| RunError::Internal(format!("failed to read {}: {err}", elf_path.display())))?;
            let mut keys = Vec::with_capacity(trusted_pubkeys.len());
            for hex_key in trusted_pubkeys {
                let trimmed = hex_key.trim();
                if trimmed.len() != 64 {
                    return Err(RunError::Internal(format!(
                        "trusted pubkey must be 64 lowercase hex chars, got len={}",
                        trimmed.len()
                    )));
                }
                let mut arr = [0u8; 32];
                for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                    let s =
                        std::str::from_utf8(chunk).map_err(|err| RunError::Internal(format!("pubkey utf8: {err}")))?;
                    arr[idx] = u8::from_str_radix(s, 16)
                        .map_err(|err| RunError::Internal(format!("pubkey hex decode: {err}")))?;
                }
                let vk = VerifyingKey::from_bytes(&arr)
                    .map_err(|err| RunError::Internal(format!("invalid Ed25519 verifying key: {err}")))?;
                keys.push(vk);
            }
            let verified = verify_elf_provenance(&raw_bytes, &keys)
                .map_err(|err| RunError::Internal(format!("verify-provenance failed: {err}")))?;
            if ctx.json {
                let payload = serde_json::json!({
                    "verified": true,
                    "schema": verified.note().schema,
                    "arch": verified.arch().as_str(),
                    "blake3_code_digest": verified.note().blake3_code_digest,
                    "signer_pubkey_hex": verified.note().signer_pubkey_hex,
                    "hw_attestation_kind": verified.note().hw_attestation_kind.as_str(),
                    "hw_attestation_digest": verified.note().hw_attestation_digest,
                    "store_path": verified.note().store_path,
                    "origin_relocatable": verified.note().origin_relocatable,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "verified=true arch={} blake3={} signer={} hw={}",
                    verified.arch().as_str(),
                    verified.note().blake3_code_digest,
                    verified.note().signer_pubkey_hex,
                    verified.note().hw_attestation_kind.as_str(),
                );
            }
            return Ok(());
        }
        ElfAction::MinifyClosure {
            source_dir,
            dest_dir,
            entries,
            source_prefix,
        } => {
            let witness = crate::closure_minify::minify_and_origin_seal(source_dir, dest_dir, entries, source_prefix)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "schema": "mantle.minified-closure-receipt.v1",
                    "dest_dir": witness.dest_closure_dir().display().to_string(),
                    "source_prefix_eliminated": witness.source_prefix(),
                    "relocated_elfs": witness.relocated_elfs().len(),
                    "hardlinked_files": witness.hardlinked_files(),
                    "rewritten_files": witness.rewritten_files(),
                    "pruned_dead_libraries": witness.pruned_dead_libraries().len(),
                    "pruned_dead_files": witness.pruned_dead_files(),
                    "source_bytes": witness.source_bytes(),
                    "minified_bytes": witness.minified_bytes(),
                    "bytes_saved": witness.bytes_saved(),
                    "closure_blake3": witness.closure_blake3_hex(),
                    "storeld_link_plan": witness.storeld_link_plan(),
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "dest={} relocated_elfs={} pruned_libs={} bytes_saved={} blake3={}",
                    witness.dest_closure_dir().display(),
                    witness.relocated_elfs().len(),
                    witness.pruned_dead_libraries().len(),
                    witness.bytes_saved(),
                    witness.closure_blake3_hex(),
                );
            }
            return Ok(());
        }
        ElfAction::ComposefsEmit {
            source_dir,
            cas_dir,
            out_manifest,
        } => {
            let witness = crate::composefs_store::emit_composefs_manifest(source_dir, cas_dir, out_manifest)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "schema": witness.manifest().schema,
                    "manifest_path": witness.manifest_path().display().to_string(),
                    "manifest_blake3": witness.manifest_blake3(),
                    "erofs_image_blake3": witness.erofs_image_blake3(),
                    "verified_file_count": witness.verified_file_count(),
                    "fsverity_enabled": witness.manifest().fsverity_enabled,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "manifest={} files={} manifest_blake3={} erofs_blake3={} fsverity={}",
                    witness.manifest_path().display(),
                    witness.verified_file_count(),
                    witness.manifest_blake3(),
                    witness.erofs_image_blake3(),
                    witness.manifest().fsverity_enabled,
                );
            }
            return Ok(());
        }
        ElfAction::ComposefsVerify { manifest, cas_dir } => {
            let witness = crate::composefs_store::verify_composefs_manifest(manifest, cas_dir)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "verified": true,
                    "schema": witness.manifest().schema,
                    "manifest_blake3": witness.manifest_blake3(),
                    "erofs_image_blake3": witness.erofs_image_blake3(),
                    "verified_file_count": witness.verified_file_count(),
                    "fsverity_enabled": witness.manifest().fsverity_enabled,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "verified=true files={} manifest_blake3={} erofs_blake3={}",
                    witness.verified_file_count(),
                    witness.manifest_blake3(),
                    witness.erofs_image_blake3(),
                );
            }
            return Ok(());
        }
        ElfAction::Stamp {
            elf_path,
            payload,
            payload_file,
        } => StoreAction::ElfStampProvenance {
            elf_path: elf_path.clone(),
            payload: payload.clone(),
            payload_file: payload_file.clone(),
        },
        ElfAction::Read { elf_path } => StoreAction::ElfReadProvenance {
            elf_path: elf_path.clone(),
        },
        ElfAction::Abi { elf_path } => {
            let surface = crate::macho_pe_abi_cutoff::extract_native_abi_surface(elf_path)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&surface).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "format={} file={} soname={} symbols={} abi_digest={}",
                    surface.format.as_str(),
                    elf_path.display(),
                    surface.soname_or_install_name.as_deref().unwrap_or("-"),
                    surface.exported_symbols.len(),
                    surface.abi_digest,
                );
            }
            return Ok(());
        }
        ElfAction::AbiDiff { old_elf, new_elf } => {
            let diff = crate::macho_pe_abi_cutoff::diff_native_abi(old_elf, new_elf)?;
            if ctx.json {
                println!("{}", serde_json::to_string_pretty(&diff).map_err(|err| RunError::Internal(err.to_string()))?);
            } else {
                println!(
                    "format={} abi_identical={} can_skip_downstream_rebuild={} raw_bytes_changed={} added={} removed={} changed={}",
                    diff.format.as_str(),
                    diff.abi_identical,
                    diff.can_skip_downstream_rebuild,
                    diff.raw_bytes_changed,
                    diff.added_symbols.len(),
                    diff.removed_symbols.len(),
                    diff.changed_symbols.len(),
                );
            }
            return Ok(());
        }
        ElfAction::CppBuild { manifest, out_dir } => {
            let report = crate::cpp_abi_pipeline::execute_cpp_abi_manifest_file(manifest, out_dir)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "compiled_libs={} linked_bins={} skipped_abi_cutoff={} skipped_unchanged={} elapsed_ms={}",
                    report.compiled_libs,
                    report.linked_bins,
                    report.skipped_downstream_via_abi_cutoff,
                    report.skipped_unchanged,
                    report.elapsed_ms,
                );
            }
            return Ok(());
        }
    };
    store_cmd::cmd_store(
        store_action,
        (&ctx.store, &ctx.resolved_state_dir, &ctx.base_state_dirs),
        (ctx.store_backend, &ctx.store_prefix),
        ctx.store_source_admission().as_ref(),
        ctx.json,
    )
}

pub(super) fn run_ux_completions_command(shell: &str) -> Result<(), RunError> {
    let parsed = crate::ux_diagnostics::parse_completion_shell(shell)?;
    print!("{}", crate::ux_diagnostics::render_shell_completions(parsed));
    Ok(())
}

pub(super) fn run_ux_internal_complete_command(kind: &str, prefix: &str, limit: usize) -> Result<(), RunError> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let system = current_nix_system_string();
    let index_path = crate::nix_index_db::default_nix_index_path(&system);
    let items = crate::ux_diagnostics::complete_dynamic(kind, prefix, &cwd, index_path.as_deref(), limit);
    for item in items {
        println!("{item}");
    }
    Ok(())
}

pub(super) fn run_ux_query_command(
    ctx: &RunContext,
    expr: &str,
    workspace: Option<&Path>,
    graph_file: Option<&Path>,
    emit_dot: bool,
) -> Result<(), RunError> {
    let graph = match graph_file {
        Some(path) => crate::graph_query_ide::BuildTargetGraph::from_json_file(path)?,
        None => {
            let root = match workspace {
                Some(dir) => dir.to_path_buf(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::graph_query_ide::BuildTargetGraph::from_cargo_workspace(&root)?
        }
    };
    let result = crate::graph_query_ide::eval_graph_query(&graph, expr)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&result)
            .map_err(|err| RunError::Internal(format!("serializing query result: {err}")))?;
        println!("{json}");
    } else if emit_dot {
        print!("{}", crate::graph_query_ide::render_query_dot(&graph, &result));
    } else {
        print!("{}", crate::graph_query_ide::render_query_text(&result));
    }
    Ok(())
}

pub(super) fn run_ux_ide_command(ctx: &RunContext, action: &IdeAction) -> Result<(), RunError> {
    match action {
        IdeAction::RustProject { workspace, out } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            let project = crate::graph_query_ide::generate_rust_project_json(&root)?;
            let rendered = serde_json::to_string_pretty(&project)
                .map_err(|err| RunError::Internal(format!("serializing rust-project.json: {err}")))?;
            if let Some(path) = out {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent).map_err(|err| {
                        RunError::Internal(format!("creating parent directory {}: {err}", parent.display()))
                    })?;
                }
                std::fs::write(path, format!("{rendered}\n"))
                    .map_err(|err| RunError::Internal(format!("writing {}: {err}", path.display())))?;
                if ctx.json {
                    let crate_count = project.get("crates").and_then(|v| v.as_array()).map_or(0, Vec::len);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "out": path,
                            "crates": crate_count,
                        }))
                        .map_err(|err| RunError::Internal(err.to_string()))?
                    );
                } else {
                    let crate_count = project.get("crates").and_then(|v| v.as_array()).map_or(0, Vec::len);
                    println!("wrote {} ({crate_count} crate(s))", path.display());
                }
            } else {
                println!("{rendered}");
            }
            Ok(())
        }
        IdeAction::CargoGraph { workspace } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            let reg_dirs = crate::cargo_lock_lowering::discover_default_registry_dirs();
            let graph = crate::cargo_lock_lowering::lower_cargo_lock_workspace(&root, &reg_dirs)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&graph)
                        .map_err(|err| RunError::Internal(format!("serializing cargo graph: {err}")))?
                );
            } else {
                println!(
                    "cargo-graph {}: lockfile=v{} workspace_crates={} external_crates={} proc_macros={} build_scripts={} edges={}",
                    graph.workspace_root.display(),
                    graph.lockfile_version,
                    graph.workspace_crates,
                    graph.external_crates,
                    graph.proc_macros,
                    graph.build_scripts,
                    graph.total_edges,
                );
            }
            Ok(())
        }
        IdeAction::CargoBuild { workspace, out_dir } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            let reg_dirs = crate::cargo_lock_lowering::discover_default_registry_dirs();
            let report = crate::cargo_full_executor::execute_cargo_lock_workspace_build(&root, out_dir, &reg_dirs)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|err| RunError::Internal(format!("serializing cargo build report: {err}")))?
                );
            } else {
                println!(
                    "cargo-build {}: build_scripts={} proc_macros={} external_crates={} workspace_libs={} bins={} cas_hits={} elapsed_ms={}",
                    root.display(),
                    report.executed_build_scripts,
                    report.compiled_proc_macros,
                    report.compiled_external_crates,
                    report.compiled_workspace_libs,
                    report.linked_bins,
                    report.cas_hits,
                    report.elapsed_ms,
                );
            }
            Ok(())
        }
    }
}

pub(super) fn run_ux_daemon_client_command(
    ctx: &RunContext,
    socket: Option<&Path>,
    action: &DaemonAction,
) -> Result<(), RunError> {
    let socket_path = socket.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("mantled.sock"));
    let req = match action {
        DaemonAction::Status => crate::mantled_daemon::MantledRequest::Ping,
        DaemonAction::Stop => crate::mantled_daemon::MantledRequest::Shutdown,
        DaemonAction::Query { expr, workspace } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::mantled_daemon::MantledRequest::Query {
                workspace: root,
                expr: expr.clone(),
            }
        }
        DaemonAction::Build {
            workspace,
            out,
            trace_out,
            full_link,
            stamp_provenance,
        } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::mantled_daemon::MantledRequest::BuildWorkspace {
                workspace: root,
                out_dir: out.clone(),
                trace_out: trace_out.clone(),
                full_link: *full_link,
                stamp_provenance: *stamp_provenance,
            }
        }
        DaemonAction::CppBuild { manifest, out_dir } => crate::mantled_daemon::MantledRequest::BuildCppAbi {
            manifest: manifest.clone(),
            out_dir: out_dir.clone(),
        },
        DaemonAction::CargoBuild { workspace, out_dir } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::mantled_daemon::MantledRequest::BuildCargoFull {
                workspace: root,
                out_dir: out_dir.clone(),
            }
        }
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating daemon client runtime: {err}")))?;
    let resp = rt.block_on(crate::mantled_daemon::mantled_rpc_call(&socket_path, &req))?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&resp)
                .map_err(|err| RunError::Internal(format!("serializing mantled response: {err}")))?
        );
        if let crate::mantled_daemon::MantledResponse::Error { message } = resp {
            return Err(RunError::Internal(message));
        }
    } else {
        match resp {
            crate::mantled_daemon::MantledResponse::Pong {
                version,
                pid,
                dice_epoch,
                watched_dirs,
                fleet_peers,
                sandbox_hash,
                signing_pubkey_hex,
            } => {
                println!(
                    "mantled v{version} pid={pid} epoch={dice_epoch} watched={} fleet_peers={} pubkey={} sandbox={sandbox_hash}",
                    watched_dirs.len(),
                    fleet_peers.len(),
                    &signing_pubkey_hex[..signing_pubkey_hex.len().min(16)],
                );
            }
            crate::mantled_daemon::MantledResponse::BuildWorkspace {
                crate_count,
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                skipped_downstream_via_early_cutoff,
                stamped_binaries,
                elapsed_ms,
                ..
            } => {
                println!(
                    "mantled build: crates={crate_count} rmeta={compiled_rmeta} rlibs={compiled_rlibs} bins={linked_bins} early_cutoff_skips={skipped_downstream_via_early_cutoff} stamped={} ({elapsed_ms} ms)",
                    stamped_binaries.len(),
                );
            }
            crate::mantled_daemon::MantledResponse::QueryResult { targets, .. } => {
                for t in targets {
                    println!("{t}");
                }
            }
            crate::mantled_daemon::MantledResponse::ShutdownAck => {
                println!("mantled stopped cleanly");
            }
            crate::mantled_daemon::MantledResponse::Error { message } => {
                return Err(RunError::Internal(message));
            }
            other => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&other).map_err(|err| RunError::Internal(err.to_string()))?
                );
            }
        }
    }
    Ok(())
}

pub(super) fn run_ux_test_cached_command(
    ctx: &RunContext,
    name: Option<&str>,
    cache_dir: Option<&Path>,
    replay_dir: Option<&Path>,
    shards: usize,
    retries: u32,
    command: &[String],
) -> Result<(), RunError> {
    let cwd =
        std::env::current_dir().map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?;
    let exe_str = command
        .first()
        .ok_or_else(|| RunError::Build("test-cached requires a test command after `--`".to_string()))?;
    let test_name = name
        .map(ToString::to_string)
        .unwrap_or_else(|| Path::new(exe_str).file_name().and_then(|n| n.to_str()).unwrap_or("test").to_string());
    let bin_bytes = std::fs::read(exe_str).unwrap_or_else(|_| command.join("\0").into_bytes());
    let test_binary_blake3 = format!("blake3:{}", blake3::hash(&bin_bytes).to_hex());
    let sandbox_profile =
        crate::sandbox_profile_hash::detect_current_sandbox_profile(&ctx.store_prefix, "host", "inherited", &[]);
    let sandbox_profile_hash = crate::sandbox_profile_hash::compute_sandbox_profile_hash(&sandbox_profile);
    let cas_cmd = crate::cas_test_runner::CasTestCommand {
        test_name,
        argv: command.to_vec(),
        cwd,
        test_binary_blake3,
        env: std::collections::BTreeMap::new(),
    };
    let config = crate::cas_test_runner::CasTestRunConfig {
        cache_dir: cache_dir.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("cas-test-cache")),
        shards: shards.max(1),
        max_flake_retries: retries,
        sandbox_profile_hash,
        replay_bundle_dir: replay_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ctx.resolved_state_dir.join("flake-replays")),
    };
    let report = crate::cas_test_runner::run_cas_sharded_test_commands(&[cas_cmd], &config)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|err| RunError::Internal(format!("serializing cas test report: {err}")))?
        );
    } else {
        println!(
            "test-cached: passed={}/{} cache_hits={} executed={} flaky_recovered={} ({} ms)",
            report.passed, report.total, report.cache_hits, report.executed, report.flaky_recovered, report.elapsed_ms,
        );
        for bundle in &report.replay_bundles {
            println!("  replay bundle: {}", bundle.display());
        }
    }
    if report.failed > 0 {
        return Err(RunError::Build(format!(
            "{} cached test(s) failed ({} replay bundle(s) written)",
            report.failed,
            report.replay_bundles.len()
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn run_ux_mount_virtual_command(
    ctx: &RunContext,
    manifest_path: &Path,
    mountpoint: &Path,
    cache_dir: Option<&Path>,
    threads: usize,
) -> Result<(), RunError> {
    use std::io::Write as _;

    let raw = std::fs::read(manifest_path)
        .map_err(|err| RunError::Internal(format!("reading virtual manifest {}: {err}", manifest_path.display())))?;
    let manifest: crate::zero_mat_fuse::VirtualOutputManifest = serde_json::from_slice(&raw)
        .map_err(|err| RunError::Internal(format!("parsing virtual manifest {}: {err}", manifest_path.display())))?;
    let effective_cache =
        cache_dir.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("zero-mat-cache"));
    let fetcher = std::sync::Arc::new(crate::zero_mat_fuse::IrohTicketBaoFetcher::new(effective_cache)?);
    std::fs::create_dir_all(mountpoint)
        .map_err(|err| RunError::Build(format!("creating virtual mountpoint {}: {err}", mountpoint.display())))?;
    let handle = crate::zero_mat_fuse::mount_zero_mat_fuse(manifest, fetcher, mountpoint, threads.max(1))?;

    if ctx.json {
        let metrics = handle.metrics();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mountpoint": handle.mountpoint(),
                "files_exposed": metrics.files_exposed,
                "files_faulted": metrics.files_faulted,
                "threads": threads.max(1),
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        println!(
            "mounted zero-materialization FUSE 3 tree at {} ({} virtual file(s), 0 bytes faulted)",
            handle.mountpoint().display(),
            handle.metrics().files_exposed,
        );
    }
    let _ = std::io::stdout().flush();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating signal runtime: {err}")))?;
    rt.block_on(async {
        #[cfg(unix)]
        {
            if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    });
    handle.unmount()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn run_ux_mount_virtual_command(
    _ctx: &RunContext,
    _manifest_path: &Path,
    _mountpoint: &Path,
    _cache_dir: Option<&Path>,
    _threads: usize,
) -> Result<(), RunError> {
    Err(RunError::Build("mount virtual requires Linux FUSE 3 support".to_string()))
}

#[cfg(target_os = "linux")]
pub(super) fn run_ux_mount_bao_range_command(
    ctx: &RunContext,
    manifest_path: &Path,
    mountpoint: &Path,
    threads: usize,
) -> Result<(), RunError> {
    use std::io::Write as _;

    let raw = std::fs::read(manifest_path)
        .map_err(|err| RunError::Internal(format!("reading bao-range manifest {}: {err}", manifest_path.display())))?;
    let manifest: crate::bao_range_fuse::BaoRangeManifest = serde_json::from_slice(&raw)
        .map_err(|err| RunError::Internal(format!("parsing bao-range manifest {}: {err}", manifest_path.display())))?;
    std::fs::create_dir_all(mountpoint)
        .map_err(|err| RunError::Build(format!("creating bao-range mountpoint {}: {err}", mountpoint.display())))?;
    let handle = crate::bao_range_fuse::mount_bao_range_fuse(manifest, mountpoint, threads.max(1))?;

    if ctx.json {
        let metrics = handle.metrics();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mountpoint": handle.mountpoint(),
                "files_exposed": metrics.files_exposed,
                "chunk_faults": metrics.chunk_faults,
                "bao_bytes_transferred": metrics.bao_bytes_transferred,
                "total_virtual_bytes": metrics.total_virtual_bytes,
                "threads": threads.max(1),
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        let metrics = handle.metrics();
        println!(
            "mounted 16 KiB Bao range-streaming FUSE 3 tree at {} ({} file(s), {} virtual bytes, 0 bytes fetched)",
            handle.mountpoint().display(),
            metrics.files_exposed,
            metrics.total_virtual_bytes,
        );
    }
    let _ = std::io::stdout().flush();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating signal runtime: {err}")))?;
    rt.block_on(wait_for_shutdown_signal());
    handle.unmount()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn run_ux_mount_bao_range_command(
    _ctx: &RunContext,
    _manifest_path: &Path,
    _mountpoint: &Path,
    _threads: usize,
) -> Result<(), RunError> {
    Err(RunError::Build("mount bao-range requires Linux FUSE 3 support".to_string()))
}

pub(super) fn run_ux_serve_daemon(
    ctx: &RunContext,
    socket: Option<&Path>,
    emit_systemd_user: bool,
) -> Result<(), RunError> {
    use std::io::Write as _;

    let socket_path = socket.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("mantled.sock"));
    if emit_systemd_user {
        let mantle_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mantle"));
        print!("{}", crate::mantled_daemon::render_mantled_systemd_unit(&mantle_bin, &socket_path));
        return Ok(());
    }
    let mut config = crate::mantled_daemon::MantledConfig::new(socket_path.clone());
    config.store_prefix = ctx.store_prefix.clone();
    config.snapshot_path = Some(ctx.resolved_state_dir.join("mantled-snapshot.json"));
    if let Some(summary) = mantle_iroh_mesh::load_iroh_fleet_summary(Path::new(
        mantle_iroh_mesh::store_mesh::DEFAULT_IROH_FLEET_CONFIG_PATH,
    )) {
        config.fleet_peers = summary.peers.into_iter().map(|p| p.host).collect();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    rt.block_on(async move {
        let handle = crate::mantled_daemon::start_mantled_daemon(config).await?;
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "socket": handle.socket_path(),
                    "pid": std::process::id(),
                    "store_prefix": ctx.store_prefix,
                }))
                .map_err(|err| RunError::Internal(err.to_string()))?
            );
        } else {
            println!(
                "mantled listening on {} (pid={}, live DICE + inotify + Cargo .rmeta pipelining)",
                handle.socket_path().display(),
                std::process::id(),
            );
        }
        let _ = std::io::stdout().flush();
        handle.wait_or_shutdown(wait_for_shutdown_signal()).await?;
        Ok(())
    })
}

pub(super) fn run_ux_verify_command(
    ctx: &RunContext,
    binary: &Path,
    trusted_pubkeys: &[String],
    min_quorum: usize,
    expected_sandbox_hash: Option<&str>,
    expected_source_blake3: Option<&str>,
) -> Result<(), RunError> {
    use std::io::IsTerminal as _;

    let header_bytes = {
        use std::io::Read as _;
        let mut f = std::fs::File::open(binary)
            .map_err(|err| RunError::Internal(format!("opening {}: {err}", binary.display())))?;
        let mut buf = vec![0u8; 4096];
        let n = f.read(&mut buf).map_err(|err| RunError::Internal(format!("reading {}: {err}", binary.display())))?;
        buf.truncate(n);
        buf
    };
    let header = mantle_platform::inspect_binary_header(&header_bytes);

    if header.format != mantle_platform::BinaryFormat::Elf64 {
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "binary": binary,
                    "header": header,
                    "verified": false,
                    "note": "inline .note.mantle.provenance verification currently supports ELF64 binaries",
                }))
                .map_err(|err| RunError::Internal(err.to_string()))?
            );
        } else {
            println!(
                "binary={} format={:?} arch={} bits={}",
                binary.display(),
                header.format,
                header.arch_hint.as_deref().unwrap_or("unknown"),
                header.pointer_width_bits.map_or_else(|| "?".to_string(), |b| b.to_string()),
            );
        }
        return Ok(());
    }

    let policy = crate::binary_provenance_verify::BinaryVerifyPolicy {
        trusted_pubkeys_hex: trusted_pubkeys.to_vec(),
        min_quorum,
        expected_sandbox_hash: expected_sandbox_hash.map(ToString::to_string),
        expected_source_blake3: expected_source_blake3.map(ToString::to_string),
    };
    let report = crate::binary_provenance_verify::verify_elf_provenance_offline(binary, &policy)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "header": header,
                "verification": report,
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        println!(
            "binary={} format={:?} arch={}",
            binary.display(),
            header.format,
            header.arch_hint.as_deref().unwrap_or("unknown"),
        );
        print!(
            "{}",
            crate::binary_provenance_verify::render_binary_verify_report(&report, std::io::stdout().is_terminal())
        );
    }
    if !report.verified && !trusted_pubkeys.is_empty() {
        return Err(RunError::Build(format!(
            "binary provenance verification failed for {}: {}",
            binary.display(),
            report.failure_reasons.join("; ")
        )));
    }
    Ok(())
}

pub(super) fn run_ux_debug_command(
    ctx: &RunContext,
    bundle: &Path,
    work_dir: Option<&Path>,
    run_probe: bool,
    command: &[String],
) -> Result<(), RunError> {
    use std::io::IsTerminal as _;

    let spec = crate::debug_sandbox::load_debug_sandbox_spec(bundle)?;
    let target_dir = match work_dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::temp_dir().join(format!("mantle-debug-{}", std::process::id())),
    };
    if run_probe || !command.is_empty() {
        let override_cmd = if command.is_empty() { None } else { Some(command) };
        let outcome =
            crate::debug_sandbox::run_debug_sandbox_probe(&spec, &target_dir, &ctx.store_prefix, override_cmd)?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&outcome).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            print!(
                "{}",
                crate::debug_sandbox::render_debug_session_plan(&outcome.plan, std::io::stdout().is_terminal())
            );
            println!("probe exit_code={}", outcome.exit_code);
            if !outcome.stdout.is_empty() {
                print!("{}", outcome.stdout);
            }
            if !outcome.stderr.is_empty() {
                eprint!("{}", outcome.stderr);
            }
        }
    } else {
        let plan = crate::debug_sandbox::prepare_debug_sandbox_session(&spec, &target_dir, &ctx.store_prefix)?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&plan).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            print!("{}", crate::debug_sandbox::render_debug_session_plan(&plan, std::io::stdout().is_terminal()));
        }
    }
    Ok(())
}

pub(super) fn run_ux_platform_command(
    ctx: &RunContext,
    audit_crate: Option<&Path>,
    service_manifest: Option<&str>,
) -> Result<(), RunError> {
    if let Some(kind_str) = service_manifest {
        let kind = match kind_str.to_ascii_lowercase().as_str() {
            "systemd" => mantle_platform::ServiceManagerKind::SystemdUser,
            "launchd" => mantle_platform::ServiceManagerKind::LaunchdUser,
            "windows" => mantle_platform::ServiceManagerKind::WindowsService,
            "foreground" => mantle_platform::ServiceManagerKind::Foreground,
            other => {
                return Err(RunError::Build(format!(
                    "unknown service manifest target `{other}` (expected: systemd, launchd, windows, foreground)"
                )));
            }
        };
        let mantle_bin = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "mantle".to_string());
        print!("{}", mantle_platform::render_service_manifest(kind, "mantled", &mantle_bin, &["serve", "daemon"]));
        return Ok(());
    }

    if let Some(src_dir) = audit_crate {
        let report =
            mantle_platform::audit_crate_source_tree(src_dir).map_err(|err| RunError::Internal(err.to_string()))?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!(
                "portability audit {}: passed={} files_scanned={} violations={}",
                report.root_dir.display(),
                report.passed,
                report.files_scanned,
                report.violations.len(),
            );
            for v in &report.violations {
                println!("  {}:{} [{}] {}", v.file.display(), v.line, v.rule, v.snippet);
            }
        }
        if !report.passed {
            return Err(RunError::Build(format!(
                "portability audit found {} un-gated OS-specific violation(s) under {}",
                report.violations.len(),
                report.root_dir.display()
            )));
        }
        return Ok(());
    }

    let profile = mantle_platform::detect_host_platform_profile();
    let iroh_peers_available = mantle_iroh_mesh::load_iroh_fleet_summary(Path::new(
        mantle_iroh_mesh::store_mesh::DEFAULT_IROH_FLEET_CONFIG_PATH,
    ))
    .is_some_and(|s| s.peer_count > 0);
    let linux_route = mantle_platform::route_build_execution(
        &profile,
        mantle_platform::TargetOs::Linux,
        profile.arch.clone(),
        iroh_peers_available,
    );
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "profile": profile,
                "sandbox_tag": profile.platform_sandbox_tag(),
                "iroh_peers_available": iroh_peers_available,
                "linux_build_route": linux_route,
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        println!(
            "platform={} sandbox_backend={:?} mount_backend={:?} watcher={:?} service_mgr={:?} case_sensitive={} linux_route={:?}",
            profile.platform_sandbox_tag(),
            profile.sandbox_backend,
            profile.mount_backend,
            profile.watcher_backend,
            profile.service_manager,
            profile.case_sensitive_fs,
            linux_route,
        );
    }
    Ok(())
}

pub(super) fn run_ux_blake3_command(ctx: &RunContext, action: &Blake3Action) -> Result<(), RunError> {
    match action {
        Blake3Action::Bench { size_mb, repeats, json } => {
            let report = crate::blake3_fast::run_all_blake3_benchmarks(*size_mb, *repeats)?;
            if ctx.json || *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "blake3 bench: file_hash={} MiB/s ({:.2}x), merkle_sync={:.1}x, merkle_dir={:.1}x, sha256_evict={:.2}x, chunk_cas={:.2}x",
                    report["file_hash"]["mmap_rayon_mibs"].as_f64().unwrap_or(0.0).round(),
                    report["file_hash"]["speedup_rayon_vs_serial"].as_f64().unwrap_or(0.0),
                    report["merkle_sync"]["wire_reduction_ratio"].as_f64().unwrap_or(0.0),
                    report["merkle_dir"]["speedup_inc_vs_cold"].as_f64().unwrap_or(0.0),
                    report["sha256_bridge"]["blake3_vs_sha256_speedup"].as_f64().unwrap_or(0.0),
                    report["chunk_cas"]["dedup_ratio"].as_f64().unwrap_or(0.0),
                );
            }
            Ok(())
        }
    }
}

pub(super) fn run_ux_sbom_command(ctx: &RunContext, sbom_args: &super::args::SbomCommandArgs) -> Result<(), RunError> {
    use mantlepkgs_core::sbom::SbomDocumentInput;
    use mantlepkgs_core::sbom::SbomFormat;
    use mantlepkgs_core::sbom::parse_cargo_lock_components;
    use mantlepkgs_core::sbom::render_sbom_json;

    let lock_text = std::fs::read_to_string(&sbom_args.lock)
        .map_err(|err| RunError::Build(format!("mantle sbom: reading {}: {err}", sbom_args.lock.display())))?;
    let components = parse_cargo_lock_components(&lock_text)
        .map_err(|err| RunError::Build(format!("mantle sbom: parsing {}: {err}", sbom_args.lock.display())))?;

    let project_name = match &sbom_args.name {
        Some(name) if !name.trim().is_empty() => name.trim().to_string(),
        _ => infer_sbom_project_name(&sbom_args.lock),
    };
    let format = match sbom_args.format {
        super::args::SbomFormatArg::CycloneDx => SbomFormat::CycloneDx15,
        super::args::SbomFormatArg::Spdx => SbomFormat::Spdx23,
    };
    let input = SbomDocumentInput {
        project_name,
        project_version: sbom_args.project_version.clone(),
        generated_at_utc: sbom_args.timestamp.clone(),
        components,
    };
    let rendered =
        render_sbom_json(&input, format).map_err(|err| RunError::Build(format!("mantle sbom: rendering: {err}")))?;

    if let Some(output_path) = &sbom_args.output {
        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| RunError::Internal(format!("mantle sbom: creating {}: {err}", parent.display())))?;
        }
        std::fs::write(output_path, format!("{rendered}\n"))
            .map_err(|err| RunError::Internal(format!("mantle sbom: writing {}: {err}", output_path.display())))?;
        if ctx.json {
            let summary = serde_json::json!({
                "output": output_path,
                "format": match format {
                    SbomFormat::CycloneDx15 => "cyclonedx",
                    SbomFormat::Spdx23 => "spdx",
                },
                "components": input.components.len(),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&summary)
                    .map_err(|err| RunError::Internal(format!("mantle sbom: serializing summary: {err}")))?
            );
        } else {
            println!(
                "wrote {} SBOM ({} component(s)) to {}",
                match format {
                    SbomFormat::CycloneDx15 => "CycloneDX 1.5",
                    SbomFormat::Spdx23 => "SPDX 2.3",
                },
                input.components.len(),
                output_path.display(),
            );
        }
    } else {
        println!("{rendered}");
    }
    Ok(())
}

fn infer_sbom_project_name(lock_path: &Path) -> String {
    let resolved = std::fs::canonicalize(lock_path).unwrap_or_else(|_| lock_path.to_path_buf());
    resolved
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map_or_else(|| "mantle-workspace".to_string(), ToString::to_string)
}

pub(super) fn run_ux_plumbing_command() -> Result<(), RunError> {
    println!(
        "Mantle Plumbing & Advanced Commands (all remain directly callable as `mantle <cmd>`):\n\
         \n\
         Compatibility & Migration:\n\
         \x20 compat              Drop-in zero-Nix shims (`devenv`, `nix`, `nix-shell`, `nix-store`, `install`)\n\
         \x20 develop             Compatibility alias for `mantle shell`\n\
         \x20 direnv              Sub-5ms direnv export cache & zero-direnv shell hooks\n\
         \x20 migrate-flake       Convert `flake.nix` / `devenv.nix` devShell into `mantle.ncl`\n\
         \x20 nix-index           Offline binary-to-nixpkgs index (`locate`, `build`, `sync`, `hook`)\n\
         \x20 nixpkgs-index       Persistent nixpkgs package catalog sync\n\
         \n\
         Rust, Hashing & Daemons:\n\
         \x20 blake3              BLAKE3 (AVX-512 + Rayon + mmap + Bao + Merkle) benchmarks & utilities\n\
         \x20 eval                Evaluate a `.ncl` file and print derivation JSON\n\
         \x20 eval-daemon         Persistent incremental Nickel 1.18 eval daemon\n\
         \x20 export              Export Nickel data with deterministic receipt\n\
         \x20 fast-daemon         Persistent local Unix-socket daemon for `mantle-fast` thin-client dispatch\n\
         \x20 rust-cache          Daemon-backed & fleet P2P Rust compiler cache\n\
         \x20 rust-plan           Capture Cargo unit graph as a normalized Rust plan\n\
         \x20 cargo-build-bundle  Export, verify, or replay an immutable Cargo build bundle\n\
         \n\
         Project Inputs, Provenance & Supply Chain:\n\
         \x20 check / show / refresh / list-stale / upgrade / filegen / import / refactor / dependents\n\
         \x20 artifact / attest / receipt / release / sbom / source / catalog / mantlepkgs / wasm-component\n\
         \n\
         Bootstrap & Self-Hosting:\n\
         \x20 bootstrap / bootstrap-pin / self-build / stage0-inventory / nix-free-demo / foreign-import / transcript"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;
    use clap::Parser as _;

    use super::*;

    fn run_on_cli_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
            .spawn(f)
            .expect("spawn CLI test thread")
            .join()
            .expect("join CLI test thread")
    }

    #[test]
    fn cli_help_discoverability_exposes_porcelain_and_hides_low_level_plumbing() {
        run_on_cli_stack(|| {
            let cmd = Args::command();
            let expected_visible = [
                "migrate-flake",
                "check",
                "show",
                "refresh",
                "attest",
                "develop",
                "direnv",
                "mantlepkgs",
                "sbom",
            ];
            for name in expected_visible {
                let sub = cmd.find_subcommand(name).unwrap_or_else(|| panic!("expected subcommand `{name}` to exist"));
                assert!(!sub.is_hide_set(), "expected `{name}` to be visible in top-level `--help`");
            }

            for plumbing in ["blake3", "fast-daemon"] {
                let sub = cmd
                    .find_subcommand(plumbing)
                    .unwrap_or_else(|| panic!("expected plumbing subcommand `{plumbing}` to exist"));
                assert!(sub.is_hide_set(), "expected `{plumbing}` to be hidden from top-level `--help`");
            }

            // Hidden plumbing commands must remain directly callable.
            assert!(Args::try_parse_from(["mantle", "fast-daemon"]).is_ok());
            assert!(Args::try_parse_from(["mantle", "blake3", "bench"]).is_ok());
        });
    }

    #[test]
    fn sbom_command_parses_and_renders_cyclonedx_and_spdx() {
        run_on_cli_stack(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let lock_path = dir.path().join("Cargo.lock");
            std::fs::write(
                &lock_path,
                r#"version = 3

[[package]]
name = "demo-app"
version = "0.2.0"
dependencies = [
 "serde",
]

[[package]]
name = "serde"
version = "1.0.219"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "5f0e2c6ed6606019b4e29e69dbaba95b11854410e5347d525002456dbbb786b6"
"#,
            )
            .expect("write Cargo.lock");

            let cdx_out = dir.path().join("sbom.cdx.json");
            let parsed_cdx = Args::try_parse_from([
                "mantle",
                "sbom",
                "--format",
                "cyclonedx",
                "--lock",
                lock_path.to_str().expect("utf8"),
                "--output",
                cdx_out.to_str().expect("utf8"),
            ])
            .expect("parse cyclonedx sbom args");

            let ctx = RunContext {
                store: dir.path().to_path_buf(),
                resolved_state_dir: dir.path().to_path_buf(),
                resolved_log_dir: dir.path().to_path_buf(),
                base_state_dirs: Vec::new(),
                store_prefix: "/mantle/store".to_string(),
                store_backend: crunch_store::StoreBackend::Snix,
                remote_binding_config: None,
                verbose: false,
                json: false,
                remote_endpoint_admission: None,
            };

            let Command::Sbom(ref cdx_args) = parsed_cdx.command else {
                panic!("expected Command::Sbom");
            };
            run_ux_sbom_command(&ctx, cdx_args).expect("render CycloneDX SBOM");
            let cdx_json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&cdx_out).expect("read cdx")).expect("parse cdx json");
            assert_eq!(cdx_json["bomFormat"], "CycloneDX");
            assert_eq!(cdx_json["specVersion"], "1.5");

            let spdx_out = dir.path().join("sbom.spdx.json");
            let parsed_spdx = Args::try_parse_from([
                "mantle",
                "sbom",
                "--format",
                "spdx",
                "--lock",
                lock_path.to_str().expect("utf8"),
                "--output",
                spdx_out.to_str().expect("utf8"),
            ])
            .expect("parse spdx sbom args");
            let Command::Sbom(ref spdx_args) = parsed_spdx.command else {
                panic!("expected Command::Sbom");
            };
            run_ux_sbom_command(&ctx, spdx_args).expect("render SPDX SBOM");
            let spdx_json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&spdx_out).expect("read spdx")).expect("parse spdx json");
            assert_eq!(spdx_json["spdxVersion"], "SPDX-2.3");
        });
    }
}
