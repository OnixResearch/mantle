//! Sub-5ms native Rust `mantle direnv export` fast-path cache and direct
//! zero-direnv shell auto-activation hooks (`nu`, `zsh`, `fish`, `bash`, `sh`).
//!
//! Keeps project repositories 100% clean (zero `.direnv/` clutter) by storing
//! content-addressed shell exports under `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/direnv`
//! keyed by an in-process BLAKE3 fingerprint over all watched devShell inputs.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_shell::ExecMode;
use crunch_shell::HostEnv;
use crunch_shell::PrintEnvFormat;
use crunch_shell::ShellSidecar;
use crunch_shell::compute_activation;
use crunch_shell::render_print_env;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

const DIRENV_INPUT_SCHEMA_TAG: &[u8] = b"mantle.direnv-fast-input.v1\0";
const DIRENV_REPO_SCHEMA_TAG: &[u8] = b"mantle.direnv-fast-repo.v1\0";
const HASH_FIELD_SEP: u8 = 0x00;

const REPO_HASH_HEX_LEN: usize = 16;
const INPUT_HASH_HEX_LEN: usize = 32;
const FULL_BLAKE3_HEX_LEN: usize = 64;

const MAX_WATCHED_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOCK_DIR_ENTRIES: usize = 512;
const MAX_GIT_POINTER_BYTES: u64 = 64 * 1024;
const MAX_PRUNE_SCAN_ENTRIES: usize = 4096;
const READ_BUF_BYTES: usize = 64 * 1024;

pub const MANTLE_DEVSHELL_SCHEMA: &str = "mantle.devshell.v1";
pub const MANTLE_DEVSHELL_FILENAME: &str = "mantle-devshell.ncl";

const MAX_DEVSHELL_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DEVSHELL_EVAL_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_DEVSHELL_NAME_BYTES: usize = 128;
const MAX_DEVSHELL_PACKAGES: usize = 512;
const MAX_DEVSHELL_ENV_ENTRIES: usize = 512;
const MAX_DEVSHELL_ENV_VALUE_BYTES: usize = 16 * 1024;
const MAX_DEVSHELL_PATH_ENTRIES: usize = 256;
const MAX_DEVSHELL_PATH_BYTES: usize = 4_096;
const MAX_DEVSHELL_UNSET_ENTRIES: usize = 256;
const MAX_DEVSHELL_IMPORT_DEPTH: usize = 4;
const MAX_DEVSHELL_IMPORT_FILES: usize = 32;

const DIRENV_HOST_ENV_PASSTHROUGH_KEYS: &[&str] =
    &["DISPLAY", "HOME", "LANG", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];

const DEVSHELL_FORBIDDEN_ENV_VARS: &[&str] = &[
    "PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "IFS",
    "BASH_ENV",
    "ENV",
    "PROMPT_COMMAND",
    "CREDENTIALS_DIRECTORY",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "GCONV_PATH",
];

const DEVSHELL_FORBIDDEN_ENV_PREFIXES: &[&str] = &["LD_", "DYLD_", "ASPEN_VAULT_IROH_"];

const DEVSHELL_SECRET_MARKERS: &[&str] = &[
    "sk-live-",
    "sk-proj-",
    "sk-ant-",
    "-----BEGIN ",
    "ghp_",
    "github_pat_",
    "AKIA",
];

const WATCHED_INPUT_FILES: &[&str] = &[
    MANTLE_DEVSHELL_FILENAME,
    "crunch.ncl",
    "crunch.lock",
    "mantle-project.ncl",
    "mantle.ncl",
    "mantle.devshell.ncl",
    "flake.lock",
    "flake.nix",
    "devenv.yaml",
    "devenv.lock",
    "devenv.nix",
    ".devenv/shell-env.json",
    ".devenv/print-dev-env.sh",
    ".devenv/gc/shell",
];

const INHERITED_LOCK_FILES: &[&str] = &["flake.lock", "crunch.lock", "devenv.lock"];

const DEVSHELL_LOCK_REL_DIR: &str = ".mantle/devshell-lock";
const DEVENV_PROFILE_REL_PATH: &str = ".devenv/profile";

const _: () = {
    assert!(!DIRENV_INPUT_SCHEMA_TAG.is_empty());
    assert!(!DIRENV_REPO_SCHEMA_TAG.is_empty());
    assert!(REPO_HASH_HEX_LEN <= FULL_BLAKE3_HEX_LEN);
    assert!(INPUT_HASH_HEX_LEN <= FULL_BLAKE3_HEX_LEN);
};

/// Supported output / hook shell formats for `mantle direnv export` and native shell hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DirenvShellFormat {
    Sh,
    Bash,
    Zsh,
    Fish,
    Nu,
    Json,
}

impl DirenvShellFormat {
    /// Canonical lowercase name for CLI flags and fingerprints.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sh => "sh",
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Nu => "nu",
            Self::Json => "json",
        }
    }

    /// Cache filename extension for this format.
    pub const fn extension(self) -> &'static str {
        self.as_str()
    }
}

impl fmt::Display for DirenvShellFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an unsupported [`DirenvShellFormat`] string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirenvFormatParseError {
    pub raw: String,
}

impl fmt::Display for DirenvFormatParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported direnv shell format '{}': expected one of sh, bash, zsh, fish, nu, json", self.raw)
    }
}

impl std::error::Error for DirenvFormatParseError {}

impl From<DirenvFormatParseError> for RunError {
    fn from(err: DirenvFormatParseError) -> Self {
        RunError::Internal(err.to_string())
    }
}

impl FromStr for DirenvShellFormat {
    type Err = DirenvFormatParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sh" | "posix" => Ok(Self::Sh),
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "nu" | "nushell" => Ok(Self::Nu),
            "json" => Ok(Self::Json),
            _ => Err(DirenvFormatParseError { raw: raw.to_string() }),
        }
    }
}

/// Configuration for the XDG content-addressed direnv export cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirenvFastCacheConfig {
    /// Root cache directory (defaults to `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/direnv`).
    pub cache_dir: PathBuf,
    /// When true, bypasses cache reads and writes (`MANTLE_DIRENV_NO_CACHE=1`).
    pub no_cache: bool,
}

impl DirenvFastCacheConfig {
    /// Construct cache configuration from ambient environment variables
    /// (`XDG_CACHE_HOME`, `HOME`, and `MANTLE_DIRENV_NO_CACHE`).
    pub fn from_env() -> Self {
        let cache_dir = default_direnv_cache_dir();
        let no_cache = env_flag_enabled("MANTLE_DIRENV_NO_CACHE");
        Self { cache_dir, no_cache }
    }
}

impl Default for DirenvFastCacheConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

/// Result of [`direnv_export_cached`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirenvExportResult {
    /// Rendered shell export script or JSON payload.
    pub output: String,
    /// True when served directly from the content-addressed disk cache.
    pub cache_hit: bool,
    /// Resolved cache file path (`<cache_dir>/<repo_hash_16>-<input_hash_32>.<ext>`).
    pub cache_path: PathBuf,
    /// End-to-end wall-clock elapsed time in microseconds.
    pub elapsed_us: u64,
}

/// Compute a deterministic, in-process sub-1ms BLAKE3 fingerprint over all watched
/// devShell inputs in `project_dir` (and inherited main-worktree locks when `project_dir`
/// is a linked git worktree without local lock files).
pub fn compute_direnv_input_fingerprint(
    project_dir: &Path,
    format: DirenvShellFormat,
    selector: Option<&str>,
    extra_args: &[String],
) -> Result<String, RunError> {
    if project_dir.as_os_str().is_empty() {
        return Err(RunError::Internal("project_dir must not be empty".to_string()));
    }

    let canonical_dir = canonicalize_best_effort(project_dir);
    let mut hasher = blake3::Hasher::new();
    hasher.update(DIRENV_INPUT_SCHEMA_TAG);

    update_framed(&mut hasher, b"project_dir", canonical_dir.as_os_str().as_encoded_bytes());
    update_framed(&mut hasher, b"format", format.as_str().as_bytes());
    update_framed(&mut hasher, b"selector", selector.unwrap_or("").as_bytes());

    let args_len_u64 = u64::try_from(extra_args.len()).unwrap_or(u64::MAX);
    update_framed(&mut hasher, b"extra_args_len", &args_len_u64.to_le_bytes());
    for arg in extra_args {
        update_framed(&mut hasher, b"extra_arg", arg.as_bytes());
    }

    let nix_store_bit: u8 = u8::from(Path::new("/nix/store").is_dir());
    update_framed(&mut hasher, b"nix_store_exists", &[nix_store_bit]);
    hash_ambient_host_env_passthrough(&mut hasher);

    for rel in WATCHED_INPUT_FILES {
        hash_watched_file(&mut hasher, b"watched_file", rel, &project_dir.join(rel))?;
    }
    hash_devshell_transitive_imports(&mut hasher, project_dir, &canonical_dir)?;

    hash_devenv_profile(&mut hasher, &project_dir.join(DEVENV_PROFILE_REL_PATH))?;

    let _ = hash_sorted_matching_dir(
        &mut hasher,
        b"direnv_flake_profile_rc",
        &project_dir.join(".direnv"),
        "flake-profile-",
        ".rc",
    )?;
    let _ = hash_sorted_matching_dir(
        &mut hasher,
        b"devenv_gc_task_config",
        &project_dir.join(".devenv").join("gc"),
        "task-config-",
        "",
    )?;

    let local_lock_count =
        hash_sorted_lock_dir(&mut hasher, b"local_devshell_lock", &project_dir.join(DEVSHELL_LOCK_REL_DIR))?;
    hash_inherited_worktree_locks(&mut hasher, project_dir, &canonical_dir, local_lock_count)?;

    let hex = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(hex.len(), FULL_BLAKE3_HEX_LEN);
    Ok(hex)
}

fn hash_ambient_host_env_passthrough(hasher: &mut blake3::Hasher) {
    for key in DIRENV_HOST_ENV_PASSTHROUGH_KEYS {
        update_framed(hasher, b"host_env_key", key.as_bytes());
        match std::env::var_os(key) {
            Some(val) => {
                update_framed(hasher, b"host_env_state", b"set");
                update_framed(hasher, b"host_env_val", val.as_encoded_bytes());
            }
            None => {
                update_framed(hasher, b"host_env_state", b"unset");
            }
        }
    }
}

