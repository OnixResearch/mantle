use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use crunch_shell::ActivationPlan;
use crunch_shell::EnvIsolationMode;
use crunch_shell::ExecMode;
use crunch_shell::ExecTarget;
use crunch_shell::HostEnv;
use crunch_shell::PrintEnvFormat;
use crunch_shell::ShellEnvOptions;
use crunch_shell::ShellSidecar;
use crunch_shell::apply_activation_env;
use crunch_shell::compute_activation_with_options;
use crunch_shell::render_direnv_stdlib;
use crunch_shell::render_print_env;
use crunch_store::store_prefix::CanonicalStorePrefix;
use crunch_store::store_prefix::MANTLE_STORE_ROOT;
use crunch_store::store_prefix::NIX_STORE_ROOT;

use crate::errors::RunError;
use crate::project_build;

const SIDECAR_FILENAME: &str = ".crunch-shell.json";
const SHELL_LEASE_ID_DOMAIN: &[u8] = b"mantle.shell.retention-lease.v1";

const _: () = {
    assert!(!SIDECAR_FILENAME.is_empty());
    assert!(SIDECAR_FILENAME.as_bytes()[0] == b'.');
    assert!(!SHELL_LEASE_ID_DOMAIN.is_empty());
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HookExecutionMode {
    should_execute: bool,
}

impl From<bool> for HookExecutionMode {
    fn from(is_hook_disabled: bool) -> Self {
        Self {
            should_execute: !is_hook_disabled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StrictHookMode {
    is_strict: bool,
}

impl From<bool> for StrictHookMode {
    fn from(is_strict: bool) -> Self {
        Self { is_strict }
    }
}

pub(crate) struct ShellCommandRequest<'a> {
    pub(crate) name: Option<&'a str>,
    pub(crate) packages: &'a [String],
    pub(crate) import_paths: &'a [PathBuf],
    pub(crate) jobs: Option<u32>,
    pub(crate) signing_key: Option<&'a Path>,
    pub(crate) is_unsigned_trusted: bool,
    pub(crate) command_argv: &'a [OsString],
    pub(crate) run_script: Option<&'a str>,
    pub(crate) with_paths: &'a [PathBuf],
    pub(crate) hook_execution: HookExecutionMode,
    pub(crate) strict_hooks: StrictHookMode,
    pub(crate) ignore_environment: bool,
    pub(crate) keep_env: &'a [String],
    pub(crate) print_env: Option<&'a str>,
    pub(crate) direnv_hook: bool,
    pub(crate) direnv_install: Option<Option<&'a Path>>,
    pub(crate) profile: Option<&'a Path>,
    pub(crate) from_flake_lock: Option<&'a Path>,
    pub(crate) from_nix_dev_env: Option<&'a Path>,
    pub(crate) from_foreign_drv: Option<&'a Path>,
    pub(crate) from_devenv: Option<&'a Path>,
    pub(crate) auto_discover: bool,
    pub(crate) write_flake_lock: Option<&'a Path>,
    pub(crate) emit_crunch_ncl: bool,
    pub(crate) output_dir: &'a Path,
    pub(crate) state_dir: &'a Path,
    pub(crate) store_prefix: &'a str,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) is_verbose: bool,
    pub(crate) source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
}

pub(crate) struct DirenvResolveRequest<'a> {
    pub(crate) project_dir: &'a Path,
    pub(crate) selector: Option<&'a str>,
    pub(crate) from_flake_lock: Option<&'a Path>,
    pub(crate) from_devenv: Option<&'a Path>,
    pub(crate) output_dir: &'a Path,
    pub(crate) state_dir: &'a Path,
    pub(crate) store_prefix: &'a str,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) is_verbose: bool,
    pub(crate) source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
}

pub(crate) struct AdhocResolveContext<'a> {
    pub(crate) store_prefix: &'a str,
    pub(crate) output_dir: &'a Path,
    pub(crate) is_unsigned_trusted: bool,
    pub(crate) is_verbose: bool,
}

pub(crate) struct AdhocMaterializedResult {
    pub(crate) pkgs: Vec<crate::nixpkgs_adhoc::ResolvedAdhocPkg>,
    pub(crate) store_prefix: String,
    pub(crate) user_store_dir: PathBuf,
    pub(crate) report: crate::nixpkgs_adhoc::AdhocMaterializeReport,
}

/// Select the primary store prefix for ad-hoc package resolution.
///
/// Honors `/mantle/store` natively whenever it exists (or whenever neither
/// canonical store exists), falling back to `/nix/store` only when `/mantle/store`
/// is absent and `/nix/store` is present on the host.
fn select_adhoc_primary_prefix(configured_prefix: &str, mantle_exists: bool, nix_exists: bool) -> &str {
    if CanonicalStorePrefix::from_configured_root(configured_prefix) == Some(CanonicalStorePrefix::Mantle)
        && !mantle_exists
        && nix_exists
    {
        NIX_STORE_ROOT
    } else {
        configured_prefix
    }
}

/// Resolve ad-hoc nixpkgs package specifications (Tier 1 index -> Tier 2 canonical store +
/// `user-store` live scan -> Tier 3 live Hydra + unprivileged delta materialisation) for
/// `mantle shell -p` and `mantle run`.
pub(crate) fn resolve_adhoc_packages_and_materialize(
    raw_specs: &[String],
    explicit_bin: Option<&str>,
    ctx: &AdhocResolveContext<'_>,
) -> Result<AdhocMaterializedResult, RunError> {
    let mut parsed_specs = Vec::with_capacity(raw_specs.len());
    for raw in raw_specs {
        let mut spec = crate::nixpkgs_adhoc::parse_package_spec(raw)?;
        if raw_specs.len() == 1
            && let Some(bin) = explicit_bin
        {
            spec.binary = Some(bin.to_string());
        }
        parsed_specs.push(spec);
    }

    let system = current_host_system();
    let primary_prefix = select_adhoc_primary_prefix(
        ctx.store_prefix,
        Path::new(MANTLE_STORE_ROOT).is_dir(),
        Path::new(NIX_STORE_ROOT).is_dir(),
    );

    let mut effective_opts = crate::nixpkgs_adhoc::default_adhoc_resolve_options(primary_prefix, &system);
    let output_dir_str = ctx.output_dir.to_string_lossy().into_owned();
    let can_fallback_output_dir = ctx.output_dir.is_absolute()
        && ctx.output_dir.is_dir()
        && output_dir_str.trim_end_matches('/') != primary_prefix.trim_end_matches('/');

    let mut resolved = if !Path::new(primary_prefix).is_dir() && can_fallback_output_dir {
        effective_opts = crate::nixpkgs_adhoc::default_adhoc_resolve_options(&output_dir_str, &system);
        crate::nixpkgs_adhoc::resolve_adhoc_packages(&parsed_specs, &effective_opts)?
    } else {
        match crate::nixpkgs_adhoc::resolve_adhoc_packages(&parsed_specs, &effective_opts) {
            Ok(pkgs) => pkgs,
            Err(primary_err) if can_fallback_output_dir => {
                let fallback_opts = crate::nixpkgs_adhoc::default_adhoc_resolve_options(&output_dir_str, &system);
                match crate::nixpkgs_adhoc::resolve_adhoc_packages(&parsed_specs, &fallback_opts) {
                    Ok(pkgs) => {
                        effective_opts = fallback_opts;
                        pkgs
                    }
                    Err(_) => return Err(primary_err),
                }
            }
            Err(err) => return Err(err),
        }
    };

    if ctx.is_unsigned_trusted {
        effective_opts.trusted_public_keys.clear();
    }

    let missing = crate::nixpkgs_adhoc::collect_missing_store_paths(&resolved);
    let report = if !missing.is_empty() && effective_opts.offline {
        let any_overlay = resolved.iter().any(|p| p.needs_overlay);
        let target_dir = if any_overlay {
            effective_opts.user_store_dir.clone()
        } else {
            PathBuf::from(&effective_opts.store_prefix)
        };
        crate::nixpkgs_adhoc::AdhocMaterializeReport {
            newly_materialized: Vec::new(),
            skipped_already_present: resolved.iter().filter(|p| p.materialized).count(),
            unresolved: missing,
            used_user_store_overlay: any_overlay,
            target_dir,
        }
    } else {
        let mat_report = crate::nixpkgs_adhoc::materialize_adhoc_packages_sync(&mut resolved, &effective_opts)?;
        if ctx.is_verbose || !mat_report.newly_materialized.is_empty() {
            eprintln!(
                "mantle: materialised {} ad-hoc store path(s) into {}{}",
                mat_report.newly_materialized.len(),
                mat_report.target_dir.display(),
                if mat_report.used_user_store_overlay {
                    " (user-store overlay)"
                } else {
                    ""
                },
            );
        }
        mat_report
    };

    Ok(AdhocMaterializedResult {
        pkgs: resolved,
        store_prefix: effective_opts.store_prefix,
        user_store_dir: effective_opts.user_store_dir,
        report,
    })
}

/// Resolve the [`ShellSidecar`] for `mantle direnv export` on a cache miss using the exact
/// same bridged / worktree / CAS / remote-eval / native `crunch.ncl` resolution chain as
/// `mantle shell`.
pub(crate) fn compute_bridged_or_project_sidecar_for_direnv(
    request: &DirenvResolveRequest<'_>,
) -> Result<ShellSidecar, RunError> {
    let shell_req = ShellCommandRequest {
        name: request.selector,
        packages: &[],
        import_paths: &[],
        jobs: None,
        signing_key: None,
        is_unsigned_trusted: false,
        command_argv: &[],
        run_script: None,
        with_paths: &[],
        hook_execution: HookExecutionMode::from(true),
        strict_hooks: StrictHookMode::from(false),
        ignore_environment: false,
        keep_env: &[],
        print_env: None,
        direnv_hook: false,
        direnv_install: None,
        profile: None,
        from_flake_lock: request.from_flake_lock,
        from_nix_dev_env: None,
        from_foreign_drv: None,
        from_devenv: request.from_devenv,
        auto_discover: false,
        write_flake_lock: None,
        emit_crunch_ncl: false,
        output_dir: request.output_dir,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        backend: request.backend,
        is_verbose: request.is_verbose,
        source_admission: request.source_admission,
    };

    if request.from_flake_lock.is_none()
        && request.from_devenv.is_none()
        && request.selector.is_none()
        && let Some(sidecar) = crate::declarative_devshell::try_resolve_declarative_devshell(request.project_dir)?
    {
        return Ok(sidecar);
    }

    if let Some((mut lock, overlay)) = resolve_optional_bridged_devshell_in_dir(request.project_dir, &shell_req)? {
        let (user_store_dir, effective_prefix) = match overlay {
            Some((dir, prefix)) => (dir, prefix),
            None => (crate::nixpkgs_adhoc::default_user_store_dir(), request.store_prefix.to_string()),
        };
        rewrite_path_entries_for_host_export(&mut lock.sidecar.path_entries, &effective_prefix, &user_store_dir);
        return Ok(lock.sidecar);
    }

    let out_path = build_shell_target_in_dir(request.project_dir, BuildShellTargetRequest {
        name: request.selector,
        import_paths: &[],
        jobs: None,
        signing_key: None,
        is_unsigned_trusted: false,
        output_dir: request.output_dir,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        backend: request.backend,
        is_verbose: request.is_verbose,
        source_admission: request.source_admission,
    })?;
    let mut sidecar = load_shell_sidecar(&out_path)?;
    rewrite_path_entries_for_host_export(
        &mut sidecar.path_entries,
        request.store_prefix,
        &crate::nixpkgs_adhoc::default_user_store_dir(),
    );
    Ok(sidecar)
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || usize::try_from(meta.len()).unwrap_or(usize::MAX) > max_bytes {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn extract_relative_nix_refs(source: &str, base_dir: &Path, canon_root: &Path) -> Vec<(String, PathBuf)> {
    const MAX_REFS_PER_FILE: usize = 16;
    let cleaned = crunch_shell::flake_static_project::strip_comments_and_multiline_strings(source);
    let bytes = cleaned.as_bytes();
    let mut found = Vec::new();
    let mut idx = 0usize;
    while found.len() < MAX_REFS_PER_FILE && idx + 2 < bytes.len() {
        let is_dot_slash = bytes[idx] == b'.' && bytes[idx + 1] == b'/';
        let is_dotdot_slash =
            idx + 3 < bytes.len() && bytes[idx] == b'.' && bytes[idx + 1] == b'.' && bytes[idx + 2] == b'/';
        if !is_dot_slash && !is_dotdot_slash {
            idx += 1;
            continue;
        }
        if idx > 0 && (bytes[idx - 1].is_ascii_alphanumeric() || matches!(bytes[idx - 1], b'_' | b'-' | b'/' | b'.')) {
            idx += 1;
            continue;
        }
        let mut end = idx + if is_dotdot_slash { 3 } else { 2 };
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.' | b'/'))
        {
            end += 1;
        }
        let raw_rel = &cleaned[idx..end];
        idx = end;
        let candidate = base_dir.join(raw_rel);
        let resolved_candidate = if raw_rel.ends_with(".nix") || raw_rel.ends_with("devshell.toml") {
            candidate
        } else if candidate.is_dir() && candidate.join("default.nix").is_file() {
            candidate.join("default.nix")
        } else {
            continue;
        };
        let Ok(canon) = std::fs::canonicalize(&resolved_candidate) else {
            continue;
        };
        // Fail-closed sandbox check: resolved canonical path must remain inside project_dir.
        if !canon.starts_with(canon_root) || !canon.is_file() {
            continue;
        }
        if let Ok(rel_to_root) = canon.strip_prefix(canon_root) {
            let label = rel_to_root.to_string_lossy().into_owned();
            if !found.iter().any(|(existing, _)| existing == &label) {
                found.push((label, canon));
            }
        }
    }
    found
}

fn try_static_flake_project_migration(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
) -> Result<Option<crate::flake_devshell_bridge::FlakeDevShellLock>, RunError> {
    const MAX_NIX_FILE_BYTES: usize = 512 * 1024;
    const MAX_AUX_DISCOVERY: usize = 16;
    let flake_path = project_dir.join("flake.nix");
    let devenv_path = project_dir.join("devenv.nix");
    if !flake_path.is_file() && !devenv_path.is_file() {
        return Ok(None);
    }

    let flake_nix = read_bounded_utf8(&flake_path, MAX_NIX_FILE_BYTES);
    let aux_candidates = [
        "nix/devShell.nix",
        "nix/shell.nix",
        "shell.nix",
        "devenv.nix",
        "devshell.toml",
        "nix/default.nix",
        "flake-module.nix",
    ];
    let mut aux_owned: Vec<(String, PathBuf, String)> = Vec::new();
    let mut seen_labels: BTreeSet<String> = BTreeSet::new();
    let canon_root = std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());

    for rel in aux_candidates {
        if aux_owned.len() >= MAX_AUX_DISCOVERY {
            break;
        }
        let path = project_dir.join(rel);
        if let Some(body) = read_bounded_utf8(&path, MAX_NIX_FILE_BYTES) {
            seen_labels.insert(rel.to_string());
            aux_owned.push((rel.to_string(), path, body));
        }
    }

    // Bounded 2-hop discovery of relative `./...nix` / `../...nix` / `./devshell.toml` modules
    // referenced from `flake.nix`, loaded `aux_candidates`, and their first-hop imported modules.
    let mut hop_sources: Vec<(PathBuf, String)> = Vec::new();
    if let Some(ref src) = flake_nix {
        hop_sources.push((canon_root.clone(), src.clone()));
    }
    for (_, path, body) in &aux_owned {
        let parent = path.parent().unwrap_or(&canon_root).to_path_buf();
        hop_sources.push((parent, body.clone()));
    }
    for _hop in 0..2 {
        let mut next_hop: Vec<(PathBuf, String)> = Vec::new();
        for (base_dir, src) in &hop_sources {
            for (label, abs_path) in extract_relative_nix_refs(src, base_dir, &canon_root) {
                if aux_owned.len() >= MAX_AUX_DISCOVERY {
                    break;
                }
                if seen_labels.contains(&label) {
                    continue;
                }
                if let Some(body) = read_bounded_utf8(&abs_path, MAX_NIX_FILE_BYTES) {
                    let parent = abs_path.parent().unwrap_or(&canon_root).to_path_buf();
                    seen_labels.insert(label.clone());
                    next_hop.push((parent, body.clone()));
                    aux_owned.push((label, abs_path, body));
                }
            }
        }
        if next_hop.is_empty() || aux_owned.len() >= MAX_AUX_DISCOVERY {
            break;
        }
        hop_sources = next_hop;
    }

    let aux_refs: Vec<(&str, &str)> = aux_owned.iter().map(|(k, _, v)| (k.as_str(), v.as_str())).collect();

    let lock_path = project_dir.join("flake.lock");
    let flake_lock_json = read_bounded_utf8(&lock_path, MAX_NIX_FILE_BYTES);
    let flake_lock_blake3 = flake_lock_json.as_ref().map(|raw| blake3::hash(raw.as_bytes()).to_hex().to_string());

    let raw_sel = name.unwrap_or("default").trim();
    let selector = raw_sel.strip_prefix(".#").unwrap_or(raw_sel);
    let selector = if selector.is_empty() { "default" } else { selector };

    let witness = crunch_shell::flake_static_project::analyze_static_flake_project(
        flake_nix.as_deref(),
        &aux_refs,
        flake_lock_json.as_deref(),
        selector,
    )
    .map_err(|err| RunError::Eval(format!("static flake migration failed: {err}")))?;

    let kind = witness.kind();
    if !kind.is_environment() {
        // No devShell / devenv body yielded a real tool: never emit a hollow lock claiming
        // success. Let the remaining resolver chain decide (or fail).
        return Ok(None);
    }

    let mut resolution = resolve_static_tools_offline(witness.tools(), system);
    let resolved_count = witness.tools().len().saturating_sub(resolution.unresolved.len());
    if resolution.store_paths.is_empty() || resolved_count * 2 < witness.tools().len() {
        return Err(RunError::Eval(format!(
            "static flake migration resolved {resolved_count}/{} tools (<50% threshold; kind={}, unresolved: {}); \
             populate the offline nix-index (`mantle nix-index sync`) or realise the tools locally",
            witness.tools().len(),
            kind.as_str(),
            bounded_csv(&resolution.unresolved, 512),
        )));
    }
    // `mkShell` always puts stdenv's coreutils on PATH; pin it too for parity, together with its
    // on-disk reference closure, so the generated devShell builder can run `mkdir` inside the
    // PATH-less build sandbox (which mounts declared inputs only).
    if let Some((closure, bin)) = resolve_builder_coreutils_closure(system) {
        for dir in closure {
            if !resolution.store_paths.contains(&dir) {
                resolution.store_paths.push(dir);
            }
        }
        resolution.store_paths.sort();
        if !resolution.bin_dirs.contains(&bin) {
            resolution.bin_dirs.push(bin);
        }
    }

    let mut env = witness.env_vars().clone();
    env.insert("MANTLE_STATIC_TOOLS".to_string(), bounded_csv(witness.tools(), 1024));
    env.insert(
        "MANTLE_STATIC_RESOLVED".to_string(),
        (witness.tools().len() - resolution.unresolved.len()).to_string(),
    );
    if !resolution.unresolved.is_empty() {
        env.insert("MANTLE_STATIC_UNRESOLVED".to_string(), bounded_csv(&resolution.unresolved, 1024));
    }

    Ok(Some(crate::flake_devshell_bridge::FlakeDevShellLock {
        schema: crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: witness.selector().to_string(),
        system: system.to_string(),
        flake_lock_blake3,
        drv_path: None,
        store_paths: resolution.store_paths.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        sidecar: ShellSidecar {
            version: 1,
            env,
            path_entries: resolution.bin_dirs,
            hook: witness.hook().map(str::to_string),
        },
    }))
}

fn bounded_csv(items: &[String], max_chars: usize) -> String {
    items.join(",").chars().take(max_chars).collect()
}

/// Resolve a local coreutils for the generated devShell builder and its complete on-disk
/// reference closure, scanning file contents for store references in-process (no Nix daemon, no
/// subprocess). A statically linked `coreutils-static` is preferred because the build sandbox
/// mounts inputs under the active store prefix, where a dynamic binary's absolute
/// `/nix/store/...` ELF interpreter does not exist; dynamic `coreutils` (+ closure) is the
/// fallback for `/nix/store`-prefixed builds. Returns `(closure_store_dirs, <coreutils>/bin)`;
/// `None` when no coreutils resolves or its closure is incomplete / exceeds the bound.
fn resolve_builder_coreutils_closure(system: &str) -> Option<(Vec<PathBuf>, PathBuf)> {
    const MAX_BUILDER_CLOSURE_PATHS: usize = 64;
    for attr in ["coreutils-static", "coreutils"] {
        let resolved = resolve_static_tools_offline(&[attr.to_string()], system);
        let Some(root) = resolved.store_paths.first().cloned() else {
            continue;
        };
        if !root.join("bin").join("mkdir").is_file() {
            continue;
        }
        let mut closure: BTreeSet<PathBuf> = BTreeSet::from([root.clone()]);
        let mut queue: std::collections::VecDeque<PathBuf> = std::collections::VecDeque::from([root.clone()]);
        let mut complete = true;
        while let Some(current) = queue.pop_front() {
            let Ok(references) = crate::compat_shims::scan_local_store_references(&current) else {
                complete = false;
                break;
            };
            for reference in references {
                let path = PathBuf::from(reference);
                if !path.exists() || closure.contains(&path) {
                    continue;
                }
                if closure.len() >= MAX_BUILDER_CLOSURE_PATHS {
                    complete = false;
                    break;
                }
                closure.insert(path.clone());
                queue.push_back(path);
            }
            if !complete {
                break;
            }
        }
        if complete {
            return Some((closure.into_iter().collect(), root.join("bin")));
        }
    }
    None
}

/// Offline, in-process resolution of statically extracted tool attributes to real store paths.
struct StaticToolResolution {
    /// Deduplicated, sorted existing store directories.
    store_paths: Vec<PathBuf>,
    /// Existing `<store_path>/bin` directories, in tool order.
    bin_dirs: Vec<PathBuf>,
    /// Tools that resolved to no local store path.
    unresolved: Vec<String>,
}

/// Local store roots scanned for static tool resolution: `/mantle/store`, the unprivileged
/// Mantle user store, and `/nix/store` (existing directories only).
fn static_resolution_store_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for root in [
        PathBuf::from(MANTLE_STORE_ROOT),
        crate::nixpkgs_adhoc::default_user_store_dir(),
        PathBuf::from(NIX_STORE_ROOT),
    ] {
        if root.is_dir() && !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// Numeric version segments of a store `<name>-<version>` package part, for best-candidate
/// selection.
fn store_version_key(pkg_part: &str, name: &str) -> Vec<u64> {
    pkg_part
        .get(name.len()..)
        .unwrap_or("")
        .split(|c: char| !c.is_ascii_digit())
        .filter(|seg| !seg.is_empty())
        .map(|seg| seg.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Whether a store package part names `tool` itself (`tool` or `tool-<digit>...`) and is not a
/// non-runtime split output.
fn store_pkg_part_matches(pkg_part: &str, tool: &str) -> bool {
    const NON_RUNTIME_OUTPUTS: &[&str] = &["-dev", "-doc", "-man", "-info", "-debug", "-devdoc", "-lib", "-static"];
    if NON_RUNTIME_OUTPUTS.iter().any(|suffix| pkg_part.ends_with(suffix)) {
        return false;
    }
    if pkg_part == tool {
        return true;
    }
    pkg_part
        .strip_prefix(tool)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
}

/// First existing `<root>/<basename>` with a `bin/` directory.
fn existing_store_dir_with_bin(roots: &[PathBuf], store_path: &str) -> Option<PathBuf> {
    let basename = Path::new(store_path).file_name()?;
    crate::nixpkgs_adhoc::split_store_basename(basename.to_str()?)?;
    roots.iter().map(|root| root.join(basename)).find(|candidate| candidate.join("bin").is_dir())
}

/// Resolve tools with zero Nix subprocesses: the offline nix-index (attribute, then binary
/// name) first, then a name-filtered scan of local store roots.
fn resolve_static_tools_offline(tools: &[String], system: &str) -> StaticToolResolution {
    let roots = static_resolution_store_roots();
    let midx = crate::nix_index_db::default_nix_index_path(system)
        .filter(|path| path.is_file())
        .and_then(|path| crate::nix_index_midx::MidxIndex::open_or_build(&path).ok());

    let mut by_tool: BTreeMap<String, PathBuf> = BTreeMap::new();
    if let Some(index) = midx.as_ref() {
        for tool in tools {
            let mut candidates = index.lookup_attr(tool);
            if candidates.is_empty() {
                candidates = index.lookup_binary(tool);
            }
            let tool_active = crate::ux_packages::active_profile_store_dir_for_binary(tool);
            let mut active_by_bin: BTreeMap<&str, Option<PathBuf>> = BTreeMap::new();
            for m in &candidates {
                active_by_bin
                    .entry(m.binary.as_str())
                    .or_insert_with(|| crate::ux_packages::active_profile_store_dir_for_binary(&m.binary));
            }
            let best = candidates
                .iter()
                .filter_map(|m| {
                    let dir = existing_store_dir_with_bin(&roots, m.store_path.as_deref()?)?;
                    let is_active = active_by_bin
                        .get(m.binary.as_str())
                        .and_then(Option::as_ref)
                        .or(tool_active.as_ref())
                        .is_some_and(|act| act == &dir);
                    Some((dir, is_active))
                })
                .max_by_key(|(dir, is_active)| {
                    let base = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    let pkg_part = crate::nixpkgs_adhoc::split_store_basename(base).unwrap_or("");
                    (store_pkg_part_matches(pkg_part, tool), *is_active, store_version_key(pkg_part, tool))
                })
                .map(|(dir, _)| dir);
            if let Some(dir) = best {
                by_tool.insert(tool.clone(), dir);
            }
        }
    }

    let pending: BTreeSet<&str> =
        tools.iter().map(String::as_str).filter(|tool| !by_tool.contains_key(*tool)).collect();
    if !pending.is_empty() {
        let active_by_tool: BTreeMap<&str, PathBuf> = pending
            .iter()
            .filter_map(|&tool| crate::ux_packages::active_profile_store_dir_for_binary(tool).map(|p| (tool, p)))
            .collect();
        let mut best: BTreeMap<&str, ((bool, Vec<u64>), PathBuf)> = BTreeMap::new();
        for root in &roots {
            let Ok(read_dir) = std::fs::read_dir(root) else {
                continue;
            };
            for entry in read_dir.flatten() {
                let file_name = entry.file_name();
                let Some(basename) = file_name.to_str() else {
                    continue;
                };
                let Some(pkg_part) = crate::nixpkgs_adhoc::split_store_basename(basename) else {
                    continue;
                };
                let name_end = pkg_part
                    .match_indices('-')
                    .find(|(idx, _)| pkg_part.as_bytes().get(idx + 1).is_some_and(u8::is_ascii_digit))
                    .map_or(pkg_part.len(), |(idx, _)| idx);
                let Some(&tool) = pending.get(&pkg_part[..name_end]) else {
                    continue;
                };
                if !store_pkg_part_matches(pkg_part, tool) {
                    continue;
                }
                let dir = entry.path();
                if !dir.join("bin").is_dir() {
                    continue;
                }
                let is_active = active_by_tool.get(tool).is_some_and(|act| act == &dir);
                let key = (is_active, store_version_key(pkg_part, tool));
                if best.get(tool).is_none_or(|(current, _)| key > *current) {
                    best.insert(tool, (key, dir));
                }
            }
        }
        for (tool, (_, dir)) in best {
            by_tool.insert(tool.to_string(), dir);
        }
    }

    let mut store_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut bin_dirs: Vec<PathBuf> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();
    for tool in tools {
        match by_tool.get(tool) {
            Some(dir) => {
                let bin = dir.join("bin");
                if !bin_dirs.contains(&bin) {
                    bin_dirs.push(bin);
                }
                store_paths.insert(dir.clone());
            }
            None => unresolved.push(tool.clone()),
        }
    }
    StaticToolResolution {
        store_paths: store_paths.into_iter().collect(),
        bin_dirs,
        unresolved,
    }
}

/// A cached lock minted by the pre-resolution static migrator: `MANTLE_MIGRATED_STATIC=1` with no
/// pinned store paths. Such hollow locks claim success without resolving a single tool, so they
/// are never served from local lock files or the DevShell CAS.
fn is_hollow_static_lock(lock: &crate::flake_devshell_bridge::FlakeDevShellLock) -> bool {
    lock.store_paths.is_empty() && lock.sidecar.env.get("MANTLE_MIGRATED_STATIC").is_some_and(|v| v == "1")
}

/// Evaluate the project's locked flake (or `shell.nix`) devShell in-process via snix-eval (exact
/// `.drv` closure, `$stdenv/setup` parity, `flake.lock` pinning). Returns `None` when disabled
/// (`MANTLE_NO_SNIX_EVAL=1`, no `flake.nix` or `shell.nix`) or when evaluation fails, so callers
/// fall back.
fn try_snix_eval_devshell(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
    is_verbose: bool,
) -> Option<crate::flake_devshell_bridge::FlakeDevShellLock> {
    if !crate::snix_eval_bridge::snix_eval_enabled(project_dir) {
        return None;
    }
    match crate::snix_eval_bridge::eval_devshell_via_snix(project_dir, name, system, true) {
        Ok(lock) => {
            if is_verbose {
                eprintln!(
                    "mantle: devShell '{}' evaluated in-process via snix-eval ({} store path(s))",
                    lock.name,
                    lock.store_paths.len(),
                );
            }
            Some(lock)
        }
        Err(err) => {
            if is_verbose {
                eprintln!("mantle: snix-eval devShell resolver skipped: {err}");
            }
            None
        }
    }
}

fn lookup_devshell_cas_for_selector(
    cwd: &Path,
    shell_name: &str,
    system: &str,
    cas_opts: &crate::devshell_realise::DevShellCasOptions,
    is_verbose: bool,
) -> Result<Option<crate::flake_devshell_bridge::FlakeDevShellLock>, RunError> {
    if let Some(cached) = crate::devshell_realise::lookup_devshell_cas(cwd, shell_name, system, cas_opts)? {
        if is_verbose {
            eprintln!("mantle: devShell '{}' resolved from content-addressed CAS", cached.name);
        }
        return Ok(Some(cached));
    }
    if shell_name != crate::devenv_bridge::DEVENV_DEVSHELL_NAME
        && (cwd.join("devenv.nix").is_file() || cwd.join("devenv.yaml").is_file())
        && let Some(cached) = crate::devshell_realise::lookup_devshell_cas(
            cwd,
            crate::devenv_bridge::DEVENV_DEVSHELL_NAME,
            system,
            cas_opts,
        )?
    {
        if is_verbose {
            eprintln!("mantle: devenv devShell resolved from content-addressed CAS");
        }
        return Ok(Some(cached));
    }
    Ok(None)
}

/// Resolve a project's `flake.nix` / `devenv.nix` devShell lock for `mantle migrate-flake`
/// using the full zero-Nix resolution chain (local lock / devenv bridge -> DevShell CAS ->
/// in-process snix-eval of the locked flake -> pure-Rust static flake project AST analysis ->
/// git worktree inheritance -> `iets` cold eval).
pub(crate) fn resolve_project_devshell_lock_for_migration(
    project_dir: &Path,
    name: Option<&str>,
    force: bool,
    is_verbose: bool,
) -> Result<crate::flake_devshell_bridge::FlakeDevShellLock, RunError> {
    let mut cas_opts = crate::devshell_realise::default_cas_options();
    cas_opts.verbose = is_verbose;
    resolve_project_devshell_lock_for_migration_with_cas(project_dir, name, force, &cas_opts, is_verbose)
}

fn resolve_project_devshell_lock_for_migration_with_cas(
    project_dir: &Path,
    name: Option<&str>,
    force: bool,
    cas_opts: &crate::devshell_realise::DevShellCasOptions,
    is_verbose: bool,
) -> Result<crate::flake_devshell_bridge::FlakeDevShellLock, RunError> {
    let system = current_host_system();
    if !force
        && let Some(local_lock) =
            crate::devenv_bridge::try_fallback_devshell_without_crunch_ncl(project_dir, name, &system)?
        && !is_hollow_static_lock(&local_lock)
    {
        best_effort_store_devshell_cas(project_dir, &local_lock, &system, is_verbose);
        return Ok(local_lock);
    }
    if !force
        && let Ok(shell_name) = crate::snix_eval_bridge::snix_devshell_name(name, &system)
        && let Some(cached) = lookup_devshell_cas_for_selector(project_dir, shell_name, &system, cas_opts, is_verbose)?
        && !is_hollow_static_lock(&cached)
    {
        return Ok(cached);
    }
    if let Some(snix_lock) = try_snix_eval_devshell(project_dir, name, &system, is_verbose) {
        best_effort_store_devshell_cas(project_dir, &snix_lock, &system, is_verbose);
        return Ok(snix_lock);
    }
    if let Some(static_lock) = try_static_flake_project_migration(project_dir, name, &system)? {
        best_effort_store_devshell_cas(project_dir, &static_lock, &system, is_verbose);
        return Ok(static_lock);
    }
    if !force
        && let Some((accelerated_lock, should_populate_cas)) =
            try_accelerate_bridged_devshell_inner(project_dir, name, &system, is_verbose, false)?
        && !is_hollow_static_lock(&accelerated_lock)
    {
        if should_populate_cas {
            best_effort_store_devshell_cas(project_dir, &accelerated_lock, &system, is_verbose);
        }
        return Ok(accelerated_lock);
    }
    Err(RunError::Eval(format!(
        "could not resolve a flake.nix, devenv.nix, or devShell lock in '{}' for migration",
        project_dir.display()
    )))
}

/// Fast ambient host environment snapshot (no observation overhead) for `direnv export`.
pub(crate) fn snapshot_host_env_fast() -> HostEnv {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let shell = resolve_host_shell(&env);
    HostEnv { env, shell }
}

/// Read the sidecar from a built shell output (or bridged Nix flake / devenv devShell),
/// snapshot the host env, optionally pin `--profile`, print `--print-env`,
/// or compute the activation plan and exec into the result.
pub(crate) fn cmd_shell(request: ShellCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.store_prefix.is_empty());
    debug_assert!(request.store_prefix.starts_with('/'));
    if request.direnv_hook {
        print!("{}", render_direnv_stdlib());
        return Ok(());
    }
    if let Some(maybe_install_path) = request.direnv_install {
        let target_path = resolve_direnv_install_path(maybe_install_path)?;
        install_direnv_stdlib(&target_path)?;
        println!("installed mantle direnv stdlib to {}", target_path.display());
        return Ok(());
    }
    if matches!(request.command_argv.first(), Some(first) if first.is_empty()) {
        return Err(RunError::Internal("--command requires a non-empty program name".into()));
    }

    let print_env_fmt = match request.print_env {
        Some(raw) => Some(raw.parse::<PrintEnvFormat>().map_err(|e| RunError::Internal(format!("--print-env: {e}")))?),
        None => None,
    };

    let (sidecar, output_str, physical_target, mut tracked_store_paths, overlay_exec) = if !request.packages.is_empty()
    {
        let adhoc = resolve_adhoc_packages_and_materialize(request.packages, None, &AdhocResolveContext {
            store_prefix: request.store_prefix,
            output_dir: request.output_dir,
            is_unsigned_trusted: request.is_unsigned_trusted,
            is_verbose: request.is_verbose,
        })?;
        let sidecar = crate::nixpkgs_adhoc::build_adhoc_shell_sidecar(&adhoc.pkgs);
        let store_paths: Vec<String> =
            adhoc.pkgs.iter().map(|pkg| pkg.store_path.to_string_lossy().into_owned()).collect();
        let primary = store_paths
            .first()
            .cloned()
            .unwrap_or_else(|| format!("{}/adhoc-shell", adhoc.store_prefix.trim_end_matches('/')));
        let target = PathBuf::from(&primary);
        let overlay = if adhoc.report.used_user_store_overlay || adhoc.pkgs.iter().any(|p| p.needs_overlay) {
            let user_store =
                adhoc.pkgs.iter().find_map(|p| p.overlay_store_dir.clone()).unwrap_or(adhoc.user_store_dir);
            Some((user_store, adhoc.store_prefix))
        } else {
            None
        };
        (sidecar, primary, target, store_paths, overlay)
    } else if let Some((lock, bridged_overlay)) = resolve_optional_bridged_devshell(&request)? {
        if let Some(lock_dir) = request.write_flake_lock {
            let written = crate::flake_devshell_bridge::write_devshell_lock(lock_dir, &lock)?;
            eprintln!("wrote flake devShell lock: {}", written.display());
        }
        if request.emit_crunch_ncl {
            print!("{}", crate::flake_devshell_bridge::render_crunch_devshell_ncl(&lock));
            return Ok(());
        }
        let primary = lock
            .store_paths
            .first()
            .cloned()
            .unwrap_or_else(|| format!("{}/flake-devshell-{}", request.store_prefix, lock.name));
        let target = PathBuf::from(&primary);
        (lock.sidecar, primary, target, lock.store_paths, bridged_overlay)
    } else {
        let out_path = build_shell_target(BuildShellTargetRequest {
            name: request.name,
            import_paths: request.import_paths,
            jobs: request.jobs,
            signing_key: request.signing_key,
            is_unsigned_trusted: request.is_unsigned_trusted,
            output_dir: request.output_dir,
            state_dir: request.state_dir,
            store_prefix: request.store_prefix,
            backend: request.backend,
            is_verbose: request.is_verbose,
            source_admission: request.source_admission,
        })?;
        let output_str = out_path.to_string_lossy().into_owned();
        debug_assert!(!output_str.is_empty());
        let sidecar = load_shell_sidecar(&out_path)?;
        let mut store_paths = Vec::new();
        if let Some(base) = out_path.file_name().and_then(|n| n.to_str()) {
            store_paths.push(format!("{}/{}", request.store_prefix.trim_end_matches('/'), base));
        }
        (sidecar, output_str, out_path, store_paths, None)
    };

    for wp in request.with_paths {
        let s = wp.to_string_lossy();
        if s.starts_with(request.store_prefix) {
            tracked_store_paths.push(s.into_owned());
        }
    }

    if let Some(profile_path) = request.profile {
        pin_shell_profile(&request, profile_path, &physical_target, &tracked_store_paths)?;
    }

    let host_env = snapshot_host_env()?;
    let exec_mode = resolve_shell_exec_mode(request.command_argv, request.run_script);
    validate_with_paths(request.with_paths)?;

    let env_options = ShellEnvOptions {
        isolation: if request.ignore_environment {
            EnvIsolationMode::Pure {
                keep: request.keep_env.to_vec(),
            }
        } else {
            EnvIsolationMode::Impure
        },
    };
    let mut plan =
        compute_activation_with_options(&sidecar, &host_env, &output_str, request.with_paths, &exec_mode, &env_options)
            .map_err(|e| RunError::Internal(format!("activation: {e}")))?;
    debug_assert_eq!(
        matches!(&exec_mode, ExecMode::Interactive),
        matches!(&plan.exec_target, ExecTarget::Interactive { .. })
    );

    for warning in &plan.warnings {
        eprintln!("warning: {warning:?}");
    }

    if let Some(fmt) = print_env_fmt {
        let (user_store_dir, export_prefix) = match overlay_exec.as_ref() {
            Some((dir, prefix)) => (dir.clone(), prefix.as_str()),
            None => (crate::nixpkgs_adhoc::default_user_store_dir(), request.store_prefix),
        };
        rewrite_path_entries_for_host_export(&mut plan.path, export_prefix, &user_store_dir);
        let rendered = render_print_env(&plan, fmt, &tracked_store_paths)
            .map_err(|e| RunError::Internal(format!("rendering --print-env: {e}")))?;
        print!("{rendered}");
        return Ok(());
    }

    if let Some((ref user_store_dir, ref overlay_prefix)) = overlay_exec {
        if let Some(hook) = select_executable_hook(request.hook_execution, plan.hook.as_deref()) {
            exec_hook_in_overlay(hook, &plan, &host_env.shell, request.strict_hooks, user_store_dir, overlay_prefix)?;
        }
        return exec_plan_in_overlay(&plan, user_store_dir, overlay_prefix);
    }

    if let Some(hook) = select_executable_hook(request.hook_execution, plan.hook.as_deref()) {
        exec_hook(hook, &plan, &host_env.shell, request.strict_hooks)?;
    }

    exec_plan(&plan)
}

/// Rewrite store-prefixed PATH entries that are absent from the host store (e.g. `/nix/store`)
/// yet materialized in `user_store_dir` to their physical `<user_store_dir>/<basename>/...` path.
///
/// Used on host-shell export paths (`--print-env` and `direnv export`) where no unprivileged
/// `overlayfs` mount wraps the parent shell. Entries already present on the host store, non-store
/// directories, malformed `<32-nixbase32>-<name>` basenames, traversal attempts, symlinks inside
/// `user_store_dir`, and unmaterialized entries are left unchanged.
fn rewrite_path_entries_for_host_export(path_entries: &mut [PathBuf], store_prefix: &str, user_store_dir: &Path) {
    let Ok(canonical_user_store) = std::fs::canonicalize(user_store_dir) else {
        return;
    };
    if !canonical_user_store.is_dir() {
        return;
    }
    let normalized_configured = store_prefix.trim_end_matches('/');
    let prefixes = [normalized_configured, NIX_STORE_ROOT, MANTLE_STORE_ROOT];
    for entry in path_entries.iter_mut() {
        if entry.exists() {
            continue;
        }
        let Some(entry_str) = entry.to_str() else {
            continue;
        };
        for prefix in prefixes {
            if prefix.is_empty() || !prefix.starts_with('/') {
                continue;
            }
            let Some(rest) = entry_str.strip_prefix(prefix).and_then(|s| s.strip_prefix('/')) else {
                continue;
            };
            let trimmed_rest = rest.strip_suffix('/').unwrap_or(rest);
            if trimmed_rest.is_empty()
                || trimmed_rest.starts_with('.')
                || trimmed_rest.contains('\\')
                || trimmed_rest.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
            {
                continue;
            }
            let rel_path = Path::new(trimmed_rest);
            let mut components = rel_path.components();
            let Some(std::path::Component::Normal(store_entry_os)) = components.next() else {
                continue;
            };
            let Some(store_entry) = store_entry_os.to_str() else {
                continue;
            };
            if CanonicalStorePrefix::Nix.join_entry(store_entry).is_err() {
                continue;
            }
            if components.any(|c| !matches!(c, std::path::Component::Normal(_))) {
                continue;
            }
            let user_entry = user_store_dir.join(store_entry);
            let Ok(entry_meta) = std::fs::symlink_metadata(&user_entry) else {
                continue;
            };
            if !entry_meta.file_type().is_dir() {
                continue;
            }
            let candidate = user_store_dir.join(rel_path);
            let Ok(cand_meta) = std::fs::symlink_metadata(&candidate) else {
                continue;
            };
            if !cand_meta.file_type().is_dir() {
                continue;
            }
            let Ok(canonical_candidate) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            let expected_entry_root = canonical_user_store.join(store_entry);
            if !canonical_candidate.is_dir()
                || !canonical_candidate.starts_with(&canonical_user_store)
                || !canonical_candidate.starts_with(&expected_entry_root)
            {
                continue;
            }
            *entry = candidate;
            break;
        }
    }
}

fn resolve_direnv_install_path(raw_path: Option<&Path>) -> Result<PathBuf, RunError> {
    if let Some(explicit) = raw_path
        && !explicit.as_os_str().is_empty()
    {
        return Ok(explicit.to_path_buf());
    }
    if let Ok(xdg_config_home) = std::env::var("XDG_CONFIG_HOME")
        && !xdg_config_home.is_empty()
    {
        return Ok(PathBuf::from(xdg_config_home).join("direnv").join("lib").join("zz-mantle-direnv.sh"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(".config").join("direnv").join("lib").join("zz-mantle-direnv.sh"));
    }
    Err(RunError::Internal(
        "cannot determine default direnv stdlib path: neither XDG_CONFIG_HOME nor HOME is set; \
         pass an explicit path to --direnv-install <PATH>"
            .into(),
    ))
}

fn install_direnv_stdlib(target_path: &Path) -> Result<(), RunError> {
    use std::io::Write;

    let parent_dir = target_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent_dir)
        .map_err(|e| RunError::Internal(format!("creating direnv lib directory '{}': {e}", parent_dir.display())))?;

    let mut temp = tempfile::Builder::new()
        .prefix(".zz-mantle-direnv.tmp.")
        .suffix(".sh")
        .tempfile_in(parent_dir)
        .map_err(|e| RunError::Internal(format!("creating temp file in '{}': {e}", parent_dir.display())))?;

    temp.as_file_mut()
        .write_all(render_direnv_stdlib().as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|e| RunError::Internal(format!("writing direnv stdlib temp file: {e}")))?;

    temp.persist(target_path).map_err(|e| {
        RunError::Internal(format!("atomically installing direnv stdlib to '{}': {}", target_path.display(), e.error))
    })?;
    debug_assert!(target_path.is_file());
    Ok(())
}

type OptionalBridgedDevShell = Option<(crate::flake_devshell_bridge::FlakeDevShellLock, Option<(PathBuf, String)>)>;

fn resolve_optional_bridged_devshell(request: &ShellCommandRequest<'_>) -> Result<OptionalBridgedDevShell, RunError> {
    let cwd = crate::current_dir_or_error()?;
    resolve_optional_bridged_devshell_in_dir(&cwd, request)
}

fn resolve_optional_bridged_devshell_in_dir(
    cwd: &Path,
    request: &ShellCommandRequest<'_>,
) -> Result<OptionalBridgedDevShell, RunError> {
    let system = current_host_system();
    let resolved: Option<(crate::flake_devshell_bridge::FlakeDevShellLock, bool)> = if request.from_flake_lock.is_some()
        || request.from_nix_dev_env.is_some()
        || request.from_foreign_drv.is_some()
        || request.from_devenv.is_some()
    {
        Some((resolve_bridged_flake_devshell_in_dir(cwd, request)?, true))
    } else if request.auto_discover {
        match crate::devenv_bridge::auto_discover_devshell(cwd, request.name, &system) {
            Ok(crate::devenv_bridge::AutoDiscovery::FlakeLock { lock, .. })
            | Ok(crate::devenv_bridge::AutoDiscovery::Devenv { lock, .. }) => Some((lock, true)),
            Ok(crate::devenv_bridge::AutoDiscovery::CrunchNcl(_)) => None,
            Err(crate::devenv_bridge::DevenvBridgeError::NoDevShellFound { .. }) => {
                match try_accelerate_bridged_devshell(cwd, request.name, &system, request.is_verbose)? {
                    Some(accelerated) => Some(accelerated),
                    None => {
                        return Err(crate::devenv_bridge::auto_discover_devshell(cwd, request.name, &system)
                            .unwrap_err()
                            .into());
                    }
                }
            }
            Err(err) => return Err(err.into()),
        }
    } else {
        // Keep explicit `crunch.ncl` / `mantle-project.ncl` first so existing native Mantle repos
        // behave 100% unchanged; when absent in cwd, seamlessly fall back to cached locks, devenv,
        // worktree inheritance, DevShell CAS, local `iets` cold flake eval, or zero-touch remote eval.
        let has_native_project_in_cwd = cwd.join("crunch.ncl").is_file() || cwd.join("mantle-project.ncl").is_file();
        let is_explicit_ncl_file = request.name.is_some_and(|raw| raw.ends_with(".ncl") && Path::new(raw).is_file());
        if !has_native_project_in_cwd && !is_explicit_ncl_file {
            let fp_sidecar = crate::snix_eval_bridge::snix_devshell_name(request.name, &system)
                .ok()
                .map(|shell_name| cwd.join(".mantle/devshell-lock").join(format!("{shell_name}.fp.json")));
            if cwd.join("flake.nix").is_file()
                && fp_sidecar.as_ref().is_some_and(|p| p.is_file())
                && let Ok(Some(auto_lock)) = crate::nix_accel_cmd::ensure_cold_flake_devshell_autolock(
                    cwd,
                    request.name,
                    &system,
                    request.is_verbose,
                )
            {
                Some((auto_lock, true))
            } else if let Some(local_lock) =
                crate::devenv_bridge::try_fallback_devshell_without_crunch_ncl(cwd, request.name, &system)?
            {
                Some((local_lock, true))
            } else {
                try_accelerate_bridged_devshell(cwd, request.name, &system, request.is_verbose)?
            }
        } else {
            None
        }
    };

    let Some((lock, should_populate_cas)) = resolved else {
        return Ok(None);
    };
    if is_hollow_static_lock(&lock) {
        return Err(RunError::Eval(format!(
            "refusing hollow cached devShell lock '{}' (static migration pinned 0 store paths); re-run `mantle \
             migrate-flake --force` to resolve real store paths",
            lock.name
        )));
    }

    let overlay_info = best_effort_realise_and_pin_devshell(cwd, &lock, request.store_prefix, request.is_verbose);
    if should_populate_cas {
        best_effort_store_devshell_cas(cwd, &lock, &system, request.is_verbose);
    }

    Ok(Some((lock, overlay_info)))
}

fn try_accelerate_bridged_devshell(
    cwd: &Path,
    name: Option<&str>,
    system: &str,
    is_verbose: bool,
) -> Result<Option<(crate::flake_devshell_bridge::FlakeDevShellLock, bool)>, RunError> {
    try_accelerate_bridged_devshell_inner(cwd, name, system, is_verbose, true)
}

fn try_accelerate_bridged_devshell_inner(
    cwd: &Path,
    name: Option<&str>,
    system: &str,
    is_verbose: bool,
    allow_nix_autolock: bool,
) -> Result<Option<(crate::flake_devshell_bridge::FlakeDevShellLock, bool)>, RunError> {
    let Ok(shell_name) = crate::snix_eval_bridge::snix_devshell_name(name, system) else {
        return Ok(None);
    };

    // 1. #4 Pure-Rust git worktree DevShell inheritance.
    if let Some(inherited) = crate::devshell_realise::try_inherit_worktree_devshell(cwd, Some(shell_name), system)? {
        if is_verbose {
            eprintln!("mantle: inherited devShell '{}' from main git worktree", inherited.name);
        }
        return Ok(Some((inherited, true)));
    }

    // 2. #2 Content-Addressed DevShell Cache (local + HTTP/P2P).
    let mut cas_opts = crate::devshell_realise::default_cas_options();
    cas_opts.verbose = is_verbose;
    if let Some(cached) = lookup_devshell_cas_for_selector(cwd, shell_name, system, &cas_opts, is_verbose)? {
        return Ok(Some((cached, false)));
    }

    // 2.5. In-process pure-Rust snix-eval of the locked flake (before iets and remote SSH); the
    //      result populates the DevShell CAS. `migrate-flake` (no Nix autolock) already tried
    //      snix-eval up front, so it is not repeated there.
    if allow_nix_autolock && let Some(snix_lock) = try_snix_eval_devshell(cwd, name, system, is_verbose) {
        return Ok(Some((snix_lock, true)));
    }

    // 3. Local zero-Nix `iets` cold flake evaluation fallback (before remote SSH).
    if cwd.join("flake.nix").is_file()
        && crate::iets_bridge::resolve_iets_bin().is_some()
        && std::env::var_os("MANTLE_NO_IETS").is_none()
    {
        let grpc_url = std::env::var("MANTLE_IETS_GRPC_URL")
            .ok()
            .or_else(|| std::env::var("MANTLE_GRPC_STORE_URL").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        match crate::iets_bridge::eval_devshell_via_iets(cwd, name, system, grpc_url.as_deref()) {
            Ok(iets_lock) => {
                if is_verbose {
                    eprintln!(
                        "mantle: devShell '{}' evaluated locally via iets ({} store path(s))",
                        iets_lock.name,
                        iets_lock.store_paths.len(),
                    );
                }
                return Ok(Some((iets_lock, true)));
            }
            Err(err) => {
                if is_verbose {
                    eprintln!("mantle: iets cold flake eval fallback skipped: {err}");
                }
            }
        }
    }

    // 4. #2 Zero-touch remote eval fallback (only when MANTLE_REMOTE_EVAL_HOST is set & online).
    let has_remote_eval_surface = cwd.join("flake.nix").is_file()
        || cwd.join("flake.lock").is_file()
        || cwd.join("devenv.nix").is_file()
        || cwd.join("devenv.yaml").is_file();
    if has_remote_eval_surface
        && cas_opts.remote_eval_host.is_some()
        && !cas_opts.offline
        && let Some(remote_lock) = crate::devshell_realise::remote_eval_devshell(cwd, shell_name, system, &cas_opts)?
    {
        if is_verbose {
            eprintln!("mantle: devShell '{}' evaluated remotely and cached", remote_lock.name);
        }
        return Ok(Some((remote_lock, false)));
    }

    // 5. Verus-verified cold-flake auto-locking via upstream `nix print-dev-env --json` (zero manual
    //    `mantle devshell lock` step on fresh flake clones). Disabled in zero-Nix migration paths.
    if allow_nix_autolock
        && std::env::var("MANTLE_ZERO_NIX").as_deref() != Ok("1")
        && cwd.join("flake.nix").is_file()
        && let Ok(Some(auto_locked)) =
            crate::nix_accel_cmd::ensure_cold_flake_devshell_autolock(cwd, name, system, is_verbose)
    {
        return Ok(Some((auto_locked, true)));
    }

    Ok(None)
}

fn effective_lock_store_prefix<'a>(
    lock: &crate::flake_devshell_bridge::FlakeDevShellLock,
    configured_prefix: &'a str,
) -> &'a str {
    if !crate::devshell_realise::collect_lock_store_paths(lock, configured_prefix).is_empty() {
        return configured_prefix;
    }
    let normalized_configured = configured_prefix.trim_end_matches('/');
    for candidate in CanonicalStorePrefix::ALL {
        let root = candidate.root();
        if normalized_configured != root && !crate::devshell_realise::collect_lock_store_paths(lock, root).is_empty() {
            return root;
        }
    }
    configured_prefix
}

fn best_effort_realise_and_pin_devshell(
    cwd: &Path,
    lock: &crate::flake_devshell_bridge::FlakeDevShellLock,
    store_prefix: &str,
    is_verbose: bool,
) -> Option<(PathBuf, String)> {
    let effective_prefix = effective_lock_store_prefix(lock, store_prefix);
    let mut realise_opts = crate::devshell_realise::default_realise_options(effective_prefix);
    realise_opts.verbose = is_verbose;
    match crate::devshell_realise::ensure_devshell_store_paths_materialized(cwd, lock, &realise_opts) {
        Ok(report) => {
            if !report.newly_realised.is_empty() || (is_verbose && report.total_store_paths > 0) {
                eprintln!(
                    "mantle: devShell '{}' store paths: {} present, {} newly realised, {} unresolved{}",
                    lock.name,
                    report.already_present,
                    report.newly_realised.len(),
                    report.missing_unresolved.len(),
                    if report.used_user_store {
                        " (user-store overlay)"
                    } else {
                        ""
                    },
                );
            }
            if report.used_user_store {
                let user_store = report.user_store_dir.unwrap_or_else(crate::nixpkgs_adhoc::default_user_store_dir);
                Some((user_store, effective_prefix.to_string()))
            } else {
                None
            }
        }
        Err(err) => {
            if is_verbose {
                eprintln!("mantle: devShell auto-materialisation / GC pin warning: {err}");
            }
            None
        }
    }
}

fn best_effort_store_devshell_cas(
    cwd: &Path,
    lock: &crate::flake_devshell_bridge::FlakeDevShellLock,
    system: &str,
    is_verbose: bool,
) {
    let mut cas_opts = crate::devshell_realise::default_cas_options();
    cas_opts.verbose = is_verbose;
    if let Err(err) = crate::devshell_realise::store_devshell_cas(cwd, &lock.name, system, lock, &cas_opts)
        && is_verbose
    {
        eprintln!("mantle: devShell CAS cache store warning: {err}");
    }
}

pub(crate) fn current_host_system() -> String {
    let os = if cfg!(target_os = "macos") { "darwin" } else { "linux" };
    format!("{}-{os}", std::env::consts::ARCH)
}

fn resolve_bridged_flake_devshell_in_dir(
    cwd: &Path,
    request: &ShellCommandRequest<'_>,
) -> Result<crate::flake_devshell_bridge::FlakeDevShellLock, RunError> {
    let shell_name = request
        .name
        .map(|raw| raw.strip_prefix(".#").unwrap_or(raw))
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let system = current_host_system();
    let flake_lock_bytes = std::fs::read(cwd.join("flake.lock")).ok();

    if let Some(lock_path) = request.from_flake_lock {
        let resolved_path = if lock_path.is_absolute() {
            lock_path.to_path_buf()
        } else {
            cwd.join(lock_path)
        };
        return Ok(crate::flake_devshell_bridge::load_devshell_lock(&resolved_path)?);
    }
    if let Some(dev_env_path) = request.from_nix_dev_env {
        let resolved_path = if dev_env_path.is_absolute() {
            dev_env_path.to_path_buf()
        } else {
            cwd.join(dev_env_path)
        };
        let bytes = std::fs::read(&resolved_path)
            .map_err(|e| RunError::Internal(format!("reading {}: {e}", resolved_path.display())))?;
        return Ok(crate::flake_devshell_bridge::import_from_nix_print_dev_env_json(
            &bytes,
            shell_name,
            &system,
            flake_lock_bytes.as_deref(),
        )?);
    }
    if let Some(drv_path) = request.from_foreign_drv {
        let resolved_path = if drv_path.is_absolute() {
            drv_path.to_path_buf()
        } else {
            cwd.join(drv_path)
        };
        let bytes = std::fs::read(&resolved_path)
            .map_err(|e| RunError::Internal(format!("reading {}: {e}", resolved_path.display())))?;
        return Ok(crate::flake_devshell_bridge::import_from_foreign_drv_json(
            &bytes,
            shell_name,
            &system,
            flake_lock_bytes.as_deref(),
        )?);
    }
    if let Some(devenv_path) = request.from_devenv {
        let mut lock = crate::devenv_bridge::import_from_devenv_path(devenv_path, cwd, &system)?;
        if let Some(explicit_name) =
            request.name.map(|raw| raw.strip_prefix(".#").unwrap_or(raw)).filter(|s| !s.is_empty())
        {
            crate::flake_devshell_bridge::validate_devshell_name(explicit_name)?;
            lock.name = explicit_name.to_string();
        }
        return Ok(lock);
    }
    Err(RunError::Internal("no bridged flake or devenv devShell input specified".into()))
}

fn pin_shell_profile(
    request: &ShellCommandRequest<'_>,
    profile_path: &Path,
    physical_target: &Path,
    store_paths: &[String],
) -> Result<(), RunError> {
    if store_paths.is_empty() {
        return Err(RunError::Internal("--profile requires at least one store path to pin".into()));
    }
    let shell_name = request.name.unwrap_or("default").to_string();
    let rt = tokio::runtime::Runtime::new().map_err(|e| RunError::Internal(format!("tokio runtime: {e}")))?;
    rt.block_on(async {
        let _guard = crunch_store::StoreMutationGuard::try_acquire_for(request.state_dir, "shell-profile-pin")
            .map_err(|e| RunError::Build(format!("acquiring store lock for --profile: {e}")))?;
        let store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: request.backend,
            state_dir: request.state_dir.to_path_buf(),
            output_dir: request.output_dir.to_path_buf(),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: request.store_prefix.to_string(),
            base_state_dirs: Vec::new(),
            source_admission: request.source_admission.cloned(),
        })
        .await
        .map_err(|e| RunError::Build(format!("opening store for --profile: {e}")))?;
        let pin_req = crate::shell_profile_pin::ShellProfilePinRequest {
            profile_path: profile_path.to_path_buf(),
            shell_name,
            store_paths: store_paths.to_vec(),
            physical_target: physical_target.to_path_buf(),
        };
        let report = crate::shell_profile_pin::pin_devshell_profile(&store, &pin_req).await?;
        if request.is_verbose {
            eprintln!(
                "pinned devShell profile {} ({} root(s), {} released)",
                report.profile_path.display(),
                report.pinned_store_paths.len(),
                report.released_store_paths.len(),
            );
        }
        Ok(())
    })
}

fn select_executable_hook(hook_execution: HookExecutionMode, hook: Option<&str>) -> Option<&str> {
    let selected = if hook_execution.should_execute {
        hook.filter(|script| !script.is_empty())
    } else {
        None
    };
    if let Some(script) = selected {
        debug_assert!(!script.is_empty());
    }
    selected
}

fn load_shell_sidecar(out_path: &Path) -> Result<ShellSidecar, RunError> {
    debug_assert!(!out_path.as_os_str().is_empty());
    let sidecar_path = out_path.join(SIDECAR_FILENAME);
    debug_assert!(sidecar_path.starts_with(out_path));
    debug_assert!(sidecar_path.file_name().is_some());

    let effects =
        crate::build_observation::plan(mantle_application_contract::realization::RealizationEffect::Activation)?;
    let sidecar = std::fs::read_to_string(&sidecar_path)
        .map_err(|error| {
            RunError::Internal(format!(
                "missing {SIDECAR_FILENAME} in {} — was this built with mkShell? ({error})",
                out_path.display()
            ))
        })
        .and_then(|bytes| {
            ShellSidecar::from_json(&bytes).map_err(|error| RunError::Internal(format!("bad sidecar: {error}")))
        });
    crate::build_observation::classify(
        &effects,
        "realization-activation",
        mantle_application_contract::EffectKind::ReadFiles,
        sidecar.is_ok(),
    )?;
    sidecar
}

fn resolve_shell_exec_mode(command_argv: &[OsString], run_script: Option<&str>) -> ExecMode {
    let mode = if !command_argv.is_empty() {
        ExecMode::Command {
            argv: command_argv.to_vec(),
        }
    } else if let Some(script) = run_script {
        ExecMode::Run {
            script: script.to_string(),
        }
    } else {
        ExecMode::Interactive
    };
    debug_assert_eq!(matches!(&mode, ExecMode::Command { .. }), !command_argv.is_empty());
    if command_argv.is_empty() {
        debug_assert_eq!(matches!(&mode, ExecMode::Run { .. }), run_script.is_some());
        debug_assert_eq!(matches!(&mode, ExecMode::Interactive), run_script.is_none());
    }
    mode
}

fn shell_project_target(target: &project_build::ProjectTarget) -> project_build::ProjectTarget {
    let mapped = match target {
        project_build::ProjectTarget::Default => project_build::ProjectTarget::DefaultShell,
        project_build::ProjectTarget::Attribute(segs) if segs.len() == 1 => {
            project_build::ProjectTarget::NamedShell(segs[0].clone())
        }
        other => other.clone(),
    };
    debug_assert_eq!(
        matches!(target, project_build::ProjectTarget::Default),
        matches!(mapped, project_build::ProjectTarget::DefaultShell)
    );
    if let project_build::ProjectTarget::Attribute(segs) = target {
        debug_assert_eq!(segs.len() == 1, matches!(mapped, project_build::ProjectTarget::NamedShell(_)));
    }
    mapped
}

struct BuildShellTargetRequest<'a> {
    name: Option<&'a str>,
    import_paths: &'a [PathBuf],
    jobs: Option<u32>,
    signing_key: Option<&'a Path>,
    is_unsigned_trusted: bool,
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
    is_verbose: bool,
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
}

