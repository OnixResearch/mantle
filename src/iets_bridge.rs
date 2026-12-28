//! Zero-Nix subprocess bridge to the standalone `numtide/iets` evaluator.
//!
//! Keeps a clean LGPL-safe process boundary: Mantle never links `iets` as a library,
//! instead invoking the external `iets` binary (`IETS_BIN` > `$HOME/.local/bin/iets` > `PATH`)
//! for local Nix expression evaluation, flake attribute evaluation, derivation instantiation
//! (`iets plumbing resolve`), and daemon-free `devShell` environment capture
//! (`iets plumbing resolve --prefixes dev-shell --dump-drvs`, parsed via `nix_compat` ATerm, with
//! `iets print-dev-env --json` as a daemon-backed fallback).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;

use crunch_shell::ShellSidecar;
use nix_compat::derivation::Derivation;

use crate::devshell_realise::RealiseOptions;
use crate::devshell_realise::ensure_devshell_store_paths_materialized;
use crate::errors::RunError;
use crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA;
use crate::flake_devshell_bridge::FlakeDevShellLock;
use crate::flake_devshell_bridge::hash_flake_lock_bytes;
use crate::flake_devshell_bridge::import_from_nix_print_dev_env_json;
use crate::flake_devshell_bridge::is_nix_sandbox_internal_var;
use crate::flake_devshell_bridge::validate_devshell_name;
use crate::nixpkgs_adhoc::default_user_store_dir;

const IETS_BIN_ENV: &str = "IETS_BIN";
const SUPPORTED_SIDECAR_VERSION: u32 = 1;
const NIX_STORE_PREFIX: &str = "/nix/store/";
const NIX_STORE_HASH_LEN: usize = 32;
const NIX_DERIVATION_SUFFIX: &str = ".drv";
const NIX_PATH_NOT_SET_SENTINEL: &str = "/path-not-set";
const NIX_HOMELESS_SHELTER: &str = "/homeless-shelter";

const MAX_FLAKE_LOCK_BYTES: usize = 16 * 1024 * 1024;
const MAX_PRINT_DEV_ENV_BYTES: usize = 32 * 1024 * 1024;
const MAX_STDERR_SNIPPET_BYTES: usize = 4096;
const MAX_SYSTEM_BYTES: usize = 64;
const MAX_TARGET_BYTES: usize = 2048;
const MAX_ENV_VARS: usize = 4096;
const MAX_PATH_ENTRIES: usize = 4096;
const MAX_STORE_PATHS: usize = 16_384;
const MAX_DRV_BYTES: usize = 64 * 1024 * 1024;
const MAX_JSON_ARRAY_DEPTH: usize = 16;

pub(crate) const DEFAULT_DEVSHELL_NAME: &str = "default";
const RESOLVE_PREFIXES_DEV_SHELL: &str = "dev-shell";
const RESOLVE_PREFIXES_NONE: &str = "none";
const STRUCTURED_ATTRS_JSON_KEY: &str = "__json";
const CAPTURE_VAR_PREFIX: &str = "__MANTLE_IETS_";

/// Derivation env keys whose whitespace-separated store paths contribute `<pkg>/bin` PATH entries.
const DEVSHELL_BIN_INPUT_KEYS: &[&str] = &[
    "nativeBuildInputs",
    "buildInputs",
    "propagatedNativeBuildInputs",
    "propagatedBuildInputs",
    "defaultNativeBuildInputs",
    "defaultBuildInputs",
    "packages",
    "depsBuildBuild",
    "depsBuildBuildPropagated",
    "depsBuildTarget",
    "depsBuildTargetPropagated",
    "depsHostHost",
    "depsHostHostPropagated",
    "depsTargetTarget",
    "depsTargetTargetPropagated",
];

/// Input-list env vars iterated by Nixpkgs `$stdenv/setup::findInputs`, which aborts with
/// `build input <path> does not exist` if any referenced store path is absent from disk.
const STDENV_CAPTURE_INPUT_LIST_KEYS: &[&str] = &[
    "depsBuildBuild",
    "depsBuildBuildPropagated",
    "nativeBuildInputs",
    "propagatedNativeBuildInputs",
    "defaultNativeBuildInputs",
    "depsBuildTarget",
    "depsBuildTargetPropagated",
    "depsHostHost",
    "depsHostHostPropagated",
    "buildInputs",
    "propagatedBuildInputs",
    "defaultBuildInputs",
    "depsTargetTarget",
    "depsTargetTargetPropagated",
];

/// Sources `$stdenv/setup` (no phases, no `shellHook`) and dumps every exported variable as
/// NUL-separated `KEY=VALUE` records to fd 3. All setup output is silenced; stderr goes to a log.
const STDENV_SETUP_CAPTURE_SCRIPT: &str = r#"exec 3>"$__MANTLE_IETS_CAPTURE_OUT" 1>/dev/null 2>"$__MANTLE_IETS_CAPTURE_LOG" </dev/null
export -n __MANTLE_IETS_CAPTURE_OUT __MANTLE_IETS_CAPTURE_LOG
cd "$NIX_BUILD_TOP" || exit 97
[ -f "$stdenv/setup" ] || exit 96
source "$stdenv/setup" || exit 98
set +eu
set +o pipefail 2>/dev/null || true
IFS=$' \t\n'
if command -v env >/dev/null 2>&1 && env -0 >&3 2>/dev/null; then
  exit 0
fi
if compgen -e >/dev/null 2>&1; then
  for __mantle_iets_var in $(compgen -e); do
    printf '%s=%s\0' "$__mantle_iets_var" "${!__mantle_iets_var}" >&3
  done
  exit 0
fi
export -p | while IFS= read -r __mantle_iets_line; do
  case "$__mantle_iets_line" in
    "declare -x "*=*)
      __mantle_iets_var="${__mantle_iets_line#declare -x }"
      __mantle_iets_var="${__mantle_iets_var%%=*}"
      [[ $__mantle_iets_var =~ ^[A-Za-z_][A-Za-z0-9_]*$ && ${!__mantle_iets_var@a} == *x* ]] \
        && printf '%s=%s\0' "$__mantle_iets_var" "${!__mantle_iets_var}" >&3
      ;;
  esac
done
exit 0
"#;

const SANDBOX_TRANSIENT_VARS: &[&str] = &[
    "HOME",
    "TEMP",
    "TMP",
    "TMPDIR",
    "TEMPDIR",
    "NIX_BUILD_TOP",
    "SHLVL",
    "PWD",
    "OLDPWD",
    "_",
    "BASHOPTS",
    "BASH_VERSINFO",
    "BASH_LINENO",
    "BASH_SOURCE",
    "DIRSTACK",
    "EUID",
    "FUNCNAME",
    "GROUPS",
    "HOSTTYPE",
    "IFS",
    "MACHTYPE",
    "OPTIND",
    "OSTYPE",
    "PIPESTATUS",
    "PPID",
    "SHELLOPTS",
    "UID",
];

/// Locate the standalone `iets` evaluator executable.
///
/// Resolution priority:
/// 1. `IETS_BIN` environment variable (when set and executable),
/// 2. `$HOME/.local/bin/iets`,
/// 3. `iets` on `PATH`.
#[must_use]
pub fn resolve_iets_bin() -> Option<PathBuf> {
    let explicit = env::var_os(IETS_BIN_ENV);
    let home = env::var_os("HOME");
    let path_var = env::var_os("PATH");
    resolve_iets_bin_from(explicit.as_deref(), home.as_deref(), path_var.as_deref())
}

fn resolve_iets_bin_from(
    explicit_env: Option<&OsStr>,
    home_env: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(raw) = explicit_env
        && !raw.is_empty()
    {
        let candidate = PathBuf::from(raw);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        return None;
    }

    if let Some(home) = home_env
        && !home.is_empty()
    {
        let local_bin = PathBuf::from(home).join(".local").join("bin").join("iets");
        if is_executable_file(&local_bin) {
            return Some(local_bin);
        }
    }

    if let Some(path_var) = path_env {
        for dir in env::split_paths(path_var) {
            let candidate = dir.join("iets");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn require_iets_bin() -> Result<PathBuf, RunError> {
    resolve_iets_bin().ok_or_else(|| {
        RunError::Internal(
            "iets binary not found (checked $IETS_BIN, $HOME/.local/bin/iets, and $PATH). \
             Install numtide/iets or set IETS_BIN=/path/to/iets"
                .to_string(),
        )
    })
}

/// Evaluate a flake `devShell` into a cacheable [`FlakeDevShellLock`], daemon-free first.
///
/// 1. **Daemon-free cold path** ([`eval_devshell_via_iets_dump_drvs`]): runs `iets plumbing resolve
///    --prefixes dev-shell --dump-drvs <tmpdir> <installable>`, parses the dumped root `.drv` ATerm
///    with `nix_compat`, resolves every input derivation output, and (when `stdenv` is materialized
///    locally) captures the full `stdenv/setup` environment.
/// 2. **Legacy fallback**: when the cold path fails, invokes `iets print-dev-env --json [--builder
///    <grpc_store_url>] <installable>` (which needs a Nix daemon or remote builder) and parses JSON
///    or bash script output.
///
/// Both paths strip Nix sandbox variables (such as `HOME=/homeless-shelter`, `NIX_BUILD_TOP`,
/// `TMPDIR`), compute `flake_lock_blake3` from `project_dir/flake.lock` when present, and collect
/// all referenced `/nix/store/<hash>-<name>` paths.
pub fn eval_devshell_via_iets(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
    grpc_store_url: Option<&str>,
) -> Result<FlakeDevShellLock, RunError> {
    let iets_bin = require_iets_bin()?;
    validate_system(system)?;

    let plan = build_devshell_resolve_plan(name, system, host_nix_system().as_deref())?;
    let (resolved_name, installable) = build_devshell_installable(name, system)?;
    let print_dev_env_args = build_print_dev_env_args(&installable, grpc_store_url)?;
    let flake_lock_bytes = read_optional_flake_lock(project_dir)?;

    let resolve_err =
        match resolve_devshell_lock_with_plan(&iets_bin, project_dir, &plan, system, flake_lock_bytes.as_deref()) {
            Ok(lock) => return Ok(lock),
            Err(err) => err,
        };

    let output = run_iets_command(&iets_bin, &print_dev_env_args, project_dir, "print-dev-env").map_err(|pde_err| {
        RunError::Eval(format!(
            "daemon-free iets plumbing resolve failed: {resolve_err}; legacy iets print-dev-env fallback failed: {pde_err}"
        ))
    })?;
    parse_iets_print_dev_env_output(&output.stdout, &resolved_name, system, flake_lock_bytes.as_deref())
}

/// Evaluate a flake `devShell` with ZERO Nix daemon via
/// `iets plumbing resolve --prefixes <dev-shell|none> --dump-drvs <tmpdir> <installable>`.
///
/// The root `.drv` and its input derivations are read from the dump directory (falling back to
/// `/nix/store/<basename>` when already present there) and parsed via
/// `nix_compat::derivation::Derivation::from_aterm_bytes`. The lock is built from the derivation
/// environment (non-internal variables, `shellHook`, and `<pkg>/bin` PATH entries for every
/// `nativeBuildInputs`/`buildInputs`/`propagatedBuildInputs`/`packages`/`depsBuildBuild`/
/// `depsHostHost` package). When the `stdenv` output and the builder `bash` are present in
/// `/nix/store` or the unprivileged user store, `stdenv/setup` is additionally sourced in a
/// cleared environment (inside the user-store overlay when needed) to capture setup-hook exports
/// (`PKG_CONFIG_PATH`, `CC`, `NIX_CFLAGS_COMPILE`, ...); any capture failure falls back cleanly to
/// the ATerm-derived lock.
pub fn eval_devshell_via_iets_dump_drvs(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
) -> Result<FlakeDevShellLock, RunError> {
    let iets_bin = require_iets_bin()?;
    validate_system(system)?;
    let plan = build_devshell_resolve_plan(name, system, host_nix_system().as_deref())?;
    let flake_lock_bytes = read_optional_flake_lock(project_dir)?;
    resolve_devshell_lock_with_plan(&iets_bin, project_dir, &plan, system, flake_lock_bytes.as_deref())
}

/// Build a [`FlakeDevShellLock`] purely from `iets plumbing resolve --dump-drvs` output: the root
/// devShell derivation `root_drv_path` (an absolute `/nix/store/<hash>-<name>.drv` path) and the
/// `dump_dir` holding its ATerm closure. Performs no process execution (no `stdenv/setup`
/// capture), so the result is deterministic for a given derivation closure.
pub fn devshell_lock_from_dumped_drvs(
    dump_dir: &Path,
    root_drv_path: &str,
    name: &str,
    system: &str,
    flake_lock_bytes: Option<&[u8]>,
) -> Result<FlakeDevShellLock, RunError> {
    validate_devshell_name(name).map_err(RunError::from)?;
    validate_system(system)?;
    let parsed = parse_dumped_devshell_drv(dump_dir, root_drv_path)?;
    let mut lock = build_aterm_devshell_lock(&parsed, name, system, flake_lock_bytes)?;
    sanitize_devshell_lock(&mut lock);
    Ok(lock)
}

/// Evaluate an inline Nix expression locally via `iets eval [--json|--raw] --expr <expr>`
/// and return stdout.
pub fn eval_expr_via_iets(expr: &str, json: bool, raw: bool, cwd: &Path) -> Result<String, RunError> {
    if expr.trim().is_empty() {
        return Err(RunError::Eval("iets eval expression must not be empty".to_string()));
    }
    if expr.contains('\0') {
        return Err(RunError::Eval("iets eval expression must not contain NUL bytes".to_string()));
    }
    if json && raw {
        return Err(RunError::Eval("iets eval options --json and --raw are mutually exclusive".to_string()));
    }

    let iets_bin = require_iets_bin()?;
    let args = build_eval_expr_args(expr, json, raw);
    let output = run_iets_command(&iets_bin, &args, cwd, "eval")?;
    utf8_stdout(output.stdout, "iets eval")
}

/// Evaluate a flake attribute reference via `iets eval [--json|--raw] <flake_ref>`
/// and return stdout.
pub fn eval_flake_attr_via_iets(flake_ref: &str, json: bool, raw: bool, cwd: &Path) -> Result<String, RunError> {
    validate_target_arg(flake_ref, "flake reference")?;
    if json && raw {
        return Err(RunError::Eval("iets eval options --json and --raw are mutually exclusive".to_string()));
    }

    let iets_bin = require_iets_bin()?;
    let args = build_eval_flake_args(flake_ref, json, raw);
    let output = run_iets_command(&iets_bin, &args, cwd, "eval")?;
    utf8_stdout(output.stdout, "iets eval")
}

/// Instantiate a Nix target (flake reference or `.nix` file) via `iets plumbing resolve`
/// without requiring a running Nix daemon, returning the resolved `.drv` path(s) for
/// Mantle's builder.
pub fn instantiate_via_iets(target: &str, cwd: &Path) -> Result<Vec<PathBuf>, RunError> {
    validate_target_arg(target, "instantiate target")?;
    let iets_bin = require_iets_bin()?;
    let args = build_instantiate_args(target, None);
    let output = run_iets_command(&iets_bin, &args, cwd, "plumbing resolve")?;
    parse_instantiate_output(&output.stdout, target)
}

/// Instantiate a Nix target via `iets plumbing resolve --dump-drvs <dump_drvs_dir>` so all
/// evaluated `.drv` ATerm files are also written to `dump_drvs_dir` without writing to
/// `/nix/store`.
pub fn instantiate_with_dump_dir_via_iets(
    target: &str,
    dump_drvs_dir: &Path,
    cwd: &Path,
) -> Result<Vec<PathBuf>, RunError> {
    validate_target_arg(target, "instantiate target")?;
    let iets_bin = require_iets_bin()?;
    let args = build_instantiate_args(target, Some(dump_drvs_dir));
    let output = run_iets_command(&iets_bin, &args, cwd, "plumbing resolve")?;
    parse_instantiate_output(&output.stdout, target)
}

/// Parse `iets print-dev-env` stdout bytes (either `--json` JSON or bash script output)
/// into a sanitized [`FlakeDevShellLock`].
pub fn parse_iets_print_dev_env_output(
    bytes: &[u8],
    name: &str,
    system: &str,
    flake_lock_bytes: Option<&[u8]>,
) -> Result<FlakeDevShellLock, RunError> {
    validate_devshell_name(name).map_err(RunError::from)?;
    validate_system(system)?;
    if bytes.len() > MAX_PRINT_DEV_ENV_BYTES {
        return Err(RunError::Eval(format!(
            "iets print-dev-env output ({} bytes) exceeds limit of {MAX_PRINT_DEV_ENV_BYTES} bytes",
            bytes.len()
        )));
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|err| RunError::Eval(format!("iets print-dev-env output is not valid UTF-8: {err}")))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(RunError::Eval("iets print-dev-env produced empty output".to_string()));
    }

    let mut lock = if trimmed.starts_with('{') {
        import_from_nix_print_dev_env_json(bytes, name, system, flake_lock_bytes).map_err(RunError::from)?
    } else {
        parse_print_dev_env_bash(text, name, system, flake_lock_bytes)?
    };

    sanitize_devshell_lock(&mut lock);
    Ok(lock)
}

// ── Daemon-free `plumbing resolve --dump-drvs` devShell pipeline ─────────────

/// How a devShell selector maps onto an `iets plumbing resolve` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DevShellResolvePlan {
    name: String,
    prefixes: &'static str,
    installable: String,
}

/// Root devShell derivation parsed from a `--dump-drvs` directory.
#[derive(Debug, Clone, Default)]
struct ParsedDevShellDrv {
    root_drv_path: String,
    builder: String,
    /// Flattened derivation environment (structured-attrs `__json` expanded).
    env: BTreeMap<String, String>,
    structured_attrs: bool,
    output_names: BTreeSet<String>,
    root_output_paths: BTreeSet<String>,
    /// Output store paths of every `(input_drv, outputs)` pair of the root derivation.
    input_output_paths: BTreeSet<String>,
    /// Plain `inputSrcs` store paths of the root derivation.
    input_sources: BTreeSet<String>,
}

/// Environment captured by sourcing `stdenv/setup` in a cleared bash environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StdenvSetupCapture {
    env: BTreeMap<String, String>,
    path_entries: Vec<PathBuf>,
}

