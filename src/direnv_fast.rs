//! Sub-5ms native Rust `mantle direnv export` fast-path cache and direct
//! zero-direnv shell auto-activation hooks (`nu`, `zsh`, `fish`, `bash`, `sh`).
//!
//! Keeps project repositories 100% clean (zero `.direnv/` clutter) by storing
//! content-addressed shell exports under `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/direnv`
//! keyed by an in-process BLAKE3 fingerprint over all watched devShell inputs.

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

const WATCHED_INPUT_FILES: &[&str] = &[
    "crunch.ncl",
    "crunch.lock",
    "mantle-project.ncl",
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
        write!(
            f,
            "unsupported direnv shell format '{}': expected one of sh, bash, zsh, fish, nu, json",
            self.raw
        )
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

    for rel in WATCHED_INPUT_FILES {
        hash_watched_file(&mut hasher, b"watched_file", rel, &project_dir.join(rel))?;
    }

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

    let local_lock_count = hash_sorted_lock_dir(
        &mut hasher,
        b"local_devshell_lock",
        &project_dir.join(DEVSHELL_LOCK_REL_DIR),
    )?;

    // Inspect linked git worktree `.git` pointer (`gitdir:` -> `commondir`) so worktrees
    // automatically pick up and invalidate against inherited main-worktree locks when no
    // local lock exists.
    let main_worktree = resolve_git_main_worktree_dir(project_dir);
    if let Some(main_root) = main_worktree.as_deref()
        && canonicalize_best_effort(main_root) != canonical_dir
    {
        update_framed(&mut hasher, b"git_main_worktree", main_root.as_os_str().as_encoded_bytes());
        if local_lock_count == 0 {
            let _ = hash_sorted_lock_dir(
                &mut hasher,
                b"inherited_devshell_lock",
                &main_root.join(DEVSHELL_LOCK_REL_DIR),
            )?;
        }
        for rel in INHERITED_LOCK_FILES {
            if !project_dir.join(rel).exists() {
                hash_watched_file(&mut hasher, b"inherited_lock_file", rel, &main_root.join(rel))?;
            }
        }
    } else {
        update_framed(&mut hasher, b"git_main_worktree", b"");
    }

    let hex = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(hex.len(), FULL_BLAKE3_HEX_LEN);
    Ok(hex)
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
        return Err(RunError::Internal(format!(
            "unsupported ShellSidecar version {} (expected 1)",
            sidecar.version
        )));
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
            .map_err(|err| RunError::Internal(format!("rendering nu direnv export: {err}"))) ,
        DirenvShellFormat::Json => render_print_env(&plan, PrintEnvFormat::Json, &store_paths)
            .map_err(|err| RunError::Internal(format!("rendering json direnv export: {err}"))),
        DirenvShellFormat::Fish => render_fish_export(&plan),
    }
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
            return Err(RunError::Internal(format!(
                "invalid environment variable name '{key}' for fish export"
            )));
        }
        if value.contains('\0') {
            return Err(RunError::Internal(format!(
                "environment variable '{key}' value contains NUL byte"
            )));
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
                return Err(RunError::Internal(format!(
                    "non-UTF-8 PATH entry '{}' for fish export",
                    entry.display()
                )));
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
          (($after | path join "crunch.ncl") | path exists)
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
            let prev_env = (
              $env_map
              | columns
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
  [ -f "$PWD/crunch.ncl" ] \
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
    unset _MANTLE_DIRENV_ACTIVE_DIR IN_MANTLE_SHELL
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
    end

    if test -f "$PWD/crunch.ncl" -o -f "$PWD/mantle-project.ncl" -o -d "$PWD/.mantle/devshell-lock" -o -f "$PWD/flake.lock" -o -f "$PWD/devenv.nix" -o -e "$PWD/.devenv/profile"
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
  [ -f "$PWD/crunch.ncl" ] \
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
    unset _MANTLE_DIRENV_ACTIVE_DIR IN_MANTLE_SHELL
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

fn hash_watched_file(
    hasher: &mut blake3::Hasher,
    tag: &[u8],
    rel_label: &str,
    path: &Path,
) -> Result<(), RunError> {
    update_framed(hasher, tag, rel_label.as_bytes());
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            update_framed(hasher, b"state", b"absent");
            return Ok(());
        }
        Err(err) => {
            return Err(RunError::Internal(format!(
                "inspecting watched direnv input '{}': {err}",
                path.display()
            )));
        }
    };

    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).map_err(|err| {
            RunError::Internal(format!("reading symlink target '{}': {err}", path.display()))
        })?;
        update_framed(hasher, b"state", b"symlink");
        update_framed(hasher, b"target", target.as_os_str().as_encoded_bytes());
        // If the symlink resolves to a regular file, hash its contents as well.
        if let Ok(resolved_meta) = fs::metadata(path)
            && resolved_meta.is_file()
        {
            hash_regular_file_contents(hasher, path, resolved_meta.len())?;
        }
        return Ok(());
    }

    if meta.is_file() {
        update_framed(hasher, b"state", b"file");
        hash_regular_file_contents(hasher, path, meta.len())?;
    } else if meta.is_dir() {
        update_framed(hasher, b"state", b"dir");
    } else {
        update_framed(hasher, b"state", b"other");
    }
    Ok(())
}

