//! First-class zero-Nix `devenv` bridge and zero-config devShell auto-discovery for Mantle.
//!
//! Imports and replays a `devenv` environment (`devenv.nix` + `devenv.yaml` + `devenv.lock` +
//! `.devenv/profile`) into a [`FlakeDevShellLock`] / [`ShellSidecar`] without requiring `nix` or
//! `devenv` to be installed:
//!
//! 1. [`import_from_devenv_dir`] checks in priority order:
//!    - `<dir>/.mantle/devshell-lock/devenv.json` (verified fresh via combined BLAKE3 of
//!      `devenv.yaml`, `devenv.lock`, `devenv.nix`),
//!    - `<dir>/.devenv/profile` (materialized devenv profile directory, optional
//!      `<profile>/devenv-shell-env`, `<dir>/.devenv/shell-env.json`, or
//!      `<dir>/.devenv/print-dev-env.sh`),
//!    - Static `env.<KEY> = "..."` / `enterShell` fallback from `devenv.nix` when self-contained,
//!      or a crisp actionable error telling the user how to capture.
//! 2. [`import_from_devenv_print_dev_env`] parses both `devenv print-dev-env --json` and plain
//!    shell-script `devenv print-dev-env` output (`export KEY='...'`, `declare -x KEY='...'`,
//!    `KEY='...'`, `PATH=...`, `DEVENV_*`).
//! 3. [`auto_discover_devshell`] resolves `.mantle/devshell-lock/<name>.json` -> `crunch.ncl` ->
//!    `.mantle/devshell-lock/devenv.json` / `.devenv/profile` seamlessly.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use crunch_shell::ShellSidecar;

use crate::errors::RunError;
use crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA;
use crate::flake_devshell_bridge::FlakeDevShellBridgeError;
use crate::flake_devshell_bridge::FlakeDevShellLock;
use crate::flake_devshell_bridge::devshell_lock_path;
use crate::flake_devshell_bridge::import_from_nix_direnv_rc;
use crate::flake_devshell_bridge::import_from_nix_direnv_rc_with_path;
use crate::flake_devshell_bridge::import_from_nix_print_dev_env_json;
use crate::flake_devshell_bridge::is_devshell_lock_fresh;
pub use crate::flake_devshell_bridge::is_nix_sandbox_internal_var;
use crate::flake_devshell_bridge::is_nix_sandbox_path_entry;
use crate::flake_devshell_bridge::load_devshell_lock;
use crate::flake_devshell_bridge::parse_nix_shell_env_script;
use crate::flake_devshell_bridge::validate_devshell_name;

/// Canonical devShell lock name for imported `devenv` environments.
pub const DEVENV_DEVSHELL_NAME: &str = "devenv";
/// Default relative directory holding persisted devShell locks.
pub const DEVSHELL_LOCK_REL_DIR: &str = ".mantle/devshell-lock";
/// Default relative path to a persisted `devenv` lock file.
pub const DEVENV_LOCK_REL_PATH: &str = ".mantle/devshell-lock/devenv.json";

const DEVENV_FINGERPRINT_DOMAIN: &[u8] = b"mantle.devenv-inputs.v1\0";
const SUPPORTED_SIDECAR_VERSION: u32 = 1;
const NIX_STORE_PREFIX: &str = "/nix/store/";
const NIX_STORE_HASH_LEN: usize = 32;
const NIX_DERIVATION_SUFFIX: &str = ".drv";
const BLAKE3_HEX_LEN: usize = 64;

const MAX_DEVENV_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_PRINT_DEV_ENV_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENV_VARS: usize = 4096;
const MAX_PATH_ENTRIES: usize = 4096;
const MAX_STORE_PATHS: usize = 16_384;
const MAX_PROFILE_BIN_SCAN_ENTRIES: usize = 4096;
const MAX_DEVENV_DIR_SCAN_ENTRIES: usize = 65_536;
const MAX_GC_DIR_SCAN_ENTRIES: usize = 4096;
const MAX_SYSTEM_BYTES: usize = 64;

const TRANSIENT_ENV_VARS: &[&str] = &[
    "TEMP",
    "TMP",
    "TMPDIR",
    "TEMPDIR",
    "HOME",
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

const _: () = {
    assert!(!DEVENV_DEVSHELL_NAME.is_empty());
    assert!(NIX_STORE_HASH_LEN == 32);
    assert!(BLAKE3_HEX_LEN == 64);
    assert!(MAX_ENV_VARS > 0);
    assert!(MAX_PATH_ENTRIES > 0);
    assert!(MAX_STORE_PATHS > 0);
};

/// Origin of a discovered `devenv` environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevenvSource {
    /// Fresh `.mantle/devshell-lock/devenv.json` matching `(devenv.yaml, devenv.lock, devenv.nix)`.
    FreshLock(PathBuf),
    /// Existing materialized `.devenv/profile` directory.
    MaterializedProfile(PathBuf),
    /// Evaluated `.devenv/gc/shell` derivation output (without `.devenv/profile`).
    EvaluatedGcShell(PathBuf),
    /// Newest evaluated `.devenv/shell-*.sh` script (without `.devenv/profile`).
    EvaluatedShellScript(PathBuf),
    /// Saved `.devenv/print-dev-env.sh` capture file.
    CapturedPrintDevEnv(PathBuf),
    /// Self-contained static `env.*` / `enterShell` declarations in `devenv.nix`.
    StaticDevenvNix(PathBuf),
}

/// Result of zero-config devShell auto-discovery in a project directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoDiscovery {
    /// Fresh persisted lock at `.mantle/devshell-lock/<name>.json`.
    FlakeLock { path: PathBuf, lock: FlakeDevShellLock },
    /// Native Mantle project file (`crunch.ncl` or `mantle-project.ncl`).
    CrunchNcl(PathBuf),
    /// Zero-Nix replayed `devenv` environment.
    Devenv { source: DevenvSource, lock: FlakeDevShellLock },
}

