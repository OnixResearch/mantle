//! Zero-Nix ad-hoc package resolution for `mantle shell -p <pkgs>` and
//! `mantle run nixpkgs#<pkg>`.
//!
//! Resolves nixpkgs-style package specs without invoking `nix`:
//! 1. **Tier 1 (Structured Index JSON)**: queries configured JSON package indexes (including simple
//!    `{ "packages": { "<attr>": { "store_path", "main_program" } } }`, cached Hydra index
//!    `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/nixpkgs-index/<system>.json`, and OnixOS host package
//!    catalogs `onixos-host-package-index-v1`).
//! 2. **Tier 2 (Live Store Scan)**: scans both `/nix/store` (or configured `store_prefix`) and the
//!    unprivileged user store (`~/.local/share/mantle/user-store`) for `<32-char-nixbase32>-<attr>`
//!    / `<32-char-nixbase32>-<attr>-<version>` entries containing a `bin/` directory, preferring
//!    exact `<attr>-<semver>` matches and skipping `-doc`/`-man`/`-dev` outputs unless explicitly
//!    requested.
//! 3. **Tier 3 (Live Hydra Nixpkgs Resolution + Unprivileged Delta Materialisation)**: when Tier 1
//!    and Tier 2 miss and `!opts.offline`, queries Hydra (`hydra.nixos.org`) for exact store paths,
//!    caches them atomically in the local nixpkgs index JSON for 0ms future hits, pulls only the
//!    missing transitive closure delta into `user-store` (or writable `store_prefix`) with Ed25519
//!    verification, and executes binaries seamlessly inside an unprivileged Linux `overlayfs`
//!    mount.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use crunch_shell::ShellSidecar;
use crunch_store::CacheAuthConfig;
use crunch_store::HttpClosureLimits;
use crunch_store::MultiCachePullOptions;
use crunch_store::StoreHandle;
use crunch_store::import_multi_cache_closures;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::store_path::StorePath;
use serde::Deserialize;
use serde::Serialize;
use url::Url;

use crate::devshell_realise::DeltaPullRequest;
use crate::devshell_realise::default_substituters_and_trusted_keys;
use crate::devshell_realise::pull_missing_store_paths_delta;
use crate::errors::RunError;

const NIX_STORE_PREFIX: &str = "/nix/store/";
const NIX_BASE32_HASH_LEN: usize = 32;
/// Default Hydra base URL for live nixpkgs resolution.
pub const DEFAULT_HYDRA_BASE_URL: &str = "https://hydra.nixos.org";
const MANTLE_NIXPKGS_INDEX_SCHEMA: &str = "mantle-nixpkgs-index-v1";
const MAX_INDEX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_HYDRA_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const HYDRA_HTTP_CONNECT_TIMEOUT_SECS: u64 = 5;
const HYDRA_HTTP_GLOBAL_TIMEOUT_SECS: u64 = 20;
const HTTP_STATUS_OK: u16 = 200;
const HTTP_STATUS_NOT_FOUND: u16 = 404;
const MAX_STORE_SCAN_ENTRIES: usize = 262_144;
const MAX_BIN_SCAN_ENTRIES: usize = 4096;
const MAX_SPEC_BYTES: usize = 256;
const MAX_SYSTEM_BYTES: usize = 64;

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
    assert!(MAX_HYDRA_RESPONSE_BYTES > 0);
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
    /// Trusted Ed25519 public keys (`<name>:<base64>`) for `.narinfo` verification.
    pub trusted_public_keys: Vec<String>,
    /// When true, forbids remote Hydra queries and substituter materialisation.
    pub offline: bool,
    /// Base URL for live Hydra resolution (`MANTLE_HYDRA_URL` or `"https://hydra.nixos.org"`).
    pub hydra_base_url: String,
    /// Unprivileged user-store directory used when `store_prefix` is not writable
    /// (`${MANTLE_USER_STORE:-${XDG_DATA_HOME:-$HOME/.local/share}/mantle/user-store}`).
    pub user_store_dir: PathBuf,
    /// Local persistent index JSON file atomically updated on Hydra resolutions
    /// (defaults to `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/nixpkgs-index/<system>.json`).
    pub cache_index_path: Option<PathBuf>,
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
    /// Resolved live from Hydra (`hydra.nixos.org`) and cached locally.
    HydraLive,
}

/// Resolved ad-hoc package ready for shell sidecar assembly or `mantle run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAdhocPkg {
    /// Requested package attribute name.
    pub attr: String,
    /// Logical store path (`<store_prefix>/<hash>-<name>`).
    pub store_path: PathBuf,
    /// Optional `meta.mainProgram` from index metadata.
    pub main_program: Option<String>,
    /// Optional explicit binary override from [`AdhocPkgRequest::binary`].
    pub binary: Option<String>,
    /// Tier that produced this resolution.
    pub tier: AdhocResolutionTier,
    /// Whether the package is currently materialized on disk (in `store_prefix` or
    /// `user_store_dir`).
    pub materialized: bool,
    /// Store paths not yet present on disk (non-empty when pending Tier 3 materialisation).
    pub missing_store_paths: Vec<String>,
    /// True when the package lives in (or will be materialized into) an unprivileged user store
    /// and requires an overlayfs mount over `store_prefix` at execution time.
    #[serde(default)]
    pub needs_overlay: bool,
    /// Unprivileged user-store directory backing this package when `needs_overlay` is true.
    #[serde(default)]
    pub overlay_store_dir: Option<PathBuf>,
}

/// Summary returned by [`sync_nixpkgs_index`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NixpkgsIndexSyncReport {
    /// Path to the updated persistent nixpkgs index JSON file.
    pub index_path: PathBuf,
    /// Target system triple for this index.
    pub system: String,
    /// Number of entries seeded from OnixOS / structured catalog JSON files.
    pub seeded_from_catalogs: usize,
    /// Number of attributes freshly resolved via live Hydra queries.
    pub resolved_from_hydra: usize,
    /// Attributes that failed resolution (`(attr, error_message)`).
    pub failed_attrs: Vec<(String, String)>,
    /// Total number of package entries persisted in `index_path`.
    pub total_entries: usize,
}

/// Summary returned by [`materialize_adhoc_packages_sync`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdhocMaterializeReport {
    /// Logical store paths (`<store_prefix>/<hash>-<name>`) newly downloaded and materialized
    /// (including missing transitive closure members).
    pub newly_materialized: Vec<String>,
    /// Count of closure members skipped because they already existed in `store_prefix` or
    /// `user_store_dir`.
    pub skipped_already_present: usize,
    /// Requested store paths that remain unresolved after materialisation attempts.
    pub unresolved: Vec<String>,
    /// True when one or more packages live in or were materialized into `user_store_dir`
    /// and require an overlayfs mount over `store_prefix` during execution.
    pub used_user_store_overlay: bool,
    /// Physical target directory where newly materialized paths were written.
    pub target_dir: PathBuf,
}

/// Return the default unprivileged user-store directory:
/// `${MANTLE_USER_STORE:-${XDG_DATA_HOME:-$HOME/.local/share}/mantle/user-store}`.
pub fn default_user_store_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("MANTLE_USER_STORE")
        && !override_dir.trim().is_empty()
    {
        return PathBuf::from(override_dir.trim());
    }
    if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME")
        && !xdg_data.trim().is_empty()
    {
        return PathBuf::from(xdg_data.trim()).join("mantle").join("user-store");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home.trim()).join(".local").join("share").join("mantle").join("user-store");
    }
    std::env::temp_dir().join("mantle-user-store")
}

