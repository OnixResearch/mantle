//! DevShell realisation, content-addressed DevShell cache, zero-touch remote eval,
//! and pure-Rust git worktree DevShell inheritance for Mantle.
//!
//! Provides three composable zero-Nix acceleration primitives:
//! 1. **Git worktree inheritance** ([`resolve_git_main_worktree`],
//!    [`try_inherit_worktree_devshell`]): pure-Rust `.git` + `commondir` traversal (zero subprocess
//!    forks) with fail-closed lockfile BLAKE3 verification and `DEVENV_ROOT` / `DEVENV_DOTFILE` /
//!    `DEVENV_STATE` rewriting.
//! 2. **Auto-materialization & GC root pinning** ([`collect_lock_store_paths`],
//!    [`ensure_devshell_store_paths_materialized`]): extracts all store path roots from a
//!    [`FlakeDevShellLock`], pulls missing closures via `crunch_store::MultiCacheClient`, and
//!    atomically pins GC root manifests and symlinks under `<gc_root_dir>/<blake3(project_dir)>`.
//! 3. **Content-addressed DevShell cache & remote eval** ([`compute_devshell_cas_key`],
//!    [`lookup_devshell_cas`], [`store_devshell_cas`], [`build_remote_eval_command`],
//!    [`remote_eval_devshell`]): deterministic BLAKE3 cache keying over project lock/source files,
//!    local + HTTP/P2P `GET`/`PUT` caching, and safe `ssh` remote evaluation fallback.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use crunch_store::CacheAuthConfig;
use crunch_store::MultiCacheClient;
use crunch_store::MultiCachePullOptions;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::StoreSource;
use crunch_store::StoreSourceAdmission;
use crunch_store::StoreSourceLease;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::store_path::StorePath;
use serde::Deserialize;
use serde::Serialize;
use snix_store::pathinfoservice::PathInfoService;
use url::Url;

use crate::devenv_bridge::DEVENV_DEVSHELL_NAME;
use crate::devenv_bridge::DEVENV_LOCK_REL_PATH;
use crate::devenv_bridge::DEVSHELL_LOCK_REL_DIR;
use crate::devenv_bridge::compute_devenv_fingerprint;
use crate::devenv_bridge::import_from_devenv_dir;
use crate::devenv_bridge::import_from_devenv_print_dev_env;
use crate::errors::RunError;
use crate::flake_devshell_bridge::FLAKE_DEVSHELL_LOCK_SCHEMA;
use crate::flake_devshell_bridge::FlakeDevShellLock;
use crate::flake_devshell_bridge::devshell_lock_path;
use crate::flake_devshell_bridge::hash_flake_lock_bytes;
use crate::flake_devshell_bridge::import_from_nix_print_dev_env_json;
use crate::flake_devshell_bridge::load_devshell_lock;
use crate::flake_devshell_bridge::validate_devshell_name;
use crate::flake_devshell_bridge::write_devshell_lock;

/// Default NixOS binary cache URL.
pub const DEFAULT_NIX_SUBSTITUTER: &str = "https://cache.nixos.org";
/// Default NixOS binary cache public signing key.
pub const DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
/// Schema identifier for DevShell GC root manifests.
pub const DEVSHELL_GC_ROOT_SCHEMA: &str = "mantle.devshell-gc-root.v1";

const DEVSHELL_CAS_KEY_DOMAIN: &[u8] = b"mantle.devshell-cas-key.v1\0";
const NIX_CONF_DEFAULT_PATH: &str = "/etc/nix/nix.conf";
const SUPPORTED_SIDECAR_VERSION: u32 = 1;
const NIX_STORE_HASH_LEN: usize = 32;
const NIX_DERIVATION_SUFFIX: &str = ".drv";
const BLAKE3_HEX_LEN: usize = 64;

const MAX_GIT_POINTER_BYTES: usize = 64 * 1024;
const MAX_NIX_CONF_BYTES: usize = 2 * 1024 * 1024;
const MAX_LOCK_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_CAS_LOCK_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STORE_PATHS: usize = 16_384;
const MAX_SYSTEM_BYTES: usize = 64;
const MAX_REMOTE_HOST_BYTES: usize = 256;
const MAX_STDERR_SNIPPET_BYTES: usize = 2048;

const CAS_HTTP_CONNECT_TIMEOUT_SECS: u64 = 5;
const CAS_HTTP_GLOBAL_TIMEOUT_SECS: u64 = 15;
const HTTP_STATUS_OK: u16 = 200;

const CAS_INPUT_FILES: &[&str] = &[
    "flake.lock",
    "flake.nix",
    "shell.nix",
    "devenv.yaml",
    "devenv.lock",
    "devenv.nix",
];

const _: () = {
    assert!(!DEFAULT_NIX_SUBSTITUTER.is_empty());
    assert!(!DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY.is_empty());
    assert!(!DEVSHELL_GC_ROOT_SCHEMA.is_empty());
    assert!(NIX_STORE_HASH_LEN == 32);
    assert!(BLAKE3_HEX_LEN == 64);
    assert!(MAX_STORE_PATHS > 0);
};

// ============================================================================
// #4: Pure-Rust Git Worktree DevShell Inheritance
// ============================================================================

/// Resolve the canonical main worktree root for a linked git worktree in pure Rust
/// with zero `git` subprocess forks.
///
/// Inspects `<project_dir>/.git`: if it is a regular file containing `gitdir: <path>`,
/// resolves `<path>` (relative to `project_dir` when relative), reads `<gitdir>/commondir`
/// when present (resolving relative to `<gitdir>` to locate the shared `.git` directory,
/// whose parent is the main worktree), or derives the parent of `.../.git/worktrees/<name>`.
///
/// Returns `None` when `project_dir` is not a linked git worktree (e.g. a main checkout
/// whose `.git` is a directory, a non-git directory, or a bare repository).
pub fn resolve_git_main_worktree(project_dir: &Path) -> Option<PathBuf> {
    let dot_git = project_dir.join(".git");
    let metadata = fs::metadata(&dot_git).ok()?;
    if !metadata.is_file() {
        return None;
    }

    let pointer_text = read_bounded_utf8_file(&dot_git, MAX_GIT_POINTER_BYTES).ok()?;
    let raw_gitdir = pointer_text.lines().map(str::trim).find_map(|line| line.strip_prefix("gitdir:"))?.trim();
    if raw_gitdir.is_empty() {
        return None;
    }

    let gitdir_path = resolve_path_relative_to(project_dir, Path::new(raw_gitdir));

    let common_git_dir = if let Some(common_dir) = resolve_commondir_file(&gitdir_path) {
        common_dir
    } else {
        derive_common_git_dir_from_worktrees_path(&gitdir_path)?
    };

    if is_bare_git_dir(&common_git_dir) {
        return None;
    }

    let main_worktree = common_git_dir.parent().filter(|p| !p.as_os_str().is_empty())?;
    Some(canonicalize_or_normalize(main_worktree))
}

