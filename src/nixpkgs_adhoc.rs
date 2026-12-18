//! Zero-Nix ad-hoc package resolution for `mantle shell -p <pkgs>` and
//! `mantle run nixpkgs#<pkg>`.
//!
//! Resolves nixpkgs-style package specs without invoking `nix`:
//! 1. **Tier 1 (Structured Index JSON)**: queries configured JSON package indexes
//!    (including simple `{ "packages": { "<attr>": { "store_path", "main_program" } } }`
//!    and OnixOS host package catalogs `onixos-host-package-index-v1`).
//! 2. **Tier 2 (Live Store Scan)**: scans `/nix/store` (or `/mantle/store`) for
//!    `<32-char-nixbase32>-<attr>` / `<32-char-nixbase32>-<attr>-<version>` entries
//!    containing a `bin/` directory, preferring exact `<attr>-<semver>` matches and
//!    skipping `-doc`/`-man`/`-dev` outputs unless explicitly requested.
//! 3. **Tier 3 (Index-to-Substituter Materialisation)**: when Tier 1 resolves a
//!    store path not yet on disk and `!opts.offline`, surfaces `missing_store_paths`
//!    and supports realising closures via `crunch_store` substituters.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crunch_shell::ShellSidecar;
use crunch_store::CacheAuthConfig;
use crunch_store::HttpClosureLimits;
use crunch_store::MultiCachePullOptions;
use crunch_store::StoreHandle;
use crunch_store::import_multi_cache_closures;
use nix_compat::store_path::StorePath;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

const NIX_STORE_PREFIX: &str = "/nix/store/";
const NIX_BASE32_HASH_LEN: usize = 32;
const DEFAULT_SUBSTITUTER_URL: &str = "https://cache.nixos.org";
const MAX_INDEX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_STORE_SCAN_ENTRIES: usize = 262_144;
const MAX_BIN_SCAN_ENTRIES: usize = 4096;
const MAX_SPEC_BYTES: usize = 256;

const SKIPPED_NON_BIN_OUTPUTS: &[&str] = &[
    "-doc",
    "-man",
    "-dev",
    "-devdoc",
    "-debug",
    "-info",
    "-static",
    "-lib",
    "-out-info",
    "-fish-completions",
    "-zsh-completions",
    "-bash-completions",
];

const SHELL_METACHARS: &[char] = &[
    ';', '|', '&', '$', '`', '\'', '"', '(', ')', '<', '>', '*', '?', '[', ']', '{', '}', '~', '!', '\\', '\0', '\n',
    '\r', '\t', ' ',
];

const _: () = {
    assert!(NIX_BASE32_HASH_LEN == 32);
    assert!(MAX_INDEX_FILE_BYTES > 0);
    assert!(MAX_SPEC_BYTES > 0);
};

/// Parsed ad-hoc package specification (e.g. from `ripgrep`, `nixpkgs#ripgrep^bin`,
/// or `github:NixOS/nixpkgs#jq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdhocPkgRequest {
    /// Package attribute name (e.g. `"ripgrep"`, `"jq"`).
    pub attr: String,
    /// Optional explicit executable name inside `<store_path>/bin/`.
    pub binary: Option<String>,
}

/// Resolution options for [`resolve_adhoc_packages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdhocResolveOptions {
    /// Store root prefix on disk (e.g. `"/nix/store"` or `"/mantle/store"`).
    pub store_prefix: String,
    /// Target system triple (e.g. `"x86_64-linux"`).
    pub system: String,
    /// Ordered list of structured JSON package index files to consult in Tier 1.
    pub index_paths: Vec<PathBuf>,
    /// Binary cache substituter URLs available for Tier 3 materialisation.
    pub substituters: Vec<String>,
    /// When true, forbids remote substituter materialisation.
    pub offline: bool,
}

/// Which zero-Nix tier resolved an [`AdhocPkgRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdhocResolutionTier {
    /// Found in a structured JSON index and already materialized on disk.
    StructuredIndex,
    /// Found via instant local store directory scan.
    LiveStoreScan,
    /// Found in a structured JSON index, pending Tier 3 substituter materialisation.
    SubstituterPending,
}

/// Resolved ad-hoc package ready for shell sidecar assembly or `mantle run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAdhocPkg {
    /// Requested package attribute name.
    pub attr: String,
    /// Resolved store path on disk (or target store path if pending Tier 3).
    pub store_path: PathBuf,
    /// Optional `meta.mainProgram` from index metadata.
    pub main_program: Option<String>,
    /// Optional explicit binary override from [`AdhocPkgRequest::binary`].
    pub binary: Option<String>,
    /// Tier that produced this resolution.
    pub tier: AdhocResolutionTier,
    /// Whether `store_path` is currently present on disk.
    pub materialized: bool,
    /// Store paths from Tier 1 not yet present on disk (non-empty for Tier 3).
    pub missing_store_paths: Vec<String>,
}