fn build_shell_target(request: BuildShellTargetRequest<'_>) -> Result<PathBuf, RunError> {
    let cwd = crate::current_dir_or_error()?;
    build_shell_target_in_dir(&cwd, request)
}

fn build_shell_target_in_dir(cwd: &Path, request: BuildShellTargetRequest<'_>) -> Result<PathBuf, RunError> {
    debug_assert!(!request.store_prefix.is_empty());
    debug_assert!(request.store_prefix.starts_with('/'));
    debug_assert!(!request.output_dir.as_os_str().is_empty());

    let target = crate::name_to_build_target(request.name);
    let resolved = crate::build_application::resolve_project_target(&target, cwd, request.import_paths)?;
    let shell_target = shell_project_target(&resolved.target);
    let expr = project_build::generate_extraction_expr(&resolved.root_file, &shell_target);
    let root_registration = shell_root_registration(&resolved, &shell_target)?;
    debug_assert!(root_registration.lease.is_some());

    let max_jobs = crunch_pipeline::resolve_max_jobs(request.jobs);
    let result = crate::build_project_expr(crate::BuildProjectExprRequest {
        expr: &expr,
        resolved_import_entries: resolved.import_paths,
        output_dir: request.output_dir,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        backend: request.backend,
        is_verbose: request.is_verbose,
        max_jobs,
        signing_key_path: request.signing_key,
        is_unsigned_trusted: request.is_unsigned_trusted,
        root_registration: Some(root_registration),
        source_admission: request.source_admission,
    })?;
    if !result.failed.is_empty() {
        return Err(RunError::Build("shell target has failed build roots".to_string()));
    }
    debug_assert!(result.failed.is_empty());
    crate::build_application::first_output_path(&result, request.output_dir)?
        .ok_or_else(|| RunError::Internal("no outputs built for shell".into()))
}

