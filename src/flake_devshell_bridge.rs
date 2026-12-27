//! Zero-Nix `flake.nix` `devShells` bridge for Mantle.
//!
//! Imports a Nix flake `devShell` from either:
//! 1. Pre-captured `nix print-dev-env --json` output (100% zero-Nix),
//! 2. A lowered `nix show-derivation` / `mantle foreign-import` derivation JSON (100% zero-Nix), or
//! 3. Live `nix print-dev-env --json <flake_ref>#devShells.<system>.<name>` capture (with
//!    actionable zero-Nix fallback diagnostics if `nix` is absent),
//!
//! producing a cacheable [`FlakeDevShellLock`] (`mantle.flake-devshell-lock.v1`) containing a
//! [`crunch_shell::ShellSidecar`], deduplicated `/nix/store/...` paths ready for binary-cache
//! closure import, and a BLAKE3 fingerprint of `flake.lock` for automatic staleness detection.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::SystemTime;

use crunch_shell::ShellSidecar;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;

use crate::errors::RunError;

/// Stable schema identifier for persisted flake devShell lock files.
pub const FLAKE_DEVSHELL_LOCK_SCHEMA: &str = "mantle.flake-devshell-lock.v1";

const SUPPORTED_SIDECAR_VERSION: u32 = 1;
const NIX_STORE_PREFIX: &str = "/nix/store/";
const NIX_STORE_HASH_LEN: usize = 32;
const NIX_DERIVATION_SUFFIX: &str = ".drv";
const NIX_PATH_NOT_SET_SENTINEL: &str = "/path-not-set";
const BLAKE3_HEX_LEN: usize = 64;

const MAX_INPUT_JSON_BYTES: usize = 32 * 1024 * 1024;
const MAX_LOCK_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_FLAKE_LOCK_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENV_VARS: usize = 4096;
const MAX_PATH_ENTRIES: usize = 4096;
const MAX_STORE_PATHS: usize = 16_384;
const MAX_DEVSHELL_NAME_BYTES: usize = 128;
const MAX_SYSTEM_BYTES: usize = 64;
const MAX_FLAKE_REF_BYTES: usize = 1024;
const MAX_STDERR_SNIPPET_BYTES: usize = 2048;
const MAX_DIRENV_DIR_SCAN_ENTRIES: usize = 16_384;

const TRANSIENT_BUILDER_ENV_VARS: &[&str] = &[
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
];

/// Nix builder / sandbox / shell-runtime internal variables stripped when importing evaluated
/// `.devenv/gc/shell`, `.devenv/shell-*.sh`, or `nix-direnv` `.direnv/flake-profile-*.rc` files.
const NIX_SANDBOX_INTERNAL_VARS: &[&str] = &[
    "NIX_BUILD_TOP",
    "NIX_BUILD_CORES",
    "NIX_STORE",
    "NIX_LOG_FD",
    "TMP",
    "TEMP",
    "TMPDIR",
    "TEMPDIR",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "BASHOPTS",
    "BASH_VERSINFO",
    "BASH_LINENO",
    "BASH_SOURCE",
    "DIRSTACK",
    "SHELLOPTS",
    "EUID",
    "UID",
    "PPID",
    "GROUPS",
    "FUNCNAME",
    "PIPESTATUS",
    "LINENO",
    "OPTERR",
    "HOSTNAME",
    "HOSTTYPE",
    "MACHTYPE",
    "OSTYPE",
    "IFS",
    "OPTIND",
    "OPTARG",
    "PS1",
    "PS2",
    "PS4",
    "builder",
    "buildPhase",
    "out",
    "outputs",
    "name",
    "stdenv",
    "system",
    "phases",
    "dontAddDisableDepTrack",
    "preferLocalBuild",
    "allowSubstitutes",
    "doCheck",
    "doInstallCheck",
    "strictDeps",
    "structuredAttrs",
    "__structuredAttrs",
    "depsBuildBuild",
    "depsBuildBuildPropagated",
    "depsBuildTarget",
    "depsBuildTargetPropagated",
    "depsHostHost",
    "depsHostHostPropagated",
    "depsTargetTarget",
    "depsTargetTargetPropagated",
    "buildInputs",
    "nativeBuildInputs",
    "propagatedBuildInputs",
    "propagatedNativeBuildInputs",
    "configureFlags",
    "cmakeFlags",
    "mesonFlags",
    "patches",
    "src",
    "srcs",
];

const INPUT_ENV_KEYS_FOR_BIN_PATH: &[&str] = &["nativeBuildInputs", "buildInputs", "propagatedBuildInputs"];

const NICKEL_KNOWN_SYSTEMS: &[&str] = &[
    "i386-linux",
    "x86_64-linux",
    "aarch64-linux",
    "x86_64-darwin",
    "aarch64-darwin",
];

const _: () = {
    assert!(!FLAKE_DEVSHELL_LOCK_SCHEMA.is_empty());
    assert!(NIX_STORE_HASH_LEN == 32);
    assert!(BLAKE3_HEX_LEN == 64);
    assert!(MAX_ENV_VARS > 0);
    assert!(MAX_PATH_ENTRIES > 0);
    assert!(MAX_STORE_PATHS > 0);
};

/// Cached, zero-Nix representation of a flake `devShell` ready for Mantle shell activation
/// and binary-cache closure import.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlakeDevShellLock {
    /// Schema marker (`mantle.flake-devshell-lock.v1`).
    pub schema: String,
    /// DevShell attribute selector (e.g. `"default"`).
    pub name: String,
    /// Target platform triple (e.g. `"x86_64-linux"`).
    pub system: String,
    /// Optional BLAKE3 hex digest of `flake.lock` for automatic staleness detection.
    pub flake_lock_blake3: Option<String>,
    /// Optional source derivation path when imported from a derivation closure.
    pub drv_path: Option<String>,
    /// Deduplicated, deterministically sorted `/nix/store/<hash>-<name>` paths referenced by the
    /// devShell, ready for `crunch_store` multi-cache closure import on zero-Nix hosts.
    pub store_paths: Vec<String>,
    /// Shell activation sidecar consumed directly by `crunch-shell`.
    #[serde(deserialize_with = "deserialize_shell_sidecar")]
    pub sidecar: ShellSidecar,
}

