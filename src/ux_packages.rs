//! Mantle UX package ergonomics, manifest editing, and visual closure inspection.
//!
//! Covers:
//! - Zero-flag smart defaults ([`should_auto_enable_nix_compat`], [`discover_project_manifest`])
//! - Binary -> nixpkgs attribute auto-resolution for `mantle try` / `x` ([`resolve_try_spec`])
//! - Sub-10ms unified local + indexed package search ([`search_packages`],
//!   [`render_search_results`])
//! - Idempotent `mantle add` / `mantle rm` Nickel manifest editor ([`edit_manifest_packages`])
//! - Visual closure size tree & `nvd`-style closure diff ([`build_closure_tree`],
//!   [`render_closure_tree`], [`diff_closure_paths`], [`render_closure_diff`])

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use bstr::Finder;
use crunch_store::store_prefix::CANONICAL_STORE_PREFIXES;
use crunch_store::store_prefix::CanonicalStorePrefix;
use crunch_store::store_prefix::NIX_STORE_ROOT;
use nix_compat::store_path::StorePathRef;
use parking_lot::RwLock;
use rayon::prelude::*;
use serde::Deserialize;
use serde::Serialize;
use snix_store::pathinfoservice::PathInfoService as _;
use snix_store::pathinfoservice::RedbPathInfoService;
use snix_store::pathinfoservice::RedbPathInfoServiceConfig;

use crate::errors::RunError;
use crate::nix_index_db::NIX_INDEX_SCHEMA;
use crate::nix_index_db::default_nix_index_path;
use crate::nix_index_db::lookup_attr_in_nix_index;
use crate::nix_index_db::lookup_binary_in_nix_index;

const NIX_BASE32_HASH_LEN: usize = 32;
const MAX_STORE_SCAN_ENTRIES: usize = 1_000_000;
const MAX_INDEX_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CLOSURE_NODES: usize = 4_096;
const MAX_WALK_ENTRIES_PER_NODE: usize = 50_000;
const MAX_SCAN_BYTES_PER_FILE: usize = 32 * 1024 * 1024;
const MAX_SCAN_BYTES_PER_NODE: usize = 128 * 1024 * 1024;
const SCAN_CHUNK_BYTES: usize = 256 * 1024;
const SCAN_OVERLAP_BYTES: usize = 512;

const ANSI_RESET: &str = "\x1b[0m";
const ANSI_BOLD: &str = "\x1b[1m";
const ANSI_DIM: &str = "\x1b[2m";
const ANSI_RED: &str = "\x1b[31m";
const ANSI_GREEN: &str = "\x1b[32m";
const ANSI_YELLOW: &str = "\x1b[33m";
const ANSI_CYAN: &str = "\x1b[36m";
const ANSI_MAGENTA: &str = "\x1b[35m";

/// Built-in high-frequency aliases consulted by search when no on-disk index is present.
const BUILTIN_SEARCH_ALIASES: &[(&str, &str)] = &[
    ("ag", "silver-searcher"),
    ("btm", "bottom"),
    ("convert", "imagemagick"),
    ("dig", "dnsutils"),
    ("ffprobe", "ffmpeg"),
    ("gpg", "gnupg"),
    ("http", "httpie"),
    ("hx", "helix"),
    ("node", "nodejs"),
    ("nvim", "neovim"),
    ("rg", "ripgrep"),
    ("rga", "ripgrep-all"),
    ("ssh", "openssh"),
];

// ---------------------------------------------------------------------------
// 1. Zero-flag smart defaults
// ---------------------------------------------------------------------------

/// Return `true` when raw CLI arguments should automatically enable Nix compatibility mode
/// without requiring explicit `--nix-compat` or `--store-prefix` flags.
///
/// Returns `false` if the arguments already specify `--store-prefix` or `--nix-compat`.
/// Otherwise returns `true` when arguments target `nixpkgs#*`, `flake.nix`, `*.drv`,
/// `/nix/store/*`, or invoke the `try`, `x`, or `search` subcommands.
pub fn should_auto_enable_nix_compat(raw_args: &[String]) -> bool {
    if raw_args.is_empty() {
        return false;
    }

    let args = strip_leading_executable(raw_args);
    if args.is_empty() {
        return false;
    }

    if args.iter().any(|arg| {
        arg == "--store-prefix"
            || arg.starts_with("--store-prefix=")
            || arg == "--nix-compat"
            || arg.starts_with("--nix-compat=")
    }) {
        return false;
    }

    for arg in args {
        if is_nix_compat_target_arg(arg) {
            return true;
        }
    }

    if let Some(subcommand) = first_positional_subcommand(args)
        && matches!(subcommand, "try" | "x" | "search")
    {
        return true;
    }

    false
}

/// Discover the project manifest in `cwd`, preferring `mantle.ncl` over `crunch.ncl`.
pub fn discover_project_manifest(cwd: &Path) -> Option<PathBuf> {
    let mantle = cwd.join("mantle.ncl");
    if mantle.is_file() {
        return Some(mantle);
    }
    let crunch = cwd.join("crunch.ncl");
    if crunch.is_file() {
        return Some(crunch);
    }
    None
}

fn strip_leading_executable(raw_args: &[String]) -> &[String] {
    let Some(first) = raw_args.first() else {
        return raw_args;
    };
    let is_mantle_bin = Path::new(first).file_name().and_then(OsStr::to_str).is_some_and(|name| {
        name == "mantle" || name == "crunch" || name.starts_with("mantle-") || name.starts_with("crunch-")
    });
    if is_mantle_bin { &raw_args[1..] } else { raw_args }
}

fn is_nix_compat_target_arg(arg: &str) -> bool {
    if arg.starts_with("nixpkgs#")
        || CanonicalStorePrefix::from_path(arg) == Some(CanonicalStorePrefix::Nix)
        || arg.ends_with(".drv")
    {
        return true;
    }
    let before_fragment = arg.split('#').next().unwrap_or(arg);
    Path::new(before_fragment).file_name() == Some(OsStr::new("flake.nix"))
}

fn first_positional_subcommand(args: &[String]) -> Option<&str> {
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            return None;
        }
        if arg.starts_with('-') {
            if matches!(arg.as_str(), "--color" | "--profile" | "--store" | "--config" | "-C" | "--cwd") {
                skip_next = true;
            }
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

// ---------------------------------------------------------------------------
// 2. Binary -> nixpkgs attr resolution (`mantle try` / `x`)
// ---------------------------------------------------------------------------

/// Resolution result for `mantle try <spec>` / `mantle x <spec>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTryPackage {
    /// Original user input (e.g. `"nixpkgs#rg"` or `"rg"`).
    pub input: String,
    /// Resolved nixpkgs attribute name (e.g. `"ripgrep"`).
    pub attr: String,
    /// Executable binary name when resolved from a binary lookup or verified in `bin/`.
    pub binary: Option<String>,
    /// Local materialized store path when found in one of `store_dirs`.
    pub local_store_path: Option<PathBuf>,
    /// How the spec was resolved (e.g. `"nix-index"`, `"nix-index-exact"`, `"local-store"`,
    /// `"direct"`).
    pub resolution: String,
}

/// Resolve a `mantle try` / `mantle x` specification (such as `"rg"`, `"jq"`, or `"nixpkgs#rg"`)
/// into its nixpkgs attribute, binary name, and optional local materialized store path.
pub fn resolve_try_spec(spec: &str, index_path: Option<&Path>, store_dirs: &[PathBuf]) -> ResolvedTryPackage {
    resolve_try_spec_with_command_hint(spec, None, index_path, store_dirs)
}

/// Like [`resolve_try_spec`], but also accepts an optional executable name from the command being
/// invoked (e.g. `"rg"` in `mantle try ripgrep -- rg --version`) so O(log n) binary index lookup
/// resolves packages whose attribute name differs from their binary name without scanning
/// `/nix/store`.
pub fn resolve_try_spec_with_command_hint(
    spec: &str,
    command_hint: Option<&str>,
    index_path: Option<&Path>,
    store_dirs: &[PathBuf],
) -> ResolvedTryPackage {
    let trimmed = spec.trim();
    let bare = trimmed.strip_prefix("nixpkgs#").unwrap_or(trimmed);
    if bare.is_empty() {
        return ResolvedTryPackage {
            input: spec.to_string(),
            attr: String::new(),
            binary: None,
            local_store_path: None,
            resolution: "direct".to_string(),
        };
    }

    let system = current_nix_system();
    let mut index_matches = lookup_binary_in_nix_index(bare, system, index_path).unwrap_or_default();

    // If `bare` is an attribute name (e.g. `ripgrep`) whose binary differs (`rg`), try the
    // O(log n) binary lookup using `command_hint` first, then an attribute index lookup.
    if index_matches.is_empty()
        && let Some(hint_cmd) = command_hint
            .and_then(|c| Path::new(c).file_name().and_then(OsStr::to_str))
            .filter(|h| !h.is_empty() && *h != bare)
        && let Ok(hint_matches) = lookup_binary_in_nix_index(hint_cmd, system, index_path)
    {
        index_matches = hint_matches.into_iter().filter(|m| m.attr == bare).collect();
    }
    if index_matches.is_empty() {
        index_matches = lookup_attr_in_nix_index(bare, system, index_path).unwrap_or_default();
    }

    if let Some(best) = select_best_index_match(bare, &index_matches, store_dirs) {
        let local_store_path = best
            .store_path
            .as_deref()
            .and_then(|sp| resolve_existing_store_path(sp, store_dirs))
            .or_else(|| find_local_store_path_for_attr(&best.attr, Some(&best.binary), store_dirs));
        let resolution = if best.attr == bare {
            "nix-index-exact".to_string()
        } else {
            "nix-index-alias".to_string()
        };
        return ResolvedTryPackage {
            input: spec.to_string(),
            attr: best.attr.clone(),
            binary: Some(best.binary.clone()),
            local_store_path,
            resolution,
        };
    }

    if let Some((attr, path, found_bin)) = find_local_store_path_for_spec(bare, store_dirs) {
        return ResolvedTryPackage {
            input: spec.to_string(),
            attr,
            binary: found_bin,
            local_store_path: Some(path),
            resolution: "local-store".to_string(),
        };
    }

    ResolvedTryPackage {
        input: spec.to_string(),
        attr: bare.to_string(),
        binary: None,
        local_store_path: None,
        resolution: "direct".to_string(),
    }
}

fn is_non_runtime_store_output(pkg_full: &str) -> bool {
    const NON_RUNTIME_SUFFIXES: &[&str] = &[
        "-dev",
        "-doc",
        "-man",
        "-info",
        "-debug",
        "-devdoc",
        "-lib",
        "-static",
        "-fish-completions",
        "-zsh-completions",
        "-bash-completions",
    ];
    NON_RUNTIME_SUFFIXES.iter().any(|suffix| pkg_full.ends_with(suffix))
}

fn numeric_version_segments(version: &str) -> Vec<u64> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|seg| !seg.is_empty())
        .map(|seg| seg.parse::<u64>().unwrap_or(0))
        .collect()
}

fn store_path_version_key(store_path: &Path) -> (bool, Vec<u64>) {
    let Some(base) = store_path.file_name().and_then(OsStr::to_str) else {
        return (false, Vec::new());
    };
    let Some((_, pkg_full)) = split_store_basename(base) else {
        return (false, Vec::new());
    };
    let runtime = !is_non_runtime_store_output(pkg_full);
    let (_, version) = split_package_name_version(pkg_full);
    (runtime, version.map_or_else(Vec::new, numeric_version_segments))
}

/// Active system or user profile store directory providing `bin_name`, if symlinked into a
/// standard NixOS / Nix user profile (`O(1)` canonicalize of at most 3 paths).
pub(crate) fn active_profile_store_dir_for_binary(bin_name: &str) -> Option<PathBuf> {
    if bin_name.is_empty() || bin_name.contains('/') || bin_name.contains('\0') {
        return None;
    }
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(3);
    if let Ok(user) = std::env::var("USER")
        && !user.is_empty()
        && !user.contains('/')
    {
        candidates.push(PathBuf::from(format!("/etc/profiles/per-user/{user}/bin/{bin_name}")));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        candidates.push(PathBuf::from(home).join(".nix-profile/bin").join(bin_name));
    }
    candidates.push(PathBuf::from("/run/current-system/sw/bin").join(bin_name));

    for link in candidates {
        let Ok(real) = fs::canonicalize(&link) else {
            continue;
        };
        let Some(bin_dir) = real.parent() else {
            continue;
        };
        if bin_dir.file_name() == Some(OsStr::new("bin"))
            && let Some(store_dir) = bin_dir.parent()
            && store_dir.file_name().and_then(OsStr::to_str).is_some_and(|n| split_store_basename(n).is_some())
        {
            return Some(store_dir.to_path_buf());
        }
    }
    None
}