fn host_nix_system() -> Option<String> {
    let arch = match env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "x86" => "i686",
        "riscv64" => "riscv64",
        _ => return None,
    };
    let os = match env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        _ => return None,
    };
    Some(format!("{arch}-{os}"))
}

fn build_devshell_resolve_plan(
    name: Option<&str>,
    system: &str,
    host_system: Option<&str>,
) -> Result<DevShellResolvePlan, RunError> {
    validate_system(system)?;
    let is_host = host_system == Some(system);
    let default_plan = |loc: &str| {
        if is_host {
            DevShellResolvePlan {
                name: DEFAULT_DEVSHELL_NAME.to_string(),
                prefixes: RESOLVE_PREFIXES_DEV_SHELL,
                installable: loc.to_string(),
            }
        } else {
            DevShellResolvePlan {
                name: DEFAULT_DEVSHELL_NAME.to_string(),
                prefixes: RESOLVE_PREFIXES_NONE,
                installable: format!("{loc}#devShells.{system}.{DEFAULT_DEVSHELL_NAME}"),
            }
        }
    };

    let raw = name.map(str::trim).filter(|s| !s.is_empty());
    match raw {
        None => Ok(default_plan(".")),
        Some(spec) if spec == DEFAULT_DEVSHELL_NAME => Ok(default_plan(".")),
        Some(spec) => {
            if let Some((loc, frag)) = spec.split_once('#') {
                validate_target_arg(spec, "devShell flake reference")?;
                let loc = if loc.is_empty() { "." } else { loc };
                if frag.is_empty() {
                    return Ok(default_plan(loc));
                }
                let derived_name = frag.rsplit('.').next().filter(|s| !s.is_empty()).unwrap_or(DEFAULT_DEVSHELL_NAME);
                validate_devshell_name(derived_name).map_err(RunError::from)?;
                Ok(DevShellResolvePlan {
                    name: derived_name.to_string(),
                    prefixes: RESOLVE_PREFIXES_DEV_SHELL,
                    installable: format!("{loc}#{frag}"),
                })
            } else {
                validate_devshell_name(spec).map_err(RunError::from)?;
                if is_host {
                    Ok(DevShellResolvePlan {
                        name: spec.to_string(),
                        prefixes: RESOLVE_PREFIXES_DEV_SHELL,
                        installable: format!(".#{spec}"),
                    })
                } else {
                    Ok(DevShellResolvePlan {
                        name: spec.to_string(),
                        prefixes: RESOLVE_PREFIXES_NONE,
                        installable: format!(".#devShells.{system}.{spec}"),
                    })
                }
            }
        }
    }
}

fn build_resolve_devshell_args(plan: &DevShellResolvePlan, dump_drvs_dir: &Path) -> Vec<OsString> {
    vec![
        OsString::from("plumbing"),
        OsString::from("resolve"),
        OsString::from("--prefixes"),
        OsString::from(plan.prefixes),
        OsString::from("--dump-drvs"),
        dump_drvs_dir.as_os_str().to_os_string(),
        OsString::from(&plan.installable),
    ]
}

fn resolve_devshell_lock_with_plan(
    iets_bin: &Path,
    project_dir: &Path,
    plan: &DevShellResolvePlan,
    system: &str,
    flake_lock_bytes: Option<&[u8]>,
) -> Result<FlakeDevShellLock, RunError> {
    let dump_dir = tempfile::Builder::new()
        .prefix("mantle-iets-drvs-")
        .tempdir()
        .map_err(|err| RunError::Internal(format!("failed to create iets --dump-drvs tempdir: {err}")))?;
    let args = build_resolve_devshell_args(plan, dump_dir.path());
    let output = run_iets_command(iets_bin, &args, project_dir, "plumbing resolve")?;
    let roots = parse_instantiate_output(&output.stdout, &plan.installable)?;
    let root = roots
        .first()
        .and_then(|p| p.to_str())
        .ok_or_else(|| {
            RunError::Eval(format!("iets plumbing resolve returned no usable root for '{}'", plan.installable))
        })?
        .to_string();

    devshell_lock_from_drv_dump_with_capture(
        project_dir,
        dump_dir.path(),
        &root,
        &plan.name,
        system,
        flake_lock_bytes,
        DrvDumpCaptureOptions::default(),
    )
}

/// Optional realisation and user-store overlay configuration for
/// [`devshell_lock_from_drv_dump_with_capture`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DrvDumpCaptureOptions<'a> {
    pub realise: Option<&'a RealiseOptions>,
    pub user_store: Option<&'a Path>,
}

/// Build a [`FlakeDevShellLock`] from a directory of dumped `.drv` ATerms (root `root_drv` plus
/// its direct input derivations, falling back to `/nix/store/<basename>`), then capture the
/// `stdenv/setup` environment when its inputs exist locally.
///
/// Pipeline: parse → ATerm lock → optional online realisation (`options.realise = Some`) → offline
/// `stdenv/setup` capture → merge → sanitize. Realisation and capture are best-effort: a failed
/// or partial substitution (e.g. an uncached rust-overlay toolchain FOD) only logs a warning and
/// keeps the drv-exact ATerm lock, so callers never lose an exactly-evaluated devShell.
pub(crate) fn devshell_lock_from_drv_dump_with_capture(
    project_dir: &Path,
    dump_dir: &Path,
    root_drv: &str,
    name: &str,
    system: &str,
    lock_bytes: Option<&[u8]>,
    options: DrvDumpCaptureOptions<'_>,
) -> Result<FlakeDevShellLock, RunError> {
    let parsed = parse_dumped_devshell_drv(dump_dir, root_drv)?;
    let mut lock = build_aterm_devshell_lock(&parsed, name, system, lock_bytes)?;
    if let Some(opts) = options.realise {
        match ensure_devshell_store_paths_materialized(project_dir, &lock, opts) {
            Ok(report) if !report.missing_unresolved.is_empty() => eprintln!(
                "mantle: devShell '{name}' realise left {} store path(s) unresolved; keeping drv-exact lock",
                report.missing_unresolved.len()
            ),
            Ok(_) => {}
            Err(err) => eprintln!("mantle: devShell '{name}' realise warning (keeping drv-exact lock): {err}"),
        }
    }
    let effective_user_store =
        options.user_store.or_else(|| options.realise.and_then(|opts| opts.user_store_dir.as_deref()));
    match capture_stdenv_setup_env(project_dir, &parsed, effective_user_store) {
        Ok(Some(capture)) => {
            merge_stdenv_capture(&mut lock, capture, effective_user_store)?;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                devshell = name,
                error = %err,
                "stdenv/setup capture failed; keeping drv-exact ATerm lock"
            );
            eprintln!("mantle: devShell '{name}' stdenv/setup capture warning (keeping drv-exact lock): {err}");
        }
    }
    sanitize_devshell_lock(&mut lock);
    Ok(lock)
}

fn drv_parse_error_summary(err: &nix_compat::derivation::ParserError<&[u8]>) -> String {
    match err {
        nix_compat::derivation::ParserError::Parser(nom_err) => format!("parse error ({:?})", nom_err.code),
        nix_compat::derivation::ParserError::Incomplete => "premature EOF".to_string(),
        nix_compat::derivation::ParserError::Validation(inner) => format!("validation error: {inner}"),
    }
}

fn read_dumped_drv(dump_dir: &Path, drv_path: &str) -> Result<Derivation, RunError> {
    let basename = drv_path
        .strip_prefix(NIX_STORE_PREFIX)
        .filter(|b| {
            b.len() > NIX_DERIVATION_SUFFIX.len()
                && b.ends_with(NIX_DERIVATION_SUFFIX)
                && !b.starts_with('.')
                && !b.contains(['/', '\\', '\0', '\n', '\r'])
        })
        .ok_or_else(|| RunError::Eval(format!("invalid derivation path '{drv_path}'")))?;

    let dumped = dump_dir.join(basename);
    let candidate = if dumped.symlink_metadata().is_ok_and(|meta| meta.file_type().is_file()) {
        dumped
    } else {
        let in_store = Path::new(NIX_STORE_PREFIX).join(basename);
        if in_store.symlink_metadata().is_ok_and(|meta| meta.file_type().is_file()) {
            in_store
        } else {
            return Err(RunError::Eval(format!(
                "derivation '{drv_path}' not found in iets dump dir '{}' or {NIX_STORE_PREFIX}",
                dump_dir.display()
            )));
        }
    };

    let meta = fs::symlink_metadata(&candidate)
        .map_err(|err| RunError::Internal(format!("failed to stat '{}': {err}", candidate.display())))?;
    if usize::try_from(meta.len()).unwrap_or(usize::MAX) > MAX_DRV_BYTES {
        return Err(RunError::Eval(format!(
            "derivation '{}' exceeds limit of {MAX_DRV_BYTES} bytes",
            candidate.display()
        )));
    }
    let bytes = fs::read(&candidate)
        .map_err(|err| RunError::Internal(format!("failed to read '{}': {err}", candidate.display())))?;
    Derivation::from_aterm_bytes(&bytes).map_err(|err| {
        RunError::Eval(format!(
            "failed to parse derivation ATerm '{}': {}",
            candidate.display(),
            drv_parse_error_summary(&err)
        ))
    })
}

fn flatten_json_array_parts(items: &[serde_json::Value], depth: usize, parts: &mut Vec<String>) -> Option<()> {
    if depth > MAX_JSON_ARRAY_DEPTH {
        return None;
    }
    for item in items {
        match item {
            serde_json::Value::String(s) => {
                if !s.is_empty() {
                    parts.push(s.clone());
                }
            }
            serde_json::Value::Number(n) => parts.push(n.to_string()),
            serde_json::Value::Bool(true) => parts.push("1".to_string()),
            serde_json::Value::Bool(false) | serde_json::Value::Null => {}
            serde_json::Value::Array(nested) => flatten_json_array_parts(nested, depth + 1, parts)?,
            serde_json::Value::Object(_) => return None,
        }
    }
    Some(())
}

fn json_value_to_env_string(value: &serde_json::Value, array_separator: &str) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Bool(b) => Some(if *b { "1".to_string() } else { String::new() }),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Null => Some(String::new()),
        serde_json::Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            flatten_json_array_parts(items, 0, &mut parts)?;
            Some(parts.join(array_separator))
        }
        serde_json::Value::Object(_) => None,
    }
}