/// Errors returned by the zero-Nix `devenv` bridge and devShell auto-discovery.
#[derive(Debug)]
pub enum DevenvBridgeError {
    /// Invalid target system triple.
    InvalidSystem { system: String, reason: &'static str },
    /// Invalid devShell selector name.
    InvalidDevShellName { name: String, reason: &'static str },
    /// Input file exceeded configured byte limit.
    InputTooLarge {
        kind: &'static str,
        bytes: usize,
        limit_bytes: usize,
    },
    /// Malformed or unrecognizable `devenv print-dev-env` output.
    InvalidPrintDevEnv(String),
    /// Malformed `.devenv/shell-env.json` payload.
    InvalidShellEnvJson(String),
    /// Extracted collection exceeded safety limit.
    LimitExceeded { kind: &'static str, limit: usize },
    /// No fresh lock or materialized `.devenv/profile` was found in the project directory.
    NoMaterializedDevenv { project_dir: PathBuf, stale_lock: bool },
    /// No devShell surface (`crunch.ncl`, fresh lock, or `.devenv/profile`) was found.
    NoDevShellFound { project_dir: PathBuf, name: String },
    /// Delegated error from the flake devShell lock layer.
    FlakeBridge(FlakeDevShellBridgeError),
    /// Filesystem I/O error.
    Io { context: String, source: io::Error },
}

impl fmt::Display for DevenvBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSystem { system, reason } => {
                write!(f, "invalid system '{system}': {reason}")
            }
            Self::InvalidDevShellName { name, reason } => {
                write!(f, "invalid devShell name '{name}': {reason}")
            }
            Self::InputTooLarge {
                kind,
                bytes,
                limit_bytes,
            } => write!(f, "{kind} size {bytes} bytes exceeds limit of {limit_bytes} bytes"),
            Self::InvalidPrintDevEnv(msg) => write!(f, "invalid devenv print-dev-env input: {msg}"),
            Self::InvalidShellEnvJson(msg) => write!(f, "invalid devenv shell-env.json: {msg}"),
            Self::LimitExceeded { kind, limit } => write!(f, "{kind} count exceeds limit of {limit}"),
            Self::NoMaterializedDevenv {
                project_dir,
                stale_lock,
            } => {
                let stale_note = if *stale_lock {
                    " (cached .mantle/devshell-lock/devenv.json is stale against devenv.{yaml,lock,nix})"
                } else {
                    ""
                };
                write!(
                    f,
                    "no fresh devenv lock or materialized .devenv/profile found in '{}'{stale_note}. \
                     Capture the environment with `devenv print-dev-env > .devenv/print-dev-env.sh` \
                     or import it with `mantle develop --from-devenv <file> --write-flake-lock .mantle/devshell-lock`",
                    project_dir.display()
                )
            }
            Self::NoDevShellFound { project_dir, name } => write!(
                f,
                "no devShell found in '{}' (checked .mantle/devshell-lock/{name}.json, crunch.ncl, \
                 .mantle/devshell-lock/devenv.json, and .devenv/profile). \
                 Create crunch.ncl, write a lock via --write-flake-lock .mantle/devshell-lock, \
                 or capture a devenv shell via `devenv print-dev-env > .devenv/print-dev-env.sh`",
                project_dir.display()
            ),
            Self::FlakeBridge(err) => write!(f, "{err}"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for DevenvBridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::FlakeBridge(err) => Some(err),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<FlakeDevShellBridgeError> for DevenvBridgeError {
    fn from(error: FlakeDevShellBridgeError) -> Self {
        Self::FlakeBridge(error)
    }
}

impl From<DevenvBridgeError> for RunError {
    fn from(error: DevenvBridgeError) -> Self {
        RunError::Internal(error.to_string())
    }
}

/// Compute a deterministic, domain-separated BLAKE3 fingerprint over `(devenv.yaml, devenv.lock,
/// devenv.nix)` byte slices. Returns `None` when all three inputs are absent.
pub fn hash_devenv_input_slices(
    devenv_yaml: Option<&[u8]>,
    devenv_lock: Option<&[u8]>,
    devenv_nix: Option<&[u8]>,
) -> Option<String> {
    if devenv_yaml.is_none() && devenv_lock.is_none() && devenv_nix.is_none() {
        return None;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(DEVENV_FINGERPRINT_DOMAIN);
    for (label, maybe_bytes) in [
        ("devenv.yaml", devenv_yaml),
        ("devenv.lock", devenv_lock),
        ("devenv.nix", devenv_nix),
    ] {
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        match maybe_bytes {
            Some(bytes) => {
                hasher.update(&[1u8]);
                let len_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                hasher.update(&len_u64.to_be_bytes());
                hasher.update(bytes);
            }
            None => {
                hasher.update(&[0u8]);
            }
        }
    }
    let digest = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Some(digest)
}

/// Compute the combined BLAKE3 fingerprint of `devenv.yaml`, `devenv.lock`, and `devenv.nix` in
/// `project_dir`. Returns `Ok(None)` when none of those three files exist.
pub fn compute_devenv_fingerprint(project_dir: &Path) -> Result<Option<String>, DevenvBridgeError> {
    let yaml = read_optional_bounded_file(&project_dir.join("devenv.yaml"), "devenv.yaml", MAX_DEVENV_INPUT_BYTES)?;
    let lock = read_optional_bounded_file(&project_dir.join("devenv.lock"), "devenv.lock", MAX_DEVENV_INPUT_BYTES)?;
    let nix = read_optional_bounded_file(&project_dir.join("devenv.nix"), "devenv.nix", MAX_DEVENV_INPUT_BYTES)?;
    Ok(hash_devenv_input_slices(yaml.as_deref(), lock.as_deref(), nix.as_deref()))
}

/// Verify whether a persisted `devenv` [`FlakeDevShellLock`] is fresh against the current
/// `(devenv.yaml, devenv.lock, devenv.nix)` files in `project_dir`.
///
/// Fails closed (returns `Ok(false)`) whenever any of `devenv.yaml`, `devenv.lock`, or `devenv.nix`
/// changed, appeared, or disappeared relative to `lock.flake_lock_blake3`.
pub fn is_devenv_lock_fresh(lock: &FlakeDevShellLock, project_dir: &Path) -> Result<bool, DevenvBridgeError> {
    let current = compute_devenv_fingerprint(project_dir)?;
    Ok(match (&lock.flake_lock_blake3, current) {
        (Some(expected), Some(actual)) => *expected == actual,
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    })
}

/// Import a `devenv` environment from a project directory with zero Nix evaluation.
///
/// Resolution priority:
/// 1. `<dir>/.mantle/devshell-lock/devenv.json` (verified fresh via combined BLAKE3 of
///    `devenv.yaml`, `devenv.lock`, `devenv.nix`),
/// 2. `<dir>/.devenv/profile` (materialized profile directory + optional `<profile>/devenv-shell-env`,
///    `<dir>/.devenv/shell-env.json`, or `<dir>/.devenv/print-dev-env.sh`),
/// 3. `<dir>/.devenv/print-dev-env.sh` capture file, or self-contained static `env.*` / `enterShell`
///    declarations in `devenv.nix`; otherwise returns an actionable error.
pub fn import_from_devenv_dir(project_dir: &Path, system: &str) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    let (_, lock) = import_from_devenv_dir_with_source(project_dir, system)?;
    Ok(lock)
}

fn import_from_devenv_dir_with_source(
    project_dir: &Path,
    system: &str,
) -> Result<(DevenvSource, FlakeDevShellLock), DevenvBridgeError> {
    validate_system(system)?;

    // Priority 1: Fresh cached `.mantle/devshell-lock/devenv.json`.
    let lock_path = project_dir.join(DEVENV_LOCK_REL_PATH);
    let mut saw_stale_lock = false;
    if lock_path.is_file() {
        let lock = load_devshell_lock(&lock_path)?;
        if is_devenv_lock_fresh(&lock, project_dir)? {
            return Ok((DevenvSource::FreshLock(lock_path), lock));
        }
        saw_stale_lock = true;
    }

    // Priority 2: Materialized `.devenv/profile` directory (enriched by `.devenv/gc/shell`,
    // newest `.devenv/shell-*.sh`, `<profile>/devenv-shell-env`, `.devenv/shell-env.json`, or
    // `.devenv/print-dev-env.sh`).
    let profile_path = project_dir.join(".devenv").join("profile");
    if profile_path.is_dir() {
        let lock = import_from_materialized_profile(project_dir, &profile_path, system)?;
        return Ok((DevenvSource::MaterializedProfile(profile_path), lock));
    }

    // Priority 2b: Evaluated `.devenv/gc/shell` even without `.devenv/profile`.
    let gc_shell = project_dir.join(".devenv").join("gc").join("shell");
    if is_non_empty_readable_file(&gc_shell) {
        let bytes = read_bounded_file(&gc_shell, ".devenv/gc/shell", MAX_PRINT_DEV_ENV_BYTES)?;
        let mut lock = import_from_devenv_print_dev_env(&bytes, project_dir, system)?;
        ensure_devenv_env_vars(&mut lock, project_dir, None, true)?;
        return Ok((DevenvSource::EvaluatedGcShell(gc_shell), lock));
    }

    // Priority 2c: Newest evaluated `.devenv/shell-*.sh` even without `.devenv/profile`.
    if let Some(shell_script) = find_newest_devenv_shell_script(project_dir) {
        let bytes = read_bounded_file(&shell_script, ".devenv/shell-*.sh", MAX_PRINT_DEV_ENV_BYTES)?;
        let mut lock = import_from_devenv_print_dev_env(&bytes, project_dir, system)?;
        ensure_devenv_env_vars(&mut lock, project_dir, None, true)?;
        return Ok((DevenvSource::EvaluatedShellScript(shell_script), lock));
    }

    // Priority 3a: Captured `.devenv/print-dev-env.sh` file (produced via the actionable hint).
    let captured_script = project_dir.join(".devenv").join("print-dev-env.sh");
    if captured_script.is_file() {
        let bytes = read_bounded_file(&captured_script, "devenv print-dev-env capture", MAX_PRINT_DEV_ENV_BYTES)?;
        let lock = import_from_devenv_print_dev_env(&bytes, project_dir, system)?;
        return Ok((DevenvSource::CapturedPrintDevEnv(captured_script), lock));
    }

    // Priority 3b: Self-contained static `env.<KEY> = "..."` / `enterShell` declarations in `devenv.nix`.
    let devenv_nix_path = project_dir.join("devenv.nix");
    if devenv_nix_path.is_file()
        && let Some(lock) = try_import_static_devenv_nix(project_dir, &devenv_nix_path, system)?
    {
        return Ok((DevenvSource::StaticDevenvNix(devenv_nix_path), lock));
    }

    Err(DevenvBridgeError::NoMaterializedDevenv {
        project_dir: project_dir.to_path_buf(),
        stale_lock: saw_stale_lock,
    })
}

/// Import a `devenv` environment from either a project directory OR a saved `devenv print-dev-env`
/// file (JSON or shell script).
pub fn import_from_devenv_path(
    path: &Path,
    fallback_project_dir: &Path,
    system: &str,
) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    if path.is_dir() {
        return import_from_devenv_dir(path, system);
    }
    let bytes = read_bounded_file(path, "devenv print-dev-env file", MAX_PRINT_DEV_ENV_BYTES)?;
    let project_dir = infer_project_dir_for_devenv_file(path, fallback_project_dir);
    import_from_devenv_print_dev_env(&bytes, &project_dir, system)
}

fn infer_project_dir_for_devenv_file(file_path: &Path, fallback_project_dir: &Path) -> PathBuf {
    if let Some(parent) = file_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if parent.file_name().and_then(|n| n.to_str()) == Some(".devenv")
            && let Some(grandparent) = parent.parent().filter(|p| !p.as_os_str().is_empty())
        {
            return grandparent.to_path_buf();
        }
        if parent.join("devenv.nix").is_file()
            || parent.join("devenv.yaml").is_file()
            || parent.join("devenv.lock").is_file()
            || parent.join(".devenv").is_dir()
        {
            return parent.to_path_buf();
        }
    }
    fallback_project_dir.to_path_buf()
}

/// Import a [`FlakeDevShellLock`] from `devenv print-dev-env` output bytes (100% zero-Nix).
///
/// Accepts both:
/// - `devenv print-dev-env --json` (Nix `print-dev-env --json` schema), and
/// - Plain shell-script `devenv print-dev-env` output (`export KEY='...'`, `declare -x KEY='...'`,
///   `KEY='...'`, `PATH=...`, `DEVENV_*`, `shellHook=...`).
///
/// Computes the combined BLAKE3 fingerprint over `(devenv.yaml, devenv.lock, devenv.nix)` in
/// `project_dir` (stored in `flake_lock_blake3`) and ensures `DEVENV_ROOT`, `DEVENV_STATE`,
/// `DEVENV_DOTFILE`, and `DEVENV_PROFILE` are populated while preserving explicit values from the
/// dump.
pub fn import_from_devenv_print_dev_env(
    bytes: &[u8],
    project_dir: &Path,
    system: &str,
) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    validate_system(system)?;
    check_byte_bound("devenv print-dev-env", bytes.len(), MAX_PRINT_DEV_ENV_BYTES)?;

    let text = std::str::from_utf8(bytes)
        .map_err(|err| DevenvBridgeError::InvalidPrintDevEnv(format!("input is not valid UTF-8: {err}")))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(DevenvBridgeError::InvalidPrintDevEnv("input is empty".to_string()));
    }

    let mut lock = if trimmed.starts_with('{') {
        import_devenv_json_bytes(bytes, system)?
    } else {
        import_devenv_shell_script(text, system)?
    };

    lock.flake_lock_blake3 = compute_devenv_fingerprint(project_dir)?;
    ensure_devenv_env_vars(&mut lock, project_dir, None, false)?;
    debug_assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
    debug_assert_eq!(lock.sidecar.version, SUPPORTED_SIDECAR_VERSION);
    Ok(lock)
}