/// Errors returned by the flake `devShell` bridge.
#[derive(Debug)]
pub enum FlakeDevShellBridgeError {
    /// Invalid or unsafe devShell selector name (e.g. empty or path traversal).
    InvalidDevShellName { name: String, reason: &'static str },
    /// Invalid target system identifier.
    InvalidSystem { system: String, reason: &'static str },
    /// Invalid flake reference passed to live capture.
    InvalidFlakeRef { flake_ref: String, reason: &'static str },
    /// Input payload exceeded the configured byte bound.
    InputTooLarge {
        kind: &'static str,
        bytes: usize,
        limit_bytes: usize,
    },
    /// Malformed or schema-invalid `nix print-dev-env --json` payload.
    InvalidDevEnvJson(String),
    /// Malformed or schema-invalid `nix show-derivation` / foreign derivation JSON payload.
    InvalidForeignDrvJson(String),
    /// Malformed or schema-invalid persisted `.mantle/devshell-lock/*.json` payload.
    InvalidLockFile(String),
    /// Malformed or unrecognizable `nix-direnv` `.direnv/flake-profile-*.rc` cache file.
    InvalidDirenvRc(String),
    /// Extracted environment/path/store-path collection exceeded safety bounds.
    LimitExceeded { kind: &'static str, limit: usize },
    /// `nix` executable was not found on this zero-Nix host.
    NixNotInstalled {
        binary: String,
        installable: String,
        devshell_name: String,
    },
    /// Live `nix print-dev-env --json` invocation exited with non-zero status.
    NixCommandFailed {
        installable: String,
        exit_code: Option<i32>,
        stderr: String,
    },
    /// Filesystem or subprocess I/O failure.
    Io { context: String, source: io::Error },
}

impl fmt::Display for FlakeDevShellBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDevShellName { name, reason } => {
                write!(f, "invalid devShell name '{name}': {reason}")
            }
            Self::InvalidSystem { system, reason } => {
                write!(f, "invalid system '{system}': {reason}")
            }
            Self::InvalidFlakeRef { flake_ref, reason } => {
                write!(f, "invalid flake reference '{flake_ref}': {reason}")
            }
            Self::InputTooLarge {
                kind,
                bytes,
                limit_bytes,
            } => write!(f, "{kind} payload size {bytes} bytes exceeds limit of {limit_bytes} bytes"),
            Self::InvalidDevEnvJson(msg) => write!(f, "invalid nix print-dev-env JSON: {msg}"),
            Self::InvalidForeignDrvJson(msg) => write!(f, "invalid foreign derivation JSON: {msg}"),
            Self::InvalidLockFile(msg) => write!(f, "invalid devShell lock file: {msg}"),
            Self::InvalidDirenvRc(msg) => write!(f, "invalid nix-direnv flake-profile .rc: {msg}"),
            Self::LimitExceeded { kind, limit } => write!(f, "{kind} count exceeds limit of {limit}"),
            Self::NixNotInstalled {
                binary,
                installable,
                devshell_name,
            } => write!(
                f,
                "nix binary '{binary}' is not installed on this zero-Nix host; cannot evaluate '{installable}'. \
                 Provide pre-captured JSON via --from-nix-dev-env <path>, or use a cached lock at \
                 .mantle/devshell-lock/{devshell_name}.json"
            ),
            Self::NixCommandFailed {
                installable,
                exit_code,
                stderr,
            } => match exit_code {
                Some(code) => write!(f, "nix print-dev-env failed for '{installable}' (exit {code}): {stderr}"),
                None => write!(f, "nix print-dev-env terminated by signal for '{installable}': {stderr}"),
            },
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for FlakeDevShellBridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<FlakeDevShellBridgeError> for RunError {
    fn from(error: FlakeDevShellBridgeError) -> Self {
        RunError::Internal(error.to_string())
    }
}

/// Deserialize `crunch_shell::ShellSidecar` through `ShellSidecar::from_json` so version and
/// environment bounds enforced by `crunch-shell-core` apply identically on load.
fn deserialize_shell_sidecar<'de, D>(deserializer: D) -> Result<ShellSidecar, D::Error>
where D: Deserializer<'de> {
    #[derive(Serialize, Deserialize)]
    struct RawSidecar {
        version: u32,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        path_entries: Vec<String>,
        #[serde(default)]
        hook: Option<String>,
    }

    let raw = RawSidecar::deserialize(deserializer)?;
    let encoded = serde_json::to_string(&raw).map_err(serde::de::Error::custom)?;
    ShellSidecar::from_json(&encoded).map_err(serde::de::Error::custom)
}

/// Compute the canonical lowercase BLAKE3 hex digest of `flake.lock` bytes.
pub fn hash_flake_lock_bytes(flake_lock_bytes: &[u8]) -> String {
    let digest = blake3::hash(flake_lock_bytes).to_hex().to_string();
    debug_assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    digest
}

/// Validate a devShell selector name fail-closed against path traversal and unsafe characters.
pub fn validate_devshell_name(name: &str) -> Result<(), FlakeDevShellBridgeError> {
    if name.is_empty() {
        return Err(FlakeDevShellBridgeError::InvalidDevShellName {
            name: name.to_string(),
            reason: "name must not be empty",
        });
    }
    if name.len() > MAX_DEVSHELL_NAME_BYTES {
        return Err(FlakeDevShellBridgeError::InvalidDevShellName {
            name: name.to_string(),
            reason: "name exceeds maximum length of 128 bytes",
        });
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains('\0') {
        return Err(FlakeDevShellBridgeError::InvalidDevShellName {
            name: name.to_string(),
            reason: "name must not contain path separators, '..', or NUL bytes",
        });
    }
    if name.starts_with('.') || name.starts_with('-') {
        return Err(FlakeDevShellBridgeError::InvalidDevShellName {
            name: name.to_string(),
            reason: "name must not start with '.' or '-'",
        });
    }
    let is_all_allowed = name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if !is_all_allowed {
        return Err(FlakeDevShellBridgeError::InvalidDevShellName {
            name: name.to_string(),
            reason: "name may only contain ASCII alphanumerics and '.', '_', '+', '-'",
        });
    }
    Ok(())
}

/// Resolve the deterministic lock file path `<lock_dir>/<name>.json` after fail-closed validation.
pub fn devshell_lock_path(lock_dir: &Path, name: &str) -> Result<PathBuf, FlakeDevShellBridgeError> {
    validate_devshell_name(name)?;
    let path = lock_dir.join(format!("{name}.json"));
    debug_assert!(path.starts_with(lock_dir));
    Ok(path)
}

fn validate_system(system: &str) -> Result<(), FlakeDevShellBridgeError> {
    if system.is_empty() {
        return Err(FlakeDevShellBridgeError::InvalidSystem {
            system: system.to_string(),
            reason: "system must not be empty",
        });
    }
    if system.len() > MAX_SYSTEM_BYTES {
        return Err(FlakeDevShellBridgeError::InvalidSystem {
            system: system.to_string(),
            reason: "system exceeds maximum length of 64 bytes",
        });
    }
    let is_all_allowed = system.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !is_all_allowed || system.starts_with('-') {
        return Err(FlakeDevShellBridgeError::InvalidSystem {
            system: system.to_string(),
            reason: "system may only contain ASCII alphanumerics, '_', and '-' and must not start with '-'",
        });
    }
    Ok(())
}

fn validate_flake_ref(flake_ref: &str) -> Result<(), FlakeDevShellBridgeError> {
    if flake_ref.is_empty() {
        return Err(FlakeDevShellBridgeError::InvalidFlakeRef {
            flake_ref: flake_ref.to_string(),
            reason: "flake reference must not be empty",
        });
    }
    if flake_ref.len() > MAX_FLAKE_REF_BYTES {
        return Err(FlakeDevShellBridgeError::InvalidFlakeRef {
            flake_ref: flake_ref.to_string(),
            reason: "flake reference exceeds maximum length of 1024 bytes",
        });
    }
    if flake_ref.starts_with('-') || flake_ref.contains('\0') || flake_ref.contains('\n') || flake_ref.contains('\r') {
        return Err(FlakeDevShellBridgeError::InvalidFlakeRef {
            flake_ref: flake_ref.to_string(),
            reason: "flake reference must not start with '-' or contain NUL/newline characters",
        });
    }
    Ok(())
}

fn is_transient_builder_var(key: &str) -> bool {
    TRANSIENT_BUILDER_ENV_VARS.contains(&key)
}

/// Returns `true` when `(key, value)` is a Nix builder / sandbox / shell-runtime internal variable
/// that must be stripped when importing evaluated `.devenv/gc/shell`, `.devenv/shell-*.sh`, or
/// `nix-direnv` `.direnv/flake-profile-*.rc` files.
pub fn is_nix_sandbox_internal_var(key: &str, value: &str) -> bool {
    if key == "HOME" {
        return value == "/homeless-shelter" || value.starts_with("/build");
    }
    if matches!(key, "SSL_CERT_FILE" | "NIX_SSL_CERT_FILE") && value == "/no-cert-file.crt" {
        return true;
    }
    NIX_SANDBOX_INTERNAL_VARS.contains(&key)
}

pub(crate) fn is_nix_sandbox_path_entry(segment: &str) -> bool {
    segment.is_empty() || segment == NIX_PATH_NOT_SET_SENTINEL || segment == "/build" || segment.starts_with("/build/")
}

fn should_skip_store_scan_for_key(key: &str) -> bool {
    key == "out" || is_transient_builder_var(key)
}

fn is_valid_nix_store_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

/// Scan `text` for `/nix/store/<32-char-hash>-<name>` store path roots (excluding `.drv` files)
/// and insert them into `out`.
fn scan_nix_store_paths(text: &str, out: &mut BTreeSet<String>) -> Result<(), FlakeDevShellBridgeError> {
    let bytes = text.as_bytes();
    let prefix_bytes = NIX_STORE_PREFIX.as_bytes();
    let min_tail_len = NIX_STORE_HASH_LEN + 2; // 32 hash chars + '-' + >= 1 name char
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
                if !out.contains(candidate) && out.len() >= MAX_STORE_PATHS {
                    return Err(FlakeDevShellBridgeError::LimitExceeded {
                        kind: "store_paths",
                        limit: MAX_STORE_PATHS,
                    });
                }
                out.insert(candidate.to_string());
            }
        }
        cursor = name_end.max(hash_start);
    }

    Ok(())
}

fn push_unique_path_entry(
    entries: &mut Vec<PathBuf>,
    seen: &mut BTreeSet<String>,
    raw_entry: &str,
) -> Result<(), FlakeDevShellBridgeError> {
    let trimmed = raw_entry.trim();
    if is_nix_sandbox_path_entry(trimmed) {
        return Ok(());
    }
    if seen.insert(trimmed.to_string()) {
        if entries.len() >= MAX_PATH_ENTRIES {
            return Err(FlakeDevShellBridgeError::LimitExceeded {
                kind: "path_entries",
                limit: MAX_PATH_ENTRIES,
            });
        }
        entries.push(PathBuf::from(trimmed));
    }
    Ok(())
}

fn parse_path_entries(
    path_value: &str,
    entries: &mut Vec<PathBuf>,
    seen: &mut BTreeSet<String>,
) -> Result<(), FlakeDevShellBridgeError> {
    for segment in split_path_segments_respecting_braces(path_value) {
        let trimmed = segment.trim();
        if is_nix_sandbox_path_entry(trimmed) || is_shell_path_placeholder(trimmed) {
            continue;
        }
        push_unique_path_entry(entries, seen, trimmed)?;
    }
    Ok(())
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

fn insert_env_bounded(
    env: &mut BTreeMap<String, String>,
    key: String,
    value: String,
) -> Result<(), FlakeDevShellBridgeError> {
    if !env.contains_key(&key) && env.len() >= MAX_ENV_VARS {
        return Err(FlakeDevShellBridgeError::LimitExceeded {
            kind: "env",
            limit: MAX_ENV_VARS,
        });
    }
    env.insert(key, value);
    Ok(())
}

fn non_empty_hook(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

fn check_byte_bound(kind: &'static str, len: usize, limit_bytes: usize) -> Result<(), FlakeDevShellBridgeError> {
    if len > limit_bytes {
        return Err(FlakeDevShellBridgeError::InputTooLarge {
            kind,
            bytes: len,
            limit_bytes,
        });
    }
    Ok(())
}

fn read_bounded_file(path: &Path, kind: &'static str, limit_bytes: usize) -> Result<Vec<u8>, FlakeDevShellBridgeError> {
    let meta = fs::metadata(path).map_err(|source| FlakeDevShellBridgeError::Io {
        context: format!("stat {kind} '{}'", path.display()),
        source,
    })?;
    let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    check_byte_bound(kind, file_len, limit_bytes)?;
    let bytes = fs::read(path).map_err(|source| FlakeDevShellBridgeError::Io {
        context: format!("read {kind} '{}'", path.display()),
        source,
    })?;
    check_byte_bound(kind, bytes.len(), limit_bytes)?;
    Ok(bytes)
}

/// Import a [`FlakeDevShellLock`] directly from `nix print-dev-env --json` bytes (100% zero-Nix).
///
/// Extracts exported environment variables (filtering transient Nix builder/sandbox noise),
/// splits `PATH` into `sidecar.path_entries`, extracts `shellHook` into `sidecar.hook`, and scans
/// all referenced `/nix/store/<32-char-hash>-<name>` store paths into `store_paths`.
pub fn import_from_nix_print_dev_env_json(
    json_bytes: &[u8],
    name: &str,
    system: &str,
    flake_lock_bytes: Option<&[u8]>,
) -> Result<FlakeDevShellLock, FlakeDevShellBridgeError> {
    validate_devshell_name(name)?;
    validate_system(system)?;
    check_byte_bound("nix print-dev-env JSON", json_bytes.len(), MAX_INPUT_JSON_BYTES)?;
    if let Some(lock_bytes) = flake_lock_bytes {
        check_byte_bound("flake.lock", lock_bytes.len(), MAX_FLAKE_LOCK_BYTES)?;
    }

    let root: serde_json::Value = serde_json::from_slice(json_bytes)
        .map_err(|err| FlakeDevShellBridgeError::InvalidDevEnvJson(err.to_string()))?;
    let root_obj = root.as_object().ok_or_else(|| {
        FlakeDevShellBridgeError::InvalidDevEnvJson("top-level value must be a JSON object".to_string())
    })?;
    let variables = root_obj.get("variables").and_then(serde_json::Value::as_object).ok_or_else(|| {
        FlakeDevShellBridgeError::InvalidDevEnvJson("missing or non-object 'variables' field".to_string())
    })?;

    let drv_path = root_obj
        .get("drvPath")
        .or_else(|| root_obj.get("drv_path"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let mut env = BTreeMap::new();
    let mut path_entries = Vec::new();
    let mut path_seen = BTreeSet::new();
    let mut hook: Option<String> = None;
    let mut store_paths = BTreeSet::new();

    for (var_name, entry) in variables {
        process_dev_env_variable(
            var_name,
            entry,
            &mut env,
            &mut path_entries,
            &mut path_seen,
            &mut hook,
            &mut store_paths,
        )?;
    }

    let lock = FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: name.to_string(),
        system: system.to_string(),
        flake_lock_blake3: flake_lock_bytes.map(hash_flake_lock_bytes),
        drv_path,
        store_paths: store_paths.into_iter().collect(),
        sidecar: ShellSidecar {
            version: SUPPORTED_SIDECAR_VERSION,
            env,
            path_entries,
            hook,
        },
    };
    debug_assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
    debug_assert_eq!(lock.sidecar.version, SUPPORTED_SIDECAR_VERSION);
    Ok(lock)
}

fn process_dev_env_variable(
    var_name: &str,
    entry: &serde_json::Value,
    env: &mut BTreeMap<String, String>,
    path_entries: &mut Vec<PathBuf>,
    path_seen: &mut BTreeSet<String>,
    hook: &mut Option<String>,
    store_paths: &mut BTreeSet<String>,
) -> Result<(), FlakeDevShellBridgeError> {
    let entry_obj = entry.as_object().ok_or_else(|| {
        FlakeDevShellBridgeError::InvalidDevEnvJson(format!("variable '{var_name}' must be a JSON object"))
    })?;
    let var_type = entry_obj.get("type").and_then(serde_json::Value::as_str).ok_or_else(|| {
        FlakeDevShellBridgeError::InvalidDevEnvJson(format!("variable '{var_name}' is missing string field 'type'"))
    })?;
    let value = entry_obj.get("value").ok_or_else(|| {
        FlakeDevShellBridgeError::InvalidDevEnvJson(format!("variable '{var_name}' is missing field 'value'"))
    })?;

    let should_scan = !should_skip_store_scan_for_key(var_name);

    match var_type {
        "exported" | "var" => {
            let text = value.as_str().ok_or_else(|| {
                FlakeDevShellBridgeError::InvalidDevEnvJson(format!(
                    "variable '{var_name}' of type '{var_type}' must have a string 'value'"
                ))
            })?;
            if should_scan {
                scan_nix_store_paths(text, store_paths)?;
            }
            if var_name == "PATH" {
                parse_path_entries(text, path_entries, path_seen)?;
            } else if var_name == "shellHook" {
                *hook = non_empty_hook(text);
            } else if var_type == "exported" && !var_name.is_empty() && !is_transient_builder_var(var_name) {
                insert_env_bounded(env, var_name.to_string(), text.to_string())?;
            }
        }
        "array" => {
            let items = value.as_array().ok_or_else(|| {
                FlakeDevShellBridgeError::InvalidDevEnvJson(format!(
                    "variable '{var_name}' of type 'array' must have an array 'value'"
                ))
            })?;
            if should_scan {
                for item in items {
                    if let Some(text) = item.as_str() {
                        scan_nix_store_paths(text, store_paths)?;
                    }
                }
            }
        }
        "associative" => {
            let map = value.as_object().ok_or_else(|| {
                FlakeDevShellBridgeError::InvalidDevEnvJson(format!(
                    "variable '{var_name}' of type 'associative' must have an object 'value'"
                ))
            })?;
            if should_scan {
                for val in map.values() {
                    if let Some(text) = val.as_str() {
                        scan_nix_store_paths(text, store_paths)?;
                    }
                }
            }
        }
        _ => {
            // Preserve forward compatibility for unknown Nix variable kinds while still scanning
            // any string values for store references.
            if should_scan && let Some(text) = value.as_str() {
                scan_nix_store_paths(text, store_paths)?;
            }
        }
    }

    Ok(())
}

/// Import a [`FlakeDevShellLock`] from a lowered `nix show-derivation` / `nix derivation show` /
/// `mantle foreign-import` derivation JSON document (100% zero-Nix).
///
/// Accepts:
/// - A single derivation JSON object (`{ "env": {...}, "inputDrvs": {...}, "inputSrcs": [...] }`),
/// - A `nix show-derivation` closure map (`{ "/nix/store/<hash>-shell.drv": { ... } }`), or
/// - A Nix v4 `nix derivation show` envelope (`{ "version": 4, "derivations": { ... } }`).
pub fn import_from_foreign_drv_json(
    json_bytes: &[u8],
    name: &str,
    system: &str,
    flake_lock_bytes: Option<&[u8]>,
) -> Result<FlakeDevShellLock, FlakeDevShellBridgeError> {
    validate_devshell_name(name)?;
    validate_system(system)?;
    check_byte_bound("foreign derivation JSON", json_bytes.len(), MAX_INPUT_JSON_BYTES)?;
    if let Some(lock_bytes) = flake_lock_bytes {
        check_byte_bound("flake.lock", lock_bytes.len(), MAX_FLAKE_LOCK_BYTES)?;
    }

    let root: serde_json::Value = serde_json::from_slice(json_bytes)
        .map_err(|err| FlakeDevShellBridgeError::InvalidForeignDrvJson(err.to_string()))?;
    let root_obj = root.as_object().ok_or_else(|| {
        FlakeDevShellBridgeError::InvalidForeignDrvJson("top-level value must be a JSON object".to_string())
    })?;

    let selected = select_foreign_derivation(root_obj, name)?;
    let env_obj = selected.target_drv.get("env").and_then(serde_json::Value::as_object).ok_or_else(|| {
        FlakeDevShellBridgeError::InvalidForeignDrvJson("derivation is missing object field 'env'".to_string())
    })?;

    let mut sidecar_env = BTreeMap::new();
    let mut path_entries = Vec::new();
    let mut path_seen = BTreeSet::new();
    let mut hook: Option<String> = None;
    let mut store_paths = BTreeSet::new();

    for path in selected.closure_output_paths {
        scan_nix_store_paths(&path, &mut store_paths)?;
    }
    scan_foreign_drv_structural_fields(selected.target_drv, &mut store_paths)?;

    // Process explicit PATH before synthesizing `<input>/bin` entries so explicit PATH keeps priority.
    if let Some(path_val) = env_obj.get("PATH") {
        let path_str = path_val
            .as_str()
            .ok_or_else(|| FlakeDevShellBridgeError::InvalidForeignDrvJson("env.PATH must be a string".to_string()))?;
        parse_path_entries(path_str, &mut path_entries, &mut path_seen)?;
        scan_nix_store_paths(path_str, &mut store_paths)?;
    }

    for (key, value) in env_obj {
        let val_str = value
            .as_str()
            .ok_or_else(|| FlakeDevShellBridgeError::InvalidForeignDrvJson(format!("env.{key} must be a string")))?;
        if !should_skip_store_scan_for_key(key) {
            scan_nix_store_paths(val_str, &mut store_paths)?;
        }
        if key == "PATH" {
            continue;
        }
        if key == "shellHook" {
            hook = non_empty_hook(val_str);
            continue;
        }
        if !key.is_empty() && !is_transient_builder_var(key) {
            insert_env_bounded(&mut sidecar_env, key.clone(), val_str.to_string())?;
        }
    }

    // For lowered mkShell derivations that do not pre-expand PATH, add `<store_path>/bin` for
    // declared build inputs so `mantle shell` exposes those tools on PATH with zero Nix.
    for input_key in INPUT_ENV_KEYS_FOR_BIN_PATH {
        if let Some(val_str) = env_obj.get(*input_key).and_then(serde_json::Value::as_str) {
            let mut input_paths = BTreeSet::new();
            scan_nix_store_paths(val_str, &mut input_paths)?;
            for store_path in input_paths {
                let bin_entry = format!("{store_path}/bin");
                push_unique_path_entry(&mut path_entries, &mut path_seen, &bin_entry)?;
            }
        }
    }

    let lock = FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: name.to_string(),
        system: system.to_string(),
        flake_lock_blake3: flake_lock_bytes.map(hash_flake_lock_bytes),
        drv_path: selected.drv_path,
        store_paths: store_paths.into_iter().collect(),
        sidecar: ShellSidecar {
            version: SUPPORTED_SIDECAR_VERSION,
            env: sidecar_env,
            path_entries,
            hook,
        },
    };
    debug_assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
    debug_assert_eq!(lock.sidecar.version, SUPPORTED_SIDECAR_VERSION);
    Ok(lock)
}

fn normalize_drv_key(raw_key: &str) -> String {
    if raw_key.starts_with(NIX_STORE_PREFIX) {
        raw_key.to_string()
    } else {
        format!("{NIX_STORE_PREFIX}{raw_key}")
    }
}

struct SelectedForeignDerivation<'a> {
    drv_path: Option<String>,
    target_drv: &'a serde_json::Map<String, serde_json::Value>,
    closure_output_paths: Vec<String>,
}

fn select_foreign_derivation<'a>(
    root_obj: &'a serde_json::Map<String, serde_json::Value>,
    requested_name: &str,
) -> Result<SelectedForeignDerivation<'a>, FlakeDevShellBridgeError> {
    if root_obj.get("env").is_some_and(serde_json::Value::is_object) {
        let drv_path = root_obj
            .get("drvPath")
            .or_else(|| root_obj.get("drv_path"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        return Ok(SelectedForeignDerivation {
            drv_path,
            target_drv: root_obj,
            closure_output_paths: Vec::new(),
        });
    }

    let drv_map = if let Some(derivations) = root_obj.get("derivations").and_then(serde_json::Value::as_object) {
        derivations
    } else {
        root_obj
    };

    if drv_map.is_empty() {
        return Err(FlakeDevShellBridgeError::InvalidForeignDrvJson("derivation map is empty".to_string()));
    }

    let mut entries: Vec<(String, &'a serde_json::Map<String, serde_json::Value>)> = Vec::with_capacity(drv_map.len());
    let mut referenced_drvs = BTreeSet::new();

    for (raw_key, val) in drv_map {
        let drv_obj = val.as_object().ok_or_else(|| {
            FlakeDevShellBridgeError::InvalidForeignDrvJson(format!("entry '{raw_key}' must be a derivation object"))
        })?;
        if !drv_obj.get("env").is_some_and(serde_json::Value::is_object) {
            return Err(FlakeDevShellBridgeError::InvalidForeignDrvJson(format!(
                "entry '{raw_key}' is missing object field 'env'"
            )));
        }
        if let Some(input_drvs) = drv_obj.get("inputDrvs").and_then(serde_json::Value::as_object) {
            for dep_key in input_drvs.keys() {
                referenced_drvs.insert(normalize_drv_key(dep_key));
            }
        }
        entries.push((normalize_drv_key(raw_key), drv_obj));
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let root_idx = entries
        .iter()
        .position(|(key, obj)| {
            !referenced_drvs.contains(key)
                && obj
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|drv_name| drv_name == requested_name || drv_name.contains(requested_name))
        })
        .or_else(|| entries.iter().position(|(key, _)| !referenced_drvs.contains(key)))
        .unwrap_or(0);

    let (root_drv_path, root_drv) = (&entries[root_idx].0, entries[root_idx].1);

    let mut closure_output_paths = Vec::new();
    for (idx, (_, drv_obj)) in entries.iter().enumerate() {
        if idx == root_idx {
            continue;
        }
        if let Some(outputs) = drv_obj.get("outputs").and_then(serde_json::Value::as_object) {
            for output_val in outputs.values() {
                if let Some(path) =
                    output_val.as_object().and_then(|obj| obj.get("path")).and_then(serde_json::Value::as_str)
                {
                    closure_output_paths.push(path.to_string());
                }
            }
        }
    }

    Ok(SelectedForeignDerivation {
        drv_path: Some(root_drv_path.clone()),
        target_drv: root_drv,
        closure_output_paths,
    })
}

fn scan_foreign_drv_structural_fields(
    drv_obj: &serde_json::Map<String, serde_json::Value>,
    store_paths: &mut BTreeSet<String>,
) -> Result<(), FlakeDevShellBridgeError> {
    if let Some(builder) = drv_obj.get("builder").and_then(serde_json::Value::as_str) {
        scan_nix_store_paths(builder, store_paths)?;
    }
    if let Some(args) = drv_obj.get("args").and_then(serde_json::Value::as_array) {
        for arg in args {
            if let Some(arg_str) = arg.as_str() {
                scan_nix_store_paths(arg_str, store_paths)?;
            }
        }
    }
    if let Some(input_srcs) = drv_obj.get("inputSrcs").and_then(serde_json::Value::as_array) {
        for src in input_srcs {
            let src_str = src.as_str().ok_or_else(|| {
                FlakeDevShellBridgeError::InvalidForeignDrvJson("inputSrcs entries must be strings".to_string())
            })?;
            scan_nix_store_paths(src_str, store_paths)?;
        }
    }
    Ok(())
}

/// Locate the newest non-empty `nix-direnv` cache file `<project_dir>/.direnv/flake-profile-*.rc`
/// sorted by modification time descending (with deterministic filename tie-breaking).
pub fn find_newest_nix_direnv_rc(project_dir: &Path) -> Option<PathBuf> {
    let direnv_dir = project_dir.join(".direnv");
    let entries = fs::read_dir(&direnv_dir).ok()?;
    let mut best: Option<(SystemTime, String, PathBuf)> = None;

    for entry_res in entries.take(MAX_DIRENV_DIR_SCAN_ENTRIES) {
        let Ok(entry) = entry_res else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.starts_with("flake-profile-") || !name_str.ends_with(".rc") {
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

/// Auto-import a cached `nix-direnv` `.direnv/flake-profile-*.rc` environment from `project_dir`
/// with zero Nix evaluation.
///
/// Returns `Ok(None)` when no non-empty `.direnv/flake-profile-*.rc` cache file exists.
pub fn import_from_nix_direnv_rc(
    project_dir: &Path,
    system: &str,
) -> Result<Option<FlakeDevShellLock>, FlakeDevShellBridgeError> {
    Ok(import_from_nix_direnv_rc_with_path(project_dir, system)?.map(|(_, lock)| lock))
}

pub(crate) fn import_from_nix_direnv_rc_with_path(
    project_dir: &Path,
    system: &str,
) -> Result<Option<(PathBuf, FlakeDevShellLock)>, FlakeDevShellBridgeError> {
    validate_system(system)?;
    let Some(rc_path) = find_newest_nix_direnv_rc(project_dir) else {
        return Ok(None);
    };
    let bytes = read_bounded_file(&rc_path, "nix-direnv flake-profile .rc", MAX_INPUT_JSON_BYTES)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|err| FlakeDevShellBridgeError::InvalidDirenvRc(format!("input is not valid UTF-8: {err}")))?;
    if text.trim().is_empty() {
        return Ok(None);
    }

    let mut lock = parse_nix_shell_env_script(text, "default", system, false)?;
    let flake_lock_path = project_dir.join("flake.lock");
    if flake_lock_path.is_file() {
        let flake_lock_bytes = read_bounded_file(&flake_lock_path, "flake.lock", MAX_FLAKE_LOCK_BYTES)?;
        lock.flake_lock_blake3 = Some(hash_flake_lock_bytes(&flake_lock_bytes));
    }

    Ok(Some((rc_path, lock)))
}

/// Parse evaluated Nix / devenv / `nix-direnv` shell-script environment dumps into a
/// [`FlakeDevShellLock`], stripping Nix builder-internal / sandbox variables and `/build` PATH
/// segments while preserving all valid user/toolchain env vars, `PATH` entries, `shellHook` /
/// `enterShell`, and referenced `/nix/store/...` paths.
pub(crate) fn parse_nix_shell_env_script(
    script: &str,
    name: &str,
    system: &str,
    allow_bare_without_export: bool,
) -> Result<FlakeDevShellLock, FlakeDevShellBridgeError> {
    validate_devshell_name(name)?;
    validate_system(system)?;

    let mut env = BTreeMap::new();
    let mut pending_bare: BTreeMap<String, String> = BTreeMap::new();
    let mut exported_names: BTreeSet<String> = BTreeSet::new();
    let mut saw_standalone_export = false;
    let mut path_entries = Vec::new();
    let mut path_seen = BTreeSet::new();
    let mut hook: Option<String> = None;
    let mut enter_shell_hook: Option<String> = None;
    let mut store_paths = BTreeSet::new();
    let mut parsed_assignments = 0usize;

    let bytes = script.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() {
        idx = skip_ws_and_comments(script, idx);
        if idx >= bytes.len() {
            break;
        }
        if bytes[idx] == b';' {
            idx += 1;
            continue;
        }

        // Check for bash function definition (`name () { ... }`, `name ()\n{\n...\n}`, or `function name {
        // ... }`).
        if let Some((fn_name, body, next_idx)) = try_parse_shell_function(script, idx) {
            scan_nix_store_paths(&body, &mut store_paths)?;
            if fn_name == "enterShell" && !body.trim().is_empty() {
                enter_shell_hook = Some(body.trim().to_string());
            } else if fn_name == "shellHook" && hook.is_none() && !body.trim().is_empty() {
                hook = Some(body.trim().to_string());
            }
            idx = next_idx;
            continue;
        }

        let (stmt_kind, after_prefix) = consume_shell_statement_prefix(script, idx);
        match stmt_kind {
            ShellStmtKind::SkipLine => {
                let next_idx = skip_to_statement_end(script, after_prefix);
                scan_nix_store_paths(&script[idx..next_idx], &mut store_paths)?;
                idx = next_idx;
            }
            ShellStmtKind::Unset => {
                let next_idx = skip_to_statement_end(script, after_prefix);
                for var_name in script[after_prefix..next_idx].split_whitespace() {
                    let clean = var_name.trim_end_matches(';');
                    if clean == "shellHook" {
                        hook = None;
                    } else if !clean.starts_with('-') {
                        env.remove(clean);
                        pending_bare.remove(clean);
                    }
                }
                idx = next_idx;
            }
            ShellStmtKind::ExportDecl { is_export_keyword } => {
                let mut pos = after_prefix;
                let mut consumed_any = false;
                while pos < bytes.len() {
                    pos = skip_horizontal_ws(script, pos);
                    if pos >= bytes.len() || matches!(bytes[pos], b'\n' | b'\r' | b';' | b'#') {
                        if pos < bytes.len() && bytes[pos] == b';' {
                            pos += 1;
                        }
                        break;
                    }
                    if let Some((key, value, next_pos)) = try_parse_shell_assignment(script, pos)? {
                        consumed_any = true;
                        parsed_assignments += 1;
                        pending_bare.remove(&key);
                        exported_names.insert(key.clone());
                        if key == "enterShell" {
                            scan_nix_store_paths(&value, &mut store_paths)?;
                            if !value.trim().is_empty() {
                                enter_shell_hook = Some(value);
                            }
                        } else {
                            ingest_shell_env_pair(
                                &key,
                                &value,
                                &mut env,
                                &mut path_entries,
                                &mut path_seen,
                                &mut hook,
                                &mut store_paths,
                            )?;
                        }
                        pos = next_pos;
                    } else if let Some((ident, next_pos)) = read_shell_export_ident(script, pos) {
                        consumed_any = true;
                        if is_export_keyword {
                            saw_standalone_export = true;
                        }
                        exported_names.insert(ident.to_string());
                        if let Some(pending_val) = pending_bare.remove(ident) {
                            parsed_assignments += 1;
                            if ident == "enterShell" {
                                if !pending_val.trim().is_empty() {
                                    enter_shell_hook = Some(pending_val);
                                }
                            } else {
                                ingest_shell_env_pair(
                                    ident,
                                    &pending_val,
                                    &mut env,
                                    &mut path_entries,
                                    &mut path_seen,
                                    &mut hook,
                                    &mut store_paths,
                                )?;
                            }
                        }
                        pos = next_pos;
                    } else {
                        pos = skip_to_statement_end(script, pos);
                        break;
                    }
                }
                if !consumed_any {
                    let next_idx = skip_to_statement_end(script, after_prefix);
                    scan_nix_store_paths(&script[idx..next_idx], &mut store_paths)?;
                    idx = next_idx;
                } else {
                    idx = pos;
                }
            }
            ShellStmtKind::Bare => {
                if let Some((key, value, next_idx)) = try_parse_shell_assignment(script, after_prefix)? {
                    if !key.starts_with("nix_saved_") {
                        if !should_skip_store_scan_for_key(&key) {
                            scan_nix_store_paths(&value, &mut store_paths)?;
                        }
                        if !is_shell_self_restore_placeholder(&key, &value) {
                            parsed_assignments += 1;
                            if key == "PATH" {
                                parse_path_entries(&value, &mut path_entries, &mut path_seen)?;
                            } else if key == "shellHook" {
                                if !value.trim().is_empty() {
                                    hook = Some(value);
                                }
                            } else if key == "enterShell" {
                                if !value.trim().is_empty() {
                                    enter_shell_hook = Some(value);
                                }
                            } else if exported_names.contains(&key) {
                                ingest_shell_env_pair(
                                    &key,
                                    &value,
                                    &mut env,
                                    &mut path_entries,
                                    &mut path_seen,
                                    &mut hook,
                                    &mut store_paths,
                                )?;
                            } else {
                                pending_bare.insert(key, value);
                            }
                        }
                    }
                    idx = next_idx;
                } else {
                    let next_idx = skip_to_statement_end(script, after_prefix);
                    scan_nix_store_paths(&script[idx..next_idx], &mut store_paths)?;
                    idx = next_idx;
                }
            }
        }
    }

    if allow_bare_without_export && !saw_standalone_export {
        for (key, value) in pending_bare {
            if !env.contains_key(&key) {
                ingest_shell_env_pair(
                    &key,
                    &value,
                    &mut env,
                    &mut path_entries,
                    &mut path_seen,
                    &mut hook,
                    &mut store_paths,
                )?;
            }
        }
    }

    if hook.is_none() {
        hook = enter_shell_hook;
    }

    if parsed_assignments == 0 && hook.is_none() && path_entries.is_empty() {
        return Err(FlakeDevShellBridgeError::InvalidDirenvRc(
            "no recognizable shell environment assignments found".to_string(),
        ));
    }

    Ok(FlakeDevShellLock {
        schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
        name: name.to_string(),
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

fn ingest_shell_env_pair(
    key: &str,
    value: &str,
    env: &mut BTreeMap<String, String>,
    path_entries: &mut Vec<PathBuf>,
    path_seen: &mut BTreeSet<String>,
    hook: &mut Option<String>,
    store_paths: &mut BTreeSet<String>,
) -> Result<(), FlakeDevShellBridgeError> {
    if key.is_empty() || !is_valid_env_identifier(key) || key.starts_with("nix_saved_") {
        return Ok(());
    }
    if !should_skip_store_scan_for_key(key) {
        scan_nix_store_paths(value, store_paths)?;
    }
    if is_shell_self_restore_placeholder(key, value) {
        return Ok(());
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

fn is_shell_self_restore_placeholder(key: &str, value: &str) -> bool {
    if value.contains("${nix_saved_") || value.contains("$nix_saved_") {
        return true;
    }
    let trimmed = value.trim();
    trimmed == format!("${{{key}:-}}") || trimmed == format!("${{{key}-}}")
}

fn is_valid_env_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellStmtKind {
    ExportDecl { is_export_keyword: bool },
    Bare,
    Unset,
    SkipLine,
}

fn consume_shell_statement_prefix(script: &str, start: usize) -> (ShellStmtKind, usize) {
    let Some((word, mut pos)) = read_shell_word(script, start) else {
        return (ShellStmtKind::Bare, start);
    };
    match word {
        "export" => {
            pos = skip_horizontal_ws(script, pos);
            while let Some((flag, after_flag)) = read_shell_flag(script, pos) {
                if flag == "--" {
                    pos = skip_horizontal_ws(script, after_flag);
                    break;
                }
                if flag.contains('f') || flag.contains('n') {
                    return (ShellStmtKind::SkipLine, after_flag);
                }
                pos = skip_horizontal_ws(script, after_flag);
            }
            (
                ShellStmtKind::ExportDecl {
                    is_export_keyword: true,
                },
                pos,
            )
        }
        "declare" | "typeset" => {
            pos = skip_horizontal_ws(script, pos);
            let mut is_exported = false;
            while let Some((flag, after_flag)) = read_shell_flag(script, pos) {
                if flag == "--" {
                    pos = skip_horizontal_ws(script, after_flag);
                    break;
                }
                if flag.contains('f') || flag.contains('F') || flag.contains('a') || flag.contains('A') {
                    return (ShellStmtKind::SkipLine, after_flag);
                }
                if flag.contains('x') {
                    is_exported = true;
                }
                pos = skip_horizontal_ws(script, after_flag);
            }
            if is_exported {
                (
                    ShellStmtKind::ExportDecl {
                        is_export_keyword: false,
                    },
                    pos,
                )
            } else {
                (ShellStmtKind::Bare, pos)
            }
        }
        "unset" => {
            pos = skip_horizontal_ws(script, pos);
            (ShellStmtKind::Unset, pos)
        }
        "local" | "readonly" | "eval" | "source" | "." | "if" | "then" | "else" | "elif" | "fi" | "for" | "while"
        | "do" | "done" | "case" | "esac" | "return" | "set" | "shopt" => (ShellStmtKind::SkipLine, pos),
        _ => (ShellStmtKind::Bare, start),
    }
}

fn read_shell_word(script: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = script.as_bytes();
    let mut end = start;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'.')) {
        end += 1;
    }
    if end == start {
        return None;
    }
    if end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\n' | b'\r' | b';') {
        return None;
    }
    Some((&script[start..end], end))
}

fn read_shell_export_ident(script: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = script.as_bytes();
    if start >= bytes.len() || !(bytes[start].is_ascii_alphabetic() || bytes[start] == b'_') {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    if end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'#') {
        return None;
    }
    Some((&script[start..end], end))
}

fn read_shell_flag(script: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = script.as_bytes();
    if start >= bytes.len() || bytes[start] != b'-' {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && !matches!(bytes[end], b' ' | b'\t' | b'\n' | b'\r' | b';') {
        end += 1;
    }
    Some((&script[start..end], end))
}

fn try_parse_shell_function(script: &str, start: usize) -> Option<(String, String, usize)> {
    let bytes = script.as_bytes();
    let mut pos = start;

    let mut saw_function_kw = false;
    if let Some((word, after)) = read_shell_word(script, pos)
        && word == "function"
    {
        saw_function_kw = true;
        pos = skip_horizontal_ws(script, after);
    }

    let name_start = pos;
    while pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'_' | b'-')) {
        pos += 1;
    }
    if pos == name_start {
        return None;
    }
    let fn_name = &script[name_start..pos];
    if !is_valid_env_identifier(fn_name) && !saw_function_kw {
        // Allow hyphenated bash function names when followed by `()`.
        if !(bytes[name_start].is_ascii_alphabetic() || bytes[name_start] == b'_') {
            return None;
        }
    }

    pos = skip_horizontal_ws(script, pos);
    let mut saw_parens = false;
    if pos + 1 < bytes.len() && bytes[pos] == b'(' && bytes[pos + 1] == b')' {
        saw_parens = true;
        pos += 2;
    }
    if !saw_parens && !saw_function_kw {
        return None;
    }

    pos = skip_ws_and_comments(script, pos);
    if pos >= bytes.len() || bytes[pos] != b'{' {
        return None;
    }

    let body_start = pos + 1;
    let mut depth = 1usize;
    let mut prev_comment_boundary = true;
    pos = body_start;
    while pos < bytes.len() && depth > 0 {
        match bytes[pos] {
            b'$' if pos + 1 < bytes.len() && bytes[pos + 1] == b'\'' => {
                pos += 2;
                while pos < bytes.len() && bytes[pos] != b'\'' {
                    if bytes[pos] == b'\\' && pos + 1 < bytes.len() {
                        pos += 2;
                    } else {
                        pos += 1;
                    }
                }
                if pos < bytes.len() {
                    pos += 1;
                }
                prev_comment_boundary = false;
            }
            b'\'' => {
                pos += 1;
                while pos < bytes.len() && bytes[pos] != b'\'' {
                    pos += 1;
                }
                if pos < bytes.len() {
                    pos += 1;
                }
                prev_comment_boundary = false;
            }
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
                prev_comment_boundary = false;
            }
            b'\\' if pos + 1 < bytes.len() => {
                pos += 2;
                prev_comment_boundary = false;
            }
            b'#' if prev_comment_boundary => {
                while pos < bytes.len() && bytes[pos] != b'\n' {
                    pos += 1;
                }
                prev_comment_boundary = true;
            }
            b'{' => {
                depth += 1;
                pos += 1;
                prev_comment_boundary = true;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    let body = script[body_start..pos].to_string();
                    return Some((fn_name.to_string(), body, pos + 1));
                }
                pos += 1;
                prev_comment_boundary = false;
            }
            b => {
                prev_comment_boundary = matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b';' | b'(' | b'|' | b'&');
                pos += 1;
            }
        }
    }

    None
}

fn try_parse_shell_assignment(
    script: &str,
    start: usize,
) -> Result<Option<(String, String, usize)>, FlakeDevShellBridgeError> {
    let bytes = script.as_bytes();
    let mut pos = start;
    if pos >= bytes.len() {
        return Ok(None);
    }

    let key_start = pos;
    if !(bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_') {
        return Ok(None);
    }
    pos += 1;
    while pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b'=' {
        return Ok(None);
    }
    if pos + 1 < bytes.len() && bytes[pos + 1] == b'=' {
        return Ok(None);
    }

    let key = script[key_start..pos].to_string();
    pos += 1; // skip '='

    let (value, next_pos) = parse_shell_value(script, pos)?;
    Ok(Some((key, value, next_pos)))
}

fn parse_shell_value(script: &str, start: usize) -> Result<(String, usize), FlakeDevShellBridgeError> {
    let bytes = script.as_bytes();
    let mut pos = start;
    let mut out = String::new();

    while pos < bytes.len() {
        match bytes[pos] {
            b' ' | b'\t' | b'\n' | b'\r' | b';' => break,
            b'#' if pos == start => break,
            b'\'' => {
                pos += 1;
                let seg_start = pos;
                while pos < bytes.len() && bytes[pos] != b'\'' {
                    pos += 1;
                }
                if pos >= bytes.len() {
                    return Err(FlakeDevShellBridgeError::InvalidDirenvRc(
                        "unterminated single-quoted string in shell assignment".to_string(),
                    ));
                }
                out.push_str(&script[seg_start..pos]);
                pos += 1;
            }
            b'$' if pos + 1 < bytes.len() && bytes[pos + 1] == b'\'' => {
                pos += 2;
                let (decoded, after_quote) = parse_ansi_c_quoted(script, pos)?;
                out.push_str(&decoded);
                pos = after_quote;
            }
            b'"' => {
                pos += 1;
                let (decoded, after_quote) = parse_double_quoted(script, pos)?;
                out.push_str(&decoded);
                pos = after_quote;
            }
            b'\\' => {
                pos += 1;
                if pos < bytes.len() {
                    if bytes[pos] == b'\n' {
                        pos += 1;
                    } else if let Some(ch) = script[pos..].chars().next() {
                        out.push(ch);
                        pos += ch.len_utf8();
                    }
                }
            }
            _ => {
                if let Some(ch) = script[pos..].chars().next() {
                    out.push(ch);
                    pos += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }

    if pos < bytes.len() && bytes[pos] == b';' {
        pos += 1;
    }

    Ok((out, pos))
}

fn parse_double_quoted(script: &str, start: usize) -> Result<(String, usize), FlakeDevShellBridgeError> {
    let bytes = script.as_bytes();
    let mut pos = start;
    let mut out = String::new();

    while pos < bytes.len() {
        match bytes[pos] {
            b'"' => return Ok((out, pos + 1)),
            b'\\' if pos + 1 < bytes.len() => {
                let next = bytes[pos + 1];
                match next {
                    b'"' | b'\\' | b'$' | b'`' => {
                        out.push(char::from(next));
                        pos += 2;
                    }
                    b'\n' => {
                        pos += 2;
                    }
                    _ => {
                        out.push('\\');
                        pos += 1;
                    }
                }
            }
            _ => {
                let Some(ch) = script[pos..].chars().next() else {
                    break;
                };
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
    }

    Err(FlakeDevShellBridgeError::InvalidDirenvRc(
        "unterminated double-quoted string in shell assignment".to_string(),
    ))
}

fn parse_ansi_c_quoted(script: &str, start: usize) -> Result<(String, usize), FlakeDevShellBridgeError> {
    let bytes = script.as_bytes();
    let mut pos = start;
    let mut out: Vec<u8> = Vec::new();

    while pos < bytes.len() {
        match bytes[pos] {
            b'\'' => {
                let decoded = String::from_utf8(out)
                    .unwrap_or_else(|err| String::from_utf8_lossy(&err.into_bytes()).into_owned());
                return Ok((decoded, pos + 1));
            }
            b'\\' if pos + 1 < bytes.len() => {
                pos += 1;
                match bytes[pos] {
                    b'n' => {
                        out.push(b'\n');
                        pos += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        pos += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        pos += 1;
                    }
                    b'a' => {
                        out.push(0x07);
                        pos += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        pos += 1;
                    }
                    b'e' | b'E' => {
                        out.push(0x1b);
                        pos += 1;
                    }
                    b'f' => {
                        out.push(0x0c);
                        pos += 1;
                    }
                    b'v' => {
                        out.push(0x0b);
                        pos += 1;
                    }
                    b'\\' => {
                        out.push(b'\\');
                        pos += 1;
                    }
                    b'\'' => {
                        out.push(b'\'');
                        pos += 1;
                    }
                    b'"' => {
                        out.push(b'"');
                        pos += 1;
                    }
                    b'?' => {
                        out.push(b'?');
                        pos += 1;
                    }
                    b'0'..=b'7' => {
                        let (val, used) = read_octal_digits(script, pos, 3);
                        out.push((val & 0xFF) as u8);
                        pos += used;
                    }
                    b'x' => {
                        pos += 1;
                        let (val, used) = read_hex_digits(script, pos, 2);
                        if used > 0 {
                            out.push((val & 0xFF) as u8);
                            pos += used;
                        } else {
                            out.extend_from_slice(b"\\x");
                        }
                    }
                    b'u' => {
                        pos += 1;
                        let (val, used) = read_hex_digits(script, pos, 4);
                        if used > 0 {
                            if let Some(ch) = char::from_u32(val) {
                                let mut buf = [0u8; 4];
                                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            }
                            pos += used;
                        } else {
                            out.extend_from_slice(b"\\u");
                        }
                    }
                    b'U' => {
                        pos += 1;
                        let (val, used) = read_hex_digits(script, pos, 8);
                        if used > 0 {
                            if let Some(ch) = char::from_u32(val) {
                                let mut buf = [0u8; 4];
                                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            }
                            pos += used;
                        } else {
                            out.extend_from_slice(b"\\U");
                        }
                    }
                    other => {
                        out.push(b'\\');
                        out.push(other);
                        pos += 1;
                    }
                }
            }
            b => {
                out.push(b);
                pos += 1;
            }
        }
    }

    Err(FlakeDevShellBridgeError::InvalidDirenvRc(
        "unterminated $'...' string in shell assignment".to_string(),
    ))
}

fn read_octal_digits(script: &str, start: usize, max_digits: usize) -> (u32, usize) {
    let bytes = script.as_bytes();
    let mut val = 0u32;
    let mut used = 0usize;
    while used < max_digits && start + used < bytes.len() {
        let b = bytes[start + used];
        if (b'0'..=b'7').contains(&b) {
            val = (val << 3) | u32::from(b - b'0');
            used += 1;
        } else {
            break;
        }
    }
    (val, used)
}

fn read_hex_digits(script: &str, start: usize, max_digits: usize) -> (u32, usize) {
    let bytes = script.as_bytes();
    let mut val = 0u32;
    let mut used = 0usize;
    while used < max_digits && start + used < bytes.len() {
        let b = bytes[start + used];
        let digit = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'a'..=b'f' => u32::from(b - b'a') + 10,
            b'A'..=b'F' => u32::from(b - b'A') + 10,
            _ => break,
        };
        val = (val << 4) | digit;
        used += 1;
    }
    (val, used)
}

fn skip_horizontal_ws(script: &str, mut pos: usize) -> usize {
    let bytes = script.as_bytes();
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    pos
}

fn skip_ws_and_comments(script: &str, mut pos: usize) -> usize {
    let bytes = script.as_bytes();
    while pos < bytes.len() {
        if bytes[pos].is_ascii_whitespace() {
            pos += 1;
        } else if bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
        } else {
            break;
        }
    }
    pos
}

fn skip_to_statement_end(script: &str, mut pos: usize) -> usize {
    let bytes = script.as_bytes();
    while pos < bytes.len() {
        match bytes[pos] {
            b'\n' => return pos + 1,
            b';' => return pos + 1,
            b'$' if pos + 1 < bytes.len() && bytes[pos + 1] == b'\'' => {
                pos += 2;
                while pos < bytes.len() && bytes[pos] != b'\'' {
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
            b'\'' => {
                pos += 1;
                while pos < bytes.len() && bytes[pos] != b'\'' {
                    pos += 1;
                }
                if pos < bytes.len() {
                    pos += 1;
                }
            }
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
            b'\\' if pos + 1 < bytes.len() => pos += 2,
            _ => pos += 1,
        }
    }
    pos
}

/// Capture a flake `devShell` live by invoking `nix print-dev-env --json
/// <flake_ref>#devShells.<system>.<name>`.
///
/// On a zero-Nix host where `nix` is absent, fails cleanly with an actionable error pointing to
/// `--from-nix-dev-env` or `.mantle/devshell-lock/<name>.json`.
pub fn capture_live_flake_devshell(
    flake_ref: &str,
    name: &str,
    system: &str,
    flake_lock_path: Option<&Path>,
) -> Result<FlakeDevShellLock, FlakeDevShellBridgeError> {
    capture_live_flake_devshell_with_binary(Path::new("nix"), flake_ref, name, system, flake_lock_path)
}

fn capture_live_flake_devshell_with_binary(
    nix_bin: &Path,
    flake_ref: &str,
    name: &str,
    system: &str,
    flake_lock_path: Option<&Path>,
) -> Result<FlakeDevShellLock, FlakeDevShellBridgeError> {
    validate_flake_ref(flake_ref)?;
    validate_devshell_name(name)?;
    validate_system(system)?;

    let installable = format!("{flake_ref}#devShells.{system}.{name}");
    let output = Command::new(nix_bin)
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "print-dev-env",
            "--json",
            &installable,
        ])
        .output()
        .map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                FlakeDevShellBridgeError::NixNotInstalled {
                    binary: nix_bin.display().to_string(),
                    installable: installable.clone(),
                    devshell_name: name.to_string(),
                }
            } else {
                FlakeDevShellBridgeError::Io {
                    context: format!("execute '{}'", nix_bin.display()),
                    source,
                }
            }
        })?;

    if !output.status.success() {
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let stderr_trimmed = stderr_raw.trim();
        let stderr = truncate_utf8_bytes(stderr_trimmed, MAX_STDERR_SNIPPET_BYTES).to_string();
        return Err(FlakeDevShellBridgeError::NixCommandFailed {
            installable,
            exit_code: output.status.code(),
            stderr,
        });
    }

    let flake_lock_bytes = match flake_lock_path {
        Some(path) => Some(read_bounded_file(path, "flake.lock", MAX_FLAKE_LOCK_BYTES)?),
        None => None,
    };

    import_from_nix_print_dev_env_json(&output.stdout, name, system, flake_lock_bytes.as_deref())
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn validate_lock(lock: &FlakeDevShellLock) -> Result<(), FlakeDevShellBridgeError> {
    if lock.schema != FLAKE_DEVSHELL_LOCK_SCHEMA {
        return Err(FlakeDevShellBridgeError::InvalidLockFile(format!(
            "unsupported schema '{}'; expected '{FLAKE_DEVSHELL_LOCK_SCHEMA}'",
            lock.schema
        )));
    }
    validate_devshell_name(&lock.name)?;
    validate_system(&lock.system)?;
    if lock.sidecar.version != SUPPORTED_SIDECAR_VERSION {
        return Err(FlakeDevShellBridgeError::InvalidLockFile(format!(
            "unsupported sidecar version {}; expected {SUPPORTED_SIDECAR_VERSION}",
            lock.sidecar.version
        )));
    }
    if let Some(ref digest) = lock.flake_lock_blake3
        && !crate::is_lower_hex_64(digest)
    {
        return Err(FlakeDevShellBridgeError::InvalidLockFile(format!(
            "flake_lock_blake3 '{digest}' is not a valid 64-char lowercase hex BLAKE3 digest"
        )));
    }
    Ok(())
}

/// Atomically persist `lock` to `<lock_dir>/<name>.json` via a same-directory temp file + rename.
pub fn write_devshell_lock(lock_dir: &Path, lock: &FlakeDevShellLock) -> Result<PathBuf, FlakeDevShellBridgeError> {
    validate_lock(lock)?;
    let final_path = devshell_lock_path(lock_dir, &lock.name)?;

    fs::create_dir_all(lock_dir).map_err(|source| FlakeDevShellBridgeError::Io {
        context: format!("create devShell lock directory '{}'", lock_dir.display()),
        source,
    })?;

    let mut encoded = serde_json::to_vec_pretty(lock)
        .map_err(|err| FlakeDevShellBridgeError::InvalidLockFile(format!("serialize lock JSON: {err}")))?;
    encoded.push(b'\n');

    let mut temp = tempfile::Builder::new()
        .prefix(&format!(".{}.tmp.", lock.name))
        .suffix(".json")
        .tempfile_in(lock_dir)
        .map_err(|source| FlakeDevShellBridgeError::Io {
            context: format!("create temporary lock file in '{}'", lock_dir.display()),
            source,
        })?;

    temp.as_file_mut().write_all(&encoded).and_then(|()| temp.as_file().sync_all()).map_err(|source| {
        FlakeDevShellBridgeError::Io {
            context: format!("write temporary lock file for '{}'", lock.name),
            source,
        }
    })?;

    temp.persist(&final_path).map_err(|err| FlakeDevShellBridgeError::Io {
        context: format!("atomically rename devShell lock to '{}'", final_path.display()),
        source: err.error,
    })?;

    debug_assert!(final_path.is_file());
    Ok(final_path)
}

/// Load and validate a persisted [`FlakeDevShellLock`] from `lock_path`.
pub fn load_devshell_lock(lock_path: &Path) -> Result<FlakeDevShellLock, FlakeDevShellBridgeError> {
    let bytes = read_bounded_file(lock_path, "devShell lock file", MAX_LOCK_FILE_BYTES)?;
    let lock: FlakeDevShellLock =
        serde_json::from_slice(&bytes).map_err(|err| FlakeDevShellBridgeError::InvalidLockFile(err.to_string()))?;
    validate_lock(&lock)?;
    Ok(lock)
}

/// Check whether `lock` is fresh relative to the current `flake.lock` on disk.
///
/// Fails closed (returns `Ok(false)`) whenever `flake_lock_blake3` does not match the current
/// `flake.lock` bytes, when a pinned `flake.lock` is missing, or when a `flake.lock` appeared
/// after an unpinned lock was created.
pub fn is_devshell_lock_fresh(
    lock: &FlakeDevShellLock,
    flake_lock_path: Option<&Path>,
) -> Result<bool, FlakeDevShellBridgeError> {
    validate_lock(lock)?;
    match flake_lock_path {
        None => Ok(lock.flake_lock_blake3.is_none()),
        Some(path) => {
            let disk_bytes = match fs::metadata(path) {
                Ok(meta) => {
                    let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
                    check_byte_bound("flake.lock", file_len, MAX_FLAKE_LOCK_BYTES)?;
                    let bytes = fs::read(path).map_err(|source| FlakeDevShellBridgeError::Io {
                        context: format!("read flake.lock '{}'", path.display()),
                        source,
                    })?;
                    check_byte_bound("flake.lock", bytes.len(), MAX_FLAKE_LOCK_BYTES)?;
                    Some(bytes)
                }
                Err(source) if source.kind() == io::ErrorKind::NotFound => None,
                Err(source) => {
                    return Err(FlakeDevShellBridgeError::Io {
                        context: format!("stat flake.lock '{}'", path.display()),
                        source,
                    });
                }
            };

            match (&lock.flake_lock_blake3, disk_bytes) {
                (Some(expected_hash), Some(current_bytes)) => {
                    let actual_hash = hash_flake_lock_bytes(&current_bytes);
                    Ok(actual_hash == *expected_hash)
                }
                (None, None) => Ok(true),
                (Some(_), None) | (None, Some(_)) => Ok(false),
            }
        }
    }
}

/// Render a standalone, zero-Nix Nickel `devShells.<name>` snippet embedding the lock's pinned
/// `store_paths`, `env`, `path_entries`, and `hook` so `mantle shell` can enter it directly.
pub fn render_crunch_devshell_ncl(lock: &FlakeDevShellLock) -> String {
    let mut out = String::new();
    out.push_str("# Generated by mantle flake devShell bridge (");
    out.push_str(&sanitize_comment(&lock.schema));
    out.push_str(")\n# Source devShell: ");
    out.push_str(&sanitize_comment(&lock.name));
    out.push_str(" (");
    out.push_str(&sanitize_comment(&lock.system));
    out.push_str(")\n");
    if let Some(ref digest) = lock.flake_lock_blake3 {
        out.push_str("# flake.lock blake3: ");
        out.push_str(&sanitize_comment(digest));
        out.push('\n');
    }
    if let Some(ref drv_path) = lock.drv_path {
        out.push_str("# source drv: ");
        out.push_str(&sanitize_comment(drv_path));
        out.push('\n');
    }

    let drv_name = format!("flake-devshell-{}", lock.name);
    let system_expr = if NICKEL_KNOWN_SYSTEMS.contains(&lock.system.as_str()) {
        format!("'{}", lock.system)
    } else {
        nickel_string_literal(&lock.system)
    };

    out.push_str("{\n");
    out.push_str("  devShells = {\n");
    out.push_str("    ");
    out.push_str(&nickel_string_literal(&lock.name));
    out.push_str(" = {\n");
    out.push_str("      name = ");
    out.push_str(&nickel_string_literal(&drv_name));
    out.push_str(",\n");
    out.push_str("      system = ");
    out.push_str(&system_expr);
    out.push_str(",\n");
    out.push_str("      builder = \"/bin/sh\",\n");
    out.push_str("      args = [\n");
    out.push_str("        \"-c\",\n");
    // The build sandbox has no ambient PATH / coreutils and mounts declared inputs under the
    // active store prefix: when the lock pins a coreutils, put its `bin` under both the Mantle and
    // Nix store roots on PATH so `mkdir` resolves for either prefix.
    let builder_coreutils = lock.store_paths.iter().find_map(|store_path| {
        let basename = store_path.rsplit('/').next().unwrap_or("");
        let pkg_part = crate::nixpkgs_adhoc::split_store_basename(basename)?;
        let is_coreutils = ["coreutils-", "coreutils-full-", "coreutils-static-"].iter().any(|prefix| {
            pkg_part
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
        });
        let is_shell_safe = basename.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b));
        (is_coreutils && is_shell_safe).then_some(basename)
    });
    let builder_path_prelude = builder_coreutils.map_or_else(String::new, |basename| {
        format!(
            "PATH={}/{basename}/bin:{}/{basename}/bin\nexport PATH\n",
            crunch_store::store_prefix::MANTLE_STORE_ROOT,
            crunch_store::store_prefix::NIX_STORE_ROOT,
        )
    });
    let builder_script = format!(
        "set -eu\n{builder_path_prelude}mkdir -p \"$out\"\nprintf '%s\\n' \"$MANTLE_SHELL_SIDECAR\" > \"$out/.crunch-shell.json\"\n"
    );
    out.push_str("        ");
    out.push_str(&nickel_string_literal(&builder_script));
    out.push_str(",\n");
    out.push_str("      ],\n");
    out.push_str("      outputs = [\"out\"],\n");

    if lock.store_paths.is_empty() {
        out.push_str("      inputs = [],\n");
    } else {
        out.push_str("      inputs = [\n");
        for store_path in &lock.store_paths {
            out.push_str("        ");
            out.push_str(&nickel_string_literal(store_path));
            out.push_str(",\n");
        }
        out.push_str("      ],\n");
    }

    out.push_str("      env = {\n");
    out.push_str("        MANTLE_SHELL_SIDECAR = std.serialize 'Json {\n");
    out.push_str(&format!("          version = {},\n", lock.sidecar.version));

    if lock.sidecar.env.is_empty() {
        out.push_str("          env = {},\n");
    } else {
        out.push_str("          env = {\n");
        for (key, value) in &lock.sidecar.env {
            out.push_str("            ");
            out.push_str(&nickel_string_literal(key));
            out.push_str(" = ");
            out.push_str(&nickel_string_literal(value));
            out.push_str(",\n");
        }
        out.push_str("          },\n");
    }

    if lock.sidecar.path_entries.is_empty() {
        out.push_str("          path_entries = [],\n");
    } else {
        out.push_str("          path_entries = [\n");
        for entry in &lock.sidecar.path_entries {
            out.push_str("            ");
            out.push_str(&nickel_string_literal(&entry.to_string_lossy()));
            out.push_str(",\n");
        }
        out.push_str("          ],\n");
    }

    match &lock.sidecar.hook {
        Some(hook_script) => {
            out.push_str("          hook = ");
            out.push_str(&nickel_string_literal(hook_script));
            out.push_str(",\n");
        }
        None => {
            out.push_str("          hook = null,\n");
        }
    }

    out.push_str("        },\n");
    out.push_str("      },\n");
    out.push_str("      addressing_mode = 'input-addressed,\n");
    out.push_str("    },\n");
    out.push_str("  },\n");
    out.push_str("  default = {\n");
    out.push_str("    shell = ");
    out.push_str(&nickel_string_literal(&lock.name));
    out.push_str(",\n");
    out.push_str("  },\n");
    out.push_str("}\n");
    out
}

fn sanitize_comment(value: &str) -> String {
    value.replace(['\n', '\r'], " ")
}

/// Escape an arbitrary UTF-8 string as a double-quoted Nickel string literal, including preventing
/// accidental `%{...}` Nickel string interpolation.
fn nickel_string_literal(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len().saturating_add(2));
    escaped.push('"');
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '%' if chars.peek() == Some(&'{') => escaped.push_str("\\%"),
            c if (c as u32) < 0x20 => {
                escaped.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => escaped.push(c),
        }
    }
    escaped.push('"');
    escaped
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;