fn select_best_index_match<'a>(
    bare: &str,
    matches: &'a [crate::nix_index_db::NixIndexMatch],
    store_dirs: &[PathBuf],
) -> Option<&'a crate::nix_index_db::NixIndexMatch> {
    let mut active_by_bin: BTreeMap<&str, Option<PathBuf>> = BTreeMap::new();
    for m in matches {
        active_by_bin
            .entry(m.binary.as_str())
            .or_insert_with(|| active_profile_store_dir_for_binary(&m.binary));
    }
    matches.iter().min_by(|a, b| {
        let a_exact = a.attr != bare;
        let b_exact = b.attr != bare;
        let primary = a_exact
            .cmp(&b_exact)
            .then_with(|| a.attr.contains('.').cmp(&b.attr.contains('.')))
            .then_with(|| a.attr.len().cmp(&b.attr.len()))
            .then_with(|| a.attr.cmp(&b.attr));
        if primary != Ordering::Equal {
            return primary;
        }
        let a_resolved = a.store_path.as_deref().and_then(|sp| resolve_existing_store_path(sp, store_dirs));
        let b_resolved = b.store_path.as_deref().and_then(|sp| resolve_existing_store_path(sp, store_dirs));
        let a_exists = a_resolved.as_ref().is_some_and(|p| p.join("bin").is_dir());
        let b_exists = b_resolved.as_ref().is_some_and(|p| p.join("bin").is_dir());
        let (a_runtime, a_ver) = a_resolved
            .as_deref()
            .or_else(|| a.store_path.as_deref().map(Path::new))
            .map_or((false, Vec::new()), store_path_version_key);
        let (b_runtime, b_ver) = b_resolved
            .as_deref()
            .or_else(|| b.store_path.as_deref().map(Path::new))
            .map_or((false, Vec::new()), store_path_version_key);
        let a_active = active_by_bin
            .get(a.binary.as_str())
            .and_then(Option::as_ref)
            .is_some_and(|act| a_resolved.as_ref() == Some(act));
        let b_active = active_by_bin
            .get(b.binary.as_str())
            .and_then(Option::as_ref)
            .is_some_and(|act| b_resolved.as_ref() == Some(act));
        b_exists
            .cmp(&a_exists)
            .then_with(|| b_runtime.cmp(&a_runtime))
            .then_with(|| b_active.cmp(&a_active))
            .then_with(|| b_ver.cmp(&a_ver))
            .then_with(|| a.store_path.cmp(&b.store_path))
    })
}

fn resolve_existing_store_path(store_path: &str, store_dirs: &[PathBuf]) -> Option<PathBuf> {
    let direct = PathBuf::from(store_path);
    if direct.exists() {
        return Some(direct);
    }
    let basename = Path::new(store_path).file_name()?;
    for dir in store_dirs {
        let candidate = dir.join(basename);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

fn find_local_store_path_for_attr(attr: &str, preferred_bin: Option<&str>, store_dirs: &[PathBuf]) -> Option<PathBuf> {
    let attr_tail = attr.rsplit('.').next().unwrap_or(attr);
    let active_dir = preferred_bin.and_then(active_profile_store_dir_for_binary);
    let mut best: Option<((bool, bool, bool, bool, Vec<u64>), PathBuf)> = None;

    for dir in store_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.take(MAX_STORE_SCAN_ENTRIES).flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let Some((_, pkg_full)) = split_store_basename(name_str) else {
                continue;
            };
            let (pkg_name, version) = split_package_name_version(pkg_full);
            if pkg_name != attr && pkg_name != attr_tail {
                continue;
            }
            let path = entry.path();
            let has_preferred = preferred_bin.is_some_and(|bin| path.join("bin").join(bin).exists());
            let has_bin = has_preferred || path.join("bin").is_dir();
            let runtime = !is_non_runtime_store_output(pkg_full);
            let ver = version.map_or_else(Vec::new, numeric_version_segments);
            let is_active = active_dir.as_ref().is_some_and(|act| act == &path);
            let key = (has_preferred, has_bin, runtime, is_active, ver);
            if best.as_ref().is_none_or(|(cur_key, _)| key > *cur_key) {
                best = Some((key, path));
            }
        }
    }

    best.map(|(_, path)| path)
}

fn find_local_store_path_for_spec(bare: &str, store_dirs: &[PathBuf]) -> Option<(String, PathBuf, Option<String>)> {
    if let Some(path) = find_local_store_path_for_attr(bare, Some(bare), store_dirs) {
        let bin = if path.join("bin").join(bare).exists() {
            Some(bare.to_string())
        } else {
            None
        };
        return Some((bare.to_string(), path, bin));
    }

    for dir in store_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.take(MAX_STORE_SCAN_ENTRIES).flatten() {
            let path = entry.path();
            if !path.join("bin").join(bare).exists() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let attr = split_store_basename(name_str)
                .map(|(_, pkg_full)| split_package_name_version(pkg_full).0.to_string())
                .unwrap_or_else(|| bare.to_string());
            return Some((attr, path, Some(bare.to_string())));
        }
    }

    None
}

// ---------------------------------------------------------------------------
// 3. Unified sub-10ms `mantle search`
// ---------------------------------------------------------------------------

/// Materialization status of a search result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageSearchStatus {
    Local,
    Indexed,
}

/// One ranked package hit returned by [`search_packages`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageSearchHit {
    pub attr: String,
    pub binary: Option<String>,
    pub store_path: Option<PathBuf>,
    pub status: PackageSearchStatus,
    pub score: u32,
}

/// Search local store directories and the `nix-index` database for packages matching `query`.
///
/// Ranks exact matches above prefix matches above substring matches, deduplicates by attribute
/// name (upgrading indexed hits to [`PackageSearchStatus::Local`] when materialized locally),
/// and truncates to `limit`.
pub fn search_packages(
    query: &str,
    index_path: Option<&Path>,
    store_dirs: &[PathBuf],
    limit: usize,
) -> Result<Vec<PackageSearchHit>, RunError> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let query_lower = trimmed.to_ascii_lowercase();

    let mut by_attr: BTreeMap<String, PackageSearchHit> = BTreeMap::new();

    // 1. Scan nix-index DB first (fast Horspool byte-jump scan on canonical index avoids scanning ~50k
    //    `/nix/store` directory entries on every search).
    let resolved_index = match index_path {
        Some(path) => Some(path.to_path_buf()),
        None => default_nix_index_path(current_nix_system()),
    };
    let mut had_index = false;
    if let Some(ref path) = resolved_index
        && path.is_file()
    {
        had_index = true;
        scan_index_for_search(path, &query_lower, store_dirs, &mut by_attr)?;
    }

    // 2. Scan local store directories by store-path basename, skipping the giant Nix store `read_dir`
    //    when a populated local nix-index already produced hits.
    for dir in store_dirs {
        if had_index && !by_attr.is_empty() && dir == Path::new(NIX_STORE_ROOT) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.take(MAX_STORE_SCAN_ENTRIES).flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let Some((_, pkg_full)) = split_store_basename(name_str) else {
                continue;
            };
            if pkg_full.ends_with(".drv")
                || pkg_full.ends_with(".lock")
                || pkg_full.ends_with(".chroot")
                || pkg_full.ends_with(".patch")
                || pkg_full.ends_with(".diff")
            {
                continue;
            }
            let (pkg_name, _) = split_package_name_version(pkg_full);
            if pkg_name.is_empty() {
                continue;
            }
            if let Some(base_score) = score_field(pkg_name, &query_lower, true) {
                let path = entry.path();
                let binary = if path.join("bin").join(pkg_name).exists() {
                    Some(pkg_name.to_string())
                } else {
                    None
                };
                let score = compute_hit_score(base_score, pkg_name, PackageSearchStatus::Local);
                upsert_search_hit(&mut by_attr, PackageSearchHit {
                    attr: pkg_name.to_string(),
                    binary,
                    store_path: Some(path),
                    status: PackageSearchStatus::Local,
                    score,
                });
            }
        }
    }

    // 3. Include matching built-in aliases when no index file is available.
    if !had_index {
        for &(binary, attr) in BUILTIN_SEARCH_ALIASES {
            if let Some(base_score) = best_match_score(attr, Some(binary), &query_lower) {
                let score = compute_hit_score(base_score, attr, PackageSearchStatus::Indexed);
                upsert_search_hit(&mut by_attr, PackageSearchHit {
                    attr: attr.to_string(),
                    binary: Some(binary.to_string()),
                    store_path: None,
                    status: PackageSearchStatus::Indexed,
                    score,
                });
            }
        }
    }

    let mut hits: Vec<PackageSearchHit> = by_attr.into_values().collect();
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.status.cmp(&b.status))
            .then_with(|| a.attr.len().cmp(&b.attr.len()))
            .then_with(|| a.attr.cmp(&b.attr))
    });
    hits.truncate(limit);
    Ok(hits)
}

/// Render [`search_packages`] results as aligned columns with a status badge and `mantle try` hint.
pub fn render_search_results(hits: &[PackageSearchHit], query: &str, color: bool) -> String {
    if hits.is_empty() {
        return format!("No packages matched '{query}'.\n");
    }

    let attr_width = hits.iter().map(|h| h.attr.len()).max().unwrap_or(4).max(4);
    let bin_width = hits.iter().map(|h| h.binary.as_deref().map_or(1, |b| b.len() + 4)).max().unwrap_or(1);

    let mut out = String::new();
    for hit in hits {
        let badge = match (hit.status, color) {
            (PackageSearchStatus::Local, true) => format!("{ANSI_GREEN}[local]{ANSI_RESET}"),
            (PackageSearchStatus::Local, false) => "[local]".to_string(),
            (PackageSearchStatus::Indexed, true) => format!("{ANSI_CYAN}[index]{ANSI_RESET}"),
            (PackageSearchStatus::Indexed, false) => "[index]".to_string(),
        };
        let attr_display = if color {
            format!("{ANSI_BOLD}{:<width$}{ANSI_RESET}", hit.attr, width = attr_width)
        } else {
            format!("{:<width$}", hit.attr, width = attr_width)
        };
        let bin_label = match hit.binary.as_deref() {
            Some(bin) => format!("bin:{bin}"),
            None => "-".to_string(),
        };
        let hint = format!("mantle try {}", hit.attr);
        let hint_display = if color {
            format!("{ANSI_DIM}{hint}{ANSI_RESET}")
        } else {
            hint
        };
        let _ = writeln!(out, "{badge}  {attr_display}  {bin_label:<bin_width$}  {hint_display}");
    }
    out
}

fn build_horspool_table_ascii_lower(needle_lower: &[u8]) -> [usize; 256] {
    let nlen = needle_lower.len();
    let mut skip = [nlen; 256];
    if nlen <= 1 {
        return skip;
    }
    for (i, &b) in needle_lower[..nlen - 1].iter().enumerate() {
        let shift = nlen - 1 - i;
        skip[usize::from(b)] = shift;
        if b.is_ascii_lowercase() {
            skip[usize::from(b.to_ascii_uppercase())] = shift;
        }
    }
    skip
}

fn find_ascii_case_insensitive_horspool(haystack: &[u8], needle_lower: &[u8], skip: &[usize; 256]) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return Some(0);
    }
    if haystack.len() < nlen {
        return None;
    }
    let last = nlen - 1;
    let last_ch = needle_lower[last];
    let mut i = 0usize;
    let limit = haystack.len() - nlen;
    while i <= limit {
        let tail = haystack[i + last];
        if tail.to_ascii_lowercase() == last_ch {
            let mut j = last;
            while j > 0 && haystack[i + j - 1].to_ascii_lowercase() == needle_lower[j - 1] {
                j -= 1;
            }
            if j == 0 {
                return Some(i);
            }
        }
        i += skip[usize::from(tail)];
    }
    None
}