fn resolve_commondir_file(gitdir: &Path) -> Option<PathBuf> {
    let commondir_path = gitdir.join("commondir");
    let metadata = fs::metadata(&commondir_path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let raw = read_bounded_utf8_file(&commondir_path, MAX_GIT_POINTER_BYTES).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(resolve_path_relative_to(gitdir, Path::new(trimmed)))
}

fn derive_common_git_dir_from_worktrees_path(gitdir: &Path) -> Option<PathBuf> {
    let worktrees_dir = gitdir.parent()?;
    if worktrees_dir.file_name() != Some(OsStr::new("worktrees")) {
        return None;
    }
    let common_dir = worktrees_dir.parent().filter(|p| !p.as_os_str().is_empty())?;
    Some(canonicalize_or_normalize(common_dir))
}

fn is_bare_git_dir(common_git_dir: &Path) -> bool {
    if common_git_dir.file_name() == Some(OsStr::new(".git")) {
        return false;
    }
    let config_path = common_git_dir.join("config");
    if let Ok(config_text) = read_bounded_utf8_file(&config_path, MAX_GIT_POINTER_BYTES) {
        for line in config_text.lines() {
            let trimmed = line.trim();
            if let Some((key, value)) = trimmed.split_once('=')
                && key.trim().eq_ignore_ascii_case("bare")
                && value.trim().eq_ignore_ascii_case("true")
            {
                return true;
            }
        }
    }
    false
}

fn resolve_path_relative_to(base: &Path, candidate: &Path) -> PathBuf {
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    canonicalize_or_normalize(&joined)
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    normalize_path_lexically(path)
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Attempt to inherit a verified devShell lock or materialized `.devenv/profile` from the
/// canonical main git worktree of a linked worktree.
///
/// Fails closed (`Ok(None)`) whenever:
/// - `project_dir` is not a linked worktree (or resolves to itself),
/// - the inherited lock targets a different `system`, or
/// - `project_dir`'s `flake.lock` / `devenv.{yaml,lock,nix}` BLAKE3 fingerprint does not strictly
///   match the inherited lock's `flake_lock_blake3` (or `main_worktree`'s lockfile fingerprint for
///   `.devenv/profile`).
///
/// Rewrites `DEVENV_ROOT` (and `DEVENV_DOTFILE` / `DEVENV_STATE` when pointing into
/// `main_worktree`) to `project_dir` while preserving `DEVENV_PROFILE` and all store
/// `PATH` entries.
pub fn try_inherit_worktree_devshell(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
) -> Result<Option<FlakeDevShellLock>, RunError> {
    validate_system(system)?;
    let resolved_name = normalize_shell_selector(name);
    validate_devshell_name(resolved_name)?;

    let Some(main_worktree) = resolve_git_main_worktree(project_dir) else {
        return Ok(None);
    };

    let canonical_project = canonicalize_or_normalize(project_dir);
    let canonical_main = canonicalize_or_normalize(&main_worktree);
    if canonical_project == canonical_main {
        return Ok(None);
    }

    let project_flake_hash = read_optional_flake_lock_hash(project_dir)?;
    let project_devenv_hash = compute_devenv_fingerprint(project_dir)?;

    // 1. Named lock `<main_worktree>/.mantle/devshell-lock/<name>.json`.
    let main_lock_dir = canonical_main.join(DEVSHELL_LOCK_REL_DIR);
    let named_lock_path = devshell_lock_path(&main_lock_dir, resolved_name)?;
    if named_lock_path.is_file()
        && let Ok(mut lock) = load_devshell_lock(&named_lock_path)
        && lock.system == system
        && lock_matches_worktree_inputs(
            &lock,
            resolved_name == DEVENV_DEVSHELL_NAME,
            project_flake_hash.as_deref(),
            project_devenv_hash.as_deref(),
        )
    {
        rewrite_inherited_devenv_env(&mut lock, &canonical_main, &canonical_project);
        return Ok(Some(lock));
    }

    // 2. Devenv lock `<main_worktree>/.mantle/devshell-lock/devenv.json`.
    if resolved_name != DEVENV_DEVSHELL_NAME {
        let devenv_lock_path = canonical_main.join(DEVENV_LOCK_REL_PATH);
        if devenv_lock_path.is_file()
            && let Ok(mut lock) = load_devshell_lock(&devenv_lock_path)
            && lock.system == system
            && lock_matches_worktree_inputs(&lock, true, project_flake_hash.as_deref(), project_devenv_hash.as_deref())
        {
            rewrite_inherited_devenv_env(&mut lock, &canonical_main, &canonical_project);
            return Ok(Some(lock));
        }
    }

    // 3. Materialized `<main_worktree>/.devenv/profile`.
    let main_profile = canonical_main.join(".devenv").join("profile");
    if main_profile.is_dir() {
        let main_devenv_hash = compute_devenv_fingerprint(&canonical_main)?;
        let main_flake_hash = read_optional_flake_lock_hash(&canonical_main)?;
        let hashes_match = if main_devenv_hash.is_some() || project_devenv_hash.is_some() {
            main_devenv_hash.is_some() && main_devenv_hash == project_devenv_hash
        } else if main_flake_hash.is_some() || project_flake_hash.is_some() {
            main_flake_hash.is_some() && main_flake_hash == project_flake_hash
        } else {
            false
        };

        if hashes_match {
            let mut lock = import_from_devenv_dir(&canonical_main, system)?;
            rewrite_inherited_devenv_env(&mut lock, &canonical_main, &canonical_project);
            return Ok(Some(lock));
        }
    }

    Ok(None)
}

fn lock_matches_worktree_inputs(
    lock: &FlakeDevShellLock,
    is_devenv_lock: bool,
    project_flake_hash: Option<&str>,
    project_devenv_hash: Option<&str>,
) -> bool {
    let Some(expected) = lock.flake_lock_blake3.as_deref() else {
        // Fail closed: never inherit an unpinned lock across worktrees.
        return false;
    };
    if is_devenv_lock {
        if let Some(actual) = project_devenv_hash {
            return expected == actual;
        }
        if let Some(actual) = project_flake_hash {
            return expected == actual;
        }
        return false;
    }
    if let Some(actual) = project_flake_hash {
        return expected == actual;
    }
    if let Some(actual) = project_devenv_hash {
        return expected == actual;
    }
    false
}

fn rewrite_inherited_devenv_env(lock: &mut FlakeDevShellLock, main_worktree: &Path, project_dir: &Path) {
    let project_root_str = project_dir.to_string_lossy().into_owned();
    if lock.sidecar.env.contains_key("DEVENV_ROOT") {
        lock.sidecar.env.insert("DEVENV_ROOT".to_string(), project_root_str);
    }

    for key in ["DEVENV_DOTFILE", "DEVENV_STATE"] {
        if let Some(existing) = lock.sidecar.env.get(key).cloned()
            && let Some(rewritten) = rewrite_path_under_root(&existing, main_worktree, project_dir)
        {
            lock.sidecar.env.insert(key.to_string(), rewritten);
        }
    }
}

fn rewrite_path_under_root(raw_path: &str, old_root: &Path, new_root: &Path) -> Option<String> {
    let candidate = Path::new(raw_path);
    if let Ok(rel) = candidate.strip_prefix(old_root) {
        return Some(new_root.join(rel).to_string_lossy().into_owned());
    }
    let normalized_candidate = canonicalize_or_normalize(candidate);
    if let Ok(rel) = normalized_candidate.strip_prefix(old_root) {
        return Some(new_root.join(rel).to_string_lossy().into_owned());
    }
    None
}

fn read_optional_flake_lock_hash(project_dir: &Path) -> Result<Option<String>, RunError> {
    let path = project_dir.join("flake.lock");
    let Some(bytes) = read_optional_bounded_bytes(&path, "flake.lock", MAX_LOCK_INPUT_BYTES)? else {
        return Ok(None);
    };
    Ok(Some(hash_flake_lock_bytes(&bytes)))
}

// ============================================================================
// #3: Auto-Materialize Missing Store Paths + Automatic GC Root Pinning
// ============================================================================

/// Configuration for materializing missing store paths referenced by a [`FlakeDevShellLock`]
/// and pinning automatic GC roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealiseOptions {
    /// Active store prefix (e.g. `"/nix/store"` or a custom store directory).
    pub store_prefix: String,
    /// Ordered list of binary cache substituter URLs (or local cache directories).
    pub substituters: Vec<String>,
    /// Trusted Ed25519 public keys (`<name>:<base64>`) for `.narinfo` verification.
    pub trusted_public_keys: Vec<String>,
    /// Directory where per-project GC root manifests and symlinks are pinned.
    pub gc_root_dir: Option<PathBuf>,
    /// Optional unprivileged user-store directory (e.g. `~/.local/share/mantle/user-store`)
    /// used for delta materialisation when `store_prefix` is not writable by the current user.
    pub user_store_dir: Option<PathBuf>,
    /// When true, skip all network substitution and report missing paths as unresolved.
    pub offline: bool,
    /// Emit diagnostic progress messages to stderr when true.
    pub verbose: bool,
}

/// Summary of store-path materialization and GC root pinning for a devShell lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealiseReport {
    /// Total deduplicated store paths referenced by the devShell lock.
    pub total_store_paths: usize,
    /// Count of referenced store paths already present on disk before realisation.
    pub already_present: usize,
    /// Store paths newly materialized on disk during this call (including missing transitive
    /// closure).
    pub newly_realised: Vec<String>,
    /// Store paths still missing on disk after realisation attempts.
    pub missing_unresolved: Vec<String>,
    /// Directory containing the pinned GC root manifest and symlinks, if configured.
    pub gc_root: Option<PathBuf>,
    /// True when one or more store paths live in or were materialized into `user_store_dir`
    /// and execution requires an unprivileged overlayfs mount over `store_prefix`.
    #[serde(default)]
    pub used_user_store: bool,
    /// The unprivileged user-store directory when `used_user_store` is true.
    #[serde(default)]
    pub user_store_dir: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DevShellGcRootManifest {
    schema: String,
    project_dir: String,
    devshell_name: String,
    system: String,
    store_prefix: String,
    store_paths: Vec<String>,
}

/// Resolve default substituter URLs and trusted Ed25519 public keys from
/// `MANTLE_SUBSTITUTERS`, `MANTLE_TRUSTED_PUBLIC_KEYS`, `/etc/nix/nix.conf`, and
/// the built-in `cache.nixos.org` defaults.
pub(crate) fn default_substituters_and_trusted_keys() -> (Vec<String>, Vec<String>) {
    let nix_conf_text = read_bounded_utf8_file(Path::new(NIX_CONF_DEFAULT_PATH), MAX_NIX_CONF_BYTES).ok();
    let (nix_conf_subs, nix_conf_keys) =
        nix_conf_text.as_deref().map(parse_nix_conf_substituters_and_keys).unwrap_or_default();

    let mut substituters = Vec::new();
    if let Ok(env_subs) = std::env::var("MANTLE_SUBSTITUTERS") {
        extend_unique_tokens(&mut substituters, &env_subs);
    }
    for sub in nix_conf_subs {
        push_unique_string(&mut substituters, sub);
    }
    if substituters.is_empty() {
        substituters.push(DEFAULT_NIX_SUBSTITUTER.to_string());
    }

    let mut trusted_public_keys = Vec::new();
    if let Ok(env_keys) = std::env::var("MANTLE_TRUSTED_PUBLIC_KEYS") {
        extend_unique_tokens(&mut trusted_public_keys, &env_keys);
    }
    for key in nix_conf_keys {
        push_unique_string(&mut trusted_public_keys, key);
    }
    let uses_default_nixos_cache = substituters.iter().any(|url| url.contains("cache.nixos.org"));
    if trusted_public_keys.is_empty() || uses_default_nixos_cache {
        push_unique_string(&mut trusted_public_keys, DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY.to_string());
    }

    (substituters, trusted_public_keys)
}

/// Construct default [`RealiseOptions`] from environment variables and `/etc/nix/nix.conf`.
///
/// Resolution order:
/// - `MANTLE_SUBSTITUTERS` (space/comma-separated),
/// - `/etc/nix/nix.conf` (`substituters`, `extra-substituters`, `trusted-public-keys`,
///   `extra-trusted-public-keys`),
/// - Fallback default [`DEFAULT_NIX_SUBSTITUTER`] and [`DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY`],
/// - `MANTLE_OFFLINE=1`,
/// - `gc_root_dir`: `${XDG_STATE_HOME:-$HOME/.local/state}/mantle/gcroots/devshells`,
/// - `user_store_dir`: [`crate::nixpkgs_adhoc::default_user_store_dir`].
pub fn default_realise_options(store_prefix: &str) -> RealiseOptions {
    let (substituters, trusted_public_keys) = default_substituters_and_trusted_keys();
    let gc_root_dir = resolve_default_gc_root_dir();
    let user_store_dir = Some(crate::nixpkgs_adhoc::default_user_store_dir());

    RealiseOptions {
        store_prefix: store_prefix.to_string(),
        substituters,
        trusted_public_keys,
        gc_root_dir,
        user_store_dir,
        offline: is_env_truthy("MANTLE_OFFLINE"),
        verbose: false,
    }
}

fn parse_nix_conf_substituters_and_keys(text: &str) -> (Vec<String>, Vec<String>) {
    let mut substituters = Vec::new();
    let mut extra_substituters = Vec::new();
    let mut trusted_keys = Vec::new();
    let mut extra_trusted_keys = Vec::new();

    for raw_line in text.lines() {
        let without_comment = raw_line.split('#').next().unwrap_or("");
        let trimmed = without_comment.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((raw_key, raw_value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let value = raw_value.trim();
        match key {
            "substituters" => {
                substituters.clear();
                extend_unique_tokens(&mut substituters, value);
            }
            "extra-substituters" => {
                extend_unique_tokens(&mut extra_substituters, value);
            }
            "trusted-public-keys" => {
                trusted_keys.clear();
                extend_unique_tokens(&mut trusted_keys, value);
            }
            "extra-trusted-public-keys" => {
                extend_unique_tokens(&mut extra_trusted_keys, value);
            }
            _ => {}
        }
    }

    for extra in extra_substituters {
        push_unique_string(&mut substituters, extra);
    }
    for extra in extra_trusted_keys {
        push_unique_string(&mut trusted_keys, extra);
    }
    (substituters, trusted_keys)
}

fn resolve_default_gc_root_dir() -> Option<PathBuf> {
    if let Ok(xdg_state) = std::env::var("XDG_STATE_HOME")
        && !xdg_state.trim().is_empty()
    {
        return Some(PathBuf::from(xdg_state).join("mantle").join("gcroots").join("devshells"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return Some(PathBuf::from(home).join(".local").join("state").join("mantle").join("gcroots").join("devshells"));
    }
    None
}

/// Collect all unique, deterministically sorted `<store_prefix>/<32-char-nixbase32>-<name>`
/// store path roots referenced by `lock.store_paths`, `lock.sidecar.path_entries`, and
/// `lock.sidecar.env` values (handling colon-separated lists such as `PATH` and
/// `LD_LIBRARY_PATH` safely).
pub fn collect_lock_store_paths(lock: &FlakeDevShellLock, store_prefix: &str) -> Vec<String> {
    let normalized_prefix = store_prefix.trim_end_matches('/');
    if normalized_prefix.is_empty() || !normalized_prefix.starts_with('/') {
        return Vec::new();
    }
    let search_prefix = format!("{normalized_prefix}/");
    let mut collected = BTreeSet::new();

    for path in &lock.store_paths {
        scan_store_paths_with_prefix(path, &search_prefix, &mut collected);
    }
    for entry in &lock.sidecar.path_entries {
        let entry_str = entry.to_string_lossy();
        scan_store_paths_with_prefix(&entry_str, &search_prefix, &mut collected);
    }
    for val in lock.sidecar.env.values() {
        for segment in val.split(':') {
            scan_store_paths_with_prefix(segment, &search_prefix, &mut collected);
        }
    }

    collected.into_iter().collect()
}

fn is_valid_nixbase32_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'0'..=b'9'
            | b'a'..=b'd'
            | b'f'..=b'n'
            | b'p'..=b's'
            | b'v'..=b'z'
    )
}

fn is_valid_nix_store_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

fn scan_store_paths_with_prefix(text: &str, search_prefix: &str, out: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    let prefix_bytes = search_prefix.as_bytes();
    let min_tail_len = NIX_STORE_HASH_LEN + 2; // 32 nixbase32 chars + '-' + >= 1 name char
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        let Some(rel_offset) = text[cursor..].find(search_prefix) else {
            break;
        };
        let start = cursor + rel_offset;
        let hash_start = start + prefix_bytes.len();
        if hash_start + min_tail_len > bytes.len() {
            break;
        }

        let hash_end = hash_start + NIX_STORE_HASH_LEN;
        let valid_hash = bytes[hash_start..hash_end].iter().copied().all(is_valid_nixbase32_byte);
        if !valid_hash || bytes[hash_end] != b'-' {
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
            if !candidate.ends_with(NIX_DERIVATION_SUFFIX) && (out.contains(candidate) || out.len() < MAX_STORE_PATHS) {
                out.insert(candidate.to_string());
            }
        }
        cursor = name_end.max(hash_start);
    }
}

/// Ensure all store paths referenced by `lock` are materialized on disk under `opts.store_prefix`
/// (or under `opts.user_store_dir` when `opts.store_prefix` is not writable by the current user),
/// pulling missing transitive closures via `crunch_store::MultiCacheClient` while skipping paths
/// already present in either `store_prefix` or `user_store_dir`, and pin an automatic GC root
/// manifest + symlinks under `opts.gc_root_dir/<blake3(canonical_project_dir)>`.
pub fn ensure_devshell_store_paths_materialized(
    project_dir: &Path,
    lock: &FlakeDevShellLock,
    opts: &RealiseOptions,
) -> Result<RealiseReport, RunError> {
    let store_prefix = opts.store_prefix.trim_end_matches('/');
    if store_prefix.is_empty() || !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store_prefix must be an absolute path, got '{}'", opts.store_prefix)));
    }

    let collected = collect_lock_store_paths(lock, store_prefix);
    let total_store_paths = collected.len();
    let configured_user_store = opts.user_store_dir.as_deref();

    let mut present_paths = BTreeSet::new();
    let mut missing_paths = Vec::new();
    let mut used_user_store = false;
    for path in &collected {
        if Path::new(path).exists() {
            present_paths.insert(path.clone());
        } else if path_exists_in_user_store(path, configured_user_store) {
            present_paths.insert(path.clone());
            used_user_store = true;
        } else {
            missing_paths.push(path.clone());
        }
    }
    let already_present = present_paths.len();

    let mut newly_realised_set = BTreeSet::new();
    let mut missing_unresolved = Vec::new();

    if !missing_paths.is_empty() {
        if opts.offline || opts.substituters.is_empty() {
            missing_unresolved = missing_paths;
        } else {
            let pull_req = DeltaPullRequest {
                requested_paths: &missing_paths,
                store_prefix,
                user_store_dir: configured_user_store,
                substituters: &opts.substituters,
                trusted_public_keys: &opts.trusted_public_keys,
                gc_root_dir: opts.gc_root_dir.as_deref(),
                verbose: opts.verbose,
            };
            let pull_outcome = pull_missing_store_paths_delta(&pull_req)?;
            if pull_outcome.used_user_store && !pull_outcome.pulled_paths.is_empty() {
                used_user_store = true;
            }
            for pulled_path in pull_outcome.pulled_paths {
                if Path::new(&pulled_path).exists()
                    || path_exists_in_user_store(&pulled_path, Some(&pull_outcome.target_dir))
                {
                    if !Path::new(&pulled_path).exists() && pull_outcome.used_user_store {
                        used_user_store = true;
                    }
                    newly_realised_set.insert(pulled_path.clone());
                    present_paths.insert(pulled_path);
                }
            }
            for requested in missing_paths {
                if Path::new(&requested).exists() {
                    newly_realised_set.insert(requested.clone());
                    present_paths.insert(requested);
                } else if path_exists_in_user_store(&requested, configured_user_store) {
                    used_user_store = true;
                    newly_realised_set.insert(requested.clone());
                    present_paths.insert(requested);
                } else {
                    missing_unresolved.push(requested);
                }
            }
        }
    }

    let active_user_store = if used_user_store {
        opts.user_store_dir.clone()
    } else {
        None
    };

    let gc_root = match opts.gc_root_dir.as_deref() {
        Some(gc_base_dir) => {
            let pinned_paths: Vec<String> = present_paths.into_iter().collect();
            Some(pin_devshell_gc_root(
                gc_base_dir,
                project_dir,
                lock,
                store_prefix,
                active_user_store.as_deref(),
                &pinned_paths,
            )?)
        }
        None => None,
    };

    Ok(RealiseReport {
        total_store_paths,
        already_present,
        newly_realised: newly_realised_set.into_iter().collect(),
        missing_unresolved,
        gc_root,
        used_user_store,
        user_store_dir: active_user_store,
    })
}

fn path_exists_in_user_store(logical_store_path: &str, user_store_dir: Option<&Path>) -> bool {
    let Some(usd) = user_store_dir else {
        return false;
    };
    let Some(basename) = Path::new(logical_store_path).file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if basename.is_empty() || basename.contains('/') {
        return false;
    }
    usd.join(basename).exists()
}

/// Request parameters for delta transitive-closure materialisation shared between
/// [`ensure_devshell_store_paths_materialized`] and
/// `nixpkgs_adhoc::materialize_adhoc_packages_sync`.
pub(crate) struct DeltaPullRequest<'a> {
    pub requested_paths: &'a [String],
    pub store_prefix: &'a str,
    pub user_store_dir: Option<&'a Path>,
    pub substituters: &'a [String],
    pub trusted_public_keys: &'a [String],
    pub gc_root_dir: Option<&'a Path>,
    pub verbose: bool,
}