fn flatten_derivation_env(drv: &Derivation) -> Result<(BTreeMap<String, String>, bool), RunError> {
    let mut env = BTreeMap::new();
    for (key, val) in &drv.environment {
        env.insert(key.clone(), String::from_utf8_lossy(&val[..]).into_owned());
    }
    let Some(json_text) = env.remove(STRUCTURED_ATTRS_JSON_KEY) else {
        return Ok((env, false));
    };
    let value: serde_json::Value = serde_json::from_str(&json_text)
        .map_err(|err| RunError::Eval(format!("invalid structured-attrs __json in devShell derivation: {err}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| RunError::Eval("structured-attrs __json is not a JSON object".to_string()))?;
    for (key, val) in obj {
        let sep = match key.as_str() {
            "PATH" => ":",
            "shellHook" => "\n",
            _ => " ",
        };
        if let Some(s) = json_value_to_env_string(val, sep) {
            env.insert(key.clone(), s);
        }
    }
    Ok((env, true))
}

fn parse_dumped_devshell_drv(dump_dir: &Path, root_drv_path: &str) -> Result<ParsedDevShellDrv, RunError> {
    let drv = read_dumped_drv(dump_dir, root_drv_path)?;
    let (env, structured_attrs) = flatten_derivation_env(&drv)?;

    let mut root_output_paths = BTreeSet::new();
    for output in drv.outputs.values() {
        let path = output.path_str();
        if !path.is_empty() {
            root_output_paths.insert(path.into_owned());
        }
    }

    let mut input_output_paths = BTreeSet::new();
    for (sub_drv_path, out_names) in &drv.input_derivations {
        let sub_abs = sub_drv_path.to_absolute_path();
        let sub_drv = read_dumped_drv(dump_dir, &sub_abs)?;
        for out_name in out_names {
            let output = sub_drv.outputs.get(out_name).ok_or_else(|| {
                RunError::Eval(format!("input derivation '{sub_abs}' has no output named '{out_name}'"))
            })?;
            let path = output.path_str();
            if path.is_empty() {
                continue; // floating content-addressed output: path unknown until built
            }
            if !input_output_paths.contains(path.as_ref()) && input_output_paths.len() >= MAX_STORE_PATHS {
                return Err(RunError::Eval(format!("devShell input output count exceeds limit of {MAX_STORE_PATHS}")));
            }
            input_output_paths.insert(path.into_owned());
        }
    }

    let input_sources = drv.input_sources.iter().map(|p| p.to_absolute_path()).collect();

    Ok(ParsedDevShellDrv {
        root_drv_path: root_drv_path.to_string(),
        builder: drv.builder.clone(),
        env,
        structured_attrs,
        output_names: drv.outputs.keys().cloned().collect(),
        root_output_paths,
        input_output_paths,
        input_sources,
    })
}

fn is_valid_env_identifier(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// First `/nix/store/<hash>-<name>` root contained in `text`, if any.
fn store_path_root(text: &str) -> Option<String> {
    next_nix_store_path_span(text, 0).map(|(start, end)| text[start..end].to_string())
}

fn push_path_entry(entry: &str, entries: &mut Vec<PathBuf>, seen: &mut BTreeSet<String>) -> Result<(), RunError> {
    let trimmed = entry.trim();
    if crate::flake_devshell_bridge::is_nix_sandbox_path_entry(trimmed)
        || trimmed.starts_with('$')
        || trimmed.starts_with(NIX_HOMELESS_SHELTER)
    {
        return Ok(());
    }
    if seen.insert(trimmed.to_string()) {
        if entries.len() >= MAX_PATH_ENTRIES {
            return Err(RunError::Eval(format!("devShell PATH entry count exceeds limit of {MAX_PATH_ENTRIES}")));
        }
        entries.push(PathBuf::from(trimmed));
    }
    Ok(())
}

fn devshell_bin_path_entries(env: &BTreeMap<String, String>) -> Result<Vec<PathBuf>, RunError> {
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for key in DEVSHELL_BIN_INPUT_KEYS {
        let Some(val) = env.get(*key) else {
            continue;
        };
        for raw_token in val.split_whitespace() {
            let token = raw_token.trim_end_matches('/');
            if let Some(root) = store_path_root(token)
                && root == token
            {
                push_path_entry(&format!("{root}/bin"), &mut entries, &mut seen)?;
            }
        }
    }
    Ok(entries)
}

fn build_aterm_devshell_lock(
    parsed: &ParsedDevShellDrv,
    name: &str,
    system: &str,
    flake_lock_bytes: Option<&[u8]>,
) -> Result<FlakeDevShellLock, RunError> {
    let mut env = BTreeMap::new();
    let mut hook = None;
    let mut path_entries = devshell_bin_path_entries(&parsed.env)?;
    let mut path_seen: BTreeSet<String> = path_entries.iter().map(|p| p.to_string_lossy().into_owned()).collect();

    for (key, val) in &parsed.env {
        if key == "shellHook" {
            if !val.trim().is_empty() {
                hook = Some(val.clone());
            }
            continue;
        }
        if key == "PATH" {
            for seg in val.split(':') {
                push_path_entry(seg.trim(), &mut path_entries, &mut path_seen)?;
            }
            continue;
        }
        if key.starts_with("__")
            || !is_valid_env_identifier(key)
            || parsed.output_names.contains(key)
            || is_nix_sandbox_internal_var(key, val)
            || is_sandbox_transient_var(key)
        {
            continue;
        }
        if env.len() >= MAX_ENV_VARS {
            return Err(RunError::Eval(format!("devShell env var count exceeds limit of {MAX_ENV_VARS}")));
        }
        env.insert(key.clone(), val.clone());
    }

    let mut lock = FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: name.to_string(),
        system: system.to_string(),
        flake_lock_blake3: flake_lock_bytes.map(hash_flake_lock_bytes),
        drv_path: Some(parsed.root_drv_path.clone()),
        store_paths: Vec::new(),
        sidecar: ShellSidecar {
            version: SUPPORTED_SIDECAR_VERSION,
            env,
            path_entries,
            hook,
        },
    };
    recompute_devshell_store_paths(&mut lock, parsed)?;
    Ok(lock)
}

/// `store_paths` = `input_sources` + every resolved input-derivation output + every store path
/// referenced by the retained env, PATH entries, and `shellHook`, minus the root devShell's own
/// never-built outputs.
fn recompute_devshell_store_paths(lock: &mut FlakeDevShellLock, parsed: &ParsedDevShellDrv) -> Result<(), RunError> {
    let mut store_paths: BTreeSet<String> = parsed.input_sources.clone();
    store_paths.extend(parsed.input_output_paths.iter().cloned());
    for val in lock.sidecar.env.values() {
        scan_nix_store_paths(val, &mut store_paths)?;
    }
    for entry in &lock.sidecar.path_entries {
        scan_nix_store_paths(&entry.to_string_lossy(), &mut store_paths)?;
    }
    if let Some(hook) = &lock.sidecar.hook {
        scan_nix_store_paths(hook, &mut store_paths)?;
    }
    for root_out in &parsed.root_output_paths {
        store_paths.remove(root_out);
    }
    if store_paths.len() > MAX_STORE_PATHS {
        return Err(RunError::Eval(format!("devShell store_paths count exceeds limit of {MAX_STORE_PATHS}")));
    }
    lock.store_paths = store_paths.into_iter().collect();
    Ok(())
}

/// Probe `/nix/store` and `user_store` for `stdenv`, `builder_root`, `input_output_paths`,
/// `input_sources`, and stdenv input-list env vars. Returns `Ok(None)` only when `stdenv` or
/// `builder_root` is missing from both stores; missing non-stdenv inputs do not abort capture,
/// while any path resolved from `user_store` (including glue-materialized `input_sources`) sets
/// `report.used_user_store`.
fn probe_stdenv_capture_store_paths(
    project_dir: &Path,
    parsed: &ParsedDevShellDrv,
    stdenv: &str,
    builder_root: &str,
    user_store: Option<&Path>,
) -> Result<Option<crate::devshell_realise::RealiseReport>, RunError> {
    let mut required_paths = BTreeSet::new();
    required_paths.insert(stdenv.to_string());
    required_paths.insert(builder_root.to_string());
    required_paths.extend(parsed.input_output_paths.iter().cloned());
    required_paths.extend(parsed.input_sources.iter().cloned());
    for key in STDENV_CAPTURE_INPUT_LIST_KEYS {
        if let Some(val) = parsed.env.get(*key) {
            scan_nix_store_paths(val, &mut required_paths)?;
        }
    }
    for root_out in &parsed.root_output_paths {
        required_paths.remove(root_out);
    }

    let probe = FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: DEFAULT_DEVSHELL_NAME.to_string(),
        system: String::new(),
        flake_lock_blake3: None,
        drv_path: None,
        store_paths: required_paths.into_iter().collect(),
        sidecar: ShellSidecar {
            version: SUPPORTED_SIDECAR_VERSION,
            env: BTreeMap::new(),
            path_entries: Vec::new(),
            hook: None,
        },
    };
    let user_store_dir = user_store.map(Path::to_path_buf).unwrap_or_else(default_user_store_dir);
    let opts = RealiseOptions {
        store_prefix: NIX_STORE_PREFIX.trim_end_matches('/').to_string(),
        substituters: Vec::new(),
        trusted_public_keys: Vec::new(),
        gc_root_dir: None,
        user_store_dir: Some(user_store_dir),
        offline: true,
        verbose: false,
    };
    let report = ensure_devshell_store_paths_materialized(project_dir, &probe, &opts)?;
    if report.missing_unresolved.iter().any(|p| p == stdenv || p == builder_root) {
        return Ok(None);
    }
    Ok(Some(report))
}

/// Returns `true` when `store_path` exists on disk in `/nix/store` or in `user_store`.
fn is_store_path_materialized(store_path: &str, user_store: Option<&Path>) -> bool {
    if Path::new(store_path).exists() {
        return true;
    }
    let Some(usd) = user_store else {
        return false;
    };
    let Some(rel) = store_path.strip_prefix(NIX_STORE_PREFIX) else {
        return false;
    };
    if rel.is_empty() || rel.starts_with('.') {
        return false;
    }
    let rel_path = Path::new(rel);
    if rel_path.components().any(|c| !matches!(c, Component::Normal(_))) {
        return false;
    }
    usd.join(rel_path).symlink_metadata().is_ok()
}

/// Filter out unmaterialized `/nix/store/...` entries from stdenv input-list variables so
/// `$stdenv/setup::findInputs` succeeds on partial materializations (e.g. uncached local flake
/// derivations) while the ATerm lock still preserves their `<pkg>/bin` entries and `store_paths`.
fn filter_materialized_stdenv_inputs(env: &mut BTreeMap<String, String>, user_store: Option<&Path>) {
    for key in STDENV_CAPTURE_INPUT_LIST_KEYS {
        let Some(raw) = env.get(*key) else {
            continue;
        };
        let mut retained = Vec::new();
        let mut omitted = 0usize;
        for token in raw.split_whitespace() {
            if store_path_root(token).is_some() && !is_store_path_materialized(token, user_store) {
                omitted = omitted.saturating_add(1);
                tracing::debug!(
                    env_key = *key,
                    store_path = token,
                    "omitting unmaterialized input from stdenv/setup capture env"
                );
                continue;
            }
            retained.push(token);
        }
        if omitted > 0 {
            env.insert((*key).to_string(), retained.join(" "));
        }
    }
}

fn build_stdenv_capture_env(
    parsed: &ParsedDevShellDrv,
    build_top: &Path,
    outputs_dir: &Path,
    capture_path: &Path,
    log_path: &Path,
    user_store: Option<&Path>,
) -> BTreeMap<String, String> {
    let build_top_str = build_top.to_string_lossy().into_owned();
    let mut env = parsed.env.clone();
    filter_materialized_stdenv_inputs(&mut env, user_store);
    for key in ["NIX_BUILD_TOP", "TMPDIR", "TEMPDIR", "TMP", "TEMP"] {
        env.insert(key.to_string(), build_top_str.clone());
    }
    env.insert("HOME".to_string(), NIX_HOMELESS_SHELTER.to_string());
    env.insert("PATH".to_string(), NIX_PATH_NOT_SET_SENTINEL.to_string());
    env.insert("NIX_STORE".to_string(), NIX_STORE_PREFIX.trim_end_matches('/').to_string());
    env.insert("NIX_BUILD_CORES".to_string(), "1".to_string());
    for out_name in &parsed.output_names {
        env.insert(out_name.clone(), outputs_dir.join(out_name).to_string_lossy().into_owned());
    }
    env.insert(format!("{CAPTURE_VAR_PREFIX}CAPTURE_OUT"), capture_path.to_string_lossy().into_owned());
    env.insert(format!("{CAPTURE_VAR_PREFIX}CAPTURE_LOG"), log_path.to_string_lossy().into_owned());
    env
}

fn run_stdenv_capture_command(
    overlay_store: Option<&Path>,
    builder: &str,
    args: &[OsString],
    env: &BTreeMap<String, String>,
    build_top: &Path,
) -> Result<i32, RunError> {
    if let Some(store_dir) = overlay_store {
        return crate::nixpkgs_adhoc::exec_in_user_store_overlay_with_options(
            store_dir,
            NIX_STORE_PREFIX.trim_end_matches('/'),
            Path::new(builder),
            args,
            env,
            crate::nixpkgs_adhoc::OverlayExecOptions {
                current_dir: Some(build_top),
                env_mode: crate::nixpkgs_adhoc::OverlayEnvMode::Clear,
                stdio: crate::nixpkgs_adhoc::OverlayStdioMode::Null,
            },
        );
    }
    let status = Command::new(builder)
        .args(args)
        .env_clear()
        .envs(env)
        .current_dir(build_top)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|err| RunError::Internal(format!("failed to spawn '{builder}' for stdenv capture: {err}")))?;
    Ok(status.code().unwrap_or(1))
}

/// Source `$stdenv/setup` in a cleared environment seeded from the derivation env and capture
/// every exported variable. Returns `Ok(None)` for structured-attrs derivations or when `stdenv`
/// or the builder `bash` is absent from both `/nix/store` and the unprivileged user store.
/// Supports partial materialization: missing non-stdenv inputs do not abort capture (they are
/// omitted from capture-only input lists while retained in the ATerm lock), and
/// `input_output_paths` plus `input_sources` are probed so glue-materialized files in
/// `user_store` activate the user-store overlay even when `stdenv` and `bash` live in `/nix/store`.
fn capture_stdenv_setup_env(
    project_dir: &Path,
    parsed: &ParsedDevShellDrv,
    user_store: Option<&Path>,
) -> Result<Option<StdenvSetupCapture>, RunError> {
    if parsed.structured_attrs {
        return Ok(None);
    }
    let Some(stdenv) = parsed.env.get("stdenv").and_then(|s| store_path_root(s).filter(|r| r == s)) else {
        return Ok(None);
    };
    let builder = parsed.builder.as_str();
    let Some(builder_root) = store_path_root(builder) else {
        return Ok(None);
    };
    if !builder.ends_with("/bash") {
        return Ok(None);
    }
    let effective_user_store = user_store.map(Path::to_path_buf).unwrap_or_else(default_user_store_dir);
    let Some(report) =
        probe_stdenv_capture_store_paths(project_dir, parsed, &stdenv, &builder_root, Some(&effective_user_store))?
    else {
        return Ok(None);
    };

    let scratch = tempfile::Builder::new()
        .prefix("mantle-stdenv-capture-")
        .tempdir()
        .map_err(|err| RunError::Internal(format!("failed to create stdenv capture tempdir: {err}")))?;
    let build_top = scratch.path().join("build");
    let outputs_dir = scratch.path().join("outputs");
    fs::create_dir_all(&build_top)
        .map_err(|err| RunError::Internal(format!("failed to create '{}': {err}", build_top.display())))?;
    let capture_path = scratch.path().join("capture.env0");
    let log_path = scratch.path().join("capture.log");
    let env = build_stdenv_capture_env(
        parsed,
        &build_top,
        &outputs_dir,
        &capture_path,
        &log_path,
        Some(&effective_user_store),
    );
    let args = vec![OsString::from("-c"), OsString::from(STDENV_SETUP_CAPTURE_SCRIPT)];
    let overlay_store = report.user_store_dir.as_deref().filter(|_| report.used_user_store);
    let code = run_stdenv_capture_command(overlay_store, builder, &args, &env, &build_top)?;
    if code != 0 {
        let log = fs::read(&log_path).unwrap_or_default();
        return Err(RunError::Eval(format!("stdenv/setup capture exited with {code}: {}", truncate_stderr(&log))));
    }

    let bytes = fs::read(&capture_path)
        .map_err(|err| RunError::Internal(format!("failed to read '{}': {err}", capture_path.display())))?;
    let scratch_marker = scratch.path().to_string_lossy().into_owned();
    parse_stdenv_setup_capture(&bytes, &scratch_marker, &parsed.output_names).map(Some)
}

/// Parse NUL-separated `KEY=VALUE` records emitted by [`STDENV_SETUP_CAPTURE_SCRIPT`], dropping
/// capture plumbing, sandbox internals, and anything pointing into the scratch directory.
fn parse_stdenv_setup_capture(
    bytes: &[u8],
    scratch_marker: &str,
    output_names: &BTreeSet<String>,
) -> Result<StdenvSetupCapture, RunError> {
    if bytes.len() > MAX_PRINT_DEV_ENV_BYTES {
        return Err(RunError::Eval(format!(
            "stdenv/setup capture ({} bytes) exceeds limit of {MAX_PRINT_DEV_ENV_BYTES} bytes",
            bytes.len()
        )));
    }
    let mut capture = StdenvSetupCapture::default();
    let mut path_seen = BTreeSet::new();
    for record in bytes.split(|b| *b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let Some((key, val)) = text.split_once('=') else {
            continue;
        };
        let in_scratch = |s: &str| !scratch_marker.is_empty() && s.contains(scratch_marker);
        if !is_valid_env_identifier(key)
            || key.starts_with(CAPTURE_VAR_PREFIX)
            || key == "shellHook"
            || output_names.contains(key)
        {
            continue;
        }
        if key == "PATH" {
            for seg in val.split(':').map(str::trim).filter(|s| !in_scratch(s)) {
                push_path_entry(seg, &mut capture.path_entries, &mut path_seen)?;
            }
            continue;
        }
        if in_scratch(val) {
            continue;
        }
        if key.starts_with("__") || is_nix_sandbox_internal_var(key, val) || is_sandbox_transient_var(key) {
            continue;
        }
        if capture.env.len() >= MAX_ENV_VARS {
            return Err(RunError::Eval(format!("stdenv/setup capture env var count exceeds limit of {MAX_ENV_VARS}")));
        }
        capture.env.insert(key.to_string(), val.to_string());
    }
    Ok(capture)
}

/// Returns `true` when `entry` is `<pkg>/bin` for a Nix store root `<pkg>` that is already
/// materialized on disk (in `/nix/store` or `user_store`) yet has no `bin/` directory (e.g.
/// library-only packages like `bats-assert`/`bats-support` that `$stdenv/setup` omits from PATH).
/// Unmaterialized packages return `false` so offline drv-exact locks retain `<pkg>/bin`.
fn is_phantom_materialized_bin_entry(entry: &Path, user_store: &Path) -> bool {
    let Some(entry_str) = entry.to_str() else {
        return false;
    };
    let Some(pkg_str) = entry_str.strip_suffix("/bin") else {
        return false;
    };
    if store_path_root(pkg_str).as_deref() != Some(pkg_str) {
        return false;
    }
    let nix_pkg = Path::new(pkg_str);
    let user_pkg = nix_pkg.file_name().map(|name| user_store.join(name));
    let materialized = nix_pkg.exists() || user_pkg.as_ref().is_some_and(|p| p.exists());
    if !materialized {
        return false;
    }
    let has_bin_dir = nix_pkg.join("bin").is_dir() || user_pkg.as_ref().is_some_and(|p| p.join("bin").is_dir());
    !has_bin_dir
}

/// Merge a `stdenv/setup` capture over the ATerm-derived lock: captured exports override, and the
/// ATerm `<pkg>/bin` entries (valid even for not-yet-materialized packages) stay first in PATH,
/// dropping any `<pkg>/bin` whose materialized `<pkg>` root lacks a `bin/` directory.
fn merge_stdenv_capture(
    lock: &mut FlakeDevShellLock,
    capture: StdenvSetupCapture,
    user_store: Option<&Path>,
) -> Result<(), RunError> {
    for (key, val) in capture.env {
        if !lock.sidecar.env.contains_key(&key) && lock.sidecar.env.len() >= MAX_ENV_VARS {
            return Err(RunError::Eval(format!("devShell env var count exceeds limit of {MAX_ENV_VARS}")));
        }
        lock.sidecar.env.insert(key, val);
    }
    let effective_user_store = user_store.map(Path::to_path_buf).unwrap_or_else(default_user_store_dir);
    lock.sidecar
        .path_entries
        .retain(|entry| !is_phantom_materialized_bin_entry(entry, &effective_user_store));
    let mut seen: BTreeSet<String> =
        lock.sidecar.path_entries.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    for entry in capture.path_entries {
        push_path_entry(&entry.to_string_lossy(), &mut lock.sidecar.path_entries, &mut seen)?;
    }
    let mut store_paths: BTreeSet<String> = lock.store_paths.iter().cloned().collect();
    for val in lock.sidecar.env.values() {
        scan_nix_store_paths(val, &mut store_paths)?;
    }
    for entry in &lock.sidecar.path_entries {
        scan_nix_store_paths(&entry.to_string_lossy(), &mut store_paths)?;
    }
    if store_paths.len() > MAX_STORE_PATHS {
        return Err(RunError::Eval(format!("devShell store_paths count exceeds limit of {MAX_STORE_PATHS}")));
    }
    lock.store_paths = store_paths.into_iter().collect();
    Ok(())
}

// ── Argument builders & command execution ────────────────────────────────────

fn build_devshell_installable(name: Option<&str>, system: &str) -> Result<(String, String), RunError> {
    let raw = name.map(str::trim).filter(|s| !s.is_empty());
    match raw {
        None => {
            let resolved = "default".to_string();
            let installable = format!(".#devShells.{system}.{resolved}");
            Ok((resolved, installable))
        }
        Some(spec) => {
            if let Some((loc, frag)) = spec.split_once('#') {
                validate_target_arg(spec, "devShell flake reference")?;
                let derived_name = frag.rsplit('.').next().filter(|s| !s.is_empty()).unwrap_or("default");
                validate_devshell_name(derived_name).map_err(RunError::from)?;
                let prefix = if loc.is_empty() { "." } else { loc };
                let installable = if frag.is_empty() {
                    format!("{prefix}#devShells.{system}.default")
                } else {
                    spec.to_string()
                };
                Ok((derived_name.to_string(), installable))
            } else {
                validate_devshell_name(spec).map_err(RunError::from)?;
                let installable = format!(".#devShells.{system}.{spec}");
                Ok((spec.to_string(), installable))
            }
        }
    }
}

fn build_print_dev_env_args(installable: &str, grpc_store_url: Option<&str>) -> Result<Vec<OsString>, RunError> {
    let mut args = vec![OsString::from("print-dev-env"), OsString::from("--json")];
    if let Some(raw_url) = grpc_store_url {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with('-') || trimmed.contains('\0') || trimmed.contains('\n') {
                return Err(RunError::Eval(format!("invalid iets builder/store URL '{trimmed}'")));
            }
            args.push(OsString::from("--builder"));
            args.push(OsString::from(trimmed));
        }
    }
    args.push(OsString::from(installable));
    Ok(args)
}