    use crunch_shell::ShellSidecar;
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    use super::*;

    const RUSTC_STORE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-rustc-1.85.0";
    const CARGO_STORE: &str = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-cargo-1.85.0";
    const OPENSSL_STORE: &str = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-openssl-3.0.15-dev";
    const PKGCFG_STORE: &str = "/nix/store/3123456789abcdfghijklmnpqrsvwxyz-pkg-config-0.29.2";
    const CACERT_STORE: &str = "/nix/store/4123456789abcdfghijklmnpqrsvwxyz-cacert-2025";
    const GLIBC_STORE: &str = "/nix/store/5123456789abcdfghijklmnpqrsvwxyz-glibc-2.40-dev";
    const ZLIB_STORE: &str = "/nix/store/6123456789abcdfghijklmnpqrsvwxyz-zlib-1.3.1";
    const COREUTILS_STORE: &str = "/nix/store/7123456789abcdfghijklmnpqrsvwxyz-coreutils-9.5";
    const BASH_STORE: &str = "/nix/store/8123456789abcdfghijklmnpqrsvwxyz-bash-5.2";
    const DUMMY_OUT_STORE: &str = "/nix/store/9123456789abcdfghijklmnpqrsvwxyz-nix-shell";
    const SHELL_DRV: &str = "/nix/store/a123456789abcdfghijklmnpqrsvwxyz-nix-shell.drv";
    const RUSTC_DRV: &str = "/nix/store/b123456789abcdfghijklmnpqrsvwxyz-rustc-1.85.0.drv";