/// Locate the evaluated devenv tasks JSON file for `project_dir` (100% zero-Nix).
///
/// Checks in priority order:
/// 1. `<project_dir>/.devenv/gc/task-config-*` (symlink or regular file pointing to
///    `/nix/store/...-tasks.json`), choosing the newest readable file if multiple exist.
/// 2. `DEVENV_TASK_FILE` declared in `<project_dir>/.devenv/gc/shell` or the newest
///    `<project_dir>/.devenv/shell-*.sh`, returning its path when readable on disk.
pub fn find_evaluated_devenv_tasks_json(project_dir: &Path) -> Option<PathBuf> {
    let gc_dir = project_dir.join(".devenv").join("gc");
    if let Ok(entries) = fs::read_dir(&gc_dir) {
        let mut best: Option<(SystemTime, String, PathBuf)> = None;
        for entry_res in entries.take(MAX_GC_DIR_SCAN_ENTRIES) {
            let Ok(entry) = entry_res else {
                continue;
            };
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if !name_str.starts_with("task-config-") {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.len() == 0 {
                continue;
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let replace = match &best {
                None => true,
                Some((best_mtime, best_name, _)) => (mtime, name_str) > (*best_mtime, best_name.as_str()),
            };
            if replace {
                best = Some((mtime, name_str.to_string(), path));
            }
        }
        if let Some((_, _, path)) = best {
            return Some(path);
        }
    }

    // Fallback: extract `DEVENV_TASK_FILE` from `.devenv/gc/shell` or newest `.devenv/shell-*.sh`.
    let gc_shell = gc_dir.join("shell");
    let candidate_shell = if is_non_empty_readable_file(&gc_shell) {
        Some(gc_shell)
    } else {
        find_newest_devenv_shell_script(project_dir)
    };
    let shell_path = candidate_shell?;
    let bytes = read_bounded_file(&shell_path, "devenv shell for DEVENV_TASK_FILE", MAX_PRINT_DEV_ENV_BYTES).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let parsed = parse_nix_shell_env_script(text, DEVENV_DEVSHELL_NAME, "x86_64-linux", true).ok()?;
    let task_file = parsed.sidecar.env.get("DEVENV_TASK_FILE")?;
    let trimmed = task_file.trim();
    if trimmed.is_empty() {
        return None;
    }
    let task_path = PathBuf::from(trimmed);
    if is_non_empty_readable_file(&task_path) {
        Some(task_path)
    } else {
        None
    }
}

/// Zero-config devShell discovery in `project_dir`.
///
/// Discovery priority:
/// 1. `.mantle/devshell-lock/<name>.json` (if fresh against `flake.lock` / `devenv.{yaml,lock,nix}`),
/// 2. `crunch.ncl` (or `mantle-project.ncl`), returning [`AutoDiscovery::CrunchNcl`],
/// 3. Cached `nix-direnv` `.direnv/flake-profile-*.rc`, returning [`AutoDiscovery::FlakeLock`],
/// 4. `.mantle/devshell-lock/devenv.json` (if fresh) or `.devenv/profile` / `.devenv/gc/shell` /
///    `.devenv/shell-*.sh` / `.devenv/print-dev-env.sh` / static `devenv.nix`,
/// 5. Crisp actionable error [`DevenvBridgeError::NoDevShellFound`].
pub fn auto_discover_devshell(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
) -> Result<AutoDiscovery, DevenvBridgeError> {
    validate_system(system)?;
    let resolved_name = normalize_shell_selector(name);
    validate_devshell_name(resolved_name).map_err(|_| DevenvBridgeError::InvalidDevShellName {
        name: resolved_name.to_string(),
        reason: "selector contains disallowed characters",
    })?;

    // Step 1: Fresh `.mantle/devshell-lock/<name>.json`.
    if let Some((path, lock)) = try_load_fresh_named_lock(project_dir, resolved_name)? {
        return Ok(AutoDiscovery::FlakeLock { path, lock });
    }

    // Step 2: Native Mantle project surface (`crunch.ncl` or `mantle-project.ncl`).
    let canonical_project = project_dir.join("mantle-project.ncl");
    if canonical_project.is_file() {
        return Ok(AutoDiscovery::CrunchNcl(canonical_project));
    }
    let legacy_project = project_dir.join("crunch.ncl");
    if legacy_project.is_file() {
        return Ok(AutoDiscovery::CrunchNcl(legacy_project));
    }

    // Step 3: Cached `nix-direnv` `.direnv/flake-profile-*.rc`.
    if let Some((path, lock)) = import_from_nix_direnv_rc_with_path(project_dir, system)? {
        return Ok(AutoDiscovery::FlakeLock { path, lock });
    }

    // Step 4: Zero-Nix `devenv` replay (`.mantle/devshell-lock/devenv.json`, `.devenv/profile`,
    // `.devenv/gc/shell`, `.devenv/shell-*.sh`, etc.).
    if has_devenv_discovery_surface(project_dir)
        && let Ok((source, lock)) = import_from_devenv_dir_with_source(project_dir, system)
    {
        return Ok(AutoDiscovery::Devenv { source, lock });
    }

    // Step 5: Crisp actionable error.
    Err(DevenvBridgeError::NoDevShellFound {
        project_dir: project_dir.to_path_buf(),
        name: resolved_name.to_string(),
    })
}

/// Seamless fallback used by `mantle shell` / `mantle develop` when no `crunch.ncl` /
/// `mantle-project.ncl` exists in `project_dir` and no explicit `--from-*` flag was passed.
///
/// Checks `.mantle/devshell-lock/<name>.json` -> `.direnv/flake-profile-*.rc` ->
/// `.mantle/devshell-lock/devenv.json` -> `.devenv/profile` / `.devenv/gc/shell` /
/// `.devenv/shell-*.sh` / `.devenv/print-dev-env.sh`. Returns `Ok(None)` when none are available
/// so the caller can fall through to standard project resolution.
pub fn try_fallback_devshell_without_crunch_ncl(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
) -> Result<Option<FlakeDevShellLock>, DevenvBridgeError> {
    validate_system(system)?;
    let resolved_name = normalize_shell_selector(name);
    if validate_devshell_name(resolved_name).is_err() {
        return Ok(None);
    }

    if let Some((_, lock)) = try_load_fresh_named_lock(project_dir, resolved_name)? {
        return Ok(Some(lock));
    }

    if let Some(lock) = import_from_nix_direnv_rc(project_dir, system)? {
        return Ok(Some(lock));
    }

    if has_devenv_discovery_surface(project_dir) {
        match import_from_devenv_dir(project_dir, system) {
            Ok(lock) => return Ok(Some(lock)),
            Err(DevenvBridgeError::NoMaterializedDevenv { .. }) => return Ok(None),
            Err(err) => return Err(err),
        }
    }

    Ok(None)
}

fn normalize_shell_selector(name: Option<&str>) -> &str {
    name.map(|raw| raw.strip_prefix(".#").unwrap_or(raw))
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
}

fn is_non_empty_readable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

fn find_newest_devenv_shell_script(project_dir: &Path) -> Option<PathBuf> {
    let devenv_dir = project_dir.join(".devenv");
    let entries = fs::read_dir(&devenv_dir).ok()?;
    let mut best: Option<(SystemTime, String, PathBuf)> = None;

    for entry_res in entries.take(MAX_DEVENV_DIR_SCAN_ENTRIES) {
        let Ok(entry) = entry_res else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.starts_with("shell-") || !name_str.ends_with(".sh") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let replace = match &best {
            None => true,
            Some((best_mtime, best_name, _)) => (mtime, name_str) > (*best_mtime, best_name.as_str()),
        };
        if replace {
            best = Some((mtime, name_str.to_string(), path));
        }
    }

    best.map(|(_, _, path)| path)
}

fn has_devenv_discovery_surface(project_dir: &Path) -> bool {
    project_dir.join(DEVENV_LOCK_REL_PATH).is_file()
        || project_dir.join(".devenv").join("profile").is_dir()
        || is_non_empty_readable_file(&project_dir.join(".devenv").join("gc").join("shell"))
        || find_newest_devenv_shell_script(project_dir).is_some()
        || project_dir.join(".devenv").join("print-dev-env.sh").is_file()
        || project_dir.join("devenv.nix").is_file()
}

fn has_any_devenv_input_file(project_dir: &Path) -> bool {
    project_dir.join("devenv.yaml").is_file()
        || project_dir.join("devenv.lock").is_file()
        || project_dir.join("devenv.nix").is_file()
}

fn try_load_fresh_named_lock(
    project_dir: &Path,
    name: &str,
) -> Result<Option<(PathBuf, FlakeDevShellLock)>, DevenvBridgeError> {
    let lock_dir = project_dir.join(DEVSHELL_LOCK_REL_DIR);
    let lock_path = devshell_lock_path(&lock_dir, name)?;
    if !lock_path.is_file() {
        return Ok(None);
    }

    let lock = load_devshell_lock(&lock_path)?;
    let flake_lock_path = project_dir.join("flake.lock");
    let is_fresh = if name == DEVENV_DEVSHELL_NAME {
        is_devenv_lock_fresh(&lock, project_dir)?
    } else if flake_lock_path.is_file() {
        is_devshell_lock_fresh(&lock, Some(&flake_lock_path))?
    } else if has_any_devenv_input_file(project_dir) {
        is_devenv_lock_fresh(&lock, project_dir)?
    } else {
        is_devshell_lock_fresh(&lock, None)?
    };

    if is_fresh {
        Ok(Some((lock_path, lock)))
    } else {
        Ok(None)
    }
}

fn import_from_materialized_profile(
    project_dir: &Path,
    profile_path: &Path,
    system: &str,
) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    let resolved_profile = fs::canonicalize(profile_path).unwrap_or_else(|_| profile_path.to_path_buf());
    let resolved_profile_str = resolved_profile.to_string_lossy().into_owned();

    let mut env = BTreeMap::new();
    let mut path_entries = Vec::new();
    let mut path_seen = BTreeSet::new();
    let mut hook: Option<String> = None;
    let mut store_paths = BTreeSet::new();

    // Always place `<resolved_profile>/bin` first if present (or `<profile>/bin` as fallback).
    let resolved_bin = resolved_profile.join("bin");
    if resolved_bin.is_dir() {
        push_unique_path_entry(&mut path_entries, &mut path_seen, &resolved_bin.to_string_lossy())?;
        scan_profile_bin_symlinks(&resolved_bin, &mut store_paths)?;
    } else {
        let link_bin = profile_path.join("bin");
        if link_bin.is_dir() {
            push_unique_path_entry(&mut path_entries, &mut path_seen, &link_bin.to_string_lossy())?;
            scan_profile_bin_symlinks(&link_bin, &mut store_paths)?;
        }
    }

    scan_nix_store_paths(&resolved_profile_str, &mut store_paths)?;

    // Parse evaluated env/hook metadata in priority order:
    // 1. `<dir>/.devenv/gc/shell` (readable file/symlink from evaluated devenv shell drv)
    // 2. Newest non-empty `<dir>/.devenv/shell-*.sh`
    // 3. Existing `<profile>/devenv-shell-env`, `<dir>/.devenv/shell-env.json`,
    //    `<dir>/.devenv/print-dev-env.sh`
    let gc_shell = project_dir.join(".devenv").join("gc").join("shell");
    let profile_shell_env = resolved_profile.join("devenv-shell-env");
    let dot_shell_env_json = project_dir.join(".devenv").join("shell-env.json");
    let dot_print_dev_env = project_dir.join(".devenv").join("print-dev-env.sh");

    let mut loaded_evaluated_shell = false;
    if is_non_empty_readable_file(&gc_shell) {
        let bytes = read_bounded_file(&gc_shell, ".devenv/gc/shell", MAX_PRINT_DEV_ENV_BYTES)?;
        let parsed = import_from_devenv_print_dev_env(&bytes, project_dir, system)?;
        merge_parsed_lock_into_profile(&parsed, &mut env, &mut path_entries, &mut path_seen, &mut hook, &mut store_paths)?;
        loaded_evaluated_shell = true;
    } else if let Some(shell_script) = find_newest_devenv_shell_script(project_dir) {
        let bytes = read_bounded_file(&shell_script, ".devenv/shell-*.sh", MAX_PRINT_DEV_ENV_BYTES)?;
        let parsed = import_from_devenv_print_dev_env(&bytes, project_dir, system)?;
        merge_parsed_lock_into_profile(&parsed, &mut env, &mut path_entries, &mut path_seen, &mut hook, &mut store_paths)?;
        loaded_evaluated_shell = true;
    }

    if profile_shell_env.is_file() {
        let bytes = read_bounded_file(&profile_shell_env, "devenv-shell-env", MAX_PRINT_DEV_ENV_BYTES)?;
        let parsed = import_from_devenv_print_dev_env(&bytes, project_dir, system)?;
        merge_parsed_lock_into_profile(&parsed, &mut env, &mut path_entries, &mut path_seen, &mut hook, &mut store_paths)?;
        loaded_evaluated_shell = true;
    }

    if dot_shell_env_json.is_file() {
        let bytes = read_bounded_file(&dot_shell_env_json, ".devenv/shell-env.json", MAX_PRINT_DEV_ENV_BYTES)?;
        let parsed = parse_shell_env_json(&bytes, system)?;
        merge_parsed_lock_into_profile(&parsed, &mut env, &mut path_entries, &mut path_seen, &mut hook, &mut store_paths)?;
    } else if !loaded_evaluated_shell && dot_print_dev_env.is_file() {
        let bytes = read_bounded_file(&dot_print_dev_env, ".devenv/print-dev-env.sh", MAX_PRINT_DEV_ENV_BYTES)?;
        let parsed = import_from_devenv_print_dev_env(&bytes, project_dir, system)?;
        merge_parsed_lock_into_profile(&parsed, &mut env, &mut path_entries, &mut path_seen, &mut hook, &mut store_paths)?;
    }

    let mut lock = FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: DEVENV_DEVSHELL_NAME.to_string(),
        system: system.to_string(),
        flake_lock_blake3: compute_devenv_fingerprint(project_dir)?,
        drv_path: None,
        store_paths: store_paths.into_iter().collect(),
        sidecar: ShellSidecar {
            version: SUPPORTED_SIDECAR_VERSION,
            env,
            path_entries,
            hook,
        },
    };
    ensure_devenv_env_vars(&mut lock, project_dir, Some(&resolved_profile_str), true)?;
    Ok(lock)
}