fn build_eval_expr_args(expr: &str, json: bool, raw: bool) -> Vec<OsString> {
    let mut args = vec![OsString::from("eval")];
    if json {
        args.push(OsString::from("--json"));
    } else if raw {
        args.push(OsString::from("--raw"));
    }
    args.push(OsString::from("--expr"));
    args.push(OsString::from(expr));
    args
}

fn build_eval_flake_args(flake_ref: &str, json: bool, raw: bool) -> Vec<OsString> {
    let mut args = vec![OsString::from("eval")];
    if json {
        args.push(OsString::from("--json"));
    } else if raw {
        args.push(OsString::from("--raw"));
    }
    args.push(OsString::from(flake_ref));
    args
}

fn build_instantiate_args(target: &str, dump_drvs_dir: Option<&Path>) -> Vec<OsString> {
    let mut args = vec![OsString::from("plumbing"), OsString::from("resolve")];
    if let Some(dir) = dump_drvs_dir {
        args.push(OsString::from("--dump-drvs"));
        args.push(dir.as_os_str().to_os_string());
    }
    args.push(OsString::from(target));
    args
}

fn run_iets_command(
    iets_bin: &Path,
    args: &[OsString],
    cwd: &Path,
    subcommand_label: &str,
) -> Result<Output, RunError> {
    let output = Command::new(iets_bin).args(args).current_dir(cwd).output().map_err(|err| {
        RunError::Internal(format!(
            "failed to spawn '{}' ({subcommand_label}) in '{}': {err}",
            iets_bin.display(),
            cwd.display()
        ))
    })?;

    if !output.status.success() {
        let stderr = truncate_stderr(&output.stderr);
        let code_desc = match output.status.code() {
            Some(code) => format!("exit {code}"),
            None => "terminated by signal".to_string(),
        };
        return Err(RunError::Eval(format!("iets {subcommand_label} failed ({code_desc}): {stderr}")));
    }

    Ok(output)
}

fn utf8_stdout(bytes: Vec<u8>, label: &str) -> Result<String, RunError> {
    String::from_utf8(bytes).map_err(|err| RunError::Eval(format!("{label} emitted non-UTF-8 stdout: {err}")))
}

fn truncate_stderr(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.len() <= MAX_STDERR_SNIPPET_BYTES {
        return trimmed.to_string();
    }
    let mut end = MAX_STDERR_SNIPPET_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[truncated]", &trimmed[..end])
}

fn validate_system(system: &str) -> Result<(), RunError> {
    if system.is_empty()
        || system.len() > MAX_SYSTEM_BYTES
        || system.starts_with('-')
        || !system.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(RunError::Eval(format!("invalid target system '{system}'")));
    }
    Ok(())
}

fn validate_target_arg(target: &str, label: &str) -> Result<(), RunError> {
    if target.is_empty()
        || target.len() > MAX_TARGET_BYTES
        || target.starts_with('-')
        || target.contains('\0')
        || target.contains('\n')
        || target.contains('\r')
    {
        return Err(RunError::Eval(format!("invalid {label} '{target}'")));
    }
    Ok(())
}

pub(crate) fn read_optional_flake_lock(project_dir: &Path) -> Result<Option<Vec<u8>>, RunError> {
    let lock_path = project_dir.join("flake.lock");
    let meta = match fs::metadata(&lock_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Internal(format!("failed to stat '{}': {err}", lock_path.display())));
        }
    };
    if usize::try_from(meta.len()).unwrap_or(usize::MAX) > MAX_FLAKE_LOCK_BYTES {
        return Err(RunError::Eval(format!(
            "flake.lock '{}' exceeds limit of {MAX_FLAKE_LOCK_BYTES} bytes",
            lock_path.display()
        )));
    }
    let bytes = fs::read(&lock_path)
        .map_err(|err| RunError::Internal(format!("failed to read '{}': {err}", lock_path.display())))?;
    Ok(Some(bytes))
}

// ── Instantiate output parsing ───────────────────────────────────────────────

fn parse_instantiate_output(stdout: &[u8], target: &str) -> Result<Vec<PathBuf>, RunError> {
    let text = std::str::from_utf8(stdout)
        .map_err(|err| RunError::Eval(format!("iets instantiate output for '{target}' is not valid UTF-8: {err}")))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(RunError::Eval(format!("iets instantiate produced no derivations for '{target}'")));
    }

    let mut drvs = Vec::new();
    let mut seen = BTreeSet::new();

    if trimmed.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|err| RunError::Eval(format!("invalid JSON from iets plumbing resolve for '{target}': {err}")))?;
        let roots = value.get("roots").and_then(serde_json::Value::as_array).ok_or_else(|| {
            RunError::Eval(format!("iets plumbing resolve JSON for '{target}' is missing array field 'roots'"))
        })?;
        for root in roots {
            if let Some(drv_str) = root.get("drv").and_then(serde_json::Value::as_str)
                && !drv_str.is_empty()
                && seen.insert(drv_str.to_string())
            {
                drvs.push(PathBuf::from(drv_str));
            }
        }
    } else {
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if seen.insert(line.to_string()) {
                drvs.push(PathBuf::from(line));
            }
        }
    }

    if drvs.is_empty() {
        return Err(RunError::Eval(format!("iets instantiate resolved zero derivation paths for '{target}'")));
    }

    Ok(drvs)
}

// ── Bash `print-dev-env` parser & sandbox sanitizer ──────────────────────────

fn sanitize_devshell_lock(lock: &mut FlakeDevShellLock) {
    lock.sidecar.env.retain(|key, val| {
        !is_sandbox_transient_var(key) && val != NIX_HOMELESS_SHELTER && !val.starts_with("/homeless-shelter/")
    });
    lock.sidecar.path_entries.retain(|entry| {
        let s = entry.to_string_lossy();
        let trimmed = s.trim();
        !crate::flake_devshell_bridge::is_nix_sandbox_path_entry(trimmed) && !trimmed.starts_with(NIX_HOMELESS_SHELTER)
    });
}

fn is_sandbox_transient_var(key: &str) -> bool {
    SANDBOX_TRANSIENT_VARS.contains(&key)
}

fn parse_print_dev_env_bash(
    script: &str,
    name: &str,
    system: &str,
    flake_lock_bytes: Option<&[u8]>,
) -> Result<FlakeDevShellLock, RunError> {
    let mut env = BTreeMap::new();
    let mut path_entries = Vec::new();
    let mut path_seen = BTreeSet::new();
    let mut hook: Option<String> = None;
    let mut store_paths = BTreeSet::new();
    let mut parsed_any = false;

    for raw_line in script.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        scan_nix_store_paths(line, &mut store_paths)?;

        if let Some(rest) = line.strip_prefix("unset ") {
            for token in rest.split_whitespace() {
                let clean = token.trim_end_matches(';');
                if !clean.is_empty() && !clean.starts_with('-') {
                    if clean == "shellHook" {
                        hook = None;
                    } else {
                        env.remove(clean);
                    }
                }
            }
            continue;
        }

        let assignment = strip_export_or_declare_prefix(line);
        let Some((key, raw_val)) = parse_bash_assignment(assignment) else {
            continue;
        };
        parsed_any = true;

        let val = unquote_bash_value(raw_val);
        if key != "out" && !is_sandbox_transient_var(key) {
            scan_nix_store_paths(&val, &mut store_paths)?;
        }

        if key == "PATH" {
            for seg in val.split(':') {
                push_path_entry(seg, &mut path_entries, &mut path_seen)?;
            }
        } else if key == "shellHook" {
            if !val.trim().is_empty() {
                hook = Some(val);
            }
        } else if !is_sandbox_transient_var(key) && val != NIX_HOMELESS_SHELTER {
            if !env.contains_key(key) && env.len() >= MAX_ENV_VARS {
                return Err(RunError::Eval(format!("devShell env var count exceeds limit of {MAX_ENV_VARS}")));
            }
            env.insert(key.to_string(), val);
        }
    }

    if !parsed_any && store_paths.is_empty() {
        return Err(RunError::Eval(
            "could not parse any environment assignments from iets print-dev-env bash output".to_string(),
        ));
    }

    Ok(FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: name.to_string(),
        system: system.to_string(),
        flake_lock_blake3: flake_lock_bytes.map(hash_flake_lock_bytes),
        drv_path: None,
        store_paths: store_paths.into_iter().collect(),
        sidecar: ShellSidecar {
            version: SUPPORTED_SIDECAR_VERSION,
            env,
            path_entries,
            hook,
        },
    })
}