fn hash_inherited_worktree_locks(
    hasher: &mut blake3::Hasher,
    project_dir: &Path,
    canonical_dir: &Path,
    local_lock_count: usize,
) -> Result<(), RunError> {
    let main_worktree = resolve_git_main_worktree_dir(project_dir);
    if let Some(main_root) = main_worktree.as_deref()
        && canonicalize_best_effort(main_root) != canonical_dir
    {
        update_framed(hasher, b"git_main_worktree", main_root.as_os_str().as_encoded_bytes());
        if local_lock_count == 0 {
            let _ = hash_sorted_lock_dir(hasher, b"inherited_devshell_lock", &main_root.join(DEVSHELL_LOCK_REL_DIR))?;
        }
        for rel in INHERITED_LOCK_FILES {
            if !project_dir.join(rel).exists() {
                hash_watched_file(hasher, b"inherited_lock_file", rel, &main_root.join(rel))?;
            }
        }
    } else {
        update_framed(hasher, b"git_main_worktree", b"");
    }
    Ok(())
}

/// Fast-path read-only cache probe for `mantle direnv export`.
///
/// Returns `Ok(Some(hit))` on a content-addressed cache hit without running any evaluator,
/// or `Ok(None)` on a cache miss or when `cfg.no_cache` is true.
pub fn try_direnv_cache_hit(
    project_dir: &Path,
    format: DirenvShellFormat,
    selector: Option<&str>,
    extra_args: &[String],
    cfg: &DirenvFastCacheConfig,
) -> Result<Option<DirenvExportResult>, RunError> {
    if cfg.no_cache {
        return Ok(None);
    }
    let started = Instant::now();
    let canonical_dir = canonicalize_best_effort(project_dir);
    let repo_hash = compute_repo_hash_16(&canonical_dir);
    let input_hash = compute_direnv_input_fingerprint(project_dir, format, selector, extra_args)?;
    debug_assert!(input_hash.len() >= INPUT_HASH_HEX_LEN);

    let input_prefix = &input_hash[..INPUT_HASH_HEX_LEN];
    let ext = format.extension();
    let cache_filename = format!("{repo_hash}-{input_prefix}.{ext}");
    let cache_path = cfg.cache_dir.join(&cache_filename);

    if let Ok(cached_output) = fs::read_to_string(&cache_path) {
        return Ok(Some(DirenvExportResult {
            output: cached_output,
            cache_hit: true,
            cache_path,
            elapsed_us: elapsed_micros_u64(started),
        }));
    }
    Ok(None)
}

/// Fast-path content-addressed cache lookup & atomic write for `mantle direnv export`.
///
/// Cache path layout: `<cache_dir>/<repo_hash_16>-<input_hash_32>.<ext>`.
/// Never creates `.direnv/` or any files inside `project_dir`.
pub fn direnv_export_cached<F>(
    project_dir: &Path,
    format: DirenvShellFormat,
    selector: Option<&str>,
    extra_args: &[String],
    cfg: &DirenvFastCacheConfig,
    compute_env: F,
) -> Result<DirenvExportResult, RunError>
where
    F: FnOnce() -> Result<String, RunError>,
{
    let started = Instant::now();
    let canonical_dir = canonicalize_best_effort(project_dir);
    let repo_hash = compute_repo_hash_16(&canonical_dir);
    let input_hash = compute_direnv_input_fingerprint(project_dir, format, selector, extra_args)?;
    debug_assert!(input_hash.len() >= INPUT_HASH_HEX_LEN);

    let input_prefix = &input_hash[..INPUT_HASH_HEX_LEN];
    let ext = format.extension();
    let cache_filename = format!("{repo_hash}-{input_prefix}.{ext}");
    let cache_path = cfg.cache_dir.join(&cache_filename);

    if !cfg.no_cache
        && let Ok(cached_output) = fs::read_to_string(&cache_path)
    {
        return Ok(DirenvExportResult {
            output: cached_output,
            cache_hit: true,
            cache_path,
            elapsed_us: elapsed_micros_u64(started),
        });
    }

    let output = compute_env()?;

    if !cfg.no_cache {
        write_cache_file_atomic(&cfg.cache_dir, &cache_path, &repo_hash, output.as_bytes())?;
        prune_stale_repo_cache_entries(&cfg.cache_dir, &repo_hash, ext, &cache_filename);
    }

    Ok(DirenvExportResult {
        output,
        cache_hit: false,
        cache_path,
        elapsed_us: elapsed_micros_u64(started),
    })
}

/// Render a [`ShellSidecar`] + [`HostEnv`] into shell-specific export commands or JSON.
///
/// - `Sh` / `Bash` / `Zsh` delegate to `crunch_shell::render_print_env(..., PrintEnvFormat::Sh)`.
/// - `Nu` delegates to `PrintEnvFormat::Nu`.
/// - `Json` delegates to `PrintEnvFormat::Json`.
/// - `Fish` emits `set -gx KEY 'val'` and `fish_add_path -p ...` with Fish single-quote escaping.
pub fn render_sidecar_for_shell(
    sidecar: &ShellSidecar,
    host_env: &HostEnv,
    format: DirenvShellFormat,
) -> Result<String, RunError> {
    if sidecar.version != 1 {
        return Err(RunError::Internal(format!("unsupported ShellSidecar version {} (expected 1)", sidecar.version)));
    }

    let effective_host_env = if host_env.shell.is_absolute() {
        host_env.clone()
    } else {
        HostEnv {
            env: host_env.env.clone(),
            shell: PathBuf::from("/bin/sh"),
        }
    };

    let output_path = derive_sidecar_output_path(sidecar);
    let store_paths = collect_sidecar_store_paths(sidecar);
    let plan = compute_activation(sidecar, &effective_host_env, &output_path, &[], &ExecMode::Interactive)
        .map_err(|err| RunError::Internal(format!("computing activation plan for direnv export: {err}")))?;

    match format {
        DirenvShellFormat::Sh | DirenvShellFormat::Bash | DirenvShellFormat::Zsh => {
            render_print_env(&plan, PrintEnvFormat::Sh, &store_paths)
                .map_err(|err| RunError::Internal(format!("rendering sh direnv export: {err}")))
        }
        DirenvShellFormat::Nu => render_print_env(&plan, PrintEnvFormat::Nu, &store_paths)
            .map_err(|err| RunError::Internal(format!("rendering nu direnv export: {err}"))),
        DirenvShellFormat::Json => render_print_env(&plan, PrintEnvFormat::Json, &store_paths)
            .map_err(|err| RunError::Internal(format!("rendering json direnv export: {err}"))),
        DirenvShellFormat::Fish => render_fish_export(&plan),
    }
}

/// Declarative pure-Nickel zero-Nix devShell specification (`mantle.devshell.v1`).
///
/// Evaluated directly from `mantle-devshell.ncl` via Mantle's built-in Nickel
/// evaluator (`crunch-eval`) with zero `nix` binary and zero `flake.nix`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MantleDevshellSpec {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub path_prepend: Vec<String>,
    #[serde(default)]
    pub unset: Vec<String>,
}

/// Strictly validate all schema, path, store-prefix, env-var, and secret-marker
/// security invariants of a [`MantleDevshellSpec`].
pub fn validate_mantle_devshell_spec(spec: &MantleDevshellSpec) -> Result<(), RunError> {
    if spec.schema != MANTLE_DEVSHELL_SCHEMA {
        return Err(RunError::Eval(format!(
            "unsupported devshell schema '{}': expected '{MANTLE_DEVSHELL_SCHEMA}'",
            spec.schema
        )));
    }
    validate_devshell_name(&spec.name)?;
    validate_devshell_packages(&spec.packages)?;
    validate_devshell_path_prepend(&spec.path_prepend)?;
    validate_devshell_env(&spec.env)?;
    validate_devshell_unset(&spec.unset, &spec.env)?;
    Ok(())
}

/// Load, evaluate via built-in Nickel (`crunch-eval`), and strictly validate
/// `<project_dir>/mantle-devshell.ncl` if present.
///
/// Returns `Ok(None)` when `mantle-devshell.ncl` does not exist; fails closed
/// (`Err`) on any evaluation, schema, or security validation violation.
pub fn load_mantle_devshell_from_dir(project_dir: &Path) -> Result<Option<MantleDevshellSpec>, RunError> {
    let manifest_path = project_dir.join(MANTLE_DEVSHELL_FILENAME);
    match fs::symlink_metadata(&manifest_path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Eval(format!("inspecting '{}': {err}", manifest_path.display())));
        }
    }

    let source = read_bounded_utf8_file(&manifest_path, MAX_DEVSHELL_SOURCE_BYTES)?;
    if source.trim().is_empty() {
        return Err(RunError::Eval(format!("Nickel devshell manifest '{}' is empty", manifest_path.display())));
    }

    let mut import_paths = Vec::<OsString>::with_capacity(2);
    if !project_dir.as_os_str().is_empty() {
        import_paths.push(project_dir.as_os_str().to_os_string());
    }
    if let Ok(stdlib_dir) = crunch_eval::stdlib::stdlib_import_path() {
        import_paths.push(stdlib_dir.into_os_string());
    }

    let source_name = manifest_path.display().to_string();
    let json_text = crunch_eval::evaluate_source_to_json(&source, &import_paths, &source_name)
        .map_err(|err| RunError::Eval(format!("evaluating '{}': {err}", manifest_path.display())))?;
    if json_text.len() > MAX_DEVSHELL_EVAL_JSON_BYTES {
        return Err(RunError::Eval(format!(
            "evaluated '{}' ({} bytes) exceeds maximum of {MAX_DEVSHELL_EVAL_JSON_BYTES} bytes",
            manifest_path.display(),
            json_text.len()
        )));
    }

    let spec: MantleDevshellSpec = serde_json::from_str(&json_text)
        .map_err(|err| RunError::Eval(format!("invalid devshell spec '{}': {err}", manifest_path.display())))?;
    validate_mantle_devshell_spec(&spec)?;
    Ok(Some(spec))
}

/// Convert a validated [`MantleDevshellSpec`] into a [`ShellSidecar`] and render it
/// for `format` (including `unset` handling and `devshell_name` JSON metadata).
pub fn render_mantle_devshell_for_shell(
    spec: &MantleDevshellSpec,
    host_env: &HostEnv,
    format: DirenvShellFormat,
) -> Result<String, RunError> {
    validate_mantle_devshell_spec(spec)?;

    let mut path_entries = Vec::<PathBuf>::with_capacity(spec.packages.len().saturating_add(spec.path_prepend.len()));
    let mut seen_paths = BTreeSet::<String>::new();
    for pkg in &spec.packages {
        let bin_dir = if pkg.ends_with("/bin") {
            pkg.clone()
        } else {
            format!("{pkg}/bin")
        };
        if seen_paths.insert(bin_dir.clone()) {
            path_entries.push(PathBuf::from(bin_dir));
        }
    }
    for dir in &spec.path_prepend {
        if seen_paths.insert(dir.clone()) {
            path_entries.push(PathBuf::from(dir));
        }
    }

    let mut env = spec.env.clone();
    if !spec.unset.iter().any(|var| var == "MANTLE_DEVSHELL_NAME") {
        env.entry(String::from("MANTLE_DEVSHELL_NAME")).or_insert_with(|| spec.name.clone());
    }

    let sidecar = ShellSidecar {
        version: 1,
        env,
        path_entries,
        hook: None,
    };
    let rendered = render_sidecar_for_shell(&sidecar, host_env, format)?;
    apply_devshell_unset_and_metadata(rendered, spec, format)
}