/// Parse a nixpkgs / ad-hoc package spec such as:
/// - `ripgrep`
/// - `nixpkgs#ripgrep`
/// - `nixpkgs#ripgrep^bin`
/// - `github:NixOS/nixpkgs#jq`
/// - `nixpkgs#legacyPackages.x86_64-linux.jq`
///
/// Rejects path traversal (`..`, `/`, `\`), shell metacharacters, empty fragments,
/// and leading `-` flag-like names.
pub fn parse_package_spec(raw: &str) -> Result<AdhocPkgRequest, RunError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RunError::Eval("package specification must not be empty".to_string()));
    }
    if trimmed.len() > MAX_SPEC_BYTES {
        return Err(RunError::Eval(format!(
            "package specification exceeds maximum length of {MAX_SPEC_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(|ch| ch.is_control() || SHELL_METACHARS.contains(&ch)) {
        return Err(RunError::Eval(format!(
            "invalid package specification '{trimmed}': contains disallowed shell metacharacters or whitespace"
        )));
    }
    if trimmed.contains("..") {
        return Err(RunError::Eval(format!(
            "invalid package specification '{trimmed}': path traversal '..' is forbidden"
        )));
    }

    let fragment = if let Some((flake_ref, attr_part)) = trimmed.split_once('#') {
        if attr_part.contains('#') {
            return Err(RunError::Eval(format!(
                "invalid package specification '{trimmed}': multiple '#' separators are not allowed"
            )));
        }
        validate_flake_ref(flake_ref, trimmed)?;
        attr_part
    } else {
        trimmed
    };

    let (raw_attr, output_selector) = if let Some((attr_part, output_part)) = fragment.split_once('^') {
        if output_part.contains('^') {
            return Err(RunError::Eval(format!(
                "invalid package specification '{trimmed}': multiple '^' output selectors are not allowed"
            )));
        }
        validate_output_selector(output_part, trimmed)?;
        (attr_part, Some(output_part))
    } else {
        (fragment, None)
    };

    let normalized_attr = strip_legacy_or_packages_prefix(raw_attr);
    validate_package_attr(normalized_attr, trimmed)?;

    // Preserve explicit non-bin/non-out output suffix (e.g. `^doc`, `^man`, `^dev`)
    // if not already encoded on the attr, while keeping `^bin` / `^out` clean on `attr`.
    let attr = match output_selector {
        Some("bin") | Some("out") | None => normalized_attr.to_string(),
        Some(other_output) => {
            if normalized_attr.ends_with(&format!("-{other_output}")) {
                normalized_attr.to_string()
            } else {
                format!("{normalized_attr}-{other_output}")
            }
        }
    };

    Ok(AdhocPkgRequest { attr, binary: None })
}

/// Build default [`AdhocResolveOptions`] from ambient environment variables and
/// standard OnixOS / Mantle index paths:
/// - `MANTLE_NIXPKGS_INDEX` (supports `:`-separated paths)
/// - `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/nixpkgs-index/<system>.json`
/// - `/etc/onixos/packages.json`
/// - `/etc/mantle/nixpkgs-index.json`
/// - `MANTLE_SUBSTITUTERS` (comma or whitespace separated, defaulting to `https://cache.nixos.org`).
pub fn default_adhoc_resolve_options(store_prefix: &str, system: &str) -> AdhocResolveOptions {
    let mut index_paths = Vec::new();
    let mut seen_paths = BTreeSet::new();

    if let Ok(env_idx) = std::env::var("MANTLE_NIXPKGS_INDEX") {
        for part in env_idx.split(':').map(str::trim).filter(|s| !s.is_empty()) {
            let pb = PathBuf::from(part);
            if seen_paths.insert(pb.clone()) {
                index_paths.push(pb);
            }
        }
    }

    if let Some(cache_root) = default_xdg_cache_root() {
        let user_index = cache_root
            .join("mantle")
            .join("nixpkgs-index")
            .join(format!("{system}.json"));
        if seen_paths.insert(user_index.clone()) {
            index_paths.push(user_index);
        }
    }

    for system_index in ["/etc/onixos/packages.json", "/etc/mantle/nixpkgs-index.json"] {
        let pb = PathBuf::from(system_index);
        if seen_paths.insert(pb.clone()) {
            index_paths.push(pb);
        }
    }

    let substituters = parse_substituters_from_env();
    let offline = std::env::var("MANTLE_OFFLINE")
        .ok()
        .is_some_and(|v| {
            let t = v.trim();
            !t.is_empty() && !t.eq_ignore_ascii_case("0") && !t.eq_ignore_ascii_case("false")
        });

    AdhocResolveOptions {
        store_prefix: store_prefix.trim_end_matches('/').to_string(),
        system: system.to_string(),
        index_paths,
        substituters,
        offline,
    }
}

/// Resolve one or more [`AdhocPkgRequest`] items across all three zero-Nix tiers.
pub fn resolve_adhoc_packages(
    specs: &[AdhocPkgRequest],
    opts: &AdhocResolveOptions,
) -> Result<Vec<ResolvedAdhocPkg>, RunError> {
    if opts.store_prefix.is_empty() || !opts.store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!(
            "invalid store_prefix '{}': must be an absolute path",
            opts.store_prefix
        )));
    }
    for spec in specs {
        validate_package_attr(&spec.attr, &spec.attr)?;
        if let Some(bin) = &spec.binary {
            validate_binary_name(bin)?;
        }
    }

    let index_entries = load_merged_package_indexes(&opts.index_paths, &opts.system)?;
    let mut store_scan_cache: Option<Vec<StoreScanEntry>> = None;
    let mut resolved = Vec::with_capacity(specs.len());

    for spec in specs {
        // Tier 1: Structured index lookup.
        if let Some(indexed) = index_entries.get(&spec.attr) {
            let local_path = map_store_path_to_prefix(&indexed.store_path, &opts.store_prefix);
            let direct_path = PathBuf::from(&indexed.store_path);

            if local_path.exists() {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: local_path,
                    main_program: indexed.main_program.clone(),
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::StructuredIndex,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                });
                continue;
            }
            if direct_path != local_path && direct_path.exists() {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: direct_path,
                    main_program: indexed.main_program.clone(),
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::StructuredIndex,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                });
                continue;
            }

            // Tier 3: Index resolved a store path not yet on disk.
            if !opts.offline {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: local_path,
                    main_program: indexed.main_program.clone(),
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::SubstituterPending,
                    materialized: false,
                    missing_store_paths: vec![indexed.store_path.clone()],
                });
                continue;
            }
            // If offline, fall through to Tier 2 live store scan in case another
            // version of the package is already present in the local store.
        }

        // Tier 2: Live store directory scan.
        let entries = match &store_scan_cache {
            Some(cached) => cached,
            None => {
                let scanned = scan_store_entries(Path::new(&opts.store_prefix));
                store_scan_cache = Some(scanned);
                store_scan_cache.as_deref().unwrap_or(&[])
            }
        };

        if let Some(best) = select_best_store_candidate(&spec.attr, entries) {
            resolved.push(ResolvedAdhocPkg {
                attr: spec.attr.clone(),
                store_path: best.full_path.clone(),
                main_program: None,
                binary: spec.binary.clone(),
                tier: AdhocResolutionTier::LiveStoreScan,
                materialized: true,
                missing_store_paths: Vec::new(),
            });
            continue;
        }

        if let Some(indexed) = index_entries.get(&spec.attr) {
            return Err(RunError::Internal(format!(
                "package '{}' resolved in index to '{}' which is not present locally under '{}' and offline mode is enabled",
                spec.attr, indexed.store_path, opts.store_prefix
            )));
        }

        return Err(RunError::Internal(format!(
            "package '{}' could not be resolved from package indexes or local store '{}'",
            spec.attr, opts.store_prefix
        )));
    }

    Ok(resolved)
}