fn scan_index_for_search(
    path: &Path,
    query_lower: &str,
    store_dirs: &[PathBuf],
    by_attr: &mut BTreeMap<String, PackageSearchHit>,
) -> Result<(), RunError> {
    if let Ok(midx) = crate::nix_index_midx::MidxIndex::open_or_build(path) {
        for m in midx.search(query_lower, 64) {
            record_indexed_hit(m.binary, m.attr, m.store_path, query_lower, store_dirs, by_attr);
        }
        return Ok(());
    }
    let meta =
        fs::metadata(path).map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", path.display())))?;
    if meta.len() > MAX_INDEX_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "nix-index '{}' exceeds {} bytes",
            path.display(),
            MAX_INDEX_FILE_BYTES
        )));
    }
    let raw_bytes = fs::read(path).map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;

    let schema_prefix = format!("{{\"schema\":\"{NIX_INDEX_SCHEMA}\"");
    if raw_bytes.starts_with(schema_prefix.as_bytes()) {
        let needle = query_lower.as_bytes();
        let skip = build_horspool_table_ascii_lower(needle);
        let first_nl = raw_bytes.iter().position(|&b| b == b'\n').unwrap_or(raw_bytes.len());
        let mut pos = first_nl.saturating_add(1);
        while pos < raw_bytes.len() {
            let Some(rel) = find_ascii_case_insensitive_horspool(&raw_bytes[pos..], needle, &skip) else {
                break;
            };
            let hit_idx = pos + rel;
            let line_start = raw_bytes[..hit_idx].iter().rposition(|&b| b == b'\n').map_or(0, |nl| nl + 1);
            let line_end =
                raw_bytes[hit_idx..].iter().position(|&b| b == b'\n').map_or(raw_bytes.len(), |nl| hit_idx + nl);
            pos = line_end.saturating_add(1);
            let line_bytes = &raw_bytes[line_start..line_end];
            if !line_bytes.starts_with(b"[\"") {
                continue;
            }
            let Ok(line) = std::str::from_utf8(line_bytes) else {
                continue;
            };
            let trimmed = line.strip_suffix(',').unwrap_or(line).trim_end();
            let Ok((binary, attr, store_path)) = serde_json::from_str::<(String, String, Option<String>)>(trimmed)
            else {
                continue;
            };
            record_indexed_hit(binary, attr, store_path, query_lower, store_dirs, by_attr);
        }
        return Ok(());
    }

    let raw = String::from_utf8(raw_bytes)
        .map_err(|err| RunError::Internal(format!("decoding '{}': {err}", path.display())))?;

    // Fallback: non-canonical JSON map or line-delimited `<bin>\t<attr>[\t<store_path>]`.
    if raw.trim_start().starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(entries) = value.get("entries").and_then(|e| e.as_array())
        {
            for item in entries {
                if let Some(arr) = item.as_array()
                    && let (Some(binary), Some(attr)) =
                        (arr.first().and_then(|v| v.as_str()), arr.get(1).and_then(|v| v.as_str()))
                {
                    let sp = arr.get(2).and_then(|v| v.as_str()).map(str::to_string);
                    record_indexed_hit(binary.to_string(), attr.to_string(), sp, query_lower, store_dirs, by_attr);
                }
            }
        }
        return Ok(());
    }

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !contains_ascii_case_insensitive(trimmed.as_bytes(), query_lower.as_bytes()) {
            continue;
        }
        let mut fields = trimmed.split(['\t', ' ']).filter(|f| !f.is_empty());
        let (Some(binary), Some(attr)) = (fields.next(), fields.next()) else {
            continue;
        };
        let sp = fields.next().map(str::to_string);
        record_indexed_hit(binary.to_string(), attr.to_string(), sp, query_lower, store_dirs, by_attr);
    }

    Ok(())
}

fn record_indexed_hit(
    binary: String,
    attr: String,
    store_path: Option<String>,
    query_lower: &str,
    store_dirs: &[PathBuf],
    by_attr: &mut BTreeMap<String, PackageSearchHit>,
) {
    let Some(base_score) = best_match_score(&attr, Some(&binary), query_lower) else {
        return;
    };
    let local_path = store_path.as_deref().and_then(|sp| resolve_existing_store_path(sp, store_dirs));
    let status = if local_path.is_some() {
        PackageSearchStatus::Local
    } else {
        PackageSearchStatus::Indexed
    };
    let score = compute_hit_score(base_score, &attr, status);
    let resolved_path = local_path.or_else(|| store_path.map(PathBuf::from));
    upsert_search_hit(by_attr, PackageSearchHit {
        attr,
        binary: Some(binary),
        store_path: resolved_path,
        status,
        score,
    });
}

fn best_match_score(attr: &str, binary: Option<&str>, query_lower: &str) -> Option<u32> {
    let attr_score = score_field(attr, query_lower, true);
    let bin_score = binary.and_then(|b| score_field(b, query_lower, false));
    match (attr_score, bin_score) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn score_field(candidate: &str, query_lower: &str, is_attr: bool) -> Option<u32> {
    let lower = candidate.to_ascii_lowercase();
    if lower == query_lower {
        Some(if is_attr { 1000 } else { 950 })
    } else if is_attr && lower.rsplit('.').next() == Some(query_lower) {
        Some(850)
    } else if lower.starts_with(query_lower) {
        Some(if is_attr { 700 } else { 650 })
    } else if lower.contains(query_lower) {
        Some(if is_attr { 400 } else { 350 })
    } else {
        None
    }
}

fn compute_hit_score(base: u32, attr: &str, status: PackageSearchStatus) -> u32 {
    let local_bonus = match status {
        PackageSearchStatus::Local => 50,
        PackageSearchStatus::Indexed => 0,
    };
    let toplevel_bonus = if attr.contains('.') { 0 } else { 25 };
    base + local_bonus + toplevel_bonus
}

fn upsert_search_hit(by_attr: &mut BTreeMap<String, PackageSearchHit>, incoming: PackageSearchHit) {
    match by_attr.get_mut(&incoming.attr) {
        Some(existing) => {
            let status_upgraded =
                existing.status != PackageSearchStatus::Local && incoming.status == PackageSearchStatus::Local;
            if status_upgraded {
                existing.status = PackageSearchStatus::Local;
                if incoming.store_path.is_some() {
                    existing.store_path = incoming.store_path.clone();
                }
            }
            if existing.store_path.is_none() && incoming.store_path.is_some() {
                existing.store_path = incoming.store_path.clone();
            }
            if existing.binary.is_none() && incoming.binary.is_some() {
                existing.binary = incoming.binary.clone();
            }
            if incoming.score > existing.score {
                existing.score = incoming.score;
                if incoming.binary.is_some() {
                    existing.binary = incoming.binary;
                }
            } else {
                if incoming.score == existing.score
                    && existing.binary.as_deref().is_some_and(|b| b.starts_with('.'))
                    && incoming.binary.as_deref().is_some_and(|b| !b.starts_with('.'))
                {
                    existing.binary = incoming.binary;
                }
                if status_upgraded {
                    existing.score = existing.score.saturating_add(50);
                }
            }
        }
        None => {
            by_attr.insert(incoming.attr.clone(), incoming);
        }
    }
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .windows(needle_lower.len())
        .any(|w| w.iter().zip(needle_lower).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

// ---------------------------------------------------------------------------
// 4. `mantle add` / `mantle rm` manifest editor
// ---------------------------------------------------------------------------

/// Operation performed by [`edit_manifest_packages`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManifestPkgOp {
    Add,
    Remove,
}

/// Report produced by [`edit_manifest_packages`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEditReport {
    pub manifest_path: PathBuf,
    pub created: bool,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged: Vec<String>,
    pub packages: Vec<String>,
}

/// Add or remove packages in a Nickel manifest (`mantle.ncl` / `crunch.ncl`) cleanly and
/// idempotently while preserving surrounding Nickel code and comments.
pub fn edit_manifest_packages(
    manifest_path: &Path,
    op: ManifestPkgOp,
    packages: &[String],
    create_if_missing: bool,
) -> Result<ManifestEditReport, RunError> {
    let requested = normalize_requested_packages(packages)?;

    if !manifest_path.exists() {
        if op == ManifestPkgOp::Add && create_if_missing {
            let mut final_set: BTreeSet<String> = BTreeSet::new();
            for pkg in &requested {
                final_set.insert(pkg.clone());
            }
            let final_packages: Vec<String> = final_set.into_iter().collect();
            let content = render_new_manifest(&final_packages);
            write_file_atomic(manifest_path, content.as_bytes())?;
            return Ok(ManifestEditReport {
                manifest_path: manifest_path.to_path_buf(),
                created: true,
                added: final_packages.clone(),
                removed: Vec::new(),
                unchanged: Vec::new(),
                packages: final_packages,
            });
        }
        return Err(RunError::Eval(format!("manifest '{}' does not exist", manifest_path.display())));
    }

    let meta = fs::metadata(manifest_path)
        .map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", manifest_path.display())))?;
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(RunError::Eval(format!(
            "manifest '{}' exceeds {} bytes",
            manifest_path.display(),
            MAX_MANIFEST_BYTES
        )));
    }
    let original = fs::read_to_string(manifest_path)
        .map_err(|err| RunError::Internal(format!("reading '{}': {err}", manifest_path.display())))?;

    let Some(span) = find_packages_array_span(&original) else {
        if op == ManifestPkgOp::Remove {
            return Ok(ManifestEditReport {
                manifest_path: manifest_path.to_path_buf(),
                created: false,
                added: Vec::new(),
                removed: Vec::new(),
                unchanged: requested,
                packages: Vec::new(),
            });
        }
        let mut final_set: BTreeSet<String> = BTreeSet::new();
        for pkg in &requested {
            final_set.insert(pkg.clone());
        }
        let final_packages: Vec<String> = final_set.into_iter().collect();
        let updated = insert_devshell_packages_into_record(&original, &final_packages)?;
        write_file_atomic(manifest_path, updated.as_bytes())?;
        return Ok(ManifestEditReport {
            manifest_path: manifest_path.to_path_buf(),
            created: false,
            added: final_packages.clone(),
            removed: Vec::new(),
            unchanged: Vec::new(),
            packages: final_packages,
        });
    };

    let array_slice = &original[span.open_bracket..=span.close_bracket];
    let existing = parse_quoted_strings(array_slice);
    let existing_set: BTreeSet<String> = existing.iter().cloned().collect();

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut unchanged = Vec::new();
    let mut next_set = existing_set.clone();

    match op {
        ManifestPkgOp::Add => {
            for pkg in &requested {
                if next_set.insert(pkg.clone()) {
                    added.push(pkg.clone());
                } else {
                    unchanged.push(pkg.clone());
                }
            }
        }
        ManifestPkgOp::Remove => {
            for pkg in &requested {
                if next_set.remove(pkg) {
                    removed.push(pkg.clone());
                } else {
                    unchanged.push(pkg.clone());
                }
            }
        }
    }

    let final_packages: Vec<String> = next_set.into_iter().collect();
    if !added.is_empty() || !removed.is_empty() {
        let is_multiline = array_slice.contains('\n');
        let line_indent = line_indent_at(&original, span.open_bracket);
        let replacement = format_nickel_string_array(&final_packages, &line_indent, is_multiline);
        let mut updated = String::with_capacity(original.len() + replacement.len());
        updated.push_str(&original[..span.open_bracket]);
        updated.push_str(&replacement);
        updated.push_str(&original[span.close_bracket + 1..]);
        write_file_atomic(manifest_path, updated.as_bytes())?;
    }

    Ok(ManifestEditReport {
        manifest_path: manifest_path.to_path_buf(),
        created: false,
        added,
        removed,
        unchanged,
        packages: final_packages,
    })
}

fn normalize_requested_packages(packages: &[String]) -> Result<Vec<String>, RunError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in packages {
        let trimmed = raw.trim();
        let pkg = trimmed.strip_prefix("nixpkgs#").unwrap_or(trimmed);
        if pkg.is_empty() {
            continue;
        }
        if pkg.contains(['"', '\n', '\r', '\0']) {
            return Err(RunError::Eval(format!("invalid package name '{pkg}' for manifest")));
        }
        if seen.insert(pkg.to_string()) {
            out.push(pkg.to_string());
        }
    }
    Ok(out)
}

fn render_new_manifest(packages: &[String]) -> String {
    let array = format_nickel_string_array(packages, "    ", true);
    format!("{{\n  devShells.default = {{\n    packages = {array},\n  }},\n}}\n")
}

fn insert_devshell_packages_into_record(original: &str, packages: &[String]) -> Result<String, RunError> {
    let Some(close_brace) = original.rfind('}') else {
        return Err(RunError::Eval("manifest does not contain a Nickel record `{ ... }`".to_string()));
    };
    let array = format_nickel_string_array(packages, "  ", true);
    let prefix = original[..close_brace].trim_end();
    let needs_comma = !prefix.is_empty() && !prefix.ends_with('{') && !prefix.ends_with(',');
    let mut out = String::with_capacity(original.len() + array.len() + 64);
    out.push_str(prefix);
    if needs_comma {
        out.push(',');
    }
    out.push('\n');
    let _ = writeln!(out, "  devShells.default.packages = {array},");
    out.push_str(&original[close_brace..]);
    Ok(out)
}

struct ArraySpan {
    open_bracket: usize,
    close_bracket: usize,
}