fn merge_parsed_lock_into_profile(
    parsed: &FlakeDevShellLock,
    env: &mut BTreeMap<String, String>,
    path_entries: &mut Vec<PathBuf>,
    path_seen: &mut BTreeSet<String>,
    hook: &mut Option<String>,
    store_paths: &mut BTreeSet<String>,
) -> Result<(), DevenvBridgeError> {
    for (key, value) in &parsed.sidecar.env {
        insert_env_bounded(env, key.clone(), value.clone())?;
    }
    for entry in &parsed.sidecar.path_entries {
        push_unique_path_entry(path_entries, path_seen, &entry.to_string_lossy())?;
    }
    if hook.is_none() && parsed.sidecar.hook.is_some() {
        *hook = parsed.sidecar.hook.clone();
    }
    for path in &parsed.store_paths {
        insert_store_path_bounded(store_paths, path)?;
    }
    Ok(())
}

fn scan_profile_bin_symlinks(bin_dir: &Path, store_paths: &mut BTreeSet<String>) -> Result<(), DevenvBridgeError> {
    let entries = match fs::read_dir(bin_dir) {
        Ok(iter) => iter,
        Err(_) => return Ok(()),
    };
    for entry_res in entries.take(MAX_PROFILE_BIN_SCAN_ENTRIES) {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        if let Ok(target) = fs::read_link(&path) {
            scan_nix_store_paths(&target.to_string_lossy(), store_paths)?;
        }
        if let Ok(canonical) = fs::canonicalize(&path) {
            scan_nix_store_paths(&canonical.to_string_lossy(), store_paths)?;
        }
    }
    Ok(())
}

fn import_devenv_json_bytes(bytes: &[u8], system: &str) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    let root: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|err| DevenvBridgeError::InvalidPrintDevEnv(format!("invalid JSON: {err}")))?;
    let root_obj = root.as_object().ok_or_else(|| {
        DevenvBridgeError::InvalidPrintDevEnv("top-level JSON value must be an object".to_string())
    })?;

    if root_obj.get("variables").is_some_and(serde_json::Value::is_object) {
        let mut lock = import_from_nix_print_dev_env_json(bytes, DEVENV_DEVSHELL_NAME, system, None)?;
        if lock.sidecar.hook.is_none() {
            lock.sidecar.hook = extract_enter_shell_from_nix_json(root_obj);
        }
        return Ok(lock);
    }

    parse_shell_env_json_object(root_obj, system)
}

fn extract_enter_shell_from_nix_json(root_obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if let Some(vars) = root_obj.get("variables").and_then(serde_json::Value::as_object)
        && let Some(val) = vars
            .get("enterShell")
            .and_then(serde_json::Value::as_object)
            .and_then(|o| o.get("value"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
    {
        return Some(val.to_string());
    }
    root_obj
        .get("bashFunctions")
        .and_then(serde_json::Value::as_object)
        .and_then(|fns| fns.get("enterShell"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
}

fn parse_shell_env_json(bytes: &[u8], system: &str) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    let root: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|err| DevenvBridgeError::InvalidShellEnvJson(err.to_string()))?;
    let root_obj = root.as_object().ok_or_else(|| {
        DevenvBridgeError::InvalidShellEnvJson("top-level JSON value must be an object".to_string())
    })?;

    if root_obj.get("variables").is_some_and(serde_json::Value::is_object) {
        let mut lock = import_from_nix_print_dev_env_json(bytes, DEVENV_DEVSHELL_NAME, system, None)?;
        if lock.sidecar.hook.is_none() {
            lock.sidecar.hook = extract_enter_shell_from_nix_json(root_obj);
        }
        return Ok(lock);
    }

    parse_shell_env_json_object(root_obj, system)
}

fn parse_shell_env_json_object(
    root_obj: &serde_json::Map<String, serde_json::Value>,
    system: &str,
) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    let mut env = BTreeMap::new();
    let mut path_entries = Vec::new();
    let mut path_seen = BTreeSet::new();
    let mut hook: Option<String> = None;
    let mut store_paths = BTreeSet::new();

    if let Some(env_map) = root_obj.get("env").and_then(serde_json::Value::as_object) {
        for (key, val) in env_map {
            if let Some(text) = val.as_str() {
                ingest_env_pair(key, text, &mut env, &mut path_entries, &mut path_seen, &mut hook, &mut store_paths)?;
            }
        }
        if let Some(paths) = root_obj.get("path_entries").and_then(serde_json::Value::as_array) {
            for item in paths {
                if let Some(entry) = item.as_str() {
                    scan_nix_store_paths(entry, &mut store_paths)?;
                    push_unique_path_entry(&mut path_entries, &mut path_seen, entry)?;
                }
            }
        }
        if let Some(raw_hook) = root_obj.get("hook").and_then(serde_json::Value::as_str)
            && !raw_hook.trim().is_empty()
        {
            scan_nix_store_paths(raw_hook, &mut store_paths)?;
            hook = Some(raw_hook.to_string());
        }
    } else {
        // Flat `{ "KEY": "VALUE", ... }` JSON map.
        for (key, val) in root_obj {
            if let Some(text) = val.as_str() {
                ingest_env_pair(key, text, &mut env, &mut path_entries, &mut path_seen, &mut hook, &mut store_paths)?;
            }
        }
    }

    Ok(FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: DEVENV_DEVSHELL_NAME.to_string(),
        system: system.to_string(),
        flake_lock_blake3: None,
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

fn import_devenv_shell_script(script: &str, system: &str) -> Result<FlakeDevShellLock, DevenvBridgeError> {
    parse_nix_shell_env_script(script, DEVENV_DEVSHELL_NAME, system, true).map_err(|err| match err {
        FlakeDevShellBridgeError::InvalidDirenvRc(msg) => DevenvBridgeError::InvalidPrintDevEnv(msg),
        other => DevenvBridgeError::FlakeBridge(other),
    })
}

fn try_import_static_devenv_nix(
    project_dir: &Path,
    devenv_nix_path: &Path,
    system: &str,
) -> Result<Option<FlakeDevShellLock>, DevenvBridgeError> {
    let bytes = read_bounded_file(devenv_nix_path, "devenv.nix", MAX_DEVENV_INPUT_BYTES)?;
    let Ok(raw_text) = std::str::from_utf8(&bytes) else {
        return Ok(None);
    };
    let cleaned = strip_nix_comments(raw_text);

    // If devenv.nix declares Nix-evaluated packages, languages, or services, refuse silent partial
    // activation so the caller receives crisp actionable capture instructions instead of missing
    // toolchains.
    if contains_nix_evaluated_devenv_sections(&cleaned) {
        return Ok(None);
    }

    let mut env = BTreeMap::new();
    let mut store_paths = BTreeSet::new();
    parse_static_devenv_nix_env(&cleaned, &mut env, &mut store_paths)?;
    let hook = parse_static_devenv_nix_enter_shell(&cleaned);
    if let Some(ref script) = hook {
        scan_nix_store_paths(script, &mut store_paths)?;
    }

    if env.is_empty() && hook.is_none() {
        return Ok(None);
    }

    let mut lock = FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: DEVENV_DEVSHELL_NAME.to_string(),
        system: system.to_string(),
        flake_lock_blake3: compute_devenv_fingerprint(project_dir)?,
        drv_path: None,
        store_paths: store_paths.into_iter().collect(),
        sidecar: ShellSidecar {
            version: SUPPORTED_SIDECAR_VERSION,
            env,
            path_entries: Vec::new(),
            hook,
        },
    };
    ensure_devenv_env_vars(&mut lock, project_dir, None, true)?;
    Ok(Some(lock))
}

fn strip_nix_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    let mut in_double = false;
    let mut in_indented = false;

    while idx < bytes.len() {
        if in_double {
            if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
                out.push('\\');
                out.push(char::from(bytes[idx + 1]));
                idx += 2;
                continue;
            }
            if bytes[idx] == b'"' {
                in_double = false;
            }
            if let Some(ch) = input[idx..].chars().next() {
                out.push(ch);
                idx += ch.len_utf8();
            }
            continue;
        }

        if in_indented {
            if idx + 2 < bytes.len() && bytes[idx] == b'\'' && bytes[idx + 1] == b'\'' && bytes[idx + 2] == b'\'' {
                out.push_str("'''");
                idx += 3;
                continue;
            }
            if idx + 1 < bytes.len() && bytes[idx] == b'\'' && bytes[idx + 1] == b'\'' {
                out.push_str("''");
                in_indented = false;
                idx += 2;
                continue;
            }
            if let Some(ch) = input[idx..].chars().next() {
                out.push(ch);
                idx += ch.len_utf8();
            }
            continue;
        }

        if bytes[idx] == b'#' {
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            continue;
        }
        if idx + 1 < bytes.len() && bytes[idx] == b'/' && bytes[idx + 1] == b'*' {
            idx += 2;
            while idx + 1 < bytes.len() && !(bytes[idx] == b'*' && bytes[idx + 1] == b'/') {
                idx += 1;
            }
            idx = (idx + 2).min(bytes.len());
            continue;
        }
        if bytes[idx] == b'"' {
            in_double = true;
            out.push('"');
            idx += 1;
            continue;
        }
        if idx + 1 < bytes.len() && bytes[idx] == b'\'' && bytes[idx + 1] == b'\'' {
            in_indented = true;
            out.push_str("''");
            idx += 2;
            continue;
        }

        if let Some(ch) = input[idx..].chars().next() {
            out.push(ch);
            idx += ch.len_utf8();
        }
    }

    out
}

fn contains_nix_evaluated_devenv_sections(cleaned_nix: &str) -> bool {
    for line in cleaned_nix.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("packages")
            && trimmed["packages".len()..].trim_start().starts_with('=')
        {
            return true;
        }
        if trimmed.starts_with("languages.")
            || trimmed.starts_with("languages =")
            || trimmed.starts_with("languages=")
            || trimmed.starts_with("services.")
            || trimmed.starts_with("services =")
            || trimmed.starts_with("services=")
        {
            return true;
        }
    }
    false
}

fn parse_static_devenv_nix_env(
    cleaned_nix: &str,
    env: &mut BTreeMap<String, String>,
    store_paths: &mut BTreeSet<String>,
) -> Result<(), DevenvBridgeError> {
    let bytes = cleaned_nix.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() {
        // Match `env.<KEY> = "..."` or `env."<KEY>" = "..."` at token boundary.
        if let Some(rel) = cleaned_nix[idx..].find("env.") {
            let start = idx + rel;
            let boundary_ok = start == 0 || !is_nix_ident_byte(bytes[start - 1]);
            if boundary_ok {
                let mut pos = start + "env.".len();
                if let Some((key, after_key)) = parse_nix_attr_key(cleaned_nix, pos) {
                    pos = skip_nix_ws(cleaned_nix, after_key);
                    if pos < bytes.len() && bytes[pos] == b'=' && bytes.get(pos + 1) != Some(&b'=') {
                        pos = skip_nix_ws(cleaned_nix, pos + 1);
                        if let Some((value, after_val)) = parse_nix_string_literal(cleaned_nix, pos) {
                            if !value.contains("${") && is_valid_env_identifier(&key) && !is_transient_env_var(&key) {
                                scan_nix_store_paths(&value, store_paths)?;
                                insert_env_bounded(env, key, value)?;
                            }
                            idx = after_val;
                            continue;
                        }
                    }
                }
            }
            idx = start + "env.".len();
        } else {
            break;
        }
    }

    // Also match `env = { KEY = "val"; ... };`.
    idx = 0;
    while idx < bytes.len() {
        let Some(rel) = cleaned_nix[idx..].find("env") else {
            break;
        };
        let start = idx + rel;
        let boundary_ok = start == 0 || !is_nix_ident_byte(bytes[start - 1]);
        let after_kw = start + 3;
        if boundary_ok && after_kw < bytes.len() && !is_nix_ident_byte(bytes[after_kw]) {
            let mut pos = skip_nix_ws(cleaned_nix, after_kw);
            if pos < bytes.len() && bytes[pos] == b'=' && bytes.get(pos + 1) != Some(&b'=') {
                pos = skip_nix_ws(cleaned_nix, pos + 1);
                if pos < bytes.len() && bytes[pos] == b'{' {
                    let block_start = pos + 1;
                    if let Some(block_end) = find_matching_brace(cleaned_nix, pos) {
                        parse_nix_env_attrset_block(&cleaned_nix[block_start..block_end], env, store_paths)?;
                        idx = block_end + 1;
                        continue;
                    }
                }
            }
        }
        idx = after_kw;
    }

    Ok(())
}