/// Collect all deduplicated Tier 3 missing store paths across resolved packages,
/// preserving first-seen order.
pub fn collect_missing_store_paths(pkgs: &[ResolvedAdhocPkg]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for pkg in pkgs {
        for path in &pkg.missing_store_paths {
            if seen.insert(path.clone()) {
                out.push(path.clone());
            }
        }
    }
    out
}

/// Realise all Tier 3 `missing_store_paths` from configured `crunch_store` substituters.
///
/// Updates each newly materialized [`ResolvedAdhocPkg`] in place (`materialized = true`,
/// `tier = StructuredIndex`, clearing `missing_store_paths`) and returns the realised store paths.
pub async fn materialize_missing_adhoc_paths(
    store: &StoreHandle,
    pkgs: &mut [ResolvedAdhocPkg],
    opts: &AdhocResolveOptions,
    trust_unsigned: bool,
) -> Result<Vec<String>, RunError> {
    let missing = collect_missing_store_paths(pkgs);
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    if opts.offline {
        return Err(RunError::Internal(format!(
            "cannot realise {} missing store path(s) in offline mode",
            missing.len()
        )));
    }
    if opts.substituters.is_empty() {
        return Err(RunError::Internal(
            "cannot realise missing store paths: no substituters configured".to_string(),
        ));
    }

    let mut roots = Vec::with_capacity(missing.len());
    for raw_path in &missing {
        let store_path = StorePath::<String>::from_absolute_path(raw_path.as_bytes()).map_err(|err| {
            RunError::Internal(format!("invalid Nix store path '{raw_path}' for substituter fetch: {err}"))
        })?;
        roots.push(store_path);
    }

    let pull_opts = MultiCachePullOptions {
        cache_urls: opts.substituters.clone(),
        trusted_public_keys: Vec::new(),
        auth: CacheAuthConfig::default(),
        trust_unsigned,
        store_prefix: opts.store_prefix.clone(),
    };
    let report = import_multi_cache_closures(store, &roots, pull_opts, HttpClosureLimits::default())
        .await
        .map_err(|err| RunError::Build(format!("substituting ad-hoc package closure: {err}")))?;

    for pkg in pkgs.iter_mut() {
        if !pkg.materialized && pkg.store_path.exists() {
            pkg.materialized = true;
            pkg.tier = AdhocResolutionTier::StructuredIndex;
            pkg.missing_store_paths.clear();
        }
    }

    Ok(report
        .pull
        .paths
        .into_iter()
        .map(|entry| {
            if entry.store_path.starts_with('/') {
                entry.store_path
            } else {
                format!("{}/{}", opts.store_prefix.trim_end_matches('/'), entry.store_path)
            }
        })
        .collect())
}

/// Construct a clean [`ShellSidecar`] prepending `<store_path>/bin` for each package
/// in order and setting `MANTLE_ADHOC_PACKAGES` (comma-separated attribute names).
pub fn build_adhoc_shell_sidecar(pkgs: &[ResolvedAdhocPkg]) -> ShellSidecar {
    let mut path_entries = Vec::with_capacity(pkgs.len());
    let mut seen_bins = BTreeSet::new();
    let mut attr_names = Vec::with_capacity(pkgs.len());

    for pkg in pkgs {
        attr_names.push(pkg.attr.as_str());
        let bin_dir = pkg.store_path.join("bin");
        if seen_bins.insert(bin_dir.clone()) {
            path_entries.push(bin_dir);
        }
    }

    let mut env = BTreeMap::new();
    env.insert("MANTLE_ADHOC_PACKAGES".to_string(), attr_names.join(","));

    ShellSidecar {
        version: 1,
        env,
        path_entries,
        hook: None,
    }
}