fn find_packages_array_span(src: &str) -> Option<ArraySpan> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut in_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            in_comment = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if bytes[i..].starts_with(b"packages") {
            let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
            let after_kw = i + b"packages".len();
            let next_ok = after_kw >= bytes.len() || !is_ident_byte(bytes[after_kw]);
            if prev_ok && next_ok {
                let mut j = skip_ws_and_comments(bytes, after_kw);
                if j < bytes.len() && bytes[j] == b'=' {
                    j = skip_ws_and_comments(bytes, j + 1);
                    if j < bytes.len()
                        && bytes[j] == b'['
                        && let Some(close) = find_matching_bracket(bytes, j)
                    {
                        return Some(ArraySpan {
                            open_bracket: j,
                            close_bracket: close,
                        });
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            break;
        }
    }
    i
}

fn find_matching_bracket(bytes: &[u8], open_pos: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_pos;
    let mut in_string = false;
    let mut escaped = false;
    let mut in_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'#' => in_comment = true,
            b'"' => in_string = true,
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_quoted_strings(slice: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = slice.as_bytes();
    let mut i = 0;
    let mut in_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            in_comment = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            let start = i + 1;
            i = start;
            let mut escaped = false;
            while i < bytes.len() {
                if escaped {
                    escaped = false;
                } else if bytes[i] == b'\\' {
                    escaped = true;
                } else if bytes[i] == b'"' {
                    break;
                }
                i += 1;
            }
            if i < bytes.len() {
                out.push(slice[start..i].to_string());
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn line_indent_at(src: &str, byte_offset: usize) -> String {
    let line_start = src[..byte_offset].rfind('\n').map_or(0, |pos| pos + 1);
    src[line_start..byte_offset].chars().take_while(|c| *c == ' ' || *c == '\t').collect()
}

fn format_nickel_string_array(items: &[String], indent: &str, prefer_multiline: bool) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    if !prefer_multiline && items.len() <= 3 {
        let joined = items.iter().map(|item| format!("\"{item}\"")).collect::<Vec<_>>().join(", ");
        return format!("[{joined}]");
    }
    let mut out = String::from("[\n");
    for item in items {
        let _ = writeln!(out, "{indent}  \"{item}\",");
    }
    out.push_str(indent);
    out.push(']');
    out
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating directory '{}': {err}", parent.display())))?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("mantle.ncl");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let mut file = fs::File::create(&tmp_path)
        .map_err(|err| RunError::Internal(format!("creating temp file '{}': {err}", tmp_path.display())))?;
    file.write_all(bytes)
        .map_err(|err| RunError::Internal(format!("writing '{}': {err}", tmp_path.display())))?;
    file.sync_all()
        .map_err(|err| RunError::Internal(format!("syncing '{}': {err}", tmp_path.display())))?;
    drop(file);
    fs::rename(&tmp_path, path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        RunError::Internal(format!("renaming '{}' to '{}': {err}", tmp_path.display(), path.display()))
    })
}

// ---------------------------------------------------------------------------
// 5. Visual Closure Size Tree & `nvd`-style Closure Diff
// ---------------------------------------------------------------------------

/// One store path node in a closure size tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureNode {
    pub store_path: PathBuf,
    pub name: String,
    pub self_bytes: u64,
    pub closure_bytes: u64,
    pub unique_bytes: u64,
    pub shared_bytes: u64,
    pub direct_refs: Vec<PathBuf>,
}

/// Complete closure size analysis and rendered Unicode tree lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureTreeReport {
    pub root: PathBuf,
    pub total_closure_bytes: u64,
    pub total_paths: usize,
    pub nodes: Vec<ClosureNode>,
    pub tree_lines: Vec<String>,
}

/// One package-level difference between two closures (`nvd`-style).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureDiffEntry {
    pub name: String,
    pub old_version: Option<String>,
    pub new_version: Option<String>,
    pub old_bytes: u64,
    pub new_bytes: u64,
    pub delta_bytes: i64,
}

/// Complete `nvd`-style closure diff report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureDiffReport {
    pub before: PathBuf,
    pub after: PathBuf,
    pub added: Vec<ClosureDiffEntry>,
    pub removed: Vec<ClosureDiffEntry>,
    pub changed: Vec<ClosureDiffEntry>,
    pub net_delta_bytes: i64,
    pub before_total_bytes: u64,
    pub after_total_bytes: u64,
}