fn shell_root_registration(
    project: &project_build::ResolvedProject,
    shell_target: &project_build::ProjectTarget,
) -> Result<crunch_store::RootRegistration, RunError> {
    let registration = crate::build_application::project_output_root_registration(project)?;
    let selector = crate::build_application::project_retention_selector(shell_target);
    debug_assert!(!selector.is_empty());

    let now_unix_s_u64 = crate::unix_time_now_s()?;
    let now_unix_s =
        i64::try_from(now_unix_s_u64).map_err(|_| RunError::Internal("shell lease time exceeds i64".to_string()))?;
    let lease_seconds = crunch_store::store_retention_runtime_policy().limits.default_lease_seconds;
    let planned = plan_shell_root_registration(registration, selector, now_unix_s, lease_seconds)?;
    debug_assert!(planned.lease.is_some());
    Ok(planned)
}

struct ShellLeaseIdentityInput<'a> {
    project_identity: &'a str,
    selector: &'a str,
    now_unix_s: i64,
}

fn plan_shell_root_registration(
    mut registration: crunch_store::RootRegistration,
    selector: String,
    now_unix_s: i64,
    lease_seconds: u64,
) -> Result<crunch_store::RootRegistration, RunError> {
    debug_assert!(!selector.is_empty());
    let lease_seconds_i64 =
        i64::try_from(lease_seconds).map_err(|_| RunError::Internal("shell lease duration exceeds i64".to_string()))?;
    let expires_unix_s = now_unix_s
        .checked_add(lease_seconds_i64)
        .ok_or_else(|| RunError::Internal("shell lease expiry overflowed i64".to_string()))?;
    debug_assert!(expires_unix_s >= now_unix_s);

    let project_identity = registration
        .project_identity
        .as_deref()
        .ok_or_else(|| RunError::Internal("shell project identity is missing".to_string()))?;
    let lease_id = shell_lease_identity(&ShellLeaseIdentityInput {
        project_identity,
        selector: &selector,
        now_unix_s,
    });
    registration.class = crunch_store::GcRootClass::ActiveShellLease;
    registration.selector = Some(selector);
    registration.generation = None;
    registration.generation_identity = None;
    registration.lease = Some(crunch_store::GcRootLease {
        lease_id,
        expires_unix_s,
        last_observed_unix_s: now_unix_s,
        renewal_count: 0,
    });
    debug_assert!(registration.lease.is_some());
    Ok(registration)
}