/// Resolve the executable path inside `<store_path>/bin/` for `mantle run nixpkgs#<pkg>`.
///
/// Lookup priority:
/// 1. Explicit `pkg.binary` override (errors immediately if specified and missing),
/// 2. Index metadata `pkg.main_program`,
/// 3. `<store_path>/bin/<pkg.attr>` (or last dot-segment for nested attrs),
/// 4. Unique executable in `<store_path>/bin/` if there is exactly one.
pub fn resolve_adhoc_run_binary(pkg: &ResolvedAdhocPkg) -> Result<PathBuf, RunError> {
    let bin_dir = pkg.store_path.join("bin");
    if !bin_dir.is_dir() {
        return Err(RunError::Internal(format!(
            "package '{}' at '{}' does not contain a bin/ directory",
            pkg.attr,
            pkg.store_path.display()
        )));
    }

    if let Some(explicit) = &pkg.binary {
        validate_binary_name(explicit)?;
        let candidate = bin_dir.join(explicit);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
        return Err(RunError::Internal(format!(
            "requested binary '{explicit}' not found or not executable in '{}'",
            bin_dir.display()
        )));
    }

    if let Some(main_prog) = &pkg.main_program {
        validate_binary_name(main_prog)?;
        let candidate = bin_dir.join(main_prog);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }

    let attr_candidate = bin_dir.join(&pkg.attr);
    if is_executable_file(&attr_candidate) {
        return Ok(attr_candidate);
    }

    if let Some((_, leaf)) = pkg.attr.rsplit_once('.')
        && !leaf.is_empty()
    {
        let leaf_candidate = bin_dir.join(leaf);
        if is_executable_file(&leaf_candidate) {
            return Ok(leaf_candidate);
        }
    }

    let mut executables = Vec::new();
    let read_dir = fs::read_dir(&bin_dir)
        .map_err(|err| RunError::Internal(format!("reading '{}': {err}", bin_dir.display())))?;
    for item in read_dir.take(MAX_BIN_SCAN_ENTRIES) {
        let entry = item.map_err(|err| RunError::Internal(format!("reading entry in '{}': {err}", bin_dir.display())))?;
        let path = entry.path();
        if is_executable_file(&path) {
            executables.push(path);
        }
    }
    executables.sort();

    match executables.len() {
        1 => Ok(executables.remove(0)),
        0 => Err(RunError::Internal(format!(
            "no executable binaries found in '{}' for package '{}'",
            bin_dir.display(),
            pkg.attr
        ))),
        _ => {
            let names: Vec<String> = executables
                .iter()
                .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(ToString::to_string))
                .collect();
            Err(RunError::Internal(format!(
                "ambiguous runnable binary for package '{}' in '{}': found [{}]; specify a binary explicitly",
                pkg.attr,
                bin_dir.display(),
                names.join(", ")
            )))
        }
    }
}

// ---------------------------------------------------------------------------
// Spec validation helpers
// ---------------------------------------------------------------------------

fn validate_flake_ref(flake_ref: &str, full_raw: &str) -> Result<(), RunError> {
    if flake_ref.is_empty() {
        return Err(RunError::Eval(format!(
            "invalid package specification '{full_raw}': empty flake reference before '#'"
        )));
    }
    let valid = flake_ref.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'/' | b'+')
    });
    if !valid {
        return Err(RunError::Eval(format!(
            "invalid flake reference '{flake_ref}' in '{full_raw}'"
        )));
    }
    Ok(())
}

fn validate_output_selector(output: &str, full_raw: &str) -> Result<(), RunError> {
    if output.is_empty() || output.starts_with('-') || output.starts_with('.') {
        return Err(RunError::Eval(format!(
            "invalid output selector '^{output}' in '{full_raw}'"
        )));
    }
    let valid = output
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid {
        return Err(RunError::Eval(format!(
            "invalid output selector '^{output}' in '{full_raw}'"
        )));
    }
    Ok(())
}

fn validate_package_attr(attr: &str, full_raw: &str) -> Result<(), RunError> {
    if attr.is_empty() {
        return Err(RunError::Eval(format!(
            "invalid package specification '{full_raw}': package attribute must not be empty"
        )));
    }
    if attr.starts_with('-') || attr.starts_with('.') || attr.ends_with('.') || attr.contains("..") {
        return Err(RunError::Eval(format!(
            "invalid package attribute '{attr}' in '{full_raw}'"
        )));
    }
    if attr.contains('/') || attr.contains('\\') {
        return Err(RunError::Eval(format!(
            "invalid package attribute '{attr}' in '{full_raw}': path separators are forbidden"
        )));
    }
    let valid = attr
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'));
    if !valid {
        return Err(RunError::Eval(format!(
            "invalid package attribute '{attr}' in '{full_raw}'"
        )));
    }
    Ok(())
}

fn validate_binary_name(name: &str) -> Result<(), RunError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(|ch| ch.is_control() || SHELL_METACHARS.contains(&ch))
    {
        return Err(RunError::Eval(format!("invalid binary name '{name}'")));
    }
    Ok(())
}

fn strip_legacy_or_packages_prefix(raw_attr: &str) -> &str {
    for prefix in ["legacyPackages.", "packages."] {
        if let Some(rest) = raw_attr.strip_prefix(prefix)
            && let Some((_, pkg_attr)) = rest.split_once('.')
            && !pkg_attr.is_empty()
        {
            return pkg_attr;
        }
    }
    raw_attr
}

// ---------------------------------------------------------------------------
// Tier 1: Structured JSON index parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct IndexedPkgEntry {
    store_path: String,
    main_program: Option<String>,
}

