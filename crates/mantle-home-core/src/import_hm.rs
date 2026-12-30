//! Pure Home Manager off-ramp classifier and `mantle.home-manifest.v1` builder.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::error::HomeError;
use crate::schema::FileOwnershipMode;
use crate::schema::FilePermissions;
use crate::schema::HOME_MANIFEST_SCHEMA;
use crate::schema::HOME_MANIFEST_VERSION;
use crate::schema::HomeFileSpec;
use crate::schema::HomeManifest;
use crate::schema::MAX_ENABLED_UNIT_TARGETS;
use crate::schema::MAX_SOURCE_ASSET_BYTES;
use crate::schema::SYSTEMD_USER_UNIT_DIR;
use crate::schema::content_blake3;
use crate::schema::is_valid_systemd_user_drop_in_path;
use crate::schema::unit_relative_path;
use crate::schema::validate_blake3_hex;
use crate::schema::validate_relative_home_path;
use crate::schema::validate_systemd_target_name;
use crate::schema::validate_unit_name;

/// Maximum per-file inline text payload size accepted when importing from a Home Manager
/// generation (2 MiB).
pub const HM_IMPORT_MAX_FILE_BYTES: u32 = 2 * 1024 * 1024;
/// Maximum per-file payload size accepted for immutable store-backed assets (`/nix/store/` or
/// `/mantle/store/`) imported via `source_path` + streaming BLAKE3 digest (512 MiB).
pub const HM_IMPORT_MAX_STORE_ASSET_BYTES: u64 = MAX_SOURCE_ASSET_BYTES;
/// Byte threshold above which immutable store-backed files emit `source_path` + `blake3` instead
/// of inlining their full text payload into the generated manifest (4 KiB).
pub const INLINE_STORE_FILE_THRESHOLD_BYTES: usize = 4096;
/// Built-in reload hook name for reactive Niri configuration files.
pub const NIRI_RELOAD_HOOK: &str = "niri-reload";
/// Built-in reload hook name for reactive Onix-themed applications.
pub const ONIX_THEME_SEED_HOOK: &str = "onix-theme-seed";

const STORE_ROOT_PREFIXES: &[&str] = &["/nix/store/", "/mantle/store/"];

const SEEDED_EXACT_PATHS: &[&str] = &[
    ".config/rio/config.toml",
    ".config/onix-theme/preferences.json",
    ".config/onix/local-overrides.kdl",
];
const SEEDED_PREFIXES: &[&str] = &[
    ".config/noctalia/",
    ".config/wezterm/",
    ".config/vesktop/",
    ".claude/",
    ".gemini/",
    ".omp/",
];
const THEME_REACTIVE_PREFIXES: &[&str] = &[".config/fuzzel/", ".config/helix/", ".config/btop/"];
const SECRET_EXTENSIONS: &[&str] = &[
    ".agekey", ".age", ".asc", ".p12", ".pfx", ".kdbx", ".pem", ".key", ".token",
];
const SECRET_EXACT_BASENAMES: &[&str] = &[
    "credentials",
    ".credentials",
    "oauth_creds.json",
    "application_default_credentials.json",
    ".git-credentials",
    "auth.json",
    ".npmrc",
    ".pypirc",
    ".netrc",
    "token",
    "tokens",
    ".env",
];
const SECRET_CONTENT_MARKERS: &[&str] = &[
    "PRIVATE KEY-----",
    "-----BEGIN PGP PRIVATE KEY",
    "-----BEGIN AGE ENCRYPTED",
    "-----BEGIN OPENSSH PRIVATE",
    "-----BEGIN RSA PRIVATE",
    "-----BEGIN EC PRIVATE",
    "-----BEGIN DSA PRIVATE",
    "AGE-SECRET-KEY-1",
    "sk-live-",
    "sk_live_",
    "ghp_",
    "gho_",
    "ghs_",
    "github_pat_",
    "AKIA",
];

const fn max_marker_len(markers: &[&str]) -> usize {
    let mut max = 0;
    let mut idx = 0;
    while idx < markers.len() {
        let len = markers[idx].len();
        if len > max {
            max = len;
        }
        idx += 1;
    }
    max
}

