//! Declarative `packages` profile materialization (`<state_dir>/profiles/gen-<N>/bin`),
//! atomic `<home_dir>/.local/share/mantle-home/profile` symlink management, and orphaned profile
//! GC.

use std::collections::BTreeMap;
use std::fs;
use std::fs::OpenOptions;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use mantle_home_core::BackupEntry;
use mantle_home_core::HOME_PROFILE_REL_PATH;
use mantle_home_core::HomeLedger;
use mantle_home_core::PackageSpec;

use crate::errors::RunError;
use crate::home_cmd::apply::JournalEntry;
use crate::home_cmd::apply::capture_live_backup;
use crate::home_cmd::apply::remove_file_if_exists;
use crate::home_cmd::manifest_io::verify_home_target_no_symlink_escape;
use crate::home_cmd::storage::atomic_write_symlink;
use crate::home_cmd::storage::ensure_private_dir;
use crate::home_cmd::storage::fsync_parent_dir;

pub(super) const PROFILE_REL_PATH: &str = HOME_PROFILE_REL_PATH;
const PROFILES_DIR_NAME: &str = "profiles";
const MAX_TEMP_DIR_ATTEMPTS: u32 = 64;
const MAX_PACKAGE_BIN_ENTRIES: usize = 65_536;

/// Scan `<package.store_path>/bin` across all declared packages, verifying every store path
/// lives under `/nix/store/`, `/mantle/store/` (or an explicit `--store-prefix`), resolving
/// regular files and intra-store symlinks safely, and failing closed on conflicting bin targets.
pub(super) fn scan_package_bins(
    packages: &[PackageSpec],
    extra_store_prefix: Option<&Path>,
) -> Result<BTreeMap<String, String>, RunError> {
    if packages.is_empty() {
        return Ok(BTreeMap::new());
    }
    let allowed_roots = build_allowed_store_roots(extra_store_prefix)?;
    let mut bins = BTreeMap::<String, String>::new();

    for package in packages {
        scan_one_package(package, &allowed_roots, &mut bins)?;
    }

    Ok(bins)
}

/// Materialize an immutable generation profile directory at `<state_dir>/profiles/gen-<gen_id>`
/// with `bin/<bin_name>` symlinks pointing to each canonical target binary path.
pub(super) fn materialize_generation_profile(
    state_dir: &Path,
    gen_id: u64,
    profile_bins: &BTreeMap<String, String>,
) -> Result<PathBuf, RunError> {
    ensure_private_dir(state_dir, "mantle home state directory")?;
    let profiles_root = state_dir.join(PROFILES_DIR_NAME);
    ensure_private_dir(&profiles_root, "mantle home profiles directory")?;

    let tmp_dir = create_staging_profile_dir(&profiles_root, gen_id)?;
    let stage_res = populate_staging_profile_dir(&tmp_dir, profile_bins);
    if let Err(err) = stage_res {
        cleanup_profile_dir(&tmp_dir);
        return Err(err);
    }

    let final_dir = profiles_root.join(format!("gen-{gen_id}"));
    if let Ok(meta) = fs::symlink_metadata(&final_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            cleanup_profile_dir(&tmp_dir);
            return Err(RunError::Eval(format!(
                "refusing non-directory or symlink at profile destination '{}'",
                final_dir.display()
            )));
        }
        fs::remove_dir_all(&final_dir).map_err(|err| {
            cleanup_profile_dir(&tmp_dir);
            RunError::Internal(format!("clearing stale profile directory '{}': {err}", final_dir.display()))
        })?;
    }

    if let Err(err) = fs::rename(&tmp_dir, &final_dir) {
        cleanup_profile_dir(&tmp_dir);
        return Err(RunError::Internal(format!(
            "atomically installing profile '{}' -> '{}': {err}",
            tmp_dir.display(),
            final_dir.display()
        )));
    }
    fsync_parent_dir(&profiles_root)?;
    Ok(final_dir)
}