/// Safely probe whether the current user can create entries inside `store_prefix`
/// without leaving any files behind.
///
/// If `store_prefix` does not exist yet, probes the nearest existing ancestor directory.
pub fn is_store_dir_writable(store_prefix: &Path) -> bool {
    let probe_dir = if store_prefix.is_dir() {
        store_prefix.to_path_buf()
    } else if store_prefix.exists() {
        return false;
    } else {
        let mut cursor = store_prefix.parent();
        let mut found = None;
        while let Some(dir) = cursor {
            if dir.is_dir() {
                found = Some(dir.to_path_buf());
                break;
            }
            if dir.exists() {
                return false;
            }
            cursor = dir.parent();
        }
        let Some(ancestor) = found else {
            return false;
        };
        ancestor
    };

    tempfile::Builder::new().prefix(".mantle-write-probe-").tempfile_in(&probe_dir).is_ok()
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
        return Err(RunError::Eval(format!("package specification exceeds maximum length of {MAX_SPEC_BYTES} bytes")));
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
/// - `MANTLE_SUBSTITUTERS` / `MANTLE_TRUSTED_PUBLIC_KEYS` / `/etc/nix/nix.conf`
/// - `MANTLE_HYDRA_URL` (defaulting to `https://hydra.nixos.org`)
/// - `MANTLE_USER_STORE` (defaulting to `${XDG_DATA_HOME:-$HOME/.local/share}/mantle/user-store`).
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

    let cache_index_path = default_user_index_cache_path(system);
    if let Some(ref user_index) = cache_index_path
        && seen_paths.insert(user_index.clone())
    {
        index_paths.push(user_index.clone());
    }

    for system_index in ["/etc/onixos/packages.json", "/etc/mantle/nixpkgs-index.json"] {
        let pb = PathBuf::from(system_index);
        if seen_paths.insert(pb.clone()) {
            index_paths.push(pb);
        }
    }

    let (substituters, trusted_public_keys) = default_substituters_and_trusted_keys();
    let offline = std::env::var("MANTLE_OFFLINE").ok().is_some_and(|v| {
        let t = v.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("0") && !t.eq_ignore_ascii_case("false")
    });
    let hydra_base_url = std::env::var("MANTLE_HYDRA_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_HYDRA_BASE_URL.to_string());

    AdhocResolveOptions {
        store_prefix: store_prefix.trim_end_matches('/').to_string(),
        system: system.to_string(),
        index_paths,
        substituters,
        trusted_public_keys,
        offline,
        hydra_base_url,
        user_store_dir: default_user_store_dir(),
        cache_index_path,
    }
}

/// Resolve one or more [`AdhocPkgRequest`] items across all three zero-Nix tiers:
/// 1. Structured JSON index lookup (checking `store_prefix` and `user_store_dir`),
/// 2. Live store directory scan across BOTH `store_prefix` and `user_store_dir`,
/// 3. Live Hydra resolution (`hydra.nixos.org`) with atomic local index cache upsert.
///
/// When a spec names a *binary* rather than an attribute (e.g. `nixpkgs#rg`) and Tiers 1-2
/// miss, the offline nix-index ([`crate::nix_index_db`], `MANTLE_NIX_INDEX_DB` or
/// `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/nix-index/<system>.json`) maps it to the
/// providing attribute (`ripgrep`) and pins `binary = "rg"` before Tier 3 is attempted.
pub fn resolve_adhoc_packages(
    specs: &[AdhocPkgRequest],
    opts: &AdhocResolveOptions,
) -> Result<Vec<ResolvedAdhocPkg>, RunError> {
    resolve_adhoc_packages_with_nix_index(specs, opts, None)
}

/// [`resolve_adhoc_packages`] with an explicit nix-index path (`None` uses the default
/// `MANTLE_NIX_INDEX_DB` / XDG cache location plus built-in aliases).
pub fn resolve_adhoc_packages_with_nix_index(
    specs: &[AdhocPkgRequest],
    opts: &AdhocResolveOptions,
    nix_index_path: Option<&Path>,
) -> Result<Vec<ResolvedAdhocPkg>, RunError> {
    if opts.store_prefix.is_empty() || !opts.store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!(
            "invalid store_prefix '{}': must be an absolute path",
            opts.store_prefix
        )));
    }
    validate_system_triple(&opts.system)?;
    for spec in specs {
        validate_package_attr(&spec.attr, &spec.attr)?;
        if let Some(bin) = &spec.binary {
            validate_binary_name(bin)?;
        }
    }

    let store_prefix = opts.store_prefix.trim_end_matches('/');
    let store_writable = is_store_dir_writable(Path::new(store_prefix));
    let index_entries = load_merged_package_indexes(&opts.index_paths, &opts.system)?;
    let mut store_scan_cache: Option<Vec<StoreScanEntry>> = None;
    let mut resolved = Vec::with_capacity(specs.len());

    for original_spec in specs {
        // Binary-name fallback via the offline nix-index (`rg` -> `ripgrep`).
        let alias = nix_index_alias_for(original_spec, opts, &index_entries, &mut store_scan_cache, nix_index_path);
        let aliased_spec;
        let spec = match alias {
            Some(NixIndexAlias {
                spec: alias_spec,
                local_store_path: Some((logical_path, overlay)),
            }) => {
                resolved.push(ResolvedAdhocPkg {
                    attr: alias_spec.attr,
                    store_path: logical_path,
                    main_program: None,
                    binary: alias_spec.binary,
                    tier: AdhocResolutionTier::LiveStoreScan,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                    needs_overlay: overlay.is_some(),
                    overlay_store_dir: overlay,
                });
                continue;
            }
            Some(NixIndexAlias {
                spec: alias_spec,
                local_store_path: None,
            }) => {
                aliased_spec = alias_spec;
                &aliased_spec
            }
            None => original_spec,
        };
        // Tier 1: Structured index lookup.
        if let Some(indexed) = index_entries.get(&spec.attr) {
            let local_path = map_store_path_to_prefix(&indexed.store_path, store_prefix);
            let direct_path = PathBuf::from(&indexed.store_path);
            let user_store_path = store_path_in_user_store(&local_path, &opts.user_store_dir);

            if local_path.exists() {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: local_path,
                    main_program: indexed.main_program.clone(),
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::StructuredIndex,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                    needs_overlay: false,
                    overlay_store_dir: None,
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
                    needs_overlay: false,
                    overlay_store_dir: None,
                });
                continue;
            }
            if user_store_path.as_ref().is_some_and(|p| p.exists()) {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: local_path,
                    main_program: indexed.main_program.clone(),
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::StructuredIndex,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                    needs_overlay: true,
                    overlay_store_dir: Some(opts.user_store_dir.clone()),
                });
                continue;
            }

            // Index resolved a store path not yet on disk -> pending substituter materialisation.
            if !opts.offline {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: local_path,
                    main_program: indexed.main_program.clone(),
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::SubstituterPending,
                    materialized: false,
                    missing_store_paths: vec![indexed.store_path.clone()],
                    needs_overlay: !store_writable,
                    overlay_store_dir: if store_writable {
                        None
                    } else {
                        Some(opts.user_store_dir.clone())
                    },
                });
                continue;
            }
            // If offline, fall through to Tier 2 live store scan in case another
            // version of the package is already present in the local or user store.
        }

        // Tier 2: Live store directory scan across BOTH `store_prefix` AND `user_store_dir`.
        let entries = store_scan_entries_cached(&mut store_scan_cache, store_prefix, &opts.user_store_dir);

        if let Some(best) = select_best_store_candidate(&spec.attr, entries) {
            let (logical_store_path, needs_overlay, overlay_store_dir) = if best.from_user_store {
                (PathBuf::from(store_prefix).join(&best.basename), true, Some(opts.user_store_dir.clone()))
            } else {
                (best.full_path.clone(), false, None)
            };
            resolved.push(ResolvedAdhocPkg {
                attr: spec.attr.clone(),
                store_path: logical_store_path,
                main_program: None,
                binary: spec.binary.clone(),
                tier: AdhocResolutionTier::LiveStoreScan,
                materialized: true,
                missing_store_paths: Vec::new(),
                needs_overlay,
                overlay_store_dir,
            });
            continue;
        }

        // Tier 3: Live Hydra Nixpkgs resolution + atomic persistent local index cache upsert.
        if !opts.offline && !opts.hydra_base_url.trim().is_empty() {
            let hydra_store_path =
                query_hydra_nixpkgs_attr(&opts.hydra_base_url, &spec.attr, &opts.system, store_prefix)?;

            if let Some(cache_path) = effective_cache_index_path(opts) {
                let _ =
                    upsert_local_nixpkgs_index_entry(&cache_path, &opts.system, &spec.attr, &hydra_store_path, None);
            }

            let local_path = map_store_path_to_prefix(&hydra_store_path, store_prefix);
            let direct_path = PathBuf::from(&hydra_store_path);
            let user_store_path = store_path_in_user_store(&local_path, &opts.user_store_dir);

            if local_path.exists() {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: local_path,
                    main_program: None,
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::HydraLive,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                    needs_overlay: false,
                    overlay_store_dir: None,
                });
                continue;
            }
            if direct_path != local_path && direct_path.exists() {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: direct_path,
                    main_program: None,
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::HydraLive,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                    needs_overlay: false,
                    overlay_store_dir: None,
                });
                continue;
            }
            if user_store_path.as_ref().is_some_and(|p| p.exists()) {
                resolved.push(ResolvedAdhocPkg {
                    attr: spec.attr.clone(),
                    store_path: local_path,
                    main_program: None,
                    binary: spec.binary.clone(),
                    tier: AdhocResolutionTier::HydraLive,
                    materialized: true,
                    missing_store_paths: Vec::new(),
                    needs_overlay: true,
                    overlay_store_dir: Some(opts.user_store_dir.clone()),
                });
                continue;
            }

            resolved.push(ResolvedAdhocPkg {
                attr: spec.attr.clone(),
                store_path: local_path,
                main_program: None,
                binary: spec.binary.clone(),
                tier: AdhocResolutionTier::HydraLive,
                materialized: false,
                missing_store_paths: vec![hydra_store_path],
                needs_overlay: !store_writable,
                overlay_store_dir: if store_writable {
                    None
                } else {
                    Some(opts.user_store_dir.clone())
                },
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

/// Synchronize the persistent local nixpkgs index JSON
/// (`${XDG_CACHE_HOME:-$HOME/.cache}/mantle/nixpkgs-index/<system>.json`
/// or `opts.cache_index_path`) by seeding from any provided OnixOS / structured `*-packages.json`
/// catalogs (plus `/etc/onixos/packages.json` when present) and resolving any requested `attrs`
/// live from Hydra.
pub fn sync_nixpkgs_index(
    system: &str,
    attrs: &[String],
    extra_catalogs: &[PathBuf],
    opts: &AdhocResolveOptions,
) -> Result<NixpkgsIndexSyncReport, RunError> {
    validate_system_triple(system)?;
    let store_prefix = opts.store_prefix.trim_end_matches('/');
    if store_prefix.is_empty() || !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!(
            "invalid store_prefix '{}': must be an absolute path",
            opts.store_prefix
        )));
    }

    let index_path =
        opts.cache_index_path.clone().or_else(|| default_user_index_cache_path(system)).ok_or_else(|| {
            RunError::Internal(
                "cannot determine local nixpkgs index cache path (set XDG_CACHE_HOME or HOME)".to_string(),
            )
        })?;

    let mut merged: BTreeMap<String, IndexedPkgEntry> = if index_path.is_file() {
        load_merged_package_indexes(std::slice::from_ref(&index_path), system)?
    } else {
        BTreeMap::new()
    };

    let mut catalog_paths: Vec<PathBuf> = extra_catalogs.to_vec();
    let default_onixos_catalog = PathBuf::from("/etc/onixos/packages.json");
    if default_onixos_catalog.is_file() && !catalog_paths.contains(&default_onixos_catalog) {
        catalog_paths.push(default_onixos_catalog);
    }

    let mut seeded_from_catalogs: usize = 0;
    for catalog in &catalog_paths {
        if !catalog.is_file() {
            continue;
        }
        let parsed = load_merged_package_indexes(std::slice::from_ref(catalog), system)?;
        for (attr, entry) in parsed {
            merged.insert(attr, entry);
            seeded_from_catalogs = seeded_from_catalogs.saturating_add(1);
        }
    }

    let mut resolved_from_hydra: usize = 0;
    let mut failed_attrs: Vec<(String, String)> = Vec::new();

    for raw_attr in attrs {
        let parsed_spec = match parse_package_spec(raw_attr) {
            Ok(spec) => spec,
            Err(err) => {
                failed_attrs.push((raw_attr.clone(), err.message().to_string()));
                continue;
            }
        };
        if opts.offline {
            if !merged.contains_key(&parsed_spec.attr) {
                failed_attrs.push((parsed_spec.attr, "offline mode enabled; cannot query Hydra".to_string()));
            }
            continue;
        }
        match query_hydra_nixpkgs_attr(&opts.hydra_base_url, &parsed_spec.attr, system, store_prefix) {
            Ok(store_path) => {
                let existing_main_program = merged.get(&parsed_spec.attr).and_then(|e| e.main_program.clone());
                merged.insert(parsed_spec.attr, IndexedPkgEntry {
                    store_path,
                    main_program: existing_main_program,
                });
                resolved_from_hydra = resolved_from_hydra.saturating_add(1);
            }
            Err(err) => {
                failed_attrs.push((parsed_spec.attr, err.message().to_string()));
            }
        }
    }

    write_local_nixpkgs_index(&index_path, system, &merged)?;

    Ok(NixpkgsIndexSyncReport {
        index_path,
        system: system.to_string(),
        seeded_from_catalogs,
        resolved_from_hydra,
        failed_attrs,
        total_entries: merged.len(),
    })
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

/// Upper bound for a dedicated store runtime to finish in-flight `redb` blocking work
/// (WAL flush / final commit) during shutdown.
const STORE_RUNTIME_SHUTDOWN_TIMEOUT_SECS: u64 = 30;
const REDB_MAGIC: [u8; 9] = [b'r', b'e', b'd', b'b', 0x1A, 0x0A, 0xA9, 0x0D, 0x0A];
const REDB_GOD_BYTE_OFFSET: usize = 9;
const REDB_RECOVERY_REQUIRED_BIT: u8 = 0b10;
const REDB_STATE_FILES: &[&str] = &["pathinfo.redb", "directories.redb"];

/// Return the persistent `crunch_store` state directory backing an unprivileged user store
/// (`<user_store_dir>/../.mantle-user-store-state/<blake3(store_prefix \0 user_store_dir)[..16]>`),
/// matching the layout used by ad-hoc / devShell delta materialisation.
pub fn user_store_state_dir(store_prefix: &str, user_store_dir: &Path) -> PathBuf {
    let prefix = store_prefix.trim_end_matches('/');
    let state_key = blake3::hash(format!("{prefix}\0{}", user_store_dir.display()).as_bytes()).to_hex().to_string();
    let parent = user_store_dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("/tmp"));
    parent.join(".mantle-user-store-state").join(&state_key[..16])
}

/// True when `path` is a `redb` database whose header still carries the
/// "recovery required" flag, i.e. the last writer did not shut it down cleanly and the next
/// open will log `Database ... not shutdown cleanly. Repairing`.
pub fn redb_needs_repair(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; REDB_GOD_BYTE_OFFSET + 1];
    if file.read_exact(&mut header).is_err() || header[..REDB_MAGIC.len()] != REDB_MAGIC {
        return false;
    }
    header[REDB_GOD_BYTE_OFFSET] & REDB_RECOVERY_REQUIRED_BIT != 0
}

/// List every `crunch_store` `redb` database under `state_dir` that was not shut down cleanly.
pub fn redb_files_needing_repair(state_dir: &Path) -> Vec<PathBuf> {
    REDB_STATE_FILES
        .iter()
        .map(|name| state_dir.join(name))
        .filter(|path| redb_needs_repair(path))
        .collect()
}

/// Open a [`StoreHandle`] for `config` on a dedicated OS thread + current-thread tokio
/// runtime, run `op` with ownership of the handle, then tear everything down
/// deterministically before returning:
///
/// 1. the handle is moved into `op`, so it (and every `redb::Database` it owns) is dropped as soon
///    as `op`'s future completes, even on error;
/// 2. the runtime is shut down with [`tokio::runtime::Runtime::shutdown_timeout`], which waits for
///    in-flight `spawn_blocking` `redb` commits to finish;
/// 3. the worker thread is joined, so no store state outlives this call (safe to `exec()` or
///    `std::process::exit` immediately afterwards).
///
/// Works both from synchronous code and from inside an existing tokio runtime. `T` must
/// not retain store services (`Arc<dyn PathInfoService>` etc.).
pub fn run_with_store_handle_blocking<T, F, Fut>(config: crunch_store::StoreConfig, op: F) -> Result<T, RunError>
where
    T: Send + 'static,
    F: FnOnce(StoreHandle) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, RunError>> + 'static,
{
    let worker = std::thread::Builder::new()
        .name("mantle-store-handle".to_string())
        .spawn(move || -> Result<T, RunError> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| RunError::Internal(format!("creating store runtime: {err}")))?;
            let result = rt.block_on(async move {
                let handle = StoreHandle::open(config)
                    .await
                    .map_err(|err| RunError::Internal(format!("opening store handle: {err}")))?;
                op(handle).await
            });
            rt.shutdown_timeout(Duration::from_secs(STORE_RUNTIME_SHUTDOWN_TIMEOUT_SECS));
            result
        })
        .map_err(|err| RunError::Internal(format!("spawning store runtime thread: {err}")))?;
    worker.join().map_err(|_| RunError::Internal("store runtime thread panicked".to_string()))?
}