thread_local! {
    static DIFF_STATE_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

type NodeSizeRefsCache = RwLock<HashMap<PathBuf, (u64, Vec<PathBuf>)>>;

struct PathInfoLookup {
    runtime: tokio::runtime::Runtime,
    service: RedbPathInfoService,
}

impl PathInfoLookup {
    fn open(state_dir: &Path) -> Option<Self> {
        let db_path = state_dir.join("pathinfo.redb");
        if !db_path.is_file() {
            return None;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().ok()?;
        let service = runtime
            .block_on(RedbPathInfoService::new("ux-closure-diff".to_string(), RedbPathInfoServiceConfig {
                path: Some(db_path),
                cache_size: None,
                read_only: true,
            }))
            .ok()?;
        Some(Self { runtime, service })
    }

    fn lookup(&self, node: &Path) -> Option<(u64, Vec<PathBuf>)> {
        let store_dir = node.parent()?;
        let basename = node.file_name()?.to_str()?;
        let store_path = StorePathRef::from_bytes(basename.as_bytes()).ok()?;
        let digest = *store_path.digest();
        let info = self.runtime.block_on(self.service.get(digest)).ok()??;
        if info.store_path.name() != store_path.name() {
            return None;
        }
        let refs = info.references.iter().map(|reference| store_dir.join(reference.to_string())).collect();
        Some((info.nar_size, refs))
    }
}

fn resolve_node_size_and_refs(
    node: &Path,
    matcher: &StorePrefixMatcher,
    pathinfo: Option<&PathInfoLookup>,
) -> Result<(u64, Vec<PathBuf>), RunError> {
    if let Some(lookup) = pathinfo
        && let Some(hit) = lookup.lookup(node)
    {
        return Ok(hit);
    }
    scan_node_size_and_refs(node, matcher)
}

fn collect_closure_nodes(
    root_path: &Path,
    pathinfo: Option<&PathInfoLookup>,
    shared_cache: Option<&NodeSizeRefsCache>,
) -> Result<(PathBuf, HashMap<PathBuf, (u64, Vec<PathBuf>)>), RunError> {
    if fs::symlink_metadata(root_path).is_err() {
        return Err(RunError::Eval(format!("closure root '{}' does not exist", root_path.display())));
    }

    let root = normalize_closure_root(root_path);
    let store_prefixes = detect_store_prefixes(&root);
    let matcher = StorePrefixMatcher::new(&store_prefixes);

    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut frontier: Vec<PathBuf> = Vec::new();
    let mut raw_nodes: HashMap<PathBuf, (u64, Vec<PathBuf>)> = HashMap::new();

    visited.insert(root.clone());
    frontier.push(root.clone());

    while !frontier.is_empty() {
        let batch = std::mem::take(&mut frontier);
        let mut scanned: Vec<(PathBuf, u64, Vec<PathBuf>)> = Vec::with_capacity(batch.len());
        let mut uncached: Vec<PathBuf> = Vec::new();

        if let Some(cache) = shared_cache {
            let guard = cache.read();
            for node in batch {
                if let Some((self_bytes, refs)) = guard.get(&node) {
                    scanned.push((node, *self_bytes, refs.clone()));
                } else {
                    uncached.push(node);
                }
            }
        } else {
            uncached = batch;
        }

        if !uncached.is_empty() {
            let newly_resolved: Vec<(PathBuf, u64, Vec<PathBuf>)> = if uncached.len() == 1 {
                let node = uncached.pop().unwrap_or_default();
                let (self_bytes, refs) = resolve_node_size_and_refs(&node, &matcher, pathinfo)?;
                vec![(node, self_bytes, refs)]
            } else {
                uncached
                    .into_par_iter()
                    .map(|node| {
                        let (self_bytes, refs) = resolve_node_size_and_refs(&node, &matcher, pathinfo)?;
                        Ok((node, self_bytes, refs))
                    })
                    .collect::<Result<Vec<_>, RunError>>()?
            };

            if let Some(cache) = shared_cache {
                let mut guard = cache.write();
                for (node, self_bytes, refs) in &newly_resolved {
                    guard.entry(node.clone()).or_insert_with(|| (*self_bytes, refs.clone()));
                }
            }
            scanned.extend(newly_resolved);
        }

        scanned.sort_by(|a, b| a.0.cmp(&b.0));

        for (current, self_bytes, mut refs) in scanned {
            refs.retain(|r| r != &current);
            refs.sort();
            refs.dedup();
            for ref_path in &refs {
                if visited.len() < MAX_CLOSURE_NODES && visited.insert(ref_path.clone()) {
                    frontier.push(ref_path.clone());
                }
            }
            raw_nodes.insert(current, (self_bytes, refs));
        }
    }

    if visited.len() >= MAX_CLOSURE_NODES {
        for (_, refs) in raw_nodes.values_mut() {
            refs.retain(|r| visited.contains(r));
        }
    }

    Ok((root, raw_nodes))
}

/// Compute exact recursive sizes, transitive store-path references, unique bytes, and shared
/// bytes for `root_path` and its transitive closure.
pub fn build_closure_tree(root_path: &Path, max_depth: usize) -> Result<ClosureTreeReport, RunError> {
    let (root, raw_nodes) = collect_closure_nodes(root_path, None, None)?;

    // Assign compact integer indices so reachability runs over `Vec<bool>` without PathBuf clones.
    let mut ordered_paths: Vec<PathBuf> = raw_nodes.keys().cloned().collect();
    ordered_paths.sort();
    let path_to_idx: HashMap<&Path, usize> = ordered_paths.iter().enumerate().map(|(i, p)| (p.as_path(), i)).collect();
    let node_count = ordered_paths.len();
    let mut sizes: Vec<u64> = Vec::with_capacity(node_count);
    let mut adj: Vec<Vec<usize>> = Vec::with_capacity(node_count);
    for path in &ordered_paths {
        let (sz, refs) = &raw_nodes[path];
        sizes.push(*sz);
        adj.push(refs.iter().filter_map(|r| path_to_idx.get(r.as_path()).copied()).collect());
    }
    let root_idx = path_to_idx.get(root.as_path()).copied().unwrap_or(0);

    let mut nodes_by_path: HashMap<PathBuf, ClosureNode> = HashMap::with_capacity(node_count);
    let total_closure_bytes: u64 = sizes.iter().copied().fold(0u64, u64::saturating_add);
    let mut reachable_buf = vec![false; node_count];
    let mut without_buf = vec![false; node_count];
    let mut dfs_stack: Vec<usize> = Vec::with_capacity(node_count);

    for (idx, path) in ordered_paths.iter().enumerate() {
        collect_reachable_idx(idx, &adj, None, &mut reachable_buf, &mut dfs_stack);
        let mut closure_bytes = 0u64;
        for (i, &is_reach) in reachable_buf.iter().enumerate() {
            if is_reach {
                closure_bytes = closure_bytes.saturating_add(sizes[i]);
            }
        }

        let unique_bytes = if idx == root_idx {
            closure_bytes
        } else {
            collect_reachable_idx(root_idx, &adj, Some(idx), &mut without_buf, &mut dfs_stack);
            let mut uniq = 0u64;
            for i in 0..node_count {
                if reachable_buf[i] && !without_buf[i] {
                    uniq = uniq.saturating_add(sizes[i]);
                }
            }
            uniq
        };
        let shared_bytes = closure_bytes.saturating_sub(unique_bytes);
        let (self_bytes, direct_refs) = &raw_nodes[path];

        nodes_by_path.insert(path.clone(), ClosureNode {
            store_path: path.clone(),
            name: display_store_node_name(path),
            self_bytes: *self_bytes,
            closure_bytes,
            unique_bytes,
            shared_bytes,
            direct_refs: direct_refs.clone(),
        });
    }

    let tree_lines = build_tree_lines(&root, &nodes_by_path, total_closure_bytes, max_depth, false);

    let mut nodes: Vec<ClosureNode> = nodes_by_path.into_values().collect();
    nodes.sort_by(|a, b| {
        let a_is_root = a.store_path == root;
        let b_is_root = b.store_path == root;
        b_is_root
            .cmp(&a_is_root)
            .then_with(|| b.closure_bytes.cmp(&a.closure_bytes))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(ClosureTreeReport {
        root,
        total_closure_bytes,
        total_paths: nodes.len(),
        nodes,
        tree_lines,
    })
}

/// Render a [`ClosureTreeReport`] as a crisp Unicode tree with human-readable sizes and `%`
/// of total closure.
pub fn render_closure_tree(report: &ClosureTreeReport, color: bool) -> String {
    let mut out = String::new();
    let total_str = format_human_bytes(report.total_closure_bytes);
    if color {
        let _ = writeln!(
            out,
            "{ANSI_BOLD}{}{ANSI_RESET}  {ANSI_CYAN}{total_str}{ANSI_RESET}  {ANSI_DIM}({} paths){ANSI_RESET}",
            display_store_node_name(&report.root),
            report.total_paths
        );
    } else {
        let _ = writeln!(out, "{}  {total_str}  ({} paths)", display_store_node_name(&report.root), report.total_paths);
    }

    if !color {
        for line in &report.tree_lines {
            out.push_str(line);
            out.push('\n');
        }
        return out;
    }

    let nodes_by_path: HashMap<PathBuf, ClosureNode> =
        report.nodes.iter().map(|n| (n.store_path.clone(), n.clone())).collect();
    let max_depth = report.tree_lines.len().max(1);
    let colored_lines = build_tree_lines(&report.root, &nodes_by_path, report.total_closure_bytes, max_depth, true);
    for line in colored_lines {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Execute `f` with `state_dir` bound as the read-only `PathInfo` lookup directory
/// for [`diff_closure_paths`].
pub fn with_diff_state_dir<R>(state_dir: &Path, f: impl FnOnce() -> R) -> R {
    struct RestoreGuard(Option<PathBuf>);
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            let prev = self.0.take();
            DIFF_STATE_DIR.with(|slot| *slot.borrow_mut() = prev);
        }
    }
    let prev = DIFF_STATE_DIR.with(|slot| slot.borrow_mut().replace(state_dir.to_path_buf()));
    let _guard = RestoreGuard(prev);
    f()
}

struct ClosurePackageSummary {
    root: PathBuf,
    total_closure_bytes: u64,
    packages: BTreeMap<String, (Option<String>, u64)>,
}

fn collect_closure_package_summary(
    root_path: &Path,
    pathinfo: Option<&PathInfoLookup>,
    shared_cache: &NodeSizeRefsCache,
) -> Result<ClosurePackageSummary, RunError> {
    let (root, raw_nodes) = collect_closure_nodes(root_path, pathinfo, Some(shared_cache))?;
    let total_closure_bytes = raw_nodes.values().map(|(self_bytes, _)| *self_bytes).fold(0u64, u64::saturating_add);
    let packages = aggregate_closure_packages(&raw_nodes);
    Ok(ClosurePackageSummary {
        root,
        total_closure_bytes,
        packages,
    })
}

/// Diff two store paths (or closures) by package name, version, and size (`nvd`-style).
pub fn diff_closure_paths(before: &Path, after: &Path) -> Result<ClosureDiffReport, RunError> {
    let state_dir = DIFF_STATE_DIR.with(|slot| slot.borrow().clone());
    diff_closure_paths_with_state_dir(before, after, state_dir.as_deref())
}

/// Diff two store paths (or closures) by package name, version, and size (`nvd`-style),
/// using Mantle's read-only `PathInfo` database under `state_dir` when available and
/// falling back to disk scanning only for unindexed paths.
pub fn diff_closure_paths_with_state_dir(
    before: &Path,
    after: &Path,
    state_dir: Option<&Path>,
) -> Result<ClosureDiffReport, RunError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        let before = before.to_path_buf();
        let after = after.to_path_buf();
        let state_dir = state_dir.map(Path::to_path_buf);
        return std::thread::scope(|scope| {
            scope
                .spawn(move || diff_closure_paths_inner(&before, &after, state_dir.as_deref()))
                .join()
                .unwrap_or_else(|_| Err(RunError::Internal("closure diff worker thread panicked".to_string())))
        });
    }
    diff_closure_paths_inner(before, after, state_dir)
}

fn diff_closure_paths_inner(
    before: &Path,
    after: &Path,
    state_dir: Option<&Path>,
) -> Result<ClosureDiffReport, RunError> {
    let pathinfo = state_dir.and_then(PathInfoLookup::open);
    let shared_cache: NodeSizeRefsCache = RwLock::new(HashMap::new());

    let (before_res, after_res) = rayon::join(
        || collect_closure_package_summary(before, pathinfo.as_ref(), &shared_cache),
        || collect_closure_package_summary(after, pathinfo.as_ref(), &shared_cache),
    );
    let before_summary = before_res?;
    let after_summary = after_res?;

    let before_pkgs = &before_summary.packages;
    let after_pkgs = &after_summary.packages;

    let all_names: BTreeSet<&String> = before_pkgs.keys().chain(after_pkgs.keys()).collect();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();

    for name in all_names {
        match (before_pkgs.get(name), after_pkgs.get(name)) {
            (None, Some((new_ver, new_bytes))) => {
                added.push(ClosureDiffEntry {
                    name: name.clone(),
                    old_version: None,
                    new_version: new_ver.clone(),
                    old_bytes: 0,
                    new_bytes: *new_bytes,
                    delta_bytes: saturating_i64_delta(0, *new_bytes),
                });
            }
            (Some((old_ver, old_bytes)), None) => {
                removed.push(ClosureDiffEntry {
                    name: name.clone(),
                    old_version: old_ver.clone(),
                    new_version: None,
                    old_bytes: *old_bytes,
                    new_bytes: 0,
                    delta_bytes: saturating_i64_delta(*old_bytes, 0),
                });
            }
            (Some((old_ver, old_bytes)), Some((new_ver, new_bytes))) => {
                if old_ver != new_ver || old_bytes != new_bytes {
                    changed.push(ClosureDiffEntry {
                        name: name.clone(),
                        old_version: old_ver.clone(),
                        new_version: new_ver.clone(),
                        old_bytes: *old_bytes,
                        new_bytes: *new_bytes,
                        delta_bytes: saturating_i64_delta(*old_bytes, *new_bytes),
                    });
                }
            }
            (None, None) => {}
        }
    }

    let net_delta_bytes = saturating_i64_delta(before_summary.total_closure_bytes, after_summary.total_closure_bytes);

    Ok(ClosureDiffReport {
        before: before_summary.root,
        after: after_summary.root,
        added,
        removed,
        changed,
        net_delta_bytes,
        before_total_bytes: before_summary.total_closure_bytes,
        after_total_bytes: after_summary.total_closure_bytes,
    })
}

/// Render a [`ClosureDiffReport`] in `nvd`-style `[A]` / `[R]` / `[U]` / `[D]` format with
/// per-package and net size deltas.
pub fn render_closure_diff(report: &ClosureDiffReport, color: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<<< {} ({})",
        display_store_node_name(&report.before),
        format_human_bytes(report.before_total_bytes)
    );
    let _ = writeln!(
        out,
        ">>> {} ({})",
        display_store_node_name(&report.after),
        format_human_bytes(report.after_total_bytes)
    );

    if report.added.is_empty() && report.removed.is_empty() && report.changed.is_empty() {
        out.push_str("No closure differences.\n");
    } else {
        for entry in &report.added {
            let tag = colorize("[A]", ANSI_GREEN, color);
            let ver = entry.new_version.as_deref().unwrap_or("-");
            let delta = format_signed_bytes(entry.delta_bytes);
            let _ = writeln!(out, "{tag} {}  {ver}  ({delta})", entry.name);
        }
        for entry in &report.removed {
            let tag = colorize("[R]", ANSI_RED, color);
            let ver = entry.old_version.as_deref().unwrap_or("-");
            let delta = format_signed_bytes(entry.delta_bytes);
            let _ = writeln!(out, "{tag} {}  {ver}  ({delta})", entry.name);
        }
        for entry in &report.changed {
            let old_v = entry.old_version.as_deref().unwrap_or("-");
            let new_v = entry.new_version.as_deref().unwrap_or("-");
            let (raw_tag, ansi) = match compare_versions(old_v, new_v) {
                Ordering::Less => ("[U]", ANSI_CYAN),
                Ordering::Greater => ("[D]", ANSI_MAGENTA),
                Ordering::Equal => ("[C]", ANSI_YELLOW),
            };
            let tag = colorize(raw_tag, ansi, color);
            let delta = format_signed_bytes(entry.delta_bytes);
            let _ = writeln!(out, "{tag} {}  {old_v} -> {new_v}  ({delta})", entry.name);
        }
    }

    let net_str = format_signed_bytes(report.net_delta_bytes);
    let net_colored = if report.net_delta_bytes > 0 {
        colorize(&net_str, ANSI_YELLOW, color)
    } else if report.net_delta_bytes < 0 {
        colorize(&net_str, ANSI_GREEN, color)
    } else {
        net_str
    };
    let _ = writeln!(
        out,
        "Net closure size delta: {net_colored} ({} -> {})",
        format_human_bytes(report.before_total_bytes),
        format_human_bytes(report.after_total_bytes)
    );
    out
}

fn normalize_closure_root(root_path: &Path) -> PathBuf {
    if let Ok(meta) = fs::symlink_metadata(root_path)
        && meta.file_type().is_symlink()
        && let Ok(canon) = fs::canonicalize(root_path)
    {
        return canon;
    }
    root_path.to_path_buf()
}

fn detect_store_prefixes(root: &Path) -> Vec<Vec<u8>> {
    let mut prefixes: Vec<Vec<u8>> = CANONICAL_STORE_PREFIXES.iter().map(|prefix| prefix.as_bytes().to_vec()).collect();
    if let Some(parent) = root.parent() {
        let mut custom = parent.to_string_lossy().into_owned();
        if !custom.ends_with('/') {
            custom.push('/');
        }
        let custom_bytes = custom.into_bytes();
        if !prefixes.contains(&custom_bytes)
            && root.file_name().and_then(OsStr::to_str).is_some_and(|n| split_store_basename(n).is_some())
        {
            prefixes.push(custom_bytes);
        }
    }
    prefixes
}

/// Precompiled SIMD matcher for store-path prefixes.
///
/// Prefixes ending with `store/` (e.g. `/nix/store/`, `/mantle/store/`, `.../user-store/`) are
/// matched in a **single** SIMD pass for `b"store/"` followed by a backward prefix check,
/// eliminating redundant multi-pass scans over large ELF binaries.
struct StorePrefixMatcher {
    store_suffix_heads: Vec<Vec<u8>>,
    other_prefixes: Vec<Vec<u8>>,
    min_ref_len: usize,
}

impl StorePrefixMatcher {
    fn new(prefixes: &[Vec<u8>]) -> Self {
        let mut store_suffix_heads = Vec::new();
        let mut other_prefixes = Vec::new();
        let mut min_prefix = usize::MAX;
        for p in prefixes {
            if p.is_empty() {
                continue;
            }
            min_prefix = min_prefix.min(p.len());
            if let Some(head) = p.strip_suffix(b"store/") {
                store_suffix_heads.push(head.to_vec());
            } else {
                other_prefixes.push(p.clone());
            }
        }
        // Sort heads longest-first so shorter prefixes (e.g. `/nix/`) never shadow custom nested
        // prefixes ending in `/nix/store/`.
        store_suffix_heads.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let min_ref_len = if min_prefix == usize::MAX {
            usize::MAX
        } else {
            min_prefix + NIX_BASE32_HASH_LEN + 2
        };
        Self {
            store_suffix_heads,
            other_prefixes,
            min_ref_len,
        }
    }

    fn extract_refs_from_slice(
        &self,
        data: &[u8],
        out: &mut BTreeSet<PathBuf>,
        stat_cache: &mut HashMap<PathBuf, bool>,
    ) {
        if data.len() < self.min_ref_len {
            return;
        }
        if !self.store_suffix_heads.is_empty() {
            let finder = Finder::new(b"store/");
            let mut pos = 0usize;
            while pos < data.len()
                && let Some(rel) = finder.find(&data[pos..])
            {
                let suffix_pos = pos + rel;
                let hash_start = suffix_pos + 6;
                for head in &self.store_suffix_heads {
                    if suffix_pos >= head.len() && &data[suffix_pos - head.len()..suffix_pos] == head.as_slice() {
                        let match_start = suffix_pos - head.len();
                        try_record_store_ref(data, match_start, hash_start, out, stat_cache);
                        break;
                    }
                }
                pos = suffix_pos + 6;
            }
        }
        for prefix in &self.other_prefixes {
            if data.len() < prefix.len() + NIX_BASE32_HASH_LEN + 2 {
                continue;
            }
            let finder = Finder::new(prefix);
            let mut pos = 0usize;
            while pos < data.len()
                && let Some(rel) = finder.find(&data[pos..])
            {
                let match_start = pos + rel;
                let hash_start = match_start + prefix.len();
                try_record_store_ref(data, match_start, hash_start, out, stat_cache);
                pos = match_start + 1;
            }
        }
    }
}

fn try_record_store_ref(
    data: &[u8],
    match_start: usize,
    hash_start: usize,
    out: &mut BTreeSet<PathBuf>,
    stat_cache: &mut HashMap<PathBuf, bool>,
) {
    let hash_end = hash_start + NIX_BASE32_HASH_LEN;
    if hash_end + 1 < data.len()
        && data[hash_end] == b'-'
        && data[hash_start..hash_end].iter().all(|&b| is_nix_base32(b))
    {
        let name_start = hash_end + 1;
        let mut name_end = name_start;
        while name_end < data.len() && name_end - name_start < 211 && is_store_name_byte(data[name_end]) {
            name_end += 1;
        }
        if name_end > name_start
            && let Ok(candidate_str) = std::str::from_utf8(&data[match_start..name_end])
        {
            let candidate = PathBuf::from(candidate_str);
            if !out.contains(&candidate) {
                let exists =
                    *stat_cache.entry(candidate.clone()).or_insert_with(|| fs::symlink_metadata(&candidate).is_ok());
                if exists {
                    out.insert(candidate);
                }
            }
        }
    }
}

fn scan_node_size_and_refs(node_path: &Path, matcher: &StorePrefixMatcher) -> Result<(u64, Vec<PathBuf>), RunError> {
    let mut total_bytes: u64 = 0;
    let mut refs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut stat_cache: HashMap<PathBuf, bool> = HashMap::new();
    let mut stack: Vec<PathBuf> = vec![node_path.to_path_buf()];
    let mut files_to_scan: Vec<(PathBuf, usize)> = Vec::new();
    let mut visited_entries: usize = 0;
    let mut planned_scan_bytes: usize = 0;

    while let Some(current) = stack.pop() {
        if visited_entries >= MAX_WALK_ENTRIES_PER_NODE {
            break;
        }
        visited_entries += 1;

        let Ok(meta) = fs::symlink_metadata(&current) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            total_bytes = total_bytes.saturating_add(meta.len());
            if let Ok(target) = fs::read_link(&current) {
                let target_bytes = target.to_string_lossy();
                matcher.extract_refs_from_slice(target_bytes.as_bytes(), &mut refs, &mut stat_cache);
            }
        } else if ft.is_dir() {
            if let Ok(entries) = fs::read_dir(&current) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        } else if ft.is_file() {
            let file_len = meta.len();
            total_bytes = total_bytes.saturating_add(file_len);
            if file_len >= matcher.min_ref_len as u64 && planned_scan_bytes < MAX_SCAN_BYTES_PER_NODE {
                let remaining = MAX_SCAN_BYTES_PER_NODE - planned_scan_bytes;
                let file_cap = usize::try_from(file_len).unwrap_or(MAX_SCAN_BYTES_PER_FILE);
                let budget = remaining.min(MAX_SCAN_BYTES_PER_FILE).min(file_cap);
                if budget >= matcher.min_ref_len {
                    planned_scan_bytes = planned_scan_bytes.saturating_add(budget);
                    files_to_scan.push((current, budget));
                }
            }
        }
    }

    if files_to_scan.len() <= 1 || planned_scan_bytes <= 512 * 1024 {
        let mut buf = vec![0u8; SCAN_CHUNK_BYTES + SCAN_OVERLAP_BYTES];
        for (path, budget) in &files_to_scan {
            scan_file_for_refs(path, matcher, *budget, &mut buf, &mut refs, &mut stat_cache);
        }
    } else {
        let merged = files_to_scan
            .par_iter()
            .fold(
                || {
                    (
                        vec![0u8; SCAN_CHUNK_BYTES + SCAN_OVERLAP_BYTES],
                        BTreeSet::<PathBuf>::new(),
                        HashMap::<PathBuf, bool>::new(),
                    )
                },
                |(mut buf, mut local_refs, mut local_cache), (path, budget)| {
                    scan_file_for_refs(path, matcher, *budget, &mut buf, &mut local_refs, &mut local_cache);
                    (buf, local_refs, local_cache)
                },
            )
            .map(|(_, local_refs, _)| local_refs)
            .reduce(BTreeSet::new, |mut acc, set| {
                acc.extend(set);
                acc
            });
        refs.extend(merged);
    }

    Ok((total_bytes, refs.into_iter().collect()))
}