/// Atomically point `<home_dir>/.local/share/mantle-home/profile` at `target_dir` (or remove it
/// when `target_dir` is `None`), journaling the previous entry and persisting any adopted backup.
pub(super) fn update_home_profile_symlink(
    home_dir: &Path,
    state_dir: &Path,
    target_dir: Option<&Path>,
    journal: &mut Vec<JournalEntry>,
    backup_blobs: Option<&mut BTreeMap<String, BackupEntry>>,
    prev_managed_dir: Option<&str>,
) -> Result<(), RunError> {
    let rel_path = Path::new(PROFILE_REL_PATH);
    verify_home_target_no_symlink_escape(home_dir, rel_path, "home profile symlink")?;
    let link_path = home_dir.join(rel_path);

    if target_dir.is_none() && fs::symlink_metadata(&link_path).is_err() {
        return Ok(());
    }

    let previous = capture_live_backup(&link_path, state_dir)?;
    let was_unmanaged = match (&previous, prev_managed_dir) {
        (BackupEntry::Symlink { target }, Some(prev)) if target == prev => false,
        _ => true,
    };
    if let Some(blobs) = backup_blobs
        && was_unmanaged
    {
        blobs.insert(PROFILE_REL_PATH.to_string(), previous.clone());
    }
    journal.push(JournalEntry {
        rel_path: PROFILE_REL_PATH.to_string(),
        previous,
    });

    match target_dir {
        Some(dir) => {
            let dir_str = dir.to_str().ok_or_else(|| {
                RunError::Internal(format!("profile directory '{}' is not valid UTF-8", dir.display()))
            })?;
            atomic_write_symlink(&link_path, dir_str)
        }
        None => remove_file_if_exists(&link_path),
    }
}

/// Return true when `<home_dir>/.local/share/mantle-home/profile` matches `expected_profile_dir`.
pub(super) fn profile_symlink_matches(home_dir: &Path, expected_profile_dir: Option<&str>) -> bool {
    let link_path = home_dir.join(PROFILE_REL_PATH);
    match expected_profile_dir {
        Some(expected) => {
            let Ok(meta) = fs::symlink_metadata(&link_path) else {
                return false;
            };
            if !meta.file_type().is_symlink() {
                return false;
            }
            let Ok(actual) = fs::read_link(&link_path) else {
                return false;
            };
            actual == Path::new(expected) && fs::metadata(expected).is_ok_and(|target_meta| target_meta.is_dir())
        }
        None => fs::symlink_metadata(&link_path).is_err(),
    }
}

/// Prune any `<state_dir>/profiles/gen-<N>` directories whose generation ID is no longer retained
/// in `ledger`.
pub(super) fn prune_orphaned_profiles(state_dir: &Path, ledger: &HomeLedger) -> Result<usize, RunError> {
    let profiles_root = state_dir.join(PROFILES_DIR_NAME);
    let read_dir = match fs::read_dir(&profiles_root) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(RunError::Internal(format!(
                "reading profiles directory '{}' for GC: {err}",
                profiles_root.display()
            )));
        }
    };
    let mut removed: usize = 0;
    for item in read_dir.flatten() {
        let name = item.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(gen_suffix) = name_str.strip_prefix("gen-") else {
            continue;
        };
        let Ok(gen_id) = gen_suffix.parse::<u64>() else {
            continue;
        };
        if ledger.generations.contains_key(&gen_id) {
            continue;
        }
        let path = item.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        fs::remove_dir_all(&path)
            .map_err(|err| RunError::Internal(format!("pruning orphaned profile '{}': {err}", path.display())))?;
        removed = removed.saturating_add(1);
    }
    if removed > 0 {
        fsync_parent_dir(&profiles_root)?;
    }
    Ok(removed)
}

/// Best-effort cleanup of a newly materialized profile directory if the apply transaction rolls
/// back before committing the ledger.
pub(super) fn cleanup_profile_dir(dir: &Path) {
    if let Ok(meta) = fs::symlink_metadata(dir)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
        && let Err(err) = fs::remove_dir_all(dir)
    {
        tracing::debug!("cleanup staged profile dir '{}' failed: {err}", dir.display());
    }
}

fn build_allowed_store_roots(extra_store_prefix: Option<&Path>) -> Result<Vec<PathBuf>, RunError> {
    let mut roots = vec![PathBuf::from("/nix/store"), PathBuf::from("/mantle/store")];
    if let Some(extra) = extra_store_prefix {
        let clean = validate_extra_store_prefix(extra)?;
        if !roots.contains(&clean) {
            roots.push(clean.clone());
        }
        if let Ok(canon) = fs::canonicalize(&clean)
            && !roots.contains(&canon)
        {
            roots.push(canon);
        }
    }
    Ok(roots)
}

fn validate_extra_store_prefix(prefix: &Path) -> Result<PathBuf, RunError> {
    if !prefix.is_absolute() {
        return Err(RunError::Eval(format!("--store-prefix '{}' must be an absolute path", prefix.display())));
    }
    for comp in prefix.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(RunError::Eval(format!(
                "--store-prefix '{}' must not contain '..' components",
                prefix.display()
            )));
        }
    }
    Ok(prefix.to_path_buf())
}