/// Synchronously materialize all missing ad-hoc packages and their **missing transitive closures**
/// from configured substituters (with Ed25519 signature verification), skipping any closure path
/// that already exists on disk in `opts.store_prefix` OR `opts.user_store_dir`.
///
/// When `opts.store_prefix` is writable, paths are installed directly into `opts.store_prefix`.
/// When `opts.store_prefix` is read-only (e.g. `/nix/store` `0:30000 1775`), only the minimal
/// missing delta is materialized into `opts.user_store_dir` and `used_user_store_overlay` is set
/// to `true`.
///
/// The delta pull runs on a dedicated scoped OS thread whose tokio runtime and every
/// `StoreHandle` / `redb::Database` it opens are fully dropped and joined before this function
/// returns, so callers may `exec()` straight into the package without leaving the user-store
/// `redb` state flagged "not shutdown cleanly".
pub fn materialize_adhoc_packages_sync(
    pkgs: &mut [ResolvedAdhocPkg],
    opts: &AdhocResolveOptions,
) -> Result<AdhocMaterializeReport, RunError> {
    let store_prefix = opts.store_prefix.trim_end_matches('/');
    if store_prefix.is_empty() || !store_prefix.starts_with('/') {
        return Err(RunError::Internal(format!(
            "invalid store_prefix '{}': must be an absolute path",
            opts.store_prefix
        )));
    }

    let missing = collect_missing_store_paths(pkgs);
    let any_already_overlay = pkgs.iter().any(|p| p.needs_overlay);
    if missing.is_empty() {
        let target_dir = if any_already_overlay {
            opts.user_store_dir.clone()
        } else {
            PathBuf::from(store_prefix)
        };
        return Ok(AdhocMaterializeReport {
            newly_materialized: Vec::new(),
            skipped_already_present: pkgs.len(),
            unresolved: Vec::new(),
            used_user_store_overlay: any_already_overlay,
            target_dir,
        });
    }

    if opts.offline {
        return Err(RunError::Internal(format!(
            "cannot realise {} missing store path(s) in offline mode",
            missing.len()
        )));
    }
    if opts.substituters.is_empty() {
        return Err(RunError::Internal("cannot realise missing store paths: no substituters configured".to_string()));
    }

    if !is_store_dir_writable(Path::new(store_prefix)) {
        ensure_user_store_dir(&opts.user_store_dir)?;
    }

    let pull_req = DeltaPullRequest {
        requested_paths: &missing,
        store_prefix,
        user_store_dir: Some(opts.user_store_dir.as_path()),
        substituters: &opts.substituters,
        trusted_public_keys: &opts.trusted_public_keys,
        gc_root_dir: None,
        verbose: false,
    };
    let outcome = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("mantle-adhoc-materialise".to_string())
            .spawn_scoped(scope, || pull_missing_store_paths_delta(&pull_req))
            .map_err(|err| RunError::Internal(format!("spawning ad-hoc materialisation thread: {err}")))?
            .join()
            .map_err(|_| RunError::Internal("ad-hoc materialisation thread panicked".to_string()))?
    })?;
    if let Some(preflight_err) = outcome.preflight_error
        && outcome.pulled_paths.is_empty()
    {
        return Err(RunError::Build(format!(
            "substituting ad-hoc package delta closure: multi-cache preflight failed: {preflight_err}"
        )));
    }

    for pkg in pkgs.iter_mut() {
        let user_candidate = store_path_in_user_store(&pkg.store_path, &opts.user_store_dir);
        if pkg.store_path.exists() {
            pkg.materialized = true;
            pkg.needs_overlay = false;
            pkg.overlay_store_dir = None;
            if pkg.tier == AdhocResolutionTier::SubstituterPending {
                pkg.tier = AdhocResolutionTier::StructuredIndex;
            }
            pkg.missing_store_paths.clear();
        } else if user_candidate.as_ref().is_some_and(|p| p.exists()) {
            pkg.materialized = true;
            pkg.needs_overlay = true;
            pkg.overlay_store_dir = Some(opts.user_store_dir.clone());
            if pkg.tier == AdhocResolutionTier::SubstituterPending {
                pkg.tier = AdhocResolutionTier::StructuredIndex;
            }
            pkg.missing_store_paths.clear();
        }
    }

    let mut unresolved = Vec::new();
    for raw_path in &missing {
        let local_path = map_store_path_to_prefix(raw_path, store_prefix);
        let user_candidate = store_path_in_user_store(&local_path, &opts.user_store_dir);
        if !local_path.exists() && !user_candidate.as_ref().is_some_and(|p| p.exists()) {
            unresolved.push(raw_path.clone());
        }
    }

    let used_user_store_overlay = outcome.used_user_store || pkgs.iter().any(|p| p.needs_overlay);
    Ok(AdhocMaterializeReport {
        newly_materialized: outcome.pulled_paths,
        skipped_already_present: outcome.skipped_already_present,
        unresolved,
        used_user_store_overlay,
        target_dir: outcome.target_dir,
    })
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
        return Err(RunError::Internal("cannot realise missing store paths: no substituters configured".to_string()));
    }

    let mut verifying_keys = Vec::with_capacity(opts.trusted_public_keys.len());
    for raw_key in &opts.trusted_public_keys {
        let trimmed = raw_key.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = VerifyingKey::parse(trimmed)
            .map_err(|err| RunError::Internal(format!("invalid trusted public key '{trimmed}': {err}")))?;
        verifying_keys.push(parsed);
    }

    let mut roots = Vec::with_capacity(missing.len());
    for raw_path in &missing {
        let store_path = StorePath::<String>::from_absolute_path_with_prefix(raw_path.as_bytes(), &opts.store_prefix)
            .or_else(|_| StorePath::<String>::from_absolute_path(raw_path.as_bytes()))
            .map_err(|err| {
                RunError::Internal(format!("invalid Nix store path '{raw_path}' for substituter fetch: {err}"))
            })?;
        roots.push(store_path);
    }

    let pull_opts = MultiCachePullOptions {
        cache_urls: opts.substituters.clone(),
        trusted_public_keys: verifying_keys,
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

/// Resolve the executable path inside `<store_path>/bin/` for `mantle run nixpkgs#<pkg>`,
/// checking both `pkg.store_path` and `<user_store_dir>/<basename>` (or `pkg.overlay_store_dir`).
///
/// Returns `(logical_nix_store_bin_path, physical_bin_path)` so under an unprivileged
/// `overlayfs` mount we execute `/nix/store/<hash>-<name>/bin/<prog>` cleanly.
pub fn resolve_adhoc_run_binary_with_overlay(
    pkg: &ResolvedAdhocPkg,
    user_store_dir: Option<&Path>,
) -> Result<(PathBuf, PathBuf), RunError> {
    let effective_user_store = user_store_dir.or(pkg.overlay_store_dir.as_deref());
    let primary_bin_dir = pkg.store_path.join("bin");
    let physical_pkg_root = if primary_bin_dir.is_dir() {
        pkg.store_path.clone()
    } else if let Some(usd) = effective_user_store
        && let Some(candidate) = store_path_in_user_store(&pkg.store_path, usd)
        && candidate.join("bin").is_dir()
    {
        candidate
    } else {
        return Err(RunError::Internal(format!(
            "package '{}' at '{}' does not contain a bin/ directory",
            pkg.attr,
            pkg.store_path.display()
        )));
    };

    let physical_bin = select_binary_in_bin_dir(pkg, &physical_pkg_root.join("bin"))?;
    let bin_name = physical_bin.file_name().ok_or_else(|| {
        RunError::Internal(format!(
            "resolved binary '{}' for package '{}' has no filename",
            physical_bin.display(),
            pkg.attr
        ))
    })?;
    let logical_bin = pkg.store_path.join("bin").join(bin_name);
    Ok((logical_bin, physical_bin))
}

/// Resolve the executable path inside `<store_path>/bin/` for `mantle run nixpkgs#<pkg>`.
///
/// Lookup priority:
/// 1. Explicit `pkg.binary` override (errors immediately if specified and missing),
/// 2. Index metadata `pkg.main_program`,
/// 3. `<store_path>/bin/<pkg.attr>` (or last dot-segment for nested attrs),
/// 4. Unique executable in `<store_path>/bin/` if there is exactly one.
pub fn resolve_adhoc_run_binary(pkg: &ResolvedAdhocPkg) -> Result<PathBuf, RunError> {
    let (logical_bin, physical_bin) = resolve_adhoc_run_binary_with_overlay(pkg, pkg.overlay_store_dir.as_deref())?;
    if pkg.store_path.join("bin").is_dir() {
        Ok(logical_bin)
    } else {
        Ok(physical_bin)
    }
}

fn select_binary_in_bin_dir(pkg: &ResolvedAdhocPkg, bin_dir: &Path) -> Result<PathBuf, RunError> {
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
    let read_dir =
        fs::read_dir(bin_dir).map_err(|err| RunError::Internal(format!("reading '{}': {err}", bin_dir.display())))?;
    for item in read_dir.take(MAX_BIN_SCAN_ENTRIES) {
        let entry =
            item.map_err(|err| RunError::Internal(format!("reading entry in '{}': {err}", bin_dir.display())))?;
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

fn ensure_user_store_dir(dir: &Path) -> Result<(), RunError> {
    fs::create_dir_all(dir).map_err(|err| {
        RunError::Internal(format!("creating unprivileged user-store directory '{}': {err}", dir.display()))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| {
            RunError::Internal(format!("setting 0700 permissions on user-store '{}': {err}", dir.display()))
        })?;
    }
    Ok(())
}

/// Environment inheritance mode for [`exec_in_user_store_overlay_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayEnvMode {
    /// Inherit the parent process environment and overlay `env` entries on top.
    #[default]
    Inherit,
    /// Clear the parent process environment before inserting `env` entries.
    Clear,
}

/// Standard I/O configuration for [`exec_in_user_store_overlay_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayStdioMode {
    /// Inherit the parent's stdin/stdout/stderr (interactive shells and hooks).
    #[default]
    Inherit,
    /// Redirect stdin/stdout/stderr to `/dev/null` (headless background captures).
    Null,
}

/// Execution options for [`exec_in_user_store_overlay_with_options`].
#[derive(Debug, Clone, Copy, Default)]
pub struct OverlayExecOptions<'a> {
    /// Optional working directory for the child process.
    pub current_dir: Option<&'a Path>,
    /// Environment inheritance behavior.
    pub env_mode: OverlayEnvMode,
    /// Standard I/O handling for the child process.
    pub stdio: OverlayStdioMode,
}

/// Execute `program` with `args` inside a Linux unprivileged user+mount namespace where
/// `overlayfs` overlays `user_store_dir` (read-only) on top of `store_prefix` (e.g. `/nix/store`).
///
/// Preserves the caller's exact `uid`/`gid` (via 1:1 `/proc/self/{uid_map,gid_map}` after writing
/// `"deny\n"` to `/proc/self/setgroups`), controlling TTY, stdin/stdout/stderr, and exact exit code
/// with zero `sudo`, zero `nix-daemon`, and zero `patchelf`.
pub fn exec_in_user_store_overlay(
    user_store_dir: &Path,
    store_prefix: &str,
    program: &Path,
    args: &[OsString],
    env: &BTreeMap<String, String>,
    clear_env: bool,
) -> Result<i32, RunError> {
    let options = OverlayExecOptions {
        current_dir: None,
        env_mode: if clear_env {
            OverlayEnvMode::Clear
        } else {
            OverlayEnvMode::Inherit
        },
        stdio: OverlayStdioMode::Inherit,
    };
    exec_in_user_store_overlay_with_options(user_store_dir, store_prefix, program, args, env, options)
}