fn scan_file_for_refs(
    path: &Path,
    matcher: &StorePrefixMatcher,
    max_bytes: usize,
    buf: &mut [u8],
    out: &mut BTreeSet<PathBuf>,
    stat_cache: &mut HashMap<PathBuf, bool>,
) {
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    let mut carry = 0usize;
    let mut total_read = 0usize;

    while total_read < max_bytes {
        let to_read = SCAN_CHUNK_BYTES.min(max_bytes - total_read);
        let Ok(n) = file.read(&mut buf[carry..carry + to_read]) else {
            break;
        };
        if n == 0 {
            break;
        }
        total_read += n;
        let window_len = carry + n;
        matcher.extract_refs_from_slice(&buf[..window_len], out, stat_cache);

        if window_len > SCAN_OVERLAP_BYTES {
            let keep_start = window_len - SCAN_OVERLAP_BYTES;
            buf.copy_within(keep_start..window_len, 0);
            carry = SCAN_OVERLAP_BYTES;
        } else {
            carry = window_len;
        }
    }
}

fn collect_reachable_idx(
    start: usize,
    adj: &[Vec<usize>],
    forbidden: Option<usize>,
    visited: &mut [bool],
    stack: &mut Vec<usize>,
) {
    visited.fill(false);
    stack.clear();
    if forbidden == Some(start) || start >= adj.len() {
        return;
    }
    visited[start] = true;
    stack.push(start);

    while let Some(curr) = stack.pop() {
        for &next in &adj[curr] {
            if forbidden == Some(next) || visited[next] {
                continue;
            }
            visited[next] = true;
            stack.push(next);
        }
    }
}

fn build_tree_lines(
    root: &Path,
    nodes_by_path: &HashMap<PathBuf, ClosureNode>,
    total_closure_bytes: u64,
    max_depth: usize,
    color: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut expanded: HashSet<PathBuf> = HashSet::new();
    expanded.insert(root.to_path_buf());

    let Some(root_node) = nodes_by_path.get(root) else {
        return lines;
    };

    if max_depth == 0 {
        return lines;
    }

    let tree_ctx = TreeRenderContext {
        nodes_by_path,
        total_closure_bytes,
        max_depth,
        color,
    };
    let children = sorted_children(&root_node.direct_refs, nodes_by_path);
    for (idx, child) in children.iter().enumerate() {
        let is_last = idx + 1 == children.len();
        render_tree_branch(
            child,
            &tree_ctx,
            TreeBranchPosition {
                prefix: "",
                is_last,
                depth: 1,
            },
            &mut expanded,
            &mut lines,
        );
    }
    lines
}

struct TreeRenderContext<'a> {
    nodes_by_path: &'a HashMap<PathBuf, ClosureNode>,
    total_closure_bytes: u64,
    max_depth: usize,
    color: bool,
}

struct TreeBranchPosition<'a> {
    prefix: &'a str,
    is_last: bool,
    depth: usize,
}

fn render_tree_branch(
    path: &Path,
    ctx: &TreeRenderContext<'_>,
    pos: TreeBranchPosition<'_>,
    expanded: &mut HashSet<PathBuf>,
    lines: &mut Vec<String>,
) {
    let TreeRenderContext {
        nodes_by_path,
        total_closure_bytes,
        max_depth,
        color,
    } = *ctx;
    let TreeBranchPosition { prefix, is_last, depth } = pos;
    let Some(node) = nodes_by_path.get(path) else {
        return;
    };
    let connector = if is_last { "└── " } else { "├── " };
    let already_seen = !expanded.insert(path.to_path_buf());
    let pct = if total_closure_bytes == 0 {
        0.0
    } else {
        (node.closure_bytes as f64 / total_closure_bytes as f64) * 100.0
    };
    let size_str = format_human_bytes(node.closure_bytes);
    let self_str = format_human_bytes(node.self_bytes);
    let shared_marker = if already_seen { " (*)" } else { "" };

    let line = if color {
        format!(
            "{prefix}{connector}{ANSI_BOLD}{}{ANSI_RESET}  {ANSI_CYAN}{size_str}{ANSI_RESET} {ANSI_DIM}({pct:4.1}%, self {self_str}){shared_marker}{ANSI_RESET}",
            node.name
        )
    } else {
        format!("{prefix}{connector}{}  {size_str} ({pct:4.1}%, self {self_str}){shared_marker}", node.name)
    };
    lines.push(line);

    if already_seen || depth >= max_depth {
        return;
    }

    let child_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
    let children = sorted_children(&node.direct_refs, nodes_by_path);
    for (idx, child) in children.iter().enumerate() {
        let child_is_last = idx + 1 == children.len();
        render_tree_branch(
            child,
            ctx,
            TreeBranchPosition {
                prefix: &child_prefix,
                is_last: child_is_last,
                depth: depth + 1,
            },
            expanded,
            lines,
        );
    }
}

fn sorted_children(direct_refs: &[PathBuf], nodes_by_path: &HashMap<PathBuf, ClosureNode>) -> Vec<PathBuf> {
    let mut children: Vec<PathBuf> = direct_refs.iter().filter(|p| nodes_by_path.contains_key(*p)).cloned().collect();
    children.sort_by(|a, b| {
        let na = &nodes_by_path[a];
        let nb = &nodes_by_path[b];
        nb.closure_bytes.cmp(&na.closure_bytes).then_with(|| na.name.cmp(&nb.name))
    });
    children
}

fn aggregate_closure_packages(
    raw_nodes: &HashMap<PathBuf, (u64, Vec<PathBuf>)>,
) -> BTreeMap<String, (Option<String>, u64)> {
    let mut grouped: BTreeMap<String, (BTreeSet<String>, u64)> = BTreeMap::new();
    for (store_path, (self_bytes, _)) in raw_nodes {
        let node_name = display_store_node_name(store_path);
        let (pkg_name, version) = split_package_name_version(&node_name);
        let entry = grouped.entry(pkg_name.to_string()).or_insert_with(|| (BTreeSet::new(), 0));
        if let Some(ver) = version {
            entry.0.insert(ver.to_string());
        }
        entry.1 = entry.1.saturating_add(*self_bytes);
    }
    grouped
        .into_iter()
        .map(|(name, (versions, bytes))| {
            let ver = if versions.is_empty() {
                None
            } else {
                Some(versions.into_iter().collect::<Vec<_>>().join(", "))
            };
            (name, (ver, bytes))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Shared formatting & store-path helpers
// ---------------------------------------------------------------------------

fn current_nix_system() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-linux",
        ("aarch64", "linux") => "aarch64-linux",
        ("x86_64", "macos") => "x86_64-darwin",
        ("aarch64", "macos") => "aarch64-darwin",
        _ => "x86_64-linux",
    }
}

fn is_nix_base32(b: u8) -> bool {
    matches!(
        b,
        b'0'..=b'9'
            | b'a'..=b'd'
            | b'f'..=b'n'
            | b'p'..=b's'
            | b'v'..=b'z'
    )
}

fn is_store_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

fn split_store_basename(basename: &str) -> Option<(&str, &str)> {
    let bytes = basename.as_bytes();
    if bytes.len() <= NIX_BASE32_HASH_LEN + 1 || bytes[NIX_BASE32_HASH_LEN] != b'-' {
        return None;
    }
    if !bytes[..NIX_BASE32_HASH_LEN].iter().all(|&b| is_nix_base32(b)) {
        return None;
    }
    Some((&basename[..NIX_BASE32_HASH_LEN], &basename[NIX_BASE32_HASH_LEN + 1..]))
}

fn display_store_node_name(path: &Path) -> String {
    let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
        return path.display().to_string();
    };
    if let Some((_, pkg_name)) = split_store_basename(file_name) {
        return pkg_name.to_string();
    }
    // If path is inside a store path (e.g. /nix/store/<hash>-jq-1.7/bin/jq), show `<pkg>/<rel>`.
    for ancestor in path.ancestors().skip(1) {
        if let Some(anc_name) = ancestor.file_name().and_then(OsStr::to_str)
            && let Some((_, pkg_name)) = split_store_basename(anc_name)
        {
            if let Ok(rel) = path.strip_prefix(ancestor) {
                return format!("{pkg_name}/{}", rel.display());
            }
            return pkg_name.to_string();
        }
    }
    file_name.to_string()
}

fn split_package_name_version(pkg_full: &str) -> (&str, Option<&str>) {
    let bytes = pkg_full.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'-' && bytes[i + 1].is_ascii_digit() {
            return (&pkg_full[..i], Some(&pkg_full[i + 1..]));
        }
    }
    (pkg_full, None)
}