fn parse_nix_env_attrset_block(
    block: &str,
    env: &mut BTreeMap<String, String>,
    store_paths: &mut BTreeSet<String>,
) -> Result<(), DevenvBridgeError> {
    let bytes = block.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        pos = skip_nix_ws(block, pos);
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b';' {
            pos += 1;
            continue;
        }
        let Some((key, after_key)) = parse_nix_attr_key(block, pos) else {
            pos += 1;
            continue;
        };
        pos = skip_nix_ws(block, after_key);
        if pos >= bytes.len() || bytes[pos] != b'=' || bytes.get(pos + 1) == Some(&b'=') {
            continue;
        }
        pos = skip_nix_ws(block, pos + 1);
        if let Some((value, after_val)) = parse_nix_string_literal(block, pos) {
            if !value.contains("${") && is_valid_env_identifier(&key) && !is_transient_env_var(&key) {
                scan_nix_store_paths(&value, store_paths)?;
                insert_env_bounded(env, key, value)?;
            }
            pos = after_val;
        }
    }
    Ok(())
}

fn parse_static_devenv_nix_enter_shell(cleaned_nix: &str) -> Option<String> {
    let bytes = cleaned_nix.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let rel = cleaned_nix[idx..].find("enterShell")?;
        let start = idx + rel;
        let boundary_ok = start == 0 || !is_nix_ident_byte(bytes[start - 1]);
        let after_kw = start + "enterShell".len();
        if boundary_ok && after_kw < bytes.len() && !is_nix_ident_byte(bytes[after_kw]) {
            let mut pos = skip_nix_ws(cleaned_nix, after_kw);
            if pos < bytes.len() && bytes[pos] == b'=' && bytes.get(pos + 1) != Some(&b'=') {
                pos = skip_nix_ws(cleaned_nix, pos + 1);
                if let Some((value, _)) = parse_nix_string_literal(cleaned_nix, pos)
                    && !value.trim().is_empty()
                    && !value.contains("${")
                {
                    return Some(value);
                }
            }
        }
        idx = after_kw;
    }
    None
}

fn is_nix_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\'')
}

fn skip_nix_ws(text: &str, mut pos: usize) -> usize {
    let bytes = text.as_bytes();
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

fn parse_nix_attr_key(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'"' {
        return parse_nix_double_quoted(text, start);
    }
    let mut end = start;
    if !(bytes[end].is_ascii_alphabetic() || bytes[end] == b'_') {
        return None;
    }
    end += 1;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    Some((text[start..end].to_string(), end))
}

fn parse_nix_string_literal(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'"' {
        return parse_nix_double_quoted(text, start);
    }
    if start + 1 < bytes.len() && bytes[start] == b'\'' && bytes[start + 1] == b'\'' {
        return parse_nix_indented_string(text, start);
    }
    None
}

fn parse_nix_double_quoted(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut pos = start + 1;
    let mut out = String::new();
    while pos < bytes.len() {
        match bytes[pos] {
            b'"' => return Some((out, pos + 1)),
            b'\\' if pos + 1 < bytes.len() => {
                pos += 1;
                match bytes[pos] {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    other => out.push(char::from(other)),
                }
                pos += 1;
            }
            _ => {
                let ch = text[pos..].chars().next()?;
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
    }
    None
}

fn parse_nix_indented_string(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if start + 1 >= bytes.len() || bytes[start] != b'\'' || bytes[start + 1] != b'\'' {
        return None;
    }
    let mut pos = start + 2;
    if pos < bytes.len() && bytes[pos] == b'\n' {
        pos += 1;
    }
    let mut raw = String::new();
    while pos < bytes.len() {
        if pos + 2 < bytes.len() && bytes[pos] == b'\'' && bytes[pos + 1] == b'\'' {
            match bytes[pos + 2] {
                b'\'' => {
                    raw.push_str("''");
                    pos += 3;
                    continue;
                }
                b'$' => {
                    raw.push('$');
                    pos += 3;
                    continue;
                }
                b'\\' if pos + 3 < bytes.len() => {
                    match bytes[pos + 3] {
                        b'n' => raw.push('\n'),
                        b'r' => raw.push('\r'),
                        b't' => raw.push('\t'),
                        other => raw.push(char::from(other)),
                    }
                    pos += 4;
                    continue;
                }
                _ => {}
            }
        }
        if pos + 1 < bytes.len() && bytes[pos] == b'\'' && bytes[pos + 1] == b'\'' {
            return Some((strip_common_indent(&raw), pos + 2));
        }
        let ch = text[pos..].chars().next()?;
        raw.push(ch);
        pos += ch.len_utf8();
    }
    None
}

fn strip_common_indent(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let min_indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.bytes().take_while(|b| *b == b' ').count())
        .min()
        .unwrap_or(0);

    let mut out = String::with_capacity(raw.len());
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let stripped = if line.len() >= min_indent && line.as_bytes()[..min_indent].iter().all(|b| *b == b' ') {
            &line[min_indent..]
        } else {
            line.trim_start()
        };
        out.push_str(stripped);
    }
    out.trim_end().to_string()
}

fn find_matching_brace(text: &str, open_pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(open_pos) != Some(&b'{') {
        return None;
    }
    let mut depth = 1usize;
    let mut pos = open_pos + 1;
    while pos < bytes.len() && depth > 0 {
        match bytes[pos] {
            b'"' => {
                pos += 1;
                while pos < bytes.len() && bytes[pos] != b'"' {
                    if bytes[pos] == b'\\' && pos + 1 < bytes.len() {
                        pos += 2;
                    } else {
                        pos += 1;
                    }
                }
                if pos < bytes.len() {
                    pos += 1;
                }
            }
            b'{' => {
                depth += 1;
                pos += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(pos);
                }
                pos += 1;
            }
            _ => pos += 1,
        }
    }
    None
}

fn ensure_devenv_env_vars(
    lock: &mut FlakeDevShellLock,
    project_dir: &Path,
    resolved_profile_override: Option<&str>,
    force_anchor: bool,
) -> Result<(), DevenvBridgeError> {
    let canonical_root = fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let root_str = canonical_root.to_string_lossy().into_owned();
    let dotfile_str = canonical_root.join(".devenv").to_string_lossy().into_owned();
    let state_str = canonical_root.join(".devenv").join("state").to_string_lossy().into_owned();
    let default_profile_str = match resolved_profile_override {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => {
            let candidate = canonical_root.join(".devenv").join("profile");
            if candidate.exists() {
                fs::canonicalize(&candidate).unwrap_or(candidate).to_string_lossy().into_owned()
            } else {
                candidate.to_string_lossy().into_owned()
            }
        }
    };
    let crunch_shell_label = canonical_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEVENV_DEVSHELL_NAME)
        .to_string();

    if force_anchor {
        insert_env_bounded(&mut lock.sidecar.env, "DEVENV_ROOT".to_string(), root_str)?;
        insert_env_bounded(&mut lock.sidecar.env, "DEVENV_DOTFILE".to_string(), dotfile_str)?;
        insert_env_bounded(&mut lock.sidecar.env, "DEVENV_STATE".to_string(), state_str)?;
        if resolved_profile_override.is_some()
            || lock
                .sidecar
                .env
                .get("DEVENV_PROFILE")
                .is_none_or(|val| val.is_empty() || val == "/build" || val.starts_with("/build/"))
        {
            insert_env_bounded(&mut lock.sidecar.env, "DEVENV_PROFILE".to_string(), default_profile_str)?;
        }
    } else {
        ensure_non_empty_env(&mut lock.sidecar.env, "DEVENV_ROOT", root_str)?;
        ensure_non_empty_env(&mut lock.sidecar.env, "DEVENV_DOTFILE", dotfile_str)?;
        ensure_non_empty_env(&mut lock.sidecar.env, "DEVENV_STATE", state_str)?;
        ensure_non_empty_env(&mut lock.sidecar.env, "DEVENV_PROFILE", default_profile_str)?;
    }
    ensure_non_empty_env(&mut lock.sidecar.env, "CRUNCH_SHELL", crunch_shell_label)?;

    // Scan `DEVENV_PROFILE` for `/nix/store/...` roots and merge deterministically.
    let mut store_set: BTreeSet<String> = lock.store_paths.iter().cloned().collect();
    if let Some(profile_val) = lock.sidecar.env.get("DEVENV_PROFILE") {
        scan_nix_store_paths(profile_val, &mut store_set)?;
    }
    lock.store_paths = store_set.into_iter().collect();
    Ok(())
}

fn ensure_non_empty_env(
    env: &mut BTreeMap<String, String>,
    key: &str,
    default_value: String,
) -> Result<(), DevenvBridgeError> {
    let needs_default = env
        .get(key)
        .is_none_or(|val| val.is_empty() || val == "/build" || val.starts_with("/build/"));
    if needs_default {
        insert_env_bounded(env, key.to_string(), default_value)?;
    }
    Ok(())
}

fn ingest_env_pair(
    key: &str,
    value: &str,
    env: &mut BTreeMap<String, String>,
    path_entries: &mut Vec<PathBuf>,
    path_seen: &mut BTreeSet<String>,
    hook: &mut Option<String>,
    store_paths: &mut BTreeSet<String>,
) -> Result<(), DevenvBridgeError> {
    if key.is_empty() || !is_valid_env_identifier(key) {
        return Ok(());
    }
    if key.starts_with("nix_saved_") {
        return Ok(());
    }
    if key != "out" && !is_transient_env_var(key) {
        scan_nix_store_paths(value, store_paths)?;
    }
    if key == "PATH" {
        parse_path_entries(value, path_entries, path_seen)?;
        return Ok(());
    }
    if key == "shellHook" {
        if !value.trim().is_empty() {
            *hook = Some(value.to_string());
        }
        return Ok(());
    }
    if !is_nix_sandbox_internal_var(key, value) {
        insert_env_bounded(env, key.to_string(), value.to_string())?;
    }
    Ok(())
}

fn is_valid_env_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_transient_env_var(key: &str) -> bool {
    TRANSIENT_ENV_VARS.contains(&key)
}

fn is_shell_path_placeholder(segment: &str) -> bool {
    segment.contains("$PATH")
        || segment.contains("${PATH")
        || segment.contains("$nix_saved_PATH")
        || segment.contains("${nix_saved_PATH")
}

fn split_path_segments_respecting_braces(path_value: &str) -> Vec<&str> {
    let bytes = path_value.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut brace_depth = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        if bytes[idx] == b'$' && bytes.get(idx + 1) == Some(&b'{') {
            brace_depth += 1;
            idx += 2;
            continue;
        }
        if bytes[idx] == b'}' && brace_depth > 0 {
            brace_depth -= 1;
            idx += 1;
            continue;
        }
        if bytes[idx] == b':' && brace_depth == 0 {
            segments.push(&path_value[start..idx]);
            start = idx + 1;
        }
        idx += 1;
    }
    segments.push(&path_value[start..]);
    segments
}