fn shell_lease_identity(input: &ShellLeaseIdentityInput<'_>) -> String {
    debug_assert!(!input.project_identity.is_empty());
    debug_assert!(!input.selector.is_empty());
    let mut hasher = blake3::Hasher::new();
    hasher.update(SHELL_LEASE_ID_DOMAIN);
    hash_shell_lease_field(&mut hasher, input.project_identity.as_bytes());
    hash_shell_lease_field(&mut hasher, input.selector.as_bytes());
    hasher.update(&input.now_unix_s.to_be_bytes());
    let lease_id = format!("b3:{}", hasher.finalize().to_hex());
    debug_assert!(lease_id.starts_with("b3:"));
    lease_id
}

fn hash_shell_lease_field(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    match u128::try_from(bytes.len()) {
        Ok(byte_count) => {
            debug_assert_eq!(usize::try_from(byte_count).ok(), Some(bytes.len()));
            hasher.update(&byte_count.to_be_bytes());
        }
        Err(_) => {
            hasher.update(b"len-overflow");
        }
    }
    hasher.update(bytes);
}

fn resolve_host_shell(env: &BTreeMap<String, String>) -> PathBuf {
    let raw_shell = env.get("SHELL").map(String::as_str).filter(|value| !value.is_empty());
    let shell = raw_shell.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/bin/sh"));
    match raw_shell {
        Some(configured) => {
            debug_assert_eq!(shell.as_os_str(), std::ffi::OsStr::new(configured));
        }
        None => {
            debug_assert_eq!(shell, Path::new("/bin/sh"));
        }
    }
    debug_assert!(!shell.as_os_str().is_empty());
    shell
}