    fn realistic_print_dev_env_json() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "bashFunctions": {
                "addToSearchPath": "addToSearchPathWithCustomDelimiter : \"$@\""
            },
            "variables": {
                "PATH": {
                    "type": "exported",
                    "value": format!("{RUSTC_STORE}/bin:{CARGO_STORE}/bin:{RUSTC_STORE}/bin:")
                },
                "RUST_LOG": { "type": "exported", "value": "debug" },
                "NIX_CFLAGS_COMPILE": {
                    "type": "exported",
                    "value": format!("-isystem {GLIBC_STORE}/include -I{OPENSSL_STORE}/include")
                },
                "SSL_CERT_FILE": {
                    "type": "exported",
                    "value": format!("{CACERT_STORE}/etc/ssl/certs/ca-bundle.crt")
                },
                "shellHook": {
                    "type": "var",
                    "value": "export MANTLE_ACTIVE=1\nprintf 'ready %s\\n' \"%{literal}\""
                },
                "nativeBuildInputs": {
                    "type": "var",
                    "value": format!("{RUSTC_STORE} {PKGCFG_STORE}")
                },
                "buildInputs": {
                    "type": "var",
                    "value": format!("{OPENSSL_STORE} {ZLIB_STORE}")
                },
                "propagatedBuildInputs": {
                    "type": "array",
                    "value": [ZLIB_STORE, format!("{SHELL_DRV}")]
                },
                "extraMeta": {
                    "type": "associative",
                    "value": { "certs": format!("{CACERT_STORE}/etc") }
                },
                "out": { "type": "exported", "value": DUMMY_OUT_STORE },
                "TEMP": { "type": "exported", "value": "/build" },
                "TMP": { "type": "exported", "value": "/build" },
                "TMPDIR": { "type": "exported", "value": "/build" },
                "TEMPDIR": { "type": "exported", "value": "/build" },
                "HOME": { "type": "exported", "value": "/homeless-shelter" },
                "NIX_BUILD_TOP": { "type": "var", "value": "/build" },
                "SHLVL": { "type": "exported", "value": "2" },
                "PWD": { "type": "exported", "value": "/build" },
                "OLDPWD": { "type": "exported", "value": "/tmp" },
                "_": { "type": "exported", "value": format!("{COREUTILS_STORE}/bin/env") }
            }
        }))
        .expect("fixture serializes")
    }

    #[test]
    fn import_from_print_dev_env_extracts_env_paths_hook_and_store_paths() {
        let flake_lock = br#"{"nodes":{},"root":"root","version":7}"#;
        let lock = import_from_nix_print_dev_env_json(
            &realistic_print_dev_env_json(),
            "default",
            "x86_64-linux",
            Some(flake_lock),
        )
        .expect("realistic print-dev-env JSON parses");

        assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
        assert_eq!(lock.name, "default");
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.flake_lock_blake3, Some(hash_flake_lock_bytes(flake_lock)));
        assert_eq!(lock.drv_path, None);
        assert_eq!(lock.sidecar.version, 1);

        // Exported user env vars kept; transient builder noise, PATH, shellHook, and non-exported
        // vars excluded from sidecar.env.
        assert_eq!(lock.sidecar.env.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(
            lock.sidecar.env.get("SSL_CERT_FILE").map(String::as_str),
            Some(format!("{CACERT_STORE}/etc/ssl/certs/ca-bundle.crt").as_str())
        );
        for noisy in TRANSIENT_BUILDER_ENV_VARS {
            assert!(!lock.sidecar.env.contains_key(*noisy), "transient var {noisy} must be filtered");
        }
        assert!(!lock.sidecar.env.contains_key("PATH"));
        assert!(!lock.sidecar.env.contains_key("shellHook"));
        assert!(!lock.sidecar.env.contains_key("nativeBuildInputs"));
        assert!(!lock.sidecar.env.contains_key("buildInputs"));
        assert!(!lock.sidecar.env.contains_key("propagatedBuildInputs"));

        // PATH split, deduplicated preserving order, empty segments dropped.
        assert_eq!(lock.sidecar.path_entries, vec![
            PathBuf::from(format!("{RUSTC_STORE}/bin")),
            PathBuf::from(format!("{CARGO_STORE}/bin")),
        ]);

        assert_eq!(lock.sidecar.hook.as_deref(), Some("export MANTLE_ACTIVE=1\nprintf 'ready %s\\n' \"%{literal}\""));

        // Store paths deduplicated, sorted, roots only, excluding .drv, dummy out, and `_` noise.
        assert_eq!(lock.store_paths, vec![
            RUSTC_STORE.to_string(),
            CARGO_STORE.to_string(),
            OPENSSL_STORE.to_string(),
            PKGCFG_STORE.to_string(),
            CACERT_STORE.to_string(),
            GLIBC_STORE.to_string(),
            ZLIB_STORE.to_string(),
        ]);
    }

    #[test]
    fn import_from_foreign_drv_closure_map_extracts_inputs_hook_and_outputs() {
        let drv_json = serde_json::to_vec(&serde_json::json!({
            SHELL_DRV: {
                "name": "nix-shell",
                "system": "x86_64-linux",
                "builder": format!("{BASH_STORE}/bin/bash"),
                "args": ["-e", "/nix/store/c123456789abcdfghijklmnpqrsvwxyz-default-builder.sh"],
                "env": {
                    "PATH": "/path-not-set",
                    "nativeBuildInputs": format!("{RUSTC_STORE} {PKGCFG_STORE}"),
                    "buildInputs": OPENSSL_STORE,
                    "propagatedBuildInputs": ZLIB_STORE,
                    "RUST_BACKTRACE": "1",
                    "TEMP": "/tmp",
                    "HOME": "/homeless-shelter",
                    "out": DUMMY_OUT_STORE,
                    "shellHook": "echo entering foreign shell"
                },
                "outputs": {
                    "out": { "path": DUMMY_OUT_STORE }
                },
                "inputDrvs": {
                    RUSTC_DRV: ["out"]
                },
                "inputSrcs": [
                    "/nix/store/c123456789abcdfghijklmnpqrsvwxyz-default-builder.sh"
                ]
            },
            RUSTC_DRV: {
                "name": "rustc-1.85.0",
                "system": "x86_64-linux",
                "builder": format!("{BASH_STORE}/bin/bash"),
                "args": [],
                "env": {},
                "outputs": {
                    "out": { "path": RUSTC_STORE },
                    "doc": { "path": CARGO_STORE }
                },
                "inputDrvs": {},
                "inputSrcs": []
            }
        }))
        .expect("drv fixture serializes");

        let lock =
            import_from_foreign_drv_json(&drv_json, "dev", "x86_64-linux", None).expect("foreign drv JSON parses");

        assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
        assert_eq!(lock.name, "dev");
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.drv_path.as_deref(), Some(SHELL_DRV));
        assert_eq!(lock.flake_lock_blake3, None);
        assert_eq!(lock.sidecar.env.get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        assert!(!lock.sidecar.env.contains_key("TEMP"));
        assert!(!lock.sidecar.env.contains_key("HOME"));
        assert!(!lock.sidecar.env.contains_key("PATH"));
        assert!(!lock.sidecar.env.contains_key("shellHook"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("echo entering foreign shell"));

        // `/path-not-set` filtered; `<input>/bin` entries synthesized deterministically.
        assert_eq!(lock.sidecar.path_entries, vec![
            PathBuf::from(format!("{RUSTC_STORE}/bin")),
            PathBuf::from(format!("{PKGCFG_STORE}/bin")),
            PathBuf::from(format!("{OPENSSL_STORE}/bin")),
            PathBuf::from(format!("{ZLIB_STORE}/bin")),
        ]);

        // Includes root builder, inputSrcs, build inputs, and non-root derivation outputs; excludes
        // .drv paths and root dummy `out`.
        assert!(lock.store_paths.contains(&RUSTC_STORE.to_string()));
        assert!(lock.store_paths.contains(&CARGO_STORE.to_string()));
        assert!(lock.store_paths.contains(&OPENSSL_STORE.to_string()));
        assert!(lock.store_paths.contains(&PKGCFG_STORE.to_string()));
        assert!(lock.store_paths.contains(&ZLIB_STORE.to_string()));
        assert!(lock.store_paths.contains(&BASH_STORE.to_string()));
        assert!(
            lock.store_paths
                .contains(&"/nix/store/c123456789abcdfghijklmnpqrsvwxyz-default-builder.sh".to_string())
        );
        assert!(!lock.store_paths.iter().any(|p| p.ends_with(".drv")));
        assert!(!lock.store_paths.contains(&DUMMY_OUT_STORE.to_string()));
    }

    #[test]
    fn import_from_single_foreign_drv_object_works() {
        let single_drv = serde_json::to_vec(&serde_json::json!({
            "name": "single-shell",
            "system": "aarch64-linux",
            "builder": "/bin/sh",
            "env": {
                "PATH": format!("{CARGO_STORE}/bin"),
                "FOO": "bar"
            },
            "inputDrvs": {},
            "inputSrcs": []
        }))
        .expect("single drv serializes");

        let lock =
            import_from_foreign_drv_json(&single_drv, "arm", "aarch64-linux", None).expect("single drv object parses");
        assert_eq!(lock.drv_path, None);
        assert_eq!(lock.sidecar.env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(lock.sidecar.path_entries, vec![PathBuf::from(format!("{CARGO_STORE}/bin"))]);
        assert_eq!(lock.store_paths, vec![CARGO_STORE.to_string()]);
    }

    #[test]
    fn lock_write_load_roundtrip_and_flake_lock_freshness() {
        let tmp = tempdir().expect("tempdir");
        let flake_lock_path = tmp.path().join("flake.lock");
        let initial_flake_lock = br#"{"nodes":{"nixpkgs":{"locked":{"rev":"aaa"}}},"root":"root","version":7}"#;
        fs::write(&flake_lock_path, initial_flake_lock).expect("write initial flake.lock");

        let lock = import_from_nix_print_dev_env_json(
            &realistic_print_dev_env_json(),
            "rust-dev",
            "x86_64-linux",
            Some(initial_flake_lock),
        )
        .expect("import lock");

        let lock_dir = tmp.path().join(".mantle").join("devshell-lock");
        let written_path = write_devshell_lock(&lock_dir, &lock).expect("atomic write lock");
        assert_eq!(written_path, lock_dir.join("rust-dev.json"));

        // Verify no leftover temp files remain in lock_dir.
        let dir_entries: Vec<String> = fs::read_dir(&lock_dir)
            .expect("read lock dir")
            .map(|e| e.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(dir_entries, vec!["rust-dev.json".to_string()]);

        let loaded = load_devshell_lock(&written_path).expect("load lock");
        assert_eq!(loaded, lock);

        // Fresh when flake.lock matches.
        assert!(is_devshell_lock_fresh(&loaded, Some(&flake_lock_path)).expect("fresh check"));

        // Stale after modifying flake.lock.
        fs::write(&flake_lock_path, br#"{"nodes":{"nixpkgs":{"locked":{"rev":"bbb"}}},"root":"root","version":7}"#)
            .expect("modify flake.lock");
        assert!(!is_devshell_lock_fresh(&loaded, Some(&flake_lock_path)).expect("stale check"));

        // Stale if pinned flake.lock is deleted or omitted.
        fs::remove_file(&flake_lock_path).expect("remove flake.lock");
        assert!(!is_devshell_lock_fresh(&loaded, Some(&flake_lock_path)).expect("missing flake.lock check"));
        assert!(!is_devshell_lock_fresh(&loaded, None).expect("omitted flake.lock check"));
    }

    #[test]
    fn rendered_crunch_devshell_ncl_evaluates_and_roundtrips_sidecar() {
        let flake_lock = br#"{"version":7}"#;
        let lock = import_from_nix_print_dev_env_json(
            &realistic_print_dev_env_json(),
            "default",
            "x86_64-linux",
            Some(flake_lock),
        )
        .expect("import lock");

        let ncl = render_crunch_devshell_ncl(&lock);
        assert!(ncl.contains("devShells = {"));
        assert!(ncl.contains("MANTLE_SHELL_SIDECAR"));

        // Evaluate the rendered Nickel directly with crunch-eval and verify both the JSON output
        // and the embedded ShellSidecar round-trip with zero Nix!
        let evaluated_json =
            crunch_eval::evaluate_str_to_json(&ncl, &[]).expect("rendered Nickel must evaluate cleanly");
        let evaluated: serde_json::Value =
            serde_json::from_str(&evaluated_json).expect("evaluated Nickel output is valid JSON");

        let default_drv = &evaluated["devShells"]["default"];
        assert_eq!(default_drv["name"], "flake-devshell-default");
        assert_eq!(default_drv["system"], "x86_64-linux");
        assert_eq!(default_drv["builder"], "/bin/sh");
        assert_eq!(default_drv["addressing_mode"], "input-addressed");
        assert_eq!(evaluated["default"]["shell"], "default");

        let evaluated_inputs: Vec<String> = default_drv["inputs"]
            .as_array()
            .expect("inputs array")
            .iter()
            .map(|v| v.as_str().expect("input string").to_string())
            .collect();
        assert_eq!(evaluated_inputs, lock.store_paths);

        let sidecar_json = default_drv["env"]["MANTLE_SHELL_SIDECAR"].as_str().expect("MANTLE_SHELL_SIDECAR string");
        let parsed_sidecar = ShellSidecar::from_json(sidecar_json).expect("embedded sidecar parses via crunch-shell");
        assert_eq!(parsed_sidecar, lock.sidecar);

        // Also confirm the devShell derivation deserializes cleanly into CrunchDerivation.
        let extract_drv_expr = format!("({ncl}).devShells.\"default\"");
        let crunch_drv: crunch_glue::CrunchDerivation =
            crunch_eval::evaluate_str_and_deserialize(&extract_drv_expr, &[])
                .expect("devShells.default must deserialize into CrunchDerivation");
        assert_eq!(crunch_drv.name, "flake-devshell-default");
        assert_eq!(crunch_drv.system, "x86_64-linux");
        assert_eq!(crunch_drv.inputs.len(), lock.store_paths.len());
    }

    #[test]
    fn fail_closed_on_invalid_json() {
        let err = import_from_nix_print_dev_env_json(b"{not-json", "default", "x86_64-linux", None).unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::InvalidDevEnvJson(_)));

        let err = import_from_nix_print_dev_env_json(b"{}", "default", "x86_64-linux", None).unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::InvalidDevEnvJson(_)));

        let err = import_from_foreign_drv_json(b"[]", "default", "x86_64-linux", None).unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::InvalidForeignDrvJson(_)));

        let err = import_from_foreign_drv_json(b"{}", "default", "x86_64-linux", None).unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::InvalidForeignDrvJson(_)));

        let tmp = tempdir().expect("tempdir");
        let bad_lock = tmp.path().join("bad.json");
        fs::write(&bad_lock, br#"{"schema":"wrong.v0","name":"ok","system":"x86_64-linux","store_paths":[],"sidecar":{"version":1,"env":{},"path_entries":[],"hook":null}}"#)
            .expect("write bad lock");
        let err = load_devshell_lock(&bad_lock).unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::InvalidLockFile(_)));
    }

    #[test]
    fn fail_closed_on_path_traversal_devshell_names() {
        let invalid_names = [
            "../evil", "..", ".", "foo/bar", "foo\\bar", ".hidden", "-flag", "", "a b",
        ];
        let tmp = tempdir().expect("tempdir");
        for bad_name in invalid_names {
            let err =
                import_from_nix_print_dev_env_json(&realistic_print_dev_env_json(), bad_name, "x86_64-linux", None)
                    .unwrap_err();
            assert!(
                matches!(err, FlakeDevShellBridgeError::InvalidDevShellName { .. }),
                "expected InvalidDevShellName for '{bad_name}', got {err:?}"
            );

            let err = devshell_lock_path(tmp.path(), bad_name).unwrap_err();
            assert!(matches!(err, FlakeDevShellBridgeError::InvalidDevShellName { .. }));

            let malicious_lock = FlakeDevShellLock {
                schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
                name: bad_name.to_string(),
                system: "x86_64-linux".to_string(),
                flake_lock_blake3: None,
                drv_path: None,
                store_paths: Vec::new(),
                sidecar: ShellSidecar {
                    version: 1,
                    env: BTreeMap::new(),
                    path_entries: Vec::new(),
                    hook: None,
                },
            };
            let err = write_devshell_lock(tmp.path(), &malicious_lock).unwrap_err();
            assert!(matches!(err, FlakeDevShellBridgeError::InvalidDevShellName { .. }));
        }
    }

    #[test]
    fn missing_nix_binary_produces_actionable_zero_nix_error() {
        let missing_bin = Path::new("/nonexistent/mantle-zero-nix-test/nix");
        let err =
            capture_live_flake_devshell_with_binary(missing_bin, ".", "default", "x86_64-linux", None).unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::NixNotInstalled { .. }));
        let msg = err.to_string();
        assert!(msg.contains("--from-nix-dev-env"), "missing --from-nix-dev-env hint: {msg}");
        assert!(msg.contains(".mantle/devshell-lock/default.json"), "missing lock path hint: {msg}");
        assert!(msg.contains(".#devShells.x86_64-linux.default"), "missing installable: {msg}");
    }

    #[test]
    fn import_from_nix_v4_derivations_envelope() {
        let v4_json = serde_json::to_vec(&serde_json::json!({
            "version": 4,
            "derivations": {
                "a123456789abcdfghijklmnpqrsvwxyz-nix-shell.drv": {
                    "name": "nix-shell",
                    "system": "x86_64-linux",
                    "builder": format!("{BASH_STORE}/bin/bash"),
                    "args": [],
                    "env": {
                        "nativeBuildInputs": RUSTC_STORE,
                        "shellHook": "   "
                    },
                    "outputs": { "out": { "path": DUMMY_OUT_STORE } },
                    "inputDrvs": {},
                    "inputSrcs": []
                }
            }
        }))
        .expect("v4 drv fixture serializes");

        let lock = import_from_foreign_drv_json(&v4_json, "default", "x86_64-linux", None)
            .expect("v4 derivations envelope parses");
        assert_eq!(lock.drv_path.as_deref(), Some(SHELL_DRV));
        assert_eq!(lock.sidecar.hook, None);
        assert_eq!(lock.sidecar.path_entries, vec![PathBuf::from(format!("{RUSTC_STORE}/bin"))]);
        assert!(lock.store_paths.contains(&RUSTC_STORE.to_string()));
        assert!(lock.store_paths.contains(&BASH_STORE.to_string()));
    }

    #[test]
    fn rendered_ncl_with_no_hook_evaluates_null_hook() {
        let lock = FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "minimal".to_string(),
            system: "aarch64-linux".to_string(),
            flake_lock_blake3: None,
            drv_path: None,
            store_paths: vec![RUSTC_STORE.to_string()],
            sidecar: ShellSidecar {
                version: 1,
                env: BTreeMap::new(),
                path_entries: vec![PathBuf::from(format!("{RUSTC_STORE}/bin"))],
                hook: None,
            },
        };

        let ncl = render_crunch_devshell_ncl(&lock);
        let evaluated_json = crunch_eval::evaluate_str_to_json(&ncl, &[]).expect("minimal ncl evaluates");
        let evaluated: serde_json::Value = serde_json::from_str(&evaluated_json).expect("valid JSON");
        let sidecar_json =
            evaluated["devShells"]["minimal"]["env"]["MANTLE_SHELL_SIDECAR"].as_str().expect("sidecar string");
        let parsed = ShellSidecar::from_json(sidecar_json).expect("parse sidecar");
        assert_eq!(parsed, lock.sidecar);
    }

    #[test]
    fn unpinned_lock_becomes_stale_if_flake_lock_appears() {
        let tmp = tempdir().expect("tempdir");
        let flake_lock_path = tmp.path().join("flake.lock");

        let unpinned =
            import_from_nix_print_dev_env_json(&realistic_print_dev_env_json(), "default", "x86_64-linux", None)
                .expect("import unpinned");

        assert!(is_devshell_lock_fresh(&unpinned, None).expect("unpinned fresh without path"));
        assert!(is_devshell_lock_fresh(&unpinned, Some(&flake_lock_path)).expect("unpinned fresh when absent"));

        fs::write(&flake_lock_path, br#"{"version":7}"#).expect("write flake.lock");
        assert!(!is_devshell_lock_fresh(&unpinned, Some(&flake_lock_path)).expect("unpinned stale when lock exists"));
    }

    #[cfg(unix)]
    #[test]
    fn capture_live_rejects_option_injection_and_handles_stub_nix_binary() {
        use std::os::unix::fs::PermissionsExt;

        let err = capture_live_flake_devshell_with_binary(Path::new("nix"), "-i", "default", "x86_64-linux", None)
            .unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::InvalidFlakeRef { .. }));

        let tmp = tempdir().expect("tempdir");
        let fixture_path = tmp.path().join("dev-env.json");
        fs::write(&fixture_path, realistic_print_dev_env_json()).expect("write fixture");
        let flake_lock_path = tmp.path().join("flake.lock");
        fs::write(&flake_lock_path, br#"{"version":7}"#).expect("write flake.lock");

        // Stub `nix` that succeeds and emits our fixture JSON.
        let ok_nix = tmp.path().join("fake-nix-ok");
        fs::write(&ok_nix, format!("#!/bin/sh\ncat \"{}\"\n", fixture_path.display())).expect("write ok stub");
        fs::set_permissions(&ok_nix, fs::Permissions::from_mode(0o755)).expect("chmod ok stub");

        let captured =
            capture_live_flake_devshell_with_binary(&ok_nix, ".", "default", "x86_64-linux", Some(&flake_lock_path))
                .expect("stub capture succeeds");
        assert_eq!(captured.name, "default");
        assert_eq!(captured.flake_lock_blake3, Some(hash_flake_lock_bytes(br#"{"version":7}"#)));
        assert!(captured.store_paths.contains(&RUSTC_STORE.to_string()));

        // Stub `nix` that fails non-zero.
        let fail_nix = tmp.path().join("fake-nix-fail");
        fs::write(&fail_nix, "#!/bin/sh\necho 'flake evaluation failed' >&2\nexit 1\n").expect("write fail stub");
        fs::set_permissions(&fail_nix, fs::Permissions::from_mode(0o755)).expect("chmod fail stub");

        let err = capture_live_flake_devshell_with_binary(&fail_nix, ".", "default", "x86_64-linux", None).unwrap_err();
        assert!(matches!(err, FlakeDevShellBridgeError::NixCommandFailed { exit_code: Some(1), .. }));
        assert!(err.to_string().contains("flake evaluation failed"));
    }

    #[test]
    fn sandbox_internal_var_filter_strips_nix_builder_vars_and_homeless_shelter() {
        let always_filtered = [
            "NIX_BUILD_TOP",
            "NIX_BUILD_CORES",
            "NIX_STORE",
            "NIX_LOG_FD",
            "TMP",
            "TEMP",
            "TMPDIR",
            "TEMPDIR",
            "PWD",
            "OLDPWD",
            "SHLVL",
            "_",
            "BASHOPTS",
            "SHELLOPTS",
            "EUID",
            "UID",
            "PPID",
            "GROUPS",
            "HOSTNAME",
            "HOSTTYPE",
            "MACHTYPE",
            "OSTYPE",
            "IFS",
            "OPTIND",
            "OPTARG",
            "PS1",
            "PS2",
            "PS4",
            "builder",
            "out",
            "outputs",
            "name",
            "stdenv",
            "system",
            "phases",
            "dontAddDisableDepTrack",
            "preferLocalBuild",
            "allowSubstitutes",
            "doCheck",
            "doInstallCheck",
            "strictDeps",
            "structuredAttrs",
            "__structuredAttrs",
            "depsBuildBuild",
            "depsBuildBuildPropagated",
            "depsBuildTarget",
            "depsBuildTargetPropagated",
            "depsHostHost",
            "depsHostHostPropagated",
            "depsTargetTarget",
            "depsTargetTargetPropagated",
            "buildInputs",
            "nativeBuildInputs",
            "propagatedBuildInputs",
            "propagatedNativeBuildInputs",
            "configureFlags",
            "cmakeFlags",
            "mesonFlags",
            "patches",
            "src",
            "srcs",
        ];
        for key in always_filtered {
            assert!(is_nix_sandbox_internal_var(key, "anything"), "expected {key} to be filtered");
        }

        assert!(is_nix_sandbox_internal_var("HOME", "/homeless-shelter"));
        assert!(is_nix_sandbox_internal_var("HOME", "/build"));
        assert!(is_nix_sandbox_internal_var("HOME", "/build/source"));
        assert!(!is_nix_sandbox_internal_var("HOME", "/home/brittonr"));

        assert!(is_nix_sandbox_internal_var("SSL_CERT_FILE", "/no-cert-file.crt"));
        assert!(is_nix_sandbox_internal_var("NIX_SSL_CERT_FILE", "/no-cert-file.crt"));
        assert!(!is_nix_sandbox_internal_var(
            "SSL_CERT_FILE",
            &format!("{CACERT_STORE}/etc/ssl/certs/ca-bundle.crt")
        ));

        for kept in [
            "CC",
            "CXX",
            "CAML_LD_LIBRARY_PATH",
            "DEVENV_TASK_FILE",
            "RUSTC_WRAPPER",
            "LD_LIBRARY_PATH",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "PKG_CONFIG_PATH",
        ] {
            assert!(!is_nix_sandbox_internal_var(kept, "value"), "expected {kept} to be preserved");
        }
    }

    #[test]
    fn import_from_nix_direnv_rc_parses_two_line_exports_ansi_c_multiline_and_filters_sandbox() {
        let tmp = tempdir().expect("tempdir");

        // Returns Ok(None) when `.direnv` does not exist.
        assert_eq!(import_from_nix_direnv_rc(tmp.path(), "x86_64-linux").unwrap(), None);

        let direnv_dir = tmp.path().join(".direnv");
        fs::create_dir_all(&direnv_dir).unwrap();
        let flake_lock = br#"{"nodes":{},"root":"root","version":7}"#;
        fs::write(tmp.path().join("flake.lock"), flake_lock).unwrap();

        // Empty `.rc` must be ignored.
        fs::write(direnv_dir.join("flake-profile-zzzzzzzz.rc"), b"").unwrap();
        assert_eq!(import_from_nix_direnv_rc(tmp.path(), "x86_64-linux").unwrap(), None);

        // Older `.rc` (earlier filename tie-break / mtime).
        fs::write(direnv_dir.join("flake-profile-11111111.rc"), "CC='old-cc'\nexport CC\n").unwrap();

        // Newer realistic `nix print-dev-env` `.rc` file.
        let rc_content = format!(
            r#"unset shellHook
PATH=${{PATH:-}}
nix_saved_PATH="$PATH"
XDG_DATA_DIRS=${{XDG_DATA_DIRS:-}}
nix_saved_XDG_DATA_DIRS="$XDG_DATA_DIRS"
CC='gcc'
export CC
CXX='g++'
export CXX
HOME='/homeless-shelter'
export HOME
LINENO='78'
outputDoc='out'
PATH='/build/bin::{RUSTC_STORE}/bin:{CARGO_STORE}/bin:/build'
export PATH
XDG_DATA_DIRS='{RUSTC_STORE}/share:{PKGCFG_STORE}/share'
export XDG_DATA_DIRS
declare -x ANSI_MSG=$'hello \342\234\250\nnext line'
declare -x SSL_CERT_FILE="/no-cert-file.crt"
builder='{BASH_STORE}/bin/bash'
export builder
nativeBuildInputs='{OPENSSL_STORE} {ZLIB_STORE}'
export nativeBuildInputs
out='{DUMMY_OUT_STORE}'
export out
stdenv='{COREUTILS_STORE}'
export stdenv
buildPhase='{{ echo "ignored"; }} >> "$out"
'
export buildPhase
declare -a pkgsHostTarget=('{CACERT_STORE}' )
shellHook='export LD_LIBRARY_PATH="{ZLIB_STORE}/lib"
echo "hook active"
'
export shellHook
_helper_with_hash_len ()
{{
    local count="${{#pkgsHostTarget[@]}}"
    local leaked_inside='nope'
    export MUST_NOT_LEAK='bad'
    echo "$count"
}}
PATH="$PATH${{nix_saved_PATH:+:$nix_saved_PATH}}"
XDG_DATA_DIRS="$XDG_DATA_DIRS${{nix_saved_XDG_DATA_DIRS:+:$nix_saved_XDG_DATA_DIRS}}"
export NIX_BUILD_TOP="$(mktemp -d -t nix-shell.XXXXXX)"
export TMP="$NIX_BUILD_TOP"
export TMPDIR="$NIX_BUILD_TOP"
eval "${{shellHook:-}}"
"#
        );
        fs::write(direnv_dir.join("flake-profile-99999999.rc"), &rc_content).unwrap();

        let lock = import_from_nix_direnv_rc(tmp.path(), "x86_64-linux")
            .expect("import nix-direnv rc")
            .expect("found rc");

        assert_eq!(lock.schema, FLAKE_DEVSHELL_LOCK_SCHEMA);
        assert_eq!(lock.name, "default");
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.flake_lock_blake3, Some(hash_flake_lock_bytes(flake_lock)));
        assert_eq!(lock.sidecar.env.get("CC").map(String::as_str), Some("gcc"));
        assert_eq!(lock.sidecar.env.get("CXX").map(String::as_str), Some("g++"));
        assert_eq!(
            lock.sidecar.env.get("XDG_DATA_DIRS").map(String::as_str),
            Some(format!("{RUSTC_STORE}/share:{PKGCFG_STORE}/share").as_str())
        );
        assert_eq!(lock.sidecar.env.get("ANSI_MSG").map(String::as_str), Some("hello ✨\nnext line"));

        // Sandbox internal & non-exported vars must be stripped.
        for stripped in [
            "HOME",
            "LINENO",
            "outputDoc",
            "SSL_CERT_FILE",
            "builder",
            "nativeBuildInputs",
            "out",
            "stdenv",
            "buildPhase",
            "NIX_BUILD_TOP",
            "TMP",
            "TMPDIR",
            "MUST_NOT_LEAK",
            "nix_saved_PATH",
            "nix_saved_XDG_DATA_DIRS",
        ] {
            assert!(!lock.sidecar.env.contains_key(stripped), "{stripped} must be filtered");
        }

        // `/build` and empty segments stripped from PATH, store bin entries preserved.
        assert_eq!(lock.sidecar.path_entries, vec![
            PathBuf::from(format!("{RUSTC_STORE}/bin")),
            PathBuf::from(format!("{CARGO_STORE}/bin")),
        ]);

        assert_eq!(
            lock.sidecar.hook.as_deref(),
            Some(format!("export LD_LIBRARY_PATH=\"{ZLIB_STORE}/lib\"\necho \"hook active\"\n").as_str())
        );

        // All store paths (including from nativeBuildInputs, pkgsHostTarget, builder) collected; dummy
        // `out` excluded.
        for expected_store in [
            RUSTC_STORE,
            CARGO_STORE,
            PKGCFG_STORE,
            OPENSSL_STORE,
            ZLIB_STORE,
            BASH_STORE,
            COREUTILS_STORE,
            CACERT_STORE,
        ] {
            assert!(lock.store_paths.contains(&expected_store.to_string()), "missing store path {expected_store}");
        }
        assert!(!lock.store_paths.contains(&DUMMY_OUT_STORE.to_string()));
    }

    #[test]
    fn live_verify_mneme_nix_direnv_rc_if_present() {
        let mneme_dir = Path::new("/home/brittonr/git/OnixResearch/mneme");
        if find_newest_nix_direnv_rc(mneme_dir).is_none() {
            return;
        }
        let lock = import_from_nix_direnv_rc(mneme_dir, "x86_64-linux")
            .expect("mneme .direnv/flake-profile-*.rc must parse cleanly")
            .expect("mneme rc lock");

        assert!(lock.sidecar.env.get("CC").is_some_and(|v| !v.is_empty()), "expected CC in mneme env");
        assert!(!lock.sidecar.env.contains_key("HOME"), "HOME=/homeless-shelter must not leak");
        assert!(!lock.sidecar.env.contains_key("NIX_BUILD_TOP"));
        assert!(!lock.sidecar.env.contains_key("builder"));
        assert!(!lock.sidecar.env.contains_key("buildPhase"));
        assert!(!lock.sidecar.env.contains_key("nativeBuildInputs"));
        assert!(
            lock.sidecar
                .env
                .get("XDG_DATA_DIRS")
                .is_some_and(|v| v.starts_with("/nix/store/") && !v.contains("nix_saved_")),
            "XDG_DATA_DIRS must retain real store paths"
        );
        assert!(!lock.sidecar.path_entries.is_empty(), "expected non-empty PATH entries");
        assert!(
            lock.sidecar.path_entries.iter().all(|p| !p.to_string_lossy().starts_with("/build")),
            "PATH must not contain /build entries"
        );
        assert!(
            lock.sidecar.path_entries.iter().any(|p| p.to_string_lossy().starts_with("/nix/store/")),
            "PATH must contain /nix/store/.../bin entries"
        );
        assert!(lock.sidecar.hook.as_deref().is_some_and(|h| !h.trim().is_empty()), "expected shellHook");
        assert!(!lock.store_paths.is_empty(), "expected collected /nix/store paths");
    }
}