fn load_merged_package_indexes(
    index_paths: &[PathBuf],
    target_system: &str,
) -> Result<BTreeMap<String, IndexedPkgEntry>, RunError> {
    let mut merged = BTreeMap::new();
    for path in index_paths {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(RunError::Internal(format!(
                    "inspecting package index '{}': {err}",
                    path.display()
                )));
            }
        };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > MAX_INDEX_FILE_BYTES {
            return Err(RunError::Internal(format!(
                "package index '{}' ({} bytes) exceeds limit of {MAX_INDEX_FILE_BYTES} bytes",
                path.display(),
                meta.len()
            )));
        }
        let raw = fs::read_to_string(path)
            .map_err(|err| RunError::Internal(format!("reading package index '{}': {err}", path.display())))?;
        let parsed = parse_package_index_json(&raw, target_system, path)?;
        for (attr, entry) in parsed {
            merged.entry(attr).or_insert(entry);
        }
    }
    Ok(merged)
}

fn parse_package_index_json(
    raw: &str,
    target_system: &str,
    source_path: &Path,
) -> Result<BTreeMap<String, IndexedPkgEntry>, RunError> {
    let root: serde_json::Value = serde_json::from_str(raw).map_err(|err| {
        RunError::Eval(format!(
            "parsing package index JSON '{}': {err}",
            source_path.display()
        ))
    })?;
    let Some(root_obj) = root.as_object() else {
        return Err(RunError::Eval(format!(
            "package index '{}' top-level value must be a JSON object",
            source_path.display()
        )));
    };

    if let Some(index_sys) = root_obj.get("system").and_then(serde_json::Value::as_str)
        && !systems_match(index_sys, target_system)
    {
        return Ok(BTreeMap::new());
    }

    let mut out = BTreeMap::new();

    if let Some(packages_val) = root_obj.get("packages") {
        match packages_val {
            serde_json::Value::Object(pkg_map) => {
                for (name, val) in pkg_map {
                    if let Some(entry) = parse_index_entry_value(name, val, target_system, source_path)? {
                        out.insert(name.clone(), entry);
                    }
                }
            }
            serde_json::Value::Array(pkg_arr) => {
                for item in pkg_arr {
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let Some(name) = obj
                        .get("attr")
                        .or_else(|| obj.get("name"))
                        .or_else(|| obj.get("pname"))
                        .and_then(serde_json::Value::as_str)
                    else {
                        continue;
                    };
                    if let Some(entry) = parse_index_entry_value(name, item, target_system, source_path)? {
                        out.insert(name.to_string(), entry);
                    }
                }
            }
            _ => {
                return Err(RunError::Eval(format!(
                    "package index '{}': 'packages' field must be an object or array",
                    source_path.display()
                )));
            }
        }
    } else if let Some(entries_obj) = root_obj.get("entries").and_then(serde_json::Value::as_object) {
        for (name, val) in entries_obj {
            if let Some(entry) = parse_index_entry_value(name, val, target_system, source_path)? {
                out.insert(name.clone(), entry);
            }
        }
    }

    Ok(out)
}

