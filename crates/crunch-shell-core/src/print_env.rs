use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;
use core::fmt::Write as _;
use core::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

use crate::ActivationPlan;
use crate::ShellError;
use crate::plan::validate_env_var_name;

pub const PRINT_ENV_JSON_SCHEMA: &str = "mantle.dev-env.v1";

const DIRENV_STDLIB: &str = r#"# shellcheck shell=bash
# Mantle direnv stdlib (transparent use_mantle, use_flake, and use_devenv)
# Install: mantle shell --direnv-install
#   (writes ~/.config/direnv/lib/zz-mantle-direnv.sh)
# Usage in .envrc (zero edits required for existing flake / devenv repos):
#   use mantle [name] [flags...]
#   use flake [.#name]
#   use devenv

_mantle_log_error() {
  if command -v log_error >/dev/null 2>&1; then
    log_error "$*"
  else
    printf '%s\n' "$*" >&2
  fi
}

_mantle_find_bin() {
  if [ -n "${MANTLE_BIN:-}" ] && [ -x "${MANTLE_BIN}" ]; then
    printf '%s\n' "${MANTLE_BIN}"
    return 0
  fi
  if [ -n "${HOME:-}" ] && [ -x "${HOME}/.local/bin/mantle" ]; then
    printf '%s\n' "${HOME}/.local/bin/mantle"
    return 0
  fi
  command -v mantle 2>/dev/null
}

_mantle_has_live_nix_daemon() {
  local sock="${MANTLE_NIX_DAEMON_SOCKET:-/nix/var/nix/daemon-socket/socket}"
  local nix_bin
  nix_bin="$(command -v nix 2>/dev/null)" || return 1
  if [ -f "$nix_bin" ] && head -n 4 "$nix_bin" 2>/dev/null | grep -Fq 'mantle-compat-shim-v1'; then
    return 1
  fi
  if [ -r /proc/net/unix ]; then
    grep -Fq "$sock" /proc/net/unix 2>/dev/null
    return $?
  fi
  [ -S "$sock" ]
}

_mantle_extract_flake_shell_name() {
  local expr="${1:-}"
  case "$expr" in
    "" | -*)
      printf '%s\n' "default"
      return 0
      ;;
  esac
  case "$expr" in
    *#*)
      local frag="${expr#*#}"
      frag="${frag##*.}"
      if [ -n "$frag" ]; then
        printf '%s\n' "$frag"
        return 0
      fi
      ;;
  esac
  printf '%s\n' "default"
}