/// Maximum byte length of any secret marker scanned by `contains_plaintext_secret_marker_bytes`.
pub const MAX_SECRET_MARKER_LEN: usize = max_marker_len(SECRET_CONTENT_MARKERS);

/// Typed reason why a Home Manager entry was excluded from the generated manifest.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HmSkipReason {
    InvalidPath,
    HmBackup,
    SystemdSymlinkDir,
    InvalidUserUnit,
    PlaintextSecret,
    BinaryContent,
    OversizedFile,
    SymlinkEscape,
    UnsupportedEntry,
}

impl HmSkipReason {
    /// Returns `true` when the entry was skipped to prevent plaintext secret leakage.
    pub const fn is_secret(self) -> bool {
        matches!(self, Self::PlaintextSecret)
    }

    /// Concise static human description for reports and CLI output.
    pub const fn description(self) -> &'static str {
        match self {
            Self::InvalidPath => "invalid relative home path",
            Self::HmBackup => "Home Manager .hm-bak clutter file",
            Self::SystemdSymlinkDir => "systemd .wants/.requires symlink directory entry",
            Self::InvalidUserUnit => "unsupported or invalid systemd user unit path",
            Self::PlaintextSecret => "plaintext secret path excluded (use aspen-vault-iroh credentials)",
            Self::BinaryContent => "binary or non-UTF-8 file content",
            Self::OversizedFile => "file exceeds import size cap (2 MiB inline / 512 MiB store asset)",
            Self::SymlinkEscape => "symlink target escapes generation root and store",
            Self::UnsupportedEntry => "unsupported filesystem entry type or dangling symlink",
        }
    }
}

impl fmt::Display for HmSkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.description())
    }
}

/// Deterministic classification of one relative path under Home Manager `home-files/`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HmEntryDisposition {
    UserUnit(String),
    UserUnitWants {
        target: String,
        unit: String,
    },
    Skip(HmSkipReason),
    File {
        mode: FileOwnershipMode,
        permissions: FilePermissions,
        reload_hook: Option<String>,
    },
}

/// One candidate file, user unit, or `.wants` enablement collected from a Home Manager
/// `home-files/` tree.
///
/// For inline text files and systemd user units, `content` holds the UTF-8 payload.
/// For binary or large immutable store-backed assets (`/nix/store/` or `/mantle/store/`),
/// `content` is `None` and `source_path` + `blake3` carry the canonical store path and
/// streamed BLAKE3 hex digest.
/// For `.config/systemd/user/<target>.wants/<unit>` symlinks, `content`, `source_path`, and
/// `blake3` are `None`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HmImportedFile {
    pub rel_path: String,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    pub is_executable: bool,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
}

/// Record of an entry skipped during classification or generation walking.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HmSkippedEntry {
    pub rel_path: String,
    pub reason: HmSkipReason,
}

/// Deterministic summary counts of an imported Home Manager generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HmImportSummary {
    pub immutable_count: u32,
    pub reactive_count: u32,
    pub seeded_count: u32,
    pub user_units_count: u32,
    pub skipped_count: u32,
    pub skipped_secrets_count: u32,
}

impl HmImportSummary {
    /// Construct an all-zero import summary.
    pub const fn empty() -> Self {
        Self {
            immutable_count: 0,
            reactive_count: 0,
            seeded_count: 0,
            user_units_count: 0,
            skipped_count: 0,
            skipped_secrets_count: 0,
        }
    }

    /// Increment skip counters for one skipped entry reason.
    pub fn record_skip(&mut self, reason: HmSkipReason) {
        self.skipped_count = self.skipped_count.saturating_add(1);
        if reason.is_secret() {
            self.skipped_secrets_count = self.skipped_secrets_count.saturating_add(1);
        }
    }
}

/// Validated manifest together with its deterministic classification summary and skipped entries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HmImportBuild {
    pub manifest: HomeManifest,
    pub summary: HmImportSummary,
    pub skipped: Vec<HmSkippedEntry>,
}