fn compare_versions(a: &str, b: &str) -> Ordering {
    let mut a_parts = a.split(['.', '-', '_']);
    let mut b_parts = b.split(['.', '-', '_']);
    loop {
        match (a_parts.next(), b_parts.next()) {
            (Some(ap), Some(bp)) => {
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    _ => ap.cmp(bp),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

fn saturating_i64_delta(before: u64, after: u64) -> i64 {
    let diff = i128::from(after) - i128::from(before);
    diff.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn format_human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_signed_bytes(delta: i64) -> String {
    if delta == 0 {
        return "0 B".to_string();
    }
    let sign = if delta > 0 { '+' } else { '-' };
    format!("{sign}{}", format_human_bytes(delta.unsigned_abs()))
}

fn colorize(text: &str, ansi: &str, color: bool) -> String {
    if color {
        format!("{ansi}{text}{ANSI_RESET}")
    } else {
        text.to_string()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    fn write_canonical_index(path: &Path, entries: &[(&str, &str, Option<&str>)]) {
        let mut out =
            format!("{{\"schema\":\"{NIX_INDEX_SCHEMA}\",\"system\":\"{}\",\"entries\":[\n", current_nix_system());
        for (idx, (bin, attr, sp)) in entries.iter().enumerate() {
            let line = serde_json::to_string(&(bin, attr, sp)).expect("serialize entry");
            out.push_str(&line);
            if idx + 1 < entries.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("]}\n");
        fs::write(path, out).expect("write index");
    }

    // --- 1. Zero-flag smart defaults ---

    #[test]
    fn auto_enable_nix_compat_detects_targets_and_subcommands() {
        assert!(should_auto_enable_nix_compat(&s(&["mantle", "run", "nixpkgs#jq"])));
        assert!(should_auto_enable_nix_compat(&s(&["mantle", "build", "flake.nix"])));
        assert!(should_auto_enable_nix_compat(&s(&["mantle", "build", "./sub/flake.nix#default"])));
        assert!(should_auto_enable_nix_compat(&s(&["mantle", "build", "/tmp/foo.drv"])));
        assert!(should_auto_enable_nix_compat(&s(&[
            "mantle",
            "tree",
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-jq-1.7"
        ])));
        assert!(should_auto_enable_nix_compat(&s(&["mantle", "try", "rg"])));
        assert!(should_auto_enable_nix_compat(&s(&["x", "jq"])));
        assert!(should_auto_enable_nix_compat(&s(&["mantle", "--json", "search", "ripgrep"])));
    }

    #[test]
    fn auto_enable_nix_compat_respects_explicit_flags_and_native_commands() {
        assert!(!should_auto_enable_nix_compat(&s(&["mantle", "--nix-compat", "try", "rg"])));
        assert!(!should_auto_enable_nix_compat(&s(&["mantle", "--store-prefix", "/tmp/store", "run", "nixpkgs#jq"])));
        assert!(!should_auto_enable_nix_compat(&s(&["mantle", "--store-prefix=/tmp/store", "search", "jq"])));
        assert!(!should_auto_enable_nix_compat(&s(&[
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-mantle-0.1.0/bin/mantle",
            "build",
            "mantle.ncl"
        ])));
        assert!(!should_auto_enable_nix_compat(&s(&["mantle", "build", "crunch.ncl"])));
        assert!(!should_auto_enable_nix_compat(&[]));
    }

    #[test]
    fn discover_project_manifest_prefers_mantle_over_crunch() {
        let dir = TempDir::new().expect("tempdir");
        assert_eq!(discover_project_manifest(dir.path()), None);

        let crunch = dir.path().join("crunch.ncl");
        fs::write(&crunch, "{}\n").expect("write crunch.ncl");
        assert_eq!(discover_project_manifest(dir.path()), Some(crunch));

        let mantle = dir.path().join("mantle.ncl");
        fs::write(&mantle, "{}\n").expect("write mantle.ncl");
        assert_eq!(discover_project_manifest(dir.path()), Some(mantle));
    }

    // --- 2. Binary -> nixpkgs attr resolution ---

    #[test]
    fn resolve_try_spec_resolves_rg_and_jq_with_local_store() {
        let tmp = TempDir::new().expect("tempdir");
        let store_dir = tmp.path().join("store");
        let rg_store = store_dir.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep-14.1.1");
        let jq_store = store_dir.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-jq-1.7.1");
        fs::create_dir_all(rg_store.join("bin")).expect("mkdir rg");
        fs::create_dir_all(jq_store.join("bin")).expect("mkdir jq");
        fs::write(rg_store.join("bin/rg"), b"elf").expect("write rg");
        fs::write(jq_store.join("bin/jq"), b"elf").expect("write jq");

        let idx_path = tmp.path().join("index.json");
        let rg_sp = rg_store.to_string_lossy().into_owned();
        write_canonical_index(&idx_path, &[
            ("jq", "jq", None),
            ("jq", "python3Packages.jq", None),
            ("rg", "ripgrep", Some(rg_sp.as_str())),
            ("rg", "pkgsStatic.ripgrep", None),
        ]);

        let rg = resolve_try_spec("nixpkgs#rg", Some(&idx_path), std::slice::from_ref(&store_dir));
        assert_eq!(rg.input, "nixpkgs#rg");
        assert_eq!(rg.attr, "ripgrep");
        assert_eq!(rg.binary.as_deref(), Some("rg"));
        assert_eq!(rg.local_store_path.as_deref(), Some(rg_store.as_path()));
        assert_eq!(rg.resolution, "nix-index-alias");

        let jq = resolve_try_spec("jq", Some(&idx_path), std::slice::from_ref(&store_dir));
        assert_eq!(jq.attr, "jq");
        assert_eq!(jq.binary.as_deref(), Some("jq"));
        assert_eq!(jq.local_store_path.as_deref(), Some(jq_store.as_path()));
        assert_eq!(jq.resolution, "nix-index-exact");

        let unknown = resolve_try_spec("nixpkgs#nonexistent-tool", Some(&idx_path), &[store_dir]);
        assert_eq!(unknown.attr, "nonexistent-tool");
        assert_eq!(unknown.binary, None);
        assert_eq!(unknown.local_store_path, None);
        assert_eq!(unknown.resolution, "direct");
    }

    // --- 3. Unified sub-10ms search ---

    #[test]
    fn search_packages_ranks_exact_prefix_substring_and_deduplicates() {
        let tmp = TempDir::new().expect("tempdir");
        let store_dir = tmp.path().join("store");
        let rip_store = store_dir.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep-14.1.1");
        fs::create_dir_all(rip_store.join("bin")).expect("mkdir");
        fs::write(rip_store.join("bin/rg"), b"elf").expect("write");

        let idx_path = tmp.path().join("index.json");
        write_canonical_index(&idx_path, &[
            ("grep-rip", "my-ripgrep-wrapper", None),
            ("rg", "ripgrep", None),
            ("rga", "ripgrep-all", None),
        ]);

        let hits = search_packages("ripgrep", Some(&idx_path), &[store_dir], 10).expect("search");
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].attr, "ripgrep");
        assert_eq!(hits[0].status, PackageSearchStatus::Local);
        assert_eq!(hits[0].binary.as_deref(), Some("rg"));
        assert_eq!(hits[1].attr, "ripgrep-all");
        assert_eq!(hits[1].status, PackageSearchStatus::Indexed);
        assert_eq!(hits[2].attr, "my-ripgrep-wrapper");
        assert!(hits[0].score > hits[1].score);
        assert!(hits[1].score > hits[2].score);

        let limited = search_packages("ripgrep", Some(&idx_path), &[], 2).expect("limited");
        assert_eq!(limited.len(), 2);

        let rendered = render_search_results(&hits, "ripgrep", false);
        assert!(rendered.contains("[local]"));
        assert!(rendered.contains("[index]"));
        assert!(rendered.contains("mantle try ripgrep"));
    }

    #[test]
    fn search_packages_ranks_exact_final_dotted_segment_above_hyphen_prefix_and_skips_non_dir_store_files() {
        let tmp = TempDir::new().expect("tempdir");
        let user_store = tmp.path().join("user-store");
        fs::create_dir_all(&user_store).expect("mkdir user-store");

        // Regular files inside user-store (e.g. materialized patches/hooks) must NOT leak as packages.
        fs::write(user_store.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-fix-java-home-jdk21.patch"), b"diff\n")
            .expect("write jdk patch");
        fs::write(user_store.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-pytest-9.2-compat.patch"), b"diff\n")
            .expect("write pytest patch");
        fs::write(user_store.join("cccccccccccccccccccccccccccccccc-erlang-setup-hook.sh"), b"#!/bin/sh\n")
            .expect("write erlang hook");

        // Real local package directory must still be recognized.
        let openjdk_dir = user_store.join("dddddddddddddddddddddddddddddddd-openjdk-21.0.12");
        fs::create_dir_all(openjdk_dir.join("bin")).expect("mkdir openjdk bin");
        fs::write(openjdk_dir.join("bin/java"), b"elf").expect("write java");

        let idx_path = tmp.path().join("index.json");
        write_canonical_index(&idx_path, &[
            (".ct_run-wrapped", "beam28Packages.erlang", None),
            ("erl", "beam28Packages.erlang", None),
            ("elp", "erlang-language-platform", None),
            ("elvis", "beam28Packages.elvis-erlang", None),
            ("java", "openjdk", Some(openjdk_dir.to_str().expect("utf8"))),
            ("pytest", "python3Packages.pytest", None),
            ("pytest-cov", "pytest-cov", None),
            ("jq", "jq", None),
            ("jq", "python3Packages.jq", None),
        ]);

        // 1. Exact final dotted segment (`beam28Packages.erlang`, 850) strictly beats hyphenated prefix
        //    (`erlang-language-platform`, 725) and prefers visible `erl` binary over `.ct_run-wrapped`.
        let erlang_hits =
            search_packages("erlang", Some(&idx_path), std::slice::from_ref(&user_store), 10).expect("search erlang");
        assert_eq!(erlang_hits.len(), 3, "unexpected hits: {erlang_hits:?}");
        assert_eq!(erlang_hits[0].attr, "beam28Packages.erlang");
        assert_eq!(erlang_hits[0].binary.as_deref(), Some("erl"));
        assert_eq!(erlang_hits[0].score, 850);
        assert_eq!(erlang_hits[1].attr, "erlang-language-platform");
        assert_eq!(erlang_hits[1].score, 725);
        assert_eq!(erlang_hits[2].attr, "beam28Packages.elvis-erlang");
        assert_eq!(erlang_hits[2].score, 400);

        // 2. Patch files in user-store never leak into `jdk` or `pytest` searches.
        let jdk_hits =
            search_packages("jdk", Some(&idx_path), std::slice::from_ref(&user_store), 10).expect("search jdk");
        assert_eq!(jdk_hits.len(), 1, "patch files must not appear: {jdk_hits:?}");
        assert_eq!(jdk_hits[0].attr, "openjdk");
        assert_eq!(jdk_hits[0].status, PackageSearchStatus::Local);

        let pytest_hits =
            search_packages("pytest", Some(&idx_path), std::slice::from_ref(&user_store), 10).expect("search pytest");
        assert!(pytest_hits.iter().all(|h| !h.attr.contains("patch")), "{pytest_hits:?}");
        assert_eq!(pytest_hits[0].attr, "python3Packages.pytest");

        // 3. Exact top-level attr (`jq`, 1025) still beats exact final dotted segment
        //    (`python3Packages.jq`, 950).
        let jq_hits = search_packages("jq", Some(&idx_path), &[], 10).expect("search jq");
        assert_eq!(jq_hits[0].attr, "jq");
        assert_eq!(jq_hits[1].attr, "python3Packages.jq");
        assert!(jq_hits[0].score > jq_hits[1].score);
    }

    // --- 4. Manifest add / rm ---

    #[test]
    fn edit_manifest_packages_creates_adds_removes_idempotently_and_preserves_comments() {
        let tmp = TempDir::new().expect("tempdir");
        let manifest = tmp.path().join("mantle.ncl");

        // Create when missing.
        let r1 = edit_manifest_packages(&manifest, ManifestPkgOp::Add, &s(&["ripgrep", "jq"]), true)
            .expect("create manifest");
        assert!(r1.created);
        assert_eq!(r1.added, s(&["jq", "ripgrep"]));
        assert_eq!(r1.packages, s(&["jq", "ripgrep"]));

        // Add again -> idempotent.
        let r2 =
            edit_manifest_packages(&manifest, ManifestPkgOp::Add, &s(&["nixpkgs#jq", "fd"]), false).expect("add fd");
        assert!(!r2.created);
        assert_eq!(r2.added, s(&["fd"]));
        assert_eq!(r2.unchanged, s(&["jq"]));
        assert_eq!(r2.packages, s(&["fd", "jq", "ripgrep"]));

        // Preserve surrounding Nickel comments and fields.
        let custom = tmp.path().join("custom.ncl");
        let custom_src = concat!(
            "# Project header comment\n",
            "{\n",
            "  name = \"demo\",\n",
            "  devShells.default = {\n",
            "    env.RUST_LOG = \"info\",\n",
            "    packages = [\n",
            "      \"jq\",\n",
            "      \"ripgrep\",\n",
            "    ],\n",
            "  },\n",
            "}\n",
        );
        fs::write(&custom, custom_src).expect("write custom");

        let r3 = edit_manifest_packages(&custom, ManifestPkgOp::Remove, &s(&["jq", "missing-pkg"]), false)
            .expect("remove jq");
        assert_eq!(r3.removed, s(&["jq"]));
        assert_eq!(r3.unchanged, s(&["missing-pkg"]));
        assert_eq!(r3.packages, s(&["ripgrep"]));

        let after = fs::read_to_string(&custom).expect("read custom");
        assert!(after.contains("# Project header comment"));
        assert!(after.contains("env.RUST_LOG = \"info\""));
        assert!(after.contains("\"ripgrep\""));
        assert!(!after.contains("\"jq\""));
    }

    // --- 5. Closure size tree & nvd-style diff ---

    #[test]
    fn synthetic_closure_tree_and_nvd_diff() {
        let tmp = TempDir::new().expect("tempdir");
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).expect("mkdir store");

        // Shared leaf library: glibc-2.39 (1000 bytes) and glibc-2.40 (1200 bytes)
        let glibc_old = store.join("00000000000000000000000000000001-glibc-2.39");
        let glibc_new = store.join("00000000000000000000000000000002-glibc-2.40");
        let liba = store.join("00000000000000000000000000000003-liba-1.0");
        let libb = store.join("00000000000000000000000000000004-libb-2.0");
        let libc_extra = store.join("00000000000000000000000000000005-extra-0.5");
        let app_v1 = store.join("00000000000000000000000000000006-myapp-1.0");
        let app_v2 = store.join("00000000000000000000000000000007-myapp-2.0");

        for p in [&glibc_old, &glibc_new, &liba, &libb, &libc_extra, &app_v1, &app_v2] {
            fs::create_dir_all(p).expect("mkdir node");
        }

        fs::write(glibc_old.join("libc.so"), vec![b'x'; 1000]).expect("write");
        fs::write(glibc_new.join("libc.so"), vec![b'y'; 1200]).expect("write");
        fs::write(liba.join("liba.so"), format!("ref:{}\n", glibc_old.display())).expect("write");
        fs::write(libb.join("libb.so"), format!("ref:{}\n{}", glibc_old.display(), "z".repeat(400))).expect("write");
        fs::write(libc_extra.join("extra.so"), vec![b'e'; 500]).expect("write");

        // app_v1 -> liba + libb (both reference glibc_old, so glibc_old is shared!)
        fs::write(app_v1.join("bin"), format!("{}\n{}\n", liba.display(), libb.display())).expect("write");
        // app_v2 -> glibc_new + extra (liba & libb removed, extra added, glibc upgraded)
        fs::write(app_v2.join("bin"), format!("{}\n{}\n", glibc_new.display(), libc_extra.display())).expect("write");

        let tree = build_closure_tree(&app_v1, 8).expect("build tree");
        assert_eq!(tree.total_paths, 4);
        let liba_node = tree.nodes.iter().find(|n| n.store_path == liba).expect("liba node");
        assert_eq!(liba_node.unique_bytes, liba_node.self_bytes);
        assert_eq!(liba_node.shared_bytes, 1000);
        assert_eq!(liba_node.closure_bytes, liba_node.self_bytes + 1000);

        let rendered_tree = render_closure_tree(&tree, false);
        assert!(rendered_tree.contains("myapp-1.0"));
        assert!(rendered_tree.contains("├── ") || rendered_tree.contains("└── "));
        assert!(rendered_tree.contains("glibc-2.39"));

        let diff = diff_closure_paths(&app_v1, &app_v2).expect("diff");
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].name, "extra");
        assert_eq!(diff.removed.len(), 2);
        assert!(diff.changed.iter().any(|c| c.name == "glibc"
            && c.old_version.as_deref() == Some("2.39")
            && c.new_version.as_deref() == Some("2.40")));

        let rendered_diff = render_closure_diff(&diff, false);
        assert!(rendered_diff.contains("[A] extra"));
        assert!(rendered_diff.contains("[R] liba"));
        assert!(rendered_diff.contains("[U] glibc  2.39 -> 2.40"));
        assert!(rendered_diff.contains("Net closure size delta:"));
    }

    #[test]
    fn real_nix_store_jq_closure_tree_if_present() {
        let Ok(entries) = fs::read_dir("/nix/store") else {
            return;
        };
        let jq_bin = entries
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name().and_then(OsStr::to_str).is_some_and(|n| n.contains("-jq-") && !n.ends_with(".drv"))
                    && p.join("bin/jq").is_file()
            })
            .map(|p| p.join("bin/jq"));

        let Some(jq_bin) = jq_bin else {
            return;
        };

        let report = build_closure_tree(&jq_bin, 4).expect("jq closure tree");
        assert!(report.total_paths >= 1);
        assert!(report.total_closure_bytes > 0);
        let rendered = render_closure_tree(&report, false);
        assert!(rendered.contains("jq"));
    }

    #[test]
    fn mantle_store_prefix_is_first_class_in_compat_and_prefix_detection() {
        assert!(!should_auto_enable_nix_compat(&s(&[
            "mantle",
            "tree",
            "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-jq-1.7",
        ])));
        let prefixes = detect_store_prefixes(Path::new("/opt/custom/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-app-1.0"));
        assert_eq!(prefixes[0], b"/mantle/store/");
        assert_eq!(prefixes[1], b"/nix/store/");
        assert_eq!(prefixes[2], b"/opt/custom/");
    }

    fn insert_test_pathinfo(
        service: &RedbPathInfoService,
        runtime: &tokio::runtime::Runtime,
        path: &Path,
        references: &[&Path],
        nar_size: u64,
    ) {
        let basename = path.file_name().and_then(OsStr::to_str).expect("store basename");
        let store_path =
            nix_compat::store_path::StorePath::<String>::from_bytes(basename.as_bytes()).expect("valid nix store path");
        let ref_paths = references
            .iter()
            .map(|r| {
                let name = r.file_name().and_then(OsStr::to_str).expect("ref basename");
                nix_compat::store_path::StorePath::<String>::from_bytes(name.as_bytes()).expect("valid ref store path")
            })
            .collect();
        let info = snix_store::path_info::PathInfo {
            store_path,
            node: snix_castore::Node::Symlink {
                target: snix_castore::SymlinkTarget::try_from("target").expect("valid target"),
            },
            references: ref_paths,
            nar_size,
            nar_sha256: [1u8; 32],
            signatures: Vec::new(),
            deriver: None,
            ca: None,
        };
        runtime.block_on(service.put(info)).expect("put pathinfo");
    }

    #[test]
    fn diff_closure_paths_matches_with_and_without_pathinfo_db() {
        let tmp = TempDir::new().expect("tempdir");
        let store = tmp.path().join("store");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&store).expect("mkdir store");
        fs::create_dir_all(&state_dir).expect("mkdir state");

        let common = store.join("0000000000000000000000000000000a-common-1.0");
        let glibc_old = store.join("00000000000000000000000000000001-glibc-2.39");
        let glibc_new = store.join("00000000000000000000000000000002-glibc-2.40");
        let liba = store.join("00000000000000000000000000000003-liba-1.0");
        let extra = store.join("00000000000000000000000000000005-extra-0.5");
        let app_v1 = store.join("00000000000000000000000000000006-myapp-1.0");
        let app_v2 = store.join("00000000000000000000000000000007-myapp-2.0");

        for p in [&common, &glibc_old, &glibc_new, &liba, &extra, &app_v1, &app_v2] {
            fs::create_dir_all(p).expect("mkdir node");
        }

        let common_bytes = vec![b'c'; 800];
        let glibc_old_bytes = vec![b'x'; 1000];
        let glibc_new_bytes = vec![b'y'; 1250];
        let liba_body = format!("ref:{}\n", glibc_old.display());
        let extra_bytes = vec![b'e'; 500];
        let app_v1_body = format!("{}\n{}\n", liba.display(), common.display());
        let app_v2_body = format!("{}\n{}\n{}\n", glibc_new.display(), extra.display(), common.display());

        fs::write(common.join("libcommon.so"), &common_bytes).expect("write common");
        fs::write(glibc_old.join("libc.so"), &glibc_old_bytes).expect("write glibc_old");
        fs::write(glibc_new.join("libc.so"), &glibc_new_bytes).expect("write glibc_new");
        fs::write(liba.join("liba.so"), &liba_body).expect("write liba");
        fs::write(extra.join("extra.so"), &extra_bytes).expect("write extra");
        fs::write(app_v1.join("bin"), &app_v1_body).expect("write app_v1");
        fs::write(app_v2.join("bin"), &app_v2_body).expect("write app_v2");

        // Populate Mantle's PathInfo DB for everything EXCEPT `app_v2` (so we also
        // verify hybrid DB-hit + disk-fallback for unindexed newly built roots).
        {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
            let svc = rt
                .block_on(RedbPathInfoService::new("test-diff-writer".to_string(), RedbPathInfoServiceConfig {
                    path: Some(state_dir.join("pathinfo.redb")),
                    cache_size: None,
                    read_only: false,
                }))
                .expect("open writable redb");
            insert_test_pathinfo(&svc, &rt, &common, &[], common_bytes.len() as u64);
            insert_test_pathinfo(&svc, &rt, &glibc_old, &[], glibc_old_bytes.len() as u64);
            insert_test_pathinfo(&svc, &rt, &glibc_new, &[], glibc_new_bytes.len() as u64);
            insert_test_pathinfo(&svc, &rt, &liba, &[&glibc_old], liba_body.len() as u64);
            insert_test_pathinfo(&svc, &rt, &extra, &[], extra_bytes.len() as u64);
            insert_test_pathinfo(&svc, &rt, &app_v1, &[&liba, &common], app_v1_body.len() as u64);
        }

        let diff_without_db = diff_closure_paths_with_state_dir(&app_v1, &app_v2, None).expect("diff without db");
        let diff_with_db = diff_closure_paths_with_state_dir(&app_v1, &app_v2, Some(&state_dir)).expect("diff with db");
        let diff_via_scope =
            with_diff_state_dir(&state_dir, || diff_closure_paths(&app_v1, &app_v2)).expect("diff via scope");

        assert_eq!(diff_with_db, diff_without_db);
        assert_eq!(diff_via_scope, diff_without_db);
        assert_eq!(diff_with_db.added.len(), 1);
        assert_eq!(diff_with_db.added[0].name, "extra");
        assert_eq!(diff_with_db.added[0].delta_bytes, 500);
        assert_eq!(diff_with_db.removed.len(), 1);
        assert_eq!(diff_with_db.removed[0].name, "liba");
        assert!(diff_with_db.changed.iter().any(|c| c.name == "glibc"
            && c.old_version.as_deref() == Some("2.39")
            && c.new_version.as_deref() == Some("2.40")
            && c.delta_bytes == 250));
        assert!(!diff_with_db.changed.iter().any(|c| c.name == "common"));

        // Verify PathInfo DB is actively consulted (avoiding disk scans) by registering
        // a closure whose roots are empty directories on disk while PathInfo supplies
        // both references and `nar_size`.
        let db_only_leaf = store.join("0000000000000000000000000000000b-dbonly-1.0");
        let db_only_root_a = store.join("0000000000000000000000000000000c-rootdb-1.0");
        let db_only_root_b = store.join("0000000000000000000000000000000d-rootdb-2.0");
        for p in [&db_only_leaf, &db_only_root_a, &db_only_root_b] {
            fs::create_dir_all(p).expect("mkdir empty db-only node");
        }
        {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
            let svc = rt
                .block_on(RedbPathInfoService::new("test-diff-writer-2".to_string(), RedbPathInfoServiceConfig {
                    path: Some(state_dir.join("pathinfo.redb")),
                    cache_size: None,
                    read_only: false,
                }))
                .expect("reopen writable redb");
            insert_test_pathinfo(&svc, &rt, &db_only_leaf, &[], 4096);
            insert_test_pathinfo(&svc, &rt, &db_only_root_a, &[], 1024);
            insert_test_pathinfo(&svc, &rt, &db_only_root_b, &[&db_only_leaf], 2048);
        }

        let db_only_diff = diff_closure_paths_with_state_dir(&db_only_root_a, &db_only_root_b, Some(&state_dir))
            .expect("db-only diff");
        assert_eq!(db_only_diff.before_total_bytes, 1024);
        assert_eq!(db_only_diff.after_total_bytes, 2048 + 4096);
        assert_eq!(db_only_diff.net_delta_bytes, 5120);
        assert_eq!(db_only_diff.added.len(), 1);
        assert_eq!(db_only_diff.added[0].name, "dbonly");
        assert_eq!(db_only_diff.added[0].new_bytes, 4096);
    }
}
