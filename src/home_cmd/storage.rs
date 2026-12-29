//! Durable ledger persistence (`generations.json`), locking, and BLAKE3 backup blob store.

use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use fs2::FileExt;
use mantle_home_core::HomeLedger;
use mantle_home_core::MAX_CONTENT_BYTES;
use mantle_home_core::content_blake3;
use mantle_home_core::validate_blake3_hex;

use crate::errors::RunError;
use crate::home_cmd::manifest_io::read_bounded_bytes;

const LEDGER_FILE_NAME: &str = "generations.json";
const LOCK_FILE_NAME: &str = "home.lock";
const BLOBS_DIR_NAME: &str = "blobs";
const MAX_LEDGER_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TEMP_ATTEMPTS: u32 = 64;
const STATE_DIR_MODE: u32 = 0o700;
const LEDGER_MODE: u32 = 0o600;
const BLOB_MODE: u32 = 0o400;

/// Held exclusive lock guard on `<state_dir>/home.lock`.
pub(super) struct HomeStateLock {
    _file: File,
}

/// Acquire an exclusive advisory lock on `<state_dir>/home.lock`, creating `<state_dir>` if absent.
pub(super) fn lock_home_state(state_dir: &Path) -> Result<HomeStateLock, RunError> {
    ensure_private_dir(state_dir, "mantle home state directory")?;
    let lock_path = state_dir.join(LOCK_FILE_NAME);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(LEDGER_MODE);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|err| RunError::Internal(format!("opening state lock '{}': {err}", lock_path.display())))?;
    file.try_lock_exclusive().map_err(|err| {
        RunError::Internal(format!(
            "another `mantle home` mutation is already active on '{}': {err}",
            state_dir.display()
        ))
    })?;
    Ok(HomeStateLock { _file: file })
}

/// Read `<state_dir>/generations.json` if present (pure read, zero mutations).
pub(super) fn read_optional_ledger(state_dir: &Path) -> Result<Option<HomeLedger>, RunError> {
    let ledger_path = state_dir.join(LEDGER_FILE_NAME);
    let meta = match fs::symlink_metadata(&ledger_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Internal(format!("inspecting '{}': {err}", ledger_path.display())));
        }
    };
    if !meta.is_file() {
        return Err(RunError::Internal(format!(
            "home generation ledger '{}' is not a regular file",
            ledger_path.display()
        )));
    }
    let bytes = read_bounded_bytes(&ledger_path, MAX_LEDGER_BYTES)?;
    let ledger: HomeLedger = serde_json::from_slice(&bytes)
        .map_err(|err| RunError::Internal(format!("parsing '{}': {err}", ledger_path.display())))?;
    ledger
        .validate()
        .map_err(|err| RunError::Internal(format!("validating '{}': {err}", ledger_path.display())))?;
    Ok(Some(ledger))
}

/// Atomically persist `<state_dir>/generations.json` via sibling temp file + `sync_all` + `rename`.
pub(super) fn write_ledger_atomically(state_dir: &Path, ledger: &HomeLedger) -> Result<(), RunError> {
    ledger
        .validate()
        .map_err(|err| RunError::Internal(format!("refusing to persist invalid home ledger: {err}")))?;
    ensure_private_dir(state_dir, "mantle home state directory")?;
    let mut rendered = serde_json::to_string_pretty(ledger)
        .map_err(|err| RunError::Internal(format!("serializing home generation ledger: {err}")))?;
    rendered.push('\n');
    let ledger_path = state_dir.join(LEDGER_FILE_NAME);
    atomic_write_bytes(&ledger_path, rendered.as_bytes(), LEDGER_MODE)
}

/// Store content-addressed bytes under `<state_dir>/blobs/<blake3>` and return the hex digest.
pub(super) fn store_blob(state_dir: &Path, bytes: &[u8]) -> Result<String, RunError> {
    let digest = content_blake3(bytes);
    ensure_private_dir(state_dir, "mantle home state directory")?;
    let blobs_dir = state_dir.join(BLOBS_DIR_NAME);
    ensure_private_dir(&blobs_dir, "blob store")?;
    let blob_path = blobs_dir.join(&digest);
    if fs::symlink_metadata(&blob_path).is_ok() {
        let existing = read_bounded_bytes(&blob_path, u64::from(MAX_CONTENT_BYTES))?;
        if content_blake3(&existing) == digest {
            set_path_mode(&blob_path, BLOB_MODE)?;
            return Ok(digest);
        }
    }
    atomic_write_bytes(&blob_path, bytes, BLOB_MODE)?;
    Ok(digest)
}

/// Load and BLAKE3-verify a stored backup blob from `<state_dir>/blobs/<blake3>`.
pub(super) fn read_verified_blob(state_dir: &Path, expected_blake3: &str) -> Result<Vec<u8>, RunError> {
    validate_blake3_hex("blob_blake3", expected_blake3).map_err(|err| RunError::Internal(err.to_string()))?;
    let blob_path = state_dir.join(BLOBS_DIR_NAME).join(expected_blake3);
    let bytes = read_bounded_bytes(&blob_path, u64::from(MAX_CONTENT_BYTES)).map_err(|err| {
        RunError::Internal(format!(
            "missing or unreadable rollback blob '{}' in {}: {}",
            expected_blake3,
            blob_path.display(),
            err.message()
        ))
    })?;
    let actual = content_blake3(&bytes);
    if actual != expected_blake3 {
        return Err(RunError::Internal(format!(
            "corrupted rollback blob '{}': expected {expected_blake3}, got {actual}",
            blob_path.display()
        )));
    }
    Ok(bytes)
}