/// Evaluate `<project_dir>/mantle-devshell.ncl` (if present) directly via Mantle's
/// built-in Nickel evaluator and render its shell export for `format`.
pub fn try_export_native_mantle_devshell(
    project_dir: &Path,
    host_env: &HostEnv,
    format: DirenvShellFormat,
) -> Result<Option<String>, RunError> {
    let Some(spec) = load_mantle_devshell_from_dir(project_dir)? else {
        return Ok(None);
    };
    let rendered = render_mantle_devshell_for_shell(&spec, host_env, format)?;
    Ok(Some(rendered))
}

fn validate_devshell_name(name: &str) -> Result<(), RunError> {
    if name.is_empty() || name.len() > MAX_DEVSHELL_NAME_BYTES {
        return Err(RunError::Eval(format!("devshell name '{name}' must be 1..={MAX_DEVSHELL_NAME_BYTES} bytes")));
    }
    let first_ok = name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let rest_ok = name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !first_ok || !rest_ok || name.contains("..") {
        return Err(RunError::Eval(format!(
            "devshell name '{name}' must match ^[A-Za-z0-9][A-Za-z0-9._-]*$ without '..'"
        )));
    }
    Ok(())
}

fn validate_devshell_clean_abs_path(field: &str, path: &str) -> Result<(), RunError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(RunError::Eval(format!("{field} path '{path}' must be an absolute path starting with '/'")));
    }
    if path.len() > MAX_DEVSHELL_PATH_BYTES {
        return Err(RunError::Eval(format!("{field} path exceeds limit of {MAX_DEVSHELL_PATH_BYTES} bytes")));
    }
    if path.contains('\0') || path.chars().any(char::is_control) {
        return Err(RunError::Eval(format!("{field} path '{path}' must not contain NUL or control characters")));
    }
    if path.contains('\\') || path.contains(':') {
        return Err(RunError::Eval(format!("{field} path '{path}' must not contain '\\' or ':'")));
    }
    let trimmed = path.strip_prefix('/').unwrap_or("");
    if trimmed.is_empty() {
        return Err(RunError::Eval(format!("{field} path '/' alone is forbidden")));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(RunError::Eval(format!("{field} path '{path}' must not contain empty, '.', or '..' segments")));
        }
    }
    Ok(())
}

fn validate_devshell_packages(packages: &[String]) -> Result<(), RunError> {
    if packages.len() > MAX_DEVSHELL_PACKAGES {
        return Err(RunError::Eval(format!(
            "devshell packages count ({}) exceeds limit of {MAX_DEVSHELL_PACKAGES}",
            packages.len()
        )));
    }
    for pkg in packages {
        validate_devshell_clean_abs_path("packages", pkg)?;
        let store_suffix = pkg.strip_prefix("/mantle/store/").or_else(|| pkg.strip_prefix("/nix/store/"));
        if store_suffix.is_none_or(str::is_empty) {
            return Err(RunError::Eval(format!(
                "devshell package '{pkg}' must be a store path under /mantle/store/ or /nix/store/"
            )));
        }
    }
    Ok(())
}

fn validate_devshell_path_prepend(dirs: &[String]) -> Result<(), RunError> {
    if dirs.len() > MAX_DEVSHELL_PATH_ENTRIES {
        return Err(RunError::Eval(format!(
            "devshell path_prepend count ({}) exceeds limit of {MAX_DEVSHELL_PATH_ENTRIES}",
            dirs.len()
        )));
    }
    for dir in dirs {
        validate_devshell_clean_abs_path("path_prepend", dir)?;
    }
    Ok(())
}

fn validate_devshell_env(env: &BTreeMap<String, String>) -> Result<(), RunError> {
    if env.len() > MAX_DEVSHELL_ENV_ENTRIES {
        return Err(RunError::Eval(format!(
            "devshell env count ({}) exceeds limit of {MAX_DEVSHELL_ENV_ENTRIES}",
            env.len()
        )));
    }
    for (key, value) in env {
        if key.len() > MAX_DEVSHELL_NAME_BYTES || !is_valid_shell_identifier(key) {
            return Err(RunError::Eval(format!("devshell env var name '{key}' must match ^[A-Za-z_][A-Za-z0-9_]*$")));
        }
        if is_forbidden_devshell_env_var(key) {
            return Err(RunError::Eval(format!("devshell env var '{key}' is forbidden by security policy")));
        }
        if value.len() > MAX_DEVSHELL_ENV_VALUE_BYTES {
            return Err(RunError::Eval(format!(
                "devshell env var '{key}' value exceeds limit of {MAX_DEVSHELL_ENV_VALUE_BYTES} bytes"
            )));
        }
        if value.contains('\0') || value.chars().any(char::is_control) {
            return Err(RunError::Eval(format!(
                "devshell env var '{key}' value must not contain NUL or control characters"
            )));
        }
        for marker in DEVSHELL_SECRET_MARKERS {
            if value.contains(marker) {
                return Err(RunError::Eval(format!(
                    "devshell env var '{key}' contains forbidden secret marker '{marker}'"
                )));
            }
        }
    }
    Ok(())
}

fn validate_devshell_unset(unset: &[String], env: &BTreeMap<String, String>) -> Result<(), RunError> {
    if unset.len() > MAX_DEVSHELL_UNSET_ENTRIES {
        return Err(RunError::Eval(format!(
            "devshell unset count ({}) exceeds limit of {MAX_DEVSHELL_UNSET_ENTRIES}",
            unset.len()
        )));
    }
    for var in unset {
        if var.len() > MAX_DEVSHELL_NAME_BYTES || !is_valid_shell_identifier(var) {
            return Err(RunError::Eval(format!("devshell unset var name '{var}' must match ^[A-Za-z_][A-Za-z0-9_]*$")));
        }
        if var == "PATH" {
            return Err(RunError::Eval(String::from("devshell unset must not remove PATH")));
        }
        if env.contains_key(var) {
            return Err(RunError::Eval(format!("devshell var '{var}' cannot appear in both env and unset")));
        }
    }
    Ok(())
}

fn is_forbidden_devshell_env_var(key: &str) -> bool {
    DEVSHELL_FORBIDDEN_ENV_VARS.contains(&key)
        || DEVSHELL_FORBIDDEN_ENV_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

fn apply_devshell_unset_and_metadata(
    mut rendered: String,
    spec: &MantleDevshellSpec,
    format: DirenvShellFormat,
) -> Result<String, RunError> {
    match format {
        DirenvShellFormat::Sh | DirenvShellFormat::Bash | DirenvShellFormat::Zsh => {
            for var in &spec.unset {
                rendered.push_str("unset ");
                rendered.push_str(var);
                rendered.push('\n');
            }
            Ok(rendered)
        }
        DirenvShellFormat::Fish => {
            for var in &spec.unset {
                rendered.push_str("set -e ");
                rendered.push_str(var);
                rendered.push('\n');
            }
            Ok(rendered)
        }
        DirenvShellFormat::Nu => {
            for var in &spec.unset {
                rendered.push_str("if (\"");
                rendered.push_str(var);
                rendered.push_str("\" in $env) { hide-env ");
                rendered.push_str(var);
                rendered.push_str(" }\n");
            }
            Ok(rendered)
        }
        DirenvShellFormat::Json => {
            let mut doc: serde_json::Value = serde_json::from_str(&rendered)
                .map_err(|err| RunError::Internal(format!("parsing rendered devshell JSON: {err}")))?;
            if let Some(obj) = doc.as_object_mut() {
                if let Some(env_obj) = obj.get_mut("env").and_then(serde_json::Value::as_object_mut) {
                    for var in &spec.unset {
                        env_obj.remove(var);
                    }
                }
                obj.insert(String::from("devshell_name"), serde_json::Value::String(spec.name.clone()));
                obj.insert(
                    String::from("unset"),
                    serde_json::Value::Array(
                        spec.unset.iter().map(|var| serde_json::Value::String(var.clone())).collect(),
                    ),
                );
            }
            let mut out = serde_json::to_string_pretty(&doc)
                .map_err(|err| RunError::Internal(format!("serializing devshell JSON: {err}")))?;
            out.push('\n');
            Ok(out)
        }
    }
}

fn open_regular_file_safe(path: &Path, nofollow: bool) -> Result<(fs::File, fs::Metadata), std::io::Error> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = if nofollow {
            libc::O_NOFOLLOW | libc::O_NONBLOCK
        } else {
            libc::O_NONBLOCK
        };
        opts.custom_flags(flags);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok((file, meta))
}

fn read_bounded_utf8_file(path: &Path, max_bytes: u64) -> Result<String, RunError> {
    let (file, meta) = open_regular_file_safe(path, true)
        .map_err(|err| RunError::Eval(format!("opening '{}' (O_NOFOLLOW|O_NONBLOCK): {err}", path.display())))?;
    if meta.len() > max_bytes {
        return Err(RunError::Eval(format!(
            "'{}' ({} bytes) exceeds limit of {max_bytes} bytes",
            path.display(),
            meta.len()
        )));
    }
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Eval(format!("reading '{}': {err}", path.display())))?;
    let observed_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if observed_u64 > max_bytes {
        return Err(RunError::Eval(format!("'{}' grew beyond limit of {max_bytes} bytes", path.display())));
    }
    String::from_utf8(bytes).map_err(|err| RunError::Eval(format!("'{}' is not valid UTF-8: {err}", path.display())))
}

/// Emit a direct zero-direnv native shell auto-activation hook for the target shell.
///
/// Users source/eval this once in their shell config (`config.nu`, `.zshrc`,
/// `config.fish`, or `.bashrc`) to auto-activate Mantle devShells on directory changes
/// without installing `direnv` or writing `.direnv/` into repositories.
pub fn render_native_shell_hook(shell: DirenvShellFormat) -> Result<String, RunError> {
    let hook = match shell {
        DirenvShellFormat::Nu => NATIVE_HOOK_NU,
        DirenvShellFormat::Zsh => NATIVE_HOOK_ZSH,
        DirenvShellFormat::Fish => NATIVE_HOOK_FISH,
        DirenvShellFormat::Bash | DirenvShellFormat::Sh => NATIVE_HOOK_BASH,
        DirenvShellFormat::Json => {
            return Err(RunError::Internal(
                "native shell hook is not supported for format 'json'; choose one of: nu, zsh, fish, bash, sh"
                    .to_string(),
            ));
        }
    };
    Ok(hook.to_string())
}

// ---------------------------------------------------------------------------
// Fish renderer
// ---------------------------------------------------------------------------