fn snapshot_host_env() -> Result<HostEnv, RunError> {
    let effects =
        crate::build_observation::plan(mantle_application_contract::realization::RealizationEffect::Environment)?;
    let env: BTreeMap<String, String> = std::env::vars().collect();
    crate::build_observation::classify(
        &effects,
        "realization-environment",
        mantle_application_contract::EffectKind::ReadEnvironment,
        true,
    )?;
    let shell = resolve_host_shell(&env);
    debug_assert!(!shell.as_os_str().is_empty());
    Ok(HostEnv { env, shell })
}

fn resolve_hook_shell(exec_target: &ExecTarget, host_shell: &Path) -> PathBuf {
    debug_assert!(!host_shell.as_os_str().is_empty());
    let shell = match exec_target {
        ExecTarget::Interactive { shell } => shell.clone(),
        ExecTarget::Run { shell, .. } => shell.clone(),
        ExecTarget::Command { .. } => host_shell.to_path_buf(),
    };
    debug_assert!(!shell.as_os_str().is_empty());
    shell
}

fn exec_hook(
    hook: &str,
    plan: &ActivationPlan,
    host_shell: &Path,
    strict_mode: StrictHookMode,
) -> Result<(), RunError> {
    debug_assert!(!hook.is_empty());
    debug_assert!(!host_shell.as_os_str().is_empty());
    let shell = resolve_hook_shell(&plan.exec_target, host_shell);
    debug_assert!(!shell.as_os_str().is_empty());

    let effects = crate::build_observation::plan(mantle_application_contract::realization::RealizationEffect::Child)?;
    let mut cmd = std::process::Command::new(&shell);
    cmd.arg("-c").arg(hook);
    apply_activation_env(&mut cmd, plan).map_err(|e| RunError::Internal(format!("applying shell hook env: {e}")))?;
    let status = cmd.status();
    crate::build_observation::classify(
        &effects,
        "realization-child",
        mantle_application_contract::EffectKind::RunProcess,
        matches!(&status, Ok(status) if status.success()),
    )?;
    let status = status.map_err(|e| RunError::Internal(format!("hook exec: {e}")))?;

    if status.success() {
        return Ok(());
    }
    let code = status.code().unwrap_or(1);
    if strict_mode.is_strict {
        std::process::exit(code);
    }
    debug_assert!(!strict_mode.is_strict);
    eprintln!("warning: shell hook exited with code {code}");
    Ok(())
}

fn validate_with_paths(paths: &[PathBuf]) -> Result<(), RunError> {
    if paths.is_empty() {
        return Ok(());
    }
    let path_count = u32::try_from(paths.len())
        .map_err(|_| RunError::Internal("activation inputs exceed path bound".to_string()))?;
    debug_assert!(path_count > 0);
    let effects = mantle_application_contract::realization::shell_with_paths_effect_plan(path_count)
        .map_err(|error| RunError::Internal(format!("planning activation inputs: {}", error.code())))?;
    let mut checked_count = 0_u32;
    let missing = paths.iter().find(|path| {
        checked_count = checked_count.saturating_add(1);
        !path.exists()
    });
    debug_assert!(checked_count > 0);
    debug_assert!(checked_count <= path_count);
    let observed = mantle_application_contract::Observation {
        effect_id: mantle_application_contract::EffectId("shell-with-paths".to_string()),
        kind: mantle_application_contract::EffectKind::ReadFiles,
        status: if missing.is_none() {
            mantle_application_contract::ObservationStatus::Succeeded
        } else {
            mantle_application_contract::ObservationStatus::Failed
        },
        output: mantle_application_contract::EffectOutput::None,
        usage: mantle_application_contract::EffectMeasure::Items(checked_count),
        diagnostics_code: missing.map(|_| "shell-with-path-missing".to_string()),
    };
    match (mantle_application_contract::classify_observations(&effects, &[observed]), missing) {
        (mantle_application_contract::ApplicationOutcome::Completed, None) => Ok(()),
        (mantle_application_contract::ApplicationOutcome::Failed { .. }, Some(path)) => {
            Err(RunError::Internal(format!("--with path does not exist: {}", path.display())))
        }
        (outcome, _) => Err(RunError::Internal(format!("activation inputs contradicted plan: {outcome:?}"))),
    }
}