/// Outcome of a delta transitive-closure pull into either `store_prefix` (writable)
/// or an unprivileged `user_store_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeltaPullOutcome {
    /// Logical store paths (`<store_prefix>/<hash>-<name>`) newly materialized into `target_dir`.
    pub pulled_paths: Vec<String>,
    /// Number of closure members skipped because they already existed in `store_prefix`
    /// or `user_store_dir`.
    pub skipped_already_present: usize,
    /// True when `store_prefix` was not writable and paths were materialized into `user_store_dir`.
    pub used_user_store: bool,
    /// Physical directory where pulled paths were exported.
    pub target_dir: PathBuf,
    /// Optional preflight diagnostic if multi-cache preflight failed.
    pub preflight_error: Option<String>,
}

const MAX_DELTA_PULL_BATCH_SIZE: usize = 64;

#[derive(Debug)]
struct AdmittedSubstituterLease;

impl StoreSourceLease for AdmittedSubstituterLease {}

#[derive(Debug)]
struct ConfiguredSubstituterAdmission {
    allowed_urls: Vec<String>,
    store_prefix: String,
}

impl ConfiguredSubstituterAdmission {
    fn new(substituters: &[String], store_prefix: &str) -> Self {
        let mut allowed_urls = Vec::with_capacity(substituters.len());
        for raw in substituters {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(parsed) = Url::parse(trimmed) {
                allowed_urls.push(parsed.as_str().trim_end_matches('/').to_string());
            } else {
                allowed_urls.push(trimmed.trim_end_matches('/').to_string());
            }
        }
        Self {
            allowed_urls,
            store_prefix: store_prefix.to_string(),
        }
    }
}

impl StoreSourceAdmission for ConfiguredSubstituterAdmission {
    fn admit(
        &self,
        source: StoreSource<'_>,
        store_prefix: &str,
    ) -> Result<Arc<dyn StoreSourceLease>, crunch_store::Error> {
        if store_prefix != self.store_prefix {
            return Err(crunch_store::Error::Store(format!(
                "devshell-realise-admission-store-prefix-mismatch: expected {}, got {store_prefix}",
                self.store_prefix
            )));
        }
        match source {
            StoreSource::Substituter(url) => {
                let normalized = url.trim_end_matches('/');
                if self.allowed_urls.iter().any(|allowed| allowed == normalized) {
                    Ok(Arc::new(AdmittedSubstituterLease))
                } else {
                    Err(crunch_store::Error::Store(format!(
                        "devshell-realise-admission-denied: substituter '{url}' is not configured"
                    )))
                }
            }
            StoreSource::BaseLayer(path) => Err(crunch_store::Error::Store(format!(
                "devshell-realise-admission-denied: base layer '{}' is not permitted",
                path.display()
            ))),
        }
    }
}

/// Pull each missing store path and its **missing transitive closure** from configured
/// `crunch_store` substituters with Ed25519 signature verification, skipping any closure
/// path that already exists on disk in `store_prefix` OR `user_store_dir`.
///
/// When `store_prefix` is writable by the current user, paths are exported directly into
/// `store_prefix`. When `store_prefix` is read-only (e.g. `/nix/store` `0:30000 1775`),
/// only the minimal delta closure is exported into `user_store_dir` (`used_user_store = true`).
pub(crate) fn pull_missing_store_paths_delta(req: &DeltaPullRequest<'_>) -> Result<DeltaPullOutcome, RunError> {
    let store_prefix = req.store_prefix.trim_end_matches('/');
    if store_prefix.is_empty() || !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!("store_prefix must be an absolute path, got '{}'", req.store_prefix)));
    }

    let mut verifying_keys = Vec::with_capacity(req.trusted_public_keys.len());
    for raw_key in req.trusted_public_keys {
        let trimmed = raw_key.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = VerifyingKey::parse(trimmed)
            .map_err(|err| RunError::Internal(format!("invalid trusted public key '{trimmed}': {err}")))?;
        verifying_keys.push(parsed);
    }

    let mut parsed_store_paths = Vec::with_capacity(req.requested_paths.len());
    for raw_path in req.requested_paths {
        if let Ok(sp) = StorePath::<String>::from_absolute_path_with_prefix(raw_path.as_bytes(), store_prefix) {
            parsed_store_paths.push(sp);
        } else if raw_path.starts_with("/nix/store/")
            && let Ok(sp) = StorePath::<String>::from_absolute_path(raw_path.as_bytes())
        {
            parsed_store_paths.push(sp);
        }
    }

    let store_writable = crate::nixpkgs_adhoc::is_store_dir_writable(Path::new(store_prefix));
    let (target_dir, used_user_store) = if store_writable {
        let dir = PathBuf::from(store_prefix);
        if !dir.exists() {
            fs::create_dir_all(&dir).map_err(|err| {
                RunError::Internal(format!("creating store output directory '{}': {err}", dir.display()))
            })?;
        }
        (dir, false)
    } else if let Some(usd) = req.user_store_dir {
        let existed = usd.exists();
        fs::create_dir_all(usd).map_err(|err| {
            RunError::Internal(format!("creating unprivileged user-store directory '{}': {err}", usd.display()))
        })?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(usd, fs::Permissions::from_mode(0o700)).map_err(|err| {
                RunError::Internal(format!(
                    "setting 0700 permissions on unprivileged user-store directory '{}': {err}",
                    usd.display()
                ))
            })?;
        }
        #[cfg(not(unix))]
        let _ = existed;
        (usd.to_path_buf(), true)
    } else {
        return Err(RunError::Internal(format!(
            "store prefix '{store_prefix}' is not writable and no user_store_dir is configured"
        )));
    };

    if parsed_store_paths.is_empty() {
        return Ok(DeltaPullOutcome {
            pulled_paths: Vec::new(),
            skipped_already_present: 0,
            used_user_store,
            target_dir,
            preflight_error: None,
        });
    }

    let state_key = blake3::hash(format!("{store_prefix}\0{}", target_dir.display()).as_bytes()).to_hex().to_string();
    let temp_state_guard;
    let state_dir = if let Some(gc_dir) = req.gc_root_dir {
        temp_state_guard = None;
        let dir = gc_dir.join(".store-state").join(&state_key[..16]);
        fs::create_dir_all(&dir)
            .map_err(|err| RunError::Internal(format!("creating realise store state '{}': {err}", dir.display())))?;
        dir
    } else if used_user_store {
        temp_state_guard = None;
        let parent = target_dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("/tmp"));
        let dir = parent.join(".mantle-user-store-state").join(&state_key[..16]);
        fs::create_dir_all(&dir)
            .map_err(|err| RunError::Internal(format!("creating user-store state '{}': {err}", dir.display())))?;
        dir
    } else {
        let tmp = tempfile::Builder::new()
            .prefix("mantle-devshell-realise-state-")
            .tempdir()
            .map_err(|err| RunError::Internal(format!("creating temporary realise store state: {err}")))?;
        let dir = tmp.path().to_path_buf();
        temp_state_guard = Some(tmp);
        dir
    };

    let auth = CacheAuthConfig::from_env()
        .map_err(|err| RunError::Internal(format!("loading cache auth from environment: {err}")))?;
    let admission = Arc::new(ConfiguredSubstituterAdmission::new(req.substituters, store_prefix));
    let multi_opts = MultiCachePullOptions {
        cache_urls: req.substituters.to_vec(),
        trusted_public_keys: verifying_keys,
        auth,
        trust_unsigned: false,
        store_prefix: store_prefix.to_string(),
    };
    let store_config = StoreConfig {
        backend: StoreBackend::Snix,
        state_dir,
        output_dir: target_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: store_prefix.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: Some(admission),
    };
    let store_prefix_owned = store_prefix.to_string();
    let user_store_owned = req.user_store_dir.map(Path::to_path_buf);
    let target_dir_for_report = target_dir.clone();
    let verbose = req.verbose;

    let (pulled_paths, skipped_already_present, preflight_error) = run_future_blocking(async move {
        let handle = StoreHandle::open(store_config)
            .await
            .map_err(|err| RunError::Internal(format!("opening store handle for delta realisation: {err}")))?;

        let mut client = match MultiCacheClient::preflight(&handle, multi_opts).await {
            Ok(client) => client,
            Err(err) => {
                let msg = err.to_string();
                if verbose {
                    eprintln!("mantle: multi-cache preflight warning: {msg}");
                }
                return Ok((Vec::new(), 0usize, Some(msg)));
            }
        };

        let is_in_base =
            |sp: &StorePath<String>| -> bool { Path::new(&store_prefix_owned).join(sp.to_string()).exists() };
        let is_in_user_store = |sp: &StorePath<String>| -> bool {
            user_store_owned.as_ref().is_some_and(|dir| dir.join(sp.to_string()).exists())
        };

        let mut visited: BTreeSet<[u8; 20]> = BTreeSet::new();
        let mut pull_queue: VecDeque<StorePath<String>> = VecDeque::new();
        let mut inspect_existing_queue: VecDeque<StorePath<String>> = VecDeque::new();
        let mut skipped_already_present: usize = 0;
        let mut realised: BTreeSet<String> = BTreeSet::new();

        for sp in parsed_store_paths {
            if visited.len() >= MAX_STORE_PATHS || !visited.insert(*sp.digest()) {
                continue;
            }
            if is_in_base(&sp) {
                skipped_already_present = skipped_already_present.saturating_add(1);
            } else if is_in_user_store(&sp) {
                skipped_already_present = skipped_already_present.saturating_add(1);
                inspect_existing_queue.push_back(sp);
            } else {
                pull_queue.push_back(sp);
            }
        }

        // Bounded BFS across missing transitive references while skipping any
        // closure member already present on disk in `store_prefix` or `user_store_dir`.
        for _wave in 0..MAX_STORE_PATHS {
            while let Some(existing_sp) = inspect_existing_queue.pop_front() {
                if let Ok(Some(pi)) = handle.pathinfo_service().get(*existing_sp.digest()).await {
                    for ref_sp in pi.references {
                        if visited.len() >= MAX_STORE_PATHS || !visited.insert(*ref_sp.digest()) {
                            continue;
                        }
                        if is_in_base(&ref_sp) {
                            skipped_already_present = skipped_already_present.saturating_add(1);
                        } else if is_in_user_store(&ref_sp) {
                            skipped_already_present = skipped_already_present.saturating_add(1);
                            inspect_existing_queue.push_back(ref_sp);
                        } else {
                            pull_queue.push_back(ref_sp);
                        }
                    }
                }
            }

            if pull_queue.is_empty() {
                break;
            }

            let mut batch = Vec::with_capacity(pull_queue.len().min(MAX_DELTA_PULL_BATCH_SIZE));
            while batch.len() < MAX_DELTA_PULL_BATCH_SIZE {
                let Some(next) = pull_queue.pop_front() else {
                    break;
                };
                batch.push(next);
            }

            match client.import_paths(&handle, &batch).await {
                Ok(report) => {
                    for pulled in report.paths {
                        let abs = format!("{store_prefix_owned}/{}", pulled.store_path);
                        realised.insert(abs);
                    }
                    for sp in &batch {
                        if let Ok(Some(pi)) = handle.pathinfo_service().get(*sp.digest()).await {
                            for ref_sp in pi.references {
                                if visited.len() >= MAX_STORE_PATHS || !visited.insert(*ref_sp.digest()) {
                                    continue;
                                }
                                if is_in_base(&ref_sp) {
                                    skipped_already_present = skipped_already_present.saturating_add(1);
                                } else if is_in_user_store(&ref_sp) {
                                    skipped_already_present = skipped_already_present.saturating_add(1);
                                    inspect_existing_queue.push_back(ref_sp);
                                } else {
                                    pull_queue.push_back(ref_sp);
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    if verbose {
                        eprintln!("mantle: could not realise delta batch from substituters: {err}");
                    }
                }
            }
        }

        Ok((realised.into_iter().collect::<Vec<String>>(), skipped_already_present, None))
    })?;

    drop(temp_state_guard);
    Ok(DeltaPullOutcome {
        pulled_paths,
        skipped_already_present,
        used_user_store,
        target_dir: target_dir_for_report,
        preflight_error,
    })
}

fn run_future_blocking<T, F>(future: F) -> Result<T, RunError>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, RunError>> + Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| RunError::Internal(format!("creating tokio runtime for devShell realisation: {err}")))?;
            rt.block_on(future)
        });
        handle
            .join()
            .map_err(|_| RunError::Internal("devShell realisation runtime thread panicked".to_string()))?
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| RunError::Internal(format!("creating tokio runtime for devShell realisation: {err}")))?;
        rt.block_on(future)
    }
}