fn parse_index_entry_value(
    name: &str,
    val: &serde_json::Value,
    target_system: &str,
    source_path: &Path,
) -> Result<Option<IndexedPkgEntry>, RunError> {
    match val {
        serde_json::Value::String(store_path) => {
            validate_indexed_store_path(name, store_path, source_path)?;
            Ok(Some(IndexedPkgEntry {
                store_path: store_path.clone(),
                main_program: None,
            }))
        }
        serde_json::Value::Object(obj) => {
            if let Some(entry_sys) = obj.get("system").and_then(serde_json::Value::as_str)
                && !systems_match(entry_sys, target_system)
            {
                return Ok(None);
            }
            let Some(store_path) = obj
                .get("store_path")
                .or_else(|| obj.get("storePath"))
                .or_else(|| obj.get("path"))
                .and_then(serde_json::Value::as_str)
            else {
                return Ok(None);
            };
            validate_indexed_store_path(name, store_path, source_path)?;
            let main_program = obj
                .get("main_program")
                .or_else(|| obj.get("mainProgram"))
                .or_else(|| obj.get("bin"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            Ok(Some(IndexedPkgEntry {
                store_path: store_path.to_string(),
                main_program,
            }))
        }
        _ => Ok(None),
    }
}

fn validate_indexed_store_path(name: &str, store_path: &str, source_path: &Path) -> Result<(), RunError> {
    if !store_path.starts_with('/') || store_path.contains("..") || store_path.contains('\0') {
        return Err(RunError::Eval(format!(
            "package index '{}': invalid store path '{}' for package '{name}'",
            source_path.display(),
            store_path
        )));
    }
    Ok(())
}

fn systems_match(index_sys: &str, target_sys: &str) -> bool {
    if index_sys.eq_ignore_ascii_case(target_sys) {
        return true;
    }
    // Support CatalogSystem PascalCase tags (`X86_64Linux`, `Aarch64Linux`).
    let normalized_index = normalize_system_tag(index_sys);
    let normalized_target = normalize_system_tag(target_sys);
    normalized_index == normalized_target
}

fn normalize_system_tag(raw: &str) -> String {
    match raw.trim() {
        "X86_64Linux" | "x86_64-linux" => "x86_64-linux".to_string(),
        "Aarch64Linux" | "aarch64-linux" => "aarch64-linux".to_string(),
        "X86_64Darwin" | "x86_64-darwin" => "x86_64-darwin".to_string(),
        "Aarch64Darwin" | "aarch64-darwin" => "aarch64-darwin".to_string(),
        other => other.to_ascii_lowercase(),
    }
}

fn map_store_path_to_prefix(store_path: &str, store_prefix: &str) -> PathBuf {
    let trimmed_prefix = store_prefix.trim_end_matches('/');
    if store_path.starts_with(trimmed_prefix) {
        return PathBuf::from(store_path);
    }
    if let Some(basename) = store_path.strip_prefix(NIX_STORE_PREFIX)
        && !basename.contains('/')
    {
        return PathBuf::from(trimmed_prefix).join(basename);
    }
    PathBuf::from(store_path)
}

// ---------------------------------------------------------------------------
// Tier 2: Live store directory scan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StoreScanEntry {
    basename: String,
    pkg_part: String,
    full_path: PathBuf,
    has_bin_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateRank {
    /// Higher is better:
    /// 4 = exact `<attr>-<semver>`
    /// 3 = exact `<attr>-<semver>-bin`
    /// 2 = exact `<attr>` or `<attr>-bin`
    /// 1 = `<attr>-<other-version>` (e.g. `14.1.0-rc1` or `unstable-2025-01-01`)
    match_class: u8,
    semver: Vec<u64>,
    basename: String,
}

fn scan_store_entries(store_dir: &Path) -> Vec<StoreScanEntry> {
    let Ok(read_dir) = fs::read_dir(store_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in read_dir.take(MAX_STORE_SCAN_ENTRIES).flatten() {
        let fname = item.file_name();
        let Some(basename) = fname.to_str() else {
            continue;
        };
        let Some(pkg_part) = split_valid_nix_store_basename(basename) else {
            continue;
        };
        if pkg_part.ends_with(".drv") || pkg_part.ends_with(".lock") || pkg_part.ends_with(".chroot") {
            continue;
        }
        let full_path = item.path();
        let has_bin_dir = full_path.join("bin").is_dir();
        entries.push(StoreScanEntry {
            basename: basename.to_string(),
            pkg_part: pkg_part.to_string(),
            full_path,
            has_bin_dir,
        });
    }
    entries
}

fn split_valid_nix_store_basename(basename: &str) -> Option<&str> {
    let bytes = basename.as_bytes();
    if bytes.len() <= NIX_BASE32_HASH_LEN + 1 {
        return None;
    }
    if bytes[NIX_BASE32_HASH_LEN] != b'-' {
        return None;
    }
    let hash_part = &bytes[..NIX_BASE32_HASH_LEN];
    if !hash_part.iter().copied().all(is_nix_base32_byte) {
        return None;
    }
    let pkg_part = &basename[NIX_BASE32_HASH_LEN + 1..];
    if pkg_part.is_empty() {
        return None;
    }
    Some(pkg_part)
}

fn is_nix_base32_byte(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z')
}

fn select_best_store_candidate<'a>(attr: &str, entries: &'a [StoreScanEntry]) -> Option<&'a StoreScanEntry> {
    if let Some(found) = select_best_for_name(attr, entries) {
        return Some(found);
    }
    if let Some((_, leaf)) = attr.rsplit_once('.')
        && !leaf.is_empty()
    {
        return select_best_for_name(leaf, entries);
    }
    None
}

fn select_best_for_name<'a>(attr: &str, entries: &'a [StoreScanEntry]) -> Option<&'a StoreScanEntry> {
    let explicit_non_bin = SKIPPED_NON_BIN_OUTPUTS.iter().any(|suffix| attr.ends_with(suffix));
    let mut best: Option<(CandidateRank, &'a StoreScanEntry)> = None;

    for entry in entries {
        if !entry.has_bin_dir && !explicit_non_bin {
            continue;
        }
        let Some(rank) = rank_store_entry_for_attr(attr, entry, explicit_non_bin) else {
            continue;
        };
        let is_better = match &best {
            None => true,
            Some((best_rank, _)) => rank > *best_rank,
        };
        if is_better {
            best = Some((rank, entry));
        }
    }

    best.map(|(_, entry)| entry)
}

fn rank_store_entry_for_attr(attr: &str, entry: &StoreScanEntry, explicit_non_bin: bool) -> Option<CandidateRank> {
    let pkg = entry.pkg_part.as_str();

    if pkg == attr {
        return Some(CandidateRank {
            match_class: 2,
            semver: Vec::new(),
            basename: entry.basename.clone(),
        });
    }

    let tail = pkg.strip_prefix(attr)?.strip_prefix('-')?;
    if tail.is_empty() {
        return None;
    }

    if !explicit_non_bin && has_skipped_output_suffix(pkg) {
        return None;
    }

    if tail == "bin" {
        return Some(CandidateRank {
            match_class: 2,
            semver: Vec::new(),
            basename: entry.basename.clone(),
        });
    }

    if let Some(semver) = parse_pure_semver(tail) {
        return Some(CandidateRank {
            match_class: 4,
            semver,
            basename: entry.basename.clone(),
        });
    }

    if let Some(ver_before_bin) = tail.strip_suffix("-bin")
        && let Some(semver) = parse_pure_semver(ver_before_bin)
    {
        return Some(CandidateRank {
            match_class: 3,
            semver,
            basename: entry.basename.clone(),
        });
    }

    if is_version_like_tail(tail) {
        let leading_ver = parse_leading_semver(tail);
        return Some(CandidateRank {
            match_class: 1,
            semver: leading_ver,
            basename: entry.basename.clone(),
        });
    }

    None
}

fn has_skipped_output_suffix(pkg: &str) -> bool {
    SKIPPED_NON_BIN_OUTPUTS.iter().any(|suffix| pkg.ends_with(suffix))
}

fn parse_pure_semver(raw: &str) -> Option<Vec<u64>> {
    if raw.is_empty() || !raw.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in raw.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse::<u64>().ok()?);
    }
    Some(parts)
}