/// Search for a program name in the given PATH directories.
/// Returns the absolute path if found, None otherwise.
fn resolve_in_path(cmd: &OsString, path: &[PathBuf]) -> Result<Option<OsString>, RunError> {
    let cmd_path = Path::new(cmd);
    if cmd_path.components().count() > 1 {
        return Ok(None);
    }
    if path.is_empty() {
        return Ok(None);
    }
    let dir_count = u32::try_from(path.len())
        .map_err(|_| RunError::Internal("activation PATH exceeds candidate bound".to_string()))?;
    debug_assert!(dir_count > 0);
    let effects = mantle_application_contract::realization::shell_path_search_effect_plan(dir_count)
        .map_err(|error| RunError::Internal(format!("planning activation PATH search: {}", error.code())))?;
    let mut checked_count = 0_u32;
    let mut selected = None;
    for dir in path {
        let candidate = dir.join(cmd);
        checked_count = checked_count.saturating_add(1);
        if candidate.is_file() {
            selected = Some(candidate.into_os_string());
            break;
        }
    }
    debug_assert!(checked_count > 0);
    debug_assert!(checked_count <= dir_count);
    let observed = mantle_application_contract::Observation {
        effect_id: mantle_application_contract::EffectId("shell-path-search".to_string()),
        kind: mantle_application_contract::EffectKind::ReadFiles,
        status: mantle_application_contract::ObservationStatus::Succeeded,
        output: mantle_application_contract::EffectOutput::None,
        usage: mantle_application_contract::EffectMeasure::Items(checked_count),
        diagnostics_code: None,
    };
    match mantle_application_contract::classify_observations(&effects, &[observed]) {
        mantle_application_contract::ApplicationOutcome::Completed => Ok(selected),
        outcome => Err(RunError::Internal(format!("activation PATH search contradicted plan: {outcome:?}"))),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PreparedExecCommand {
    program: OsString,
    args: Vec<OsString>,
    banner: Option<String>,
}

fn prepare_exec_command(
    exec_target: &ExecTarget,
    path: &[PathBuf],
    crunch_shell_label: Option<&str>,
) -> Result<PreparedExecCommand, RunError> {
    let prepared = match exec_target {
        ExecTarget::Interactive { shell } => {
            debug_assert!(!shell.as_os_str().is_empty());
            let label = crunch_shell_label.unwrap_or("");
            PreparedExecCommand {
                program: shell.as_os_str().to_os_string(),
                args: Vec::new(),
                banner: Some(format!("entering shell ({label})")),
            }
        }
        ExecTarget::Command { argv } => {
            let (cmd, args) = argv
                .split_first()
                .ok_or_else(|| RunError::Internal("--command requires at least one argument".into()))?;
            debug_assert!(!cmd.is_empty());
            // Resolve the program against the activation PATH, not the host
            // PATH. Command::new uses execvp which searches the *parent's*
            // PATH, but we want the composed shell PATH.
            let resolved = resolve_in_path(cmd, path)?.unwrap_or_else(|| cmd.clone());
            PreparedExecCommand {
                program: resolved,
                args: args.to_vec(),
                banner: None,
            }
        }
        ExecTarget::Run { shell, script } => {
            debug_assert!(!shell.as_os_str().is_empty());
            PreparedExecCommand {
                program: shell.as_os_str().to_os_string(),
                args: vec![OsString::from("-c"), OsString::from(script)],
                banner: None,
            }
        }
    };
    debug_assert!(!prepared.program.is_empty());
    Ok(prepared)
}

fn exec_plan(plan: &ActivationPlan) -> Result<(), RunError> {
    let env_path = std::env::join_paths(&plan.path)
        .map_err(|error| RunError::Internal(format!("joining shell activation PATH: {error}")))?;
    if plan.path.is_empty() {
        debug_assert!(env_path.is_empty());
    }

    let prepared =
        prepare_exec_command(&plan.exec_target, &plan.path, plan.env.get("CRUNCH_SHELL").map(String::as_str))?;
    debug_assert!(!prepared.program.is_empty());

    let effects = crate::build_observation::plan(mantle_application_contract::realization::RealizationEffect::Child)?;
    if let Some(banner) = prepared.banner {
        eprintln!("{banner}");
    }
    let mut cmd = std::process::Command::new(&prepared.program);
    cmd.args(&prepared.args);
    apply_activation_env(&mut cmd, plan).map_err(|e| RunError::Internal(format!("applying shell exec env: {e}")))?;
    let status = cmd.status();
    crate::build_observation::classify(
        &effects,
        "realization-child",
        mantle_application_contract::EffectKind::RunProcess,
        matches!(&status, Ok(status) if status.success()),
    )?;
    let status = status.map_err(|e| RunError::Internal(format!("exec: {e}")))?;

    std::process::exit(status.code().unwrap_or(1));
}

fn build_activation_env_map(plan: &ActivationPlan) -> Result<BTreeMap<String, String>, RunError> {
    let env_path = std::env::join_paths(&plan.path)
        .map_err(|error| RunError::Internal(format!("joining shell activation PATH: {error}")))?;
    let mut env_map = plan.env.clone();
    env_map.insert("PATH".to_string(), env_path.to_string_lossy().into_owned());
    Ok(env_map)
}

fn exec_hook_in_overlay(
    hook: &str,
    plan: &ActivationPlan,
    host_shell: &Path,
    strict_mode: StrictHookMode,
    user_store_dir: &Path,
    overlay_prefix: &str,
) -> Result<(), RunError> {
    debug_assert!(!hook.is_empty());
    debug_assert!(!host_shell.as_os_str().is_empty());
    let shell = resolve_hook_shell(&plan.exec_target, host_shell);
    let env_map = build_activation_env_map(plan)?;
    let args = vec![OsString::from("-c"), OsString::from(hook)];
    let code = crate::nixpkgs_adhoc::exec_in_user_store_overlay(
        user_store_dir,
        overlay_prefix,
        &shell,
        &args,
        &env_map,
        plan.clear_host_env,
    )?;
    if code == 0 {
        return Ok(());
    }
    if strict_mode.is_strict {
        std::process::exit(code);
    }
    eprintln!("warning: shell hook exited with code {code}");
    Ok(())
}

fn exec_plan_in_overlay(plan: &ActivationPlan, user_store_dir: &Path, overlay_prefix: &str) -> Result<(), RunError> {
    let env_map = build_activation_env_map(plan)?;
    let prepared =
        prepare_exec_command(&plan.exec_target, &plan.path, plan.env.get("CRUNCH_SHELL").map(String::as_str))?;
    if let Some(banner) = prepared.banner {
        eprintln!("{banner}");
    }
    let code = crate::nixpkgs_adhoc::exec_in_user_store_overlay(
        user_store_dir,
        overlay_prefix,
        Path::new(&prepared.program),
        &prepared.args,
        &env_map,
        plan.clear_host_env,
    )?;
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_store_pkg_part_matching_rejects_split_outputs_and_prefix_collisions() {
        assert!(store_pkg_part_matches("ripgrep-14.1.1", "ripgrep"));
        assert!(store_pkg_part_matches("pkg-config-0.29.2", "pkg-config"));
        assert!(store_pkg_part_matches("jq", "jq"));
        assert!(!store_pkg_part_matches("jq-1.8.2-dev", "jq"));
        assert!(!store_pkg_part_matches("jq-1.8.2-man", "jq"));
        assert!(!store_pkg_part_matches("jquery-3.7", "jq"));
        assert!(!store_pkg_part_matches("ripgrep-all-0.10", "ripgrep"));
        assert!(store_version_key("ripgrep-14.1.1", "ripgrep") > store_version_key("ripgrep-13.0.0", "ripgrep"));
    }

    #[test]
    fn static_migration_fails_closed_when_devshell_tools_do_not_resolve() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        std::fs::write(
            tmp.path().join("flake.nix"),
            "{ outputs = { self, nixpkgs }: { devShells.x86_64-linux.default = \
             nixpkgs.legacyPackages.x86_64-linux.mkShell { packages = [ zz-mantle-nonexistent-tool-qx ]; }; }; }",
        )
        .expect("write flake.nix");
        let err = try_static_flake_project_migration(tmp.path(), None, "x86_64-linux")
            .expect_err("unresolvable devShell must fail closed");
        let message = err.to_string();
        assert!(message.contains("resolved 0/1 tools"), "{message}");
        assert!(message.contains("zz-mantle-nonexistent-tool-qx"), "{message}");
    }

    #[test]
    fn hollow_static_locks_are_detected_but_resolved_ones_are_not() {
        let mut lock = crate::flake_devshell_bridge::FlakeDevShellLock {
            schema: crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "default".to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: None,
            drv_path: None,
            store_paths: Vec::new(),
            sidecar: ShellSidecar {
                version: 1,
                env: BTreeMap::from([("MANTLE_MIGRATED_STATIC".to_string(), "1".to_string())]),
                path_entries: Vec::new(),
                hook: None,
            },
        };
        assert!(is_hollow_static_lock(&lock));
        lock.store_paths.push("/nix/store/yn2n603bacr51pigr0d9ldx7bcd51vlh-ripgrep-15.2.0".to_string());
        assert!(!is_hollow_static_lock(&lock));
        lock.store_paths.clear();
        lock.sidecar.env.clear();
        assert!(!is_hollow_static_lock(&lock));
    }

    #[test]
    fn static_migration_declines_library_flakes_instead_of_emitting_hollow_lock() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        std::fs::write(
            tmp.path().join("flake.nix"),
            "{ inputs.systems.url = \"github:nix-systems/default\"; outputs = { self, systems }: { lib = { }; }; }",
        )
        .expect("write flake.nix");
        let outcome = try_static_flake_project_migration(tmp.path(), None, "x86_64-linux").expect("library flake");
        assert!(outcome.is_none());
    }

    const TEST_NOW_UNIX_S: i64 = 1_000;
    const TEST_LEASE_SECONDS: u64 = 600;
    const TEST_EXPECTED_EXPIRY_UNIX_S: i64 = 1_600;

    fn project_registration() -> crunch_store::RootRegistration {
        crunch_store::RootRegistration {
            class: crunch_store::GcRootClass::ProjectOutputGeneration,
            owner_scope: "project:b3:shell-test".to_string(),
            project_identity: Some("b3:shell-test".to_string()),
            selector: Some("default".to_string()),
            generation: Some(1),
            generation_identity: Some("b3:shell-generation".to_string()),
            lease: None,
            removal_requested: false,
        }
    }

    #[test]
    fn shell_lease_plan_is_deterministic_and_does_not_change_project_identity() {
        let first = plan_shell_root_registration(
            project_registration(),
            "shell:default".to_string(),
            TEST_NOW_UNIX_S,
            TEST_LEASE_SECONDS,
        )
        .expect("valid shell lease plan");
        let second = plan_shell_root_registration(
            project_registration(),
            "shell:default".to_string(),
            TEST_NOW_UNIX_S,
            TEST_LEASE_SECONDS,
        )
        .expect("equivalent shell lease plan");

        assert_eq!(first, second);
        assert_eq!(first.class, crunch_store::GcRootClass::ActiveShellLease);
        assert_eq!(first.project_identity.as_deref(), Some("b3:shell-test"));
        assert_eq!(first.selector.as_deref(), Some("shell:default"));
        assert!(first.generation.is_none());
        assert!(first.generation_identity.is_none());
        let lease = first.lease.expect("planned lease facts");
        assert_eq!(lease.expires_unix_s, TEST_EXPECTED_EXPIRY_UNIX_S);
        assert_eq!(lease.last_observed_unix_s, TEST_NOW_UNIX_S);
        assert_eq!(lease.renewal_count, 0);
        assert!(lease.lease_id.starts_with("b3:"));
    }

    #[test]
    fn shell_lease_plan_rejects_missing_identity_and_time_overflow() {
        let mut missing_identity = project_registration();
        missing_identity.project_identity = None;
        let missing_error = plan_shell_root_registration(
            missing_identity,
            "shell:default".to_string(),
            TEST_NOW_UNIX_S,
            TEST_LEASE_SECONDS,
        )
        .expect_err("missing project identity must fail");
        assert!(matches!(missing_error, RunError::Internal(message) if message.contains("project identity")));

        let overflow_error = plan_shell_root_registration(
            project_registration(),
            "shell:default".to_string(),
            i64::MAX,
            TEST_LEASE_SECONDS,
        )
        .expect_err("lease expiry overflow must fail");
        assert!(matches!(overflow_error, RunError::Internal(message) if message.contains("expiry overflow")));
    }

    #[test]
    fn resolve_shell_exec_mode_selects_command_run_or_interactive() {
        let cmd_mode = resolve_shell_exec_mode(&[OsString::from("env"), OsString::from("-i")], Some("ignored"));
        assert!(matches!(
            cmd_mode,
            ExecMode::Command { argv } if argv == vec![OsString::from("env"), OsString::from("-i")]
        ));

        let run_mode = resolve_shell_exec_mode(&[], Some("echo ok"));
        assert!(matches!(run_mode, ExecMode::Run { script } if script == "echo ok"));

        let interactive_mode = resolve_shell_exec_mode(&[], None);
        assert!(matches!(interactive_mode, ExecMode::Interactive));
    }

    #[test]
    fn shell_project_target_maps_default_and_single_attribute_shells() {
        assert_eq!(
            shell_project_target(&project_build::ProjectTarget::Default),
            project_build::ProjectTarget::DefaultShell
        );
        assert_eq!(
            shell_project_target(&project_build::ProjectTarget::Attribute(vec!["dev".to_string()])),
            project_build::ProjectTarget::NamedShell("dev".to_string())
        );
        let nested = project_build::ProjectTarget::Attribute(vec!["shells".to_string(), "dev".to_string()]);
        assert_eq!(shell_project_target(&nested), nested);
    }

    #[test]
    fn resolve_hook_shell_uses_target_shell_or_host_shell_for_commands() {
        let host_shell = Path::new("/bin/host-sh");
        let interactive = ExecTarget::Interactive {
            shell: PathBuf::from("/bin/nix-bash"),
        };
        assert_eq!(resolve_hook_shell(&interactive, host_shell), Path::new("/bin/nix-bash"));

        let run = ExecTarget::Run {
            shell: PathBuf::from("/bin/nix-zsh"),
            script: "true".to_string(),
        };
        assert_eq!(resolve_hook_shell(&run, host_shell), Path::new("/bin/nix-zsh"));

        let command = ExecTarget::Command {
            argv: vec![OsString::from("env")],
        };
        assert_eq!(resolve_hook_shell(&command, host_shell), host_shell);
    }

    #[test]
    fn validate_with_paths_accepts_empty_or_existing_and_rejects_missing() {
        validate_with_paths(&[]).expect("empty with-paths should succeed");
        let tmp = tempfile::tempdir().expect("create tempdir");
        let existing = tmp.path().to_path_buf();
        validate_with_paths(&[existing]).expect("existing directory should succeed");

        let missing = tmp.path().join("nonexistent-store-path");
        let err = validate_with_paths(&[missing]).expect_err("missing path must fail");
        assert!(matches!(err, RunError::Internal(message) if message.contains("--with path does not exist")));
    }

    #[test]
    fn resolve_in_path_finds_regular_file_and_ignores_multi_component_or_empty_path() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin dir");
        let tool_path = bin_dir.join("my-tool");
        std::fs::write(&tool_path, b"#!/bin/sh\n").expect("write tool file");

        let found = resolve_in_path(&OsString::from("my-tool"), std::slice::from_ref(&bin_dir))
            .expect("resolve tool")
            .expect("tool should be found");
        assert_eq!(found, tool_path.into_os_string());

        let multi = resolve_in_path(&OsString::from("sub/my-tool"), std::slice::from_ref(&bin_dir))
            .expect("multi-component command should not fail");
        assert_eq!(multi, None);

        let empty_path = resolve_in_path(&OsString::from("my-tool"), &[]).expect("empty path should not fail");
        assert_eq!(empty_path, None);
    }

    #[test]
    fn prepare_exec_command_handles_modes_and_rejects_empty_argv() {
        let interactive = prepare_exec_command(
            &ExecTarget::Interactive {
                shell: PathBuf::from("/bin/bash"),
            },
            &[],
            Some("dev"),
        )
        .expect("interactive prepare");
        assert_eq!(interactive, PreparedExecCommand {
            program: OsString::from("/bin/bash"),
            args: Vec::new(),
            banner: Some("entering shell (dev)".to_string()),
        });

        let tmp = tempfile::tempdir().expect("create tempdir");
        let tool = tmp.path().join("hello");
        std::fs::write(&tool, b"").expect("write tool");
        let cmd = prepare_exec_command(
            &ExecTarget::Command {
                argv: vec![OsString::from("hello"), OsString::from("--flag")],
            },
            &[tmp.path().to_path_buf()],
            None,
        )
        .expect("command prepare");
        assert_eq!(cmd, PreparedExecCommand {
            program: tool.into_os_string(),
            args: vec![OsString::from("--flag")],
            banner: None,
        });

        let run = prepare_exec_command(
            &ExecTarget::Run {
                shell: PathBuf::from("/bin/sh"),
                script: "echo hi".to_string(),
            },
            &[],
            None,
        )
        .expect("run prepare");
        assert_eq!(run, PreparedExecCommand {
            program: OsString::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("echo hi")],
            banner: None,
        });

        let empty_argv = prepare_exec_command(&ExecTarget::Command { argv: Vec::new() }, &[], None)
            .expect_err("empty argv must fail");
        assert!(matches!(empty_argv, RunError::Internal(message) if message.contains("--command requires")));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn cmd_shell_rejects_relative_store_prefix_in_debug() {
        let _ = cmd_shell(ShellCommandRequest {
            name: None,
            packages: &[],
            import_paths: &[],
            jobs: None,
            signing_key: None,
            is_unsigned_trusted: false,
            command_argv: &[],
            run_script: None,
            with_paths: &[],
            hook_execution: HookExecutionMode::from(true),
            strict_hooks: StrictHookMode::from(false),
            ignore_environment: false,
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
            output_dir: Path::new("/tmp/out"),
            state_dir: Path::new("/tmp/state"),
            store_prefix: "relative/store",
            backend: crunch_store::StoreBackend::Snix,
            is_verbose: false,
            source_admission: None,
        });
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn build_shell_target_rejects_empty_output_dir_in_debug() {
        let _ = build_shell_target(BuildShellTargetRequest {
            name: None,
            import_paths: &[],
            jobs: None,
            signing_key: None,
            is_unsigned_trusted: false,
            output_dir: Path::new(""),
            state_dir: Path::new("/tmp/state"),
            store_prefix: "/nix/store",
            backend: crunch_store::StoreBackend::Snix,
            is_verbose: false,
            source_admission: None,
        });
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn load_shell_sidecar_rejects_empty_out_path_in_debug() {
        let _ = load_shell_sidecar(Path::new(""));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn exec_hook_rejects_empty_hook_in_debug() {
        let plan = ActivationPlan {
            env: BTreeMap::new(),
            path: Vec::new(),
            hook: None,
            exec_target: ExecTarget::Command {
                argv: vec![OsString::from("true")],
            },
            warnings: Vec::new(),
            clear_host_env: false,
            keep_env: Vec::new(),
        };
        let _ = exec_hook("", &plan, Path::new("/bin/sh"), StrictHookMode::from(false));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn exec_hook_rejects_empty_host_shell_in_debug() {
        let plan = ActivationPlan {
            env: BTreeMap::new(),
            path: Vec::new(),
            hook: None,
            exec_target: ExecTarget::Command {
                argv: vec![OsString::from("true")],
            },
            warnings: Vec::new(),
            clear_host_env: false,
            keep_env: Vec::new(),
        };
        let _ = exec_hook("echo hi", &plan, Path::new(""), StrictHookMode::from(false));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn resolve_hook_shell_rejects_empty_target_shell_in_debug() {
        let target = ExecTarget::Interactive { shell: PathBuf::new() };
        let _ = resolve_hook_shell(&target, Path::new("/bin/sh"));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn prepare_exec_command_rejects_empty_command_name_in_debug() {
        let target = ExecTarget::Command {
            argv: vec![OsString::new()],
        };
        let _ = prepare_exec_command(&target, &[], None);
    }

    #[test]
    fn shell_lease_identity_distinguishes_field_boundaries_and_is_deterministic() {
        let first = shell_lease_identity(&ShellLeaseIdentityInput {
            project_identity: "ab",
            selector: "c",
            now_unix_s: TEST_NOW_UNIX_S,
        });
        let first_repeat = shell_lease_identity(&ShellLeaseIdentityInput {
            project_identity: "ab",
            selector: "c",
            now_unix_s: TEST_NOW_UNIX_S,
        });
        let shifted_boundary = shell_lease_identity(&ShellLeaseIdentityInput {
            project_identity: "a",
            selector: "bc",
            now_unix_s: TEST_NOW_UNIX_S,
        });
        let different_time = shell_lease_identity(&ShellLeaseIdentityInput {
            project_identity: "ab",
            selector: "c",
            now_unix_s: TEST_NOW_UNIX_S + 1,
        });

        assert_eq!(first, first_repeat);
        assert_ne!(first, shifted_boundary);
        assert_ne!(first, different_time);
        assert!(first.starts_with("b3:"));
        assert!(shifted_boundary.starts_with("b3:"));
    }

    #[test]
    fn resolve_host_shell_falls_back_to_bin_sh_when_missing_or_empty() {
        let missing = BTreeMap::new();
        assert_eq!(resolve_host_shell(&missing), Path::new("/bin/sh"));

        let empty = BTreeMap::from([("SHELL".to_string(), String::new())]);
        assert_eq!(resolve_host_shell(&empty), Path::new("/bin/sh"));

        let configured = BTreeMap::from([("SHELL".to_string(), "/bin/zsh".to_string())]);
        assert_eq!(resolve_host_shell(&configured), Path::new("/bin/zsh"));
    }

    #[test]
    fn select_executable_hook_skips_disabled_missing_and_empty_hooks() {
        assert_eq!(select_executable_hook(HookExecutionMode::from(true), Some("echo hi")), None);
        assert_eq!(select_executable_hook(HookExecutionMode::from(false), None), None);
        assert_eq!(select_executable_hook(HookExecutionMode::from(false), Some("")), None);
        assert_eq!(select_executable_hook(HookExecutionMode::from(false), Some("export FOO=1")), Some("export FOO=1"));
    }

    #[test]
    fn install_direnv_stdlib_writes_atomically_and_overwrites_cleanly() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let target = tmp.path().join("nested/direnv/lib/zz-mantle-direnv.sh");

        install_direnv_stdlib(&target).expect("first install must succeed");
        let content = std::fs::read_to_string(&target).expect("read installed stdlib");
        assert_eq!(content, render_direnv_stdlib());

        // Overwriting an existing file must replace atomically without leaving temp artifacts.
        std::fs::write(&target, b"# stale\n").expect("seed stale content");
        install_direnv_stdlib(&target).expect("overwrite install must succeed");
        let refreshed = std::fs::read_to_string(&target).expect("read refreshed stdlib");
        assert_eq!(refreshed, render_direnv_stdlib());

        let entries: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .expect("list direnv lib dir")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn resolve_direnv_install_path_preserves_explicit_path() {
        let explicit = Path::new("/tmp/custom-mantle-direnv.sh");
        assert_eq!(resolve_direnv_install_path(Some(explicit)).expect("explicit path"), explicit);
    }

    #[test]
    fn cmd_shell_from_devenv_writes_lock_and_prints_env() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let profile_bin = tmp.path().join(".devenv/profile/bin");
        std::fs::create_dir_all(&profile_bin).expect("create profile bin");
        std::fs::write(tmp.path().join("devenv.nix"), b"{ ... }: {}\n").expect("write devenv.nix");
        let lock_dir = tmp.path().join(".mantle/devshell-lock");

        cmd_shell(ShellCommandRequest {
            name: None,
            packages: &[],
            import_paths: &[],
            jobs: None,
            signing_key: None,
            is_unsigned_trusted: false,
            command_argv: &[],
            run_script: None,
            with_paths: &[],
            hook_execution: HookExecutionMode::from(true),
            strict_hooks: StrictHookMode::from(false),
            ignore_environment: false,
            keep_env: &[],
            print_env: Some("sh"),
            direnv_hook: false,
            direnv_install: None,
            profile: None,
            from_flake_lock: None,
            from_nix_dev_env: None,
            from_foreign_drv: None,
            from_devenv: Some(tmp.path()),
            auto_discover: false,
            write_flake_lock: Some(&lock_dir),
            emit_crunch_ncl: false,
            output_dir: tmp.path(),
            state_dir: tmp.path(),
            store_prefix: "/nix/store",
            backend: crunch_store::StoreBackend::Snix,
            is_verbose: false,
            source_admission: None,
        })
        .expect("cmd_shell --from-devenv --print-env sh should succeed");

        let written_lock = lock_dir.join("devenv.json");
        assert!(written_lock.is_file(), "expected {} to be written", written_lock.display());
        let loaded = crate::flake_devshell_bridge::load_devshell_lock(&written_lock).expect("load devenv lock");
        assert_eq!(loaded.name, "devenv");
        assert!(crate::devenv_bridge::is_devenv_lock_fresh(&loaded, tmp.path()).expect("check freshness"));
    }

    #[test]
    fn cmd_shell_adhoc_packages_resolves_from_local_store_and_prints_env() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let fake_store = tmp.path().join("store");
        let rg_pkg = fake_store.join("00000000000000000000000000000000-ripgrep-14.1.0");
        let rg_bin = rg_pkg.join("bin");
        std::fs::create_dir_all(&rg_bin).expect("create rg bin dir");
        std::fs::write(rg_bin.join("rg"), b"#!/bin/sh\necho rg\n").expect("write rg");
        let pkgs = vec!["ripgrep".to_string()];

        cmd_shell(ShellCommandRequest {
            name: None,
            packages: &pkgs,
            import_paths: &[],
            jobs: None,
            signing_key: None,
            is_unsigned_trusted: false,
            command_argv: &[],
            run_script: None,
            with_paths: &[],
            hook_execution: HookExecutionMode::from(true),
            strict_hooks: StrictHookMode::from(false),
            ignore_environment: false,
            keep_env: &[],
            print_env: Some("sh"),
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
            output_dir: &fake_store,
            state_dir: tmp.path(),
            store_prefix: fake_store.to_str().expect("utf8 store path"),
            backend: crunch_store::StoreBackend::Snix,
            is_verbose: false,
            source_admission: None,
        })
        .expect("cmd_shell -p ripgrep --print-env sh should succeed");
    }

    #[test]
    fn compute_bridged_or_project_sidecar_for_direnv_inherits_from_main_worktree() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let main_wt = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("linked-wt");
        let git_common = main_wt.join(".git");
        let wt_gitdir = git_common.join("worktrees/feat");
        std::fs::create_dir_all(&wt_gitdir).expect("create worktree gitdir");
        std::fs::create_dir_all(&linked_wt).expect("create linked worktree");
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").expect("write commondir");
        std::fs::write(linked_wt.join(".git"), format!("gitdir: {}\n", wt_gitdir.display())).expect("write .git");

        let flake_lock = br#"{"nodes":{},"root":"root","version":7}"#;
        std::fs::write(main_wt.join("flake.lock"), flake_lock).expect("write main flake.lock");
        std::fs::write(linked_wt.join("flake.lock"), flake_lock).expect("write linked flake.lock");

        let lock = crate::flake_devshell_bridge::FlakeDevShellLock {
            schema: crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "default".to_string(),
            system: current_host_system(),
            drv_path: None,
            flake_lock_blake3: Some(crate::flake_devshell_bridge::hash_flake_lock_bytes(flake_lock)),
            store_paths: Vec::new(),
            sidecar: ShellSidecar {
                version: 1,
                env: BTreeMap::from([
                    ("DEVENV_ROOT".to_string(), main_wt.to_string_lossy().into_owned()),
                    ("MY_SHELL_TAG".to_string(), "inherited-ok".to_string()),
                ]),
                path_entries: vec![PathBuf::from("/nix/store/00000000000000000000000000000000-tool/bin")],
                hook: None,
            },
        };
        crate::flake_devshell_bridge::write_devshell_lock(&main_wt.join(".mantle/devshell-lock"), &lock)
            .expect("write main lock");

        let sidecar = compute_bridged_or_project_sidecar_for_direnv(&DirenvResolveRequest {
            project_dir: &linked_wt,
            selector: None,
            from_flake_lock: None,
            from_devenv: None,
            output_dir: tmp.path(),
            state_dir: tmp.path(),
            store_prefix: "/nix/store",
            backend: crunch_store::StoreBackend::Snix,
            is_verbose: false,
            source_admission: None,
        })
        .expect("direnv sidecar should inherit from main git worktree");

        assert_eq!(sidecar.env.get("MY_SHELL_TAG").map(String::as_str), Some("inherited-ok"));
        let canonical_linked = std::fs::canonicalize(&linked_wt).unwrap_or(linked_wt);
        assert_eq!(
            sidecar.env.get("DEVENV_ROOT").map(String::as_str),
            Some(canonical_linked.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn mantle_store_prefix_selection_and_lock_resolution_work_first_class() {
        // When /mantle/store exists, select_adhoc_primary_prefix preserves /mantle/store.
        assert_eq!(select_adhoc_primary_prefix(MANTLE_STORE_ROOT, true, true), MANTLE_STORE_ROOT);
        assert_eq!(select_adhoc_primary_prefix(MANTLE_STORE_ROOT, true, false), MANTLE_STORE_ROOT);
        // Fallback to /nix/store only when /mantle/store is absent and /nix/store is present.
        assert_eq!(select_adhoc_primary_prefix(MANTLE_STORE_ROOT, false, true), NIX_STORE_ROOT);
        assert_eq!(select_adhoc_primary_prefix(MANTLE_STORE_ROOT, false, false), MANTLE_STORE_ROOT);
        // Custom prefixes are never rewritten.
        assert_eq!(select_adhoc_primary_prefix("/opt/mantle", false, true), "/opt/mantle");

        // Lock containing /mantle/store paths resolves to /mantle/store natively and as fallback.
        let mantle_lock = crate::flake_devshell_bridge::FlakeDevShellLock {
            schema: crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "mantle-native".to_string(),
            system: current_host_system(),
            drv_path: None,
            flake_lock_blake3: None,
            store_paths: vec!["/mantle/store/00000000000000000000000000000000-tool".to_string()],
            sidecar: ShellSidecar {
                version: 1,
                env: BTreeMap::new(),
                path_entries: vec![PathBuf::from("/mantle/store/00000000000000000000000000000000-tool/bin")],
                hook: None,
            },
        };
        assert_eq!(effective_lock_store_prefix(&mantle_lock, MANTLE_STORE_ROOT), MANTLE_STORE_ROOT);
        assert_eq!(effective_lock_store_prefix(&mantle_lock, NIX_STORE_ROOT), MANTLE_STORE_ROOT);

        // Lock containing /nix/store paths still falls back cleanly from /mantle/store.
        let nix_lock = crate::flake_devshell_bridge::FlakeDevShellLock {
            store_paths: vec!["/nix/store/00000000000000000000000000000000-tool".to_string()],
            sidecar: ShellSidecar {
                version: 1,
                env: BTreeMap::new(),
                path_entries: vec![PathBuf::from("/nix/store/00000000000000000000000000000000-tool/bin")],
                hook: None,
            },
            ..mantle_lock
        };
        assert_eq!(effective_lock_store_prefix(&nix_lock, MANTLE_STORE_ROOT), NIX_STORE_ROOT);
    }

    #[test]
    fn resolve_project_devshell_lock_for_migration_prefers_snix_eval() {
        let project = tempfile::tempdir().expect("create tempdir");
        let sys = current_host_system();
        let flake_nix = format!(
            r#"{{
  outputs = {{ self }}: {{
    devShells."{sys}".default = derivation {{
      name = "nix-shell";
      system = "{sys}";
      builder = "/bin/sh";
      args = [ "-c" "exit 1" ];
      SNIX_MIGRATION_MARKER = "exact";
      shellHook = "export SNIX_HOOK=1";
    }};
  }};
}}
"#
        );
        let lock_json = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
        std::fs::write(project.path().join("flake.nix"), flake_nix).expect("write flake.nix");
        std::fs::write(project.path().join("flake.lock"), lock_json).expect("write flake.lock");

        let lock = resolve_project_devshell_lock_for_migration(project.path(), None, true, false)
            .expect("locked flake should resolve via snix-eval");
        assert_eq!(lock.name, "default");
        assert_eq!(lock.system, sys);
        assert!(lock.drv_path.as_deref().is_some_and(|p| p.ends_with("-nix-shell.drv")));
        assert_eq!(lock.flake_lock_blake3, Some(crate::flake_devshell_bridge::hash_flake_lock_bytes(lock_json)));
        assert_eq!(lock.sidecar.env.get("SNIX_MIGRATION_MARKER").map(String::as_str), Some("exact"));
        assert!(!lock.sidecar.env.contains_key("MANTLE_MIGRATED_STATIC"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("export SNIX_HOOK=1"));
    }

    #[test]
    fn resolve_project_devshell_lock_for_migration_checks_cas_before_snix_eval() {
        let project = tempfile::tempdir().expect("create project tempdir");
        let cas_dir = tempfile::tempdir().expect("create cas tempdir");
        let sys = current_host_system();
        let flake_nix = format!(
            r#"{{
  outputs = {{ self }}: {{
    devShells."{sys}".default = derivation {{
      name = "nix-shell";
      system = "{sys}";
      builder = "/bin/sh";
      args = [ "-c" "exit 1" ];
      SOURCE_TAG = "from-cold-snix-eval";
    }};
  }};
}}
"#
        );
        let lock_json = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
        std::fs::write(project.path().join("flake.nix"), flake_nix).expect("write flake.nix");
        std::fs::write(project.path().join("flake.lock"), lock_json).expect("write flake.lock");

        let cas_opts = crate::devshell_realise::DevShellCasOptions {
            local_cache_dir: cas_dir.path().to_path_buf(),
            remote_cache_urls: Vec::new(),
            remote_eval_host: None,
            offline: true,
            verbose: false,
        };
        let cached_lock = crate::flake_devshell_bridge::FlakeDevShellLock {
            schema: crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "default".to_string(),
            system: sys.clone(),
            drv_path: Some("/nix/store/11111111111111111111111111111111-nix-shell.drv".to_string()),
            flake_lock_blake3: Some(crate::flake_devshell_bridge::hash_flake_lock_bytes(lock_json)),
            store_paths: vec!["/nix/store/22222222222222222222222222222222-tool".to_string()],
            sidecar: ShellSidecar {
                version: 1,
                env: BTreeMap::from([("SOURCE_TAG".to_string(), "from-devshell-cas".to_string())]),
                path_entries: vec![PathBuf::from("/nix/store/22222222222222222222222222222222-tool/bin")],
                hook: None,
            },
        };
        crate::devshell_realise::store_devshell_cas(project.path(), "default", &sys, &cached_lock, &cas_opts)
            .expect("seed devshell cas");

        // When force == false, DevShell CAS is checked before cold snix-eval.
        let hit = resolve_project_devshell_lock_for_migration_with_cas(project.path(), None, false, &cas_opts, false)
            .expect("should hit cas before snix-eval");
        assert_eq!(hit.sidecar.env.get("SOURCE_TAG").map(String::as_str), Some("from-devshell-cas"));

        // When force == true, CAS is bypassed and cold snix-eval runs.
        let forced = resolve_project_devshell_lock_for_migration_with_cas(project.path(), None, true, &cas_opts, false)
            .expect("force should bypass cas and run snix-eval");
        assert_eq!(forced.sidecar.env.get("SOURCE_TAG").map(String::as_str), Some("from-cold-snix-eval"));
    }

    #[test]
    fn try_accelerate_bridged_devshell_normalizes_full_devshells_selector() {
        let project = tempfile::tempdir().expect("create project tempdir");
        let sys = current_host_system();
        let flake_nix = format!(
            r#"{{
  outputs = {{ self }}: {{
    devShells."{sys}".default = derivation {{
      name = "nix-shell";
      system = "{sys}";
      builder = "/bin/sh";
      args = [ "-c" "exit 1" ];
      SELECTOR_TEST = "full-devshells-path";
    }};
  }};
}}
"#
        );
        let lock_json = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
        std::fs::write(project.path().join("flake.nix"), flake_nix).expect("write flake.nix");
        std::fs::write(project.path().join("flake.lock"), lock_json).expect("write flake.lock");

        let selector = format!(".#devShells.{sys}.default");
        let (lock, should_populate_cas) =
            try_accelerate_bridged_devshell_inner(project.path(), Some(&selector), &sys, false, true)
                .expect("selector resolution should not error")
                .expect("full .#devShells.<system>.default selector should reach snix-eval");
        assert!(should_populate_cas);
        assert_eq!(lock.name, "default");
        assert_eq!(lock.sidecar.env.get("SELECTOR_TEST").map(String::as_str), Some("full-devshells-path"));
    }

    #[test]
    fn print_env_rewrites_user_store_only_path_entries_and_preserves_host_store_entries() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let host_store = tmp.path().join("host-store");
        let user_store = tmp.path().join("user-store");

        let host_pkg = "11111111111111111111111111111111-host-tool-1.0";
        let user_only_pkg = "22222222222222222222222222222222-user-only-tool-2.0";
        let nix_user_only_pkg = "33333333333333333333333333333333-nix-user-only-3.0";
        let missing_pkg = "44444444444444444444444444444444-unmaterialized-4.0";

        let host_bin = host_store.join(host_pkg).join("bin");
        let user_only_bin = user_store.join(user_only_pkg).join("bin");
        let nix_user_only_bin = user_store.join(nix_user_only_pkg).join("bin");
        std::fs::create_dir_all(&host_bin).expect("create host bin");
        std::fs::create_dir_all(&user_only_bin).expect("create user-only bin");
        std::fs::create_dir_all(&nix_user_only_bin).expect("create nix user-only bin");

        // Also seed a duplicate of `host_pkg` inside `user_store` to verify host-present entries stay
        // untouched.
        std::fs::create_dir_all(user_store.join(host_pkg).join("bin")).expect("create shadow bin");

        let logical_user_only = host_store.join(user_only_pkg).join("bin");
        let logical_nix_user_only = PathBuf::from(format!("{NIX_STORE_ROOT}/{nix_user_only_pkg}/bin"));
        let logical_missing = host_store.join(missing_pkg).join("bin");
        let traversal = PathBuf::from(format!("{NIX_STORE_ROOT}/../etc"));
        let ambient = PathBuf::from("/usr/bin");

        let sidecar = ShellSidecar {
            version: 1,
            env: BTreeMap::from([("DEMO_ENV".to_string(), "ok".to_string())]),
            path_entries: vec![
                host_bin.clone(),
                logical_user_only,
                logical_nix_user_only,
                logical_missing.clone(),
                traversal.clone(),
            ],
            hook: None,
        };
        let host_env = HostEnv {
            env: BTreeMap::from([("PATH".to_string(), ambient.to_string_lossy().into_owned())]),
            shell: PathBuf::from("/bin/sh"),
        };
        let mut plan = compute_activation_with_options(
            &sidecar,
            &host_env,
            &host_store.join(host_pkg).to_string_lossy(),
            &[],
            &ExecMode::Interactive,
            &ShellEnvOptions {
                isolation: EnvIsolationMode::Impure,
            },
        )
        .expect("compute activation");

        rewrite_path_entries_for_host_export(&mut plan.path, host_store.to_str().expect("utf8"), &user_store);

        assert_eq!(plan.path, vec![
            host_bin.clone(),
            user_only_bin.clone(),
            nix_user_only_bin.clone(),
            logical_missing.clone(),
            traversal,
            ambient,
        ]);

        let json_rendered = render_print_env(&plan, PrintEnvFormat::Json, &[]).expect("render json");
        let doc: serde_json::Value = serde_json::from_str(&json_rendered).expect("parse rendered json");
        let rendered_paths: Vec<&str> = doc["path_entries"]
            .as_array()
            .expect("path_entries array")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(rendered_paths[0], host_bin.to_string_lossy());
        assert_eq!(rendered_paths[1], user_only_bin.to_string_lossy());
        assert_eq!(rendered_paths[2], nix_user_only_bin.to_string_lossy());
        assert_eq!(rendered_paths[3], logical_missing.to_string_lossy());

        let sh_rendered = render_print_env(&plan, PrintEnvFormat::Sh, &[]).expect("render sh");
        assert!(sh_rendered.contains(&user_only_bin.to_string_lossy().into_owned()), "{sh_rendered}");
        assert!(sh_rendered.contains(&host_bin.to_string_lossy().into_owned()), "{sh_rendered}");
    }

    #[test]
    fn rewrite_path_entries_rejects_symlinks_and_malformed_store_basenames() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let host_store = tmp.path().join("host-store");
        let user_store = tmp.path().join("user-store");
        let outside_dir = tmp.path().join("outside");
        std::fs::create_dir_all(&host_store).expect("create host-store");
        std::fs::create_dir_all(&user_store).expect("create user-store");
        std::fs::create_dir_all(outside_dir.join("bin")).expect("create outside/bin");

        let valid_pkg = "55555555555555555555555555555555-legit-tool-1.0";
        let valid_bin = user_store.join(valid_pkg).join("bin");
        std::fs::create_dir_all(&valid_bin).expect("create valid bin");

        // Malformed basenames present on disk inside user_store must NEVER be rewritten.
        let malformed_entries = [
            "not-a-valid-store-entry",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bad-nixbase32", // 'e' forbidden in nixbase32
            "1111111111111111111111111111111-short-hash",     // 31 chars
            "11111111111111111111111111111111-",              // empty package name
        ];
        for bad in malformed_entries {
            std::fs::create_dir_all(user_store.join(bad).join("bin")).expect("create malformed dir");
        }

        let mut path_entries = vec![
            host_store.join(valid_pkg).join("bin"),
            host_store.join(malformed_entries[0]).join("bin"),
            host_store.join(malformed_entries[1]).join("bin"),
            host_store.join(malformed_entries[2]).join("bin"),
            host_store.join(malformed_entries[3]).join("bin"),
            PathBuf::from(format!("{NIX_STORE_ROOT}/{valid_pkg}/./bin")),
            PathBuf::from(format!("{NIX_STORE_ROOT}/{valid_pkg}//bin")),
        ];

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // 1. Store entry root itself is a symlink pointing outside user_store.
            let symlink_root_pkg = "66666666666666666666666666666666-symlink-root-1.0";
            symlink(&outside_dir, user_store.join(symlink_root_pkg)).expect("symlink root");

            // 2. Store entry root is a real dir, but its `bin` child is a symlink outside user_store.
            let symlink_bin_pkg = "77777777777777777777777777777777-symlink-bin-1.0";
            std::fs::create_dir_all(user_store.join(symlink_bin_pkg)).expect("create pkg dir");
            symlink(outside_dir.join("bin"), user_store.join(symlink_bin_pkg).join("bin")).expect("symlink bin");

            // 3. Intermediate directory `sub` is a symlink escaping user_store, while `sub/bin` is a real dir.
            let symlink_mid_pkg = "88888888888888888888888888888888-symlink-mid-1.0";
            std::fs::create_dir_all(user_store.join(symlink_mid_pkg)).expect("create mid pkg dir");
            symlink(&outside_dir, user_store.join(symlink_mid_pkg).join("sub")).expect("symlink mid");

            // 4. Symlink inside user_store pointing to another legitimate entry inside user_store.
            let symlink_sibling_pkg = "99999999999999999999999999999999-symlink-sibling-1.0";
            symlink(user_store.join(valid_pkg), user_store.join(symlink_sibling_pkg)).expect("symlink sibling");

            path_entries.push(host_store.join(symlink_root_pkg).join("bin"));
            path_entries.push(host_store.join(symlink_bin_pkg).join("bin"));
            path_entries.push(host_store.join(symlink_mid_pkg).join("sub").join("bin"));
            path_entries.push(host_store.join(symlink_sibling_pkg).join("bin"));
        }

        let original = path_entries.clone();
        rewrite_path_entries_for_host_export(&mut path_entries, host_store.to_str().expect("utf8"), &user_store);

        // Only the single legitimate real directory with a valid `<32-nixbase32>-<name>` basename rewrites.
        assert_eq!(path_entries[0], valid_bin);
        for idx in 1..original.len() {
            assert_eq!(
                path_entries[idx], original[idx],
                "malformed or symlinked path entry at index {idx} must NOT be rewritten"
            );
        }
    }
}