fn pin_devshell_gc_root(
    gc_base_dir: &Path,
    project_dir: &Path,
    lock: &FlakeDevShellLock,
    store_prefix: &str,
    user_store_dir: Option<&Path>,
    store_paths: &[String],
) -> Result<PathBuf, RunError> {
    let canonical_project = canonicalize_or_normalize(project_dir);
    let canonical_project_str = canonical_project.to_string_lossy().into_owned();
    let project_hash = blake3::hash(canonical_project_str.as_bytes()).to_hex().to_string();
    debug_assert_eq!(project_hash.len(), BLAKE3_HEX_LEN);

    let root_dir = gc_base_dir.join(&project_hash);
    fs::create_dir_all(&root_dir).map_err(|err| {
        RunError::Internal(format!("creating devShell GC root directory '{}': {err}", root_dir.display()))
    })?;

    let mut desired_links = BTreeSet::new();
    for store_path in store_paths {
        let Some(basename) = Path::new(store_path).file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if basename.is_empty() || basename == "manifest.json" || basename.contains('/') {
            continue;
        }
        desired_links.insert(basename.to_string());
        let link_path = root_dir.join(basename);
        let logical_target = Path::new(store_path);
        let physical_target = if logical_target.exists() {
            logical_target.to_path_buf()
        } else if let Some(usd) = user_store_dir
            && usd.join(basename).exists()
        {
            usd.join(basename)
        } else {
            logical_target.to_path_buf()
        };
        replace_symlink(&physical_target, &link_path)?;
    }

    // Remove stale symlinks from older generations of this project's devShell so unreferenced
    // store paths can be reclaimed by garbage collection.
    if let Ok(entries) = fs::read_dir(&root_dir) {
        for entry_res in entries {
            let Ok(entry) = entry_res else {
                continue;
            };
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if name_str == "manifest.json" || name_str.starts_with('.') {
                continue;
            }
            if !desired_links.contains(name_str)
                && let Ok(meta) = fs::symlink_metadata(entry.path())
                && meta.file_type().is_symlink()
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    let manifest = DevShellGcRootManifest {
        schema: DEVSHELL_GC_ROOT_SCHEMA.to_string(),
        project_dir: canonical_project_str,
        devshell_name: lock.name.clone(),
        system: lock.system.clone(),
        store_prefix: store_prefix.to_string(),
        store_paths: store_paths.to_vec(),
    };
    let mut encoded = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| RunError::Internal(format!("serializing devShell GC root manifest: {err}")))?;
    encoded.push(b'\n');

    write_file_atomically(&root_dir.join("manifest.json"), &encoded, ".manifest.tmp.")?;
    Ok(root_dir)
}

#[cfg(unix)]
fn replace_symlink(target: &Path, link_path: &Path) -> Result<(), RunError> {
    if let Ok(existing_target) = fs::read_link(link_path)
        && existing_target == target
    {
        return Ok(());
    }
    if fs::symlink_metadata(link_path).is_ok() {
        fs::remove_file(link_path).map_err(|err| {
            RunError::Internal(format!("removing stale GC root symlink '{}': {err}", link_path.display()))
        })?;
    }
    std::os::unix::fs::symlink(target, link_path).map_err(|err| {
        RunError::Internal(format!(
            "creating GC root symlink '{}' -> '{}': {err}",
            link_path.display(),
            target.display()
        ))
    })
}

#[cfg(not(unix))]
fn replace_symlink(_target: &Path, _link_path: &Path) -> Result<(), RunError> {
    Ok(())
}

// ============================================================================
// #2: Content-Addressed DevShell Cache (Local + HTTP/P2P) + Remote Eval
// ============================================================================

/// Options for the content-addressed DevShell cache and zero-touch remote eval fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevShellCasOptions {
    /// Local directory holding `<blake3_key>.json` cached [`FlakeDevShellLock`] entries.
    pub local_cache_dir: PathBuf,
    /// Optional HTTP/HTTPS remote CAS cache base URLs (`GET`/`PUT <url>/devshell-cas/<key>.json`).
    pub remote_cache_urls: Vec<String>,
    /// Optional SSH target (`user@host` or SSH config alias) for zero-touch remote eval.
    pub remote_eval_host: Option<String>,
    /// When true, skip all remote HTTP cache and SSH eval network calls.
    pub offline: bool,
    /// Emit diagnostic messages to stderr when true.
    pub verbose: bool,
}

/// Mode of remote devShell evaluation selected from project files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteEvalKind {
    /// Flake project (`flake.nix`) evaluated via `nix print-dev-env --json`.
    Flake,
    /// Devenv project (`devenv.nix` / `devenv.yaml`) evaluated via `devenv print-dev-env`.
    Devenv,
}

/// Constructed `ssh` command specification for zero-touch remote devShell evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEvalCommand {
    /// Executable program (`"ssh"`).
    pub program: String,
    /// Ordered argv passed to `program`.
    pub args: Vec<String>,
    /// Detected project evaluation kind (`Flake` or `Devenv`).
    pub kind: RemoteEvalKind,
}

/// Build default [`DevShellCasOptions`] from `MANTLE_DEVSHELL_CACHE_URLS`,
/// `MANTLE_REMOTE_EVAL_HOST`, `MANTLE_OFFLINE`, and XDG cache directories.
pub fn default_cas_options() -> DevShellCasOptions {
    let mut remote_cache_urls = Vec::new();
    if let Ok(raw_urls) = std::env::var("MANTLE_DEVSHELL_CACHE_URLS") {
        extend_unique_tokens(&mut remote_cache_urls, &raw_urls);
    }

    let remote_eval_host = std::env::var("MANTLE_REMOTE_EVAL_HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let local_cache_dir = resolve_default_cas_cache_dir();

    DevShellCasOptions {
        local_cache_dir,
        remote_cache_urls,
        remote_eval_host,
        offline: is_env_truthy("MANTLE_OFFLINE"),
        verbose: false,
    }
}

fn resolve_default_cas_cache_dir() -> PathBuf {
    if let Ok(xdg_cache) = std::env::var("XDG_CACHE_HOME")
        && !xdg_cache.trim().is_empty()
    {
        return PathBuf::from(xdg_cache).join("mantle").join("devshell-cas");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".cache").join("mantle").join("devshell-cas");
    }
    std::env::temp_dir().join("mantle-devshell-cas")
}

/// Compute the deterministic 64-char lowercase hex BLAKE3 CAS key over
/// `(schema_v1, name, system, flake.lock, flake.nix, shell.nix, devenv.yaml, devenv.lock,
/// devenv.nix)`.
///
/// Returns `Ok(None)` when none of those lock/source files exist in `project_dir`.
pub fn compute_devshell_cas_key(project_dir: &Path, name: &str, system: &str) -> Result<Option<String>, RunError> {
    validate_devshell_name(name)?;
    validate_system(system)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(DEVSHELL_CAS_KEY_DOMAIN);
    hash_len_prefixed(&mut hasher, name.as_bytes());
    hash_len_prefixed(&mut hasher, system.as_bytes());

    let mut found_any_input = false;
    for filename in CAS_INPUT_FILES {
        hash_len_prefixed(&mut hasher, filename.as_bytes());
        let file_path = project_dir.join(filename);
        match read_optional_bounded_bytes(&file_path, filename, MAX_LOCK_INPUT_BYTES)? {
            Some(bytes) => {
                found_any_input = true;
                hasher.update(&[1u8]);
                hash_len_prefixed(&mut hasher, &bytes);
            }
            None => {
                hasher.update(&[0u8]);
            }
        }
    }

    if !found_any_input {
        return Ok(None);
    }

    let digest = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(Some(digest))
}

fn hash_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len_u64.to_be_bytes());
    hasher.update(bytes);
}

/// Look up a cached [`FlakeDevShellLock`] in the local CAS directory, falling back to
/// configured HTTP/P2P remote CAS URLs (`GET <url>/devshell-cas/<key>.json`) when online.
///
/// Validates schema, selector/system match, and lockfile hash before returning; populates
/// the local cache atomically on a remote hit.
pub fn lookup_devshell_cas(
    project_dir: &Path,
    name: &str,
    system: &str,
    opts: &DevShellCasOptions,
) -> Result<Option<FlakeDevShellLock>, RunError> {
    let Some(key) = compute_devshell_cas_key(project_dir, name, system)? else {
        return Ok(None);
    };

    let local_path = opts.local_cache_dir.join(format!("{key}.json"));
    if local_path.is_file() {
        match load_devshell_lock(&local_path) {
            Ok(lock) if validate_cas_lock_matches(&lock, project_dir, name, system)? => {
                return Ok(Some(lock));
            }
            Ok(_) => {
                if opts.verbose {
                    eprintln!("mantle: ignoring mismatched local devShell CAS entry '{}'", local_path.display());
                }
            }
            Err(err) => {
                if opts.verbose {
                    eprintln!("mantle: ignoring corrupt local devShell CAS entry '{}': {err}", local_path.display());
                }
            }
        }
    }

    if opts.offline || opts.remote_cache_urls.is_empty() {
        return Ok(None);
    }

    let agent = build_cas_http_agent();
    for raw_base in &opts.remote_cache_urls {
        let Some(entry_url) = build_cas_entry_url(raw_base, &key) else {
            continue;
        };
        let response = match agent.get(&entry_url).header("user-agent", "mantle-devshell-cas/0.1").call() {
            Ok(resp) => resp,
            Err(err) => {
                if opts.verbose {
                    eprintln!("mantle: remote devShell CAS GET '{entry_url}' failed: {err}");
                }
                continue;
            }
        };

        let status = response.status().as_u16();
        if status != HTTP_STATUS_OK {
            continue;
        }

        let mut body = Vec::new();
        let read_limit = MAX_CAS_LOCK_BYTES.saturating_add(1);
        if let Err(err) = response.into_body().with_config().limit(read_limit).reader().read_to_end(&mut body) {
            if opts.verbose {
                eprintln!("mantle: reading remote devShell CAS body from '{entry_url}' failed: {err}");
            }
            continue;
        }

        let body_len_u64 = u64::try_from(body.len()).unwrap_or(u64::MAX);
        if body_len_u64 > MAX_CAS_LOCK_BYTES {
            if opts.verbose {
                eprintln!("mantle: remote devShell CAS entry '{entry_url}' exceeded {MAX_CAS_LOCK_BYTES} bytes");
            }
            continue;
        }

        let lock: FlakeDevShellLock = match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                if opts.verbose {
                    eprintln!("mantle: invalid remote devShell CAS JSON from '{entry_url}': {err}");
                }
                continue;
            }
        };

        if !validate_cas_lock_matches(&lock, project_dir, name, system)? {
            if opts.verbose {
                eprintln!("mantle: remote devShell CAS entry '{entry_url}' failed schema/hash verification");
            }
            continue;
        }

        // Populate local cache atomically so future lookups hit disk in < 1ms.
        let mut encoded = serde_json::to_vec_pretty(&lock)
            .map_err(|err| RunError::Internal(format!("serializing cached devShell lock: {err}")))?;
        encoded.push(b'\n');
        let _ = write_file_atomically(&local_path, &encoded, ".cas-lock.tmp.");
        return Ok(Some(lock));
    }

    Ok(None)
}

