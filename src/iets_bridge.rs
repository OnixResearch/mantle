//! Zero-Nix subprocess bridge to the standalone `numtide/iets` evaluator.
//!
//! Keeps a clean LGPL-safe process boundary: Mantle never links `iets` as a library,
//! instead invoking the external `iets` binary (`IETS_BIN` > `$HOME/.local/bin/iets` > `PATH`)
//! for local Nix expression evaluation, flake attribute evaluation, derivation instantiation
//! (`iets plumbing resolve`), and `devShell` environment capture (`iets print-dev-env --json`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

use crunch_shell::ShellSidecar;

use crate::errors::RunError;
use crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA;
use crate::flake_devshell_bridge::FlakeDevShellLock;
use crate::flake_devshell_bridge::hash_flake_lock_bytes;
use crate::flake_devshell_bridge::import_from_nix_print_dev_env_json;
use crate::flake_devshell_bridge::validate_devshell_name;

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

/// Evaluate a flake `devShell` via `iets print-dev-env` and parse it into a cacheable
/// [`FlakeDevShellLock`].
///
/// Invokes `iets print-dev-env --json [--builder <grpc_store_url>] <installable>` in
/// `project_dir`, accepts either JSON (`--json`) or bash script output, strips Nix sandbox
/// variables (such as `HOME=/homeless-shelter`, `NIX_BUILD_TOP`, `TMPDIR`), computes
/// `flake_lock_blake3` from `project_dir/flake.lock` when present, and collects all
/// referenced `/nix/store/<hash>-<name>` paths.
pub fn eval_devshell_via_iets(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
    grpc_store_url: Option<&str>,
) -> Result<FlakeDevShellLock, RunError> {
    let iets_bin = require_iets_bin()?;
    validate_system(system)?;

    let (resolved_name, installable) = build_devshell_installable(name, system)?;
    let args = build_print_dev_env_args(&installable, grpc_store_url)?;
    let output = run_iets_command(&iets_bin, &args, project_dir, "print-dev-env")?;

    let flake_lock_bytes = read_optional_flake_lock(project_dir)?;
    parse_iets_print_dev_env_output(
        &output.stdout,
        &resolved_name,
        system,
        flake_lock_bytes.as_deref(),
    )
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
        return Err(RunError::Eval(
            "iets eval options --json and --raw are mutually exclusive".to_string(),
        ));
    }

    let iets_bin = require_iets_bin()?;
    let args = build_eval_expr_args(expr, json, raw);
    let output = run_iets_command(&iets_bin, &args, cwd, "eval")?;
    utf8_stdout(output.stdout, "iets eval")
}