struct ImportAccum {
    files: BTreeMap<String, HomeFileSpec>,
    units: BTreeMap<String, String>,
    pending_wants: Vec<(String, String, String)>,
    reload_hooks: BTreeMap<String, Vec<String>>,
    skipped: Vec<HmSkippedEntry>,
    summary: HmImportSummary,
}

impl ImportAccum {
    fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            units: BTreeMap::new(),
            pending_wants: Vec::new(),
            reload_hooks: BTreeMap::new(),
            skipped: Vec::new(),
            summary: HmImportSummary::empty(),
        }
    }

    fn record_skip(&mut self, rel_path: String, reason: HmSkipReason) {
        self.summary.record_skip(reason);
        self.skipped.push(HmSkippedEntry { rel_path, reason });
    }
}

/// Returns `true` when raw `bytes` contain a well-known plaintext secret or credential marker.
pub fn contains_plaintext_secret_marker_bytes(bytes: &[u8]) -> bool {
    SECRET_CONTENT_MARKERS.iter().any(|marker| bytes_contain_slice(bytes, marker.as_bytes()))
}

/// Returns `true` when `content` contains a well-known plaintext secret or credential marker.
pub fn contains_plaintext_secret_marker(content: &str) -> bool {
    contains_plaintext_secret_marker_bytes(content.as_bytes())
}

fn bytes_contain_slice(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if haystack.len() < needle.len() {
        return false;
    }
    let mut offset = 0;
    let limit = haystack.len() - rest.len();
    while offset < limit {
        let Some(rel) = haystack[offset..limit].iter().position(|&b| b == first) else {
            return false;
        };
        let pos = offset + rel;
        if haystack.get(pos + 1..pos + needle.len()) == Some(rest) {
            return true;
        }
        offset = pos + 1;
    }
    false
}

/// Returns `true` when `rel_path` is a valid `.config/systemd/user/<target>.wants` directory
/// path whose `<target>` is a validated systemd `.target` unit name.
pub fn is_systemd_wants_dir(rel_path: &str) -> bool {
    let Some(rest) = rel_path.strip_prefix(SYSTEMD_USER_UNIT_DIR).and_then(|s| s.strip_prefix('/')) else {
        return false;
    };
    if rest.contains('/') {
        return false;
    }
    let Some(target) = rest.strip_suffix(".wants") else {
        return false;
    };
    validate_systemd_target_name("unit.service", target).is_ok()
}

/// Deterministically classify a Home Manager `home-files/` relative path into a systemd user
/// unit, a 3-tier managed file, or an explicit skip disposition.
pub fn classify_hm_entry(rel_path: &str) -> HmEntryDisposition {
    if validate_relative_home_path("hm_entry", rel_path).is_err() {
        return HmEntryDisposition::Skip(HmSkipReason::InvalidPath);
    }
    if rel_path.split('/').any(|seg| seg == ".hm-bak" || seg.ends_with(".hm-bak")) {
        return HmEntryDisposition::Skip(HmSkipReason::HmBackup);
    }
    if is_plaintext_secret_path(rel_path) {
        return HmEntryDisposition::Skip(HmSkipReason::PlaintextSecret);
    }
    if let Some(systemd_disp) = classify_systemd_user_path(rel_path) {
        return systemd_disp;
    }
    if SEEDED_EXACT_PATHS.contains(&rel_path) || SEEDED_PREFIXES.iter().any(|p| rel_path.starts_with(p)) {
        return HmEntryDisposition::File {
            mode: FileOwnershipMode::Seeded,
            permissions: FilePermissions::WRITABLE_DEFAULT,
            reload_hook: None,
        };
    }
    if let Some(hook) = reactive_hook_for_path(rel_path) {
        return HmEntryDisposition::File {
            mode: FileOwnershipMode::Reactive,
            permissions: FilePermissions::WRITABLE_DEFAULT,
            reload_hook: Some(hook.to_string()),
        };
    }
    HmEntryDisposition::File {
        mode: FileOwnershipMode::Immutable,
        permissions: FilePermissions::IMMUTABLE_DEFAULT,
        reload_hook: None,
    }
}