fn render_fish_export(plan: &crunch_shell::ActivationPlan) -> Result<String, RunError> {
    let mut out = String::from("# Generated by mantle direnv export --format fish\n");

    for (key, value) in &plan.env {
        if key == "PATH" {
            continue;
        }
        if !is_valid_shell_identifier(key) {
            return Err(RunError::Internal(format!("invalid environment variable name '{key}' for fish export")));
        }
        if value.contains('\0') {
            return Err(RunError::Internal(format!("environment variable '{key}' value contains NUL byte")));
        }
        out.push_str("set -gx ");
        out.push_str(key);
        out.push(' ');
        push_fish_single_quoted(&mut out, value);
        out.push('\n');
    }

    if !plan.path.is_empty() {
        let mut path_strings = Vec::with_capacity(plan.path.len());
        for entry in &plan.path {
            let Some(text) = entry.to_str() else {
                return Err(RunError::Internal(format!("non-UTF-8 PATH entry '{}' for fish export", entry.display())));
            };
            if text.contains('\0') {
                return Err(RunError::Internal("PATH entry contains NUL byte".to_string()));
            }
            path_strings.push(text);
        }

        if plan.clear_host_env {
            out.push_str("set -gx PATH");
            for entry in &path_strings {
                out.push(' ');
                push_fish_single_quoted(&mut out, entry);
            }
            out.push('\n');
        } else {
            out.push_str("fish_add_path -p -P -m");
            for entry in &path_strings {
                out.push(' ');
                push_fish_single_quoted(&mut out, entry);
            }
            out.push('\n');
        }
    }

    if let Some(hook) = plan.hook.as_deref().filter(|script| !script.trim().is_empty()) {
        if hook.contains('\0') {
            return Err(RunError::Internal("shell hook contains NUL byte".to_string()));
        }
        out.push_str("set -gx MANTLE_SHELL_HOOK ");
        push_fish_single_quoted(&mut out, hook);
        out.push('\n');
    }

    Ok(out)
}

/// Escape a string for Fish single-quoted literal syntax (`'...'`).
/// Inside Fish single quotes only `\` and `'` are interpreted as escape sequences.
fn push_fish_single_quoted(out: &mut String, value: &str) {
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            other => out.push(other),
        }
    }
    out.push('\'');
}

fn is_valid_shell_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    let first_ok = first.is_ascii_alphabetic() || first == b'_';
    first_ok && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// ---------------------------------------------------------------------------
// Native zero-direnv shell hook templates
// ---------------------------------------------------------------------------

const NATIVE_HOOK_NU: &str = r#"# Mantle native zero-direnv auto-activation hook for Nushell.
# Add to config.nu: mantle direnv hook nu | save -f ~/.cache/mantle/hook.nu; source ~/.cache/mantle/hook.nu
$env.config.hooks.env_change.PWD = (
  $env.config.hooks.env_change.PWD?
  | default []
  | append {
      code: {|before, after|
        let active_dir = ($env._MANTLE_DIRENV_ACTIVE_DIR? | default "")
        if ($active_dir != "") and ($active_dir != $after) {
          let prev_env = ($env._MANTLE_DIRENV_PREV_ENV? | default {})
          let added_keys = ($env._MANTLE_DIRENV_ADDED_KEYS? | default [])
          for k in $added_keys {
            if ($k in $env) { hide-env $k }
          }
          if not ($prev_env | is-empty) {
            load-env $prev_env
          }
          if ("_MANTLE_DIRENV_PREV_PATH" in $env) {
            $env.PATH = $env._MANTLE_DIRENV_PREV_PATH
            hide-env _MANTLE_DIRENV_PREV_PATH
          }
          hide-env _MANTLE_DIRENV_ACTIVE_DIR
          if ("_MANTLE_DIRENV_PREV_ENV" in $env) { hide-env _MANTLE_DIRENV_PREV_ENV }
          if ("_MANTLE_DIRENV_ADDED_KEYS" in $env) { hide-env _MANTLE_DIRENV_ADDED_KEYS }
        }

        let has_marker = (
          (($after | path join "mantle-devshell.ncl") | path exists)
          or (($after | path join "crunch.ncl") | path exists)
          or (($after | path join "mantle-project.ncl") | path exists)
          or (($after | path join ".mantle" "devshell-lock") | path exists)
          or (($after | path join "flake.lock") | path exists)
          or (($after | path join "devenv.nix") | path exists)
          or (($after | path join ".devenv" "profile") | path exists)
        )
        if $has_marker {
          let res = (do { ^mantle direnv export --format json } | complete)
          if ($res.exit_code == 0) and (not ($res.stdout | str trim | is-empty)) {
            let payload = ($res.stdout | from json)
            let env_map = ($payload.env? | default {} | reject --optional PATH)
            let unset_keys = ($payload.unset? | default [])
            let tracked_keys = (($env_map | columns) | append $unset_keys | uniq)
            let prev_env = (
              $tracked_keys
              | reduce -f {} {|k, acc|
                  if ($k in $env) {
                    $acc | insert $k ($env | get $k)
                  } else {
                    $acc
                  }
                }
            )
            let added_keys = ($env_map | columns | where {|k| not ($k in $env) })
            $env._MANTLE_DIRENV_PREV_PATH = $env.PATH
            $env._MANTLE_DIRENV_PREV_ENV = $prev_env
            $env._MANTLE_DIRENV_ADDED_KEYS = $added_keys
            $env._MANTLE_DIRENV_ACTIVE_DIR = $after
            if not ($env_map | is-empty) {
              load-env $env_map
            }
            for k in $unset_keys {
              if ($k in $env) { hide-env --ignore-errors $k }
            }
            let path_entries = ($payload.path_entries? | default [])
            if not ($path_entries | is-empty) {
              $env.PATH = ($path_entries | append $env.PATH | uniq)
            }
          }
        }
      }
    }
)
"#;

const NATIVE_HOOK_ZSH: &str = r#"# Mantle native zero-direnv auto-activation hook for Zsh.
# Add to ~/.zshrc: eval "$(mantle direnv hook zsh)"
_mantle_has_project_marker() {
  [ -f "$PWD/mantle-devshell.ncl" ] \
    || [ -f "$PWD/crunch.ncl" ] \
    || [ -f "$PWD/mantle-project.ncl" ] \
    || [ -d "$PWD/.mantle/devshell-lock" ] \
    || [ -f "$PWD/flake.lock" ] \
    || [ -f "$PWD/devenv.nix" ] \
    || [ -e "$PWD/.devenv/profile" ]
}

_mantle_chpwd_hook() {
  if [ -n "${_MANTLE_DIRENV_ACTIVE_DIR:-}" ] && [ "${_MANTLE_DIRENV_ACTIVE_DIR}" != "$PWD" ]; then
    if [ -n "${_MANTLE_DIRENV_PREV_PATH+x}" ]; then
      export PATH="${_MANTLE_DIRENV_PREV_PATH}"
      unset _MANTLE_DIRENV_PREV_PATH
    fi
    unset _MANTLE_DIRENV_ACTIVE_DIR IN_MANTLE_SHELL MANTLE_DEVSHELL_NAME CRUNCH_SHELL IN_NIX_SHELL
  fi

  if _mantle_has_project_marker; then
    local _mantle_export
    if _mantle_export="$(mantle direnv export --format zsh 2>/dev/null)" && [ -n "$_mantle_export" ]; then
      if [ -z "${_MANTLE_DIRENV_PREV_PATH+x}" ]; then
        export _MANTLE_DIRENV_PREV_PATH="${PATH}"
      fi
      export _MANTLE_DIRENV_ACTIVE_DIR="$PWD"
      eval "$_mantle_export"
    fi
  fi
}

autoload -Uz add-zsh-hook 2>/dev/null || true
if typeset -f add-zsh-hook >/dev/null 2>&1; then
  add-zsh-hook chpwd _mantle_chpwd_hook
else
  typeset -ag chpwd_functions
  if (( ${chpwd_functions[(Ie)_mantle_chpwd_hook]} == 0 )); then
    chpwd_functions+=(_mantle_chpwd_hook)
  fi
fi
_mantle_chpwd_hook
"#;

const NATIVE_HOOK_FISH: &str = r#"# Mantle native zero-direnv auto-activation hook for Fish.
# Add to ~/.config/fish/config.fish: mantle direnv hook fish | source
function _mantle_pwd_hook --on-variable PWD
    if set -q _MANTLE_DIRENV_ACTIVE_DIR; and test "$_MANTLE_DIRENV_ACTIVE_DIR" != "$PWD"
        if set -q _MANTLE_DIRENV_PREV_PATH
            set -gx PATH $_MANTLE_DIRENV_PREV_PATH
            set -e _MANTLE_DIRENV_PREV_PATH
        end
        set -e _MANTLE_DIRENV_ACTIVE_DIR
        set -e IN_MANTLE_SHELL
        set -e MANTLE_DEVSHELL_NAME
        set -e CRUNCH_SHELL
        set -e IN_NIX_SHELL
    end

    if test -f "$PWD/mantle-devshell.ncl" -o -f "$PWD/crunch.ncl" -o -f "$PWD/mantle-project.ncl" -o -d "$PWD/.mantle/devshell-lock" -o -f "$PWD/flake.lock" -o -f "$PWD/devenv.nix" -o -e "$PWD/.devenv/profile"
        set -l _mantle_export (mantle direnv export --format fish 2>/dev/null | string collect)
        if test $status -eq 0; and test -n "$_mantle_export"
            if not set -q _MANTLE_DIRENV_PREV_PATH
                set -gx _MANTLE_DIRENV_PREV_PATH $PATH
            end
            set -gx _MANTLE_DIRENV_ACTIVE_DIR "$PWD"
            eval "$_mantle_export"
        end
    end
end
_mantle_pwd_hook
"#;

const NATIVE_HOOK_BASH: &str = r#"# Mantle native zero-direnv auto-activation hook for Bash/POSIX sh.
# Add to ~/.bashrc: eval "$(mantle direnv hook bash)"
_mantle_has_project_marker() {
  [ -f "$PWD/mantle-devshell.ncl" ] \
    || [ -f "$PWD/crunch.ncl" ] \
    || [ -f "$PWD/mantle-project.ncl" ] \
    || [ -d "$PWD/.mantle/devshell-lock" ] \
    || [ -f "$PWD/flake.lock" ] \
    || [ -f "$PWD/devenv.nix" ] \
    || [ -e "$PWD/.devenv/profile" ]
}

