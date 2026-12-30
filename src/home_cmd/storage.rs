//! Durable ledger persistence (`generations.json`), locking, and BLAKE3 backup blob store.

use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use fs2::FileExt;
use mantle_home_core::BackupEntry;
use mantle_home_core::HomeLedger;
use mantle_home_core::MAX_CONTENT_BYTES;
use mantle_home_core::content_blake3;
use mantle_home_core::validate_blake3_hex;

use crate::errors::RunError;
use crate::home_cmd::manifest_io::hash_file_blake3_bounded_nofollow;
use crate::home_cmd::manifest_io::open_regular_file_nonblocking;
use crate::home_cmd::manifest_io::read_regular_file_nofollow;

const LEDGER_FILE_NAME: &str = "generations.json";
const LOCK_FILE_NAME: &str = "home.lock";
const BLOBS_DIR_NAME: &str = "blobs";
const MAX_LEDGER_BYTES: u64 = 16 * 1024 * 1024;
const STREAM_BLOB_BUF_BYTES: usize = 64 * 1024;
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

/// Read `<state_dir>/generations.json` if present (pure read, zero mutations, `O_NOFOLLOW`).
pub(super) fn read_optional_ledger(state_dir: &Path) -> Result<Option<HomeLedger>, RunError> {
    let ledger_path = state_dir.join(LEDGER_FILE_NAME);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = match opts.open(&ledger_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Internal(format!(
                "opening home generation ledger '{}' (no-follow): {err}",
                ledger_path.display()
            )));
        }
    };
    let meta = file
        .metadata()
        .map_err(|err| RunError::Internal(format!("stat '{}': {err}", ledger_path.display())))?;
    if !meta.is_file() {
        return Err(RunError::Internal(format!(
            "home generation ledger '{}' is not a regular file",
            ledger_path.display()
        )));
    }
    let limit = MAX_LEDGER_BYTES.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading '{}': {err}", ledger_path.display())))?;
    let len_u64 = u64::try_from(bytes.len())
        .map_err(|_| RunError::Internal(format!("ledger '{}' size overflows u64", ledger_path.display())))?;
    if len_u64 > MAX_LEDGER_BYTES {
        return Err(RunError::Internal(format!(
            "ledger '{}' exceeds maximum size of {MAX_LEDGER_BYTES} bytes",
            ledger_path.display()
        )));
    }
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
///
/// Rejects symlinks and non-regular files at the destination path without following symlinks.
pub(super) fn store_blob(state_dir: &Path, bytes: &[u8]) -> Result<String, RunError> {
    let digest = content_blake3(bytes);
    ensure_private_dir(state_dir, "mantle home state directory")?;
    let blobs_dir = state_dir.join(BLOBS_DIR_NAME);
    ensure_private_dir(&blobs_dir, "blob store")?;
    let blob_path = blobs_dir.join(&digest);
    match open_regular_nofollow_optional(&blob_path)? {
        Some(file) => {
            let existing = read_opened_file_bounded(&file, &blob_path, u64::from(MAX_CONTENT_BYTES))?;
            if content_blake3(&existing) == digest {
                set_file_mode(&file, &blob_path, BLOB_MODE)?;
                return Ok(digest);
            }
        }
        None => {}
    }
    atomic_write_bytes(&blob_path, bytes, BLOB_MODE)?;
    Ok(digest)
}