/// Return the built-in direct argv (zero `sh -c`) for a known reactive reload hook.
pub fn default_reload_hook_argv(hook_name: &str) -> Option<Vec<String>> {
    match hook_name {
        NIRI_RELOAD_HOOK => Some(vec![
            String::from("niri"),
            String::from("msg"),
            String::from("action"),
            String::from("load-config-file"),
        ]),
        ONIX_THEME_SEED_HOOK => Some(vec![
            String::from("onix-theme"),
            String::from("seed"),
            String::from("--quiet"),
        ]),
        _ => None,
    }
}

/// Build and validate a `mantle.home-manifest.v1` from classified Home Manager entries and user
/// units, populating only the referenced `reload_hooks` (pure direct argv, zero `sh -c`).
pub fn build_imported_manifest(
    user: &str,
    entries: &[HmImportedFile],
    user_units: &BTreeMap<String, String>,
) -> Result<HmImportBuild, HomeError> {
    let mut accum = ImportAccum::new();
    for (unit_name, unit_text) in user_units {
        ingest_explicit_unit(unit_name, unit_text, &mut accum);
    }
    for entry in entries {
        ingest_hm_file(entry, &mut accum)?;
    }

    let enabled_user_units = resolve_enabled_user_units(&mut accum);
    let manifest = HomeManifest {
        schema: HOME_MANIFEST_SCHEMA.to_string(),
        version: HOME_MANIFEST_VERSION,
        user: user.to_string(),
        home_dir: None,
        packages: Vec::new(),
        files: accum.files,
        user_units: accum.units,
        enabled_user_units,
        credentials: BTreeMap::new(),
        preflight_workflow: None,
        reload_hooks: accum.reload_hooks,
    };
    manifest.validate()?;

    Ok(HmImportBuild {
        manifest,
        summary: accum.summary,
        skipped: accum.skipped,
    })
}

fn resolve_enabled_user_units(accum: &mut ImportAccum) -> BTreeMap<String, Vec<String>> {
    let mut grouped = BTreeMap::<String, BTreeSet<String>>::new();
    let max_targets = usize::try_from(MAX_ENABLED_UNIT_TARGETS).unwrap_or(8);
    let pending = core::mem::take(&mut accum.pending_wants);
    for (rel_path, unit, target) in pending {
        if !accum.units.contains_key(&unit) {
            accum.record_skip(rel_path, HmSkipReason::SystemdSymlinkDir);
            continue;
        }
        let targets = grouped.entry(unit).or_default();
        if targets.contains(&target) {
            continue;
        }
        if targets.len() >= max_targets {
            accum.record_skip(rel_path, HmSkipReason::SystemdSymlinkDir);
            continue;
        }
        targets.insert(target);
    }
    grouped.into_iter().map(|(unit, targets)| (unit, targets.into_iter().collect())).collect()
}

fn ingest_explicit_unit(unit_name: &str, unit_text: &str, accum: &mut ImportAccum) {
    let rel_path = unit_relative_path(unit_name);
    match classify_hm_entry(&rel_path) {
        HmEntryDisposition::UserUnit(canonical_name) => {
            if contains_plaintext_secret_marker(unit_text) {
                accum.record_skip(rel_path, HmSkipReason::PlaintextSecret);
                return;
            }
            if unit_text.trim().is_empty() || unit_text.contains('\0') {
                accum.record_skip(rel_path, HmSkipReason::InvalidUserUnit);
                return;
            }
            if accum.units.insert(canonical_name, unit_text.to_string()).is_none() {
                accum.summary.user_units_count = accum.summary.user_units_count.saturating_add(1);
            }
        }
        HmEntryDisposition::UserUnitWants { .. } => accum.record_skip(rel_path, HmSkipReason::SystemdSymlinkDir),
        HmEntryDisposition::Skip(reason) => accum.record_skip(rel_path, reason),
        HmEntryDisposition::File { .. } => accum.record_skip(rel_path, HmSkipReason::InvalidUserUnit),
    }
}