_mantle_prompt_hook() {
  local _mantle_prev_exit=$?
  if [ "${_MANTLE_DIRENV_LAST_PWD:-}" = "$PWD" ]; then
    return "$_mantle_prev_exit"
  fi
  _MANTLE_DIRENV_LAST_PWD="$PWD"

  if [ -n "${_MANTLE_DIRENV_ACTIVE_DIR:-}" ] && [ "${_MANTLE_DIRENV_ACTIVE_DIR}" != "$PWD" ]; then
    if [ -n "${_MANTLE_DIRENV_PREV_PATH+x}" ]; then
      export PATH="${_MANTLE_DIRENV_PREV_PATH}"
      unset _MANTLE_DIRENV_PREV_PATH
    fi
    unset _MANTLE_DIRENV_ACTIVE_DIR IN_MANTLE_SHELL MANTLE_DEVSHELL_NAME CRUNCH_SHELL IN_NIX_SHELL
  fi

  if _mantle_has_project_marker; then
    local _mantle_export
    if _mantle_export="$(mantle direnv export --format sh 2>/dev/null)" && [ -n "$_mantle_export" ]; then
      if [ -z "${_MANTLE_DIRENV_PREV_PATH+x}" ]; then
        export _MANTLE_DIRENV_PREV_PATH="${PATH}"
      fi
      export _MANTLE_DIRENV_ACTIVE_DIR="$PWD"
      eval "$_mantle_export"
    fi
  fi

  return "$_mantle_prev_exit"
}

if [[ ";${PROMPT_COMMAND:-};" != *";_mantle_prompt_hook;"* ]]; then
  if [ -n "${PROMPT_COMMAND:-}" ]; then
    PROMPT_COMMAND="_mantle_prompt_hook;${PROMPT_COMMAND}"
  else
    PROMPT_COMMAND="_mantle_prompt_hook"
  fi
fi
"#;

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn default_direnv_cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("mantle").join("direnv");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".cache").join("mantle").join("direnv");
    }
    std::env::temp_dir().join("mantle").join("direnv")
}

fn env_flag_enabled(var: &str) -> bool {
    let Ok(val) = std::env::var(var) else {
        return false;
    };
    let trimmed = val.trim();
    !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("0") && !trimmed.eq_ignore_ascii_case("false")
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn compute_repo_hash_16(canonical_project_dir: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(DIRENV_REPO_SCHEMA_TAG);
    hasher.update(canonical_project_dir.as_os_str().as_encoded_bytes());
    let hex = hasher.finalize().to_hex();
    hex.as_str()[..REPO_HASH_HEX_LEN].to_string()
}

fn elapsed_micros_u64(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn update_framed(hasher: &mut blake3::Hasher, label: &[u8], value: &[u8]) {
    let len_u64 = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(label);
    hasher.update(&[HASH_FIELD_SEP]);
    hasher.update(&len_u64.to_le_bytes());
    hasher.update(value);
}

fn hash_watched_file(hasher: &mut blake3::Hasher, tag: &[u8], rel_label: &str, path: &Path) -> Result<(), RunError> {
    update_framed(hasher, tag, rel_label.as_bytes());
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            update_framed(hasher, b"state", b"absent");
            return Ok(());
        }
        Err(err) => {
            return Err(RunError::Internal(format!("inspecting watched direnv input '{}': {err}", path.display())));
        }
    };

    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)
            .map_err(|err| RunError::Internal(format!("reading symlink target '{}': {err}", path.display())))?;
        update_framed(hasher, b"state", b"symlink");
        update_framed(hasher, b"target", target.as_os_str().as_encoded_bytes());
        // If the symlink resolves to a regular file, hash its contents as well.
        if let Ok(resolved_meta) = fs::metadata(path)
            && resolved_meta.is_file()
        {
            hash_regular_file_contents(hasher, path, resolved_meta.len(), false)?;
        }
        return Ok(());
    }

    if meta.is_file() {
        update_framed(hasher, b"state", b"file");
        hash_regular_file_contents(hasher, path, meta.len(), true)?;
    } else if meta.is_dir() {
        update_framed(hasher, b"state", b"dir");
    } else {
        update_framed(hasher, b"state", b"other");
    }
    Ok(())
}

fn hash_regular_file_contents(
    hasher: &mut blake3::Hasher,
    path: &Path,
    size_bytes: u64,
    nofollow: bool,
) -> Result<(), RunError> {
    if size_bytes > MAX_WATCHED_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "watched direnv input '{}' ({size_bytes} bytes) exceeds limit of {MAX_WATCHED_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let (mut file, fd_meta) = open_regular_file_safe(path, nofollow)
        .map_err(|err| RunError::Internal(format!("opening watched direnv input '{}': {err}", path.display())))?;
    let effective_size = fd_meta.len();
    if effective_size > MAX_WATCHED_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "watched direnv input '{}' ({effective_size} bytes) exceeds limit of {MAX_WATCHED_FILE_BYTES} bytes",
            path.display()
        )));
    }
    hasher.update(b"content");
    hasher.update(&[HASH_FIELD_SEP]);
    hasher.update(&effective_size.to_le_bytes());

    let mut buf = [0u8; READ_BUF_BYTES];
    let mut total_read: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| RunError::Internal(format!("reading watched direnv input '{}': {err}", path.display())))?;
        if n == 0 {
            break;
        }
        let chunk_u64 = u64::try_from(n).unwrap_or(u64::MAX);
        total_read = total_read.saturating_add(chunk_u64);
        if total_read > MAX_WATCHED_FILE_BYTES {
            return Err(RunError::Internal(format!(
                "watched direnv input '{}' grew beyond limit of {MAX_WATCHED_FILE_BYTES} bytes",
                path.display()
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok(())
}

/// Hash local relative Nickel `import "..."` targets referenced transitively by
/// `mantle-devshell.ncl` (bounded depth <= 4, max 32 files, confined inside
/// `canonical_dir`, opened with `O_NOFOLLOW | O_NONBLOCK`).
fn hash_devshell_transitive_imports(
    hasher: &mut blake3::Hasher,
    project_dir: &Path,
    canonical_dir: &Path,
) -> Result<(), RunError> {
    let root_manifest = project_dir.join(MANTLE_DEVSHELL_FILENAME);
    let Ok(root_src) = read_bounded_utf8_file(&root_manifest, MAX_WATCHED_FILE_BYTES) else {
        update_framed(hasher, b"devshell_imports", b"none");
        return Ok(());
    };

    let mut visited = BTreeSet::<PathBuf>::new();
    let mut discovered = BTreeMap::<String, Option<String>>::new();
    let mut queue = std::collections::VecDeque::<(PathBuf, String, usize)>::new();
    visited.insert(canonicalize_best_effort(&root_manifest));
    queue.push_back((root_manifest, root_src, 0));

    while let Some((current_file, source, depth)) = queue.pop_front() {
        if depth >= MAX_DEVSHELL_IMPORT_DEPTH || discovered.len() >= MAX_DEVSHELL_IMPORT_FILES {
            continue;
        }
        let base_dir = current_file.parent().unwrap_or(project_dir);
        for raw_import in extract_nickel_relative_imports(&source) {
            if discovered.len() >= MAX_DEVSHELL_IMPORT_FILES {
                break;
            }
            let Some((rel_label, resolved_path)) = resolve_confined_import_path(base_dir, canonical_dir, &raw_import)
            else {
                continue;
            };
            if !visited.insert(resolved_path.clone()) {
                continue;
            }
            match read_bounded_utf8_file(&resolved_path, MAX_WATCHED_FILE_BYTES) {
                Ok(child_src) => {
                    discovered.insert(rel_label, Some(child_src.clone()));
                    queue.push_back((resolved_path, child_src, depth.saturating_add(1)));
                }
                Err(_) => {
                    discovered.insert(rel_label, None);
                }
            }
        }
    }

    let count_u64 = u64::try_from(discovered.len()).unwrap_or(u64::MAX);
    update_framed(hasher, b"devshell_imports_count", &count_u64.to_le_bytes());
    for (rel_label, content_opt) in discovered {
        update_framed(hasher, b"devshell_import_path", rel_label.as_bytes());
        match content_opt {
            Some(content) => {
                update_framed(hasher, b"devshell_import_state", b"file");
                update_framed(hasher, b"devshell_import_content", content.as_bytes());
            }
            None => update_framed(hasher, b"devshell_import_state", b"unavailable"),
        }
    }
    Ok(())
}

fn extract_nickel_relative_imports(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in source.lines() {
        let code = line.split('#').next().unwrap_or("");
        let mut rest = code;
        while let Some(pos) = rest.find("import") {
            let before_ok =
                pos == 0 || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric() && rest.as_bytes()[pos - 1] != b'_';
            let after_kw = &rest[pos + "import".len()..];
            let after_ok = after_kw.as_bytes().first().is_some_and(|b| b.is_ascii_whitespace() || *b == b'"');
            if before_ok
                && after_ok
                && let Some(after_quote) = after_kw.trim_start().strip_prefix('"')
                && let Some(end_quote) = after_quote.find('"')
            {
                let lit = &after_quote[..end_quote];
                if !lit.is_empty() && !lit.starts_with('/') && !lit.contains('\0') && !lit.chars().any(char::is_control)
                {
                    found.push(lit.to_string());
                }
                rest = &after_quote[end_quote + 1..];
                continue;
            }
            rest = after_kw;
        }
    }
    found
}

fn resolve_confined_import_path(base_dir: &Path, canonical_dir: &Path, raw_import: &str) -> Option<(String, PathBuf)> {
    if raw_import.starts_with('/') || raw_import.contains('\\') || raw_import.contains('\0') {
        return None;
    }
    let candidate = base_dir.join(raw_import);
    let canon_parent = fs::canonicalize(candidate.parent()?).ok()?;
    let leaf = candidate.file_name()?;
    let resolved = canon_parent.join(leaf);
    if !resolved.starts_with(canonical_dir) {
        return None;
    }
    let rel = resolved.strip_prefix(canonical_dir).ok()?;
    Some((rel.to_string_lossy().into_owned(), resolved))
}

fn hash_devenv_profile(hasher: &mut blake3::Hasher, profile_path: &Path) -> Result<(), RunError> {
    update_framed(hasher, b"devenv_profile", DEVENV_PROFILE_REL_PATH.as_bytes());
    let lmeta = match fs::symlink_metadata(profile_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            update_framed(hasher, b"state", b"absent");
            return Ok(());
        }
        Err(err) => {
            return Err(RunError::Internal(format!("inspecting devenv profile '{}': {err}", profile_path.display())));
        }
    };

    if lmeta.file_type().is_symlink() {
        let target = fs::read_link(profile_path).map_err(|err| {
            RunError::Internal(format!("reading devenv profile symlink '{}': {err}", profile_path.display()))
        })?;
        update_framed(hasher, b"state", b"symlink");
        update_framed(hasher, b"target", target.as_os_str().as_encoded_bytes());
        update_framed(hasher, b"lmtime_ns", &mtime_nanos_bytes(&lmeta));
        if let Ok(tmeta) = fs::metadata(profile_path) {
            update_framed(hasher, b"tmtime_ns", &mtime_nanos_bytes(&tmeta));
        }
    } else if lmeta.is_dir() {
        update_framed(hasher, b"state", b"dir");
        update_framed(hasher, b"mtime_ns", &mtime_nanos_bytes(&lmeta));
    } else {
        update_framed(hasher, b"state", b"other");
        update_framed(hasher, b"mtime_ns", &mtime_nanos_bytes(&lmeta));
    }
    Ok(())
}

fn mtime_nanos_bytes(meta: &fs::Metadata) -> [u8; 16] {
    let nanos: u128 = meta
        .modified()
        .ok()
        .and_then(|t: SystemTime| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    nanos.to_le_bytes()
}

fn hash_sorted_lock_dir(hasher: &mut blake3::Hasher, tag: &[u8], lock_dir: &Path) -> Result<usize, RunError> {
    hash_sorted_matching_dir(hasher, tag, lock_dir, "", ".json")
}

fn hash_sorted_matching_dir(
    hasher: &mut blake3::Hasher,
    tag: &[u8],
    dir: &Path,
    prefix: &str,
    suffix: &str,
) -> Result<usize, RunError> {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            update_framed(hasher, tag, b"absent");
            return Ok(0);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
            update_framed(hasher, tag, b"not_a_dir");
            return Ok(0);
        }
        Err(err) => {
            return Err(RunError::Internal(format!("reading watched direnv directory '{}': {err}", dir.display())));
        }
    };

    let mut matched_entries: Vec<(String, PathBuf)> = Vec::new();
    for item in read_dir.take(MAX_LOCK_DIR_ENTRIES) {
        let entry = item.map_err(|err| RunError::Internal(format!("reading entry in '{}': {err}", dir.display())))?;
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if (!prefix.is_empty() && !name_str.starts_with(prefix)) || (!suffix.is_empty() && !name_str.ends_with(suffix))
        {
            continue;
        }
        matched_entries.push((name_str.to_string(), entry.path()));
    }
    matched_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let count = matched_entries.len();
    let count_u64 = u64::try_from(count).unwrap_or(u64::MAX);
    update_framed(hasher, tag, &count_u64.to_le_bytes());

    for (name, path) in matched_entries {
        hash_watched_file(hasher, b"lock_entry", &name, &path)?;
    }

    Ok(count)
}

/// If `project_dir/.git` is a git worktree pointer file (`gitdir: <dir>`), resolve
/// `<gitdir>/commondir` and return the main worktree root directory (parent of `.git`).
fn resolve_git_main_worktree_dir(project_dir: &Path) -> Option<PathBuf> {
    let dot_git = project_dir.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    if !meta.is_file() || meta.len() > MAX_GIT_POINTER_BYTES {
        return None;
    }

    let raw = fs::read_to_string(&dot_git).ok()?;
    let gitdir_line = raw.lines().find_map(|line| line.trim().strip_prefix("gitdir:"))?.trim();
    if gitdir_line.is_empty() || gitdir_line.contains('\0') {
        return None;
    }

    let gitdir_path = {
        let p = PathBuf::from(gitdir_line);
        if p.is_absolute() { p } else { project_dir.join(p) }
    };

    let commondir_file = gitdir_path.join("commondir");
    let cmeta = fs::metadata(&commondir_file).ok()?;
    if !cmeta.is_file() || cmeta.len() > MAX_GIT_POINTER_BYTES {
        return None;
    }
    let common_raw = fs::read_to_string(&commondir_file).ok()?;
    let common_trimmed = common_raw.trim();
    if common_trimmed.is_empty() || common_trimmed.contains('\0') {
        return None;
    }

    let common_git_dir = {
        let p = PathBuf::from(common_trimmed);
        let joined = if p.is_absolute() { p } else { gitdir_path.join(p) };
        canonicalize_best_effort(&joined)
    };

    // Typical non-bare repo: `<main-worktree>/.git` -> parent is `<main-worktree>`.
    if common_git_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        return common_git_dir.parent().map(Path::to_path_buf);
    }
    None
}

