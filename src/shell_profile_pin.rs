//! Atomic devShell `--profile <GC_ROOT>` symlink and retained GC-root pinning.
//!
//! Pins the realized devShell output path (plus any `--with` store paths) as
//! durable `ExplicitPin` retention interests in Mantle's store DB, atomically
//! swaps the `<profile_path>` symlink so concurrent `direnv` or shell sessions
//! never observe a missing link, and tracks the pinned generation in a sibling
//! `<profile_path>.mantle-roots.json` sidecar so re-pinning cleanly releases
//! superseded store paths for garbage collection.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crunch_store::StoreHandle;
use crunch_store::list_interest_reports;
use crunch_store::store_retention_runtime_policy;
use nix_compat::store_path::StorePath;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

pub const SHELL_PROFILE_SIDECAR_SUFFIX: &str = ".mantle-roots.json";
pub const SHELL_PROFILE_SIDECAR_SCHEMA_VERSION: u32 = 1;

const DEVSHELL_PROFILE_OWNER_DOMAIN: &[u8] = b"mantle.devshell-profile.owner.v1\0";
const OWNER_LABEL_PREFIX: &str = "devshell-profile-";
// "devshell-profile-" (17 bytes) + 40 lowercase hex chars = 57 bytes (<= 64-byte operator_owner bound).
const OWNER_DIGEST_HEX_LEN: usize = 40;
const MAX_OPERATOR_OWNER_LABEL_BYTES: usize = 64;
const MAX_PIN_REASON_BYTES: usize = 256;
const MAX_SIDECAR_BYTES: u64 = 1_048_576;
const MAX_TEMP_SYMLINK_ATTEMPTS: u32 = 64;

static TEMP_SYMLINK_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellProfilePinRequest {
    pub profile_path: PathBuf,
    pub shell_name: String,
    pub store_paths: Vec<String>,
    pub physical_target: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellProfilePinReport {
    pub profile_path: PathBuf,
    pub canonical_profile_path: PathBuf,
    pub sidecar_path: PathBuf,
    pub physical_target: PathBuf,
    pub shell_name: String,
    pub owner_label: String,
    pub owner_scope: String,
    pub reason: String,
    pub pinned_store_paths: Vec<String>,
    pub released_store_paths: Vec<String>,
}

#[derive(Debug)]
pub enum ShellProfilePinError {
    EmptyStorePaths,
    TooManyStorePaths { count: usize, limit: usize },
    InvalidProfilePath(String),
    InvalidPhysicalTarget(String),
    InvalidShellName(String),
    InvalidStorePath { path: String, store_dir: String },
    MissingStorePath { path: String },
    Io { context: String, source: std::io::Error },
    Sidecar(String),
    Store(crunch_store::Error),
}

impl std::fmt::Display for ShellProfilePinError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyStorePaths => formatter.write_str("devshell profile pin requires at least one store path"),
            Self::TooManyStorePaths { count, limit } => {
                write!(formatter, "devshell profile pin has {count} store paths, exceeding limit {limit}")
            }
            Self::InvalidProfilePath(detail) => write!(formatter, "invalid devshell profile path: {detail}"),
            Self::InvalidPhysicalTarget(detail) => write!(formatter, "invalid devshell physical target: {detail}"),
            Self::InvalidShellName(detail) => write!(formatter, "invalid devshell name for profile pin: {detail}"),
            Self::InvalidStorePath { path, store_dir } => {
                write!(formatter, "store path is not a valid logical path under {store_dir}: {path}")
            }
            Self::MissingStorePath { path } => {
                write!(formatter, "cannot pin devshell store path absent from store metadata: {path}")
            }
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Sidecar(detail) => write!(formatter, "devshell profile sidecar error: {detail}"),
            Self::Store(error) => write!(formatter, "store root registry error: {error}"),
        }
    }
}

impl std::error::Error for ShellProfilePinError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Store(error) => Some(error),
            Self::EmptyStorePaths
            | Self::TooManyStorePaths { .. }
            | Self::InvalidProfilePath(_)
            | Self::InvalidPhysicalTarget(_)
            | Self::InvalidShellName(_)
            | Self::InvalidStorePath { .. }
            | Self::MissingStorePath { .. }
            | Self::Sidecar(_) => None,
        }
    }
}

impl From<crunch_store::Error> for ShellProfilePinError {
    fn from(error: crunch_store::Error) -> Self {
        Self::Store(error)
    }
}