fn ingest_hm_file(entry: &HmImportedFile, accum: &mut ImportAccum) -> Result<(), HomeError> {
    match classify_hm_entry(&entry.rel_path) {
        HmEntryDisposition::Skip(reason) => accum.record_skip(entry.rel_path.clone(), reason),
        HmEntryDisposition::UserUnitWants { target, unit } => {
            accum.pending_wants.push((entry.rel_path.clone(), unit, target));
        }
        HmEntryDisposition::UserUnit(unit_name) => {
            let Some(text) = entry.content.as_deref() else {
                accum.record_skip(entry.rel_path.clone(), HmSkipReason::BinaryContent);
                return Ok(());
            };
            if contains_plaintext_secret_marker(text) {
                accum.record_skip(entry.rel_path.clone(), HmSkipReason::PlaintextSecret);
                return Ok(());
            }
            if text.trim().is_empty() || text.contains('\0') {
                accum.record_skip(entry.rel_path.clone(), HmSkipReason::InvalidUserUnit);
                return Ok(());
            }
            if accum.units.insert(unit_name, text.to_string()).is_none() {
                accum.summary.user_units_count = accum.summary.user_units_count.saturating_add(1);
            }
        }
        HmEntryDisposition::File {
            mode,
            permissions,
            reload_hook,
        } => ingest_regular_hm_file(entry, mode, permissions, reload_hook, accum)?,
    }
    Ok(())
}

fn ingest_regular_hm_file(
    entry: &HmImportedFile,
    mode: FileOwnershipMode,
    base_perms: FilePermissions,
    reload_hook: Option<String>,
    accum: &mut ImportAccum,
) -> Result<(), HomeError> {
    if let Some(text) = entry.content.as_deref() {
        return ingest_text_hm_file(entry, text, mode, base_perms, reload_hook, accum);
    }
    ingest_store_asset_hm_file(entry, mode, accum)
}

fn ingest_text_hm_file(
    entry: &HmImportedFile,
    text: &str,
    mode: FileOwnershipMode,
    base_perms: FilePermissions,
    reload_hook: Option<String>,
    accum: &mut ImportAccum,
) -> Result<(), HomeError> {
    if text.contains('\0') {
        accum.record_skip(entry.rel_path.clone(), HmSkipReason::BinaryContent);
        return Ok(());
    }
    if contains_plaintext_secret_marker(text) {
        accum.record_skip(entry.rel_path.clone(), HmSkipReason::PlaintextSecret);
        return Ok(());
    }
    if accum.files.contains_key(&entry.rel_path) {
        return Err(HomeError::DuplicateTargetPath {
            path: entry.rel_path.clone(),
        });
    }
    let effective_perms = match (entry.is_executable, mode) {
        (false, _) => base_perms,
        (true, FileOwnershipMode::Immutable) => FilePermissions::IMMUTABLE_EXEC,
        (true, FileOwnershipMode::Reactive | FileOwnershipMode::Seeded) => FilePermissions::WRITABLE_EXEC,
    };
    if let Some(ref hook_name) = reload_hook
        && let Some(argv) = default_reload_hook_argv(hook_name)
    {
        accum.reload_hooks.entry(hook_name.clone()).or_insert(argv);
    }
    let blake3 = Some(content_blake3(text.as_bytes()));
    let is_large_store_immutable = mode == FileOwnershipMode::Immutable
        && text.len() > INLINE_STORE_FILE_THRESHOLD_BYTES
        && entry.source_path.as_deref().is_some_and(is_store_backed_path);
    let (source_path, content) = if is_large_store_immutable {
        (entry.source_path.clone(), None)
    } else {
        (None, Some(text.to_string()))
    };
    accum.files.insert(entry.rel_path.clone(), HomeFileSpec {
        mode,
        source_path,
        content,
        permissions: Some(effective_perms),
        reload_hook,
        blake3,
    });
    match mode {
        FileOwnershipMode::Immutable => accum.summary.immutable_count = accum.summary.immutable_count.saturating_add(1),
        FileOwnershipMode::Reactive => accum.summary.reactive_count = accum.summary.reactive_count.saturating_add(1),
        FileOwnershipMode::Seeded => accum.summary.seeded_count = accum.summary.seeded_count.saturating_add(1),
    }
    Ok(())
}