fn is_under_allowed_store(path: &Path, allowed_roots: &[PathBuf]) -> bool {
    allowed_roots.iter().any(|root| path.starts_with(root) && path != root)
}

fn scan_one_package(
    package: &PackageSpec,
    allowed_roots: &[PathBuf],
    bins: &mut BTreeMap<String, String>,
) -> Result<(), RunError> {
    let canon_pkg = verify_package_store_dir(Path::new(package.store_path()), allowed_roots)?;
    let Some(resolved_bin_dir) = resolve_package_bin_dir(&canon_pkg, allowed_roots)? else {
        return Ok(());
    };
    let entry_names = collect_sorted_bin_names(&resolved_bin_dir)?;

    for bin_name in entry_names {
        let entry_path = resolved_bin_dir.join(&bin_name);
        let Some(target_str) = resolve_store_binary(&entry_path, allowed_roots)? else {
            continue;
        };
        insert_or_verify_bin_target(bins, bin_name, target_str)?;
    }
    Ok(())
}

fn verify_package_store_dir(store_path: &Path, allowed_roots: &[PathBuf]) -> Result<PathBuf, RunError> {
    if !is_under_allowed_store(store_path, allowed_roots) {
        return Err(RunError::Build(format!(
            "package store path '{}' must reside under /nix/store/ or /mantle/store/",
            store_path.display()
        )));
    }
    let _ = fs::symlink_metadata(store_path).map_err(|err| {
        RunError::Build(format!("package store path '{}' does not exist or is unreadable: {err}", store_path.display()))
    })?;
    let canon_pkg = fs::canonicalize(store_path)
        .map_err(|err| RunError::Build(format!("resolving package store path '{}': {err}", store_path.display())))?;
    if !is_under_allowed_store(&canon_pkg, allowed_roots) {
        return Err(RunError::Build(format!(
            "package store path '{}' resolves outside allowed store roots ('{}')",
            store_path.display(),
            canon_pkg.display()
        )));
    }
    if !canon_pkg.is_dir() {
        return Err(RunError::Build(format!("package store path '{}' is not a directory", store_path.display())));
    }
    Ok(canon_pkg)
}

fn resolve_package_bin_dir(canon_pkg: &Path, allowed_roots: &[PathBuf]) -> Result<Option<PathBuf>, RunError> {
    let bin_dir = canon_pkg.join("bin");
    let bin_meta = match fs::symlink_metadata(&bin_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Build(format!("inspecting package bin dir '{}': {err}", bin_dir.display())));
        }
    };
    let resolved_bin_dir = if bin_meta.file_type().is_symlink() {
        let canon_bin = fs::canonicalize(&bin_dir).map_err(|err| {
            RunError::Build(format!("resolving package bin dir symlink '{}': {err}", bin_dir.display()))
        })?;
        if !is_under_allowed_store(&canon_bin, allowed_roots) {
            return Err(RunError::Build(format!(
                "package bin dir symlink '{}' escapes store ('{}')",
                bin_dir.display(),
                canon_bin.display()
            )));
        }
        canon_bin
    } else {
        bin_dir
    };
    if !resolved_bin_dir.is_dir() {
        return Err(RunError::Build(format!("package bin entry '{}' is not a directory", resolved_bin_dir.display())));
    }
    Ok(Some(resolved_bin_dir))
}

fn collect_sorted_bin_names(resolved_bin_dir: &Path) -> Result<Vec<String>, RunError> {
    let mut entry_names = Vec::<String>::new();
    let rd = fs::read_dir(resolved_bin_dir)
        .map_err(|err| RunError::Build(format!("reading package bin dir '{}': {err}", resolved_bin_dir.display())))?;
    for item in rd {
        let item = item.map_err(|err| {
            RunError::Build(format!("iterating package bin dir '{}': {err}", resolved_bin_dir.display()))
        })?;
        let name =
            item.file_name().to_str().map(str::to_string).ok_or_else(|| {
                RunError::Build(format!("non-UTF-8 binary name inside '{}'", resolved_bin_dir.display()))
            })?;
        validate_bin_name(&name)?;
        entry_names.push(name);
    }
    entry_names.sort();
    Ok(entry_names)
}

fn insert_or_verify_bin_target(
    bins: &mut BTreeMap<String, String>,
    bin_name: String,
    target_str: String,
) -> Result<(), RunError> {
    if let Some(existing) = bins.get(&bin_name) {
        if existing != &target_str {
            return Err(RunError::Build(format!(
                "package binary collision for '{bin_name}': '{existing}' conflicts with '{target_str}'"
            )));
        }
        return Ok(());
    }
    if bins.len() >= MAX_PACKAGE_BIN_ENTRIES {
        return Err(RunError::Build(format!("profile binary count exceeds bound of {MAX_PACKAGE_BIN_ENTRIES}")));
    }
    bins.insert(bin_name, target_str);
    Ok(())
}