/// Execute `program` inside an unprivileged Linux `overlayfs` user+mount namespace with explicit
/// working-directory, environment-inheritance, and stdio controls.
#[cfg(target_os = "linux")]
pub fn exec_in_user_store_overlay_with_options(
    user_store_dir: &Path,
    store_prefix: &str,
    program: &Path,
    args: &[OsString],
    env: &BTreeMap<String, String>,
    options: OverlayExecOptions<'_>,
) -> Result<i32, RunError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::process::Stdio;

    let store_prefix_trimmed = store_prefix.trim_end_matches('/');
    if store_prefix_trimmed.is_empty() || !store_prefix_trimmed.starts_with('/') {
        return Err(RunError::Internal(format!("overlay store_prefix must be an absolute path, got '{store_prefix}'")));
    }
    if store_prefix_trimmed.contains([',', ':', '\0']) {
        return Err(RunError::Internal(format!(
            "overlay store_prefix '{store_prefix_trimmed}' contains disallowed mount option characters"
        )));
    }
    if !Path::new(store_prefix_trimmed).is_dir() {
        return Err(RunError::Internal(format!(
            "overlay mountpoint '{store_prefix_trimmed}' does not exist as a directory"
        )));
    }
    if !user_store_dir.is_dir() {
        return Err(RunError::Internal(format!(
            "user_store_dir '{}' does not exist as a directory",
            user_store_dir.display()
        )));
    }

    let canonical_user_store = fs::canonicalize(user_store_dir).unwrap_or_else(|_| user_store_dir.to_path_buf());
    let user_store_str = canonical_user_store.to_string_lossy();
    if user_store_str.is_empty() || user_store_str.contains([',', ':', '\0']) {
        return Err(RunError::Internal(format!(
            "user_store_dir '{}' contains disallowed overlayfs option characters",
            canonical_user_store.display()
        )));
    }

    // Pre-compute every byte buffer and CString in the parent BEFORE fork() so `pre_exec`
    // performs zero heap allocations and only async-signal-safe syscalls.
    // SAFETY: `geteuid` and `getegid` are thread-safe read-only POSIX syscalls.
    let uid = unsafe { libc::geteuid() };
    // SAFETY: `getegid` is a thread-safe read-only POSIX syscall.
    let gid = unsafe { libc::getegid() };

    let setgroups_bytes: Vec<u8> = b"deny\n".to_vec();
    let uid_map_bytes: Vec<u8> = format!("{uid} {uid} 1\n").into_bytes();
    let gid_map_bytes: Vec<u8> = format!("{gid} {gid} 1\n").into_bytes();

    let setgroups_path = CString::new("/proc/self/setgroups")
        .map_err(|err| RunError::Internal(format!("encoding /proc/self/setgroups: {err}")))?;
    let uid_map_path = CString::new("/proc/self/uid_map")
        .map_err(|err| RunError::Internal(format!("encoding /proc/self/uid_map: {err}")))?;
    let gid_map_path = CString::new("/proc/self/gid_map")
        .map_err(|err| RunError::Internal(format!("encoding /proc/self/gid_map: {err}")))?;
    let fs_type =
        CString::new("overlay").map_err(|err| RunError::Internal(format!("encoding overlay fs type: {err}")))?;
    let target_cstr = CString::new(store_prefix_trimmed.as_bytes())
        .map_err(|err| RunError::Internal(format!("encoding overlay target: {err}")))?;
    let mount_opts = CString::new(format!("lowerdir={user_store_str}:{store_prefix_trimmed}").as_bytes())
        .map_err(|err| RunError::Internal(format!("encoding overlay mount options: {err}")))?;

    let effective_program = resolve_overlay_program_path(program, store_prefix_trimmed, &canonical_user_store, env);
    if effective_program.as_os_str().as_bytes().contains(&0) {
        return Err(RunError::Internal("overlay program path contains NUL byte".to_string()));
    }

    let mut cmd = Command::new(&effective_program);
    cmd.args(args);
    if let Some(dir) = options.current_dir {
        cmd.current_dir(dir);
    }
    if matches!(options.env_mode, OverlayEnvMode::Clear) {
        cmd.env_clear();
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    if matches!(options.stdio, OverlayStdioMode::Null) {
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    }

    // SAFETY: The closure runs in the forked child before `execve` and invokes only
    // async-signal-safe libc syscalls (`unshare`, `open`, `write`, `close`, `mount`)
    // operating on pre-allocated `CString` / `Vec<u8>` buffers captured from the parent.
    unsafe {
        cmd.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            write_proc_file_raw(&setgroups_path, &setgroups_bytes, true)?;
            write_proc_file_raw(&uid_map_path, &uid_map_bytes, false)?;
            write_proc_file_raw(&gid_map_path, &gid_map_bytes, false)?;
            if libc::mount(
                fs_type.as_ptr(),
                target_cstr.as_ptr(),
                fs_type.as_ptr(),
                libc::MS_RDONLY,
                mount_opts.as_ptr().cast(),
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let status = cmd.status().map_err(|err| {
        RunError::Internal(format!(
            "executing '{}' inside unprivileged overlayfs on '{store_prefix_trimmed}': {err}",
            effective_program.display()
        ))
    })?;

    if let Some(code) = status.code() {
        Ok(code)
    } else if let Some(signal) = status.signal() {
        Ok(128i32.saturating_add(signal))
    } else {
        Ok(1)
    }
}

#[cfg(not(target_os = "linux"))]
pub fn exec_in_user_store_overlay_with_options(
    _user_store_dir: &Path,
    _store_prefix: &str,
    _program: &Path,
    _args: &[OsString],
    _env: &BTreeMap<String, String>,
    _options: OverlayExecOptions<'_>,
) -> Result<i32, RunError> {
    Err(RunError::Internal(
        "unprivileged user-store overlayfs execution is only supported on Linux".to_string(),
    ))
}

#[cfg(target_os = "linux")]
fn write_proc_file_raw(path: &std::ffi::CStr, data: &[u8], ignore_enoent: bool) -> std::io::Result<()> {
    // SAFETY: `open`, `write`, `close` are async-signal-safe POSIX syscalls operating on
    // valid NUL-terminated C strings and slices pre-allocated before `fork()`.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if ignore_enoent && err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }

    let mut written: usize = 0;
    let mut write_err: Option<std::io::Error> = None;
    while written < data.len() {
        // SAFETY: `fd` is an open file descriptor and `data[written..]` is valid readable memory.
        let rc = unsafe { libc::write(fd, data.as_ptr().add(written).cast(), data.len().saturating_sub(written)) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            write_err = Some(err);
            break;
        }
        if rc == 0 {
            write_err = Some(std::io::Error::new(std::io::ErrorKind::WriteZero, "short write to proc file"));
            break;
        }
        written = written.saturating_add(usize::try_from(rc).unwrap_or(0));
    }

    // SAFETY: `fd` is an open file descriptor owned by this function.
    let _ = unsafe { libc::close(fd) };
    match write_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn resolve_overlay_program_path(
    program: &Path,
    store_prefix: &str,
    user_store_dir: &Path,
    env: &BTreeMap<String, String>,
) -> PathBuf {
    if program.is_absolute() || program.components().count() != 1 {
        return program.to_path_buf();
    }
    let Some(prog_name) = program.file_name() else {
        return program.to_path_buf();
    };
    let path_var = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
    let prefix_with_slash = format!("{store_prefix}/");
    for entry in path_var.split(':').filter(|s| !s.is_empty()) {
        if let Some(rel) = entry.strip_prefix(&prefix_with_slash) {
            let physical = user_store_dir.join(rel).join(prog_name);
            if is_executable_file(&physical) {
                return Path::new(entry).join(prog_name);
            }
        }
    }
    program.to_path_buf()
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
    let valid = flake_ref
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'/' | b'+'));
    if !valid {
        return Err(RunError::Eval(format!("invalid flake reference '{flake_ref}' in '{full_raw}'")));
    }
    Ok(())
}

fn validate_output_selector(output: &str, full_raw: &str) -> Result<(), RunError> {
    if output.is_empty() || output.starts_with('-') || output.starts_with('.') {
        return Err(RunError::Eval(format!("invalid output selector '^{output}' in '{full_raw}'")));
    }
    let valid = output.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid {
        return Err(RunError::Eval(format!("invalid output selector '^{output}' in '{full_raw}'")));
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
        return Err(RunError::Eval(format!("invalid package attribute '{attr}' in '{full_raw}'")));
    }
    if attr.contains('/') || attr.contains('\\') {
        return Err(RunError::Eval(format!(
            "invalid package attribute '{attr}' in '{full_raw}': path separators are forbidden"
        )));
    }
    let valid = attr.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'));
    if !valid {
        return Err(RunError::Eval(format!("invalid package attribute '{attr}' in '{full_raw}'")));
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

fn validate_system_triple(system: &str) -> Result<(), RunError> {
    if system.is_empty() || system.len() > MAX_SYSTEM_BYTES {
        return Err(RunError::Eval(format!(
            "invalid system '{system}': must be between 1 and {MAX_SYSTEM_BYTES} bytes"
        )));
    }
    let valid = system.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !valid || system.starts_with('-') {
        return Err(RunError::Eval(format!("invalid system triple '{system}'")));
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
                return Err(RunError::Internal(format!("inspecting package index '{}': {err}", path.display())));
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
    let root: serde_json::Value = serde_json::from_str(raw)
        .map_err(|err| RunError::Eval(format!("parsing package index JSON '{}': {err}", source_path.display())))?;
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
// Tier 2: Live store directory scan (primary store + unprivileged user-store)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StoreScanEntry {
    basename: String,
    pkg_part: String,
    full_path: PathBuf,
    has_bin_dir: bool,
    from_user_store: bool,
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

fn scan_store_entries_with_user_store(store_dir: &Path, user_store_dir: &Path) -> Vec<StoreScanEntry> {
    let mut entries = scan_single_store_dir(store_dir, false);
    if user_store_dir != store_dir && user_store_dir.is_dir() {
        let mut seen_basenames: BTreeSet<String> = entries.iter().map(|e| e.basename.clone()).collect();
        for entry in scan_single_store_dir(user_store_dir, true) {
            if seen_basenames.insert(entry.basename.clone()) {
                entries.push(entry);
            }
        }
    }
    entries
}

fn scan_single_store_dir(store_dir: &Path, from_user_store: bool) -> Vec<StoreScanEntry> {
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
            from_user_store,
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

/// Return the `<name>` part of a valid `<32-char-nixbase32>-<name>` store basename.
pub(crate) fn split_store_basename(basename: &str) -> Option<&str> {
    split_valid_nix_store_basename(basename)
}

/// Load `(attr, store_path, main_program)` triples from a structured package catalog
/// (simple mantle nixpkgs index or OnixOS `onixos-host-package-index-v1`) for `system`.
pub(crate) fn load_catalog_attr_entries(
    catalog: &Path,
    system: &str,
) -> Result<Vec<(String, String, Option<String>)>, RunError> {
    Ok(load_merged_package_indexes(std::slice::from_ref(&catalog.to_path_buf()), system)?
        .into_iter()
        .map(|(attr, entry)| (attr, entry.store_path, entry.main_program))
        .collect())
}

fn store_scan_entries_cached<'a>(
    cache: &'a mut Option<Vec<StoreScanEntry>>,
    store_prefix: &str,
    user_store_dir: &Path,
) -> &'a [StoreScanEntry] {
    cache.get_or_insert_with(|| scan_store_entries_with_user_store(Path::new(store_prefix), user_store_dir))
}

/// Binary-name alias produced by the offline nix-index fallback.
struct NixIndexAlias {
    /// Rewritten request (`attr = "ripgrep"`, `binary = Some("rg")`).
    spec: AdhocPkgRequest,
    /// Already-materialized `(logical_store_path, overlay_store_dir)` from the index entry.
    local_store_path: Option<(PathBuf, Option<PathBuf>)>,
}

/// Consult the offline nix-index when `spec.attr` misses Tier 1 and Tier 2 and looks like a
/// binary name provided by a differently named attribute (`rg` -> `ripgrep`).
fn nix_index_alias_for(
    spec: &AdhocPkgRequest,
    opts: &AdhocResolveOptions,
    index_entries: &BTreeMap<String, IndexedPkgEntry>,
    store_scan_cache: &mut Option<Vec<StoreScanEntry>>,
    nix_index_path: Option<&Path>,
) -> Option<NixIndexAlias> {
    if index_entries.contains_key(&spec.attr) || validate_binary_name(&spec.attr).is_err() {
        return None;
    }
    let store_prefix = opts.store_prefix.trim_end_matches('/');
    let entries = store_scan_entries_cached(store_scan_cache, store_prefix, &opts.user_store_dir);
    if select_best_store_candidate(&spec.attr, entries).is_some() {
        return None;
    }

    let matches = crate::nix_index_db::lookup_binary_in_nix_index(&spec.attr, &opts.system, nix_index_path).ok()?;
    let binary = spec.binary.clone().unwrap_or_else(|| spec.attr.clone());
    let candidates: Vec<_> = matches
        .into_iter()
        .filter(|m| m.attr != spec.attr && validate_package_attr(&m.attr, &m.attr).is_ok())
        .collect();

    let local_for = |m: &crate::nix_index_db::NixIndexMatch| -> Option<(PathBuf, Option<PathBuf>)> {
        let raw = m.store_path.as_deref()?;
        let direct = PathBuf::from(raw);
        let mapped = map_store_path_to_prefix(raw, store_prefix);
        let in_user_store = store_path_in_user_store(&mapped, &opts.user_store_dir);
        let has_binary = |root: &Path| is_executable_file(&root.join("bin").join(&binary));
        if direct.starts_with(&opts.user_store_dir) && has_binary(&direct) {
            let basename = direct.file_name()?;
            return Some((PathBuf::from(store_prefix).join(basename), Some(opts.user_store_dir.clone())));
        }
        if has_binary(&mapped) {
            return Some((mapped, None));
        }
        if has_binary(&direct) {
            return Some((direct, None));
        }
        if let Some(user_path) = in_user_store
            && has_binary(&user_path)
        {
            return Some((mapped, Some(opts.user_store_dir.clone())));
        }
        None
    };

    let mut best: Option<NixIndexAlias> = None;
    for candidate in &candidates {
        let local = local_for(candidate);
        let known = local.is_some()
            || index_entries.contains_key(&candidate.attr)
            || select_best_store_candidate(&candidate.attr, entries).is_some();
        let alias = NixIndexAlias {
            spec: AdhocPkgRequest {
                attr: candidate.attr.clone(),
                binary: Some(binary.clone()),
            },
            local_store_path: local,
        };
        if known {
            return Some(alias);
        }
        if best.is_none() {
            best = Some(alias);
        }
    }
    best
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
    let prefix = tail.split(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap_or("");
    parse_pure_semver(prefix).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Tier 3: Live Hydra Nixpkgs resolution & atomic local index cache
// ---------------------------------------------------------------------------

fn build_hydra_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(HYDRA_HTTP_CONNECT_TIMEOUT_SECS)))
        .timeout_global(Some(Duration::from_secs(HYDRA_HTTP_GLOBAL_TIMEOUT_SECS)))
        .http_status_as_error(false)
        .max_redirects(5)
        .build()
        .new_agent()
}

fn query_hydra_nixpkgs_attr(
    hydra_base_url: &str,
    attr: &str,
    system: &str,
    store_prefix: &str,
) -> Result<String, RunError> {
    let base = hydra_base_url.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(RunError::Internal(format!(
            "invalid hydra_base_url '{hydra_base_url}': must use http:// or https://"
        )));
    }
    let _parsed = Url::parse(base)
        .map_err(|err| RunError::Internal(format!("invalid hydra_base_url '{hydra_base_url}': {err}")))?;

    let primary_url = format!("{base}/job/nixos/trunk-combined/nixpkgs.{attr}.{system}/latest");
    let fallback_url = format!("{base}/job/nixpkgs/trunk/{attr}.{system}/latest");

    let agent = build_hydra_http_agent();
    let mut last_err = None;

    for (idx, url) in [primary_url, fallback_url].iter().enumerate() {
        match fetch_hydra_build_json(&agent, url) {
            Ok(Some(json_val)) => {
                if let Some(store_path) = parse_hydra_buildoutputs_path(&json_val, store_prefix)? {
                    return Ok(store_path);
                }
                last_err = Some(format!("Hydra response from '{url}' had no valid buildoutputs.bin/out path"));
            }
            Ok(None) => {
                // HTTP 404: try fallback jobset (`nixpkgs/trunk`) on primary miss.
                last_err = Some(format!("Hydra returned 404 for '{url}'"));
                if idx == 0 {
                    continue;
                }
            }
            Err(err) => {
                last_err = Some(err);
                if idx == 0 {
                    continue;
                }
            }
        }
    }

    Err(RunError::Internal(format!(
        "Hydra resolution failed for '{attr}' ({system}): {}",
        last_err.unwrap_or_else(|| "no matching Hydra job".to_string())
    )))
}

fn fetch_hydra_build_json(agent: &ureq::Agent, url: &str) -> Result<Option<serde_json::Value>, String> {
    let response = agent
        .get(url)
        .header("accept", "application/json")
        .header("user-agent", "mantle-nixpkgs-hydra/0.1")
        .call()
        .map_err(|err| format!("requesting '{url}': {err}"))?;

    let status = response.status().as_u16();
    if status == HTTP_STATUS_NOT_FOUND {
        return Ok(None);
    }
    if status != HTTP_STATUS_OK {
        return Err(format!("requesting '{url}': HTTP {status}"));
    }

    let mut body = Vec::new();
    let read_limit = MAX_HYDRA_RESPONSE_BYTES.saturating_add(1);
    response
        .into_body()
        .with_config()
        .limit(read_limit)
        .reader()
        .read_to_end(&mut body)
        .map_err(|err| format!("reading Hydra body from '{url}': {err}"))?;

    let body_len_u64 = u64::try_from(body.len()).unwrap_or(u64::MAX);
    if body_len_u64 > MAX_HYDRA_RESPONSE_BYTES {
        return Err(format!("Hydra response from '{url}' exceeded {MAX_HYDRA_RESPONSE_BYTES} bytes"));
    }

    let parsed: serde_json::Value =
        serde_json::from_slice(&body).map_err(|err| format!("parsing Hydra JSON from '{url}': {err}"))?;
    Ok(Some(parsed))
}

fn parse_hydra_buildoutputs_path(json: &serde_json::Value, store_prefix: &str) -> Result<Option<String>, RunError> {
    let Some(outputs) = json.get("buildoutputs").and_then(serde_json::Value::as_object) else {
        return Ok(None);
    };
    let bin_path = outputs
        .get("bin")
        .and_then(|v| v.get("path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let out_path = outputs
        .get("out")
        .and_then(|v| v.get("path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Prefer `bin` output when present (multi-output derivations like `jq`, `curl`),
    // otherwise fall back to `out`.
    let Some(selected) = bin_path.or(out_path) else {
        return Ok(None);
    };

    validate_strict_hydra_store_path(selected, store_prefix)?;
    Ok(Some(selected.to_string()))
}

fn validate_strict_hydra_store_path(store_path: &str, store_prefix: &str) -> Result<(), RunError> {
    if store_path.contains('\0') || store_path.contains("..") || store_path.contains('\\') {
        return Err(RunError::Eval(format!("Hydra returned unsafe store path '{store_path}'")));
    }
    let normalized_prefix = format!("{}/", store_prefix.trim_end_matches('/'));
    let basename = store_path
        .strip_prefix(&normalized_prefix)
        .or_else(|| store_path.strip_prefix(NIX_STORE_PREFIX))
        .ok_or_else(|| {
            RunError::Eval(format!(
                "Hydra store path '{store_path}' does not start with '{normalized_prefix}' or '{NIX_STORE_PREFIX}'"
            ))
        })?;

    if basename.contains('/') {
        return Err(RunError::Eval(format!("Hydra store path '{store_path}' contains nested path separators")));
    }
    let Some(pkg_part) = split_valid_nix_store_basename(basename) else {
        return Err(RunError::Eval(format!(
            "Hydra store path '{store_path}' does not have a valid 32-char nixbase32 hash and name"
        )));
    };
    if pkg_part.starts_with('.') || pkg_part.ends_with(".drv") {
        return Err(RunError::Eval(format!("Hydra store path '{store_path}' has disallowed name '{pkg_part}'")));
    }
    let valid_name = pkg_part
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'='));
    if !valid_name {
        return Err(RunError::Eval(format!("Hydra store path '{store_path}' contains invalid store name characters")));
    }
    Ok(())
}

fn upsert_local_nixpkgs_index_entry(
    index_path: &Path,
    system: &str,
    attr: &str,
    store_path: &str,
    main_program: Option<String>,
) -> Result<(), RunError> {
    let mut entries = if index_path.is_file() {
        let index_buf = index_path.to_path_buf();
        load_merged_package_indexes(std::slice::from_ref(&index_buf), system).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let merged_main_program = main_program.or_else(|| entries.get(attr).and_then(|e| e.main_program.clone()));
    entries.insert(attr.to_string(), IndexedPkgEntry {
        store_path: store_path.to_string(),
        main_program: merged_main_program,
    });
    write_local_nixpkgs_index(index_path, system, &entries)
}

fn write_local_nixpkgs_index(
    index_path: &Path,
    system: &str,
    entries: &BTreeMap<String, IndexedPkgEntry>,
) -> Result<(), RunError> {
    let mut packages_obj = serde_json::Map::with_capacity(entries.len());
    for (attr, entry) in entries {
        let mut pkg_obj = serde_json::Map::new();
        pkg_obj.insert("store_path".to_string(), serde_json::Value::String(entry.store_path.clone()));
        if let Some(ref main_prog) = entry.main_program {
            pkg_obj.insert("main_program".to_string(), serde_json::Value::String(main_prog.clone()));
        }
        packages_obj.insert(attr.clone(), serde_json::Value::Object(pkg_obj));
    }

    let doc = serde_json::json!({
        "schema": MANTLE_NIXPKGS_INDEX_SCHEMA,
        "system": system,
        "packages": packages_obj,
    });
    let mut encoded = serde_json::to_vec_pretty(&doc)
        .map_err(|err| RunError::Internal(format!("serializing nixpkgs index '{}': {err}", index_path.display())))?;
    encoded.push(b'\n');

    write_file_atomically(index_path, &encoded, ".nixpkgs-index.tmp.")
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

fn store_path_in_user_store(logical_store_path: &Path, user_store_dir: &Path) -> Option<PathBuf> {
    let basename = logical_store_path.file_name()?;
    if basename.is_empty() {
        return None;
    }
    Some(user_store_dir.join(basename))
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

fn default_user_index_cache_path(system: &str) -> Option<PathBuf> {
    default_xdg_cache_root()
        .map(|cache_root| cache_root.join("mantle").join("nixpkgs-index").join(format!("{system}.json")))
}

fn effective_cache_index_path(opts: &AdhocResolveOptions) -> Option<PathBuf> {
    opts.cache_index_path.clone().or_else(|| default_user_index_cache_path(&opts.system))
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
        assert_eq!(parse_package_spec("ripgrep").unwrap(), AdhocPkgRequest {
            attr: "ripgrep".to_string(),
            binary: None,
        });
        assert_eq!(parse_package_spec("nixpkgs#ripgrep").unwrap(), AdhocPkgRequest {
            attr: "ripgrep".to_string(),
            binary: None,
        });
        assert_eq!(parse_package_spec("nixpkgs#ripgrep^bin").unwrap(), AdhocPkgRequest {
            attr: "ripgrep".to_string(),
            binary: None,
        });
        assert_eq!(parse_package_spec("github:NixOS/nixpkgs#jq").unwrap(), AdhocPkgRequest {
            attr: "jq".to_string(),
            binary: None,
        });
        assert_eq!(parse_package_spec("nixpkgs#legacyPackages.x86_64-linux.fd").unwrap(), AdhocPkgRequest {
            attr: "fd".to_string(),
            binary: None,
        });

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
            assert!(parse_package_spec(bad).is_err(), "expected parse_package_spec({bad:?}) to fail");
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
            trusted_public_keys: Vec::new(),
            offline: false,
            hydra_base_url: String::new(),
            user_store_dir: tmp.path().join("user-store"),
            cache_index_path: None,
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
        assert!(!resolved[0].needs_overlay);
        assert_eq!(resolved[0].store_path, rg_path);
        assert_eq!(resolved[0].main_program.as_deref(), Some("rg"));

        assert_eq!(resolved[1].tier, AdhocResolutionTier::StructuredIndex);
        assert!(resolved[1].materialized);
        assert!(!resolved[1].needs_overlay);
        assert_eq!(resolved[1].store_path, jq_path);

        // Tier 3 pending substituter materialisation
        assert_eq!(resolved[2].tier, AdhocResolutionTier::SubstituterPending);
        assert!(!resolved[2].materialized);
        assert_eq!(resolved[2].missing_store_paths, vec![format!("/nix/store/{HASH_C}-missing-tool-2.0.0")]);
        assert_eq!(collect_missing_store_paths(&resolved), vec![format!("/nix/store/{HASH_C}-missing-tool-2.0.0")]);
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
            trusted_public_keys: Vec::new(),
            offline: true,
            hydra_base_url: String::new(),
            user_store_dir: tmp.path().join("user-store"),
            cache_index_path: None,
        };

        let specs = vec![parse_package_spec("ripgrep").unwrap()];
        let resolved = resolve_adhoc_packages(&specs, &opts).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].tier, AdhocResolutionTier::LiveStoreScan);
        assert!(resolved[0].materialized);
        assert!(!resolved[0].needs_overlay);
        assert_eq!(resolved[0].store_path, expected_rg);
    }

    #[test]
    fn tier2_scans_user_store_dir_marks_needs_overlay_and_resolves_binary_pair() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let user_store = tmp.path().join("user-store");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&user_store).unwrap();

        let basename = format!("{HASH_A}-fastfetch-2.72.0");
        let physical_pkg = create_fake_store_pkg(&user_store, &basename, &["fastfetch"]);

        let opts = AdhocResolveOptions {
            store_prefix: store.to_string_lossy().into_owned(),
            system: "x86_64-linux".to_string(),
            index_paths: Vec::new(),
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            offline: true,
            hydra_base_url: String::new(),
            user_store_dir: user_store.clone(),
            cache_index_path: None,
        };

        let specs = vec![parse_package_spec("nixpkgs#fastfetch").unwrap()];
        let resolved = resolve_adhoc_packages(&specs, &opts).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].tier, AdhocResolutionTier::LiveStoreScan);
        assert!(resolved[0].materialized);
        assert!(resolved[0].needs_overlay);
        assert_eq!(resolved[0].overlay_store_dir.as_deref(), Some(user_store.as_path()));
        assert_eq!(resolved[0].store_path, store.join(&basename));

        let (logical_bin, physical_bin) =
            resolve_adhoc_run_binary_with_overlay(&resolved[0], Some(&user_store)).unwrap();
        assert_eq!(logical_bin, store.join(&basename).join("bin/fastfetch"));
        assert_eq!(physical_bin, physical_pkg.join("bin/fastfetch"));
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
            needs_overlay: false,
            overlay_store_dir: None,
        };
        let jq_pkg = ResolvedAdhocPkg {
            attr: "jq".to_string(),
            store_path: jq_dir.clone(),
            main_program: Some("jq".to_string()),
            binary: None,
            tier: AdhocResolutionTier::StructuredIndex,
            materialized: true,
            missing_store_paths: Vec::new(),
            needs_overlay: false,
            overlay_store_dir: None,
        };
        let multi_pkg = ResolvedAdhocPkg {
            attr: "coreutils".to_string(),
            store_path: multi_dir.clone(),
            main_program: None,
            binary: None,
            tier: AdhocResolutionTier::LiveStoreScan,
            materialized: true,
            missing_store_paths: Vec::new(),
            needs_overlay: false,
            overlay_store_dir: None,
        };

        // Sidecar preserves package order and sets MANTLE_ADHOC_PACKAGES.
        let sidecar = build_adhoc_shell_sidecar(&[rg_pkg.clone(), jq_pkg.clone()]);
        assert_eq!(sidecar.version, 1);
        assert_eq!(sidecar.path_entries, vec![rg_dir.join("bin"), jq_dir.join("bin")]);
        assert_eq!(sidecar.env.get("MANTLE_ADHOC_PACKAGES").map(String::as_str), Some("ripgrep,jq"));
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

    struct LoopbackHydraServer {
        base_url: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl LoopbackHydraServer {
        fn spawn(routes: BTreeMap<String, (u16, Vec<(String, String)>, String)>) -> Self {
            use std::io::BufRead;
            use std::io::BufReader;
            use std::net::TcpListener;
            use std::sync::Arc;
            use std::sync::Mutex;
            use std::sync::atomic::AtomicBool;
            use std::sync::atomic::Ordering;

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_ref = Arc::clone(&stop);
            let requests = Arc::new(Mutex::new(Vec::new()));
            let reqs_ref = Arc::clone(&requests);

            let handle = std::thread::spawn(move || {
                while !stop_ref.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut request_line = String::new();
                            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                                continue;
                            }
                            let path = request_line.split_whitespace().nth(1).unwrap_or("").to_string();
                            let mut saw_accept_json = false;
                            loop {
                                let mut header = String::new();
                                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" || header == "\n"
                                {
                                    break;
                                }
                                if let Some((k, v)) = header.split_once(':')
                                    && k.eq_ignore_ascii_case("accept")
                                    && v.to_ascii_lowercase().contains("application/json")
                                {
                                    saw_accept_json = true;
                                }
                            }
                            reqs_ref.lock().unwrap().push(path.clone());
                            if !saw_accept_json {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 406 Not Acceptable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                let _ = stream.flush();
                                continue;
                            }

                            if let Some((status, extra_headers, body)) = routes.get(&path) {
                                let reason = match *status {
                                    200 => "OK",
                                    302 => "Found",
                                    404 => "Not Found",
                                    _ => "Error",
                                };
                                let mut resp = format!(
                                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                                    body.len()
                                );
                                for (hk, hv) in extra_headers {
                                    resp.push_str(&format!("{hk}: {hv}\r\n"));
                                }
                                resp.push_str("\r\n");
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.write_all(body.as_bytes());
                            } else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                                );
                            }
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("loopback hydra server accept error: {err}"),
                    }
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                requests,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for LoopbackHydraServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Ok(parsed) = Url::parse(&self.base_url)
                && let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default())
            {
                let _ = std::net::TcpStream::connect((host, port));
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn tier3_hydra_live_resolution_caches_index_and_handles_404_fallback_and_bin_output() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let user_store = tmp.path().join("user-store");
        let cache_index = tmp.path().join("cache/mantle/nixpkgs-index/x86_64-linux.json");
        fs::create_dir_all(&store).unwrap();

        let fastfetch_path = format!("/nix/store/{HASH_A}-fastfetch-2.72.0");
        let cowsay_bin_path = format!("/nix/store/{HASH_B}-cowsay-3.8.4-bin");
        let cowsay_out_path = format!("/nix/store/{HASH_C}-cowsay-3.8.4");

        let mut routes = BTreeMap::new();
        // Primary jobset redirects (302) -> /build/101 returning `buildoutputs.out.path`.
        routes.insert(
            "/job/nixos/trunk-combined/nixpkgs.fastfetch.x86_64-linux/latest".to_string(),
            (302, vec![("Location".to_string(), "/build/101".to_string())], String::new()),
        );
        routes.insert(
            "/build/101".to_string(),
            (
                200,
                Vec::new(),
                serde_json::json!({
                    "buildoutputs": {
                        "out": { "path": fastfetch_path }
                    }
                })
                .to_string(),
            ),
        );
        // Primary jobset returns 404 for cowsay -> MUST fall back to `nixpkgs/trunk` and prefer `bin`
        // output!
        routes.insert(
            "/job/nixos/trunk-combined/nixpkgs.cowsay.x86_64-linux/latest".to_string(),
            (404, Vec::new(), "not found".to_string()),
        );
        routes.insert(
            "/job/nixpkgs/trunk/cowsay.x86_64-linux/latest".to_string(),
            (
                200,
                Vec::new(),
                serde_json::json!({
                    "buildoutputs": {
                        "out": { "path": cowsay_out_path },
                        "bin": { "path": cowsay_bin_path }
                    }
                })
                .to_string(),
            ),
        );

        let hydra = LoopbackHydraServer::spawn(routes);

        let opts = AdhocResolveOptions {
            store_prefix: store.to_string_lossy().into_owned(),
            system: "x86_64-linux".to_string(),
            index_paths: vec![cache_index.clone()],
            substituters: vec!["https://cache.nixos.org".to_string()],
            trusted_public_keys: Vec::new(),
            offline: false,
            hydra_base_url: hydra.base_url.clone(),
            user_store_dir: user_store,
            cache_index_path: Some(cache_index.clone()),
        };

        let specs = vec![
            parse_package_spec("nixpkgs#fastfetch").unwrap(),
            parse_package_spec("cowsay").unwrap(),
        ];
        let isolated_nix_index = tmp.path().join("no-ambient-nix-index.json");
        let resolved1 = resolve_adhoc_packages_with_nix_index(&specs, &opts, Some(&isolated_nix_index)).unwrap();
        assert_eq!(resolved1.len(), 2);

        assert_eq!(resolved1[0].tier, AdhocResolutionTier::HydraLive);
        assert!(!resolved1[0].materialized);
        assert_eq!(resolved1[0].missing_store_paths, vec![fastfetch_path.clone()]);

        assert_eq!(resolved1[1].tier, AdhocResolutionTier::HydraLive);
        assert!(!resolved1[1].materialized);
        assert_eq!(resolved1[1].missing_store_paths, vec![cowsay_bin_path.clone()]);

        // Persistent local index cache MUST have been written atomically!
        assert!(cache_index.is_file());
        let req_count_after_first = hydra.requests.lock().unwrap().len();
        assert!(req_count_after_first >= 4);

        // Second invocation MUST hit Tier 1 local cache with ZERO additional Hydra HTTP calls!
        let resolved2 = resolve_adhoc_packages_with_nix_index(&specs, &opts, Some(&isolated_nix_index)).unwrap();
        assert_eq!(hydra.requests.lock().unwrap().len(), req_count_after_first);
        assert_eq!(resolved2[0].tier, AdhocResolutionTier::SubstituterPending);
        assert_eq!(resolved2[0].missing_store_paths, vec![fastfetch_path.clone()]);
        assert_eq!(resolved2[1].tier, AdhocResolutionTier::SubstituterPending);
        assert_eq!(resolved2[1].missing_store_paths, vec![cowsay_bin_path.clone()]);

        // Verify `sync_nixpkgs_index` merges an OnixOS catalog + live Hydra queries cleanly!
        let extra_catalog = tmp.path().join("host-packages.json");
        let jq_path = format!("/nix/store/{HASH_D}-jq-1.7.1-bin");
        fs::write(
            &extra_catalog,
            serde_json::json!({
                "schema": "onixos-host-package-index-v1",
                "system": "x86_64-linux",
                "packages": {
                    "jq": { "path": jq_path, "mainProgram": "jq" }
                }
            })
            .to_string(),
        )
        .unwrap();

        let sync_cache = tmp.path().join("cache/mantle/nixpkgs-index/synced.json");
        let sync_opts = AdhocResolveOptions {
            cache_index_path: Some(sync_cache.clone()),
            ..opts
        };
        let report = sync_nixpkgs_index(
            "x86_64-linux",
            &["fastfetch".to_string(), "cowsay".to_string()],
            &[extra_catalog],
            &sync_opts,
        )
        .unwrap();
        assert_eq!(report.index_path, sync_cache);
        assert!(report.seeded_from_catalogs >= 1);
        assert_eq!(report.resolved_from_hydra, 2);
        assert!(report.failed_attrs.is_empty());
        assert!(report.total_entries >= 3);

        let synced_entries = load_merged_package_indexes(&[sync_cache], "x86_64-linux").unwrap();
        assert_eq!(synced_entries.get("jq").unwrap().store_path, jq_path);
        assert_eq!(synced_entries.get("fastfetch").unwrap().store_path, fastfetch_path);
        assert_eq!(synced_entries.get("cowsay").unwrap().store_path, cowsay_bin_path);
    }

    #[cfg(unix)]
    struct RestorePermsGuard {
        dir: PathBuf,
        mode: u32,
    }

    #[cfg(unix)]
    impl Drop for RestorePermsGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(self.mode));
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn materialize_adhoc_packages_sync_delta_pulls_root_into_user_store_skipping_readonly_base_leaf() {
        use std::net::SocketAddr;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        use crunch_store::StoreBackend;
        use crunch_store::StoreConfig;
        use crunch_store::nix_cache_server::NixCacheServerConfig;
        use crunch_store::nix_cache_server::ServeCompression;
        use crunch_store::nix_cache_server::spawn_nix_cache_server;
        use nix_compat::narinfo::SigningKey;
        use nix_compat::narinfo::fingerprint_with_store_dir;
        use snix_castore::Node;
        use snix_castore::blobservice::BlobService;
        use snix_store::path_info::PathInfo;
        use snix_store::pathinfoservice::PathInfoService;
        use tokio::io::AsyncWriteExt;

        // Skip if running as root (uid 0 ignores 0o555 read-only directory mode).
        // SAFETY: `geteuid` is a thread-safe read-only POSIX syscall.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let base_store = tmp.path().join("readonly-base-store");
        let user_store = tmp.path().join("user-store");
        fs::create_dir_all(&base_store).unwrap();
        let store_prefix = base_store.to_string_lossy().into_owned();

        let secret = ed25519_dalek::SigningKey::from_bytes(&[99u8; 32]);
        let public = ed25519_dalek::VerifyingKey::from(&secret);
        let signing_key = SigningKey::new("test-adhoc-delta-1".to_string(), secret);
        let verifying_key = VerifyingKey::new("test-adhoc-delta-1".to_string(), public);

        let server_state = tmp.path().join("server-state");
        let server_output = tmp.path().join("server-output");
        fs::create_dir_all(&server_state).unwrap();
        fs::create_dir_all(&server_output).unwrap();
        let server_store = Arc::new(
            StoreHandle::open(StoreConfig::new(StoreBackend::Snix, server_state, server_output, store_prefix.clone()))
                .await
                .unwrap(),
        );

        // Publish signed `leaf` and `root -> leaf` in the loopback Nix binary cache.
        async fn put_signed_pkg(
            server_store: &StoreHandle,
            signing_key: &SigningKey<ed25519_dalek::SigningKey>,
            store_prefix: &str,
            name: &str,
            seed: u8,
            contents: &[u8],
            refs: Vec<StorePath<String>>,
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
            let write_task =
                tokio::spawn(async move { snix_store::nar::write_nar(nar_writer, &node_clone, bs, ds).await });
            let mut nar_buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut nar_reader, &mut nar_buf).await.unwrap();
            write_task.await.unwrap().unwrap();
            let nar_sha256: [u8; 32] = {
                use sha2::Digest;
                sha2::Sha256::digest(&nar_buf).into()
            };
            let sp = StorePath::<String>::from_name_and_digest_fixed(name, [seed; 20]).unwrap();
            let ref_views: Vec<nix_compat::store_path::StorePathRef<'_>> = refs.iter().map(StorePath::as_ref).collect();
            let fp = fingerprint_with_store_dir(
                &sp.as_ref(),
                &nar_sha256,
                nar_buf.len() as u64,
                ref_views.iter(),
                store_prefix,
            );
            let sig = signing_key.sign(fp.as_bytes()).to_owned();
            let pi = PathInfo {
                store_path: sp.clone(),
                node,
                references: refs,
                nar_sha256,
                nar_size: nar_buf.len() as u64,
                signatures: vec![sig],
                deriver: None,
                ca: None,
            };
            server_store.pathinfo_service().put(pi).await.unwrap();
            sp
        }

        let leaf_sp = put_signed_pkg(
            &server_store,
            &signing_key,
            &store_prefix,
            "leaf-lib-1.0",
            21,
            b"leaf-already-in-base",
            Vec::new(),
        )
        .await;
        let root_sp = put_signed_pkg(
            &server_store,
            &signing_key,
            &store_prefix,
            "root-app-1.0",
            22,
            b"#!/bin/sh\necho root-app\n",
            vec![leaf_sp.clone()],
        )
        .await;

        // Pre-install `leaf` into base_store and mark base_store read-only (0o555).
        fs::write(base_store.join(leaf_sp.to_string()), b"leaf-already-in-base").unwrap();
        fs::set_permissions(&base_store, fs::Permissions::from_mode(0o555)).unwrap();
        let _restore = RestorePermsGuard {
            dir: base_store.clone(),
            mode: 0o755,
        };
        assert!(!is_store_dir_writable(&base_store));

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
        let opts = AdhocResolveOptions {
            store_prefix: store_prefix.clone(),
            system: "x86_64-linux".to_string(),
            index_paths: Vec::new(),
            substituters: vec![cache_url],
            trusted_public_keys: vec![verifying_key.to_string()],
            offline: false,
            hydra_base_url: String::new(),
            user_store_dir: user_store.clone(),
            cache_index_path: None,
        };

        let mut pkgs = vec![ResolvedAdhocPkg {
            attr: "root-app".to_string(),
            store_path: PathBuf::from(&root_abs),
            main_program: None,
            binary: None,
            tier: AdhocResolutionTier::HydraLive,
            materialized: false,
            missing_store_paths: vec![root_abs.clone()],
            needs_overlay: true,
            overlay_store_dir: Some(user_store.clone()),
        }];

        let report = materialize_adhoc_packages_sync(&mut pkgs, &opts).unwrap();
        assert!(report.used_user_store_overlay);
        assert_eq!(report.target_dir, user_store);
        assert_eq!(report.newly_materialized, vec![root_abs]);
        assert!(report.skipped_already_present >= 1);
        assert!(report.unresolved.is_empty());

        // `root` MUST be materialized in `user_store`; `leaf` (already in read-only base) MUST NOT!
        assert!(user_store.join(root_sp.to_string()).exists());
        assert!(!user_store.join(leaf_sp.to_string()).exists());
        assert_eq!(
            fs::metadata(&user_store).unwrap().permissions().mode() & 0o777,
            0o700,
            "user_store directory must be hardened to 0700"
        );
        assert_eq!(fs::read(user_store.join(root_sp.to_string())).unwrap(), b"#!/bin/sh\necho root-app\n");

        // Package metadata updated cleanly in place.
        assert!(pkgs[0].materialized);
        assert!(pkgs[0].needs_overlay);
        assert_eq!(pkgs[0].overlay_store_dir.as_deref(), Some(user_store.as_path()));
        assert!(pkgs[0].missing_store_paths.is_empty());

        // The user-store `redb` state must be closed cleanly before materialisation returns
        // (zero `not shutdown cleanly. Repairing` warnings on the next open / exec).
        let state_dir = user_store_state_dir(&store_prefix, &user_store);
        assert!(state_dir.join("pathinfo.redb").is_file(), "{}", state_dir.display());
        assert!(state_dir.join("directories.redb").is_file());
        assert_eq!(redb_files_needing_repair(&state_dir), Vec::<PathBuf>::new());

        // Reopening the state finds the materialized path info with no repair required.
        let root_digest = *root_sp.digest();
        let reopened = run_with_store_handle_blocking(
            StoreConfig::new(StoreBackend::Snix, state_dir.clone(), user_store.clone(), store_prefix.clone()),
            move |handle| async move {
                Ok(handle
                    .pathinfo_service()
                    .get(root_digest)
                    .await
                    .map_err(|err| RunError::Internal(err.to_string()))?
                    .map(|pi| pi.store_path.to_string()))
            },
        )
        .unwrap();
        assert_eq!(reopened.as_deref(), Some(root_sp.to_string().as_str()));
        assert_eq!(redb_files_needing_repair(&state_dir), Vec::<PathBuf>::new());

        server_handle.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exec_in_user_store_overlay_runs_user_store_binary_at_nix_store_preserving_uid_and_host_store() {
        use std::os::unix::fs::PermissionsExt;

        let nix_store = Path::new("/nix/store");
        if !nix_store.is_dir() {
            return;
        }

        // Pick one real existing entry in the host `/nix/store` to confirm the lower host layer remains
        // visible.
        let host_entry = fs::read_dir(nix_store)
            .ok()
            .and_then(|mut rd| rd.find_map(|res| res.ok().map(|e| e.file_name())))
            .and_then(|os| os.into_string().ok());

        let tmp = tempfile::tempdir().unwrap();
        let user_store = tmp.path().join("user-store");
        let pkg_basename = format!("{HASH_A}-mantle-overlay-test-1.0");
        let bin_dir = user_store.join(&pkg_basename).join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let out_file = tmp.path().join("overlay-check.out");
        let script_path = bin_dir.join("hi");
        let host_check_line = match &host_entry {
            Some(entry) => format!("test -e \"/nix/store/{entry}\" && echo \"host_visible=yes\" >> \"$OUT_FILE\"\n"),
            None => "echo \"host_visible=yes\" >> \"$OUT_FILE\"\n".to_string(),
        };
        let script_body = format!(
            "#!/bin/sh\n\
             set -eu\n\
             echo \"argv0=$0\" > \"$OUT_FILE\"\n\
             echo \"uid=$(id -u)\" >> \"$OUT_FILE\"\n\
             echo \"arg1=$1\" >> \"$OUT_FILE\"\n\
             {host_check_line}\
             exit 42\n"
        );
        fs::write(&script_path, script_body).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();

        let logical_program = PathBuf::from(format!("/nix/store/{pkg_basename}/bin/hi"));
        assert!(!logical_program.exists(), "overlay package must NOT exist on host /nix/store");

        let mut env = BTreeMap::new();
        env.insert("OUT_FILE".to_string(), out_file.to_string_lossy().into_owned());
        let args = vec![OsString::from("hello-overlay")];

        let exit_code =
            exec_in_user_store_overlay(&user_store, "/nix/store", &logical_program, &args, &env, false).unwrap();
        assert_eq!(exit_code, 42);

        let observed = fs::read_to_string(&out_file).unwrap();
        // SAFETY: `geteuid` is a thread-safe read-only POSIX syscall.
        let expected_uid = unsafe { libc::geteuid() };
        assert!(
            observed.contains(&format!("argv0={}", logical_program.display())),
            "unexpected overlay output: {observed}"
        );
        assert!(
            observed.contains(&format!("uid={expected_uid}")),
            "expected preserved uid={expected_uid}, got: {observed}"
        );
        assert!(observed.contains("arg1=hello-overlay"), "unexpected overlay output: {observed}");
        assert!(
            observed.contains("host_visible=yes"),
            "expected real host /nix/store to remain visible under overlayfs, got: {observed}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exec_in_user_store_overlay_with_options_honors_cwd_clear_env_and_null_stdio() {
        use std::os::unix::fs::PermissionsExt;

        if !Path::new("/nix/store").is_dir() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let user_store = tmp.path().join("user-store");
        let work_dir = tmp.path().join("custom-cwd");
        fs::create_dir_all(&work_dir).unwrap();
        let pkg_basename = format!("{HASH_B}-mantle-overlay-opts-1.0");
        let bin_dir = user_store.join(&pkg_basename).join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let out_file = tmp.path().join("opts-check.out");
        let script_path = bin_dir.join("probe");
        let script_body = "#!/bin/sh\n\
            set -eu\n\
            echo \"stdout-should-be-silenced\"\n\
            printf 'cwd=%s\\nmarker=%s\\nambient=%s\\n' \"$(pwd)\" \"$MANTLE_PROBE_VAR\" \"${HOME-unset}\" > \"$OUT_FILE\"\n";
        fs::write(&script_path, script_body).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();

        let logical_program = PathBuf::from(format!("/nix/store/{pkg_basename}/bin/probe"));
        let mut env = BTreeMap::new();
        env.insert("OUT_FILE".to_string(), out_file.to_string_lossy().into_owned());
        env.insert("MANTLE_PROBE_VAR".to_string(), "overlay-clean".to_string());
        env.insert("PATH".to_string(), "/bin:/usr/bin:/run/current-system/sw/bin".to_string());

        let exit_code = exec_in_user_store_overlay_with_options(
            &user_store,
            "/nix/store",
            &logical_program,
            &[],
            &env,
            OverlayExecOptions {
                current_dir: Some(&work_dir),
                env_mode: OverlayEnvMode::Clear,
                stdio: OverlayStdioMode::Null,
            },
        )
        .unwrap();
        assert_eq!(exit_code, 0);

        let observed = fs::read_to_string(&out_file).unwrap();
        let canonical_work_dir = fs::canonicalize(&work_dir).unwrap_or(work_dir);
        assert!(observed.contains(&format!("cwd={}", canonical_work_dir.display())), "{observed}");
        assert!(observed.contains("marker=overlay-clean"), "{observed}");
        assert!(observed.contains("ambient=unset"), "{observed}");
    }

    #[tokio::test]
    async fn materialize_missing_adhoc_paths_fails_closed_when_trusted_keys_empty() {
        use std::net::SocketAddr;
        use std::sync::Arc;

        use crunch_store::StoreBackend;
        use crunch_store::StoreConfig;
        use crunch_store::nix_cache_server::NixCacheServerConfig;
        use crunch_store::nix_cache_server::ServeCompression;
        use crunch_store::nix_cache_server::spawn_nix_cache_server;

        let tmp = tempfile::tempdir().unwrap();
        let server_state = tmp.path().join("srv-state");
        let server_output = tmp.path().join("srv-out");
        let client_state = tmp.path().join("cli-state");
        let client_output = tmp.path().join("cli-out");
        for dir in [&server_state, &server_output, &client_state, &client_output] {
            fs::create_dir_all(dir).unwrap();
        }
        let store_prefix = client_output.to_string_lossy().into_owned();
        let server_store = Arc::new(
            StoreHandle::open(StoreConfig::new(StoreBackend::Snix, server_state, server_output, store_prefix.clone()))
                .await
                .unwrap(),
        );
        let unsigned_sp = put_test_path(&server_store, "unsigned-tool-1.0", 77, b"unsigned-payload").await;
        let server_handle = spawn_nix_cache_server(Arc::clone(&server_store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: store_prefix.clone(),
            priority: 20,
            compression: ServeCompression::None,
            signing_key: None,
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: None,
            realisations_dir: None,
        })
        .await
        .unwrap();

        let client_store =
            StoreHandle::open(StoreConfig::new(StoreBackend::Snix, client_state, client_output, store_prefix.clone()))
                .await
                .unwrap();
        let abs = unsigned_sp.to_absolute_path_with_prefix(&store_prefix);
        let opts = AdhocResolveOptions {
            store_prefix: store_prefix.clone(),
            system: "x86_64-linux".to_string(),
            index_paths: Vec::new(),
            substituters: vec![server_handle.base_url()],
            trusted_public_keys: Vec::new(),
            offline: false,
            hydra_base_url: String::new(),
            user_store_dir: tmp.path().join("user-store"),
            cache_index_path: None,
        };
        let mut pkgs = vec![ResolvedAdhocPkg {
            attr: "unsigned-tool".to_string(),
            store_path: PathBuf::from(&abs),
            main_program: None,
            binary: None,
            tier: AdhocResolutionTier::SubstituterPending,
            materialized: false,
            missing_store_paths: vec![abs],
            needs_overlay: false,
            overlay_store_dir: None,
        }];

        let err = materialize_missing_adhoc_paths(&client_store, &mut pkgs, &opts, false)
            .await
            .expect_err("empty trusted_public_keys with trust_unsigned=false must fail closed");
        assert!(
            !pkgs[0].materialized,
            "unsigned package must not be marked materialized on verification failure: {err}"
        );

        server_handle.shutdown().await.unwrap();
    }

    fn offline_opts(store: &Path, user_store: &Path) -> AdhocResolveOptions {
        AdhocResolveOptions {
            store_prefix: store.to_string_lossy().into_owned(),
            system: "x86_64-linux".to_string(),
            index_paths: Vec::new(),
            substituters: Vec::new(),
            trusted_public_keys: Vec::new(),
            offline: true,
            hydra_base_url: String::new(),
            user_store_dir: user_store.to_path_buf(),
            cache_index_path: None,
        }
    }

    #[test]
    fn nix_index_fallback_resolves_binary_names_to_providing_attrs() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let user_store = tmp.path().join("user-store");
        fs::create_dir_all(&user_store).unwrap();
        let rg_root = create_fake_store_pkg(&store, &format!("{HASH_A}-ripgrep-14.1.0"), &["rg"]);
        create_fake_store_pkg(&user_store, &format!("{HASH_B}-bind-9.18.28-dnsutils"), &["dig", "nslookup"]);
        create_fake_store_pkg(&store, &format!("{HASH_C}-cowsay-3.8.4"), &["cowsay"]);

        let index = tmp.path().join("nix-index").join("x86_64-linux.json");
        crate::nix_index_db::build_local_nix_index(&[store.clone(), user_store.clone()], &[], &index).unwrap();
        let opts = offline_opts(&store, &user_store);

        // `nixpkgs#rg` -> `ripgrep` with `binary = "rg"`, resolved from the indexed store path.
        let spec = parse_package_spec("nixpkgs#rg").unwrap();
        let resolved = resolve_adhoc_packages_with_nix_index(&[spec], &opts, Some(&index)).unwrap();
        assert_eq!(resolved[0].attr, "ripgrep");
        assert_eq!(resolved[0].binary.as_deref(), Some("rg"));
        assert_eq!(resolved[0].store_path, rg_root);
        assert!(!resolved[0].needs_overlay);
        assert_eq!(resolve_adhoc_run_binary(&resolved[0]).unwrap(), rg_root.join("bin").join("rg"));

        // User-store providers are surfaced at their logical `<store_prefix>/<basename>` path.
        let spec = parse_package_spec("dig").unwrap();
        let resolved = resolve_adhoc_packages_with_nix_index(&[spec], &opts, Some(&index)).unwrap();
        assert_eq!(resolved[0].attr, "bind.dnsutils");
        assert_eq!(resolved[0].binary.as_deref(), Some("dig"));
        assert_eq!(resolved[0].store_path, store.join(format!("{HASH_B}-bind-9.18.28-dnsutils")));
        assert!(resolved[0].needs_overlay);
        let (logical, physical) = resolve_adhoc_run_binary_with_overlay(&resolved[0], None).unwrap();
        assert_eq!(logical, store.join(format!("{HASH_B}-bind-9.18.28-dnsutils")).join("bin").join("dig"));
        assert_eq!(physical, user_store.join(format!("{HASH_B}-bind-9.18.28-dnsutils")).join("bin").join("dig"));

        // Direct attribute hits never consult the index.
        let spec = parse_package_spec("cowsay").unwrap();
        let resolved = resolve_adhoc_packages_with_nix_index(&[spec], &opts, Some(&index)).unwrap();
        assert_eq!(resolved[0].attr, "cowsay");
        assert_eq!(resolved[0].binary, None);
        assert_eq!(resolved[0].tier, AdhocResolutionTier::LiveStoreScan);

        // Alias-only entries (no store path) re-enter Tier 2 under the providing attribute.
        let alias_only = tmp.path().join("alias.json");
        fs::write(&alias_only, r#"{"rg":"ripgrep"}"#).unwrap();
        let spec = parse_package_spec("rg").unwrap();
        let resolved = resolve_adhoc_packages_with_nix_index(&[spec], &opts, Some(&alias_only)).unwrap();
        assert_eq!(resolved[0].attr, "ripgrep");
        assert_eq!(resolved[0].binary.as_deref(), Some("rg"));
        assert_eq!(resolved[0].store_path, rg_root);

        // Unknown binaries still fail cleanly offline.
        let spec = parse_package_spec("definitely-not-a-binary").unwrap();
        assert!(resolve_adhoc_packages_with_nix_index(&[spec], &opts, Some(&index)).is_err());
    }

    #[test]
    fn redb_needs_repair_detects_recovery_flag_only_on_redb_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let clean = tmp.path().join("pathinfo.redb");
        let dirty = tmp.path().join("directories.redb");
        let mut header = REDB_MAGIC.to_vec();
        header.push(0b100);
        header.extend_from_slice(&[0u8; 64]);
        fs::write(&clean, &header).unwrap();
        header[REDB_GOD_BYTE_OFFSET] |= REDB_RECOVERY_REQUIRED_BIT;
        fs::write(&dirty, &header).unwrap();
        assert!(!redb_needs_repair(&clean));
        assert!(redb_needs_repair(&dirty));
        assert_eq!(redb_files_needing_repair(tmp.path()), vec![dirty]);
        let not_redb = tmp.path().join("other");
        fs::write(&not_redb, [0xFFu8; 32]).unwrap();
        assert!(!redb_needs_repair(&not_redb));
        assert!(!redb_needs_repair(&tmp.path().join("missing")));
    }

    #[test]
    fn user_store_state_dir_is_stable_and_scoped_per_prefix() {
        let usd = Path::new("/home/u/.local/share/mantle/user-store");
        let a = user_store_state_dir("/nix/store/", usd);
        let b = user_store_state_dir("/nix/store", usd);
        let c = user_store_state_dir("/mantle/store", usd);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("/home/u/.local/share/mantle/.mantle-user-store-state"));
        assert_eq!(a.file_name().unwrap().len(), 16);
    }

    async fn put_test_path(handle: &StoreHandle, name: &str, seed: u8, contents: &[u8]) -> StorePath<String> {
        use snix_castore::Node;
        use snix_castore::blobservice::BlobService;
        use snix_store::path_info::PathInfo;
        use snix_store::pathinfoservice::PathInfoService;
        use tokio::io::AsyncWriteExt;

        let mut writer = handle.blob_service().open_write().await;
        writer.write_all(contents).await.unwrap();
        let digest = writer.close().await.unwrap();
        let node = Node::File {
            digest,
            size: contents.len() as u64,
            executable: false,
        };
        let (mut nar_reader, nar_writer) = tokio::io::duplex(64 * 1024);
        let node_clone = node.clone();
        let bs = handle.blob_service();
        let ds = handle.directory_service();
        let write_task = tokio::spawn(async move { snix_store::nar::write_nar(nar_writer, &node_clone, bs, ds).await });
        let mut nar = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut nar_reader, &mut nar).await.unwrap();
        write_task.await.unwrap().unwrap();
        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar).into()
        };
        let sp = StorePath::<String>::from_name_and_digest_fixed(name, [seed; 20]).unwrap();
        handle
            .pathinfo_service()
            .put(PathInfo {
                store_path: sp.clone(),
                node,
                references: Vec::new(),
                nar_sha256,
                nar_size: nar.len() as u64,
                signatures: Vec::new(),
                deriver: None,
                ca: None,
            })
            .await
            .unwrap();
        sp
    }

    fn store_handle_round_trip_leaves_redb_clean() {
        use crunch_store::StoreBackend;
        use crunch_store::StoreConfig;
        use snix_store::pathinfoservice::PathInfoService;

        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let output = tmp.path().join("output");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&output).unwrap();
        let prefix = tmp.path().join("store").to_string_lossy().into_owned();

        for round in 0u8..3 {
            let config = StoreConfig::new(StoreBackend::Snix, state.clone(), output.clone(), prefix.clone());
            let stored = run_with_store_handle_blocking(config, move |handle| async move {
                let sp = put_test_path(&handle, &format!("hygiene-{round}"), 40 + round, b"payload").await;
                Ok(sp.to_string())
            })
            .unwrap();
            assert!(stored.ends_with(&format!("hygiene-{round}")));
            assert_eq!(redb_files_needing_repair(&state), Vec::<PathBuf>::new(), "round {round}");
        }

        // Every write is durable and visible after a clean reopen.
        let config = StoreConfig::new(StoreBackend::Snix, state.clone(), output.clone(), prefix.clone());
        let found = run_with_store_handle_blocking(config, |handle| async move {
            let mut names = Vec::new();
            for round in 0u8..3 {
                if let Some(pi) = handle
                    .pathinfo_service()
                    .get([40 + round; 20])
                    .await
                    .map_err(|err| RunError::Internal(err.to_string()))?
                {
                    names.push(pi.store_path.name().to_string());
                }
            }
            Ok(names)
        })
        .unwrap();
        assert_eq!(found, vec!["hygiene-0", "hygiene-1", "hygiene-2"]);
        assert_eq!(redb_files_needing_repair(&state), Vec::<PathBuf>::new());

        // Errors inside `op` still drop the handle and close redb cleanly.
        let config = StoreConfig::new(StoreBackend::Snix, state.clone(), output, prefix);
        let err = run_with_store_handle_blocking(config, |_handle| async move {
            Err::<(), _>(RunError::Build("boom".to_string()))
        })
        .unwrap_err();
        assert_eq!(err.message(), "boom");
        assert_eq!(redb_files_needing_repair(&state), Vec::<PathBuf>::new());
    }

    #[test]
    fn run_with_store_handle_blocking_closes_redb_cleanly_from_sync_code() {
        store_handle_round_trip_leaves_redb_clean();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_with_store_handle_blocking_closes_redb_cleanly_inside_tokio_runtime() {
        // Called directly from an async context: the dedicated store thread must not nest runtimes.
        store_handle_round_trip_leaves_redb_clean();
        tokio::task::spawn_blocking(store_handle_round_trip_leaves_redb_clean).await.unwrap();
    }
}