/// Atomically persist `lock` into the local DevShell CAS (`<local_cache_dir>/<key>.json`)
/// and perform a best-effort HTTP `PUT <url>/devshell-cas/<key>.json` to configured remote
/// cache URLs when online.
pub fn store_devshell_cas(
    project_dir: &Path,
    name: &str,
    system: &str,
    lock: &FlakeDevShellLock,
    opts: &DevShellCasOptions,
) -> Result<Option<PathBuf>, RunError> {
    let Some(key) = compute_devshell_cas_key(project_dir, name, system)? else {
        return Ok(None);
    };

    validate_lock_structure(lock)?;

    let local_path = opts.local_cache_dir.join(format!("{key}.json"));
    let mut encoded = serde_json::to_vec_pretty(lock)
        .map_err(|err| RunError::Internal(format!("serializing devShell lock for CAS: {err}")))?;
    encoded.push(b'\n');

    write_file_atomically(&local_path, &encoded, ".cas-lock.tmp.")?;

    if !opts.offline && !opts.remote_cache_urls.is_empty() {
        let agent = build_cas_http_agent();
        for raw_base in &opts.remote_cache_urls {
            let Some(entry_url) = build_cas_entry_url(raw_base, &key) else {
                continue;
            };
            let result = agent
                .put(&entry_url)
                .header("user-agent", "mantle-devshell-cas/0.1")
                .content_type("application/json")
                .send(&encoded[..]);
            if let Err(err) = result
                && opts.verbose
            {
                eprintln!("mantle: best-effort remote devShell CAS PUT '{entry_url}' failed: {err}");
            }
        }
    }

    Ok(Some(local_path))
}

/// Build a safe, shell-injection-proof `ssh` command specification for evaluating a project's
/// devShell on `host` (`nix print-dev-env --json` for flakes or `devenv print-dev-env` for
/// `devenv` repositories).
pub fn build_remote_eval_command(
    host: &str,
    project_dir: &Path,
    name: &str,
    system: &str,
) -> Result<RemoteEvalCommand, RunError> {
    let trimmed_host = host.trim();
    validate_remote_host(trimmed_host)?;
    validate_devshell_name(name)?;
    validate_system(system)?;

    let dir_str = project_dir.to_string_lossy();
    if dir_str.is_empty() || dir_str.contains('\0') {
        return Err(RunError::Internal("project_dir must be non-empty and must not contain NUL bytes".to_string()));
    }

    let is_devenv_repo = name == DEVENV_DEVSHELL_NAME
        || (!project_dir.join("flake.nix").is_file()
            && (project_dir.join("devenv.nix").is_file() || project_dir.join("devenv.yaml").is_file()));

    let quoted_dir = shell_single_quote(&dir_str);
    let (kind, remote_script) = if is_devenv_repo {
        (RemoteEvalKind::Devenv, format!("cd {quoted_dir} && devenv print-dev-env"))
    } else {
        let installable = format!(".#devShells.{system}.{name}");
        let quoted_installable = shell_single_quote(&installable);
        (
            RemoteEvalKind::Flake,
            format!(
                "cd {quoted_dir} && nix --extra-experimental-features 'nix-command flakes' print-dev-env --json {quoted_installable}"
            ),
        )
    };

    Ok(RemoteEvalCommand {
        program: "ssh".to_string(),
        args: vec![
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            "ConnectTimeout=15".to_string(),
            "--".to_string(),
            trimmed_host.to_string(),
            remote_script,
        ],
        kind,
    })
}

/// Evaluate a project's devShell on `opts.remote_eval_host` over SSH when online, parse the
/// result into a [`FlakeDevShellLock`], write `<project_dir>/.mantle/devshell-lock/<name>.json`,
/// and populate the DevShell CAS.
///
/// Returns `Ok(None)` when `opts.offline` is true or `opts.remote_eval_host` is unset.
pub fn remote_eval_devshell(
    project_dir: &Path,
    name: &str,
    system: &str,
    opts: &DevShellCasOptions,
) -> Result<Option<FlakeDevShellLock>, RunError> {
    if opts.offline {
        return Ok(None);
    }
    let Some(host) = opts.remote_eval_host.as_deref().map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(None);
    };

    let cmd_spec = build_remote_eval_command(host, project_dir, name, system)?;
    let output = Command::new(&cmd_spec.program).args(&cmd_spec.args).output().map_err(|err| {
        RunError::Internal(format!("executing '{}' for remote devShell eval on '{host}': {err}", cmd_spec.program))
    })?;

    if !output.status.success() {
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let stderr_snippet = truncate_utf8_bytes(stderr_raw.trim(), MAX_STDERR_SNIPPET_BYTES);
        return Err(RunError::Internal(format!(
            "remote devShell eval on '{host}' failed (status {:?}): {stderr_snippet}",
            output.status.code()
        )));
    }

    let lock = match cmd_spec.kind {
        RemoteEvalKind::Flake => {
            let flake_lock_bytes =
                read_optional_bounded_bytes(&project_dir.join("flake.lock"), "flake.lock", MAX_LOCK_INPUT_BYTES)?;
            import_from_nix_print_dev_env_json(&output.stdout, name, system, flake_lock_bytes.as_deref())?
        }
        RemoteEvalKind::Devenv => import_from_devenv_print_dev_env(&output.stdout, project_dir, system)?,
    };

    let lock_dir = project_dir.join(DEVSHELL_LOCK_REL_DIR);
    write_devshell_lock(&lock_dir, &lock)?;
    store_devshell_cas(project_dir, &lock.name, system, &lock, opts)?;
    Ok(Some(lock))
}

fn validate_cas_lock_matches(
    lock: &FlakeDevShellLock,
    project_dir: &Path,
    name: &str,
    system: &str,
) -> Result<bool, RunError> {
    if validate_lock_structure(lock).is_err() {
        return Ok(false);
    }
    if lock.name != name || lock.system != system {
        return Ok(false);
    }
    if let Some(ref expected) = lock.flake_lock_blake3 {
        let flake_hash = read_optional_flake_lock_hash(project_dir)?;
        let devenv_hash = compute_devenv_fingerprint(project_dir)?;
        let matches_flake = flake_hash.as_deref() == Some(expected.as_str());
        let matches_devenv = devenv_hash.as_deref() == Some(expected.as_str());
        if (flake_hash.is_some() || devenv_hash.is_some()) && !matches_flake && !matches_devenv {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_lock_structure(lock: &FlakeDevShellLock) -> Result<(), RunError> {
    if lock.schema != FLAKE_DEVSHELL_LOCK_SCHEMA {
        return Err(RunError::Internal(format!(
            "unsupported devShell lock schema '{}'; expected '{FLAKE_DEVSHELL_LOCK_SCHEMA}'",
            lock.schema
        )));
    }
    validate_devshell_name(&lock.name)?;
    validate_system(&lock.system)?;
    if lock.sidecar.version != SUPPORTED_SIDECAR_VERSION {
        return Err(RunError::Internal(format!(
            "unsupported devShell sidecar version {}; expected {SUPPORTED_SIDECAR_VERSION}",
            lock.sidecar.version
        )));
    }
    if let Some(ref digest) = lock.flake_lock_blake3 {
        let valid_hex =
            digest.len() == BLAKE3_HEX_LEN && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid_hex {
            return Err(RunError::Internal(format!(
                "flake_lock_blake3 '{digest}' is not a valid 64-char lowercase hex digest"
            )));
        }
    }
    Ok(())
}

fn build_cas_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(CAS_HTTP_CONNECT_TIMEOUT_SECS)))
        .timeout_global(Some(Duration::from_secs(CAS_HTTP_GLOBAL_TIMEOUT_SECS)))
        .http_status_as_error(false)
        .max_redirects(2)
        .build()
        .new_agent()
}

fn build_cas_entry_url(raw_base: &str, key: &str) -> Option<String> {
    let trimmed = raw_base.trim().trim_end_matches('/');
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return None;
    }
    let _parsed = Url::parse(trimmed).ok()?;
    Some(format!("{trimmed}/devshell-cas/{key}.json"))
}

fn validate_remote_host(host: &str) -> Result<(), RunError> {
    if host.is_empty() {
        return Err(RunError::Internal("remote eval host must not be empty".to_string()));
    }
    if host.len() > MAX_REMOTE_HOST_BYTES {
        return Err(RunError::Internal(format!(
            "remote eval host exceeds maximum length of {MAX_REMOTE_HOST_BYTES} bytes"
        )));
    }
    if host.starts_with('-')
        || host.bytes().any(|b| b.is_ascii_whitespace() || b == b'\0' || b == b';' || b == b'`' || b == b'$')
    {
        return Err(RunError::Internal(format!(
            "remote eval host '{host}' contains disallowed characters or starts with '-'"
        )));
    }
    Ok(())
}

fn shell_single_quote(input: &str) -> String {
    let mut quoted = String::with_capacity(input.len().saturating_add(2));
    quoted.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

// ============================================================================
// Shared validation & bounded I/O helpers
// ============================================================================

fn normalize_shell_selector(name: Option<&str>) -> &str {
    name.map(|raw| raw.strip_prefix(".#").unwrap_or(raw)).filter(|s| !s.is_empty()).unwrap_or("default")
}

fn validate_system(system: &str) -> Result<(), RunError> {
    if system.is_empty() || system.len() > MAX_SYSTEM_BYTES {
        return Err(RunError::Internal(format!(
            "invalid system '{system}': must be between 1 and {MAX_SYSTEM_BYTES} bytes"
        )));
    }
    let valid_chars = system.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !valid_chars || system.starts_with('-') {
        return Err(RunError::Internal(format!(
            "invalid system '{system}': must contain only ASCII alphanumerics, '_', and '-', and not start with '-'"
        )));
    }
    Ok(())
}

fn is_env_truthy(var_name: &str) -> bool {
    std::env::var(var_name).ok().is_some_and(|val| {
        let trimmed = val.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("yes")
    })
}

fn extend_unique_tokens(dest: &mut Vec<String>, raw: &str) {
    for token in raw.split(|c: char| c.is_ascii_whitespace() || c == ',') {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            push_unique_string(dest, trimmed.to_string());
        }
    }
}

fn push_unique_string(dest: &mut Vec<String>, value: String) {
    if !dest.iter().any(|existing| existing == &value) {
        dest.push(value);
    }
}

fn read_bounded_utf8_file(path: &Path, limit_bytes: usize) -> Result<String, io::Error> {
    let meta = fs::metadata(path)?;
    if usize::try_from(meta.len()).unwrap_or(usize::MAX) > limit_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file '{}' exceeds {limit_bytes} byte limit", path.display()),
        ));
    }
    let bytes = fs::read(path)?;
    if bytes.len() > limit_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file '{}' exceeds {limit_bytes} byte limit", path.display()),
        ));
    }
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn read_optional_bounded_bytes(path: &Path, label: &str, limit_bytes: usize) -> Result<Option<Vec<u8>>, RunError> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Internal(format!("stat {label} '{}': {err}", path.display())));
        }
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if file_len > limit_bytes {
        return Err(RunError::Internal(format!(
            "{label} '{}' size {file_len} exceeds limit of {limit_bytes} bytes",
            path.display()
        )));
    }
    let bytes =
        fs::read(path).map_err(|err| RunError::Internal(format!("read {label} '{}': {err}", path.display())))?;
    if bytes.len() > limit_bytes {
        return Err(RunError::Internal(format!(
            "{label} '{}' size {} exceeds limit of {limit_bytes} bytes",
            path.display(),
            bytes.len()
        )));
    }
    Ok(Some(bytes))
}