/// Stream a regular file opened with `O_NONBLOCK | O_NOFOLLOW` into `<state_dir>/blobs/<blake3>`
/// without loading the file into memory, returning `(digest, source_metadata)`.
pub(super) fn store_blob_from_file_nofollow(
    state_dir: &Path,
    src_path: &Path,
    max_bytes: u64,
) -> Result<(String, fs::Metadata), RunError> {
    let (src_file, src_meta) = open_regular_file_nonblocking(src_path, true).map_err(|err| {
        if err.kind() == std::io::ErrorKind::InvalidInput {
            RunError::Eval(format!("'{}' is not a regular file", src_path.display()))
        } else {
            RunError::Internal(format!("opening '{}' (no-follow): {err}", src_path.display()))
        }
    })?;
    ensure_private_dir(state_dir, "mantle home state directory")?;
    let blobs_dir = state_dir.join(BLOBS_DIR_NAME);
    ensure_private_dir(&blobs_dir, "blob store")?;
    let (tmp_path, mut tmp_file) = create_sibling_temp_file(&blobs_dir)?;
    let copy_res = stream_copy_and_hash(src_file, &mut tmp_file, &tmp_path, BLOB_MODE, max_bytes);
    drop(tmp_file);
    let digest = match copy_res {
        Ok(digest) => digest,
        Err(err) => {
            cleanup_temp_path(&tmp_path);
            return Err(err);
        }
    };
    let blob_path = blobs_dir.join(&digest);
    if let Some(existing_file) = open_regular_nofollow_optional(&blob_path)? {
        drop(existing_file);
        if hash_file_blake3_bounded_nofollow(&blob_path, max_bytes)
            .ok()
            .flatten()
            .is_some_and(|(actual, _, _)| actual == digest)
        {
            cleanup_temp_path(&tmp_path);
            return Ok((digest, src_meta));
        }
    }
    if let Err(err) = fs::rename(&tmp_path, &blob_path) {
        cleanup_temp_path(&tmp_path);
        return Err(RunError::Internal(format!(
            "atomically storing blob '{}' -> '{}': {err}",
            tmp_path.display(),
            blob_path.display()
        )));
    }
    fsync_parent_dir(&blobs_dir)?;
    Ok((digest, src_meta))
}

/// Stream-verify that `<state_dir>/blobs/<expected_blake3>` exists as a regular non-symlink file
/// within `max_bytes` whose BLAKE3 digest matches `expected_blake3`.
pub(super) fn verify_blob_bounded(state_dir: &Path, expected_blake3: &str, max_bytes: u64) -> Result<(), RunError> {
    validate_blake3_hex("blob_blake3", expected_blake3).map_err(|err| RunError::Internal(err.to_string()))?;
    let blob_path = state_dir.join(BLOBS_DIR_NAME).join(expected_blake3);
    let hashed = hash_file_blake3_bounded_nofollow(&blob_path, max_bytes).map_err(|err| {
        RunError::Internal(format!(
            "missing or unreadable rollback blob '{}' in {}: {err}",
            expected_blake3,
            blob_path.display()
        ))
    })?;
    let Some((actual, _, _)) = hashed else {
        return Err(RunError::Internal(format!(
            "rollback blob '{}' exceeds maximum size of {max_bytes} bytes",
            blob_path.display()
        )));
    };
    if actual != expected_blake3 {
        return Err(RunError::Internal(format!(
            "corrupted rollback blob '{}': expected {expected_blake3}, got {actual}",
            blob_path.display()
        )));
    }
    Ok(())
}

/// Stream a BLAKE3-verified blob from `<state_dir>/blobs/<expected_blake3>` atomically into `dest`
/// with `mode`, verifying the digest before renaming into place.
pub(super) fn restore_blob_to_file_atomically(
    state_dir: &Path,
    expected_blake3: &str,
    dest: &Path,
    mode: u32,
    max_bytes: u64,
) -> Result<(), RunError> {
    validate_blake3_hex("blob_blake3", expected_blake3).map_err(|err| RunError::Internal(err.to_string()))?;
    let blob_path = state_dir.join(BLOBS_DIR_NAME).join(expected_blake3);
    let (blob_file, _) = open_regular_file_nonblocking(&blob_path, true).map_err(|err| {
        RunError::Internal(format!(
            "missing or unreadable rollback blob '{}' in {}: {err}",
            expected_blake3,
            blob_path.display()
        ))
    })?;
    let parent = dest
        .parent()
        .ok_or_else(|| RunError::Internal(format!("target '{}' has no parent directory", dest.display())))?;
    fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("creating parent directory '{}': {err}", parent.display())))?;
    let (tmp_path, mut tmp_file) = create_sibling_temp_file(parent)?;
    let copy_res = stream_copy_and_hash(blob_file, &mut tmp_file, &tmp_path, mode, max_bytes);
    drop(tmp_file);
    let actual = match copy_res {
        Ok(digest) => digest,
        Err(err) => {
            cleanup_temp_path(&tmp_path);
            return Err(err);
        }
    };
    if actual != expected_blake3 {
        cleanup_temp_path(&tmp_path);
        return Err(RunError::Internal(format!(
            "corrupted rollback blob '{}': expected {expected_blake3}, got {actual}",
            blob_path.display()
        )));
    }
    if let Err(err) = fs::rename(&tmp_path, dest) {
        cleanup_temp_path(&tmp_path);
        return Err(RunError::Internal(format!(
            "atomically renaming '{}' -> '{}': {err}",
            tmp_path.display(),
            dest.display()
        )));
    }
    fsync_parent_dir(parent)?;
    Ok(())
}