fn write_cache_file_atomic(cache_dir: &Path, cache_path: &Path, repo_hash: &str, bytes: &[u8]) -> Result<(), RunError> {
    fs::create_dir_all(cache_dir).map_err(|err| {
        RunError::Internal(format!("creating direnv cache directory '{}': {err}", cache_dir.display()))
    })?;

    let prefix = format!(".{repo_hash}.tmp.");
    let mut tmp = tempfile::Builder::new().prefix(&prefix).tempfile_in(cache_dir).map_err(|err| {
        RunError::Internal(format!("creating temporary direnv cache file in '{}': {err}", cache_dir.display()))
    })?;

    tmp.as_file_mut()
        .write_all(bytes)
        .map_err(|err| RunError::Internal(format!("writing direnv cache file: {err}")))?;

    tmp.persist(cache_path).map_err(|err| {
        RunError::Internal(format!("atomically persisting direnv cache file '{}': {}", cache_path.display(), err.error))
    })?;
    Ok(())
}

fn prune_stale_repo_cache_entries(cache_dir: &Path, repo_hash: &str, ext: &str, keep_filename: &str) {
    let prefix = format!("{repo_hash}-");
    let suffix = format!(".{ext}");
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.take(MAX_PRUNE_SCAN_ENTRIES).flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if name_str == keep_filename {
            continue;
        }
        if name_str.starts_with(&prefix) && name_str.ends_with(&suffix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn derive_sidecar_output_path(sidecar: &ShellSidecar) -> String {
    for entry in &sidecar.path_entries {
        if let Some(s) = entry.to_str()
            && s.starts_with('/')
        {
            if let Some(stripped) = s.strip_suffix("/bin")
                && !stripped.is_empty()
            {
                return stripped.to_string();
            }
            return s.to_string();
        }
    }
    "/mantle/direnv".to_string()
}

fn collect_sidecar_store_paths(sidecar: &ShellSidecar) -> Vec<String> {
    let mut out = Vec::new();
    for entry in &sidecar.path_entries {
        let Some(s) = entry.to_str() else {
            continue;
        };
        if s.starts_with("/nix/store/") || s.starts_with("/mantle/store/") {
            let candidate = s.strip_suffix("/bin").unwrap_or(s);
            if !out.iter().any(|existing| existing == candidate) {
                out.push(candidate.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use pretty_assertions::assert_eq;

    use super::*;

    fn sample_sidecar() -> ShellSidecar {
        ShellSidecar {
            version: 1,
            env: BTreeMap::from([
                ("GREETING".to_string(), "it's a\\b $USER `id` $(uname)\nline2".to_string()),
                ("RUST_LOG".to_string(), "info".to_string()),
            ]),
            path_entries: vec![
                PathBuf::from("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool/bin"),
                PathBuf::from("/opt/it's/bin"),
            ],
            hook: Some("echo 'ready'".to_string()),
        }
    }

    fn sample_host_env() -> HostEnv {
        HostEnv {
            env: BTreeMap::from([
                ("HOME".to_string(), "/home/alice".to_string()),
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ]),
            shell: PathBuf::from("/bin/bash"),
        }
    }

    #[test]
    fn format_parse_and_extension_round_trip() {
        let cases = [
            ("sh", DirenvShellFormat::Sh, "sh"),
            ("posix", DirenvShellFormat::Sh, "sh"),
            ("bash", DirenvShellFormat::Bash, "bash"),
            ("zsh", DirenvShellFormat::Zsh, "zsh"),
            ("fish", DirenvShellFormat::Fish, "fish"),
            ("nu", DirenvShellFormat::Nu, "nu"),
            ("nushell", DirenvShellFormat::Nu, "nu"),
            ("json", DirenvShellFormat::Json, "json"),
            (" FISH ", DirenvShellFormat::Fish, "fish"),
        ];
        for (raw, expected, ext) in cases {
            let parsed: DirenvShellFormat = raw.parse().unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.extension(), ext);
        }
        assert!("powershell".parse::<DirenvShellFormat>().is_err());
    }

    #[test]
    fn warm_cache_hit_is_sub_5ms_and_creates_no_dot_direnv() {
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(project.path().join("flake.lock"), r#"{"version":7}"#).unwrap();

        let cfg = DirenvFastCacheConfig {
            cache_dir: cache.path().to_path_buf(),
            no_cache: false,
        };
        let calls = AtomicUsize::new(0);

        let first = direnv_export_cached(project.path(), DirenvShellFormat::Sh, None, &[], &cfg, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("export FOO='bar'\n".to_string())
        })
        .unwrap();

        assert!(!first.cache_hit);
        assert_eq!(first.output, "export FOO='bar'\n");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(first.cache_path.is_file());
        assert!(first.cache_path.starts_with(cache.path()));
        // Repo stays 100% clean: zero `.direnv/` clutter!
        assert!(!project.path().join(".direnv").exists());

        let second = direnv_export_cached(project.path(), DirenvShellFormat::Sh, None, &[], &cfg, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("export FOO='SHOULD_NOT_BE_CALLED'\n".to_string())
        })
        .unwrap();

        assert!(second.cache_hit);
        assert_eq!(second.output, "export FOO='bar'\n");
        assert_eq!(second.cache_path, first.cache_path);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(second.elapsed_us < 5_000, "warm cache hit took {}us (expected < 5000us)", second.elapsed_us);
        assert!(!project.path().join(".direnv").exists());
    }

    #[test]
    fn edit_to_flake_lock_or_devenv_nix_invalidates_and_prunes_stale_cache() {
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let flake_lock = project.path().join("flake.lock");
        let devenv_nix = project.path().join("devenv.nix");
        fs::write(&flake_lock, r#"{"nodes":{"root":{}},"version":7}"#).unwrap();
        fs::write(&devenv_nix, "{ pkgs, ... }: { packages = [ pkgs.jq ]; }\n").unwrap();

        let cfg = DirenvFastCacheConfig {
            cache_dir: cache.path().to_path_buf(),
            no_cache: false,
        };

        let r1 = direnv_export_cached(project.path(), DirenvShellFormat::Bash, Some("default"), &[], &cfg, || {
            Ok("export V='1'\n".to_string())
        })
        .unwrap();
        assert!(!r1.cache_hit);
        assert!(r1.cache_path.is_file());

        // Edit flake.lock -> instant cache miss + stale file pruned.
        fs::write(&flake_lock, r#"{"nodes":{"root":{"locked":"v2"}},"version":7}"#).unwrap();
        let r2 = direnv_export_cached(project.path(), DirenvShellFormat::Bash, Some("default"), &[], &cfg, || {
            Ok("export V='2'\n".to_string())
        })
        .unwrap();
        assert!(!r2.cache_hit);
        assert_ne!(r2.cache_path, r1.cache_path);
        assert!(!r1.cache_path.exists(), "stale cache file should be pruned");
        assert!(r2.cache_path.is_file());

        // Edit devenv.nix -> instant cache miss + previous file pruned.
        fs::write(&devenv_nix, "{ pkgs, ... }: { packages = [ pkgs.ripgrep ]; }\n").unwrap();
        let r3 = direnv_export_cached(project.path(), DirenvShellFormat::Bash, Some("default"), &[], &cfg, || {
            Ok("export V='3'\n".to_string())
        })
        .unwrap();
        assert!(!r3.cache_hit);
        assert_ne!(r3.cache_path, r2.cache_path);
        assert!(!r2.cache_path.exists(), "previous cache file should be pruned");
        assert!(r3.cache_path.is_file());

        // Only 1 cache file remains for this repo+format.
        let remaining: Vec<_> = fs::read_dir(cache.path()).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(remaining, vec![r3.cache_path]);
    }

    #[test]
    fn no_cache_bypasses_read_and_write() {
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let cfg = DirenvFastCacheConfig {
            cache_dir: cache.path().to_path_buf(),
            no_cache: true,
        };

        let r1 = direnv_export_cached(project.path(), DirenvShellFormat::Sh, None, &[], &cfg, || {
            Ok("export X='1'\n".to_string())
        })
        .unwrap();
        let r2 = direnv_export_cached(project.path(), DirenvShellFormat::Sh, None, &[], &cfg, || {
            Ok("export X='2'\n".to_string())
        })
        .unwrap();
        assert!(!r1.cache_hit);
        assert!(!r2.cache_hit);
        assert_eq!(r2.output, "export X='2'\n");
        assert!(!r1.cache_path.exists());
    }

    #[test]
    fn fingerprint_tracks_git_worktree_inherited_main_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        let worktree = tmp.path().join("linked-wt");
        let main_git = main_repo.join(".git");
        let wt_gitdir = main_git.join("worktrees").join("linked-wt");

        fs::create_dir_all(main_repo.join(".mantle/devshell-lock")).unwrap();
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(&worktree).unwrap();

        fs::write(worktree.join(".git"), format!("gitdir: {}\n", wt_gitdir.display())).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();

        let main_lock = main_repo.join(".mantle/devshell-lock/default.json");
        fs::write(&main_lock, r#"{"schema":"v1","rev":"aaa"}"#).unwrap();

        let fp1 = compute_direnv_input_fingerprint(&worktree, DirenvShellFormat::Sh, None, &[]).unwrap();

        // Modifying inherited main-worktree lock must invalidate linked worktree fingerprint.
        fs::write(&main_lock, r#"{"schema":"v1","rev":"bbb"}"#).unwrap();
        let fp2 = compute_direnv_input_fingerprint(&worktree, DirenvShellFormat::Sh, None, &[]).unwrap();
        assert_ne!(fp1, fp2);

        // Adding a local lock in the worktree also changes the fingerprint.
        fs::create_dir_all(worktree.join(".mantle/devshell-lock")).unwrap();
        fs::write(worktree.join(".mantle/devshell-lock/default.json"), r#"{"schema":"v1","rev":"local"}"#).unwrap();
        let fp3 = compute_direnv_input_fingerprint(&worktree, DirenvShellFormat::Sh, None, &[]).unwrap();
        assert_ne!(fp2, fp3);
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_tracks_devenv_profile_symlink_target() {
        use std::os::unix::fs::symlink;

        let project = tempfile::tempdir().unwrap();
        let devenv_dir = project.path().join(".devenv");
        let target_a = tempfile::tempdir().unwrap();
        let target_b = tempfile::tempdir().unwrap();
        fs::create_dir_all(&devenv_dir).unwrap();

        let profile_link = devenv_dir.join("profile");
        symlink(target_a.path(), &profile_link).unwrap();
        let fp1 = compute_direnv_input_fingerprint(project.path(), DirenvShellFormat::Nu, None, &[]).unwrap();

        fs::remove_file(&profile_link).unwrap();
        symlink(target_b.path(), &profile_link).unwrap();
        let fp2 = compute_direnv_input_fingerprint(project.path(), DirenvShellFormat::Nu, None, &[]).unwrap();
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn render_sidecar_for_shell_supports_sh_nu_json_and_fish() {
        let sidecar = sample_sidecar();
        let host = sample_host_env();

        let sh = render_sidecar_for_shell(&sidecar, &host, DirenvShellFormat::Sh).unwrap();
        assert!(sh.contains("export RUST_LOG='info'\n"));
        assert!(sh.contains("export GREETING='it'\\''s a\\b $USER `id` $(uname)\nline2'\n"));

        let bash = render_sidecar_for_shell(&sidecar, &host, DirenvShellFormat::Bash).unwrap();
        assert_eq!(bash, sh);

        let zsh = render_sidecar_for_shell(&sidecar, &host, DirenvShellFormat::Zsh).unwrap();
        assert_eq!(zsh, sh);

        let nu = render_sidecar_for_shell(&sidecar, &host, DirenvShellFormat::Nu).unwrap();
        assert!(nu.contains("load-env {"));
        assert!(nu.contains("\"RUST_LOG\": \"info\""));

        let json_str = render_sidecar_for_shell(&sidecar, &host, DirenvShellFormat::Json).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["env"]["RUST_LOG"], "info");
        assert_eq!(parsed["store_paths"][0], "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool");

        let fish = render_sidecar_for_shell(&sidecar, &host, DirenvShellFormat::Fish).unwrap();
        assert!(fish.contains("set -gx RUST_LOG 'info'\n"));
        assert!(fish.contains("set -gx GREETING 'it\\'s a\\\\b $USER `id` $(uname)\nline2'\n"));
        assert!(fish.contains(
            "fish_add_path -p -P -m '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool/bin' '/opt/it\\'s/bin'"
        ));
        assert!(fish.contains("set -gx MANTLE_SHELL_HOOK 'echo \\'ready\\''\n"));
    }

    #[test]
    fn native_shell_hooks_render_and_validate_syntax() {
        let bash_hook = render_native_shell_hook(DirenvShellFormat::Bash).unwrap();
        let sh_hook = render_native_shell_hook(DirenvShellFormat::Sh).unwrap();
        assert_eq!(bash_hook, sh_hook);
        assert!(bash_hook.contains("PROMPT_COMMAND"));
        assert!(bash_hook.contains("mantle direnv export --format sh"));

        // Validate bash hook syntax with `bash -n`.
        let status = Command::new("bash")
            .args(["-n", "-c", &bash_hook])
            .status()
            .expect("bash must be available to syntax-check bash hook");
        assert!(status.success(), "bash -n rejected generated bash hook");

        let zsh_hook = render_native_shell_hook(DirenvShellFormat::Zsh).unwrap();
        assert!(zsh_hook.contains("chpwd_functions"));
        assert!(zsh_hook.contains("_mantle_chpwd_hook"));
        assert!(zsh_hook.contains("mantle direnv export --format zsh"));

        let fish_hook = render_native_shell_hook(DirenvShellFormat::Fish).unwrap();
        assert!(fish_hook.contains("function _mantle_pwd_hook --on-variable PWD"));
        assert!(fish_hook.contains("mantle direnv export --format fish"));
        if let Ok(fish_status) = Command::new("fish").args(["-n", "-c", &fish_hook]).status() {
            assert!(fish_status.success(), "fish -n rejected generated fish hook");
        }

        let nu_hook = render_native_shell_hook(DirenvShellFormat::Nu).unwrap();
        assert!(nu_hook.contains("$env.config.hooks.env_change.PWD"));
        assert!(nu_hook.contains("mantle direnv export --format json"));
        assert!(nu_hook.contains("load-env"));
        assert!(nu_hook.contains("_MANTLE_DIRENV_PREV_ENV"));
        if let Ok(nu_status) = Command::new("nu").args(["-c", &nu_hook]).status() {
            assert!(nu_status.success(), "nu rejected generated nushell hook");
        }

        // JSON format has no interactive shell hook.
        assert!(render_native_shell_hook(DirenvShellFormat::Json).is_err());
    }

    #[test]
    fn fingerprint_invalidates_on_flake_profile_rc_and_devenv_gc_artifacts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();

        let base = compute_direnv_input_fingerprint(dir, DirenvShellFormat::Sh, None, &[]).unwrap();

        fs::create_dir_all(dir.join(".direnv")).unwrap();
        let rc_path = dir.join(".direnv/flake-profile-abc123.rc");
        fs::write(&rc_path, "export FOO=1\n").unwrap();
        let after_rc = compute_direnv_input_fingerprint(dir, DirenvShellFormat::Sh, None, &[]).unwrap();
        assert_ne!(base, after_rc);

        fs::write(&rc_path, "export FOO=2\n").unwrap();
        let after_rc_edit = compute_direnv_input_fingerprint(dir, DirenvShellFormat::Sh, None, &[]).unwrap();
        assert_ne!(after_rc, after_rc_edit);

        fs::create_dir_all(dir.join(".devenv/gc")).unwrap();
        let gc_shell = dir.join(".devenv/gc/shell");
        fs::write(&gc_shell, "export DEVENV_SHELL=v1\n").unwrap();
        let after_gc_shell = compute_direnv_input_fingerprint(dir, DirenvShellFormat::Sh, None, &[]).unwrap();
        assert_ne!(after_rc_edit, after_gc_shell);

        let task_cfg = dir.join(".devenv/gc/task-config-abc123.json");
        fs::write(&task_cfg, r#"{"tasks":{}}"#).unwrap();
        let after_task_cfg = compute_direnv_input_fingerprint(dir, DirenvShellFormat::Sh, None, &[]).unwrap();
        assert_ne!(after_gc_shell, after_task_cfg);

        fs::write(&task_cfg, r#"{"tasks":{"test":{"exec":"cargo test"}}}"#).unwrap();
        let after_task_cfg_edit = compute_direnv_input_fingerprint(dir, DirenvShellFormat::Sh, None, &[]).unwrap();
        assert_ne!(after_task_cfg, after_task_cfg_edit);
    }

    #[test]
    fn native_mantle_devshell_cold_warm_cache_invalidation_and_formats() {
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let manifest_path = project.path().join(MANTLE_DEVSHELL_FILENAME);
        fs::write(
            &manifest_path,
            r#"let pkg_root = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep" in
{
  schema = "mantle.devshell.v1",
  name = "zero-nix-demo",
  packages = [
    pkg_root,
    "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-nushell",
  ],
  env = {
    RUST_LOG = "debug",
    PROJECT_MODE = "zero-nix",
  },
  path_prepend = ["/opt/custom/bin"],
  unset = ["LEGACY_NIX_FLAG"],
}
"#,
        )
        .unwrap();

        let cfg = DirenvFastCacheConfig {
            cache_dir: cache.path().to_path_buf(),
            no_cache: false,
        };
        let host = sample_host_env();

        let cold = direnv_export_cached(project.path(), DirenvShellFormat::Json, None, &[], &cfg, || {
            try_export_native_mantle_devshell(project.path(), &host, DirenvShellFormat::Json)?
                .ok_or_else(|| RunError::Internal("missing mantle-devshell.ncl".into()))
        })
        .unwrap();
        assert!(!cold.cache_hit);

        let parsed: serde_json::Value = serde_json::from_str(&cold.output).unwrap();
        assert_eq!(parsed["schema"], "mantle.dev-env.v1");
        assert_eq!(parsed["devshell_name"], "zero-nix-demo");
        assert_eq!(parsed["env"]["RUST_LOG"], "debug");
        assert_eq!(parsed["env"]["PROJECT_MODE"], "zero-nix");
        assert_eq!(parsed["env"]["MANTLE_DEVSHELL_NAME"], "zero-nix-demo");
        assert_eq!(parsed["env"]["IN_MANTLE_SHELL"], "1");
        assert_eq!(parsed["unset"], serde_json::json!(["LEGACY_NIX_FLAG"]));
        assert_eq!(parsed["path_entries"][0], "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep/bin");
        assert_eq!(parsed["path_entries"][1], "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-nushell/bin");
        assert_eq!(parsed["path_entries"][2], "/opt/custom/bin");
        assert_eq!(
            parsed["store_paths"],
            serde_json::json!([
                "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep",
                "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-nushell"
            ])
        );

        let warm = direnv_export_cached(project.path(), DirenvShellFormat::Json, None, &[], &cfg, || {
            Err(RunError::Internal("warm cache hit must not re-evaluate".into()))
        })
        .unwrap();
        assert!(warm.cache_hit);
        assert_eq!(warm.output, cold.output);
        assert!(
            warm.elapsed_us < 5_000,
            "warm mantle-devshell.ncl cache hit took {}us (expected < 5000us)",
            warm.elapsed_us
        );

        // Editing mantle-devshell.ncl immediately invalidates cache and prunes stale file.
        fs::write(
            &manifest_path,
            r#"{
  schema = "mantle.devshell.v1",
  name = "zero-nix-demo-v2",
  packages = ["/mantle/store/cccccccccccccccccccccccccccccccc-fd"],
  env = { RUST_LOG = "trace" },
  path_prepend = [],
  unset = ["LEGACY_NIX_FLAG"],
}
"#,
        )
        .unwrap();
        let after_edit = direnv_export_cached(project.path(), DirenvShellFormat::Json, None, &[], &cfg, || {
            try_export_native_mantle_devshell(project.path(), &host, DirenvShellFormat::Json)?
                .ok_or_else(|| RunError::Internal("missing mantle-devshell.ncl".into()))
        })
        .unwrap();
        assert!(!after_edit.cache_hit);
        assert_ne!(after_edit.cache_path, cold.cache_path);
        assert!(!cold.cache_path.exists());
        let parsed_v2: serde_json::Value = serde_json::from_str(&after_edit.output).unwrap();
        assert_eq!(parsed_v2["devshell_name"], "zero-nix-demo-v2");
        assert_eq!(parsed_v2["env"]["RUST_LOG"], "trace");

        // Verify shell formats emit unset commands cleanly.
        let sh_out = try_export_native_mantle_devshell(project.path(), &host, DirenvShellFormat::Sh).unwrap().unwrap();
        assert!(sh_out.contains("unset LEGACY_NIX_FLAG\n"));
        let fish_out =
            try_export_native_mantle_devshell(project.path(), &host, DirenvShellFormat::Fish).unwrap().unwrap();
        assert!(fish_out.contains("set -e LEGACY_NIX_FLAG\n"));
        let nu_out = try_export_native_mantle_devshell(project.path(), &host, DirenvShellFormat::Nu).unwrap().unwrap();
        assert!(nu_out.contains("hide-env LEGACY_NIX_FLAG"));
    }

    #[test]
    fn mantle_devshell_rejects_traversal_non_store_packages_forbidden_env_and_secrets() {
        let base = || MantleDevshellSpec {
            schema: MANTLE_DEVSHELL_SCHEMA.to_string(),
            name: "valid-dev".to_string(),
            packages: vec!["/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool".to_string()],
            env: BTreeMap::from([("RUST_LOG".to_string(), "info".to_string())]),
            path_prepend: vec!["/run/current-system/sw/bin".to_string()],
            unset: vec!["OLD_FLAG".to_string()],
        };
        validate_mantle_devshell_spec(&base()).expect("valid spec must pass");

        // 1. Non-store package paths and traversal rejected.
        for bad_pkg in [
            "/usr/bin/env",
            "/opt/tools/bin",
            "/mantle/store/../etc/passwd",
            "/nix/store/abc/../../escape",
            "/nix/store/",
            "/mantle/store/bad\0pkg",
            "/mantle/store/bad\npkg",
        ] {
            let mut spec = base();
            spec.packages = vec![bad_pkg.to_string()];
            assert!(validate_mantle_devshell_spec(&spec).is_err(), "must reject package path {bad_pkg:?}");
        }

        // 2. Traversal / control chars / relative paths in path_prepend rejected.
        for bad_dir in ["relative/bin", "/usr/../bin", "/tmp/a\x07b", "/tmp/a:b", "/tmp/a\0b"] {
            let mut spec = base();
            spec.path_prepend = vec![bad_dir.to_string()];
            assert!(validate_mantle_devshell_spec(&spec).is_err(), "must reject path_prepend {bad_dir:?}");
        }

        // 3. Forbidden loader / shell / vault env vars rejected.
        for bad_var in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "IFS",
            "BASH_ENV",
            "ENV",
            "PROMPT_COMMAND",
            "CREDENTIALS_DIRECTORY",
            "ASPEN_VAULT_IROH_ADDR",
            "ASPEN_VAULT_IROH_KEY_FILE",
            "PATH",
        ] {
            let mut spec = base();
            spec.env.insert(bad_var.to_string(), "value".to_string());
            assert!(validate_mantle_devshell_spec(&spec).is_err(), "must reject forbidden env var {bad_var:?}");
        }

        // 4. Secret markers in env values rejected.
        for secret_val in [
            "sk-live-1234567890",
            "sk-proj-abcdef",
            "sk-ant-api03-xyz",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "ghp_0123456789abcdef",
            "github_pat_0123456789",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            let mut spec = base();
            spec.env.insert("API_TOKEN".to_string(), secret_val.to_string());
            assert!(validate_mantle_devshell_spec(&spec).is_err(), "must reject secret marker {secret_val:?}");
        }

        // 5. Control chars / NUL in env values and conflicting unset rejected.
        let mut ctrl = base();
        ctrl.env.insert("GREETING".to_string(), "hello\nworld".to_string());
        assert!(validate_mantle_devshell_spec(&ctrl).is_err());

        let mut conflict = base();
        conflict.unset.push("RUST_LOG".to_string());
        assert!(validate_mantle_devshell_spec(&conflict).is_err());

        let mut unset_path = base();
        unset_path.unset.push("PATH".to_string());
        assert!(validate_mantle_devshell_spec(&unset_path).is_err());
    }

    #[test]
    fn repo_root_mantle_devshell_ncl_evaluates_and_validates() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let spec = load_mantle_devshell_from_dir(repo_root)
            .expect("repo root mantle-devshell.ncl must evaluate cleanly")
            .expect("repo root mantle-devshell.ncl must exist");
        assert_eq!(spec.schema, MANTLE_DEVSHELL_SCHEMA);
        assert_eq!(spec.name, "mantle-dev");
        let rendered = render_mantle_devshell_for_shell(&spec, &sample_host_env(), DirenvShellFormat::Json)
            .expect("render repo root devshell");
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["devshell_name"], "mantle-dev");
        assert_eq!(parsed["env"]["CARGO_INCREMENTAL"], "0");
    }

    #[test]
    fn native_hook_nu_handles_unset_payload_and_restores_on_exit() {
        let nu_hook = render_native_shell_hook(DirenvShellFormat::Nu).unwrap();
        assert!(nu_hook.contains("$payload.unset?"));
        assert!(nu_hook.contains("hide-env --ignore-errors"));
        assert!(nu_hook.contains("tracked_keys"));
    }

    #[test]
    fn fingerprint_invalidates_on_transitive_devshell_ncl_import_edit() {
        let project = tempfile::tempdir().unwrap();
        let sub = project.path().join("nixless");
        fs::create_dir_all(&sub).unwrap();
        let leaf = sub.join("leaf.ncl");
        let mid = project.path().join("shared.ncl");
        let root = project.path().join(MANTLE_DEVSHELL_FILENAME);

        fs::write(&leaf, r#"{ RUST_LOG = "info" }"#).unwrap();
        fs::write(&mid, r#"let leaf = import "./nixless/leaf.ncl" in leaf"#).unwrap();
        fs::write(
            &root,
            r#"let shared = import "./shared.ncl" in
{
  schema = "mantle.devshell.v1",
  name = "imported-demo",
  env = shared,
}
"#,
        )
        .unwrap();

        let fp1 = compute_direnv_input_fingerprint(project.path(), DirenvShellFormat::Json, None, &[]).unwrap();
        fs::write(&leaf, r#"{ RUST_LOG = "debug" }"#).unwrap();
        let fp2 = compute_direnv_input_fingerprint(project.path(), DirenvShellFormat::Json, None, &[]).unwrap();
        assert_ne!(fp1, fp2, "LOW-1: editing a transitively imported .ncl file must invalidate cache fingerprint");
    }

    #[cfg(unix)]
    #[test]
    fn devshell_manifest_rejects_symlink_and_fifo_without_blocking() {
        use std::os::unix::fs::symlink;

        // 1. Symlink rejected fail-closed (`O_NOFOLLOW`).
        let sym_dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("outside.ncl");
        fs::write(&target, r#"{ schema = "mantle.devshell.v1", name = "escape" }"#).unwrap();
        symlink(&target, sym_dir.path().join(MANTLE_DEVSHELL_FILENAME)).unwrap();
        assert!(
            load_mantle_devshell_from_dir(sym_dir.path()).is_err(),
            "LOW-1: symlinked mantle-devshell.ncl must fail closed with O_NOFOLLOW"
        );

        // 2. FIFO rejected immediately without hanging (`O_NONBLOCK` + `!meta.is_file()`).
        let fifo_dir = tempfile::tempdir().unwrap();
        let fifo_path = fifo_dir.path().join(MANTLE_DEVSHELL_FILENAME);
        let mkfifo_status = Command::new("mkfifo").arg(&fifo_path).status().expect("mkfifo");
        assert!(mkfifo_status.success(), "mkfifo failed");
        let started = Instant::now();
        assert!(
            load_mantle_devshell_from_dir(fifo_dir.path()).is_err(),
            "LOW-1: FIFO at mantle-devshell.ncl must fail closed without blocking"
        );
        assert!(
            compute_direnv_input_fingerprint(fifo_dir.path(), DirenvShellFormat::Json, None, &[]).is_ok(),
            "LOW-1: fingerprinting a FIFO must never block"
        );
        assert!(started.elapsed().as_millis() < 500, "FIFO check took too long");
    }
}