fn parse_path_entries(
    path_value: &str,
    entries: &mut Vec<PathBuf>,
    seen: &mut BTreeSet<String>,
) -> Result<(), DevenvBridgeError> {
    for segment in split_path_segments_respecting_braces(path_value) {
        let trimmed = segment.trim();
        if is_nix_sandbox_path_entry(trimmed) || is_shell_path_placeholder(trimmed) {
            continue;
        }
        push_unique_path_entry(entries, seen, trimmed)?;
    }
    Ok(())
}

fn push_unique_path_entry(
    entries: &mut Vec<PathBuf>,
    seen: &mut BTreeSet<String>,
    raw_entry: &str,
) -> Result<(), DevenvBridgeError> {
    let trimmed = raw_entry.trim();
    if is_nix_sandbox_path_entry(trimmed) {
        return Ok(());
    }
    if seen.insert(trimmed.to_string()) {
        if entries.len() >= MAX_PATH_ENTRIES {
            return Err(DevenvBridgeError::LimitExceeded {
                kind: "path_entries",
                limit: MAX_PATH_ENTRIES,
            });
        }
        entries.push(PathBuf::from(trimmed));
    }
    Ok(())
}

fn insert_env_bounded(
    env: &mut BTreeMap<String, String>,
    key: String,
    value: String,
) -> Result<(), DevenvBridgeError> {
    if !env.contains_key(&key) && env.len() >= MAX_ENV_VARS {
        return Err(DevenvBridgeError::LimitExceeded {
            kind: "env",
            limit: MAX_ENV_VARS,
        });
    }
    env.insert(key, value);
    Ok(())
}

fn insert_store_path_bounded(store_paths: &mut BTreeSet<String>, path: &str) -> Result<(), DevenvBridgeError> {
    if !store_paths.contains(path) && store_paths.len() >= MAX_STORE_PATHS {
        return Err(DevenvBridgeError::LimitExceeded {
            kind: "store_paths",
            limit: MAX_STORE_PATHS,
        });
    }
    store_paths.insert(path.to_string());
    Ok(())
}

fn is_valid_nix_store_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

fn scan_nix_store_paths(text: &str, out: &mut BTreeSet<String>) -> Result<(), DevenvBridgeError> {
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
        let is_valid_hash = bytes[hash_start..hash_end].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if !is_valid_hash || bytes[hash_end] != b'-' {
            cursor = hash_start;
            continue;
        }

        let name_start = hash_end + 1;
        let mut name_end = name_start;
        while name_end < bytes.len() && is_valid_nix_store_name_byte(bytes[name_end]) {
            name_end += 1;
        }

        if name_end > name_start && bytes[name_start] != b'.' {
            let candidate = &text[start..name_end];
            if !candidate.ends_with(NIX_DERIVATION_SUFFIX) {
                insert_store_path_bounded(out, candidate)?;
            }
        }
        cursor = name_end.max(hash_start);
    }

    Ok(())
}

fn validate_system(system: &str) -> Result<(), DevenvBridgeError> {
    if system.is_empty() {
        return Err(DevenvBridgeError::InvalidSystem {
            system: system.to_string(),
            reason: "system must not be empty",
        });
    }
    if system.len() > MAX_SYSTEM_BYTES {
        return Err(DevenvBridgeError::InvalidSystem {
            system: system.to_string(),
            reason: "system exceeds maximum length of 64 bytes",
        });
    }
    let is_all_allowed = system.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !is_all_allowed || system.starts_with('-') {
        return Err(DevenvBridgeError::InvalidSystem {
            system: system.to_string(),
            reason: "system may only contain ASCII alphanumerics, '_', and '-' and must not start with '-'",
        });
    }
    Ok(())
}

fn check_byte_bound(kind: &'static str, len: usize, limit_bytes: usize) -> Result<(), DevenvBridgeError> {
    if len > limit_bytes {
        return Err(DevenvBridgeError::InputTooLarge {
            kind,
            bytes: len,
            limit_bytes,
        });
    }
    Ok(())
}

fn read_bounded_file(path: &Path, kind: &'static str, limit_bytes: usize) -> Result<Vec<u8>, DevenvBridgeError> {
    let meta = fs::metadata(path).map_err(|source| DevenvBridgeError::Io {
        context: format!("stat {kind} '{}'", path.display()),
        source,
    })?;
    let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    check_byte_bound(kind, file_len, limit_bytes)?;
    let bytes = fs::read(path).map_err(|source| DevenvBridgeError::Io {
        context: format!("read {kind} '{}'", path.display()),
        source,
    })?;
    check_byte_bound(kind, bytes.len(), limit_bytes)?;
    Ok(bytes)
}