fn ingest_store_asset_hm_file(
    entry: &HmImportedFile,
    mode: FileOwnershipMode,
    accum: &mut ImportAccum,
) -> Result<(), HomeError> {
    if mode != FileOwnershipMode::Immutable {
        accum.record_skip(entry.rel_path.clone(), HmSkipReason::BinaryContent);
        return Ok(());
    }
    let Some(src) = entry.source_path.as_deref().filter(|path| is_store_backed_path(path)) else {
        accum.record_skip(entry.rel_path.clone(), HmSkipReason::BinaryContent);
        return Ok(());
    };
    let Some(digest) = entry.blake3.as_deref() else {
        accum.record_skip(entry.rel_path.clone(), HmSkipReason::BinaryContent);
        return Ok(());
    };
    if validate_blake3_hex(&entry.rel_path, digest).is_err() {
        accum.record_skip(entry.rel_path.clone(), HmSkipReason::BinaryContent);
        return Ok(());
    }
    if accum.files.contains_key(&entry.rel_path) {
        return Err(HomeError::DuplicateTargetPath {
            path: entry.rel_path.clone(),
        });
    }
    accum.files.insert(entry.rel_path.clone(), HomeFileSpec {
        mode: FileOwnershipMode::Immutable,
        source_path: Some(src.to_string()),
        content: None,
        permissions: None,
        reload_hook: None,
        blake3: Some(digest.to_string()),
    });
    accum.summary.immutable_count = accum.summary.immutable_count.saturating_add(1);
    Ok(())
}

fn is_plaintext_secret_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    if let Some(ssh_sub) = strip_ssh_dir_prefix(&lower)
        && !is_allowed_ssh_subpath(ssh_sub)
    {
        return true;
    }
    if is_secret_directory_or_store(&lower) {
        return true;
    }
    if is_non_secret_doc_or_completion_path(&lower) {
        return false;
    }
    if lower.contains("secret") || SECRET_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
        return true;
    }
    if is_onix_design_token_path(&lower) {
        return false;
    }
    let base = lower.rsplit('/').next().unwrap_or(lower.as_str());
    is_secret_basename(base)
}

fn is_non_secret_doc_or_completion_path(lower: &str) -> bool {
    if SECRET_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
        return false;
    }
    if let Some(after_gen) = strip_segment_prefix(lower, "generated_completions")
        && !after_gen.contains('/')
        && after_gen.ends_with(".fish")
    {
        return true;
    }
    if let Some(after_comp) = strip_segment_prefix(lower, "completions")
        && !after_comp.is_empty()
    {
        return true;
    }
    if let Some(after_man) = strip_segment_prefix(lower, "man")
        && !after_man.is_empty()
    {
        return true;
    }
    false
}

fn strip_segment_prefix<'a>(path: &'a str, segment: &str) -> Option<&'a str> {
    let mut offset = 0usize;
    for part in path.split('/') {
        let next_offset = offset.saturating_add(part.len());
        if part == segment {
            return path.get(next_offset.saturating_add(1)..);
        }
        offset = next_offset.saturating_add(1);
    }
    None
}

fn is_onix_design_token_path(lower: &str) -> bool {
    let in_onix_dir = lower.starts_with(".local/share/onix-themes/") || lower.starts_with(".config/onix/");
    if !in_onix_dir {
        return false;
    }
    let base = lower.rsplit('/').next().unwrap_or(lower);
    base == "tokens.json" || (base.starts_with("design-tokens") && base.ends_with(".json"))
}

fn strip_ssh_dir_prefix(lower: &str) -> Option<&str> {
    if let Some(rest) = lower.strip_prefix(".ssh/").or_else(|| lower.strip_prefix("ssh/")) {
        return Some(rest);
    }
    if let Some((_, rest)) = lower.split_once("/.ssh/") {
        return Some(rest);
    }
    if let Some((_, rest)) = lower.split_once("/ssh/") {
        return Some(rest);
    }
    None
}