fn strip_export_or_declare_prefix(line: &str) -> &str {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("export ") {
        return rest.trim_start();
    }
    if let Some(rest) = trimmed.strip_prefix("declare ") {
        let mut cursor = rest.trim_start();
        while cursor.starts_with('-') {
            match cursor.find(char::is_whitespace) {
                Some(ws) => cursor = cursor[ws..].trim_start(),
                None => return "",
            }
        }
        return cursor;
    }
    trimmed
}

fn parse_bash_assignment(text: &str) -> Option<(&str, &str)> {
    let (key, rhs) = text.split_once('=')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let mut chars = key.bytes();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if !chars.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let rhs = rhs.trim().trim_end_matches(';').trim_end();
    Some((key, rhs))
}

fn unquote_bash_value(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix("$'").and_then(|s| s.strip_suffix('\'')) {
        return unescape_ansi_c_string(inner);
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return inner.replace("'\"'\"'", "'").replace("'\\''", "'");
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                match next {
                    '"' | '\\' | '$' | '`' => out.push(next),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    raw.to_string()
}

fn unescape_ansi_c_string(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('\'') => out.push('\''),
                Some('"') => out.push('"'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn next_nix_store_path_span(text: &str, mut cursor: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let prefix_bytes = NIX_STORE_PREFIX.as_bytes();
    let min_tail_len = NIX_STORE_HASH_LEN + 2;

    while cursor < bytes.len() {
        let rel_offset = text[cursor..].find(NIX_STORE_PREFIX)?;
        let start = cursor + rel_offset;
        let hash_start = start + prefix_bytes.len();
        if hash_start + min_tail_len > bytes.len() {
            return None;
        }
        let hash_end = hash_start + NIX_STORE_HASH_LEN;
        let valid_hash = bytes[hash_start..hash_end].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if !valid_hash || bytes[hash_end] != b'-' {
            cursor = hash_start;
            continue;
        }
        let name_start = hash_end + 1;
        let mut name_end = name_start;
        while name_end < bytes.len()
            && (bytes[name_end].is_ascii_alphanumeric()
                || matches!(bytes[name_end], b'+' | b'-' | b'.' | b'_' | b'?' | b'='))
        {
            name_end += 1;
        }
        if name_end > name_start && bytes[name_start] != b'.' {
            let candidate = &text[start..name_end];
            if !candidate.ends_with(NIX_DERIVATION_SUFFIX) {
                return Some((start, name_end));
            }
        }
        cursor = name_end.max(hash_start);
    }
    None
}

fn scan_nix_store_paths(text: &str, out: &mut BTreeSet<String>) -> Result<(), RunError> {
    let mut cursor = 0usize;
    while let Some((start, end)) = next_nix_store_path_span(text, cursor) {
        let candidate = &text[start..end];
        if !out.contains(candidate) && out.len() >= MAX_STORE_PATHS {
            return Err(RunError::Eval(format!("devShell store_paths count exceeds limit of {MAX_STORE_PATHS}")));
        }
        out.insert(candidate.to_string());
        cursor = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::process_env::lock_process_env;

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &OsStr) -> Self {
            let prev = env::var_os(key);
            // SAFETY: caller holds `lock_process_env()` for the full guard lifetime.
            unsafe {
                env::set_var(key, val);
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: caller holds `lock_process_env()` for the full guard lifetime.
            unsafe {
                match &self.prev {
                    Some(prev) => env::set_var(self.key, prev),
                    None => env::remove_var(self.key),
                }
            }
        }
    }

    fn write_executable_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn resolve_iets_bin_honors_priority_order() {
        let tmp = tempfile::tempdir().unwrap();
        let explicit_dir = tmp.path().join("explicit");
        let home_dir = tmp.path().join("home");
        let home_local_bin = home_dir.join(".local").join("bin");
        let path_dir = tmp.path().join("path-bin");
        fs::create_dir_all(&explicit_dir).unwrap();
        fs::create_dir_all(&home_local_bin).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let explicit_bin = write_executable_stub(&explicit_dir, "iets-custom", "#!/bin/sh\nexit 0\n");
        let home_bin = write_executable_stub(&home_local_bin, "iets", "#!/bin/sh\nexit 0\n");
        let path_bin = write_executable_stub(&path_dir, "iets", "#!/bin/sh\nexit 0\n");

        // 1. IETS_BIN wins over $HOME/.local/bin/iets and PATH
        assert_eq!(
            resolve_iets_bin_from(
                Some(explicit_bin.as_os_str()),
                Some(home_dir.as_os_str()),
                Some(path_dir.as_os_str()),
            ),
            Some(explicit_bin)
        );
        // 2. $HOME/.local/bin/iets wins over PATH when IETS_BIN unset
        assert_eq!(resolve_iets_bin_from(None, Some(home_dir.as_os_str()), Some(path_dir.as_os_str())), Some(home_bin));
        // 3. PATH fallback when neither IETS_BIN nor $HOME/.local/bin/iets exist
        let empty_home = tmp.path().join("empty-home");
        fs::create_dir_all(&empty_home).unwrap();
        assert_eq!(
            resolve_iets_bin_from(None, Some(empty_home.as_os_str()), Some(path_dir.as_os_str())),
            Some(path_bin)
        );
        // 4. Explicit IETS_BIN pointing at missing path fails closed (does not silently fall back)
        assert_eq!(
            resolve_iets_bin_from(
                Some(OsStr::new("/nonexistent/iets")),
                Some(home_dir.as_os_str()),
                Some(path_dir.as_os_str()),
            ),
            None
        );
    }

    #[test]
    fn eval_devshell_via_iets_falls_back_to_print_dev_env_json_and_strips_sandbox_vars() {
        let _env_lock = lock_process_env();
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let flake_lock_bytes = br#"{"nodes":{},"root":"root","version":7}"#;
        fs::write(project_dir.join("flake.lock"), flake_lock_bytes).unwrap();

        let args_log = tmp.path().join("args.log");
        let resolve_log = tmp.path().join("resolve.log");
        let stub_script = format!(
            "#!/bin/sh\nif [ \"$1\" = plumbing ]; then printf '%s\\n' \"$@\" > \"{}\"; echo 'resolve: simulated failure' >&2; exit 1; fi\nprintf '%s\\n' \"$@\" > \"{}\"\ncat <<'EOF'\n{}\nEOF\n",
            resolve_log.display(),
            args_log.display(),
            r#"{
              "variables": {
                "HOME": {"type": "exported", "value": "/homeless-shelter"},
                "NIX_BUILD_TOP": {"type": "exported", "value": "/build"},
                "TMPDIR": {"type": "exported", "value": "/tmp/nix-build-xyz"},
                "CARGO_TERM_COLOR": {"type": "exported", "value": "always"},
                "PATH": {"type": "exported", "value": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-rustc-1.85/bin:/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-cargo-1.85/bin:/path-not-set"},
                "shellHook": {"type": "var", "value": "export MY_HOOK=1"}
              },
              "bashFunctions": {}
            }"#
        );
        let stub = write_executable_stub(tmp.path(), "iets-stub", &stub_script);
        let _guard = EnvVarGuard::set(IETS_BIN_ENV, stub.as_os_str());

        let lock =
            eval_devshell_via_iets(&project_dir, Some("ci"), "x86_64-linux", Some("unix:///tmp/nix-daemon.sock"))
                .unwrap();

        let recorded_args: Vec<String> =
            fs::read_to_string(&args_log).unwrap().lines().map(ToString::to_string).collect();
        assert_eq!(recorded_args, vec![
            "print-dev-env",
            "--json",
            "--builder",
            "unix:///tmp/nix-daemon.sock",
            ".#devShells.x86_64-linux.ci",
        ]);

        // The daemon-free resolve path was attempted first, with a dedicated --dump-drvs dir.
        let resolve_args: Vec<String> =
            fs::read_to_string(&resolve_log).unwrap().lines().map(ToString::to_string).collect();
        assert_eq!(resolve_args.len(), 7);
        assert_eq!(&resolve_args[..4], &[
            "plumbing",
            "resolve",
            "--prefixes",
            if host_nix_system().as_deref() == Some("x86_64-linux") {
                "dev-shell"
            } else {
                "none"
            }
        ]);
        assert_eq!(resolve_args[4], "--dump-drvs");
        assert!(resolve_args[5].contains("mantle-iets-drvs-"));

        assert_eq!(lock.name, "ci");
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.flake_lock_blake3, Some(hash_flake_lock_bytes(flake_lock_bytes)));
        assert_eq!(lock.sidecar.env.get("CARGO_TERM_COLOR").map(String::as_str), Some("always"));
        assert!(!lock.sidecar.env.contains_key("HOME"));
        assert!(!lock.sidecar.env.contains_key("NIX_BUILD_TOP"));
        assert!(!lock.sidecar.env.contains_key("TMPDIR"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("export MY_HOOK=1"));
        assert_eq!(lock.store_paths, vec![
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-rustc-1.85",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-cargo-1.85",
        ]);
    }

    #[test]
    fn eval_devshell_via_iets_falls_back_to_print_dev_env_bash_and_strips_homeless_shelter() {
        let _env_lock = lock_process_env();
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj-sh");
        fs::create_dir_all(&project_dir).unwrap();

        let stub_script = r#"#!/bin/sh
if [ "$1" = plumbing ]; then echo 'error: print-dev-env needs a Nix daemon' >&2; exit 1; fi
cat <<'EOF'
export HOME='/homeless-shelter'
declare -x NIX_BUILD_TOP='/build'
export RUST_BACKTRACE='1'
export CC='/nix/store/cccccccccccccccccccccccccccccccc-gcc-14/bin/gcc'
export PATH='/nix/store/cccccccccccccccccccccccccccccccc-gcc-14/bin:/nix/store/dddddddddddddddddddddddddddddddd-pkg-config/bin'
shellHook=$'echo welcome\nexport FOO=bar'
EOF
"#;
        let stub = write_executable_stub(tmp.path(), "iets-sh-stub", stub_script);
        let _guard = EnvVarGuard::set(IETS_BIN_ENV, stub.as_os_str());

        let lock = eval_devshell_via_iets(&project_dir, None, "x86_64-linux", None).unwrap();

        assert_eq!(lock.name, "default");
        assert_eq!(lock.flake_lock_blake3, None);
        assert!(!lock.sidecar.env.contains_key("HOME"));
        assert!(!lock.sidecar.env.contains_key("NIX_BUILD_TOP"));
        assert_eq!(lock.sidecar.env.get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        assert_eq!(
            lock.sidecar.env.get("CC").map(String::as_str),
            Some("/nix/store/cccccccccccccccccccccccccccccccc-gcc-14/bin/gcc")
        );
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo welcome\nexport FOO=bar"));
        assert_eq!(lock.store_paths, vec![
            "/nix/store/cccccccccccccccccccccccccccccccc-gcc-14",
            "/nix/store/dddddddddddddddddddddddddddddddd-pkg-config",
        ]);
    }

    #[test]
    fn eval_expr_flake_attr_and_instantiate_via_stub_iets() {
        let _env_lock = lock_process_env();
        let tmp = tempfile::tempdir().unwrap();
        let args_log = tmp.path().join("cmd.log");
        let stub_script = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
case "$1" in
  eval)
    echo '{{"answer":42}}'
    ;;
  plumbing)
    echo '{{"attrPaths":[],"roots":[{{"attr":null,"drv":"/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-demo.drv","output":"out"}}]}}'
    ;;
  *)
    echo "unexpected command $1" >&2
    exit 2
    ;;
esac
"#,
            args_log.display()
        );
        let stub = write_executable_stub(tmp.path(), "iets-multi-stub", &stub_script);
        let _guard = EnvVarGuard::set(IETS_BIN_ENV, stub.as_os_str());

        let out = eval_expr_via_iets("40 + 2", true, false, tmp.path()).unwrap();
        assert_eq!(out.trim(), r#"{"answer":42}"#);
        let recorded: Vec<String> = fs::read_to_string(&args_log).unwrap().lines().map(ToString::to_string).collect();
        assert_eq!(recorded, vec!["eval", "--json", "--expr", "40 + 2"]);

        let flake_out =
            eval_flake_attr_via_iets(".#packages.x86_64-linux.hello.name", false, true, tmp.path()).unwrap();
        assert_eq!(flake_out.trim(), r#"{"answer":42}"#);
        let recorded_flake: Vec<String> =
            fs::read_to_string(&args_log).unwrap().lines().map(ToString::to_string).collect();
        assert_eq!(recorded_flake, vec!["eval", "--raw", ".#packages.x86_64-linux.hello.name"]);

        let drvs = instantiate_via_iets(".#default", tmp.path()).unwrap();
        assert_eq!(drvs, vec![PathBuf::from("/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-demo.drv")]);
        let recorded_inst: Vec<String> =
            fs::read_to_string(&args_log).unwrap().lines().map(ToString::to_string).collect();
        assert_eq!(recorded_inst, vec!["plumbing", "resolve", ".#default"]);

        // Reject mutually exclusive --json + --raw
        assert!(eval_expr_via_iets("1", true, true, tmp.path()).is_err());
    }

    #[test]
    fn live_iets_eval_and_instantiate_smoke_when_installed() {
        let _env_lock = lock_process_env();
        let live_bin = PathBuf::from("/home/brittonr/.local/bin/iets");
        if !is_executable_file(&live_bin) {
            return;
        }
        let _guard = EnvVarGuard::set(IETS_BIN_ENV, live_bin.as_os_str());
        let tmp = tempfile::tempdir().unwrap();

        let json_out = eval_expr_via_iets("builtins.add 20 22", true, false, tmp.path()).unwrap();
        assert_eq!(json_out.trim(), "42");

        let raw_out = eval_expr_via_iets("\"mantle-zero-nix\"", false, true, tmp.path()).unwrap();
        assert_eq!(raw_out, "mantle-zero-nix");

        let nix_file = tmp.path().join("drv.nix");
        fs::write(
            &nix_file,
            r#"derivation { name = "mantle-iets-smoke"; system = "x86_64-linux"; builder = "/bin/sh"; }"#,
        )
        .unwrap();
        let dump_dir = tmp.path().join("drvs");
        fs::create_dir_all(&dump_dir).unwrap();
        let drvs = instantiate_with_dump_dir_via_iets(nix_file.to_str().unwrap(), &dump_dir, tmp.path()).unwrap();
        assert_eq!(drvs.len(), 1);
        let drv_name = drvs[0].file_name().unwrap().to_str().unwrap();
        assert!(drv_name.ends_with("-mantle-iets-smoke.drv"));
        assert!(dump_dir.join(drv_name).is_file());
    }

    // ── Daemon-free `plumbing resolve --dump-drvs` fixtures ──────────────────

    fn sp(c: char, name: &str) -> String {
        format!("/nix/store/{}-{name}", c.to_string().repeat(32))
    }

    fn aterm_str(s: &str) -> String {
        let mut out = String::from("\"");
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                '\r' => out.push_str("\\r"),
                other => out.push(other),
            }
        }
        out.push('"');
        out
    }

    fn aterm_drv(
        outputs: &[(&str, &str)],
        input_drvs: &[(&str, &[&str])],
        srcs: &[&str],
        builder: &str,
        env: &[(&str, &str)],
    ) -> String {
        let outs: Vec<String> =
            outputs.iter().map(|(n, p)| format!("({},{},\"\",\"\")", aterm_str(n), aterm_str(p))).collect();
        let mut inputs: Vec<(&str, &[&str])> = input_drvs.to_vec();
        inputs.sort_by(|a, b| a.0.cmp(b.0));
        let ins: Vec<String> = inputs
            .iter()
            .map(|(d, o)| {
                let names: Vec<String> = o.iter().map(|n| aterm_str(n)).collect();
                format!("({},[{}])", aterm_str(d), names.join(","))
            })
            .collect();
        let mut srcs: Vec<&str> = srcs.to_vec();
        srcs.sort_unstable();
        let src_list: Vec<String> = srcs.iter().map(|s| aterm_str(s)).collect();
        let mut env: Vec<(&str, &str)> = env.to_vec();
        env.sort_by(|a, b| a.0.cmp(b.0));
        let env_list: Vec<String> = env.iter().map(|(k, v)| format!("({},{})", aterm_str(k), aterm_str(v))).collect();
        format!(
            "Derive([{}],[{}],[{}],\"x86_64-linux\",{},[\"-e\"],[{}])",
            outs.join(","),
            ins.join(","),
            src_list.join(","),
            aterm_str(builder),
            env_list.join(",")
        )
    }

    struct DevShellFixture {
        root_drv: String,
        stdenv_out: String,
        rustc_out: String,
        curl_dev_out: String,
        root_out: String,
        builder_src: String,
    }

    /// Writes a realistic mkShell-style ATerm closure (root + stdenv + rustc + multi-output curl)
    /// into `dir`. All store paths are fake, so no `stdenv/setup` capture can run.
    fn write_devshell_fixture(dir: &Path) -> DevShellFixture {
        let root_drv = sp('1', "nix-shell.drv");
        let root_out = sp('2', "nix-shell");
        let stdenv_drv = sp('3', "stdenv-linux.drv");
        let stdenv_out = sp('4', "stdenv-linux");
        let rustc_drv = sp('5', "rustc-1.85.drv");
        let rustc_out = sp('6', "rustc-1.85");
        let curl_drv = sp('7', "curl-8.drv");
        let curl_out = sp('8', "curl-8");
        let curl_dev_out = sp('9', "curl-8-dev");
        let builder_src = sp('a', "default-builder.sh");
        let bash = format!("{}/bin/bash", sp('b', "bash-5.3"));

        let leaf = |out: &[(&str, &str)]| aterm_drv(out, &[], &[], &bash, &[("name", "leaf")]);
        let base = |p: &str| Path::new(p).file_name().unwrap().to_str().unwrap().to_string();
        fs::write(dir.join(base(&stdenv_drv)), leaf(&[("out", &stdenv_out)])).unwrap();
        fs::write(dir.join(base(&rustc_drv)), leaf(&[("out", &rustc_out)])).unwrap();
        fs::write(dir.join(base(&curl_drv)), leaf(&[("dev", &curl_dev_out), ("out", &curl_out)])).unwrap();

        let native = format!("{rustc_out} {curl_dev_out}");
        let rust_src = format!("{rustc_out}/lib/rustlib/src");
        let root = aterm_drv(
            &[("out", &root_out)],
            &[
                (stdenv_drv.as_str(), &["out"]),
                (rustc_drv.as_str(), &["out"]),
                (curl_drv.as_str(), &["dev"]),
            ],
            &[&builder_src],
            &bash,
            &[
                ("CARGO_TERM_COLOR", "always"),
                ("RUST_SRC_PATH", &rust_src),
                ("TMPDIR", "/build"),
                ("__structuredAttrs", ""),
                ("bad-key", "x"),
                ("buildInputs", ""),
                ("builder", &bash),
                ("name", "nix-shell"),
                ("nativeBuildInputs", &native),
                ("out", &root_out),
                ("outputs", "out"),
                ("shellHook", "echo hello\nexport FOO=\"bar\""),
                ("stdenv", &stdenv_out),
                ("system", "x86_64-linux"),
            ],
        );
        fs::write(dir.join(base(&root_drv)), root).unwrap();

        DevShellFixture {
            root_drv,
            stdenv_out,
            rustc_out,
            curl_dev_out,
            root_out,
            builder_src,
        }
    }

    fn assert_fixture_lock(lock: &FlakeDevShellLock, fx: &DevShellFixture) {
        let env_keys: Vec<&str> = lock.sidecar.env.keys().map(String::as_str).collect();
        assert_eq!(env_keys, vec!["CARGO_TERM_COLOR", "RUST_SRC_PATH"]);
        assert_eq!(lock.sidecar.env.get("RUST_SRC_PATH").cloned(), Some(format!("{}/lib/rustlib/src", fx.rustc_out)));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo hello\nexport FOO=\"bar\""));
        assert_eq!(lock.sidecar.path_entries, vec![
            PathBuf::from(format!("{}/bin", fx.rustc_out)),
            PathBuf::from(format!("{}/bin", fx.curl_dev_out)),
        ]);
        let mut expected_paths = vec![
            fx.builder_src.clone(),
            fx.stdenv_out.clone(),
            fx.rustc_out.clone(),
            fx.curl_dev_out.clone(),
        ];
        expected_paths.sort();
        assert_eq!(lock.store_paths, expected_paths);
        assert!(!lock.store_paths.contains(&fx.root_out));
        assert!(lock.store_paths.contains(&fx.builder_src));
        assert_eq!(lock.drv_path.as_deref(), Some(fx.root_drv.as_str()));
    }

    #[test]
    fn devshell_lock_from_dumped_drvs_parses_aterm_closure() {
        let tmp = tempfile::tempdir().unwrap();
        let fx = write_devshell_fixture(tmp.path());
        let flk = br#"{"nodes":{},"root":"root","version":7}"#;
        let lock =
            devshell_lock_from_dumped_drvs(tmp.path(), &fx.root_drv, "default", "x86_64-linux", Some(flk)).unwrap();
        assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
        assert_eq!(lock.name, "default");
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.flake_lock_blake3, Some(hash_flake_lock_bytes(flk)));
        assert_fixture_lock(&lock, &fx);

        // Deterministic: identical closure ⇒ identical lock.
        let again =
            devshell_lock_from_dumped_drvs(tmp.path(), &fx.root_drv, "default", "x86_64-linux", Some(flk)).unwrap();
        assert_eq!(lock, again);
    }

    #[test]
    fn devshell_lock_from_dumped_drvs_rejects_missing_input_drv_and_bad_aterm() {
        let tmp = tempfile::tempdir().unwrap();
        let fx = write_devshell_fixture(tmp.path());
        fs::remove_file(tmp.path().join(Path::new(&sp('5', "rustc-1.85.drv")).file_name().unwrap())).unwrap();
        let err = devshell_lock_from_dumped_drvs(tmp.path(), &fx.root_drv, "default", "x86_64-linux", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("rustc-1.85.drv"), "{err}");

        let bad = sp('c', "broken.drv");
        fs::write(tmp.path().join(Path::new(&bad).file_name().unwrap()), "Derive(([garbage").unwrap();
        let err = devshell_lock_from_dumped_drvs(tmp.path(), &bad, "default", "x86_64-linux", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to parse derivation ATerm"), "{err}");

        assert!(devshell_lock_from_dumped_drvs(tmp.path(), "../etc/passwd", "default", "x86_64-linux", None).is_err());
    }

    #[test]
    fn devshell_lock_from_dumped_drvs_expands_structured_attrs_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = sp('d', "structured-shell.drv");
        let bash = format!("{}/bin/bash", sp('b', "bash-5.3"));
        let tool = sp('f', "tool-1.0");
        let json = format!(
            r#"{{"name":"structured-shell","nativeBuildInputs":["{tool}"],"MY_FLAG":true,"JOBS":4,"shellHook":"echo structured","nested":{{"x":1}}}}"#
        );
        let drv = aterm_drv(&[("out", &sp('g', "structured-shell"))], &[], &[], &bash, &[("__json", &json)]);
        fs::write(tmp.path().join(Path::new(&root).file_name().unwrap()), drv).unwrap();

        let lock = devshell_lock_from_dumped_drvs(tmp.path(), &root, "default", "x86_64-linux", None).unwrap();
        assert_eq!(lock.sidecar.env.get("MY_FLAG").map(String::as_str), Some("1"));
        assert_eq!(lock.sidecar.env.get("JOBS").map(String::as_str), Some("4"));
        assert!(!lock.sidecar.env.contains_key("nested"));
        assert!(!lock.sidecar.env.contains_key("__json"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo structured"));
        assert_eq!(lock.sidecar.path_entries, vec![PathBuf::from(format!("{tool}/bin"))]);
        assert_eq!(lock.store_paths, vec![tool]);
    }

    #[test]
    fn devshell_resolve_plan_uses_dev_shell_prefixes_or_explicit_attr() {
        let host = Some("x86_64-linux");
        let plan = |name: Option<&str>, system: &str| build_devshell_resolve_plan(name, system, host).unwrap();

        let p = plan(None, "x86_64-linux");
        assert_eq!((p.name.as_str(), p.prefixes, p.installable.as_str()), ("default", "dev-shell", "."));
        let p = plan(Some("default"), "x86_64-linux");
        assert_eq!((p.name.as_str(), p.prefixes, p.installable.as_str()), ("default", "dev-shell", "."));
        let p = plan(Some("ci"), "x86_64-linux");
        assert_eq!((p.name.as_str(), p.prefixes, p.installable.as_str()), ("ci", "dev-shell", ".#ci"));
        let p = plan(Some("ci"), "aarch64-darwin");
        assert_eq!(
            (p.name.as_str(), p.prefixes, p.installable.as_str()),
            ("ci", "none", ".#devShells.aarch64-darwin.ci")
        );
        let p = plan(None, "aarch64-darwin");
        assert_eq!(
            (p.name.as_str(), p.prefixes, p.installable.as_str()),
            ("default", "none", ".#devShells.aarch64-darwin.default")
        );
        let p = plan(Some("github:o/r#devShells.x86_64-linux.lint"), "x86_64-linux");
        assert_eq!(
            (p.name.as_str(), p.prefixes, p.installable.as_str()),
            ("lint", "dev-shell", "github:o/r#devShells.x86_64-linux.lint")
        );
        let p = plan(Some("../other#"), "x86_64-linux");
        assert_eq!((p.name.as_str(), p.prefixes, p.installable.as_str()), ("default", "dev-shell", "../other"));

        assert!(build_devshell_resolve_plan(Some("../evil"), "x86_64-linux", host).is_err());
        assert!(build_devshell_resolve_plan(None, "--system", host).is_err());

        let args = build_resolve_devshell_args(&plan(None, "x86_64-linux"), Path::new("/tmp/d"));
        assert_eq!(
            args,
            [
                "plumbing",
                "resolve",
                "--prefixes",
                "dev-shell",
                "--dump-drvs",
                "/tmp/d",
                "."
            ]
            .map(OsString::from)
            .to_vec()
        );
    }

    #[test]
    fn eval_devshell_via_iets_dump_drvs_via_stub_records_args_and_builds_lock() {
        let _env_lock = lock_process_env();
        let tmp = tempfile::tempdir().unwrap();
        let fixture_dir = tmp.path().join("fixture");
        fs::create_dir_all(&fixture_dir).unwrap();
        let fx = write_devshell_fixture(&fixture_dir);
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let flk = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
        fs::write(project_dir.join("flake.lock"), flk).unwrap();

        let args_log = tmp.path().join("args.log");
        let stub_script = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" >> "{log}"
[ "$1" = plumbing ] || {{ echo 'print-dev-env needs a Nix daemon' >&2; exit 1; }}
dump=""
prev=""
for a in "$@"; do
  [ "$prev" = "--dump-drvs" ] && dump="$a"
  prev="$a"
done
[ -n "$dump" ] || exit 3
cp "{fixture}"/*.drv "$dump"/
printf '{{"attrPaths":["devShells.x86_64-linux.default"],"drvDir":"%s","roots":[{{"attr":"devShells.x86_64-linux.default","drv":"{root}","output":null}}]}}\n' "$dump"
"#,
            log = args_log.display(),
            fixture = fixture_dir.display(),
            root = fx.root_drv,
        );
        let stub = write_executable_stub(tmp.path(), "iets-resolve-stub", &stub_script);
        let _guard = EnvVarGuard::set(IETS_BIN_ENV, stub.as_os_str());

        let lock = eval_devshell_via_iets(&project_dir, None, "x86_64-linux", Some("ssh-ng://builder")).unwrap();
        let recorded: Vec<String> = fs::read_to_string(&args_log).unwrap().lines().map(ToString::to_string).collect();
        // Exactly one iets invocation: the daemon-free resolve (no print-dev-env fallback).
        assert_eq!(recorded.len(), 7, "{recorded:?}");
        assert_eq!(recorded[0], "plumbing");
        assert_eq!(recorded[1], "resolve");
        assert_eq!(recorded[4], "--dump-drvs");
        assert_eq!(
            recorded[6],
            if recorded[3] == "dev-shell" {
                "."
            } else {
                ".#devShells.x86_64-linux.default"
            }
        );

        assert_eq!(lock.name, "default");
        assert_eq!(lock.flake_lock_blake3, Some(hash_flake_lock_bytes(flk)));
        assert_fixture_lock(&lock, &fx);

        // The daemon-free-only API surfaces the same lock and never falls back.
        let direct = eval_devshell_via_iets_dump_drvs(&project_dir, Some("default"), "x86_64-linux").unwrap();
        assert_eq!(direct, lock);
        // Temporary --dump-drvs directories are cleaned up.
        assert!(!Path::new(&recorded[5]).exists());
    }

    #[test]
    fn stdenv_setup_capture_parses_nul_records_and_merges_over_aterm_lock() {
        let scratch = "/tmp/mantle-stdenv-capture-XYZ";
        let coreutils = sp('h', "coreutils-9.5");
        let pc = sp('i', "pkg-config-wrapper");
        let mut raw = Vec::new();
        for rec in [
            format!("PATH={pc}/bin:{coreutils}/bin:/path-not-set:{scratch}/build/bin"),
            "CC=gcc".to_string(),
            format!("NIX_BUILD_TOP={scratch}/build"),
            format!("out={scratch}/outputs/out"),
            format!("__MANTLE_IETS_CAPTURE_OUT={scratch}/capture.env0"),
            format!("PKG_CONFIG_PATH={pc}/lib/pkgconfig"),
            "HOME=/homeless-shelter".to_string(),
            "shellHook=echo should-not-override".to_string(),
            "SHLVL=1".to_string(),
            "MULTI=line1\nline2".to_string(),
            "bad-key=1".to_string(),
        ] {
            raw.extend_from_slice(rec.as_bytes());
            raw.push(0);
        }
        let outputs: BTreeSet<String> = ["out".to_string()].into_iter().collect();
        let capture = parse_stdenv_setup_capture(&raw, scratch, &outputs).unwrap();
        let keys: Vec<&str> = capture.env.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["CC", "MULTI", "PKG_CONFIG_PATH"]);
        assert_eq!(capture.env.get("MULTI").map(String::as_str), Some("line1\nline2"));
        assert_eq!(capture.path_entries, vec![
            PathBuf::from(format!("{pc}/bin")),
            PathBuf::from(format!("{coreutils}/bin"))
        ]);

        let tmp = tempfile::tempdir().unwrap();
        let fx = write_devshell_fixture(tmp.path());
        let mut lock =
            devshell_lock_from_dumped_drvs(tmp.path(), &fx.root_drv, "default", "x86_64-linux", None).unwrap();
        merge_stdenv_capture(&mut lock, capture, Some(tmp.path())).unwrap();
        assert_eq!(lock.sidecar.env.get("CC").map(String::as_str), Some("gcc"));
        assert_eq!(lock.sidecar.env.get("CARGO_TERM_COLOR").map(String::as_str), Some("always"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo hello\nexport FOO=\"bar\""));
        assert_eq!(lock.sidecar.path_entries, vec![
            PathBuf::from(format!("{}/bin", fx.rustc_out)),
            PathBuf::from(format!("{}/bin", fx.curl_dev_out)),
            PathBuf::from(format!("{pc}/bin")),
            PathBuf::from(format!("{coreutils}/bin")),
        ]);
        assert!(lock.store_paths.contains(&coreutils));
        assert!(lock.store_paths.contains(&pc));
        assert!(lock.store_paths.contains(&fx.stdenv_out));
    }

    /// Live proof: cold flake devShell resolution of a real flake with ZERO Nix daemon
    /// (NIX_REMOTE / NIX_DAEMON_SOCKET_PATH pointed at nonexistent sockets).
    #[test]
    fn live_iets_daemon_free_devshell_resolve_vermilion() {
        let _env_lock = lock_process_env();
        let live_bin = PathBuf::from("/home/brittonr/.local/bin/iets");
        let project = PathBuf::from("/home/brittonr/git/brittonr/vermilion");
        if !is_executable_file(&live_bin) || !project.join("flake.nix").is_file() {
            return;
        }
        let _bin = EnvVarGuard::set(IETS_BIN_ENV, live_bin.as_os_str());
        let _remote = EnvVarGuard::set("NIX_REMOTE", OsStr::new("unix:///nonexistent/mantle-no-daemon.sock"));
        let _sock = EnvVarGuard::set("NIX_DAEMON_SOCKET_PATH", OsStr::new("/nonexistent/mantle-no-daemon.sock"));

        let lock = eval_devshell_via_iets_dump_drvs(&project, None, "x86_64-linux").unwrap();
        assert_eq!(lock.name, "default");
        assert_eq!(lock.system, "x86_64-linux");
        assert!(lock.flake_lock_blake3.is_some());
        let drv_path = lock.drv_path.as_deref().unwrap();
        assert!(drv_path.starts_with(NIX_STORE_PREFIX) && drv_path.ends_with("-nix-shell.drv"), "{drv_path}");
        assert_eq!(lock.sidecar.env.get("CARGO_TARGET_DIR").map(String::as_str), Some("target"));
        assert!(lock.sidecar.env.get("VERMILION_Z3").is_some_and(|v| v.ends_with("/bin/z3")));
        assert!(lock.sidecar.hook.as_deref().is_some_and(|h| h.contains("rustup")));
        for internal in [
            "out",
            "builder",
            "stdenv",
            "nativeBuildInputs",
            "HOME",
            "NIX_BUILD_TOP",
            "TMPDIR",
        ] {
            assert!(!lock.sidecar.env.contains_key(internal), "{internal} leaked");
        }
        let path_strs: Vec<String> =
            lock.sidecar.path_entries.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        for tool in ["-rustup-", "-git-", "-nodejs-", "-verus-z3-"] {
            assert!(path_strs.iter().any(|p| p.contains(tool) && p.ends_with("/bin")), "{tool} missing: {path_strs:?}");
        }
        assert!(lock.store_paths.iter().any(|p| p.ends_with("-stdenv-linux")));
        assert!(lock.store_paths.iter().all(|p| p.starts_with(NIX_STORE_PREFIX) && !p.ends_with(".drv")));

        // When stdenv AND every resolved input package are materialized locally, stdenv/setup
        // capture runs and contributes stdenv's initialPath (coreutils, etc.). When inputs are
        // cold (not yet materialized), it falls back cleanly to the ATerm-derived lock.
        let all_inputs_present = lock.store_paths.iter().all(|p| Path::new(p).exists());
        let has_coreutils = path_strs.iter().any(|p| p.contains("-coreutils-"));
        eprintln!(
            "vermilion daemon-free devShell: {} env vars, {} PATH entries, {} store paths, all_inputs_present={}, stdenv capture={}",
            lock.sidecar.env.len(),
            path_strs.len(),
            lock.store_paths.len(),
            all_inputs_present,
            has_coreutils
        );
        if all_inputs_present {
            assert!(has_coreutils, "stdenv/setup capture expected coreutils in PATH: {path_strs:?}");
        }
    }

    /// Exercises the live `stdenv/setup` capture path against an already-materialized
    /// `/nix/store/*-stdenv-linux` + `/nix/store/*-bash-*/bin/bash` when present on the host.
    #[test]
    fn live_stdenv_setup_capture_runs_when_stdenv_and_bash_exist() {
        let Ok(entries) = fs::read_dir("/nix/store") else {
            return;
        };
        let mut stdenv_path: Option<String> = None;
        let mut bash_path: Option<String> = None;
        for entry in entries.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if stdenv_path.is_none() && name.ends_with("-stdenv-linux") && p.join("setup").is_file() {
                stdenv_path = Some(p.to_string_lossy().into_owned());
            } else if bash_path.is_none()
                && name.contains("-bash-")
                && !name.ends_with(".drv")
                && p.join("bin/bash").is_file()
            {
                bash_path = Some(p.join("bin/bash").to_string_lossy().into_owned());
            }
            if stdenv_path.is_some() && bash_path.is_some() {
                break;
            }
        }
        let (Some(stdenv), Some(builder)) = (stdenv_path, bash_path) else {
            return;
        };

        let tmp = tempfile::tempdir().unwrap();
        let mut env = BTreeMap::new();
        env.insert("stdenv".to_string(), stdenv.clone());
        env.insert("builder".to_string(), builder.clone());
        env.insert("name".to_string(), "mantle-stdenv-smoke".to_string());
        env.insert("outputs".to_string(), "out".to_string());
        env.insert("nativeBuildInputs".to_string(), String::new());
        env.insert("buildInputs".to_string(), String::new());
        env.insert("CUSTOM_MANTLE_VAR".to_string(), "preserved".to_string());

        let parsed = ParsedDevShellDrv {
            root_drv_path: sp('1', "mantle-stdenv-smoke.drv"),
            builder,
            env,
            structured_attrs: false,
            output_names: ["out".to_string()].into_iter().collect(),
            root_output_paths: BTreeSet::new(),
            input_output_paths: [stdenv].into_iter().collect(),
            input_sources: BTreeSet::new(),
        };

        let capture = capture_stdenv_setup_env(tmp.path(), &parsed, None)
            .expect("stdenv/setup capture should succeed")
            .expect("stdenv and bash exist on disk");
        assert_eq!(capture.env.get("CUSTOM_MANTLE_VAR").map(String::as_str), Some("preserved"));
        let path_strs: Vec<String> = capture.path_entries.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        assert!(
            path_strs.iter().any(|p| p.contains("-coreutils-")),
            "expected coreutils in captured stdenv/setup PATH: {path_strs:?}"
        );
    }

    #[test]
    fn devshell_lock_from_drv_dump_with_capture_keeps_drv_exact_lock_on_unresolved_realise() {
        let tmp = tempfile::tempdir().unwrap();
        let fx = write_devshell_fixture(tmp.path());
        let flk = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
        let user_store = tmp.path().join("empty-user-store");
        let offline_realise = RealiseOptions {
            store_prefix: "/nix/store".to_string(),
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            gc_root_dir: None,
            user_store_dir: Some(user_store.clone()),
            offline: true,
            verbose: false,
        };
        let lock = devshell_lock_from_drv_dump_with_capture(
            tmp.path(),
            tmp.path(),
            &fx.root_drv,
            "default",
            "x86_64-linux",
            Some(flk),
            DrvDumpCaptureOptions {
                realise: Some(&offline_realise),
                user_store: Some(&user_store),
            },
        )
        .expect("unresolved offline realise should still preserve drv-exact lock");
        assert_fixture_lock(&lock, &fx);
        assert_eq!(lock.flake_lock_blake3, Some(hash_flake_lock_bytes(flk)));
    }

    #[test]
    fn probe_stdenv_capture_triggers_user_store_for_input_sources_only_in_user_store() {
        let Ok(entries) = fs::read_dir("/nix/store") else {
            return;
        };
        let mut real_store_paths = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if name.ends_with(".drv") {
                continue;
            }
            let abs = p.to_string_lossy().into_owned();
            if store_path_root(&abs).as_deref() == Some(abs.as_str()) {
                real_store_paths.push(abs);
                if real_store_paths.len() == 2 {
                    break;
                }
            }
        }
        if real_store_paths.len() < 2 {
            return;
        }
        let stdenv = &real_store_paths[0];
        let builder_root = &real_store_paths[1];

        let project = tempfile::tempdir().unwrap();
        let user_store = tempfile::tempdir().unwrap();
        let hook_src = sp('z', "hook.sh");
        let parsed = ParsedDevShellDrv {
            root_drv_path: sp('1', "nix-shell.drv"),
            builder: format!("{builder_root}/bin/bash"),
            env: BTreeMap::from([("stdenv".to_string(), stdenv.clone())]),
            structured_attrs: false,
            output_names: ["out".to_string()].into_iter().collect(),
            root_output_paths: BTreeSet::new(),
            input_output_paths: [stdenv.clone()].into_iter().collect(),
            input_sources: [hook_src.clone()].into_iter().collect(),
        };

        // Before hook.sh is materialized in user_store: stdenv and builder_root exist in
        // /nix/store, so partial-materialization probe succeeds without user_store overlay.
        let report_before =
            probe_stdenv_capture_store_paths(project.path(), &parsed, stdenv, builder_root, Some(user_store.path()))
                .unwrap()
                .expect("stdenv and builder_root exist in /nix/store");
        assert!(!report_before.used_user_store);
        assert!(report_before.missing_unresolved.contains(&hook_src));

        // Materialize hook.sh ONLY in user_store: probe must activate used_user_store.
        let hook_basename = Path::new(&hook_src).file_name().unwrap();
        fs::write(user_store.path().join(hook_basename), "export FROM_USER_STORE=1\n").unwrap();
        let report_after =
            probe_stdenv_capture_store_paths(project.path(), &parsed, stdenv, builder_root, Some(user_store.path()))
                .unwrap()
                .expect("stdenv and builder_root exist in /nix/store");
        assert!(
            report_after.used_user_store,
            "input_sources materialized only in user_store must trigger used_user_store"
        );
        assert_eq!(report_after.user_store_dir.as_deref(), Some(user_store.path()));
        assert!(!report_after.missing_unresolved.contains(&hook_src));

        // Missing stdenv still bails out cleanly with Ok(None).
        let missing_stdenv = sp('1', "missing-stdenv");
        let bailed = probe_stdenv_capture_store_paths(
            project.path(),
            &parsed,
            &missing_stdenv,
            builder_root,
            Some(user_store.path()),
        )
        .unwrap();
        assert!(bailed.is_none());
    }

    #[test]
    fn merge_stdenv_capture_prunes_materialized_non_bin_pkg_and_keeps_unmaterialized() {
        let user_store = tempfile::tempdir().unwrap();
        let lib_only = sp('m', "bats-assert-2.1.0");
        let real_tool = sp('n', "jq-1.7.1");
        let offline_tool = sp('p', "unmaterialized-tool-1.0");
        let captured_coreutils = sp('h', "coreutils-9.5");

        let lib_dir = user_store.path().join(Path::new(&lib_only).file_name().unwrap()).join("share/bats-assert");
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(lib_dir.join("load.bash"), "# library only\n").unwrap();

        let tool_bin = user_store.path().join(Path::new(&real_tool).file_name().unwrap()).join("bin");
        fs::create_dir_all(&tool_bin).unwrap();
        fs::write(tool_bin.join("jq"), "#!/bin/sh\n").unwrap();

        let mut lock = FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: DEFAULT_DEVSHELL_NAME.to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: None,
            drv_path: None,
            store_paths: vec![lib_only.clone(), real_tool.clone(), offline_tool.clone()],
            sidecar: ShellSidecar {
                version: SUPPORTED_SIDECAR_VERSION,
                env: BTreeMap::new(),
                path_entries: vec![
                    PathBuf::from(format!("{lib_only}/bin")),
                    PathBuf::from(format!("{real_tool}/bin")),
                    PathBuf::from(format!("{offline_tool}/bin")),
                ],
                hook: None,
            },
        };
        let capture = StdenvSetupCapture {
            env: BTreeMap::from([("CC".to_string(), "gcc".to_string())]),
            path_entries: vec![PathBuf::from(format!("{captured_coreutils}/bin"))],
        };

        merge_stdenv_capture(&mut lock, capture, Some(user_store.path())).unwrap();
        assert_eq!(lock.sidecar.path_entries, vec![
            PathBuf::from(format!("{real_tool}/bin")),
            PathBuf::from(format!("{offline_tool}/bin")),
            PathBuf::from(format!("{captured_coreutils}/bin")),
        ]);
        // Library-only store root remains in store_paths for realization/closure integrity.
        assert!(lock.store_paths.contains(&lib_only));
        assert!(lock.store_paths.contains(&real_tool));
        assert!(lock.store_paths.contains(&offline_tool));
        assert!(lock.store_paths.contains(&captured_coreutils));
    }

    #[test]
    fn filter_materialized_stdenv_inputs_keeps_materialized_and_strips_missing() {
        let user_store = tempfile::tempdir().unwrap();
        let present_usr = sp('q', "present-in-user-store-1.0");
        let missing_a = sp('r', "missing-local-drv-1.0");
        let missing_b = sp('s', "missing-build-input-2.0");

        let present_base = Path::new(&present_usr).file_name().unwrap();
        fs::create_dir_all(user_store.path().join(present_base).join("bin")).unwrap();

        let mut env = BTreeMap::from([
            ("nativeBuildInputs".to_string(), format!("{present_usr} {missing_a}")),
            ("buildInputs".to_string(), missing_b.clone()),
            ("UNRELATED_VAR".to_string(), missing_a.clone()),
        ]);
        filter_materialized_stdenv_inputs(&mut env, Some(user_store.path()));

        assert_eq!(env.get("nativeBuildInputs").map(String::as_str), Some(present_usr.as_str()));
        assert_eq!(env.get("buildInputs").map(String::as_str), Some(""));
        // Non-input-list env vars are left intact.
        assert_eq!(env.get("UNRELATED_VAR").map(String::as_str), Some(missing_a.as_str()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_stdenv_setup_env_succeeds_with_stdenv_and_bash_only_in_user_store_and_missing_inputs() {
        if !Path::new("/nix/store").is_dir() {
            return;
        }
        let host_bash = [
            Path::new("/run/current-system/sw/bin/bash"),
            Path::new("/usr/bin/bash"),
            Path::new("/bin/bash"),
        ]
        .into_iter()
        .find(|p| is_executable_file(p))
        .map(Path::to_path_buf)
        .or_else(|| {
            env::var_os("PATH").and_then(|path_var| {
                env::split_paths(&path_var).map(|dir| dir.join("bash")).find(|cand| is_executable_file(cand))
            })
        });
        let Some(host_bash) = host_bash else {
            return;
        };

        let project = tempfile::tempdir().unwrap();
        let user_store = tempfile::tempdir().unwrap();

        let stdenv_root = sp('v', "synthetic-stdenv-linux");
        let bash_root = sp('w', "synthetic-bash-5.3");
        let tool_root = sp('x', "synthetic-mytool-1.0");
        let coreutils_root = sp('y', "synthetic-coreutils-9.5");
        let missing_drv = sp('z', "uncached-local-drv-1.0");

        for p in [&stdenv_root, &bash_root, &tool_root, &coreutils_root, &missing_drv] {
            assert!(!Path::new(p).exists(), "{p} must not exist in host /nix/store");
        }

        let base = |p: &str| Path::new(p).file_name().unwrap().to_os_string();
        let stdenv_dir = user_store.path().join(base(&stdenv_root));
        let bash_bin_dir = user_store.path().join(base(&bash_root)).join("bin");
        let tool_bin_dir = user_store.path().join(base(&tool_root)).join("bin");
        let coreutils_bin_dir = user_store.path().join(base(&coreutils_root)).join("bin");
        for d in [&stdenv_dir, &bash_bin_dir, &tool_bin_dir, &coreutils_bin_dir] {
            fs::create_dir_all(d).unwrap();
        }

        let bash_wrapper = bash_bin_dir.join("bash");
        fs::write(&bash_wrapper, format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", host_bash.display())).unwrap();
        fs::set_permissions(&bash_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let tool_bin = tool_bin_dir.join("mytool");
        fs::write(&tool_bin, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&tool_bin, fs::Permissions::from_mode(0o755)).unwrap();

        // Mimic real Nixpkgs `$stdenv/setup::findInputs`: fail with exit 1 if any
        // `nativeBuildInputs` entry does not exist on disk inside `/nix/store`.
        let setup_script = format!(
            "set -eu\n\
             export CC=gcc\n\
             export USER_STORE_SETUP_MARKER=captured-via-overlay\n\
             PATH=\"{coreutils_root}/bin\"\n\
             for pkg in ${{nativeBuildInputs:-}}; do\n\
               if [ ! -e \"$pkg\" ]; then\n\
                 echo \"build input $pkg does not exist\" >&2\n\
                 exit 1\n\
               fi\n\
               if [ -d \"$pkg/bin\" ]; then\n\
                 PATH=\"$pkg/bin:$PATH\"\n\
               fi\n\
             done\n\
             export PATH\n"
        );
        fs::write(stdenv_dir.join("setup"), setup_script).unwrap();

        let builder = format!("{bash_root}/bin/bash");
        let mut env_map = BTreeMap::new();
        env_map.insert("stdenv".to_string(), stdenv_root.clone());
        env_map.insert("builder".to_string(), builder.clone());
        env_map.insert("name".to_string(), "nix-shell".to_string());
        env_map.insert("outputs".to_string(), "out".to_string());
        env_map.insert("nativeBuildInputs".to_string(), format!("{tool_root} {missing_drv}"));
        env_map.insert("buildInputs".to_string(), String::new());
        env_map.insert("CUSTOM_DEV_VAR".to_string(), "from-drv".to_string());

        let parsed = ParsedDevShellDrv {
            root_drv_path: sp('1', "nix-shell.drv"),
            builder,
            env: env_map,
            structured_attrs: false,
            output_names: ["out".to_string()].into_iter().collect(),
            root_output_paths: BTreeSet::new(),
            input_output_paths: [stdenv_root, bash_root, tool_root.clone(), missing_drv.clone()].into_iter().collect(),
            input_sources: BTreeSet::new(),
        };

        let capture = capture_stdenv_setup_env(project.path(), &parsed, Some(user_store.path()))
            .expect("capture_stdenv_setup_env must succeed when stdenv+bash live only in user_store")
            .expect("stdenv and bash exist in user_store");
        assert_eq!(capture.env.get("CC").map(String::as_str), Some("gcc"));
        assert_eq!(capture.env.get("USER_STORE_SETUP_MARKER").map(String::as_str), Some("captured-via-overlay"));
        assert_eq!(capture.env.get("CUSTOM_DEV_VAR").map(String::as_str), Some("from-drv"));
        assert!(capture.path_entries.contains(&PathBuf::from(format!("{tool_root}/bin"))));
        assert!(capture.path_entries.contains(&PathBuf::from(format!("{coreutils_root}/bin"))));

        // Merging over the ATerm lock keeps the unmaterialized drv's `<pkg>/bin` and adds captured entries.
        let mut lock = build_aterm_devshell_lock(&parsed, "default", "x86_64-linux", None).unwrap();
        merge_stdenv_capture(&mut lock, capture, Some(user_store.path())).unwrap();
        assert_eq!(lock.sidecar.env.get("CC").map(String::as_str), Some("gcc"));
        assert!(lock.sidecar.path_entries.contains(&PathBuf::from(format!("{missing_drv}/bin"))));
        assert!(lock.sidecar.path_entries.contains(&PathBuf::from(format!("{tool_root}/bin"))));
        assert!(lock.sidecar.path_entries.contains(&PathBuf::from(format!("{coreutils_root}/bin"))));
    }

    #[test]
    fn structured_attrs_json_flattens_nested_arrays_nulls_and_path_array() {
        let tmp = tempfile::tempdir().unwrap();
        let root = sp('d', "structured-nested.drv");
        let bash = format!("{}/bin/bash", sp('b', "bash-5.3"));
        let curl_bin = sp('1', "curl-8.9.1-bin");
        let curl_dev = sp('2', "curl-8.9.1-dev");
        let extra_tool = sp('3', "extra-tool-1.0");
        let json = serde_json::json!({
            "name": "structured-nested",
            "nativeBuildInputs": [curl_bin, null, false, [curl_dev]],
            "buildInputs": [null, format!("{extra_tool}/")],
            "PATH": ["", "   ", "/path-not-set", format!(" {extra_tool}/libexec "), "/build/bin"],
            "shellHook": ["export HOOK_A=1", "export HOOK_B=2"],
            "CUSTOM_VAR": "structured-ok",
            "BOOL_FALSE": false,
            "NULL_VAR": null,
            "OBJ_IGNORED": { "k": "v" }
        })
        .to_string();
        let drv = aterm_drv(&[("out", &sp('4', "structured-nested"))], &[], &[], &bash, &[("__json", &json)]);
        fs::write(tmp.path().join(Path::new(&root).file_name().unwrap()), drv).unwrap();

        let lock = devshell_lock_from_dumped_drvs(tmp.path(), &root, "default", "x86_64-linux", None).unwrap();
        assert_eq!(lock.sidecar.env.get("CUSTOM_VAR").map(String::as_str), Some("structured-ok"));
        assert_eq!(lock.sidecar.env.get("BOOL_FALSE").map(String::as_str), Some(""));
        assert_eq!(lock.sidecar.env.get("NULL_VAR").map(String::as_str), Some(""));
        assert!(!lock.sidecar.env.contains_key("OBJ_IGNORED"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("export HOOK_A=1\nexport HOOK_B=2"));
        assert_eq!(lock.sidecar.path_entries, vec![
            PathBuf::from(format!("{curl_bin}/bin")),
            PathBuf::from(format!("{curl_dev}/bin")),
            PathBuf::from(format!("{extra_tool}/bin")),
            PathBuf::from(format!("{extra_tool}/libexec")),
        ]);
        assert!(lock.store_paths.contains(&curl_bin));
        assert!(lock.store_paths.contains(&curl_dev));
        assert!(lock.store_paths.contains(&extra_tool));

        // Invalid JSON and non-object JSON in __json fail cleanly.
        let bad_json_drv = sp('5', "bad-json.drv");
        let drv_bad = aterm_drv(&[("out", &sp('6', "bad-json"))], &[], &[], &bash, &[("__json", "{not-json")]);
        fs::write(tmp.path().join(Path::new(&bad_json_drv).file_name().unwrap()), drv_bad).unwrap();
        assert!(devshell_lock_from_dumped_drvs(tmp.path(), &bad_json_drv, "default", "x86_64-linux", None).is_err());

        let arr_json_drv = sp('7', "arr-json.drv");
        let drv_arr = aterm_drv(&[("out", &sp('8', "arr-json"))], &[], &[], &bash, &[("__json", "[1,2,3]")]);
        fs::write(tmp.path().join(Path::new(&arr_json_drv).file_name().unwrap()), drv_arr).unwrap();
        assert!(devshell_lock_from_dumped_drvs(tmp.path(), &arr_json_drv, "default", "x86_64-linux", None).is_err());

        // Overly deep nested arrays return None instead of recursing unboundedly.
        let mut deep = serde_json::Value::String("leaf".to_string());
        for _ in 0..(MAX_JSON_ARRAY_DEPTH + 4) {
            deep = serde_json::Value::Array(vec![deep]);
        }
        assert_eq!(json_value_to_env_string(&deep, " "), None);
    }

    #[test]
    fn store_path_root_and_path_entries_handle_multi_output_and_whitespace_segments() {
        let base_pkg = sp('a', "curl-8.9.1");
        let bin_pkg = sp('a', "curl-8.9.1-bin");
        let dev_pkg = sp('a', "curl-8.9.1-dev");

        // Multi-output `-bin` path before shorter base prefix must NOT be truncated to base_pkg.
        let combined = format!("{bin_pkg} {base_pkg}");
        assert_eq!(store_path_root(&combined).as_deref(), Some(bin_pkg.as_str()));
        assert_eq!(store_path_root(&format!("{dev_pkg}/bin/curl-config")).as_deref(), Some(dev_pkg.as_str()));
        // Invalid leading `/nix/store/bad` must not mask a valid store path after it.
        assert_eq!(store_path_root(&format!("/nix/store/short {bin_pkg}")).as_deref(), Some(bin_pkg.as_str()));

        // Empty, whitespace-only, sandbox, and homeless-shelter PATH segments are dropped everywhere.
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        for seg in [
            "",
            "   ",
            "\t",
            "/path-not-set",
            "/build",
            "/build/bin",
            "/homeless-shelter/bin",
            "$PATH",
            &format!("  {bin_pkg}/bin  "),
            &format!("{dev_pkg}/bin"),
            &format!("{bin_pkg}/bin"),
        ] {
            push_path_entry(seg, &mut entries, &mut seen).unwrap();
        }
        assert_eq!(entries, vec![
            PathBuf::from(format!("{bin_pkg}/bin")),
            PathBuf::from(format!("{dev_pkg}/bin")),
        ]);

        // Sanitizer also prunes whitespace-only and /build entries.
        let mut lock = FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: DEFAULT_DEVSHELL_NAME.to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: None,
            drv_path: None,
            store_paths: Vec::new(),
            sidecar: ShellSidecar {
                version: SUPPORTED_SIDECAR_VERSION,
                env: BTreeMap::new(),
                path_entries: vec![
                    PathBuf::from("   "),
                    PathBuf::from("/build/tools"),
                    PathBuf::from(format!("{bin_pkg}/bin")),
                ],
                hook: None,
            },
        };
        sanitize_devshell_lock(&mut lock);
        assert_eq!(lock.sidecar.path_entries, vec![PathBuf::from(format!("{bin_pkg}/bin"))]);
    }

    #[test]
    fn read_dumped_drv_rejects_traversal_symlinks_empty_and_malformed_aterm() {
        let tmp = tempfile::tempdir().unwrap();
        let bash = format!("{}/bin/bash", sp('b', "bash-5.3"));

        // Non-/nix/store and traversal paths must be rejected fail-closed even when ending in `.drv`.
        for bad_path in [
            "../etc/evil.drv",
            "/tmp/evil.drv",
            "/nix/store/sub/evil.drv",
            "/nix/store/.drv",
            "/nix/store/.hidden.drv",
            "/nix/store/bad\nname.drv",
            "evil.drv",
        ] {
            let err = read_dumped_drv(tmp.path(), bad_path).unwrap_err().to_string();
            assert!(err.contains("invalid derivation path"), "for {bad_path}: {err}");
        }

        // Empty and truncated/trailing-garbage ATerm files return clean Eval errors.
        let empty_drv = sp('1', "empty.drv");
        fs::write(tmp.path().join(Path::new(&empty_drv).file_name().unwrap()), b"").unwrap();
        assert!(read_dumped_drv(tmp.path(), &empty_drv).is_err());

        let trailing_drv = sp('2', "trailing.drv");
        let valid_aterm = aterm_drv(&[("out", &sp('3', "trailing"))], &[], &[], &bash, &[]);
        fs::write(tmp.path().join(Path::new(&trailing_drv).file_name().unwrap()), format!("{valid_aterm}GARBAGE"))
            .unwrap();
        assert!(read_dumped_drv(tmp.path(), &trailing_drv).is_err());

        // Symlink inside dump_dir must NOT be followed.
        let outside = tmp.path().join("outside-valid.drv");
        fs::write(&outside, &valid_aterm).unwrap();
        let sym_drv = sp('4', "symlinked.drv");
        std::os::unix::fs::symlink(&outside, tmp.path().join(Path::new(&sym_drv).file_name().unwrap())).unwrap();
        assert!(read_dumped_drv(tmp.path(), &sym_drv).is_err());

        // Input derivation missing requested output name returns a clean error.
        let sub_drv = sp('5', "sub.drv");
        fs::write(
            tmp.path().join(Path::new(&sub_drv).file_name().unwrap()),
            aterm_drv(&[("out", &sp('6', "sub"))], &[], &[], &bash, &[]),
        )
        .unwrap();
        let root_drv = sp('7', "missing-out.drv");
        fs::write(
            tmp.path().join(Path::new(&root_drv).file_name().unwrap()),
            aterm_drv(&[("out", &sp('8', "missing-out"))], &[(sub_drv.as_str(), &["nonexistent"])], &[], &bash, &[]),
        )
        .unwrap();
        let err = parse_dumped_devshell_drv(tmp.path(), &root_drv).unwrap_err().to_string();
        assert!(err.contains("no output named 'nonexistent'"), "{err}");
    }
}