fn read_optional_bounded_file(
    path: &Path,
    kind: &'static str,
    limit_bytes: usize,
) -> Result<Option<Vec<u8>>, DevenvBridgeError> {
    match fs::metadata(path) {
        Ok(meta) => {
            let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            check_byte_bound(kind, file_len, limit_bytes)?;
            let bytes = fs::read(path).map_err(|source| DevenvBridgeError::Io {
                context: format!("read {kind} '{}'", path.display()),
                source,
            })?;
            check_byte_bound(kind, bytes.len(), limit_bytes)?;
            Ok(Some(bytes))
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(DevenvBridgeError::Io {
            context: format!("stat {kind} '{}'", path.display()),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    use super::*;
    use crate::flake_devshell_bridge::hash_flake_lock_bytes;
    use crate::flake_devshell_bridge::write_devshell_lock;

    const PROFILE_STORE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-devenv-profile";
    const RUSTC_STORE: &str = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-rustc-1.85.0";
    const CARGO_STORE: &str = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-cargo-1.85.0";

    #[test]
    fn import_from_devenv_print_dev_env_parses_json_format_and_computes_fingerprint() {
        let dir = tempdir().expect("create tempdir");
        fs::write(dir.path().join("devenv.yaml"), b"inputs:\n  nixpkgs: {}\n").unwrap();
        fs::write(dir.path().join("devenv.lock"), b"{\"version\":7}\n").unwrap();
        fs::write(dir.path().join("devenv.nix"), b"{ pkgs, ... }: { env.APP = \"demo\"; }\n").unwrap();

        let json = serde_json::json!({
            "variables": {
                "PATH": {
                    "type": "exported",
                    "value": format!("{PROFILE_STORE}/bin:{RUSTC_STORE}/bin")
                },
                "RUST_LOG": {
                    "type": "exported",
                    "value": "debug"
                },
                "DEVENV_PROFILE": {
                    "type": "exported",
                    "value": PROFILE_STORE
                },
                "shellHook": {
                    "type": "var",
                    "value": "echo 'devenv json ready'"
                },
                "TMPDIR": {
                    "type": "exported",
                    "value": "/tmp/nix-shell-transient"
                }
            }
        });
        let bytes = serde_json::to_vec(&json).unwrap();

        let lock = import_from_devenv_print_dev_env(&bytes, dir.path(), "x86_64-linux").unwrap();
        let canonical_root = fs::canonicalize(dir.path()).unwrap();

        assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
        assert_eq!(lock.name, DEVENV_DEVSHELL_NAME);
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.flake_lock_blake3, compute_devenv_fingerprint(dir.path()).unwrap());
        assert_eq!(lock.sidecar.env.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(lock.sidecar.env.get("DEVENV_PROFILE").map(String::as_str), Some(PROFILE_STORE));
        assert_eq!(
            lock.sidecar.env.get("DEVENV_ROOT").map(String::as_str),
            Some(canonical_root.to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_DOTFILE").map(String::as_str),
            Some(canonical_root.join(".devenv").to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_STATE").map(String::as_str),
            Some(canonical_root.join(".devenv/state").to_string_lossy().as_ref())
        );
        assert!(!lock.sidecar.env.contains_key("TMPDIR"));
        assert_eq!(
            lock.sidecar.path_entries,
            vec![PathBuf::from(format!("{PROFILE_STORE}/bin")), PathBuf::from(format!("{RUSTC_STORE}/bin"))]
        );
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo 'devenv json ready'"));
        assert_eq!(lock.store_paths, vec![PROFILE_STORE.to_string(), RUSTC_STORE.to_string()]);
    }

    #[test]
    fn import_from_devenv_print_dev_env_parses_shell_script_quotes_declare_and_path() {
        let dir = tempdir().expect("create tempdir");
        fs::write(dir.path().join("devenv.nix"), b"{ ... }: {}\n").unwrap();

        let script = format!(
            r#"# Generated by devenv print-dev-env
unset shellHook
PATH=${{PATH:-}}
nix_saved_PATH="$PATH"
declare -x DEVENV_PROFILE='{PROFILE_STORE}'
declare -x RUST_BACKTRACE="1"
export GREETING='it'\''s working'
export MULTILINE=$'line1\nline2\tindented'
PLAIN_KEY='bare-value'
export PATH="{PROFILE_STORE}/bin:{CARGO_STORE}/bin:$PATH"
helper_fn () {{
  local inside_fn='must-not-leak'
  export IGNORED_INSIDE_FN='nope'
}}
enterShell () {{
  echo "from enterShell fn"
}}
declare -x shellHook='echo "devenv shell ready"'
"#
        );

        let lock = import_from_devenv_print_dev_env(script.as_bytes(), dir.path(), "x86_64-linux").unwrap();

        assert_eq!(lock.sidecar.env.get("DEVENV_PROFILE").map(String::as_str), Some(PROFILE_STORE));
        assert_eq!(lock.sidecar.env.get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        assert_eq!(lock.sidecar.env.get("GREETING").map(String::as_str), Some("it's working"));
        assert_eq!(lock.sidecar.env.get("MULTILINE").map(String::as_str), Some("line1\nline2\tindented"));
        assert_eq!(lock.sidecar.env.get("PLAIN_KEY").map(String::as_str), Some("bare-value"));
        assert!(!lock.sidecar.env.contains_key("nix_saved_PATH"));
        assert!(!lock.sidecar.env.contains_key("IGNORED_INSIDE_FN"));
        assert_eq!(
            lock.sidecar.path_entries,
            vec![PathBuf::from(format!("{PROFILE_STORE}/bin")), PathBuf::from(format!("{CARGO_STORE}/bin"))]
        );
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo \"devenv shell ready\""));
        assert_eq!(lock.store_paths, vec![PROFILE_STORE.to_string(), CARGO_STORE.to_string()]);
        assert!(lock.flake_lock_blake3.is_some());
    }

    #[test]
    fn import_from_devenv_print_dev_env_preserves_explicit_devenv_root_from_dump() {
        let dir = tempdir().expect("create tempdir");
        let script = "export DEVENV_ROOT='/custom/project/root'\nexport FOO='bar'\n";

        let lock = import_from_devenv_print_dev_env(script.as_bytes(), dir.path(), "x86_64-linux").unwrap();
        assert_eq!(lock.sidecar.env.get("DEVENV_ROOT").map(String::as_str), Some("/custom/project/root"));
        assert!(lock.sidecar.env.contains_key("DEVENV_DOTFILE"));
        assert!(lock.sidecar.env.contains_key("DEVENV_STATE"));
        assert!(lock.sidecar.env.contains_key("DEVENV_PROFILE"));
    }

    #[test]
    fn import_from_devenv_dir_replays_materialized_profile_and_shell_env_zero_nix() {
        let dir = tempdir().expect("create tempdir");
        fs::write(dir.path().join("devenv.yaml"), b"inputs: {}\n").unwrap();
        fs::write(dir.path().join("devenv.lock"), b"{}\n").unwrap();
        fs::write(dir.path().join("devenv.nix"), b"{ pkgs, ... }: { packages = [ pkgs.hello ]; }\n").unwrap();

        let profile_dir = dir.path().join(".devenv").join("profile");
        let bin_dir = profile_dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("my-tool"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::write(
            profile_dir.join("devenv-shell-env"),
            format!("export CUSTOM_VAR='from-profile'\nexport EXTRA_STORE='{RUSTC_STORE}'\n"),
        )
        .unwrap();
        fs::write(
            dir.path().join(".devenv").join("shell-env.json"),
            serde_json::to_vec(&serde_json::json!({
                "env": {
                    "JSON_VAR": "from-shell-env-json"
                },
                "path_entries": [format!("{CARGO_STORE}/bin")],
                "hook": "echo 'profile hook'"
            }))
            .unwrap(),
        )
        .unwrap();

        let lock = import_from_devenv_dir(dir.path(), "x86_64-linux").unwrap();
        let canonical_root = fs::canonicalize(dir.path()).unwrap();
        let canonical_profile = fs::canonicalize(&profile_dir).unwrap();

        assert_eq!(lock.sidecar.path_entries[0], canonical_profile.join("bin"));
        assert!(lock.sidecar.path_entries.contains(&PathBuf::from(format!("{CARGO_STORE}/bin"))));
        assert_eq!(
            lock.sidecar.env.get("DEVENV_ROOT").map(String::as_str),
            Some(canonical_root.to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_STATE").map(String::as_str),
            Some(canonical_root.join(".devenv/state").to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_DOTFILE").map(String::as_str),
            Some(canonical_root.join(".devenv").to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_PROFILE").map(String::as_str),
            Some(canonical_profile.to_string_lossy().as_ref())
        );
        assert_eq!(lock.sidecar.env.get("CUSTOM_VAR").map(String::as_str), Some("from-profile"));
        assert_eq!(lock.sidecar.env.get("JSON_VAR").map(String::as_str), Some("from-shell-env-json"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo 'profile hook'"));
        assert!(lock.store_paths.contains(&RUSTC_STORE.to_string()));
        assert!(lock.store_paths.contains(&CARGO_STORE.to_string()));
        assert_eq!(lock.flake_lock_blake3, compute_devenv_fingerprint(dir.path()).unwrap());
    }

    #[test]
    fn devenv_lock_staleness_invalidates_when_any_devenv_file_changes() {
        let dir = tempdir().expect("create tempdir");
        fs::write(dir.path().join("devenv.yaml"), b"inputs:\n  nixpkgs: {}\n").unwrap();
        fs::write(dir.path().join("devenv.lock"), b"{\"nodes\":{}}\n").unwrap();
        fs::write(dir.path().join("devenv.nix"), b"{ ... }: { env.V = \"1\"; }\n").unwrap();

        let lock = import_from_devenv_print_dev_env(
            b"export LOCK_ORIGIN='cached-v1'\n",
            dir.path(),
            "x86_64-linux",
        )
        .unwrap();
        let lock_dir = dir.path().join(DEVSHELL_LOCK_REL_DIR);
        write_devshell_lock(&lock_dir, &lock).unwrap();

        assert!(is_devenv_lock_fresh(&lock, dir.path()).unwrap());
        let loaded = import_from_devenv_dir(dir.path(), "x86_64-linux").unwrap();
        assert_eq!(loaded.sidecar.env.get("LOCK_ORIGIN").map(String::as_str), Some("cached-v1"));

        // Mutate `devenv.nix`: lock becomes stale and Priority 1 must reject it.
        fs::write(dir.path().join("devenv.nix"), b"{ ... }: { packages = [ pkgs.git ]; }\n").unwrap();
        assert!(!is_devenv_lock_fresh(&lock, dir.path()).unwrap());

        let err = import_from_devenv_dir(dir.path(), "x86_64-linux").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("stale"), "expected stale lock notice, got: {msg}");
        assert!(msg.contains("devenv print-dev-env > .devenv/print-dev-env.sh"));
        assert!(msg.contains("mantle develop --from-devenv <file> --write-flake-lock .mantle/devshell-lock"));

        // Mutate `devenv.yaml` and `devenv.lock` independently: each produces a distinct fingerprint.
        let fp_after_nix = compute_devenv_fingerprint(dir.path()).unwrap().unwrap();
        fs::write(dir.path().join("devenv.yaml"), b"inputs:\n  nixpkgs: { url = \"github:NixOS/nixpkgs\"; }\n")
            .unwrap();
        let fp_after_yaml = compute_devenv_fingerprint(dir.path()).unwrap().unwrap();
        fs::write(dir.path().join("devenv.lock"), b"{\"nodes\":{\"root\":{}}}\n").unwrap();
        let fp_after_lock = compute_devenv_fingerprint(dir.path()).unwrap().unwrap();

        assert_ne!(fp_after_nix, fp_after_yaml);
        assert_ne!(fp_after_yaml, fp_after_lock);
    }

    #[test]
    fn import_from_devenv_dir_static_devenv_nix_fallback_parses_env_and_enter_shell() {
        let dir = tempdir().expect("create tempdir");
        fs::write(
            dir.path().join("devenv.nix"),
            r#"{ ... }: {
  # Static env declarations
  env.RUST_LOG = "info";
  env = {
    PROJECT_MODE = "offline";
  };
  enterShell = ''
    echo "static devenv ready"
    export STATIC_HOOK=1
  '';
}
"#,
        )
        .unwrap();

        let lock = import_from_devenv_dir(dir.path(), "x86_64-linux").unwrap();
        assert_eq!(lock.sidecar.env.get("RUST_LOG").map(String::as_str), Some("info"));
        assert_eq!(lock.sidecar.env.get("PROJECT_MODE").map(String::as_str), Some("offline"));
        assert_eq!(
            lock.sidecar.hook.as_deref(),
            Some("echo \"static devenv ready\"\nexport STATIC_HOOK=1")
        );
        assert!(lock.sidecar.env.contains_key("DEVENV_ROOT"));
    }

    #[test]
    fn auto_discover_devshell_follows_exact_precedence_order() {
        let dir = tempdir().expect("create tempdir");

        // 4. Empty dir -> crisp actionable error.
        let err = auto_discover_devshell(dir.path(), None, "x86_64-linux").unwrap_err();
        assert!(matches!(err, DevenvBridgeError::NoDevShellFound { .. }));

        // 3. `.devenv/profile` -> AutoDiscovery::Devenv.
        fs::create_dir_all(dir.path().join(".devenv/profile/bin")).unwrap();
        let discovered = auto_discover_devshell(dir.path(), None, "x86_64-linux").unwrap();
        assert!(matches!(
            discovered,
            AutoDiscovery::Devenv {
                source: DevenvSource::MaterializedProfile(_),
                ..
            }
        ));

        // 2. Adding `crunch.ncl` takes precedence over `.devenv/profile`.
        fs::write(dir.path().join("crunch.ncl"), b"{ devShells = {} }\n").unwrap();
        let discovered = auto_discover_devshell(dir.path(), None, "x86_64-linux").unwrap();
        assert_eq!(discovered, AutoDiscovery::CrunchNcl(dir.path().join("crunch.ncl")));

        // 1. Fresh `.mantle/devshell-lock/default.json` takes precedence over `crunch.ncl`.
        let flake_lock_bytes = b"{\"version\":7}\n";
        fs::write(dir.path().join("flake.lock"), flake_lock_bytes).unwrap();
        let flake_lock = FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "default".to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: Some(hash_flake_lock_bytes(flake_lock_bytes)),
            drv_path: None,
            store_paths: vec![RUSTC_STORE.to_string()],
            sidecar: ShellSidecar {
                version: 1,
                env: BTreeMap::from([("FROM_LOCK".to_string(), "fresh".to_string())]),
                path_entries: vec![PathBuf::from(format!("{RUSTC_STORE}/bin"))],
                hook: None,
            },
        };
        let lock_dir = dir.path().join(DEVSHELL_LOCK_REL_DIR);
        write_devshell_lock(&lock_dir, &flake_lock).unwrap();

        let discovered = auto_discover_devshell(dir.path(), None, "x86_64-linux").unwrap();
        assert!(matches!(discovered, AutoDiscovery::FlakeLock { .. }));

        // Stale `.mantle/devshell-lock/default.json` falls back to `crunch.ncl`!
        fs::write(dir.path().join("flake.lock"), b"{\"version\":8}\n").unwrap();
        let discovered = auto_discover_devshell(dir.path(), None, "x86_64-linux").unwrap();
        assert_eq!(discovered, AutoDiscovery::CrunchNcl(dir.path().join("crunch.ncl")));
    }

    #[test]
    fn import_from_materialized_profile_loads_gc_shell_and_filters_sandbox_vars() {
        let dir = tempdir().expect("create tempdir");
        let profile_bin = dir.path().join(".devenv/profile/bin");
        let gc_dir = dir.path().join(".devenv/gc");
        fs::create_dir_all(&profile_bin).unwrap();
        fs::create_dir_all(&gc_dir).unwrap();

        let gc_shell = format!(
            r#"------------------------------------------------------------
 WARNING: the existence of this path is not guaranteed.
 It is an internal implementation detail for pkgs.mkShell.
------------------------------------------------------------

declare -x CC="clang"
declare -x CAML_LD_LIBRARY_PATH="{RUSTC_STORE}/lib/ocaml/stublibs"
declare -x CLASSPATH
declare -x DEVENV_ROOT="/stale/old/root"
declare -x DEVENV_TASK_FILE="/nix/store/3123456789abcdfghijklmnpqrsvwxyz-tasks.json"
declare -x HOME="/homeless-shelter"
declare -x NIX_BUILD_TOP="/build"
declare -x NIX_BUILD_CORES="8"
declare -x NIX_STORE="/nix/store"
declare -x NIX_LOG_FD="2"
declare -x SSL_CERT_FILE="/no-cert-file.crt"
declare -x PATH="/build/bin::{RUSTC_STORE}/bin:{CARGO_STORE}/bin:/build"
declare -x builder="/nix/store/4123456789abcdfghijklmnpqrsvwxyz-bash-5.3/bin/bash"
declare -x out="/nix/store/5123456789abcdfghijklmnpqrsvwxyz-devenv-shell"
declare -x stdenv="/nix/store/6123456789abcdfghijklmnpqrsvwxyz-stdenv-linux"
declare -x shellHook=$'echo "hello \"quoted\""\necho "\342\234\250 ready"\n'
"#
        );
        fs::write(gc_dir.join("shell"), gc_shell).unwrap();

        let lock = import_from_devenv_dir(dir.path(), "x86_64-linux").unwrap();
        let canonical_root = fs::canonicalize(dir.path()).unwrap();
        let canonical_profile = fs::canonicalize(dir.path().join(".devenv/profile")).unwrap();

        // `.devenv/profile/bin` must stay first; `/build` dropped; valid store bins preserved.
        assert_eq!(lock.sidecar.path_entries[0], canonical_profile.join("bin"));
        assert!(lock.sidecar.path_entries.contains(&PathBuf::from(format!("{RUSTC_STORE}/bin"))));
        assert!(lock.sidecar.path_entries.contains(&PathBuf::from(format!("{CARGO_STORE}/bin"))));
        assert!(lock.sidecar.path_entries.iter().all(|p| !p.to_string_lossy().starts_with("/build")));

        // Real evaluated env vars imported.
        assert_eq!(lock.sidecar.env.get("CC").map(String::as_str), Some("clang"));
        assert_eq!(
            lock.sidecar.env.get("CAML_LD_LIBRARY_PATH").map(String::as_str),
            Some(format!("{RUSTC_STORE}/lib/ocaml/stublibs").as_str())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_TASK_FILE").map(String::as_str),
            Some("/nix/store/3123456789abcdfghijklmnpqrsvwxyz-tasks.json")
        );

        // Sandbox internal vars stripped.
        for stripped in [
            "HOME",
            "NIX_BUILD_TOP",
            "NIX_BUILD_CORES",
            "NIX_STORE",
            "NIX_LOG_FD",
            "SSL_CERT_FILE",
            "builder",
            "out",
            "stdenv",
        ] {
            assert!(!lock.sidecar.env.contains_key(stripped), "{stripped} must be filtered");
        }

        // Anchored to `project_dir`.
        assert_eq!(
            lock.sidecar.env.get("DEVENV_ROOT").map(String::as_str),
            Some(canonical_root.to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_DOTFILE").map(String::as_str),
            Some(canonical_root.join(".devenv").to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_STATE").map(String::as_str),
            Some(canonical_root.join(".devenv/state").to_string_lossy().as_ref())
        );
        assert_eq!(
            lock.sidecar.env.get("DEVENV_PROFILE").map(String::as_str),
            Some(canonical_profile.to_string_lossy().as_ref())
        );
        assert!(lock.sidecar.env.get("CRUNCH_SHELL").is_some_and(|v| !v.is_empty()));

        // ANSI-C shellHook decoded including octal UTF-8 ✨.
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo \"hello \"quoted\"\"\necho \"✨ ready\"\n"));
    }

    #[test]
    fn import_from_materialized_profile_falls_back_to_newest_non_empty_shell_sh() {
        let dir = tempdir().expect("create tempdir");
        let devenv_dir = dir.path().join(".devenv");
        fs::create_dir_all(devenv_dir.join("profile/bin")).unwrap();

        fs::write(
            devenv_dir.join("shell-0001.sh"),
            "RUSTC_WRAPPER='/old/sccache'\nexport RUSTC_WRAPPER\n",
        )
        .unwrap();
        fs::write(
            devenv_dir.join("shell-0002.sh"),
            format!(
                "RUSTC_WRAPPER='{RUSTC_STORE}/bin/sccache'\nexport RUSTC_WRAPPER\n\
                 LD_LIBRARY_PATH='{CARGO_STORE}/lib'\nexport LD_LIBRARY_PATH\n\
                 CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-C link-arg=-fuse-ld=mold'\n\
                 export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS\n\
                 HOME='/homeless-shelter'\nexport HOME\n\
                 enterShell ()\n{{\n  echo 'rwkv enterShell'\n}}\n"
            ),
        )
        .unwrap();
        // Empty file with lexicographically higher name must be ignored.
        fs::write(devenv_dir.join("shell-9999.sh"), b"").unwrap();

        let lock = import_from_devenv_dir(dir.path(), "x86_64-linux").unwrap();
        assert_eq!(
            lock.sidecar.env.get("RUSTC_WRAPPER").map(String::as_str),
            Some(format!("{RUSTC_STORE}/bin/sccache").as_str())
        );
        assert_eq!(
            lock.sidecar.env.get("LD_LIBRARY_PATH").map(String::as_str),
            Some(format!("{CARGO_STORE}/lib").as_str())
        );
        assert_eq!(
            lock.sidecar
                .env
                .get("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
                .map(String::as_str),
            Some("-C link-arg=-fuse-ld=mold")
        );
        assert!(!lock.sidecar.env.contains_key("HOME"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo 'rwkv enterShell'"));
    }

    #[test]
    fn find_evaluated_devenv_tasks_json_locates_gc_task_config_and_falls_back_to_shell_var() {
        let dir = tempdir().expect("create tempdir");
        assert_eq!(find_evaluated_devenv_tasks_json(dir.path()), None);

        let gc_dir = dir.path().join(".devenv/gc");
        fs::create_dir_all(&gc_dir).unwrap();

        // Fallback via DEVENV_TASK_FILE in `.devenv/gc/shell`.
        let external_tasks = dir.path().join("evaluated-tasks.json");
        fs::write(&external_tasks, b"[{\"name\":\"lab:check\"}]\n").unwrap();
        fs::write(
            gc_dir.join("shell"),
            format!("declare -x DEVENV_TASK_FILE=\"{}\"\n", external_tasks.display()),
        )
        .unwrap();
        assert_eq!(find_evaluated_devenv_tasks_json(dir.path()), Some(external_tasks));

        // `.devenv/gc/task-config-*` takes priority over `DEVENV_TASK_FILE`.
        let gc_task_config = gc_dir.join("task-config-devenv-config-task-config");
        fs::write(&gc_task_config, b"[{\"name\":\"devenv:enterShell\"}]\n").unwrap();
        assert_eq!(find_evaluated_devenv_tasks_json(dir.path()), Some(gc_task_config));
    }

    #[test]
    fn auto_discover_and_fallback_prioritize_nix_direnv_rc_before_devenv() {
        let dir = tempdir().expect("create tempdir");

        // `.devenv/gc/shell` alone is discoverable even without `.devenv/profile`.
        fs::create_dir_all(dir.path().join(".devenv/gc")).unwrap();
        fs::write(dir.path().join(".devenv/gc/shell"), "declare -x ORIGIN=\"devenv\"\n").unwrap();

        let from_devenv = try_fallback_devshell_without_crunch_ncl(dir.path(), None, "x86_64-linux")
            .unwrap()
            .expect("devenv gc shell fallback");
        assert_eq!(from_devenv.sidecar.env.get("ORIGIN").map(String::as_str), Some("devenv"));

        // Adding `.direnv/flake-profile-*.rc` takes priority over `.devenv/*`.
        fs::create_dir_all(dir.path().join(".direnv")).unwrap();
        fs::write(
            dir.path().join(".direnv/flake-profile-abc123.rc"),
            "ORIGIN='nix-direnv'\nexport ORIGIN\n",
        )
        .unwrap();

        let from_direnv = try_fallback_devshell_without_crunch_ncl(dir.path(), None, "x86_64-linux")
            .unwrap()
            .expect("nix-direnv fallback");
        assert_eq!(from_direnv.sidecar.env.get("ORIGIN").map(String::as_str), Some("nix-direnv"));

        let discovered = auto_discover_devshell(dir.path(), None, "x86_64-linux").unwrap();
        match discovered {
            AutoDiscovery::FlakeLock { path, lock } => {
                assert_eq!(path, dir.path().join(".direnv/flake-profile-abc123.rc"));
                assert_eq!(lock.sidecar.env.get("ORIGIN").map(String::as_str), Some("nix-direnv"));
            }
            other => panic!("expected AutoDiscovery::FlakeLock from .direnv rc, got {other:?}"),
        }

        // `crunch.ncl` takes precedence over `.direnv/flake-profile-*.rc` in `auto_discover_devshell`.
        fs::write(dir.path().join("crunch.ncl"), b"{ devShells = {} }\n").unwrap();
        let discovered = auto_discover_devshell(dir.path(), None, "x86_64-linux").unwrap();
        assert_eq!(discovered, AutoDiscovery::CrunchNcl(dir.path().join("crunch.ncl")));
    }

    #[test]
    fn live_verify_real_repos_compiler_lab_rwkv_clm_and_mneme_if_present() {
        // 1. compiler-lab (`.devenv/gc/shell` + `.devenv/gc/task-config-*`).
        let compiler_lab = Path::new("/home/brittonr/git/OnixResearch/compiler-lab");
        if compiler_lab.join(".devenv/gc/shell").is_file() {
            let lock = import_from_devenv_dir(compiler_lab, "x86_64-linux").expect("import compiler-lab");
            assert_eq!(lock.sidecar.env.get("CC").map(String::as_str), Some("clang"));
            assert!(
                lock.sidecar.env.get("CAML_LD_LIBRARY_PATH").is_some_and(|v| !v.is_empty()),
                "compiler-lab must import CAML_LD_LIBRARY_PATH"
            );
            assert!(
                lock.sidecar.env.get("DEVENV_TASK_FILE").is_some_and(|v| v.ends_with("-tasks.json")),
                "compiler-lab must import DEVENV_TASK_FILE"
            );
            assert!(!lock.sidecar.env.contains_key("HOME"), "HOME=/homeless-shelter must be stripped");
            assert!(!lock.sidecar.env.contains_key("NIX_BUILD_TOP"));
            assert!(!lock.sidecar.env.contains_key("builder"));
            assert!(!lock.sidecar.env.contains_key("SSL_CERT_FILE"));
            assert!(lock.sidecar.path_entries.iter().all(|p| !p.to_string_lossy().starts_with("/build")));
            assert!(lock.sidecar.hook.as_deref().is_some_and(|h| h.contains("CARGO_HOME")));

            let tasks_json = find_evaluated_devenv_tasks_json(compiler_lab).expect("compiler-lab tasks.json");
            let tasks_bytes = fs::read(&tasks_json).expect("read tasks.json");
            let tasks_val: serde_json::Value = serde_json::from_slice(&tasks_bytes).expect("valid tasks JSON");
            assert!(tasks_val.as_array().is_some_and(|arr| !arr.is_empty()));
        }

        // 2. rwkv-clm (`.devenv/gc/shell` AND `.devenv/shell-*.sh`).
        let rwkv_clm = Path::new("/home/brittonr/git/rwkv-clm");
        if rwkv_clm.join(".devenv/profile").is_dir() {
            let lock = import_from_devenv_dir(rwkv_clm, "x86_64-linux").expect("import rwkv-clm");
            assert!(
                lock.sidecar.env.get("RUSTC_WRAPPER").is_some_and(|v| v.contains("sccache")),
                "rwkv-clm must import RUSTC_WRAPPER"
            );
            assert!(
                lock.sidecar.env.get("LD_LIBRARY_PATH").is_some_and(|v| v.contains("/nix/store/")),
                "rwkv-clm must import LD_LIBRARY_PATH"
            );
            assert!(
                lock.sidecar.env.contains_key("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"),
                "rwkv-clm must import CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
            );
            assert!(!lock.sidecar.env.contains_key("HOME"), "HOME=/homeless-shelter must be stripped");

            if let Some(shell_sh) = find_newest_devenv_shell_script(rwkv_clm) {
                let bytes = fs::read(&shell_sh).expect("read newest rwkv-clm shell-*.sh");
                let sh_lock = import_from_devenv_print_dev_env(&bytes, rwkv_clm, "x86_64-linux")
                    .expect("parse rwkv-clm shell-*.sh");
                assert!(sh_lock.sidecar.env.get("RUSTC_WRAPPER").is_some_and(|v| v.contains("sccache")));
                assert!(sh_lock.sidecar.env.get("LD_LIBRARY_PATH").is_some_and(|v| v.contains("/nix/store/")));
                assert!(!sh_lock.sidecar.env.contains_key("HOME"));
            }
        }

        // 3. mneme (`.direnv/flake-profile-*.rc` auto-discovery).
        let mneme = Path::new("/home/brittonr/git/OnixResearch/mneme");
        if crate::flake_devshell_bridge::find_newest_nix_direnv_rc(mneme).is_some() {
            let fallback = try_fallback_devshell_without_crunch_ncl(mneme, None, "x86_64-linux")
                .expect("mneme fallback")
                .expect("mneme lock");
            assert!(fallback.sidecar.env.get("CC").is_some_and(|v| !v.is_empty()));
            assert!(!fallback.sidecar.env.contains_key("HOME"));
            assert!(fallback.sidecar.hook.as_deref().is_some_and(|h| !h.trim().is_empty()));
            assert!(fallback.sidecar.path_entries.iter().any(|p| p.to_string_lossy().starts_with("/nix/store/")));
        }
    }
}