/// Evaluate a flake attribute reference via `iets eval [--json|--raw] <flake_ref>`
/// and return stdout.
pub fn eval_flake_attr_via_iets(
    flake_ref: &str,
    json: bool,
    raw: bool,
    cwd: &Path,
) -> Result<String, RunError> {
    validate_target_arg(flake_ref, "flake reference")?;
    if json && raw {
        return Err(RunError::Eval(
            "iets eval options --json and --raw are mutually exclusive".to_string(),
        ));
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
                let derived_name = frag
                    .rsplit('.')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default");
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

fn build_print_dev_env_args(
    installable: &str,
    grpc_store_url: Option<&str>,
) -> Result<Vec<OsString>, RunError> {
    let mut args = vec![OsString::from("print-dev-env"), OsString::from("--json")];
    if let Some(raw_url) = grpc_store_url {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with('-') || trimmed.contains('\0') || trimmed.contains('\n') {
                return Err(RunError::Eval(format!(
                    "invalid iets builder/store URL '{trimmed}'"
                )));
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
    let output = Command::new(iets_bin)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|err| {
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
        return Err(RunError::Eval(format!(
            "iets {subcommand_label} failed ({code_desc}): {stderr}"
        )));
    }

    Ok(output)
}

fn utf8_stdout(bytes: Vec<u8>, label: &str) -> Result<String, RunError> {
    String::from_utf8(bytes)
        .map_err(|err| RunError::Eval(format!("{label} emitted non-UTF-8 stdout: {err}")))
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

fn read_optional_flake_lock(project_dir: &Path) -> Result<Option<Vec<u8>>, RunError> {
    let lock_path = project_dir.join("flake.lock");
    let meta = match fs::metadata(&lock_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Internal(format!(
                "failed to stat '{}': {err}",
                lock_path.display()
            )));
        }
    };
    if usize::try_from(meta.len()).unwrap_or(usize::MAX) > MAX_FLAKE_LOCK_BYTES {
        return Err(RunError::Eval(format!(
            "flake.lock '{}' exceeds limit of {MAX_FLAKE_LOCK_BYTES} bytes",
            lock_path.display()
        )));
    }
    let bytes = fs::read(&lock_path).map_err(|err| {
        RunError::Internal(format!("failed to read '{}': {err}", lock_path.display()))
    })?;
    Ok(Some(bytes))
}

// ── Instantiate output parsing ───────────────────────────────────────────────

fn parse_instantiate_output(stdout: &[u8], target: &str) -> Result<Vec<PathBuf>, RunError> {
    let text = std::str::from_utf8(stdout).map_err(|err| {
        RunError::Eval(format!("iets instantiate output for '{target}' is not valid UTF-8: {err}"))
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(RunError::Eval(format!(
            "iets instantiate produced no derivations for '{target}'"
        )));
    }

    let mut drvs = Vec::new();
    let mut seen = BTreeSet::new();

    if trimmed.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
            RunError::Eval(format!("invalid JSON from iets plumbing resolve for '{target}': {err}"))
        })?;
        let roots = value
            .get("roots")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                RunError::Eval(format!(
                    "iets plumbing resolve JSON for '{target}' is missing array field 'roots'"
                ))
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
        return Err(RunError::Eval(format!(
            "iets instantiate resolved zero derivation paths for '{target}'"
        )));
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
        !s.is_empty() && s != NIX_PATH_NOT_SET_SENTINEL && !s.starts_with(NIX_HOMELESS_SHELTER)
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
                let seg = seg.trim();
                if seg.is_empty() || seg == NIX_PATH_NOT_SET_SENTINEL || seg.starts_with('$') {
                    continue;
                }
                if path_seen.insert(seg.to_string()) {
                    if path_entries.len() >= MAX_PATH_ENTRIES {
                        return Err(RunError::Eval(format!(
                            "devShell PATH entry count exceeds limit of {MAX_PATH_ENTRIES}"
                        )));
                    }
                    path_entries.push(PathBuf::from(seg));
                }
            }
        } else if key == "shellHook" {
            if !val.trim().is_empty() {
                hook = Some(val);
            }
        } else if !is_sandbox_transient_var(key) && val != NIX_HOMELESS_SHELTER {
            if !env.contains_key(key) && env.len() >= MAX_ENV_VARS {
                return Err(RunError::Eval(format!(
                    "devShell env var count exceeds limit of {MAX_ENV_VARS}"
                )));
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

fn scan_nix_store_paths(text: &str, out: &mut BTreeSet<String>) -> Result<(), RunError> {
    let bytes = text.as_bytes();
    let prefix_bytes = NIX_STORE_PREFIX.as_bytes();
    let min_tail_len = NIX_STORE_HASH_LEN + 2;
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        let Some(rel_offset) = text[cursor..].find(NIX_STORE_PREFIX) else {
            break;
        };
        let start = cursor + rel_offset;
        let hash_start = start + prefix_bytes.len();
        if hash_start + min_tail_len > bytes.len() {
            break;
        }
        let hash_end = hash_start + NIX_STORE_HASH_LEN;
        let valid_hash = bytes[hash_start..hash_end]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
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
                if !out.contains(candidate) && out.len() >= MAX_STORE_PATHS {
                    return Err(RunError::Eval(format!(
                        "devShell store_paths count exceeds limit of {MAX_STORE_PATHS}"
                    )));
                }
                out.insert(candidate.to_string());
            }
        }
        cursor = name_end.max(hash_start);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::PermissionsExt;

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
        assert_eq!(
            resolve_iets_bin_from(None, Some(home_dir.as_os_str()), Some(path_dir.as_os_str())),
            Some(home_bin)
        );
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
    fn eval_devshell_via_iets_parses_json_records_args_and_strips_sandbox_vars() {
        let _env_lock = lock_process_env();
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let flake_lock_bytes = br#"{"nodes":{},"root":"root","version":7}"#;
        fs::write(project_dir.join("flake.lock"), flake_lock_bytes).unwrap();

        let args_log = tmp.path().join("args.log");
        let stub_script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\ncat <<'EOF'\n{}\nEOF\n",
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

        let lock = eval_devshell_via_iets(
            &project_dir,
            Some("ci"),
            "x86_64-linux",
            Some("unix:///tmp/nix-daemon.sock"),
        )
        .unwrap();

        let recorded_args: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            recorded_args,
            vec![
                "print-dev-env",
                "--json",
                "--builder",
                "unix:///tmp/nix-daemon.sock",
                ".#devShells.x86_64-linux.ci",
            ]
        );

        assert_eq!(lock.name, "ci");
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.flake_lock_blake3, Some(hash_flake_lock_bytes(flake_lock_bytes)));
        assert_eq!(lock.sidecar.env.get("CARGO_TERM_COLOR").map(String::as_str), Some("always"));
        assert!(!lock.sidecar.env.contains_key("HOME"));
        assert!(!lock.sidecar.env.contains_key("NIX_BUILD_TOP"));
        assert!(!lock.sidecar.env.contains_key("TMPDIR"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("export MY_HOOK=1"));
        assert_eq!(
            lock.store_paths,
            vec![
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-rustc-1.85",
                "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-cargo-1.85",
            ]
        );
    }

    #[test]
    fn eval_devshell_via_iets_parses_bash_script_output_and_strips_homeless_shelter() {
        let _env_lock = lock_process_env();
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj-sh");
        fs::create_dir_all(&project_dir).unwrap();

        let stub_script = r#"#!/bin/sh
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
        assert_eq!(
            lock.store_paths,
            vec![
                "/nix/store/cccccccccccccccccccccccccccccccc-gcc-14",
                "/nix/store/dddddddddddddddddddddddddddddddd-pkg-config",
            ]
        );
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
        let recorded: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        assert_eq!(recorded, vec!["eval", "--json", "--expr", "40 + 2"]);

        let flake_out = eval_flake_attr_via_iets(".#packages.x86_64-linux.hello.name", false, true, tmp.path()).unwrap();
        assert_eq!(flake_out.trim(), r#"{"answer":42}"#);
        let recorded_flake: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            recorded_flake,
            vec!["eval", "--raw", ".#packages.x86_64-linux.hello.name"]
        );

        let drvs = instantiate_via_iets(".#default", tmp.path()).unwrap();
        assert_eq!(
            drvs,
            vec![PathBuf::from("/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-demo.drv")]
        );
        let recorded_inst: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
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
        let drvs = instantiate_with_dump_dir_via_iets(
            nix_file.to_str().unwrap(),
            &dump_dir,
            tmp.path(),
        )
        .unwrap();
        assert_eq!(drvs.len(), 1);
        let drv_name = drvs[0].file_name().unwrap().to_str().unwrap();
        assert!(drv_name.ends_with("-mantle-iets-smoke.drv"));
        assert!(dump_dir.join(drv_name).is_file());
    }
}