fn is_allowed_ssh_subpath(sub: &str) -> bool {
    sub == "config"
        || sub.starts_with("config.d/")
        || sub == "known_hosts"
        || sub.starts_with("known_hosts.")
        || sub == "authorized_keys"
        || sub.starts_with("authorized_keys.")
        || sub == "environment"
        || sub.ends_with(".pub")
}

fn is_secret_directory_or_store(lower: &str) -> bool {
    let has_secret_segment = lower.split('/').any(|seg| seg == ".gnupg" || seg == "credentials");
    if has_secret_segment {
        return true;
    }
    lower == "age/keys.txt"
        || lower.ends_with("/age/keys.txt")
        || lower == ".docker/config.json"
        || lower.ends_with("/.docker/config.json")
        || lower == ".kube/config"
        || lower.ends_with("/.kube/config")
        || lower == "gh/hosts.yml"
        || lower.ends_with("/gh/hosts.yml")
}

fn is_secret_basename(base: &str) -> bool {
    if SECRET_EXACT_BASENAMES.contains(&base) {
        return true;
    }
    let is_prefixed = base.starts_with("credentials.")
        || base.starts_with(".credentials.")
        || base.starts_with("token.")
        || base.starts_with("tokens.")
        || base.starts_with(".env.");
    if is_prefixed {
        return true;
    }
    base.ends_with("_token") || base.contains("_token.") || base.ends_with("-token") || base.contains("-token.")
}

fn classify_systemd_user_path(rel_path: &str) -> Option<HmEntryDisposition> {
    let rest = rel_path.strip_prefix(SYSTEMD_USER_UNIT_DIR)?.strip_prefix('/')?;
    if let Some((first_seg, sub)) = rest.split_once('/') {
        if !sub.contains('/')
            && let Some(target) = first_seg.strip_suffix(".wants")
            && validate_unit_name(sub).is_ok()
            && validate_systemd_target_name(sub, target).is_ok()
        {
            return Some(HmEntryDisposition::UserUnitWants {
                target: target.to_string(),
                unit: sub.to_string(),
            });
        }
        if is_valid_systemd_user_drop_in_path(rel_path) {
            return Some(HmEntryDisposition::File {
                mode: FileOwnershipMode::Immutable,
                permissions: FilePermissions::IMMUTABLE_DEFAULT,
                reload_hook: None,
            });
        }
        let reason = if first_seg.ends_with(".wants") || first_seg.ends_with(".requires") {
            HmSkipReason::SystemdSymlinkDir
        } else {
            HmSkipReason::InvalidUserUnit
        };
        return Some(HmEntryDisposition::Skip(reason));
    }
    if rest.ends_with(".wants") || rest.ends_with(".requires") {
        return Some(HmEntryDisposition::Skip(HmSkipReason::SystemdSymlinkDir));
    }
    if validate_unit_name(rest).is_ok() {
        Some(HmEntryDisposition::UserUnit(rest.to_string()))
    } else {
        Some(HmEntryDisposition::Skip(HmSkipReason::InvalidUserUnit))
    }
}

fn reactive_hook_for_path(rel_path: &str) -> Option<&'static str> {
    if rel_path.starts_with(".config/niri/") {
        return Some(NIRI_RELOAD_HOOK);
    }
    if THEME_REACTIVE_PREFIXES.iter().any(|prefix| rel_path.starts_with(prefix)) {
        return Some(ONIX_THEME_SEED_HOOK);
    }
    None
}

/// Returns `true` when `path` is a clean canonical path inside `/nix/store/` or `/mantle/store/`.
pub fn is_store_backed_path(path: &str) -> bool {
    let has_store_prefix =
        STORE_ROOT_PREFIXES.iter().any(|prefix| path.starts_with(prefix) && path.len() > prefix.len());
    if !has_store_prefix {
        return false;
    }
    if path.contains('\0') || path.contains('\\') || path.chars().any(char::is_control) {
        return false;
    }
    path.trim_start_matches('/')
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

const fn default_none_string() -> Option<String> {
    None
}