fn validate_bin_name(name: &str) -> Result<(), RunError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(RunError::Build(format!("invalid binary name '{name}' in package bin/")));
    }
    Ok(())
}

fn resolve_store_binary(entry_path: &Path, allowed_roots: &[PathBuf]) -> Result<Option<String>, RunError> {
    let meta = fs::symlink_metadata(entry_path)
        .map_err(|err| RunError::Build(format!("inspecting package binary '{}': {err}", entry_path.display())))?;
    if meta.is_dir() {
        return Ok(None);
    }
    let resolved = if meta.file_type().is_symlink() {
        let canon = fs::canonicalize(entry_path).map_err(|err| {
            RunError::Build(format!("resolving package binary symlink '{}': {err}", entry_path.display()))
        })?;
        if !is_under_allowed_store(&canon, allowed_roots) {
            return Err(RunError::Build(format!(
                "package binary symlink '{}' resolves outside allowed store roots ('{}')",
                entry_path.display(),
                canon.display()
            )));
        }
        verify_regular_file_nofollow(&canon)?;
        canon
    } else if meta.is_file() {
        verify_regular_file_nofollow(entry_path)?;
        let canon = fs::canonicalize(entry_path).map_err(|err| {
            RunError::Build(format!("canonicalizing package binary '{}': {err}", entry_path.display()))
        })?;
        if !is_under_allowed_store(&canon, allowed_roots) {
            return Err(RunError::Build(format!(
                "package binary '{}' resolves outside allowed store roots ('{}')",
                entry_path.display(),
                canon.display()
            )));
        }
        canon
    } else {
        return Err(RunError::Build(format!(
            "package binary '{}' is not a regular file or symlink",
            entry_path.display()
        )));
    };
    let resolved_str = resolved
        .to_str()
        .ok_or_else(|| RunError::Build(format!("package binary path '{}' is not valid UTF-8", resolved.display())))?;
    Ok(Some(resolved_str.to_string()))
}

fn verify_regular_file_nofollow(path: &Path) -> Result<(), RunError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(path)
        .map_err(|err| RunError::Build(format!("opening package binary '{}' (no-follow): {err}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|err| RunError::Build(format!("stat package binary '{}': {err}", path.display())))?;
    if !meta.is_file() {
        return Err(RunError::Build(format!("package binary '{}' is not a regular file", path.display())));
    }
    Ok(())
}

fn create_staging_profile_dir(profiles_root: &Path, gen_id: u64) -> Result<PathBuf, RunError> {
    let pid = std::process::id();
    for attempt in 0..MAX_TEMP_DIR_ATTEMPTS {
        let candidate = profiles_root.join(format!(".tmp-gen-{gen_id}-{pid}-{attempt}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(RunError::Internal(format!(
                    "creating staging profile directory '{}': {err}",
                    candidate.display()
                )));
            }
        }
    }
    Err(RunError::Internal(format!(
        "exhausted {MAX_TEMP_DIR_ATTEMPTS} staging profile slots in '{}'",
        profiles_root.display()
    )))
}

fn populate_staging_profile_dir(tmp_dir: &Path, profile_bins: &BTreeMap<String, String>) -> Result<(), RunError> {
    let bin_dir = tmp_dir.join("bin");
    fs::create_dir(&bin_dir).map_err(|err| {
        RunError::Internal(format!("creating staging profile bin dir '{}': {err}", bin_dir.display()))
    })?;

    for (bin_name, target_path) in profile_bins {
        let dest = bin_dir.join(bin_name);
        create_profile_symlink(Path::new(target_path), &dest)?;
    }

    fsync_parent_dir(&bin_dir)?;
    fsync_parent_dir(tmp_dir)?;
    Ok(())
}

#[cfg(unix)]
fn create_profile_symlink(target: &Path, dest: &Path) -> Result<(), RunError> {
    std::os::unix::fs::symlink(target, dest).map_err(|err| {
        RunError::Internal(format!("creating profile symlink '{}' -> '{}': {err}", dest.display(), target.display()))
    })
}

#[cfg(not(unix))]
fn create_profile_symlink(_target: &Path, dest: &Path) -> Result<(), RunError> {
    Err(RunError::Internal(format!("profile symlink '{}' requires a Unix host", dest.display())))
}