fn write_file_atomically(path: &Path, bytes: &[u8], temp_prefix: &str) -> Result<(), RunError> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("creating directory '{}': {err}", parent.display())))?;

    let mut temp = tempfile::Builder::new()
        .prefix(temp_prefix)
        .tempfile_in(parent)
        .map_err(|err| RunError::Internal(format!("creating temp file in '{}': {err}", parent.display())))?;

    temp.as_file_mut()
        .write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| RunError::Internal(format!("writing '{}': {err}", path.display())))?;

    temp.persist(path)
        .map_err(|err| RunError::Internal(format!("atomically persisting '{}': {}", path.display(), err.error)))?;
    Ok(())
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

// ============================================================================
// Unit & Loopback Integration Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::BufRead;
    use std::io::BufReader;
    use std::net::SocketAddr;
    use std::net::TcpListener;
    use std::net::TcpStream;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread;

    use crunch_shell::ShellSidecar;
    use crunch_store::nix_cache_server::NixCacheServerConfig;
    use crunch_store::nix_cache_server::ServeCompression;
    use crunch_store::nix_cache_server::spawn_nix_cache_server;
    use nix_compat::narinfo::SigningKey;
    use nix_compat::narinfo::fingerprint_with_store_dir;
    use pretty_assertions::assert_eq;
    use snix_castore::Node;
    use snix_castore::blobservice::BlobService;
    use snix_store::path_info::PathInfo;
    use snix_store::pathinfoservice::PathInfoService;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt;

    use super::*;

    const SAMPLE_STORE_A: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-rustc-1.85.0";
    const SAMPLE_STORE_B: &str = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-cargo-1.85.0";
    const SAMPLE_STORE_C: &str = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-openssl-3.0.15";
    const SAMPLE_PROFILE: &str = "/nix/store/3123456789abcdfghijklmnpqrsvwxyz-devenv-profile";

    fn sample_lock(name: &str, system: &str, hash: Option<String>, env: BTreeMap<String, String>) -> FlakeDevShellLock {
        FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: name.to_string(),
            system: system.to_string(),
            flake_lock_blake3: hash,
            drv_path: None,
            store_paths: vec![SAMPLE_STORE_A.to_string()],
            sidecar: ShellSidecar {
                version: SUPPORTED_SIDECAR_VERSION,
                env,
                path_entries: vec![PathBuf::from(format!("{SAMPLE_STORE_A}/bin"))],
                hook: Some("echo hi".to_string()),
            },
        }
    }

    // ---- #4: Git Worktree Resolution & Inheritance tests ----

    #[test]
    fn resolve_git_main_worktree_handles_absolute_gitdir_and_commondir() {
        let tmp = tempdir().unwrap();
        let main_wt = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("linked-wt");
        let gitdir = main_wt.join(".git").join("worktrees").join("linked-wt");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&linked_wt).unwrap();

        fs::write(linked_wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();

        let resolved = resolve_git_main_worktree(&linked_wt).expect("should resolve main worktree");
        assert_eq!(resolved, fs::canonicalize(&main_wt).unwrap());
    }

    #[test]
    fn resolve_git_main_worktree_handles_relative_gitdir_and_fallback_without_commondir() {
        let tmp = tempdir().unwrap();
        let main_wt = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("linked-wt");
        let gitdir = main_wt.join(".git").join("worktrees").join("feature-x");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&linked_wt).unwrap();

        // Relative gitdir AND no commondir file -> falls back to parent of `.../worktrees/<name>`.
        fs::write(linked_wt.join(".git"), "gitdir: ../main-repo/.git/worktrees/feature-x\n").unwrap();

        let resolved = resolve_git_main_worktree(&linked_wt).expect("should derive main worktree");
        assert_eq!(resolved, fs::canonicalize(&main_wt).unwrap());
    }

    #[test]
    fn resolve_git_main_worktree_returns_none_for_regular_checkout_or_non_git() {
        let tmp = tempdir().unwrap();
        let main_wt = tmp.path().join("main-repo");
        fs::create_dir_all(main_wt.join(".git")).unwrap();
        assert_eq!(resolve_git_main_worktree(&main_wt), None);

        let plain = tmp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(resolve_git_main_worktree(&plain), None);
    }

    #[test]
    fn worktree_inheritance_succeeds_on_matching_flake_lock_and_refuses_mismatch() {
        let tmp = tempdir().unwrap();
        let main_wt = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("linked-wt");
        let gitdir = main_wt.join(".git").join("worktrees").join("wt1");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&linked_wt).unwrap();
        fs::write(linked_wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();

        let flake_lock_bytes = br#"{"nodes":{"root":{}},"version":7}"#;
        fs::write(main_wt.join("flake.lock"), flake_lock_bytes).unwrap();
        fs::write(linked_wt.join("flake.lock"), flake_lock_bytes).unwrap();

        let lock = sample_lock(
            "default",
            "x86_64-linux",
            Some(hash_flake_lock_bytes(flake_lock_bytes)),
            BTreeMap::from([("RUST_LOG".to_string(), "info".to_string())]),
        );
        write_devshell_lock(&main_wt.join(DEVSHELL_LOCK_REL_DIR), &lock).unwrap();

        let inherited = try_inherit_worktree_devshell(&linked_wt, Some("default"), "x86_64-linux")
            .unwrap()
            .expect("matching flake.lock should inherit");
        assert_eq!(inherited.name, "default");
        assert_eq!(inherited.sidecar.env.get("RUST_LOG").map(String::as_str), Some("info"));

        // Mutate flake.lock in the linked worktree -> MUST refuse to inherit stale lock!
        fs::write(linked_wt.join("flake.lock"), br#"{"nodes":{"root":{"rev":"different"}},"version":7}"#).unwrap();
        let refused = try_inherit_worktree_devshell(&linked_wt, Some("default"), "x86_64-linux").unwrap();
        assert_eq!(refused, None);
    }

    #[test]
    fn worktree_inheritance_rewrites_devenv_root_while_preserving_profile_and_store_paths() {
        let tmp = tempdir().unwrap();
        let main_wt = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("linked-wt");
        let gitdir = main_wt.join(".git").join("worktrees").join("wt-devenv");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&linked_wt).unwrap();
        fs::write(linked_wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();

        let main_canon = fs::canonicalize(&main_wt).unwrap();
        let linked_canon = fs::canonicalize(&linked_wt).unwrap();

        for dir in [&main_wt, &linked_wt] {
            fs::write(dir.join("devenv.yaml"), "inputs: {}\n").unwrap();
            fs::write(dir.join("devenv.lock"), "{}\n").unwrap();
            fs::write(dir.join("devenv.nix"), "{ pkgs, ... }: {}\n").unwrap();
        }
        let devenv_fp = compute_devenv_fingerprint(&main_wt).unwrap().unwrap();

        let env = BTreeMap::from([
            ("DEVENV_ROOT".to_string(), main_canon.to_string_lossy().into_owned()),
            ("DEVENV_DOTFILE".to_string(), main_canon.join(".devenv").to_string_lossy().into_owned()),
            ("DEVENV_STATE".to_string(), main_canon.join(".devenv").join("state").to_string_lossy().into_owned()),
            ("DEVENV_PROFILE".to_string(), SAMPLE_PROFILE.to_string()),
        ]);
        let lock = sample_lock(DEVENV_DEVSHELL_NAME, "x86_64-linux", Some(devenv_fp), env);
        write_devshell_lock(&main_wt.join(DEVSHELL_LOCK_REL_DIR), &lock).unwrap();

        let inherited = try_inherit_worktree_devshell(&linked_wt, None, "x86_64-linux")
            .unwrap()
            .expect("matching devenv inputs should inherit");

        assert_eq!(
            inherited.sidecar.env.get("DEVENV_ROOT").map(String::as_str),
            Some(linked_canon.to_string_lossy().as_ref())
        );
        assert_eq!(
            inherited.sidecar.env.get("DEVENV_DOTFILE").map(String::as_str),
            Some(linked_canon.join(".devenv").to_string_lossy().as_ref())
        );
        assert_eq!(
            inherited.sidecar.env.get("DEVENV_STATE").map(String::as_str),
            Some(linked_canon.join(".devenv").join("state").to_string_lossy().as_ref())
        );
        assert_eq!(inherited.sidecar.env.get("DEVENV_PROFILE").map(String::as_str), Some(SAMPLE_PROFILE));
        assert_eq!(inherited.sidecar.path_entries, vec![PathBuf::from(format!("{SAMPLE_STORE_A}/bin"))]);

        // Diverging devenv.nix in linked worktree MUST refuse inheritance.
        fs::write(linked_wt.join("devenv.nix"), "{ pkgs, ... }: { languages.rust.enable = true; }\n").unwrap();
        assert_eq!(try_inherit_worktree_devshell(&linked_wt, None, "x86_64-linux").unwrap(), None);
    }

    // ---- #3: Store Path Collection, Live Loopback Pull & GC Root Pinning tests ----

    #[test]
    fn collect_lock_store_paths_extracts_and_deduplicates_across_all_fields() {
        let env = BTreeMap::from([
            ("LD_LIBRARY_PATH".to_string(), format!("{SAMPLE_STORE_C}/lib:{SAMPLE_STORE_A}/lib:/usr/local/lib")),
            (
                "PKG_CONFIG_PATH".to_string(),
                format!("{SAMPLE_STORE_B}/lib/pkgconfig:{SAMPLE_STORE_C}/lib/pkgconfig"),
            ),
            // .drv paths and invalid non-nixbase32 hashes (containing 'e'/'o'/'t'/'u') must be ignored.
            ("NIX_DRV".to_string(), "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-shell.drv".to_string()),
            ("NOT_NIXBASE32".to_string(), "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-invalid-hash".to_string()),
        ]);
        let mut lock = sample_lock("default", "x86_64-linux", None, env);
        lock.sidecar.path_entries.push(PathBuf::from(format!("{SAMPLE_STORE_B}/bin")));

        let paths = collect_lock_store_paths(&lock, "/nix/store");
        assert_eq!(paths, vec![
            SAMPLE_STORE_A.to_string(),
            SAMPLE_STORE_B.to_string(),
            SAMPLE_STORE_C.to_string(),
        ]);
    }

    #[test]
    fn parse_nix_conf_handles_substituters_extra_and_comments() {
        let conf = r#"
            # Comment line
            substituters = https://cache.nixos.org https://custom.example.com
            extra-substituters = https://p2p.example.com # inline comment
            trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=
            extra-trusted-public-keys = custom-1:AAAA
        "#;
        let (subs, keys) = parse_nix_conf_substituters_and_keys(conf);
        assert_eq!(subs, vec![
            "https://cache.nixos.org".to_string(),
            "https://custom.example.com".to_string(),
            "https://p2p.example.com".to_string(),
        ]);
        assert_eq!(keys, vec![
            DEFAULT_NIXOS_TRUSTED_PUBLIC_KEY.to_string(),
            "custom-1:AAAA".to_string(),
        ]);
    }

    #[test]
    fn worktree_inheritance_supports_materialized_devenv_profile_with_hash_check() {
        let tmp = tempdir().unwrap();
        let main_wt = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("linked-wt");
        let gitdir = main_wt.join(".git").join("worktrees").join("wt-profile");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&linked_wt).unwrap();
        fs::write(linked_wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();

        let profile_bin = main_wt.join(".devenv").join("profile").join("bin");
        fs::create_dir_all(&profile_bin).unwrap();
        fs::write(profile_bin.join("tool"), b"#!/bin/sh\n").unwrap();

        for dir in [&main_wt, &linked_wt] {
            fs::write(dir.join("devenv.yaml"), "inputs: {}\n").unwrap();
            fs::write(dir.join("devenv.lock"), "{}\n").unwrap();
            fs::write(dir.join("devenv.nix"), "{ pkgs, ... }: {}\n").unwrap();
        }

        let linked_canon = fs::canonicalize(&linked_wt).unwrap();
        let inherited = try_inherit_worktree_devshell(&linked_wt, None, "x86_64-linux")
            .unwrap()
            .expect("matching devenv profile should inherit");
        assert_eq!(
            inherited.sidecar.env.get("DEVENV_ROOT").map(String::as_str),
            Some(linked_canon.to_string_lossy().as_ref())
        );
        assert!(inherited.sidecar.env.contains_key("DEVENV_PROFILE"));
        assert!(!inherited.sidecar.path_entries.is_empty());

        // Mismatched lockfile in linked worktree must refuse `.devenv/profile` inheritance.
        fs::write(linked_wt.join("devenv.lock"), "{\"changed\":true}\n").unwrap();
        assert_eq!(try_inherit_worktree_devshell(&linked_wt, None, "x86_64-linux").unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ensure_materialized_pulls_missing_path_from_loopback_nix_cache_and_pins_gc_root() {
        let tmp = tempdir().unwrap();
        let store_prefix_dir = tmp.path().join("target-store");
        fs::create_dir_all(&store_prefix_dir).unwrap();
        let store_prefix = store_prefix_dir.to_string_lossy().into_owned();

        // 1. Create a signed path in an upstream store served via crunch_store::nix_cache_server.
        let secret = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        let public = ed25519_dalek::VerifyingKey::from(&secret);
        let signing_key = SigningKey::new("test-devshell-cache-1".to_string(), secret);
        let verifying_key = VerifyingKey::new("test-devshell-cache-1".to_string(), public);

        let server_state = tmp.path().join("server-state");
        let server_output = tmp.path().join("server-output");
        fs::create_dir_all(&server_state).unwrap();
        fs::create_dir_all(&server_output).unwrap();
        let server_store = Arc::new(
            StoreHandle::open(StoreConfig::new(StoreBackend::Snix, server_state, server_output, store_prefix.clone()))
                .await
                .unwrap(),
        );

        let file_contents = b"#!/bin/sh\necho realised-from-loopback\n";
        let mut writer = server_store.blob_service().open_write().await;
        writer.write_all(file_contents).await.unwrap();
        let blob_digest = writer.close().await.unwrap();
        let node = Node::File {
            digest: blob_digest,
            size: file_contents.len() as u64,
            executable: true,
        };
        let (mut nar_reader, nar_writer) = tokio::io::duplex(64 * 1024);
        let node_clone = node.clone();
        let bs = server_store.blob_service();
        let ds = server_store.directory_service();
        let write_task = tokio::spawn(async move { snix_store::nar::write_nar(nar_writer, &node_clone, bs, ds).await });
        let mut nar_buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut nar_reader, &mut nar_buf).await.unwrap();
        write_task.await.unwrap().unwrap();

        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar_buf).into()
        };
        let store_path = StorePath::<String>::from_name_and_digest_fixed("devshell-tool", [7u8; 20]).unwrap();
        let fp = fingerprint_with_store_dir(
            &store_path.as_ref(),
            &nar_sha256,
            nar_buf.len() as u64,
            std::iter::empty(),
            &store_prefix,
        );
        let sig = signing_key.sign(fp.as_bytes()).to_owned();
        let path_info = PathInfo {
            store_path: store_path.clone(),
            node,
            references: Vec::new(),
            nar_sha256,
            nar_size: nar_buf.len() as u64,
            signatures: vec![sig],
            deriver: None,
            ca: None,
        };
        server_store.pathinfo_service().put(path_info).await.unwrap();

        let server_cfg = NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: store_prefix.clone(),
            priority: 20,
            compression: ServeCompression::None,
            signing_key: Some(signing_key),
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: None,
            realisations_dir: None,
        };
        let server_handle = spawn_nix_cache_server(Arc::clone(&server_store), server_cfg).await.unwrap();
        let cache_url = server_handle.base_url();

        // 2. Build a lock referencing both the missing cache path and one already-present path.
        let present_sp = StorePath::<String>::from_name_and_digest_fixed("already-here", [9u8; 20]).unwrap();
        let present_abs = present_sp.to_absolute_path_with_prefix(&store_prefix);
        fs::write(&present_abs, b"existing").unwrap();

        let missing_abs = store_path.to_absolute_path_with_prefix(&store_prefix);
        assert!(!Path::new(&missing_abs).exists());

        let project_dir = tmp.path().join("project");
        fs::create_dir_all(&project_dir).unwrap();
        let gc_root_dir = tmp.path().join("gcroots");

        let lock = FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "default".to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: None,
            drv_path: None,
            store_paths: vec![present_abs.clone(), missing_abs.clone()],
            sidecar: ShellSidecar {
                version: SUPPORTED_SIDECAR_VERSION,
                env: BTreeMap::new(),
                path_entries: Vec::new(),
                hook: None,
            },
        };

        // Fail-closed: empty trusted_public_keys must NOT pull unsigned/unverified paths.
        let untrusted_opts = RealiseOptions {
            store_prefix: store_prefix.clone(),
            substituters: vec![cache_url.clone()],
            trusted_public_keys: Vec::new(),
            gc_root_dir: Some(gc_root_dir.clone()),
            user_store_dir: None,
            offline: false,
            verbose: false,
        };
        let untrusted_report = ensure_devshell_store_paths_materialized(&project_dir, &lock, &untrusted_opts).unwrap();
        assert!(untrusted_report.newly_realised.is_empty(), "empty trusted keys must fail closed");
        assert_eq!(untrusted_report.missing_unresolved, vec![missing_abs.clone()]);
        assert!(!Path::new(&missing_abs).exists());

        let opts = RealiseOptions {
            store_prefix: store_prefix.clone(),
            substituters: vec![cache_url],
            trusted_public_keys: vec![verifying_key.to_string()],
            gc_root_dir: Some(gc_root_dir.clone()),
            user_store_dir: None,
            offline: false,
            verbose: false,
        };

        let report = ensure_devshell_store_paths_materialized(&project_dir, &lock, &opts).unwrap();
        assert_eq!(report.total_store_paths, 2);
        assert_eq!(report.already_present, 1);
        assert_eq!(report.newly_realised, vec![missing_abs.clone()]);
        assert!(report.missing_unresolved.is_empty());
        assert!(!report.used_user_store);
        assert_eq!(report.user_store_dir, None);

        // Verify the missing path is genuinely materialized on disk with exact content.
        assert_eq!(fs::read(&missing_abs).unwrap(), file_contents);

        // Verify GC root manifest & symlinks were pinned cleanly.
        let gc_root = report.gc_root.expect("gc root directory should be returned");
        assert!(gc_root.starts_with(&gc_root_dir));
        let manifest_bytes = fs::read(gc_root.join("manifest.json")).unwrap();
        let manifest: DevShellGcRootManifest = serde_json::from_slice(&manifest_bytes).unwrap();
        assert_eq!(manifest.schema, DEVSHELL_GC_ROOT_SCHEMA);
        assert!(manifest.store_paths.contains(&missing_abs));
        assert!(manifest.store_paths.contains(&present_abs));

        #[cfg(unix)]
        {
            let link_name = Path::new(&missing_abs).file_name().unwrap();
            assert_eq!(fs::read_link(gc_root.join(link_name)).unwrap(), PathBuf::from(&missing_abs));
        }

        server_handle.shutdown().await.unwrap();

        // Second call when both paths are already present needs no network and stays idempotent.
        let offline_opts = RealiseOptions { offline: true, ..opts };
        let report2 = ensure_devshell_store_paths_materialized(&project_dir, &lock, &offline_opts).unwrap();
        assert_eq!(report2.total_store_paths, 2);
        assert_eq!(report2.already_present, 2);
        assert!(report2.newly_realised.is_empty());
        assert!(report2.missing_unresolved.is_empty());
    }

    #[test]
    fn ensure_materialized_offline_records_missing_unresolved_and_pins_present_paths() {
        let tmp = tempdir().unwrap();
        let store_prefix_dir = tmp.path().join("offline-store");
        fs::create_dir_all(&store_prefix_dir).unwrap();
        let store_prefix = store_prefix_dir.to_string_lossy().into_owned();

        let present_sp = StorePath::<String>::from_name_and_digest_fixed("local-pkg", [3u8; 20]).unwrap();
        let missing_sp = StorePath::<String>::from_name_and_digest_fixed("remote-pkg", [4u8; 20]).unwrap();
        let present_abs = present_sp.to_absolute_path_with_prefix(&store_prefix);
        let missing_abs = missing_sp.to_absolute_path_with_prefix(&store_prefix);
        fs::write(&present_abs, b"present").unwrap();

        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let gc_root_dir = tmp.path().join("gcroots");

        let lock = FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "default".to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: None,
            drv_path: None,
            store_paths: vec![present_abs.clone(), missing_abs.clone()],
            sidecar: ShellSidecar {
                version: SUPPORTED_SIDECAR_VERSION,
                env: BTreeMap::new(),
                path_entries: Vec::new(),
                hook: None,
            },
        };

        let opts = RealiseOptions {
            store_prefix,
            substituters: vec!["http://127.0.0.1:1".to_string()],
            trusted_public_keys: Vec::new(),
            gc_root_dir: Some(gc_root_dir),
            user_store_dir: None,
            offline: true,
            verbose: false,
        };

        let report = ensure_devshell_store_paths_materialized(&project_dir, &lock, &opts).unwrap();
        assert_eq!(report.total_store_paths, 2);
        assert_eq!(report.already_present, 1);
        assert!(report.newly_realised.is_empty());
        assert_eq!(report.missing_unresolved, vec![missing_abs]);
        assert!(report.gc_root.is_some());
        assert!(!report.used_user_store);
        assert_eq!(report.user_store_dir, None);
    }

    #[cfg(unix)]
    struct RestoreDirModeGuard {
        dir: PathBuf,
        mode: u32,
    }

    #[cfg(unix)]
    impl Drop for RestoreDirModeGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(self.mode));
        }
    }

    #[cfg(unix)]
    async fn publish_signed_file_to_server_store(
        server_store: &StoreHandle,
        signing_key: &SigningKey<ed25519_dalek::SigningKey>,
        store_prefix: &str,
        name: &str,
        digest_seed: u8,
        contents: &[u8],
        references: Vec<StorePath<String>>,
    ) -> StorePath<String> {
        let mut writer = server_store.blob_service().open_write().await;
        writer.write_all(contents).await.unwrap();
        let blob_digest = writer.close().await.unwrap();
        let node = Node::File {
            digest: blob_digest,
            size: contents.len() as u64,
            executable: true,
        };
        let (mut nar_reader, nar_writer) = tokio::io::duplex(64 * 1024);
        let node_clone = node.clone();
        let bs = server_store.blob_service();
        let ds = server_store.directory_service();
        let write_task = tokio::spawn(async move { snix_store::nar::write_nar(nar_writer, &node_clone, bs, ds).await });
        let mut nar_buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut nar_reader, &mut nar_buf).await.unwrap();
        write_task.await.unwrap().unwrap();

        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar_buf).into()
        };
        let store_path = StorePath::<String>::from_name_and_digest_fixed(name, [digest_seed; 20]).unwrap();
        let mut sorted_refs = references;
        sorted_refs.sort_by_key(ToString::to_string);
        let ref_views: Vec<nix_compat::store_path::StorePathRef<'_>> =
            sorted_refs.iter().map(StorePath::as_ref).collect();
        let fp = fingerprint_with_store_dir(
            &store_path.as_ref(),
            &nar_sha256,
            nar_buf.len() as u64,
            ref_views.iter(),
            store_prefix,
        );
        let sig = signing_key.sign(fp.as_bytes()).to_owned();
        let path_info = PathInfo {
            store_path: store_path.clone(),
            node,
            references: sorted_refs,
            nar_sha256,
            nar_size: nar_buf.len() as u64,
            signatures: vec![sig],
            deriver: None,
            ca: None,
        };
        server_store.pathinfo_service().put(path_info).await.unwrap();
        store_path
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ensure_materialized_delta_pulls_missing_closure_into_user_store_skipping_readonly_base() {
        use std::os::unix::fs::PermissionsExt;

        // Skip if running as root (uid 0 ignores 0o555 read-only directory mode).
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let tmp = tempdir().unwrap();
        let base_store = tmp.path().join("readonly-base-store");
        let user_store = tmp.path().join("user-store");
        fs::create_dir_all(&base_store).unwrap();
        let store_prefix = base_store.to_string_lossy().into_owned();

        let secret = ed25519_dalek::SigningKey::from_bytes(&[77u8; 32]);
        let public = ed25519_dalek::VerifyingKey::from(&secret);
        let signing_key = SigningKey::new("test-delta-cache-1".to_string(), secret);
        let verifying_key = VerifyingKey::new("test-delta-cache-1".to_string(), public);

        let server_state = tmp.path().join("server-state");
        let server_output = tmp.path().join("server-output");
        fs::create_dir_all(&server_state).unwrap();
        fs::create_dir_all(&server_output).unwrap();
        let server_store = Arc::new(
            StoreHandle::open(StoreConfig::new(StoreBackend::Snix, server_state, server_output, store_prefix.clone()))
                .await
                .unwrap(),
        );

        // Closure: root -> mid -> leaf_in_base (where leaf_in_base ALREADY exists in read-only base_store!)
        let leaf_sp = publish_signed_file_to_server_store(
            &server_store,
            &signing_key,
            &store_prefix,
            "base-glibc-2.40",
            11,
            b"base-lib",
            Vec::new(),
        )
        .await;
        let mid_sp = publish_signed_file_to_server_store(
            &server_store,
            &signing_key,
            &store_prefix,
            "missing-libyyjson-0.10",
            12,
            b"mid-lib",
            vec![leaf_sp.clone()],
        )
        .await;
        let root_sp = publish_signed_file_to_server_store(
            &server_store,
            &signing_key,
            &store_prefix,
            "fastfetch-2.72.0",
            13,
            b"#!/bin/sh\necho fastfetch\n",
            vec![mid_sp.clone(), leaf_sp.clone()],
        )
        .await;

        // Pre-populate leaf_in_base in base_store and lock base_store read-only (0o555).
        let leaf_in_base = base_store.join(leaf_sp.to_string());
        fs::write(&leaf_in_base, b"base-lib").unwrap();
        fs::set_permissions(&base_store, fs::Permissions::from_mode(0o555)).unwrap();
        let _restore_guard = RestoreDirModeGuard {
            dir: base_store.clone(),
            mode: 0o755,
        };

        let server_cfg = NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: store_prefix.clone(),
            priority: 20,
            compression: ServeCompression::None,
            signing_key: Some(signing_key),
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: None,
            realisations_dir: None,
        };
        let server_handle = spawn_nix_cache_server(Arc::clone(&server_store), server_cfg).await.unwrap();
        let cache_url = server_handle.base_url();

        let root_abs = root_sp.to_absolute_path_with_prefix(&store_prefix);
        let mid_abs = mid_sp.to_absolute_path_with_prefix(&store_prefix);
        let project_dir = tmp.path().join("project");
        fs::create_dir_all(&project_dir).unwrap();
        let gc_root_dir = tmp.path().join("gcroots");

        let lock = FlakeDevShellLock {
            schema: FLAKE_DEVSHELL_LOCK_SCHEMA.to_string(),
            name: "default".to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: None,
            drv_path: None,
            store_paths: vec![root_abs.clone()],
            sidecar: ShellSidecar {
                version: SUPPORTED_SIDECAR_VERSION,
                env: BTreeMap::new(),
                path_entries: Vec::new(),
                hook: None,
            },
        };

        let opts = RealiseOptions {
            store_prefix: store_prefix.clone(),
            substituters: vec![cache_url],
            trusted_public_keys: vec![verifying_key.to_string()],
            gc_root_dir: Some(gc_root_dir.clone()),
            user_store_dir: Some(user_store.clone()),
            offline: false,
            verbose: false,
        };

        let report = ensure_devshell_store_paths_materialized(&project_dir, &lock, &opts).unwrap();
        assert_eq!(report.total_store_paths, 1);
        assert_eq!(report.already_present, 0);
        assert!(report.used_user_store);
        assert_eq!(report.user_store_dir.as_deref(), Some(user_store.as_path()));
        assert!(report.missing_unresolved.is_empty());
        assert!(report.newly_realised.contains(&root_abs));
        assert!(report.newly_realised.contains(&mid_abs));
        assert_eq!(report.newly_realised.len(), 2);

        // Newly created user_store_dir must have owner-only 0o700 permissions on Unix.
        assert_eq!(fs::metadata(&user_store).unwrap().permissions().mode() & 0o777, 0o700);

        // Delta assertion: root & mid are in user_store; leaf_in_base was SKIPPED and is NOT in user_store!
        assert!(user_store.join(root_sp.to_string()).exists());
        assert!(user_store.join(mid_sp.to_string()).exists());
        assert!(!user_store.join(leaf_sp.to_string()).exists());
        assert_eq!(fs::read(user_store.join(root_sp.to_string())).unwrap(), b"#!/bin/sh\necho fastfetch\n");
        assert_eq!(fs::read(user_store.join(mid_sp.to_string())).unwrap(), b"mid-lib");

        // Verify GC root symlink points to the physical user_store entry.
        let gc_root = report.gc_root.expect("gc root expected");
        assert_eq!(fs::read_link(gc_root.join(root_sp.to_string())).unwrap(), user_store.join(root_sp.to_string()));

        server_handle.shutdown().await.unwrap();

        // Second offline call detects root in user_store_dir and reports used_user_store = true!
        let offline_opts = RealiseOptions { offline: true, ..opts };
        let report2 = ensure_devshell_store_paths_materialized(&project_dir, &lock, &offline_opts).unwrap();
        assert_eq!(report2.already_present, 1);
        assert!(report2.newly_realised.is_empty());
        assert!(report2.missing_unresolved.is_empty());
        assert!(report2.used_user_store);
        assert_eq!(report2.user_store_dir.as_deref(), Some(user_store.as_path()));
    }

    // ---- #2: Content-Addressed DevShell Cache (Local + HTTP PUT/GET) & Remote Eval tests ----

    #[test]
    fn compute_devshell_cas_key_is_deterministic_and_invalidates_on_edit() {
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();

        // Empty directory has no lock/source files -> Ok(None).
        assert_eq!(compute_devshell_cas_key(&project, "default", "x86_64-linux").unwrap(), None);

        fs::write(project.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        fs::write(project.join("flake.lock"), "{\"version\":7}\n").unwrap();

        let key1 = compute_devshell_cas_key(&project, "default", "x86_64-linux")
            .unwrap()
            .expect("key should be computed");
        let key2 = compute_devshell_cas_key(&project, "default", "x86_64-linux")
            .unwrap()
            .expect("key should be deterministic");
        assert_eq!(key1.len(), BLAKE3_HEX_LEN);
        assert_eq!(key1, key2);

        // Different shell name or system changes the key.
        let key_other_name = compute_devshell_cas_key(&project, "ci", "x86_64-linux").unwrap().unwrap();
        let key_other_sys = compute_devshell_cas_key(&project, "default", "aarch64-linux").unwrap().unwrap();
        assert_ne!(key1, key_other_name);
        assert_ne!(key1, key_other_sys);

        // Editing flake.nix invalidates the key.
        fs::write(project.join("flake.nix"), "{ outputs = _: { edited = true; }; }\n").unwrap();
        let key_edited = compute_devshell_cas_key(&project, "default", "x86_64-linux").unwrap().unwrap();
        assert_ne!(key1, key_edited);

        // Hybrid flake.nix + shell.nix: adding and editing shell.nix invalidates the CAS key.
        fs::write(project.join("shell.nix"), "{ pkgs ? import <nixpkgs> {} }: pkgs.mkShell {}\n").unwrap();
        let key_with_shell = compute_devshell_cas_key(&project, "default", "x86_64-linux").unwrap().unwrap();
        assert_ne!(key_edited, key_with_shell);
        fs::write(project.join("shell.nix"), "{ pkgs ? import <nixpkgs> {} }: pkgs.mkShell { name = \"v2\"; }\n")
            .unwrap();
        let key_with_shell_v2 = compute_devshell_cas_key(&project, "default", "x86_64-linux").unwrap().unwrap();
        assert_ne!(key_with_shell, key_with_shell_v2);

        // Pure shell.nix-only repo also produces a deterministic CAS key.
        let shell_only = tmp.path().join("shell-only");
        fs::create_dir_all(&shell_only).unwrap();
        fs::write(shell_only.join("shell.nix"), "{ pkgs ? import <nixpkgs> {} }: pkgs.mkShell {}\n").unwrap();
        assert!(compute_devshell_cas_key(&shell_only, "default", "x86_64-linux").unwrap().is_some());
    }

    struct LoopbackCasServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LoopbackCasServer {
        fn spawn() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_ref = Arc::clone(&stop);
            let store: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));

            let handle = thread::spawn(move || {
                while !stop_ref.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut request_line = String::new();
                            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                                continue;
                            }
                            let mut parts = request_line.split_whitespace();
                            let method = parts.next().unwrap_or("");
                            let path = parts.next().unwrap_or("").to_string();

                            let mut content_length = 0usize;
                            loop {
                                let mut header = String::new();
                                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" || header == "\n"
                                {
                                    break;
                                }
                                if let Some((k, v)) = header.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_length = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }

                            match method {
                                "PUT" => {
                                    let mut body = vec![0u8; content_length];
                                    let _ = reader.read_exact(&mut body);
                                    store.lock().unwrap().insert(path, body);
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                                    );
                                }
                                "GET" => {
                                    if let Some(body) = store.lock().unwrap().get(&path).cloned() {
                                        let hdr = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                            body.len()
                                        );
                                        let _ = stream.write_all(hdr.as_bytes());
                                        let _ = stream.write_all(&body);
                                    } else {
                                        let _ = stream.write_all(
                                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                                        );
                                    }
                                }
                                _ => {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                }
                            }
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("loopback CAS server accept error: {err}"),
                    }
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for LoopbackCasServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Ok(parsed) = Url::parse(&self.base_url)
                && let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default())
            {
                let _ = TcpStream::connect((host, port));
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn devshell_cas_local_and_loopback_http_put_get_roundtrip() {
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let flake_lock = br#"{"nodes":{"root":{}},"version":7}"#;
        fs::write(project.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        fs::write(project.join("flake.lock"), flake_lock).unwrap();

        let server = LoopbackCasServer::spawn();
        let writer_cache_dir = tmp.path().join("cas-writer");
        let reader_cache_dir = tmp.path().join("cas-reader");

        let lock = sample_lock(
            "default",
            "x86_64-linux",
            Some(hash_flake_lock_bytes(flake_lock)),
            BTreeMap::from([("MANTLE_CAS_TEST".to_string(), "hit".to_string())]),
        );

        // Writer stores to local cache + PUTs to loopback HTTP CAS server.
        let writer_opts = DevShellCasOptions {
            local_cache_dir: writer_cache_dir.clone(),
            remote_cache_urls: vec![server.base_url.clone()],
            remote_eval_host: None,
            offline: false,
            verbose: false,
        };
        let written_path = store_devshell_cas(&project, "default", "x86_64-linux", &lock, &writer_opts)
            .unwrap()
            .expect("CAS path should be written");
        assert!(written_path.is_file());

        // Local hit works even when offline.
        let offline_writer_opts = DevShellCasOptions {
            offline: true,
            ..writer_opts
        };
        let local_hit = lookup_devshell_cas(&project, "default", "x86_64-linux", &offline_writer_opts)
            .unwrap()
            .expect("local CAS hit expected");
        assert_eq!(local_hit, lock);

        // Cold reader has an empty local cache -> fetches from loopback HTTP GET and caches locally!
        let reader_opts = DevShellCasOptions {
            local_cache_dir: reader_cache_dir.clone(),
            remote_cache_urls: vec![server.base_url.clone()],
            remote_eval_host: None,
            offline: false,
            verbose: false,
        };
        let remote_hit = lookup_devshell_cas(&project, "default", "x86_64-linux", &reader_opts)
            .unwrap()
            .expect("remote HTTP CAS hit expected");
        assert_eq!(remote_hit, lock);

        // Verify reader populated its local cache atomically so offline lookup now succeeds.
        let reader_offline_opts = DevShellCasOptions {
            offline: true,
            ..reader_opts
        };
        let warmed_hit = lookup_devshell_cas(&project, "default", "x86_64-linux", &reader_offline_opts)
            .unwrap()
            .expect("warmed local CAS hit expected");
        assert_eq!(warmed_hit, lock);
    }

    #[test]
    fn build_remote_eval_command_constructs_safe_argv_for_flake_and_devenv() {
        let tmp = tempdir().unwrap();

        // Flake repository (with spaces and single quote in path to verify quoting!).
        let flake_dir = tmp.path().join("my 'flake' repo");
        fs::create_dir_all(&flake_dir).unwrap();
        fs::write(flake_dir.join("flake.nix"), "{}\n").unwrap();

        let flake_cmd = build_remote_eval_command("builder@10.0.0.5", &flake_dir, "default", "x86_64-linux").unwrap();
        assert_eq!(flake_cmd.program, "ssh");
        assert_eq!(flake_cmd.kind, RemoteEvalKind::Flake);
        assert_eq!(&flake_cmd.args[..6], &[
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=15",
            "--",
            "builder@10.0.0.5",
        ]);
        let remote_script = &flake_cmd.args[6];
        assert!(remote_script.contains("nix --extra-experimental-features 'nix-command flakes' print-dev-env --json"));
        assert!(remote_script.contains("'.#devShells.x86_64-linux.default'"));
        assert!(remote_script.contains("my '\\''flake'\\'' repo"));

        // Devenv repository.
        let devenv_dir = tmp.path().join("devenv-repo");
        fs::create_dir_all(&devenv_dir).unwrap();
        fs::write(devenv_dir.join("devenv.nix"), "{}\n").unwrap();

        let devenv_cmd = build_remote_eval_command("devbox", &devenv_dir, "default", "aarch64-linux").unwrap();
        assert_eq!(devenv_cmd.program, "ssh");
        assert_eq!(devenv_cmd.kind, RemoteEvalKind::Devenv);
        assert!(devenv_cmd.args[6].ends_with("&& devenv print-dev-env"));

        // Host starting with '-' must be rejected to prevent SSH option injection.
        assert!(build_remote_eval_command("-oProxyCommand=evil", &flake_dir, "default", "x86_64-linux").is_err());
    }
}