fn stream_copy_and_hash(
    src_file: File,
    dst_file: &mut File,
    dst_path: &Path,
    mode: u32,
    max_bytes: u64,
) -> Result<String, RunError> {
    let mut reader = BufReader::with_capacity(STREAM_BLOB_BUF_BYTES, src_file);
    let mut hasher = blake3::Hasher::new();
    let mut total: u64 = 0;
    loop {
        let chunk = reader
            .fill_buf()
            .map_err(|err| RunError::Internal(format!("streaming read for '{}': {err}", dst_path.display())))?;
        if chunk.is_empty() {
            break;
        }
        let n = chunk.len();
        let chunk_len = u64::try_from(n).unwrap_or(u64::MAX);
        total = total.saturating_add(chunk_len);
        if total > max_bytes {
            return Err(RunError::Eval(format!(
                "file exceeds maximum bounded size of {max_bytes} bytes while staging '{}'",
                dst_path.display()
            )));
        }
        dst_file
            .write_all(chunk)
            .map_err(|err| RunError::Internal(format!("writing temp file '{}': {err}", dst_path.display())))?;
        hasher.update(chunk);
        reader.consume(n);
    }
    set_file_mode(dst_file, dst_path, mode)?;
    dst_file
        .sync_all()
        .map_err(|err| RunError::Internal(format!("syncing temp file '{}': {err}", dst_path.display())))?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Load and BLAKE3-verify a stored backup blob from `<state_dir>/blobs/<blake3>` via `O_NOFOLLOW`.
pub(super) fn read_verified_blob(state_dir: &Path, expected_blake3: &str) -> Result<Vec<u8>, RunError> {
    validate_blake3_hex("blob_blake3", expected_blake3).map_err(|err| RunError::Internal(err.to_string()))?;
    let blob_path = state_dir.join(BLOBS_DIR_NAME).join(expected_blake3);
    let (bytes, _) = read_regular_file_nofollow(&blob_path, u64::from(MAX_CONTENT_BYTES)).map_err(|err| {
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

/// Garbage-collect any regular blob files under `<state_dir>/blobs/` that are no longer referenced
/// by any generation remaining in `ledger`.
pub(super) fn gc_unreferenced_blobs(state_dir: &Path, ledger: &HomeLedger) -> Result<usize, RunError> {
    let blobs_dir = state_dir.join(BLOBS_DIR_NAME);
    let read_dir = match fs::read_dir(&blobs_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(RunError::Internal(format!("reading blob store '{}' for GC: {err}", blobs_dir.display())));
        }
    };
    let referenced = collect_referenced_blobs(ledger);
    let mut removed: usize = 0;
    for item in read_dir.flatten() {
        let name = item.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if validate_blake3_hex("blob_gc", name_str).is_err() || referenced.contains(name_str) {
            continue;
        }
        let path = item.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed = removed.saturating_add(1),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(RunError::Internal(format!("removing unreferenced blob '{}': {err}", path.display())));
            }
        }
    }
    if removed > 0 {
        fsync_parent_dir(&blobs_dir)?;
    }
    Ok(removed)
}

/// Atomically write `bytes` with `mode` to `dest` via sibling temp file + `sync_all` + `rename` +
/// parent-directory `fsync`.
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
    fsync_parent_dir(parent)?;
    Ok(())
}

/// Atomically replace `dest` with a symlink pointing to `link_target` and `fsync` the parent dir.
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
    fsync_parent_dir(parent)?;
    Ok(())
}