fn hash_regular_file_contents(hasher: &mut blake3::Hasher, path: &Path, size_bytes: u64) -> Result<(), RunError> {
    if size_bytes > MAX_WATCHED_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "watched direnv input '{}' ({size_bytes} bytes) exceeds limit of {MAX_WATCHED_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let mut file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("opening watched direnv input '{}': {err}", path.display())))?;
    hasher.update(b"content");
    hasher.update(&[HASH_FIELD_SEP]);
    hasher.update(&size_bytes.to_le_bytes());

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

fn hash_devenv_profile(hasher: &mut blake3::Hasher, profile_path: &Path) -> Result<(), RunError> {
    update_framed(hasher, b"devenv_profile", DEVENV_PROFILE_REL_PATH.as_bytes());
    let lmeta = match fs::symlink_metadata(profile_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            update_framed(hasher, b"state", b"absent");
            return Ok(());
        }
        Err(err) => {
            return Err(RunError::Internal(format!(
                "inspecting devenv profile '{}': {err}",
                profile_path.display()
            )));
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
            return Err(RunError::Internal(format!(
                "reading watched direnv directory '{}': {err}",
                dir.display()
            )));
        }
    };

    let mut matched_entries: Vec<(String, PathBuf)> = Vec::new();
    for item in read_dir.take(MAX_LOCK_DIR_ENTRIES) {
        let entry = item.map_err(|err| {
            RunError::Internal(format!("reading entry in '{}': {err}", dir.display()))
        })?;
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if (!prefix.is_empty() && !name_str.starts_with(prefix))
            || (!suffix.is_empty() && !name_str.ends_with(suffix))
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
    let gitdir_line = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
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

fn write_cache_file_atomic(
    cache_dir: &Path,
    cache_path: &Path,
    repo_hash: &str,
    bytes: &[u8],
) -> Result<(), RunError> {
    fs::create_dir_all(cache_dir).map_err(|err| {
        RunError::Internal(format!(
            "creating direnv cache directory '{}': {err}",
            cache_dir.display()
        ))
    })?;

    let prefix = format!(".{repo_hash}.tmp.");
    let mut tmp = tempfile::Builder::new()
        .prefix(&prefix)
        .tempfile_in(cache_dir)
        .map_err(|err| {
            RunError::Internal(format!(
                "creating temporary direnv cache file in '{}': {err}",
                cache_dir.display()
            ))
        })?;

    tmp.as_file_mut()
        .write_all(bytes)
        .map_err(|err| RunError::Internal(format!("writing direnv cache file: {err}")))?;

    tmp.persist(cache_path).map_err(|err| {
        RunError::Internal(format!(
            "atomically persisting direnv cache file '{}': {}",
            cache_path.display(),
            err.error
        ))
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
        assert!(
            second.elapsed_us < 5_000,
            "warm cache hit took {}us (expected < 5000us)",
            second.elapsed_us
        );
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
        assert_eq!(
            parsed["store_paths"][0],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool"
        );

        let fish = render_sidecar_for_shell(&sidecar, &host, DirenvShellFormat::Fish).unwrap();
        assert!(fish.contains("set -gx RUST_LOG 'info'\n"));
        assert!(fish.contains("set -gx GREETING 'it\\'s a\\\\b $USER `id` $(uname)\nline2'\n"));
        assert!(fish.contains("fish_add_path -p -P -m '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool/bin' '/opt/it\\'s/bin'"));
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
}