fn is_version_like_tail(tail: &str) -> bool {
    if tail.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return true;
    }
    if let Some(rest) = tail.strip_prefix("unstable-")
        && rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
    {
        return true;
    }
    false
}

fn parse_leading_semver(tail: &str) -> Vec<u64> {
    let prefix = tail
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()
        .unwrap_or("");
    parse_pure_semver(prefix).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Environment & filesystem helpers
// ---------------------------------------------------------------------------

fn default_xdg_cache_root() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home).join(".cache"));
    }
    None
}

fn parse_substituters_from_env() -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = BTreeSet::new();
    if let Ok(raw) = std::env::var("MANTLE_SUBSTITUTERS") {
        for part in raw.split([',', ' ', '\t', '\n']).map(str::trim).filter(|s| !s.is_empty()) {
            if seen.insert(part.to_string()) {
                urls.push(part.to_string());
            }
        }
    }
    if urls.is_empty() {
        urls.push(DEFAULT_SUBSTITUTER_URL.to_string());
    }
    urls
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HASH_C: &str = "cccccccccccccccccccccccccccccccc";
    const HASH_D: &str = "dddddddddddddddddddddddddddddddd";
    const HASH_F: &str = "ffffffffffffffffffffffffffffffff";

    fn create_fake_store_pkg(store: &Path, basename: &str, binaries: &[&str]) -> PathBuf {
        let pkg_dir = store.join(basename);
        let bin_dir = pkg_dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        for bin in binaries {
            let p = bin_dir.join(bin);
            fs::write(&p, "#!/bin/sh\necho ok\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&p, perms).unwrap();
            }
        }
        pkg_dir
    }

    #[test]
    fn parse_package_spec_handles_valid_specs_and_rejects_unsafe_inputs() {
        assert_eq!(
            parse_package_spec("ripgrep").unwrap(),
            AdhocPkgRequest {
                attr: "ripgrep".to_string(),
                binary: None,
            }
        );
        assert_eq!(
            parse_package_spec("nixpkgs#ripgrep").unwrap(),
            AdhocPkgRequest {
                attr: "ripgrep".to_string(),
                binary: None,
            }
        );
        assert_eq!(
            parse_package_spec("nixpkgs#ripgrep^bin").unwrap(),
            AdhocPkgRequest {
                attr: "ripgrep".to_string(),
                binary: None,
            }
        );
        assert_eq!(
            parse_package_spec("github:NixOS/nixpkgs#jq").unwrap(),
            AdhocPkgRequest {
                attr: "jq".to_string(),
                binary: None,
            }
        );
        assert_eq!(
            parse_package_spec("nixpkgs#legacyPackages.x86_64-linux.fd").unwrap(),
            AdhocPkgRequest {
                attr: "fd".to_string(),
                binary: None,
            }
        );

        let bad_specs = [
            "",
            "   ",
            "../etc/passwd",
            "nixpkgs#../ripgrep",
            "nixpkgs#ripgrep/bin",
            "ripgrep;rm -rf /",
            "nixpkgs#$(id)",
            "nixpkgs#rg`whoami`",
            "nixpkgs#rg|cat",
            "-rf",
            "nixpkgs#",
            "nixpkgs#rg^",
            "nixpkgs#a#b",
            "nixpkgs#rg^bin^out",
        ];
        for bad in bad_specs {
            assert!(
                parse_package_spec(bad).is_err(),
                "expected parse_package_spec({bad:?}) to fail"
            );
        }
    }

    #[test]
    fn tier1_parses_simple_index_and_onixos_host_catalog_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).unwrap();

        let rg_path = create_fake_store_pkg(&store, &format!("{HASH_A}-ripgrep-14.1.0"), &["rg"]);
        let jq_path = create_fake_store_pkg(&store, &format!("{HASH_B}-jq-1.7.1"), &["jq"]);

        // Simple index JSON
        let simple_idx = tmp.path().join("simple.json");
        fs::write(
            &simple_idx,
            serde_json::json!({
                "packages": {
                    "ripgrep": {
                        "store_path": rg_path.to_string_lossy(),
                        "main_program": "rg"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // OnixOS host catalog schema (`onixos-host-package-index-v1`) using `path`
        let onixos_idx = tmp.path().join("onixos-packages.json");
        fs::write(
            &onixos_idx,
            serde_json::json!({
                "schema": "onixos-host-package-index-v1",
                "system": "x86_64-linux",
                "packages": {
                    "jq": {
                        "path": jq_path.to_string_lossy(),
                        "mainProgram": "jq"
                    },
                    "missing-tool": {
                        "store_path": format!("/nix/store/{HASH_C}-missing-tool-2.0.0"),
                        "main_program": "missing-tool"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let opts = AdhocResolveOptions {
            store_prefix: store.to_string_lossy().into_owned(),
            system: "x86_64-linux".to_string(),
            index_paths: vec![simple_idx, onixos_idx],
            substituters: vec!["https://cache.nixos.org".to_string()],
            offline: false,
        };

        let specs = vec![
            parse_package_spec("nixpkgs#ripgrep").unwrap(),
            parse_package_spec("github:NixOS/nixpkgs#jq").unwrap(),
            parse_package_spec("nixpkgs#missing-tool").unwrap(),
        ];

        let resolved = resolve_adhoc_packages(&specs, &opts).unwrap();
        assert_eq!(resolved.len(), 3);

        assert_eq!(resolved[0].tier, AdhocResolutionTier::StructuredIndex);
        assert!(resolved[0].materialized);
        assert_eq!(resolved[0].store_path, rg_path);
        assert_eq!(resolved[0].main_program.as_deref(), Some("rg"));

        assert_eq!(resolved[1].tier, AdhocResolutionTier::StructuredIndex);
        assert!(resolved[1].materialized);
        assert_eq!(resolved[1].store_path, jq_path);

        // Tier 3 pending substituter materialisation
        assert_eq!(resolved[2].tier, AdhocResolutionTier::SubstituterPending);
        assert!(!resolved[2].materialized);
        assert_eq!(
            resolved[2].missing_store_paths,
            vec![format!("/nix/store/{HASH_C}-missing-tool-2.0.0")]
        );
        assert_eq!(
            collect_missing_store_paths(&resolved),
            vec![format!("/nix/store/{HASH_C}-missing-tool-2.0.0")]
        );
    }

    #[test]
    fn tier2_store_scan_skips_doc_man_dev_and_prefers_exact_highest_semver() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).unwrap();

        // Non-bin outputs that MUST be skipped even if they have a bin/ dir.
        let _doc = create_fake_store_pkg(&store, &format!("{HASH_A}-ripgrep-15.0.0-doc"), &["rg-doc"]);
        let _man = create_fake_store_pkg(&store, &format!("{HASH_B}-ripgrep-15.0.0-man"), &["rg-man"]);
        let _dev = create_fake_store_pkg(&store, &format!("{HASH_C}-ripgrep-15.0.0-dev"), &["rg-dev"]);
        // Unrelated package sharing prefix MUST NOT match `ripgrep`.
        let _rga = create_fake_store_pkg(&store, &format!("{HASH_D}-ripgrep-all-0.10.6"), &["rga"]);
        // Older vs newer semver.
        let _old_rg = create_fake_store_pkg(&store, &format!("{HASH_A}-ripgrep-13.0.0"), &["rg"]);
        let expected_rg = create_fake_store_pkg(&store, &format!("{HASH_F}-ripgrep-14.1.0"), &["rg"]);

        let opts = AdhocResolveOptions {
            store_prefix: store.to_string_lossy().into_owned(),
            system: "x86_64-linux".to_string(),
            index_paths: Vec::new(),
            substituters: Vec::new(),
            offline: true,
        };

        let specs = vec![parse_package_spec("ripgrep").unwrap()];
        let resolved = resolve_adhoc_packages(&specs, &opts).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].tier, AdhocResolutionTier::LiveStoreScan);
        assert!(resolved[0].materialized);
        assert_eq!(resolved[0].store_path, expected_rg);
    }

    #[test]
    fn build_adhoc_shell_sidecar_and_resolve_adhoc_run_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).unwrap();

        let rg_dir = create_fake_store_pkg(&store, &format!("{HASH_A}-ripgrep-14.1.0"), &["rg"]);
        let jq_dir = create_fake_store_pkg(&store, &format!("{HASH_B}-jq-1.7.1"), &["jq"]);
        let multi_dir = create_fake_store_pkg(&store, &format!("{HASH_C}-coreutils-9.5"), &["ls", "cat"]);

        let rg_pkg = ResolvedAdhocPkg {
            attr: "ripgrep".to_string(),
            store_path: rg_dir.clone(),
            main_program: None, // Should fall back to unique executable `rg`!
            binary: None,
            tier: AdhocResolutionTier::LiveStoreScan,
            materialized: true,
            missing_store_paths: Vec::new(),
        };
        let jq_pkg = ResolvedAdhocPkg {
            attr: "jq".to_string(),
            store_path: jq_dir.clone(),
            main_program: Some("jq".to_string()),
            binary: None,
            tier: AdhocResolutionTier::StructuredIndex,
            materialized: true,
            missing_store_paths: Vec::new(),
        };
        let multi_pkg = ResolvedAdhocPkg {
            attr: "coreutils".to_string(),
            store_path: multi_dir.clone(),
            main_program: None,
            binary: None,
            tier: AdhocResolutionTier::LiveStoreScan,
            materialized: true,
            missing_store_paths: Vec::new(),
        };

        // Sidecar preserves package order and sets MANTLE_ADHOC_PACKAGES.
        let sidecar = build_adhoc_shell_sidecar(&[rg_pkg.clone(), jq_pkg.clone()]);
        assert_eq!(sidecar.version, 1);
        assert_eq!(sidecar.path_entries, vec![rg_dir.join("bin"), jq_dir.join("bin")]);
        assert_eq!(
            sidecar.env.get("MANTLE_ADHOC_PACKAGES").map(String::as_str),
            Some("ripgrep,jq")
        );
        assert_eq!(sidecar.hook, None);

        // Unique binary fallback (`ripgrep` -> `bin/rg`).
        assert_eq!(resolve_adhoc_run_binary(&rg_pkg).unwrap(), rg_dir.join("bin/rg"));
        // main_program lookup (`jq` -> `bin/jq`).
        assert_eq!(resolve_adhoc_run_binary(&jq_pkg).unwrap(), jq_dir.join("bin/jq"));
        // Ambiguous multi-binary package errors cleanly until binary is explicit.
        let err = resolve_adhoc_run_binary(&multi_pkg).unwrap_err();
        assert!(err.message().contains("ambiguous"), "unexpected error: {}", err.message());

        let mut explicit_cat = multi_pkg;
        explicit_cat.binary = Some("cat".to_string());
        assert_eq!(resolve_adhoc_run_binary(&explicit_cat).unwrap(), multi_dir.join("bin/cat"));
    }
}