impl From<ShellProfilePinError> for RunError {
    fn from(error: ShellProfilePinError) -> Self {
        RunError::Build(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellProfileSidecar {
    schema_version: u32,
    owner_label: String,
    canonical_profile_path: PathBuf,
    shell_name: String,
    reason: String,
    store_paths: Vec<String>,
}

struct ValidatedStorePath {
    store_path: StorePath<String>,
    logical_path: String,
}

struct ResolvedProfileLocation {
    parent_dir: PathBuf,
    canonical_profile_path: PathBuf,
}

/// Compute the sidecar manifest path `<profile_path>.mantle-roots.json`.
#[must_use]
pub fn sidecar_path_for(profile_path: &Path) -> PathBuf {
    debug_assert!(!profile_path.as_os_str().is_empty());
    let mut os = profile_path.as_os_str().to_os_string();
    os.push(SHELL_PROFILE_SIDECAR_SUFFIX);
    let sidecar = PathBuf::from(os);
    debug_assert!(sidecar.as_os_str().len() > profile_path.as_os_str().len());
    sidecar
}

/// Derive a deterministic, bounded (`<= 64` bytes) operator owner label for a
/// canonical devShell profile path, matching `crunch_store`'s retention policy.
#[must_use]
pub fn devshell_profile_owner_label(canonical_profile_path: &Path) -> String {
    debug_assert!(!canonical_profile_path.as_os_str().is_empty());
    let mut hasher = blake3::Hasher::new();
    hasher.update(DEVSHELL_PROFILE_OWNER_DOMAIN);
    hasher.update(canonical_profile_path.as_os_str().as_encoded_bytes());
    let digest_hex = hasher.finalize().to_hex();
    let label = format!("{OWNER_LABEL_PREFIX}{}", &digest_hex[..OWNER_DIGEST_HEX_LEN]);
    assert!(label.len() <= MAX_OPERATOR_OWNER_LABEL_BYTES, "devshell profile owner label must fit policy bound");
    assert!(
        label.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
        "devshell profile owner label must use valid operator label characters"
    );
    label
}

/// Full store `owner_scope` recorded for a canonical devShell profile path.
#[must_use]
pub fn devshell_profile_owner_scope(canonical_profile_path: &Path) -> String {
    let label = devshell_profile_owner_label(canonical_profile_path);
    let scope = format!("operator:{label}");
    debug_assert!(scope.starts_with("operator:"));
    scope
}

/// Format and validate the GC-root pin reason for a devShell profile.
pub fn devshell_profile_reason(shell_name: &str) -> Result<String, ShellProfilePinError> {
    if shell_name.is_empty() {
        return Err(ShellProfilePinError::InvalidShellName("shell_name must not be empty".to_string()));
    }
    if shell_name.chars().any(char::is_control) {
        return Err(ShellProfilePinError::InvalidShellName(
            "shell_name must not contain control characters".to_string(),
        ));
    }
    let reason = format!("mantle shell --profile ({shell_name})");
    if reason.len() > MAX_PIN_REASON_BYTES {
        return Err(ShellProfilePinError::InvalidShellName(format!(
            "pin reason exceeds {MAX_PIN_REASON_BYTES}-byte store limit"
        )));
    }
    assert!(!reason.is_empty());
    assert!(reason.len() <= MAX_PIN_REASON_BYTES);
    Ok(reason)
}

/// Atomically pin a devShell `--profile <PATH>` symlink and register its store
/// paths as retained GC roots in Mantle's store DB.
pub async fn pin_devshell_profile(
    store: &StoreHandle,
    req: &ShellProfilePinRequest,
) -> Result<ShellProfilePinReport, ShellProfilePinError> {
    validate_physical_target(&req.physical_target)?;
    validate_profile_path_syntax(&req.profile_path)?;
    let reason = devshell_profile_reason(&req.shell_name)?;
    let validated_paths = validate_and_dedup_store_paths(&req.store_paths, store.store_dir())?;
    preflight_store_paths_exist(store, &validated_paths).await?;

    let location = resolve_profile_location_creating_parents(&req.profile_path)?;
    reject_existing_directory(&location.canonical_profile_path)?;

    let owner_label = devshell_profile_owner_label(&location.canonical_profile_path);
    let owner_scope = format!("operator:{owner_label}");
    let sidecar_path = sidecar_path_for(&location.canonical_profile_path);
    let prior_sidecar = read_sidecar_if_present(&sidecar_path)?;

    let pinned_store_paths =
        register_profile_roots(store, &validated_paths, &owner_label, &owner_scope, &reason).await?;
    atomic_replace_symlink(&location.parent_dir, &location.canonical_profile_path, &req.physical_target)?;

    let updated_sidecar = ShellProfileSidecar {
        schema_version: SHELL_PROFILE_SIDECAR_SCHEMA_VERSION,
        owner_label: owner_label.clone(),
        canonical_profile_path: location.canonical_profile_path.clone(),
        shell_name: req.shell_name.clone(),
        reason: reason.clone(),
        store_paths: pinned_store_paths.clone(),
    };
    write_sidecar_atomic(&location.parent_dir, &sidecar_path, &updated_sidecar)?;

    let released_store_paths = release_stale_profile_roots(
        store,
        prior_sidecar.as_ref(),
        &owner_label,
        &owner_scope,
        &reason,
        &pinned_store_paths,
    )?;

    assert_eq!(pinned_store_paths.len(), validated_paths.len());
    assert!(pinned_store_paths.iter().all(|path| !released_store_paths.contains(path)));
    Ok(ShellProfilePinReport {
        profile_path: req.profile_path.clone(),
        canonical_profile_path: location.canonical_profile_path,
        sidecar_path,
        physical_target: req.physical_target.clone(),
        shell_name: req.shell_name.clone(),
        owner_label,
        owner_scope,
        reason,
        pinned_store_paths,
        released_store_paths,
    })
}

/// Remove a devShell `--profile <PATH>` symlink, its sidecar manifest, and all
/// GC roots owned by that profile path. Returns the number of GC root interests
/// removed.
pub fn unpin_devshell_profile(store: &StoreHandle, profile_path: &Path) -> Result<usize, ShellProfilePinError> {
    validate_profile_path_syntax(profile_path)?;
    let (location, parent_exists) = resolve_profile_location_existing(profile_path)?;
    if parent_exists {
        reject_existing_directory(&location.canonical_profile_path)?;
    }

    let owner_label = devshell_profile_owner_label(&location.canonical_profile_path);
    let sidecar_path = sidecar_path_for(&location.canonical_profile_path);
    let prior_sidecar = if parent_exists {
        read_sidecar_if_present(&sidecar_path)?
    } else {
        None
    };

    let mut owner_labels = BTreeSet::new();
    owner_labels.insert(owner_label);
    if let Some(sidecar) = &prior_sidecar {
        owner_labels.insert(sidecar.owner_label.clone());
    }

    let unpinned_count = release_all_interests_for_owners(store, &owner_labels)?;
    if parent_exists {
        remove_file_if_present(&location.canonical_profile_path, "removing devshell profile symlink")?;
        remove_file_if_present(&sidecar_path, "removing devshell profile sidecar")?;
        sync_dir(&location.parent_dir)?;
    }

    assert!(!owner_labels.is_empty());
    assert!(!location.canonical_profile_path.as_os_str().is_empty());
    Ok(unpinned_count)
}

fn validate_physical_target(physical_target: &Path) -> Result<(), ShellProfilePinError> {
    if physical_target.as_os_str().is_empty() {
        return Err(ShellProfilePinError::InvalidPhysicalTarget("physical_target must not be empty".to_string()));
    }
    Ok(())
}

fn validate_profile_path_syntax(profile_path: &Path) -> Result<(), ShellProfilePinError> {
    let encoded = profile_path.as_os_str().as_encoded_bytes();
    if encoded.is_empty() {
        return Err(ShellProfilePinError::InvalidProfilePath("profile_path must not be empty".to_string()));
    }
    if encoded.ends_with(b"/") || encoded == b"." || encoded.ends_with(b"/.") {
        return Err(ShellProfilePinError::InvalidProfilePath(format!(
            "profile_path must name a symlink leaf, not a directory: {}",
            profile_path.display()
        )));
    }
    if !matches!(profile_path.components().next_back(), Some(Component::Normal(_)))
        || profile_path.file_name().is_none()
    {
        return Err(ShellProfilePinError::InvalidProfilePath(format!(
            "profile_path must end in a normal file name: {}",
            profile_path.display()
        )));
    }
    Ok(())
}

fn validate_and_dedup_store_paths(
    raw_paths: &[String],
    store_dir: &str,
) -> Result<Vec<ValidatedStorePath>, ShellProfilePinError> {
    assert!(!store_dir.is_empty(), "store_dir must not be empty");
    if raw_paths.is_empty() {
        return Err(ShellProfilePinError::EmptyStorePaths);
    }
    let max_roots = store_retention_runtime_policy().limits.max_roots;
    if raw_paths.len() > max_roots {
        return Err(ShellProfilePinError::TooManyStorePaths {
            count: raw_paths.len(),
            limit: max_roots,
        });
    }
    let mut seen = BTreeSet::new();
    let mut validated = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let store_path =
            StorePath::<String>::from_absolute_path_with_prefix(raw.as_bytes(), store_dir).map_err(|_| {
                ShellProfilePinError::InvalidStorePath {
                    path: raw.clone(),
                    store_dir: store_dir.to_string(),
                }
            })?;
        let logical_path = store_path.to_absolute_path_with_prefix(store_dir);
        if seen.insert(logical_path.clone()) {
            validated.push(ValidatedStorePath {
                store_path,
                logical_path,
            });
        }
    }
    assert!(!validated.is_empty());
    assert!(validated.len() <= raw_paths.len());
    Ok(validated)
}

async fn preflight_store_paths_exist(
    store: &StoreHandle,
    paths: &[ValidatedStorePath],
) -> Result<(), ShellProfilePinError> {
    assert!(!paths.is_empty());
    let pathinfo = store.pathinfo_service();
    for entry in paths {
        let stored = pathinfo.get(*entry.store_path.digest()).await.map_err(|error| {
            crunch_store::Error::RootRegistry(format!("reading PathInfo for {}: {error}", entry.logical_path))
        })?;
        let Some(stored) = stored else {
            return Err(ShellProfilePinError::MissingStorePath {
                path: entry.logical_path.clone(),
            });
        };
        if stored.store_path != entry.store_path {
            return Err(ShellProfilePinError::Store(crunch_store::Error::RootRegistry(format!(
                "PathInfo digest collision for {}: stored {}",
                entry.logical_path, stored.store_path
            ))));
        }
    }
    Ok(())
}

fn absolutize_profile_path(profile_path: &Path) -> Result<PathBuf, ShellProfilePinError> {
    if profile_path.is_absolute() {
        return Ok(profile_path.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|source| ShellProfilePinError::Io {
        context: "reading current working directory for devshell profile path".to_string(),
        source,
    })?;
    Ok(cwd.join(profile_path))
}

fn resolve_profile_location_creating_parents(
    profile_path: &Path,
) -> Result<ResolvedProfileLocation, ShellProfilePinError> {
    let absolute = absolutize_profile_path(profile_path)?;
    let parent = absolute.parent().ok_or_else(|| {
        ShellProfilePinError::InvalidProfilePath(format!("profile_path has no parent: {}", profile_path.display()))
    })?;
    let file_name = absolute.file_name().ok_or_else(|| {
        ShellProfilePinError::InvalidProfilePath(format!("profile_path has no file name: {}", profile_path.display()))
    })?;
    std::fs::create_dir_all(parent).map_err(|source| ShellProfilePinError::Io {
        context: format!("creating parent directories for {}", profile_path.display()),
        source,
    })?;
    let canonical_parent = std::fs::canonicalize(parent).map_err(|source| ShellProfilePinError::Io {
        context: format!("canonicalizing parent directory {}", parent.display()),
        source,
    })?;
    let canonical_profile_path = canonical_parent.join(file_name);
    assert!(canonical_parent.is_dir());
    assert!(canonical_profile_path.is_absolute());
    Ok(ResolvedProfileLocation {
        parent_dir: canonical_parent,
        canonical_profile_path,
    })
}

fn resolve_profile_location_existing(
    profile_path: &Path,
) -> Result<(ResolvedProfileLocation, bool), ShellProfilePinError> {
    let absolute = absolutize_profile_path(profile_path)?;
    let parent = absolute.parent().ok_or_else(|| {
        ShellProfilePinError::InvalidProfilePath(format!("profile_path has no parent: {}", profile_path.display()))
    })?;
    let file_name = absolute.file_name().ok_or_else(|| {
        ShellProfilePinError::InvalidProfilePath(format!("profile_path has no file name: {}", profile_path.display()))
    })?;
    match std::fs::canonicalize(parent) {
        Ok(canonical_parent) => {
            let canonical_profile_path = canonical_parent.join(file_name);
            assert!(canonical_profile_path.is_absolute());
            Ok((
                ResolvedProfileLocation {
                    parent_dir: canonical_parent,
                    canonical_profile_path,
                },
                true,
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((
            ResolvedProfileLocation {
                parent_dir: parent.to_path_buf(),
                canonical_profile_path: absolute,
            },
            false,
        )),
        Err(source) => Err(ShellProfilePinError::Io {
            context: format!("canonicalizing parent directory {}", parent.display()),
            source,
        }),
    }
}

fn reject_existing_directory(path: &Path) -> Result<(), ShellProfilePinError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Err(ShellProfilePinError::InvalidProfilePath(format!(
            "profile_path points to an existing directory: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ShellProfilePinError::Io {
            context: format!("inspecting profile path {}", path.display()),
            source,
        }),
    }
}

async fn register_profile_roots(
    store: &StoreHandle,
    validated_paths: &[ValidatedStorePath],
    owner_label: &str,
    owner_scope: &str,
    reason: &str,
) -> Result<Vec<String>, ShellProfilePinError> {
    assert!(!validated_paths.is_empty());
    let mut pinned = Vec::with_capacity(validated_paths.len());
    for entry in validated_paths {
        let record = store.pin_retained_root(&entry.logical_path, owner_label, reason).await?;
        assert_eq!(record.logical_path, entry.logical_path);
        assert_eq!(record.owner_scope, owner_scope);
        pinned.push(record.logical_path);
    }
    assert_eq!(pinned.len(), validated_paths.len());
    Ok(pinned)
}

fn atomic_replace_symlink(
    parent_dir: &Path,
    canonical_profile_path: &Path,
    physical_target: &Path,
) -> Result<(), ShellProfilePinError> {
    assert!(parent_dir.is_dir());
    assert!(!physical_target.as_os_str().is_empty());
    let mut created_temp = None;
    for _ in 0..MAX_TEMP_SYMLINK_ATTEMPTS {
        let seq = TEMP_SYMLINK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent_dir.join(format!(".mantle-profile-pin.{}.{seq}.tmp", std::process::id()));
        match create_symlink(physical_target, &candidate) {
            Ok(()) => {
                created_temp = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(ShellProfilePinError::Io {
                    context: format!("creating temporary profile symlink {}", candidate.display()),
                    source,
                });
            }
        }
    }
    let temp_link = created_temp.ok_or_else(|| ShellProfilePinError::Io {
        context: format!("exhausted temporary symlink attempts in {}", parent_dir.display()),
        source: std::io::Error::new(std::io::ErrorKind::AlreadyExists, "temporary symlink name collision"),
    })?;

    if let Err(source) = std::fs::rename(&temp_link, canonical_profile_path) {
        let _ = std::fs::remove_file(&temp_link);
        return Err(ShellProfilePinError::Io {
            context: format!(
                "atomically replacing profile symlink {} -> {}",
                canonical_profile_path.display(),
                physical_target.display()
            ),
            source,
        });
    }
    sync_dir(parent_dir)?;
    Ok(())
}

fn read_sidecar_if_present(sidecar_path: &Path) -> Result<Option<ShellProfileSidecar>, ShellProfilePinError> {
    let metadata = match std::fs::symlink_metadata(sidecar_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ShellProfilePinError::Io {
                context: format!("inspecting profile sidecar {}", sidecar_path.display()),
                source,
            });
        }
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(ShellProfilePinError::Sidecar(format!(
            "sidecar is not a regular file: {}",
            sidecar_path.display()
        )));
    }
    if metadata.len() > MAX_SIDECAR_BYTES {
        return Err(ShellProfilePinError::Sidecar(format!(
            "sidecar exceeds {MAX_SIDECAR_BYTES}-byte bound: {}",
            sidecar_path.display()
        )));
    }
    let mut bytes = Vec::new();
    File::open(sidecar_path)
        .map_err(|source| ShellProfilePinError::Io {
            context: format!("opening profile sidecar {}", sidecar_path.display()),
            source,
        })?
        .take(MAX_SIDECAR_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| ShellProfilePinError::Io {
            context: format!("reading profile sidecar {}", sidecar_path.display()),
            source,
        })?;
    if u64::try_from(bytes.len()).map_or(true, |len| len > MAX_SIDECAR_BYTES) {
        return Err(ShellProfilePinError::Sidecar(format!(
            "sidecar exceeds {MAX_SIDECAR_BYTES}-byte read bound: {}",
            sidecar_path.display()
        )));
    }
    let sidecar: ShellProfileSidecar = serde_json::from_slice(&bytes)
        .map_err(|error| ShellProfilePinError::Sidecar(format!("parsing {}: {error}", sidecar_path.display())))?;
    if sidecar.schema_version != SHELL_PROFILE_SIDECAR_SCHEMA_VERSION {
        return Err(ShellProfilePinError::Sidecar(format!(
            "unsupported sidecar schema version {} in {}",
            sidecar.schema_version,
            sidecar_path.display()
        )));
    }
    if sidecar.owner_label.is_empty() || sidecar.reason.is_empty() {
        return Err(ShellProfilePinError::Sidecar(format!(
            "sidecar owner_label or reason is empty in {}",
            sidecar_path.display()
        )));
    }
    Ok(Some(sidecar))
}

fn write_sidecar_atomic(
    parent_dir: &Path,
    sidecar_path: &Path,
    sidecar: &ShellProfileSidecar,
) -> Result<(), ShellProfilePinError> {
    let bytes = serde_json::to_vec_pretty(sidecar)
        .map_err(|error| ShellProfilePinError::Sidecar(format!("encoding sidecar JSON: {error}")))?;
    if u64::try_from(bytes.len()).map_or(true, |len| len > MAX_SIDECAR_BYTES) {
        return Err(ShellProfilePinError::Sidecar(format!("encoded sidecar exceeds {MAX_SIDECAR_BYTES}-byte bound")));
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent_dir).map_err(|source| ShellProfilePinError::Io {
        context: format!("creating temporary sidecar in {}", parent_dir.display()),
        source,
    })?;
    temp.write_all(&bytes).map_err(|source| ShellProfilePinError::Io {
        context: format!("writing temporary sidecar for {}", sidecar_path.display()),
        source,
    })?;
    temp.as_file().sync_all().map_err(|source| ShellProfilePinError::Io {
        context: format!("syncing temporary sidecar for {}", sidecar_path.display()),
        source,
    })?;
    temp.persist(sidecar_path).map_err(|error| ShellProfilePinError::Io {
        context: format!("persisting profile sidecar {}", sidecar_path.display()),
        source: error.error,
    })?;
    sync_dir(parent_dir)?;
    assert!(sidecar_path.is_file());
    assert!(!bytes.is_empty());
    Ok(())
}

fn release_stale_profile_roots(
    store: &StoreHandle,
    prior_sidecar: Option<&ShellProfileSidecar>,
    new_owner_label: &str,
    new_owner_scope: &str,
    new_reason: &str,
    new_pinned_paths: &[String],
) -> Result<Vec<String>, ShellProfilePinError> {
    let new_path_set: BTreeSet<&str> = new_pinned_paths.iter().map(String::as_str).collect();
    let reports = list_interest_reports(store.state_dir())?;
    let active_interests: BTreeSet<(String, String, String)> = reports
        .iter()
        .flat_map(|entry| {
            entry
                .interests
                .iter()
                .map(|fact| (fact.owner.clone(), entry.logical_path.clone(), fact.reason.clone()))
        })
        .collect();

    let mut to_release: BTreeSet<(String, String, String)> = BTreeSet::new();
    if let Some(prior) = prior_sidecar {
        let prior_owner_scope = format!("operator:{}", prior.owner_label);
        for old_path in &prior.store_paths {
            let still_matches = new_path_set.contains(old_path.as_str())
                && prior.owner_label == new_owner_label
                && prior.reason == new_reason;
            if !still_matches
                && active_interests.contains(&(prior_owner_scope.clone(), old_path.clone(), prior.reason.clone()))
            {
                to_release.insert((prior.owner_label.clone(), old_path.clone(), prior.reason.clone()));
            }
        }
    }

    for entry in &reports {
        for fact in &entry.interests {
            if fact.owner != new_owner_scope {
                continue;
            }
            let is_current = new_path_set.contains(entry.logical_path.as_str()) && fact.reason == new_reason;
            if !is_current {
                to_release.insert((new_owner_label.to_string(), entry.logical_path.clone(), fact.reason.clone()));
            }
        }
    }

    let mut released_paths = BTreeSet::new();
    for (cand_owner_label, path, cand_reason) in to_release {
        if store.unpin_retained_root(&path, &cand_owner_label, Some(&cand_reason))?.is_some()
            && !new_path_set.contains(path.as_str())
        {
            released_paths.insert(path);
        }
    }
    let released: Vec<String> = released_paths.into_iter().collect();
    assert!(released.iter().all(|path| !new_path_set.contains(path.as_str())));
    Ok(released)
}

fn release_all_interests_for_owners(
    store: &StoreHandle,
    owner_labels: &BTreeSet<String>,
) -> Result<usize, ShellProfilePinError> {
    assert!(!owner_labels.is_empty());
    let scope_to_label: Vec<(String, &str)> =
        owner_labels.iter().map(|label| (format!("operator:{label}"), label.as_str())).collect();
    let reports = list_interest_reports(store.state_dir())?;
    let mut to_release: BTreeSet<(String, String, String)> = BTreeSet::new();
    for entry in &reports {
        for fact in &entry.interests {
            if let Some((_, label)) = scope_to_label.iter().find(|(scope, _)| scope == &fact.owner) {
                to_release.insert(((*label).to_string(), entry.logical_path.clone(), fact.reason.clone()));
            }
        }
    }
    let mut removed_count: usize = 0;
    for (owner_label, path, reason) in to_release {
        if store.unpin_retained_root(&path, &owner_label, Some(&reason))?.is_some() {
            removed_count = removed_count.checked_add(1).ok_or_else(|| {
                ShellProfilePinError::Store(crunch_store::Error::RootRegistry(
                    "unpinned root count overflowed usize".to_string(),
                ))
            })?;
        }
    }
    Ok(removed_count)
}

fn remove_file_if_present(path: &Path, context: &str) -> Result<(), ShellProfilePinError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ShellProfilePinError::Io {
            context: format!("{context}: {}", path.display()),
            source,
        }),
    }
}