/// Ensure `dir` exists as a real non-symlink directory with private `0o700` permissions.
pub(super) fn ensure_private_dir(dir: &Path, label: &str) -> Result<(), RunError> {
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating parent of {label} '{}': {err}", dir.display())))?;
    }
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(RunError::Eval(format!("refusing symlink for {label} '{}'", dir.display())));
        }
        if !meta.is_dir() {
            return Err(RunError::Eval(format!("{label} '{}' exists and is not a directory", dir.display())));
        }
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
    let meta = fs::symlink_metadata(dir)
        .map_err(|err| RunError::Internal(format!("inspecting {label} '{}': {err}", dir.display())))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(RunError::Eval(format!("refusing non-directory or symlink {label} '{}'", dir.display())));
    }
    set_dir_mode_nofollow(dir, STATE_DIR_MODE)
}

fn collect_referenced_blobs(ledger: &HomeLedger) -> BTreeSet<String> {
    let mut referenced = BTreeSet::new();
    for gen_rec in ledger.generations.values() {
        for rec in gen_rec.files.values() {
            if let Some(blob) = &rec.blob_blake3 {
                referenced.insert(blob.clone());
            }
        }
        for rec in gen_rec.user_units.values() {
            referenced.insert(rec.blob_blake3.clone());
        }
        for backup in gen_rec.backup_blobs.values() {
            if let BackupEntry::RegularFile { blob_blake3, .. } = backup {
                referenced.insert(blob_blake3.clone());
            }
        }
    }
    referenced
}

fn open_regular_nofollow_optional(path: &Path) -> Result<Option<File>, RunError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Eval(format!(
                "refusing unreadable or symlinked blob '{}' (no-follow): {err}",
                path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|err| RunError::Internal(format!("stat '{}': {err}", path.display())))?;
    if !meta.is_file() {
        return Err(RunError::Eval(format!("blob path '{}' is not a regular file", path.display())));
    }
    Ok(Some(file))
}

fn read_opened_file_bounded(mut file: &File, path: &Path, max_bytes: u64) -> Result<Vec<u8>, RunError> {
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    (&mut file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;
    let len_u64 = u64::try_from(bytes.len())
        .map_err(|_| RunError::Internal(format!("file '{}' size overflows u64", path.display())))?;
    if len_u64 > max_bytes {
        return Err(RunError::Eval(format!(
            "file '{}' exceeds maximum bounded read size of {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

pub(super) fn fsync_parent_dir(parent: &Path) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        let dir = File::open(parent).map_err(|err| {
            RunError::Internal(format!("opening parent directory '{}' for fsync: {err}", parent.display()))
        })?;
        dir.sync_all()
            .map_err(|err| RunError::Internal(format!("fsyncing parent directory '{}': {err}", parent.display())))?;
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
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

pub(super) fn set_file_mode(file: &File, path: &Path, mode: u32) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        let raw_mode = mode & 0o777;
        rustix::fs::fchmod(file, rustix::fs::Mode::from_raw_mode(raw_mode))
            .map_err(|err| RunError::Internal(format!("fchmod 0o{raw_mode:04o} on '{}': {err}", path.display())))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path, mode);
    }
    Ok(())
}

/// Open `dir` via `O_RDONLY | O_DIRECTORY | O_NOFOLLOW` and apply `fchmod(2)` on the opened fd,
/// preventing TOCTOU symlink swaps.
pub(super) fn set_dir_mode_nofollow(dir: &Path, mode: u32) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        let file = open_dir_nofollow(dir)?;
        set_file_mode(&file, dir, mode)
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, mode);
        Ok(())
    }
}

/// Open an existing non-symlink directory via `O_RDONLY | O_DIRECTORY | O_NOFOLLOW`.
#[cfg(unix)]
pub(super) fn open_dir_nofollow(dir: &Path) -> Result<File, RunError> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    let file = opts.open(dir).map_err(|err| {
        RunError::Eval(format!("opening directory '{}' (O_DIRECTORY|O_NOFOLLOW): {err}", dir.display()))
    })?;
    let meta = file.metadata().map_err(|err| RunError::Internal(format!("stat '{}': {err}", dir.display())))?;
    if !meta.is_dir() {
        return Err(RunError::Eval(format!("'{}' is not a directory", dir.display())));
    }
    Ok(file)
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