/// Atomically write `bytes` with `mode` to `dest` via sibling temp file + `sync_all` + `rename`.
pub(super) fn atomic_write_bytes(dest: &Path, bytes: &[u8], mode: u32) -> Result<(), RunError> {
    let parent = dest
        .parent()
        .ok_or_else(|| RunError::Internal(format!("target '{}' has no parent directory", dest.display())))?;
    fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("creating parent directory '{}': {err}", parent.display())))?;
    let (tmp_path, mut file) = create_sibling_temp_file(parent)?;
    let write_res = write_sync_chmod(&mut file, &tmp_path, bytes, mode);
    drop(file);
    if let Err(err) = write_res {
        cleanup_temp_path(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, dest) {
        cleanup_temp_path(&tmp_path);
        return Err(RunError::Internal(format!(
            "atomically renaming '{}' -> '{}': {err}",
            tmp_path.display(),
            dest.display()
        )));
    }
    Ok(())
}

/// Atomically replace `dest` with a symlink pointing to `link_target`.
pub(super) fn atomic_write_symlink(dest: &Path, link_target: &str) -> Result<(), RunError> {
    let parent = dest
        .parent()
        .ok_or_else(|| RunError::Internal(format!("target '{}' has no parent directory", dest.display())))?;
    fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("creating parent directory '{}': {err}", parent.display())))?;
    let tmp_path = create_sibling_temp_symlink(parent, link_target)?;
    if let Err(err) = fs::rename(&tmp_path, dest) {
        cleanup_temp_path(&tmp_path);
        return Err(RunError::Internal(format!(
            "atomically swapping symlink '{}' -> '{}': {err}",
            tmp_path.display(),
            dest.display()
        )));
    }
    Ok(())
}

fn write_sync_chmod(file: &mut File, tmp_path: &Path, bytes: &[u8], mode: u32) -> Result<(), RunError> {
    file.write_all(bytes)
        .map_err(|err| RunError::Internal(format!("writing temp file '{}': {err}", tmp_path.display())))?;
    set_file_mode(file, tmp_path, mode)?;
    file.sync_all()
        .map_err(|err| RunError::Internal(format!("syncing temp file '{}': {err}", tmp_path.display())))?;
    Ok(())
}

fn ensure_private_dir(dir: &Path, label: &str) -> Result<(), RunError> {
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating parent of {label} '{}': {err}", dir.display())))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(STATE_DIR_MODE);
        match builder.create(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(RunError::Internal(format!("creating {label} '{}': {err}", dir.display())));
            }
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
            .map_err(|err| RunError::Internal(format!("creating {label} '{}': {err}", dir.display())))?;
    }
    set_path_mode(dir, STATE_DIR_MODE)
}

fn set_file_mode(file: &File, path: &Path, mode: u32) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(mode & 0o777);
        file.set_permissions(perms).map_err(|err| {
            RunError::Internal(format!("setting permissions 0o{:04o} on '{}': {err}", mode & 0o777, path.display()))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path, mode);
    }
    Ok(())
}

fn set_path_mode(path: &Path, mode: u32) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(mode & 0o777);
        fs::set_permissions(path, perms).map_err(|err| {
            RunError::Internal(format!("setting permissions 0o{:04o} on '{}': {err}", mode & 0o777, path.display()))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn create_sibling_temp_file(parent: &Path) -> Result<(PathBuf, File), RunError> {
    let pid = std::process::id();
    for attempt in 0..MAX_TEMP_ATTEMPTS {
        let candidate = parent.join(format!(".mantle-home-tmp-{pid}-{attempt}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(LEDGER_MODE);
        }
        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(RunError::Internal(format!("creating temp file '{}': {err}", candidate.display())));
            }
        }
    }
    Err(RunError::Internal(format!(
        "exhausted {MAX_TEMP_ATTEMPTS} temp file slots in '{}'",
        parent.display()
    )))
}

fn create_sibling_temp_symlink(parent: &Path, link_target: &str) -> Result<PathBuf, RunError> {
    let pid = std::process::id();
    for attempt in 0..MAX_TEMP_ATTEMPTS {
        let candidate = parent.join(format!(".mantle-home-sym-{pid}-{attempt}"));
        match create_symlink_once(Path::new(link_target), &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(RunError::Internal(format!(
                    "creating temp symlink '{}' -> '{link_target}': {err}",
                    candidate.display()
                )));
            }
        }
    }
    Err(RunError::Internal(format!(
        "exhausted {MAX_TEMP_ATTEMPTS} temp symlink slots in '{}'",
        parent.display()
    )))
}

#[cfg(unix)]
fn create_symlink_once(target: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, destination)
}

#[cfg(not(unix))]
fn create_symlink_once(_target: &Path, _destination: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "mantle home symlinks require a Unix host"))
}

fn cleanup_temp_path(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!("cleanup temp path '{}' failed: {err}", path.display());
    }
}