fn sync_dir(path: &Path) -> Result<(), ShellProfilePinError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| ShellProfilePinError::Io {
            context: format!("syncing directory {}", path.display()),
            source,
        })
}

#[cfg(unix)]
fn create_symlink(target: &Path, link_path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link_path)
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, _link_path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "devshell profile pinning requires Unix symlinks",
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use crunch_store::StoreBackend;
    use crunch_store::StoreConfig;
    use crunch_store::StoreMutationGuard;
    use nix_compat::narinfo::SigningKey;
    use nix_compat::narinfo::VerifyingKey;
    use nix_compat::narinfo::fingerprint_with_store_dir;
    use snix_store::path_info::PathInfo;

    use super::*;

    const TEST_STORE_PREFIX: &str = "/nix/store";

    struct StoreFixture {
        root: tempfile::TempDir,
        backend: StoreBackend,
        signing: SigningKey<ed25519_dalek::SigningKey>,
    }

    struct SeededPath {
        store_path: StorePath<String>,
        logical_path: String,
        physical_dir: PathBuf,
    }

    impl StoreFixture {
        fn new(backend: StoreBackend) -> Self {
            let root = tempfile::tempdir().expect("tempdir");
            std::fs::create_dir_all(root.path().join("state")).expect("create state dir");
            std::fs::create_dir_all(root.path().join("outputs")).expect("create outputs dir");
            let raw = ed25519_dalek::SigningKey::from_bytes(&[73; 32]);
            let verifying = VerifyingKey::new("shell-profile-pin-test".to_string(), raw.verifying_key());
            let signing = SigningKey::new("shell-profile-pin-test".to_string(), raw);
            std::fs::write(root.path().join("state/casita-trusted-public-keys"), format!("{verifying}\n"))
                .expect("write casita trusted keys");
            Self { root, backend, signing }
        }

        fn config(&self) -> StoreConfig {
            StoreConfig::new(
                self.backend,
                self.root.path().join("state"),
                self.root.path().join("outputs"),
                TEST_STORE_PREFIX.to_string(),
            )
        }

        async fn open_store(&self) -> StoreHandle {
            StoreHandle::open(self.config()).await.expect("open store")
        }

        async fn seed_store_dir(&self, store: &StoreHandle, name: &str, digest_seed: u8) -> SeededPath {
            let stage = self.root.path().join(format!("stage-{name}-{digest_seed}"));
            std::fs::create_dir_all(stage.join("bin")).expect("create stage bin");
            let script = stage.join("bin").join(name);
            std::fs::write(&script, format!("#!/bin/sh\necho {name}-{digest_seed}\n")).expect("write script");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod script");

            let node = store.transfer_objects().ingest_host_path(&stage).await.expect("ingest stage");
            let nar = crunch_nar::observe_path_blocking(
                stage,
                crunch_nar::FilesystemNarRequest::new(
                    nix_compat::nixhash::HashAlgo::Sha256,
                    crunch_nar::CaseHackPolicy::native(),
                    1_048_576,
                ),
            )
            .await
            .expect("observe nar");

            let store_path =
                StorePath::from_name_and_digest_fixed(name, [digest_seed; 20]).expect("valid test store path");
            let logical_path = store_path.to_absolute_path_with_prefix(TEST_STORE_PREFIX);
            let mut info = PathInfo {
                store_path: store_path.clone(),
                node: node.clone(),
                references: Vec::new(),
                nar_size: nar.nar_size,
                nar_sha256: nar.digest.digest_as_bytes().try_into().expect("32-byte sha256"),
                signatures: Vec::new(),
                deriver: None,
                ca: None,
            };
            let refs = Vec::<nix_compat::store_path::StorePathRef<'_>>::new();
            let fingerprint = fingerprint_with_store_dir(
                &store_path.as_ref(),
                &info.nar_sha256,
                info.nar_size,
                refs.iter(),
                TEST_STORE_PREFIX,
            );
            info.signatures.push(self.signing.sign(fingerprint.as_bytes()).to_owned());
            store.pathinfo_service().put(info).await.expect("put pathinfo");
            store
                .transfer_objects()
                .export_node_to_output(&node, &logical_path)
                .await
                .expect("export to output dir");

            let physical_dir = self.root.path().join("outputs").join(store_path.to_string());
            assert!(physical_dir.is_dir(), "exported physical dir must exist");
            SeededPath {
                store_path,
                logical_path,
                physical_dir,
            }
        }

        async fn run_gc(&self) -> crunch_store::GcReport {
            let guard = StoreMutationGuard::try_acquire(&self.config().state_dir).expect("acquire mutation guard");
            let mut store = self.open_store().await;
            store.recover_casita_gc_under_guard(&guard).await.expect("recover gc");
            let plan = store.garbage_collect_under_guard(&guard, None).await.expect("plan gc");
            let executed = store.garbage_collect_under_guard(&guard, Some(&plan.plan_id)).await.expect("execute gc");
            assert!(executed.execution_complete);
            executed
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pin_creates_symlink_protects_pinned_paths_and_reclaims_unpinned_paths() {
        for backend in [StoreBackend::Snix, StoreBackend::Casita] {
            let fixture = StoreFixture::new(backend);
            let store = fixture.open_store().await;
            let shell_v1 = fixture.seed_store_dir(&store, "devshell-v1", 11).await;
            let with_tool = fixture.seed_store_dir(&store, "with-ripgrep", 12).await;
            let unpinned = fixture.seed_store_dir(&store, "ephemeral-build", 13).await;

            let profile_path = fixture.root.path().join("project/.direnv/mantle-profile");
            let report = pin_devshell_profile(
                &store,
                &ShellProfilePinRequest {
                    profile_path: profile_path.clone(),
                    shell_name: "default".to_string(),
                    store_paths: vec![shell_v1.logical_path.clone(), with_tool.logical_path.clone()],
                    physical_target: shell_v1.physical_dir.clone(),
                },
            )
            .await
            .expect("pin devshell profile");

            assert_eq!(report.pinned_store_paths, vec![shell_v1.logical_path.clone(), with_tool.logical_path.clone()]);
            assert!(report.released_store_paths.is_empty());
            assert_eq!(report.reason, "mantle shell --profile (default)");
            assert!(report.owner_label.starts_with(OWNER_LABEL_PREFIX));
            assert_eq!(report.owner_scope, format!("operator:{}", report.owner_label));
            assert_eq!(std::fs::read_link(&profile_path).expect("read symlink"), shell_v1.physical_dir);
            assert!(report.sidecar_path.is_file());
            drop(store);

            let gc = fixture.run_gc().await;
            assert!(!gc.candidate_paths.contains(&shell_v1.logical_path));
            assert!(!gc.candidate_paths.contains(&with_tool.logical_path));
            assert!(gc.candidate_paths.contains(&unpinned.logical_path));

            let store = fixture.open_store().await;
            assert!(store.pathinfo_service().get(*shell_v1.store_path.digest()).await.expect("get shell").is_some());
            assert!(store.pathinfo_service().get(*with_tool.store_path.digest()).await.expect("get with").is_some());
            assert!(store.pathinfo_service().get(*unpinned.store_path.digest()).await.expect("get unpinned").is_none());
            assert!(shell_v1.physical_dir.is_dir());
            assert!(with_tool.physical_dir.is_dir());
            assert!(!unpinned.physical_dir.exists());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repin_swaps_symlink_atomically_protects_new_generation_and_releases_old_for_gc() {
        for backend in [StoreBackend::Snix, StoreBackend::Casita] {
            let fixture = StoreFixture::new(backend);
            let store = fixture.open_store().await;
            let shell_v1 = fixture.seed_store_dir(&store, "devshell-gen1", 21).await;
            let shell_v2 = fixture.seed_store_dir(&store, "devshell-gen2", 22).await;
            let shared_with = fixture.seed_store_dir(&store, "shared-with", 23).await;

            let profile_path = fixture.root.path().join(".direnv/mantle-profile");
            let gen1 = pin_devshell_profile(
                &store,
                &ShellProfilePinRequest {
                    profile_path: profile_path.clone(),
                    shell_name: "dev".to_string(),
                    store_paths: vec![shell_v1.logical_path.clone(), shared_with.logical_path.clone()],
                    physical_target: shell_v1.physical_dir.clone(),
                },
            )
            .await
            .expect("pin gen1");
            assert_eq!(std::fs::read_link(&profile_path).expect("read gen1 link"), shell_v1.physical_dir);

            let gen2 = pin_devshell_profile(
                &store,
                &ShellProfilePinRequest {
                    profile_path: profile_path.clone(),
                    shell_name: "ci".to_string(),
                    store_paths: vec![shell_v2.logical_path.clone(), shared_with.logical_path.clone()],
                    physical_target: shell_v2.physical_dir.clone(),
                },
            )
            .await
            .expect("pin gen2");

            assert_eq!(gen2.owner_label, gen1.owner_label);
            assert_eq!(gen2.pinned_store_paths, vec![shell_v2.logical_path.clone(), shared_with.logical_path.clone()]);
            assert_eq!(gen2.released_store_paths, vec![shell_v1.logical_path.clone()]);
            assert_eq!(std::fs::read_link(&profile_path).expect("read gen2 link"), shell_v2.physical_dir);

            // Verify shared_with carries only the new reason interest (no stale "dev" interest leak).
            let interests = list_interest_reports(store.state_dir()).expect("list interests");
            let shared_entry = interests
                .iter()
                .find(|entry| entry.logical_path == shared_with.logical_path)
                .expect("shared_with must be retained");
            assert_eq!(shared_entry.interests.len(), 1);
            assert_eq!(shared_entry.interests[0].reason, "mantle shell --profile (ci)");
            drop(store);

            let gc = fixture.run_gc().await;
            assert!(gc.candidate_paths.contains(&shell_v1.logical_path));
            assert!(!gc.candidate_paths.contains(&shell_v2.logical_path));
            assert!(!gc.candidate_paths.contains(&shared_with.logical_path));

            let store = fixture.open_store().await;
            assert!(store.pathinfo_service().get(*shell_v1.store_path.digest()).await.expect("get v1").is_none());
            assert!(store.pathinfo_service().get(*shell_v2.store_path.digest()).await.expect("get v2").is_some());
            assert!(
                store.pathinfo_service().get(*shared_with.store_path.digest()).await.expect("get shared").is_some()
            );
            assert!(!shell_v1.physical_dir.exists());
            assert!(shell_v2.physical_dir.is_dir());
            assert!(shared_with.physical_dir.is_dir());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unpin_cleans_up_symlink_sidecar_and_gc_roots_and_is_idempotent() {
        let fixture = StoreFixture::new(StoreBackend::Snix);
        let store = fixture.open_store().await;
        let shell = fixture.seed_store_dir(&store, "devshell-unpin", 31).await;
        let extra = fixture.seed_store_dir(&store, "with-extra", 32).await;

        let profile_path = fixture.root.path().join("profiles/active-shell");
        let report = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: profile_path.clone(),
                shell_name: "default".to_string(),
                store_paths: vec![shell.logical_path.clone(), extra.logical_path.clone()],
                physical_target: shell.physical_dir.clone(),
            },
        )
        .await
        .expect("pin profile");

        assert!(std::fs::symlink_metadata(&profile_path).is_ok());
        assert!(report.sidecar_path.is_file());

        let removed = unpin_devshell_profile(&store, &profile_path).expect("unpin profile");
        assert_eq!(removed, 2);
        assert!(std::fs::symlink_metadata(&profile_path).is_err());
        assert!(!report.sidecar_path.exists());

        // Second unpin is cleanly idempotent.
        let removed_again = unpin_devshell_profile(&store, &profile_path).expect("second unpin");
        assert_eq!(removed_again, 0);
        drop(store);

        let gc = fixture.run_gc().await;
        assert!(gc.candidate_paths.contains(&shell.logical_path));
        assert!(gc.candidate_paths.contains(&extra.logical_path));

        let store = fixture.open_store().await;
        assert!(store.pathinfo_service().get(*shell.store_path.digest()).await.expect("get shell").is_none());
        assert!(store.pathinfo_service().get(*extra.store_path.digest()).await.expect("get extra").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn distinct_profiles_sharing_a_store_path_retain_independently() {
        let fixture = StoreFixture::new(StoreBackend::Snix);
        let store = fixture.open_store().await;
        let shared = fixture.seed_store_dir(&store, "shared-devshell", 41).await;

        let profile_a = fixture.root.path().join("work-a/.direnv/mantle-profile");
        let profile_b = fixture.root.path().join("work-b/.direnv/mantle-profile");

        let report_a = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: profile_a.clone(),
                shell_name: "default".to_string(),
                store_paths: vec![shared.logical_path.clone()],
                physical_target: shared.physical_dir.clone(),
            },
        )
        .await
        .expect("pin profile_a");

        let report_b = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: profile_b.clone(),
                shell_name: "default".to_string(),
                store_paths: vec![shared.logical_path.clone()],
                physical_target: shared.physical_dir.clone(),
            },
        )
        .await
        .expect("pin profile_b");

        assert_ne!(report_a.owner_label, report_b.owner_label);

        assert_eq!(unpin_devshell_profile(&store, &profile_a).expect("unpin a"), 1);
        drop(store);

        // Profile B still protects the shared store path.
        let gc_after_a = fixture.run_gc().await;
        assert!(!gc_after_a.candidate_paths.contains(&shared.logical_path));

        let store = fixture.open_store().await;
        assert_eq!(unpin_devshell_profile(&store, &profile_b).expect("unpin b"), 1);
        drop(store);

        // Once Profile B is also unpinned, GC reclaims the shared store path.
        let gc_after_b = fixture.run_gc().await;
        assert!(gc_after_b.candidate_paths.contains(&shared.logical_path));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_empty_outside_prefix_missing_and_invalid_inputs_fail_closed() {
        let fixture = StoreFixture::new(StoreBackend::Snix);
        let store = fixture.open_store().await;
        let valid = fixture.seed_store_dir(&store, "valid-shell", 51).await;
        let missing = StorePath::<String>::from_name_and_digest_fixed("missing-shell", [52; 20])
            .expect("valid missing store path")
            .to_absolute_path_with_prefix(TEST_STORE_PREFIX);

        let untouched_profile = fixture.root.path().join("never-created/profile");

        // 1. Empty store_paths rejected fail-closed without creating parent dirs.
        let empty_err = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: untouched_profile.clone(),
                shell_name: "default".to_string(),
                store_paths: Vec::new(),
                physical_target: valid.physical_dir.clone(),
            },
        )
        .await
        .expect_err("empty store_paths must fail");
        assert!(matches!(empty_err, ShellProfilePinError::EmptyStorePaths));
        assert!(!untouched_profile.parent().expect("parent").exists());

        // 2. Store path outside store.store_dir() rejected fail-closed.
        let outside_path = valid.store_path.to_absolute_path_with_prefix("/other/store");
        let outside_err = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: untouched_profile.clone(),
                shell_name: "default".to_string(),
                store_paths: vec![valid.logical_path.clone(), outside_path],
                physical_target: valid.physical_dir.clone(),
            },
        )
        .await
        .expect_err("path outside store_dir must fail");
        assert!(matches!(outside_err, ShellProfilePinError::InvalidStorePath { .. }));
        assert!(store.list_retained_roots().expect("list roots").is_empty());
        assert!(!untouched_profile.parent().expect("parent").exists());

        // 3. Missing PathInfo rejected before pinning any earlier valid path in the batch.
        let missing_err = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: untouched_profile.clone(),
                shell_name: "default".to_string(),
                store_paths: vec![valid.logical_path.clone(), missing],
                physical_target: valid.physical_dir.clone(),
            },
        )
        .await
        .expect_err("missing store path must fail");
        assert!(matches!(missing_err, ShellProfilePinError::MissingStorePath { .. }));
        assert!(store.list_retained_roots().expect("list roots").is_empty());
        assert!(!untouched_profile.parent().expect("parent").exists());

        // 4. Existing directory at profile_path rejected fail-closed.
        let existing_dir = fixture.root.path().join("existing-dir");
        std::fs::create_dir(&existing_dir).expect("create existing dir");
        let dir_err = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: existing_dir,
                shell_name: "default".to_string(),
                store_paths: vec![valid.logical_path.clone()],
                physical_target: valid.physical_dir.clone(),
            },
        )
        .await
        .expect_err("existing directory must fail");
        assert!(matches!(dir_err, ShellProfilePinError::InvalidProfilePath(_)));
        assert!(store.list_retained_roots().expect("list roots").is_empty());

        // 5. Control characters in shell_name rejected fail-closed.
        let bad_name_err = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: untouched_profile,
                shell_name: "bad\nname".to_string(),
                store_paths: vec![valid.logical_path],
                physical_target: valid.physical_dir,
            },
        )
        .await
        .expect_err("control chars in shell_name must fail");
        assert!(matches!(bad_name_err, ShellProfilePinError::InvalidShellName(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn duplicate_store_paths_in_request_are_deduplicated_preserving_order() {
        let fixture = StoreFixture::new(StoreBackend::Snix);
        let store = fixture.open_store().await;
        let first = fixture.seed_store_dir(&store, "shell-primary", 61).await;
        let second = fixture.seed_store_dir(&store, "shell-extra", 62).await;

        let profile_path = fixture.root.path().join("dedup/profile");
        let report = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path,
                shell_name: "default".to_string(),
                store_paths: vec![
                    first.logical_path.clone(),
                    second.logical_path.clone(),
                    first.logical_path.clone(),
                ],
                physical_target: first.physical_dir,
            },
        )
        .await
        .expect("pin with duplicates");

        assert_eq!(report.pinned_store_paths, vec![first.logical_path, second.logical_path]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unpin_recovers_roots_without_sidecar_and_handles_missing_parent() {
        let fixture = StoreFixture::new(StoreBackend::Snix);
        let store = fixture.open_store().await;
        let shell = fixture.seed_store_dir(&store, "orphan-shell", 71).await;

        let profile_path = fixture.root.path().join("orphan/mantle-profile");
        let report = pin_devshell_profile(
            &store,
            &ShellProfilePinRequest {
                profile_path: profile_path.clone(),
                shell_name: "default".to_string(),
                store_paths: vec![shell.logical_path.clone()],
                physical_target: shell.physical_dir.clone(),
            },
        )
        .await
        .expect("pin profile");

        // Simulate missing sidecar before unpin.
        std::fs::remove_file(&report.sidecar_path).expect("delete sidecar");
        assert!(!report.sidecar_path.exists());

        let removed = unpin_devshell_profile(&store, &profile_path).expect("unpin without sidecar");
        assert_eq!(removed, 1);
        assert!(std::fs::symlink_metadata(&profile_path).is_err());

        // Missing parent directory unpin is a clean no-op.
        let nonexistent = fixture.root.path().join("no-such-dir/mantle-profile");
        assert_eq!(unpin_devshell_profile(&store, &nonexistent).expect("unpin missing parent"), 0);
        drop(store);

        let gc = fixture.run_gc().await;
        assert!(gc.candidate_paths.contains(&shell.logical_path));
    }

    #[test]
    fn sidecar_path_owner_label_and_reason_validation_invariants() {
        let dotted = Path::new("/tmp/.direnv/my.dev.profile");
        assert_eq!(sidecar_path_for(dotted), PathBuf::from("/tmp/.direnv/my.dev.profile.mantle-roots.json"));

        let label_a1 = devshell_profile_owner_label(Path::new("/work/a/.direnv/mantle-profile"));
        let label_a2 = devshell_profile_owner_label(Path::new("/work/a/.direnv/mantle-profile"));
        let label_b = devshell_profile_owner_label(Path::new("/work/b/.direnv/mantle-profile"));
        assert_eq!(label_a1, label_a2);
        assert_ne!(label_a1, label_b);
        assert!(label_a1.len() <= MAX_OPERATOR_OWNER_LABEL_BYTES);
        assert_eq!(
            devshell_profile_owner_scope(Path::new("/work/a/.direnv/mantle-profile")),
            format!("operator:{label_a1}")
        );

        assert_eq!(devshell_profile_reason("default").expect("valid reason"), "mantle shell --profile (default)");
        assert!(matches!(devshell_profile_reason(""), Err(ShellProfilePinError::InvalidShellName(_))));
        assert!(matches!(
            devshell_profile_reason(&"x".repeat(MAX_PIN_REASON_BYTES)),
            Err(ShellProfilePinError::InvalidShellName(_))
        ));
    }
}