_mantle_hash_inputs() {
  local hasher=""
  if command -v b3sum >/dev/null 2>&1; then
    hasher="b3sum"
  elif command -v sha256sum >/dev/null 2>&1; then
    hasher="sha256sum"
  else
    return 1
  fi

  local hash_line
  hash_line="$({
    printf 'v1\npwd=%s\n' "$PWD"
    if [ -d /nix/store ]; then
      printf 'nix_store=1\n'
    else
      printf 'nix_store=0\n'
    fi
    local item
    for item in "$@"; do
      printf 'arg=%s\n' "$item"
    done
    local watched
    for watched in \
      crunch.ncl \
      crunch.lock \
      mantle-project.ncl \
      flake.lock \
      flake.nix \
      devenv.yaml \
      devenv.lock \
      devenv.nix \
      .devenv/shell-env.json \
      .devenv/print-dev-env.sh \
      .devenv/gc/shell \
      .devenv/gc/task-config-* \
      .direnv/flake-profile-*.rc \
      .mantle/devshell-lock/*.json; do
      if [ -L "$watched" ]; then
        printf 'link=%s->%s\n' "$watched" "$(readlink "$watched")"
      fi
      if [ -f "$watched" ]; then
        printf 'file=%s\n' "$watched"
        cat "$watched"
        printf '\n--mantle-eof--\n'
      fi
    done
    if [ -L .devenv/profile ]; then
      printf 'devenv-profile-link=%s\n' "$(readlink .devenv/profile)"
    elif [ -d .devenv/profile ]; then
      printf 'devenv-profile-dir=1\n'
    fi
  } | "$hasher")" || return 1

  printf '%s\n' "${hash_line%% *}"
}

_mantle_run_direnv_export() {
  local mantle_bin="$1"
  shift

  if [ -d /nix/store ]; then
    if [ -n "${MANTLE_DIRENV_NO_CACHE:-}" ]; then
      "$mantle_bin" --nix-compat direnv export --format sh --no-cache "$@"
    else
      "$mantle_bin" --nix-compat direnv export --format sh "$@"
    fi
  else
    if [ -n "${MANTLE_DIRENV_NO_CACHE:-}" ]; then
      "$mantle_bin" direnv export --format sh --no-cache "$@"
    else
      "$mantle_bin" direnv export --format sh "$@"
    fi
  fi
}

_mantle_run_print_env() {
  local mantle_bin="$1"
  local profile="$2"
  local use_profile="$3"
  shift 3

  if [ -d /nix/store ]; then
    if [ "$use_profile" = "1" ]; then
      "$mantle_bin" --nix-compat shell --print-env sh --profile "$profile" "$@"
    else
      "$mantle_bin" --nix-compat shell --print-env sh "$@"
    fi
  else
    if [ "$use_profile" = "1" ]; then
      "$mantle_bin" shell --print-env sh --profile "$profile" "$@"
    else
      "$mantle_bin" shell --print-env sh "$@"
    fi
  fi
}

use_mantle() {
  local mantle_bin
  if ! mantle_bin="$(_mantle_find_bin)" || [ -z "$mantle_bin" ]; then
    _mantle_log_error "use_mantle: 'mantle' binary not found in ~/.local/bin or PATH"
    return 1
  fi

  if command -v watch_file >/dev/null 2>&1; then
    watch_file crunch.ncl
    watch_file crunch.lock
    watch_file flake.lock
    watch_file devenv.yaml
    watch_file devenv.lock
    watch_file devenv.nix
    if [ -f mantle-project.ncl ]; then
      watch_file mantle-project.ncl
    fi
    if [ -f flake.nix ]; then
      watch_file flake.nix
    fi
    if [ -e .devenv/profile ]; then
      watch_file .devenv/profile
    fi
    if [ -e .devenv/gc/shell ]; then
      watch_file .devenv/gc/shell
    fi
    local extra_watched
    for extra_watched in .mantle/devshell-lock/*.json .direnv/flake-profile-*.rc .devenv/gc/task-config-*; do
      if [ -e "$extra_watched" ]; then
        watch_file "$extra_watched"
      fi
    done
  fi

  local arg
  local has_explicit_profile=0
  local has_explicit_from=0
  local can_use_fast_export=1
  for arg in "$@"; do
    case "$arg" in
      --profile | --profile=*)
        has_explicit_profile=1
        can_use_fast_export=0
        ;;
      --from-flake-lock | --from-flake-lock=* | --from-devenv | --from-devenv=*)
        has_explicit_from=1
        ;;
      --from-nix-dev-env | --from-nix-dev-env=* | --from-foreign-drv | --from-foreign-drv=*)
        has_explicit_from=1
        can_use_fast_export=0
        ;;
      -i | --ignore-environment | -k | --keep | --keep=* | --with | --with=* | --no-hook | --strict-hooks | --write-flake-lock | --write-flake-lock=* | --emit-crunch-ncl | -p | --packages | --packages=*)
        can_use_fast_export=0
        ;;
    esac
  done

  # Sub-5ms native Rust fast path: XDG content-addressed cache with zero `.direnv/` clutter.
  # Automatically falls back to `_mantle_run_print_env` for older `mantle` binaries or legacy flags.
  if [ "$can_use_fast_export" = "1" ]; then
    local fast_env=""
    if fast_env="$(_mantle_run_direnv_export "$mantle_bin" "$@" 2>/dev/null)" && [ -n "$fast_env" ]; then
      eval "$fast_env"
      return 0
    fi
  fi

  local profile_dir="${PWD}/.direnv"
  local profile="${profile_dir}/mantle-profile"
  mkdir -p "$profile_dir"

  local use_profile=0
  if [ "$has_explicit_profile" = "0" ] && [ "$has_explicit_from" = "0" ]; then
    if [ -f crunch.ncl ] || [ -f mantle-project.ncl ]; then
      if [ -d /mantle/store ] || [ -d /nix/store ] || [ -d "${CRUNCH_STATE_DIR:-${XDG_STATE_HOME:-${HOME:-}/.local/state}/crunch}" ]; then
        use_profile=1
      fi
    fi
  fi

  local cache_hash=""
  local cache_file=""
  if [ -z "${MANTLE_DIRENV_NO_CACHE:-}" ]; then
    if cache_hash="$(_mantle_hash_inputs "$mantle_bin" "$use_profile" "$@")" && [ -n "$cache_hash" ]; then
      cache_file="${profile_dir}/mantle-cache-${cache_hash}.sh"
      if [ -f "$cache_file" ]; then
        # shellcheck source=/dev/null
        . "$cache_file"
        return 0
      fi
    fi
  fi

  local mantle_env
  mantle_env="$(_mantle_run_print_env "$mantle_bin" "$profile" "$use_profile" "$@")" || return $?

  if [ -n "$cache_file" ]; then
    local tmp_cache="${cache_file}.tmp.$$"
    if printf '%s\n' "$mantle_env" > "$tmp_cache"; then
      mv -f "$tmp_cache" "$cache_file"
      local old_cache
      for old_cache in "${profile_dir}"/mantle-cache-*.sh; do
        if [ -f "$old_cache" ] && [ "$old_cache" != "$cache_file" ]; then
          rm -f "$old_cache"
        fi
      done
    else
      rm -f "$tmp_cache"
    fi
  fi

  eval "$mantle_env"
}

# Preserve any prior `use_flake` (e.g. from hm-nix-direnv.sh) once without double-wrapping.
if [ -z "${_MANTLE_DIRENV_USE_FLAKE_WRAPPED:-}" ]; then
  if declare -F use_flake >/dev/null 2>&1 && ! declare -F _mantle_orig_use_flake >/dev/null 2>&1; then
    _mantle_orig_fn_def="$(declare -f use_flake)"
    eval "_mantle_orig_use_flake${_mantle_orig_fn_def#use_flake}"
    unset _mantle_orig_fn_def
  fi
  _MANTLE_DIRENV_USE_FLAKE_WRAPPED=1
fi

use_flake() {
  local shell_name
  shell_name="$(_mantle_extract_flake_shell_name "${1:-}")"

  local prefer_mantle=0
  if [ "${MANTLE_DIRENV_PREFER:-0}" = "1" ] || ! _mantle_has_live_nix_daemon; then
    prefer_mantle=1
  fi

  if [ "$prefer_mantle" = "0" ] && declare -F _mantle_orig_use_flake >/dev/null 2>&1; then
    _mantle_orig_use_flake "$@"
    return $?
  fi

  if command -v watch_file >/dev/null 2>&1; then
    watch_file flake.lock
    if [ -f flake.nix ]; then
      watch_file flake.nix
    fi
    watch_file ".mantle/devshell-lock/${shell_name}.json"
    if [ -e .devenv/gc/shell ]; then
      watch_file .devenv/gc/shell
    fi
    local flake_extra
    for flake_extra in .direnv/flake-profile-*.rc .devenv/gc/task-config-*; do
      if [ -e "$flake_extra" ]; then
        watch_file "$flake_extra"
      fi
    done
  fi

  if [ -f ".mantle/devshell-lock/${shell_name}.json" ]; then
    use_mantle --from-flake-lock ".mantle/devshell-lock/${shell_name}.json"
    return $?
  fi
  if [ -f crunch.ncl ] || [ -f mantle-project.ncl ]; then
    if [ "$shell_name" = "default" ]; then
      use_mantle
    else
      use_mantle "$shell_name"
    fi
    return $?
  fi
  if [ -f ".mantle/devshell-lock/devenv.json" ] || [ -d .devenv/profile ] || [ -f .devenv/print-dev-env.sh ] || [ -e .devenv/gc/shell ]; then
    use_mantle --from-devenv .
    return $?
  fi
  if [ -f .git ] || [ -f flake.lock ] || [ -f flake.nix ]; then
    if [ "$shell_name" = "default" ]; then
      if use_mantle; then
        return 0
      fi
    else
      if use_mantle "$shell_name"; then
        return 0
      fi
    fi
  fi
  if _mantle_has_live_nix_daemon && declare -F _mantle_orig_use_flake >/dev/null 2>&1; then
    _mantle_orig_use_flake "$@"
    return $?
  fi

  _mantle_log_error "use_flake: Nix daemon unavailable and no .mantle/devshell-lock/${shell_name}.json, crunch.ncl, or .devenv/profile found"
  return 1
}

# Preserve any prior `use_devenv` once without double-wrapping.
if [ -z "${_MANTLE_DIRENV_USE_DEVENV_WRAPPED:-}" ]; then
  if declare -F use_devenv >/dev/null 2>&1 && ! declare -F _mantle_orig_use_devenv >/dev/null 2>&1; then
    _mantle_orig_fn_def="$(declare -f use_devenv)"
    eval "_mantle_orig_use_devenv${_mantle_orig_fn_def#use_devenv}"
    unset _mantle_orig_fn_def
  fi
  _MANTLE_DIRENV_USE_DEVENV_WRAPPED=1
fi

use_devenv() {
  if command -v watch_file >/dev/null 2>&1; then
    watch_file devenv.nix
    watch_file devenv.yaml
    watch_file devenv.lock
    watch_file .mantle/devshell-lock/devenv.json
    if [ -e .devenv/profile ]; then
      watch_file .devenv/profile
    fi
    if [ -e .devenv/gc/shell ]; then
      watch_file .devenv/gc/shell
    fi
    local devenv_task_cfg
    for devenv_task_cfg in .devenv/gc/task-config-*; do
      if [ -e "$devenv_task_cfg" ]; then
        watch_file "$devenv_task_cfg"
      fi
    done
  fi

  if [ -f .mantle/devshell-lock/devenv.json ]; then
    use_mantle --from-devenv .
    return $?
  fi
  if [ -d .devenv/profile ] || [ -f .devenv/print-dev-env.sh ] || [ -e .devenv/gc/shell ]; then
    use_mantle --from-devenv .
    return $?
  fi
  if [ -f crunch.ncl ] || [ -f mantle-project.ncl ]; then
    use_mantle
    return $?
  fi
  if command -v devenv >/dev/null 2>&1 && _mantle_has_live_nix_daemon && declare -F _mantle_orig_use_devenv >/dev/null 2>&1; then
    _mantle_orig_use_devenv "$@"
    return $?
  fi
  if [ -f devenv.nix ]; then
    use_mantle --from-devenv .
    return $?
  fi

  _mantle_log_error "use_devenv: no .mantle/devshell-lock/devenv.json, .devenv/profile, crunch.ncl, or live devenv+Nix daemon available"
  return 1
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrintEnvFormat {
    Sh,
    Nu,
    Json,
}

impl PrintEnvFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sh => "sh",
            Self::Nu => "nu",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for PrintEnvFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for PrintEnvFormat {
    type Err = ShellError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sh" | "bash" | "zsh" | "posix" => Ok(Self::Sh),
            "nu" | "nushell" => Ok(Self::Nu),
            "json" => Ok(Self::Json),
            _ => Err(ShellError::UnsupportedPrintEnvFormat {
                format: raw.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrintEnvPayload {
    pub schema: String,
    pub pure: bool,
    pub clear_host_env: bool,
    pub keep_env: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub path_entries: Vec<String>,
    pub hook: Option<String>,
    pub store_paths: Vec<String>,
}

pub fn render_print_env(
    plan: &ActivationPlan,
    format: PrintEnvFormat,
    store_paths: &[String],
) -> Result<String, ShellError> {
    validate_plan_for_render(plan, format)?;
    match format {
        PrintEnvFormat::Sh => render_sh(plan),
        PrintEnvFormat::Nu => render_nu(plan),
        PrintEnvFormat::Json => render_json(plan, store_paths),
    }
}

pub const fn render_direnv_stdlib() -> &'static str {
    DIRENV_STDLIB
}

fn validate_plan_for_render(plan: &ActivationPlan, format: PrintEnvFormat) -> Result<(), ShellError> {
    for (key, value) in &plan.env {
        validate_env_var_name(key)?;
        if matches!(format, PrintEnvFormat::Sh) && !is_valid_posix_identifier(key) {
            return Err(ShellError::InvalidEnvVarName { name: key.clone() });
        }
        reject_nul_byte(value, "environment variable value")?;
    }
    for entry in &plan.path_entries {
        reject_nul_byte(entry, "PATH entry")?;
    }
    if let Some(hook) = &plan.hook {
        reject_nul_byte(hook, "shell hook")?;
    }
    Ok(())
}

fn is_valid_posix_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    let first_valid = first.is_ascii_alphabetic() || first == b'_';
    first_valid && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn reject_nul_byte(value: &str, kind: &str) -> Result<(), ShellError> {
    if value.contains('\0') {
        return Err(ShellError::RenderError(format!("{kind} contains NUL byte")));
    }
    Ok(())
}

fn render_sh(plan: &ActivationPlan) -> Result<String, ShellError> {
    let mut out = String::new();
    out.push_str("# Generated by mantle shell --print-env sh\n");
    if plan.clear_host_env {
        out.push_str("# Isolation: pure (clear_host_env=true)\n");
        if !plan.keep_env.is_empty() {
            out.push_str("# Keep: ");
            for (index, key) in plan.keep_env.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                push_sanitized_comment_fragment(&mut out, key);
            }
            out.push('\n');
        }
    }

    for (key, value) in &plan.env {
        if key == "PATH" {
            continue;
        }
        out.push_str("export ");
        out.push_str(key);
        out.push('=');
        push_posix_single_quoted(&mut out, value);
        out.push('\n');
    }

    let joined_path = plan.path_entries.join(":");
    out.push_str("export PATH=");
    push_posix_single_quoted(&mut out, &joined_path);
    out.push('\n');

    if let Some(hook) = plan.hook.as_deref().filter(|script| !script.trim().is_empty()) {
        out.push_str("export MANTLE_SHELL_HOOK=");
        push_posix_single_quoted(&mut out, hook);
        out.push('\n');
        out.push_str("eval \"$MANTLE_SHELL_HOOK\"\n");
    }

    Ok(out)
}

fn render_nu(plan: &ActivationPlan) -> Result<String, ShellError> {
    let mut out = String::new();
    out.push_str("# Generated by mantle shell --print-env nu\n");
    if plan.clear_host_env {
        out.push_str("# Isolation: pure (clear_host_env=true)\n");
        if !plan.keep_env.is_empty() {
            out.push_str("# Keep: ");
            for (index, key) in plan.keep_env.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                push_sanitized_comment_fragment(&mut out, key);
            }
            out.push('\n');
        }
    }

    let non_path_count = plan.env.keys().filter(|key| key.as_str() != "PATH").count();
    if non_path_count == 0 {
        out.push_str("load-env {}\n");
    } else {
        out.push_str("load-env {\n");
        for (key, value) in &plan.env {
            if key == "PATH" {
                continue;
            }
            out.push_str("  ");
            push_nu_double_quoted(&mut out, key);
            out.push_str(": ");
            push_nu_double_quoted(&mut out, value);
            out.push('\n');
        }
        out.push_str("}\n");
    }

    if plan.clear_host_env {
        out.push_str("$env.PATH = ");
        push_nu_string_list(&mut out, &plan.path_entries);
        out.push('\n');
    } else {
        out.push_str("$env.PATH = (");
        push_nu_string_list(&mut out, &plan.path_entries);
        out.push_str(" | append ($env.PATH? | default []))\n");
    }

    if let Some(hook) = plan.hook.as_deref().filter(|script| !script.trim().is_empty()) {
        out.push_str("# Shell hook (POSIX/bash) stored in $env.MANTLE_SHELL_HOOK\n");
        out.push_str("$env.MANTLE_SHELL_HOOK = ");
        push_nu_double_quoted(&mut out, hook);
        out.push('\n');
    }

    Ok(out)
}

fn render_json(plan: &ActivationPlan, store_paths: &[String]) -> Result<String, ShellError> {
    let payload = PrintEnvPayload {
        schema: PRINT_ENV_JSON_SCHEMA.to_string(),
        pure: plan.clear_host_env,
        clear_host_env: plan.clear_host_env,
        keep_env: plan.keep_env.clone(),
        env: plan.env.clone(),
        path_entries: plan.path_entries.clone(),
        hook: plan.hook.clone(),
        store_paths: store_paths.to_vec(),
    };
    let mut rendered =
        serde_json::to_string_pretty(&payload).map_err(|err| ShellError::RenderError(err.to_string()))?;
    rendered.push('\n');
    Ok(rendered)
}

fn push_posix_single_quoted(out: &mut String, value: &str) {
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
}

fn push_nu_double_quoted(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_nu_string_list(out: &mut String, entries: &[String]) {
    out.push('[');
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        push_nu_double_quoted(out, entry);
    }
    out.push(']');
}

fn push_sanitized_comment_fragment(out: &mut String, value: &str) {
    for ch in value.chars() {
        if ch == '\n' || ch == '\r' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::collections::BTreeMap;
    use alloc::format;
    use alloc::string::String;
    use alloc::string::ToString;
    use alloc::vec;
    use core::str::FromStr;

    use pretty_assertions::assert_eq;

    use super::PRINT_ENV_JSON_SCHEMA;
    use super::PrintEnvFormat;
    use super::PrintEnvPayload;
    use super::render_direnv_stdlib;
    use super::render_print_env;
    use crate::ActivationPlan;
    use crate::HostEnv;
    use crate::ShellEnvOptions;
    use crate::ShellError;
    use crate::ShellSidecar;
    use crate::compute_activation;
    use crate::compute_activation_with_options;

    fn sample_impure_plan() -> ActivationPlan {
        let sidecar = ShellSidecar {
            version: 1,
            env: BTreeMap::from([
                ("GREETING".to_string(), "it's $USER `id` $(uname)\nline2".to_string()),
                ("PLAIN".to_string(), "value".to_string()),
            ]),
            path_entries: vec!["/nix/store/aaaa-tool/bin".to_string()],
            hook: Some("echo 'ready'\nexport HOOK_OK=1".to_string()),
        };
        let host_env = HostEnv {
            env: BTreeMap::from([("HOME".to_string(), "/home/alice".to_string())]),
            path_entries: vec!["/usr/bin".to_string()],
        };
        compute_activation(sidecar, host_env, "/nix/store/bbbb-shell".to_string(), vec![]).unwrap()
    }

    fn sample_pure_plan() -> ActivationPlan {
        let sidecar = ShellSidecar {
            version: 1,
            env: BTreeMap::from([("CARGO_TERM_COLOR".to_string(), "always".to_string())]),
            path_entries: vec!["/nix/store/cccc-rustc/bin".to_string()],
            hook: None,
        };
        let host_env = HostEnv {
            env: BTreeMap::from([
                ("TERM".to_string(), "xterm-256color".to_string()),
                ("SECRET".to_string(), "must-not-appear".to_string()),
            ]),
            path_entries: vec!["/usr/bin".to_string()],
        };
        compute_activation_with_options(
            sidecar,
            host_env,
            "/nix/store/dddd-shell".to_string(),
            vec![],
            ShellEnvOptions::pure(vec!["TERM".to_string()]),
        )
        .unwrap()
    }

    #[test]
    fn format_from_str_accepts_all_aliases_and_rejects_unknown() {
        for sh_alias in ["sh", "bash", "zsh", "posix", "SH", " Bash "] {
            assert_eq!(PrintEnvFormat::from_str(sh_alias).unwrap(), PrintEnvFormat::Sh);
        }
        for nu_alias in ["nu", "nushell", "NU", "NuShell"] {
            assert_eq!(PrintEnvFormat::from_str(nu_alias).unwrap(), PrintEnvFormat::Nu);
        }
        for json_alias in ["json", "JSON", " json "] {
            assert_eq!(PrintEnvFormat::from_str(json_alias).unwrap(), PrintEnvFormat::Json);
        }
        let err = PrintEnvFormat::from_str("fish").unwrap_err();
        assert_eq!(
            err,
            ShellError::UnsupportedPrintEnvFormat {
                format: "fish".to_string(),
            }
        );
    }

    #[test]
    fn render_sh_escapes_quotes_newlines_and_metacharacters_safely() {
        let plan = sample_impure_plan();
        let rendered = render_print_env(&plan, PrintEnvFormat::Sh, &[]).unwrap();

        assert!(rendered.contains("export GREETING='it'\\''s $USER `id` $(uname)\nline2'\n"));
        assert!(rendered.contains("export PLAIN='value'\n"));
        assert!(rendered.contains("export IN_MANTLE_SHELL='1'\n"));
        assert!(rendered.contains("export IN_NIX_SHELL='impure'\n"));
        assert!(rendered.contains("export PATH='/nix/store/aaaa-tool/bin:/usr/bin'\n"));
        assert!(rendered.contains("export MANTLE_SHELL_HOOK='echo '\\''ready'\\''\nexport HOOK_OK=1'\n"));
        assert!(rendered.contains("eval \"$MANTLE_SHELL_HOOK\"\n"));
    }

    #[test]
    fn render_sh_pure_includes_isolation_header_and_pure_path() {
        let plan = sample_pure_plan();
        let rendered = render_print_env(&plan, PrintEnvFormat::Sh, &[]).unwrap();

        assert!(rendered.contains("# Isolation: pure (clear_host_env=true)\n"));
        assert!(rendered.contains("# Keep: TERM\n"));
        assert!(rendered.contains("export IN_NIX_SHELL='pure'\n"));
        assert!(rendered.contains("export TERM='xterm-256color'\n"));
        assert!(rendered.contains("export PATH='/nix/store/cccc-rustc/bin'\n"));
        assert!(!rendered.contains("SECRET"));
        assert!(!rendered.contains("/usr/bin"));
        assert!(!rendered.contains("MANTLE_SHELL_HOOK"));
    }

    #[test]
    fn render_sh_rejects_non_posix_env_key() {
        let mut plan = sample_pure_plan();
        plan.env.insert("BAD-KEY".to_string(), "value".to_string());
        let err = render_print_env(&plan, PrintEnvFormat::Sh, &[]).unwrap_err();
        assert_eq!(
            err,
            ShellError::InvalidEnvVarName {
                name: "BAD-KEY".to_string(),
            }
        );
    }

    #[test]
    fn render_nu_escapes_backslashes_quotes_and_newlines() {
        let mut plan = sample_impure_plan();
        plan.env.insert("ESCAPED".to_string(), "a\\b\"c\nd\te".to_string());
        let rendered = render_print_env(&plan, PrintEnvFormat::Nu, &[]).unwrap();

        assert!(rendered.contains("load-env {\n"));
        assert!(rendered.contains("  \"ESCAPED\": \"a\\\\b\\\"c\\nd\\te\"\n"));
        assert!(rendered.contains("  \"IN_MANTLE_SHELL\": \"1\"\n"));
        assert!(rendered.contains("  \"IN_NIX_SHELL\": \"impure\"\n"));
        assert!(rendered.contains(
            "$env.PATH = ([\"/nix/store/aaaa-tool/bin\", \"/usr/bin\"] | append ($env.PATH? | default []))\n"
        ));
        assert!(rendered.contains("$env.MANTLE_SHELL_HOOK = \"echo 'ready'\\nexport HOOK_OK=1\"\n"));
    }

    #[test]
    fn render_nu_pure_sets_direct_path_list() {
        let plan = sample_pure_plan();
        let rendered = render_print_env(&plan, PrintEnvFormat::Nu, &[]).unwrap();

        assert!(rendered.contains("# Isolation: pure (clear_host_env=true)\n"));
        assert!(rendered.contains("$env.PATH = [\"/nix/store/cccc-rustc/bin\"]\n"));
        assert!(!rendered.contains("append ($env.PATH?"));
    }

    #[test]
    fn render_json_matches_schema_v1_contract() {
        let plan = sample_pure_plan();
        let store_paths = vec!["/nix/store/cccc-rustc".to_string(), "/nix/store/dddd-shell".to_string()];
        let rendered = render_print_env(&plan, PrintEnvFormat::Json, &store_paths).unwrap();
        let decoded: PrintEnvPayload = serde_json::from_str(&rendered).unwrap();

        assert_eq!(decoded.schema, PRINT_ENV_JSON_SCHEMA);
        assert!(decoded.pure);
        assert!(decoded.clear_host_env);
        assert_eq!(decoded.keep_env, vec!["TERM".to_string()]);
        assert_eq!(decoded.env.get("IN_MANTLE_SHELL").map(String::as_str), Some("1"));
        assert_eq!(decoded.env.get("IN_NIX_SHELL").map(String::as_str), Some("pure"));
        assert_eq!(decoded.path_entries, vec!["/nix/store/cccc-rustc/bin".to_string()]);
        assert_eq!(decoded.hook, None);
        assert_eq!(decoded.store_paths, store_paths);
    }

    #[test]
    fn direnv_stdlib_contains_expected_contract() {
        let stdlib = render_direnv_stdlib();
        assert!(stdlib.contains("use_mantle()"));
        assert!(stdlib.contains("use_flake()"));
        assert!(stdlib.contains("use_devenv()"));
        assert!(stdlib.contains("_mantle_orig_use_flake"));
        assert!(stdlib.contains("_mantle_orig_use_devenv"));
        assert!(stdlib.contains("watch_file crunch.ncl"));
        assert!(stdlib.contains("watch_file crunch.lock"));
        assert!(stdlib.contains("watch_file flake.lock"));
        assert!(stdlib.contains("watch_file devenv.yaml"));
        assert!(stdlib.contains("watch_file devenv.lock"));
        assert!(stdlib.contains("watch_file devenv.nix"));
        assert!(stdlib.contains(".mantle/devshell-lock/*.json"));
        assert!(stdlib.contains(".direnv"));
        assert!(stdlib.contains("mantle-profile"));
        assert!(stdlib.contains("mantle-cache-"));
        assert!(stdlib.contains("b3sum"));
        assert!(stdlib.contains("sha256sum"));
        assert!(stdlib.contains("--profile"));
        assert!(stdlib.contains("--print-env sh"));
        assert!(stdlib.contains("direnv export --format sh"));
        assert!(stdlib.contains("_mantle_run_direnv_export"));
        assert!(stdlib.contains("--nix-compat"));
        assert!(stdlib.contains("--from-devenv ."));
        assert!(stdlib.contains("MANTLE_DIRENV_PREFER"));
        assert!(stdlib.contains(".local/bin/mantle"));
    }

    #[cfg(unix)]
    #[test]
    fn direnv_stdlib_passes_shellcheck_bash_with_zero_warnings() {
        use std::io::Write;
        use std::process::Command;
        use std::process::Stdio;

        let shellcheck_available = Command::new("shellcheck")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success());
        if !shellcheck_available {
            return;
        }

        let direnv = render_direnv_stdlib();
        let mut child = Command::new("shellcheck")
            .args(["-s", "bash", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn shellcheck");
        child.stdin.as_mut().unwrap().write_all(direnv.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "shellcheck -s bash failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn direnv_stdlib_wrappers_preserve_originals_guard_double_source_and_cache() {
        use std::process::Command;

        let direnv = render_direnv_stdlib();
        let probe = format!(
            r#"set -euo pipefail
tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT
cd "$tmpdir"

cat > "$tmpdir/stdlib.sh" <<'__MANTLE_STDLIB_EOF__'
{direnv}
__MANTLE_STDLIB_EOF__

# Stub original use_flake and use_devenv before sourcing stdlib twice.
use_flake() {{ printf 'orig-flake:%s\n' "$*"; }}
use_devenv() {{ printf 'orig-devenv:%s\n' "$*"; }}
watch_file() {{ :; }}

source "$tmpdir/stdlib.sh"
source "$tmpdir/stdlib.sh"

# Originals must be preserved intact after double-source.
out_orig_flake="$(_mantle_orig_use_flake .#dev)"
[ "$out_orig_flake" = "orig-flake:.#dev" ]
out_orig_devenv="$(_mantle_orig_use_devenv arg1)"
[ "$out_orig_devenv" = "orig-devenv:arg1" ]

# Stub mantle binary that counts invocations.
count_file="$tmpdir/invocations"
printf '0' > "$count_file"
mkdir -p "$tmpdir/fakehome/.local/bin"
cat > "$tmpdir/fakehome/.local/bin/mantle" <<EOF
#!/usr/bin/env bash
n="\$(cat "$count_file")"
printf '%d' "\$((n + 1))" > "$count_file"
printf "export MANTLE_STUB_ARGS='%s'\n" "\$*"
EOF
chmod +x "$tmpdir/fakehome/.local/bin/mantle"

export HOME="$tmpdir/fakehome"
export MANTLE_NIX_DAEMON_SOCKET="$tmpdir/no-nix-daemon.sock"
unset MANTLE_BIN || true

# 1. Test native `direnv export --format sh` fast path with zero `.direnv/` clutter.
mkdir -p .mantle/devshell-lock
printf '{{"schema":"mantle.flake-devshell-lock.v1"}}\n' > .mantle/devshell-lock/dev.json
use_flake .#dev
[ "$(cat "$count_file")" = "1" ]
case "$MANTLE_STUB_ARGS" in
  *"direnv export --format sh --from-flake-lock .mantle/devshell-lock/dev.json"*) ;;
  *) echo "unexpected fast-path args: $MANTLE_STUB_ARGS" >&2; exit 1 ;;
esac
[ ! -e .direnv ]

# 2. Test use_devenv routing to .devenv/profile via fast path with zero `.direnv/` clutter.
mkdir -p .devenv/profile/bin
use_devenv
[ "$(cat "$count_file")" = "2" ]
case "$MANTLE_STUB_ARGS" in
  *"direnv export --format sh --from-devenv ."*) ;;
  *) echo "unexpected devenv fast-path args: $MANTLE_STUB_ARGS" >&2; exit 1 ;;
esac
[ ! -e .direnv ]

# 3. Test automatic fallback to `_mantle_run_print_env` + `.direnv/mantle-cache-*.sh`
# when an older `mantle` binary does not support `direnv export`.
legacy_count="$tmpdir/legacy_invocations"
printf '0' > "$legacy_count"
cat > "$tmpdir/fakehome/.local/bin/mantle" <<EOF
#!/usr/bin/env bash
for a in "\$@"; do
  if [ "\$a" = "direnv" ]; then
    exit 2
  fi
done
n="\$(cat "$legacy_count")"
printf '%d' "\$((n + 1))" > "$legacy_count"
printf "export MANTLE_STUB_ARGS='%s'\n" "\$*"
EOF
chmod +x "$tmpdir/fakehome/.local/bin/mantle"

use_flake .#dev
[ "$(cat "$legacy_count")" = "1" ]
case "$MANTLE_STUB_ARGS" in
  *"shell --print-env sh --from-flake-lock .mantle/devshell-lock/dev.json"*) ;;
  *) echo "unexpected fallback args: $MANTLE_STUB_ARGS" >&2; exit 1 ;;
esac

# Warm legacy cache hit must NOT invoke legacy print-env a second time.
MANTLE_STUB_ARGS="cleared"
use_flake .#dev
[ "$(cat "$legacy_count")" = "1" ]
case "$MANTLE_STUB_ARGS" in
  *"shell --print-env sh --from-flake-lock .mantle/devshell-lock/dev.json"*) ;;
  *) echo "cache did not restore args: $MANTLE_STUB_ARGS" >&2; exit 1 ;;
esac
"#
        );

        let output = Command::new("bash").arg("-c").arg(&probe).output().unwrap();
        assert!(
            output.status.success(),
            "direnv stdlib bash probe failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn direnv_stdlib_executes_live_with_real_direnv_when_available() {
        use std::process::Command;

        let direnv_available = Command::new("direnv")
            .arg("version")
            .output()
            .is_ok_and(|out| out.status.success());
        if !direnv_available {
            return;
        }

        let direnv = render_direnv_stdlib();
        let probe = format!(
            r#"set -euo pipefail
tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT

export HOME="$tmpdir/home"
export XDG_CONFIG_HOME="$tmpdir/config"
export XDG_DATA_HOME="$tmpdir/data"
export XDG_CACHE_HOME="$tmpdir/cache"
export MANTLE_NIX_DAEMON_SOCKET="$tmpdir/no-nix-daemon.sock"
mkdir -p "$HOME/.local/bin" "$XDG_CONFIG_HOME/direnv/lib" "$tmpdir/flake-proj/.mantle/devshell-lock" "$tmpdir/devenv-proj/.devenv/profile/bin"

cat > "$XDG_CONFIG_HOME/direnv/lib/zz-mantle-direnv.sh" <<'__MANTLE_STDLIB_EOF__'
{direnv}
__MANTLE_STDLIB_EOF__

cat > "$HOME/.local/bin/mantle" <<'__MANTLE_STUB_EOF__'
#!/usr/bin/env bash
printf "export MANTLE_LIVE_DIRENV='ok'\n"
printf "export MANTLE_LIVE_ARGS='%s'\n" "$*"
__MANTLE_STUB_EOF__
chmod +x "$HOME/.local/bin/mantle"
export MANTLE_BIN="$HOME/.local/bin/mantle"

# Test 1: Unmodified `use flake` .envrc with `.mantle/devshell-lock/default.json` (fast path, zero `.direnv/` clutter)
printf '{{"schema":"mantle.flake-devshell-lock.v1"}}\n' > "$tmpdir/flake-proj/.mantle/devshell-lock/default.json"
printf 'use flake\n' > "$tmpdir/flake-proj/.envrc"
(
  cd "$tmpdir/flake-proj"
  direnv allow . >/dev/null 2>&1
  exports="$(direnv export bash)"
  eval "$exports"
  [ "${{MANTLE_LIVE_DIRENV:-}}" = "ok" ]
  case "${{MANTLE_LIVE_ARGS:-}}" in
    *"direnv export --format sh --from-flake-lock .mantle/devshell-lock/default.json"*) ;;
    *) echo "unexpected flake direnv args: ${{MANTLE_LIVE_ARGS:-}}" >&2; exit 1 ;;
  esac
  [ ! -e .direnv ]
)

# Test 2: Unmodified `use devenv` .envrc with `.devenv/profile` (fast path, zero `.direnv/` clutter)
printf 'use devenv\n' > "$tmpdir/devenv-proj/.envrc"
(
  cd "$tmpdir/devenv-proj"
  direnv allow . >/dev/null 2>&1
  exports="$(direnv export bash)"
  eval "$exports"
  [ "${{MANTLE_LIVE_DIRENV:-}}" = "ok" ]
  case "${{MANTLE_LIVE_ARGS:-}}" in
    *"direnv export --format sh --from-devenv ."*) ;;
    *) echo "unexpected devenv direnv args: ${{MANTLE_LIVE_ARGS:-}}" >&2; exit 1 ;;
  esac
  [ ! -e .direnv ]
)
"#
        );

        let output = Command::new("bash").arg("-c").arg(&probe).output().unwrap();
        assert!(
            output.status.success(),
            "live direnv test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn render_sh_and_direnv_stdlib_pass_bash_and_sh_syntax_check() {
        use std::io::Write;
        use std::process::Command;
        use std::process::Stdio;

        let impure_sh = render_print_env(&sample_impure_plan(), PrintEnvFormat::Sh, &[]).unwrap();
        let pure_sh = render_print_env(&sample_pure_plan(), PrintEnvFormat::Sh, &[]).unwrap();
        let direnv = render_direnv_stdlib();

        for (label, script) in [
            ("impure_sh", impure_sh.as_str()),
            ("pure_sh", pure_sh.as_str()),
            ("direnv", direnv),
        ] {
            for shell in ["bash", "sh"] {
                let mut child = Command::new(shell)
                    .arg("-n")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap_or_else(|err| panic!("failed to spawn {shell} -n for {label}: {err}"));
                child.stdin.as_mut().unwrap().write_all(script.as_bytes()).unwrap();
                let output = child.wait_with_output().unwrap();
                assert!(
                    output.status.success(),
                    "{shell} -n failed for {label}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn render_sh_prevents_command_injection_at_runtime() {
        use std::process::Command;

        let mut plan = sample_pure_plan();
        plan.env.insert("EVIL_DOLLAR".to_string(), "$(exit 99)".to_string());
        plan.env.insert("EVIL_BACKTICK".to_string(), "`exit 98`".to_string());
        plan.env.insert("EVIL_QUOTE".to_string(), "a'b\"c\\d\n$(exit 97)".to_string());
        let script = render_print_env(&plan, PrintEnvFormat::Sh, &[]).unwrap();

        let probe = format!("{script}\nprintf '%s|%s|%s' \"$EVIL_DOLLAR\" \"$EVIL_BACKTICK\" \"$EVIL_QUOTE\"");
        let output = Command::new("bash").arg("-c").arg(&probe).output().unwrap();
        assert!(output.status.success(), "bash execution failed: {}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "$(exit 99)|`exit 98`|a'b\"c\\d\n$(exit 97)");
    }

    #[test]
    fn render_rejects_nul_bytes_in_values_paths_and_hooks() {
        let mut bad_val = sample_pure_plan();
        bad_val.env.insert("BAD".to_string(), "abc\0def".to_string());
        assert!(matches!(render_print_env(&bad_val, PrintEnvFormat::Sh, &[]), Err(ShellError::RenderError(_))));

        let mut bad_path = sample_pure_plan();
        bad_path.path_entries.push("/bad\0/bin".to_string());
        assert!(matches!(render_print_env(&bad_path, PrintEnvFormat::Nu, &[]), Err(ShellError::RenderError(_))));

        let mut bad_hook = sample_pure_plan();
        bad_hook.hook = Some("echo hi\0".to_string());
        assert!(matches!(render_print_env(&bad_hook, PrintEnvFormat::Json, &[]), Err(ShellError::RenderError(_))));
    }

    #[test]
    fn render_print_env_is_deterministic() {
        let plan = sample_impure_plan();
        let store_paths = vec!["/nix/store/aaaa-tool".to_string()];
        for format in [PrintEnvFormat::Sh, PrintEnvFormat::Nu, PrintEnvFormat::Json] {
            let first = render_print_env(&plan, format, &store_paths).unwrap();
            let second = render_print_env(&plan, format, &store_paths).unwrap();
            assert_eq!(first, second);
        }
    }

    #[cfg(unix)]
    #[test]
    fn render_sh_executes_hook_when_evaluated() {
        use std::process::Command;

        let plan = sample_impure_plan();
        let script = render_print_env(&plan, PrintEnvFormat::Sh, &[]).unwrap();
        let probe = format!("{script}\nprintf '%s|%s' \"$HOOK_OK\" \"$IN_NIX_SHELL\"");
        let output = Command::new("bash").arg("-c").arg(&probe).output().unwrap();
        assert!(output.status.success(), "bash hook evaluation failed: {}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "ready\n1|impure");
    }

    #[cfg(unix)]
    #[test]
    fn render_nu_executes_cleanly_when_nu_is_available() {
        use std::process::Command;

        let nu_available = Command::new("nu").arg("--version").output().is_ok_and(|out| out.status.success());
        if !nu_available {
            return;
        }

        let mut impure = sample_impure_plan();
        impure.env.insert("ESCAPED".to_string(), "a\\b\"c\nd\te".to_string());
        let impure_nu = render_print_env(&impure, PrintEnvFormat::Nu, &[]).unwrap();
        let impure_probe = format!("{impure_nu}\nprint $\"($env.ESCAPED)|($env.IN_NIX_SHELL)|($env.PATH | first)\"");
        let output = Command::new("nu").args(["--no-config-file", "-c", &impure_probe]).output().unwrap();
        assert!(output.status.success(), "nu impure eval failed: {}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "a\\b\"c\nd\te|impure|/nix/store/aaaa-tool/bin\n");

        let pure_nu = render_print_env(&sample_pure_plan(), PrintEnvFormat::Nu, &[]).unwrap();
        let pure_probe = format!("{pure_nu}\nprint $\"($env.IN_NIX_SHELL)|($env.PATH | length)|($env.PATH | first)\"");
        let output = Command::new("nu").args(["--no-config-file", "-c", &pure_probe]).output().unwrap();
        assert!(output.status.success(), "nu pure eval failed: {}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "pure|1|/nix/store/cccc-rustc/bin\n");
    }
}
