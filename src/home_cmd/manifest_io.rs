//! Bounded manifest loading (`.ncl` via `crunch_eval` or `.json`) and `$HOME` snapshotting.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use mantle_home_core::FileOwnershipMode;
use mantle_home_core::FsEntryState;
use mantle_home_core::FsSnapshot;
use mantle_home_core::HOME_PROFILE_REL_PATH;
use mantle_home_core::HomeLedger;
use mantle_home_core::HomeManifest;
use mantle_home_core::MAX_CONTENT_BYTES;
use mantle_home_core::MAX_SECRET_MARKER_LEN;
use mantle_home_core::MAX_SOURCE_ASSET_BYTES;
use mantle_home_core::SourceFileInfo;
use mantle_home_core::contains_plaintext_secret_marker_bytes;
use mantle_home_core::resolve_rollback_target_id;
use mantle_home_core::unit_relative_path;
use mantle_home_core::unit_wants_relative_path;

use crate::cli::current_dir_or_error;
use crate::errors::RunError;

const MAX_MANIFEST_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_EVALUATED_JSON_BYTES: usize = 16 * 1024 * 1024;
const STREAM_HASH_BUF_BYTES: usize = 64 * 1024;
#[cfg(not(unix))]
const DEFAULT_NON_UNIX_MODE: u32 = 0o644;

/// Loaded and validated manifest together with its resolved source directory.
pub(super) struct LoadedManifest {
    pub(super) manifest: HomeManifest,
    pub(super) manifest_dir: PathBuf,
}

/// Load a `.ncl` (via Mantle's built-in Nickel evaluator) or `.json` home manifest and validate it.
pub(super) fn load_and_validate_manifest(path: &Path) -> Result<LoadedManifest, RunError> {
    validate_cli_path(path, "manifest path")?;
    let resolved = resolve_path_against_cwd(path)?;
    let meta = fs::metadata(&resolved).map_err(|err| {
        RunError::Eval(format!("home manifest does not exist or cannot be read ({}): {err}", resolved.display()))
    })?;
    if !meta.is_file() {
        return Err(RunError::Eval(format!("home manifest is not a regular file: {}", resolved.display())));
    }
    let json_text = if has_extension_ci(&resolved, "ncl") {
        evaluate_nickel_manifest(&resolved)?
    } else if has_extension_ci(&resolved, "json") {
        read_bounded_utf8(&resolved, MAX_MANIFEST_SOURCE_BYTES)?
    } else {
        return Err(RunError::Eval(format!(
            "home manifest '{}' must have a .ncl or .json extension",
            resolved.display()
        )));
    };
    let manifest: HomeManifest = serde_json::from_str(&json_text)
        .map_err(|err| RunError::Eval(format!("parsing home manifest {}: {err}", resolved.display())))?;
    manifest
        .validate()
        .map_err(|err| RunError::Eval(format!("invalid home manifest {}: {err}", resolved.display())))?;
    let manifest_dir = match resolved.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => current_dir_or_error()?,
    };
    Ok(LoadedManifest { manifest, manifest_dir })
}

/// Resolve the target `$HOME` directory: CLI `--home` > manifest `home_dir` > `$HOME` env var.
pub(super) fn resolve_home_dir(cli_home: Option<&Path>, manifest_home: Option<&str>) -> Result<PathBuf, RunError> {
    if let Some(explicit) = cli_home {
        validate_cli_path(explicit, "--home")?;
        return resolve_path_against_cwd(explicit);
    }
    if let Some(configured) = manifest_home {
        return Ok(PathBuf::from(configured));
    }
    let env_home = std::env::var_os("HOME")
        .filter(|val| !val.is_empty())
        .ok_or_else(|| RunError::Internal("cannot determine home directory: pass --home or set $HOME".to_string()))?;
    let path = PathBuf::from(env_home);
    if !path.is_absolute() {
        return Err(RunError::Internal(format!("$HOME must be an absolute path, got '{}'", path.display())));
    }
    Ok(path)
}

/// Resolve the `mantle home` state directory: explicit `--state-dir` >
/// `<home>/.local/state/mantle-home`.
pub(super) fn resolve_home_state_dir(explicit_state_dir: Option<&Path>, home_dir: &Path) -> Result<PathBuf, RunError> {
    if let Some(explicit) = explicit_state_dir {
        validate_cli_path(explicit, "--state-dir")?;
        return resolve_path_against_cwd(explicit);
    }
    let rel_state = Path::new(".local").join("state").join("mantle-home");
    verify_no_symlink_escape(home_dir, &rel_state, "home state_dir")?;
    Ok(home_dir.join(rel_state))
}

/// Snapshot all target paths referenced by `manifest` and `ledger_opt`, plus all `source_path`s.
pub(super) fn collect_manifest_snapshot(
    home_dir: &Path,
    manifest: &HomeManifest,
    ledger_opt: Option<&HomeLedger>,
) -> Result<FsSnapshot, RunError> {
    let mut target_paths = BTreeSet::<String>::new();
    for path in manifest.files.keys() {
        target_paths.insert(path.clone());
    }
    for unit_name in manifest.user_units.keys() {
        target_paths.insert(unit_relative_path(unit_name));
    }
    collect_enabled_wants_paths(&manifest.enabled_user_units, &mut target_paths);
    if !manifest.packages.is_empty() {
        target_paths.insert(String::from(HOME_PROFILE_REL_PATH));
    }
    if let Some(active) = ledger_opt.and_then(HomeLedger::active) {
        for path in active.files.keys() {
            target_paths.insert(path.clone());
        }
        for rec in active.user_units.values() {
            target_paths.insert(rec.path.clone());
        }
        collect_enabled_wants_paths(&active.enabled_user_units, &mut target_paths);
        if active.profile_dir.is_some() {
            target_paths.insert(String::from(HOME_PROFILE_REL_PATH));
        }
    }

    let entries = snapshot_relative_paths(home_dir, &target_paths)?;
    let source_digests = collect_source_digests(manifest)?;
    Ok(FsSnapshot {
        entries,
        source_digests,
    })
}

/// Snapshot all managed file, unit, `.wants`, and profile paths recorded in the active generation.
pub(super) fn collect_active_snapshot(
    home_dir: &Path,
    ledger_opt: Option<&HomeLedger>,
) -> Result<FsSnapshot, RunError> {
    let mut target_paths = BTreeSet::<String>::new();
    if let Some(active) = ledger_opt.and_then(HomeLedger::active) {
        for path in active.files.keys() {
            target_paths.insert(path.clone());
        }
        for rec in active.user_units.values() {
            target_paths.insert(rec.path.clone());
        }
        collect_enabled_wants_paths(&active.enabled_user_units, &mut target_paths);
        if active.profile_dir.is_some() {
            target_paths.insert(String::from(HOME_PROFILE_REL_PATH));
        }
    }
    let entries = snapshot_relative_paths(home_dir, &target_paths)?;
    Ok(FsSnapshot {
        entries,
        source_digests: BTreeMap::new(),
    })
}

/// Snapshot all target paths referenced by the active generation and rollback target generation.
pub(super) fn collect_rollback_snapshot(
    home_dir: &Path,
    ledger: &HomeLedger,
    target_gen: Option<u64>,
) -> Result<FsSnapshot, RunError> {
    let mut target_paths = BTreeSet::<String>::new();
    if let Some(active) = ledger.active() {
        for path in active.files.keys() {
            target_paths.insert(path.clone());
        }
        for rec in active.user_units.values() {
            target_paths.insert(rec.path.clone());
        }
        collect_enabled_wants_paths(&active.enabled_user_units, &mut target_paths);
        if active.profile_dir.is_some() {
            target_paths.insert(String::from(HOME_PROFILE_REL_PATH));
        }
    }
    if let Ok(target_id) = resolve_rollback_target_id(ledger, target_gen)
        && let Some(target) = ledger.generations.get(&target_id)
    {
        for path in target.files.keys() {
            target_paths.insert(path.clone());
        }
        for rec in target.user_units.values() {
            target_paths.insert(rec.path.clone());
        }
        collect_enabled_wants_paths(&target.enabled_user_units, &mut target_paths);
        if target.profile_dir.is_some() {
            target_paths.insert(String::from(HOME_PROFILE_REL_PATH));
        }
    }
    let entries = snapshot_relative_paths(home_dir, &target_paths)?;
    Ok(FsSnapshot {
        entries,
        source_digests: BTreeMap::new(),
    })
}

fn collect_enabled_wants_paths(enabled: &BTreeMap<String, Vec<String>>, target_paths: &mut BTreeSet<String>) {
    for (unit_name, targets) in enabled {
        for target in targets {
            target_paths.insert(unit_wants_relative_path(target, unit_name));
        }
    }
}

/// Result of streaming BLAKE3 hashing together with raw-byte secret marker scanning.
pub(super) enum StreamSecretScanOutcome {
    Clean { blake3: String },
    SecretDetected,
    ExceedsMaxBytes,
}

/// Open `path` with `O_RDONLY | O_NONBLOCK` (plus `O_NOFOLLOW` when `nofollow` is true) on Unix
/// and verify `file.metadata()?.is_file()` on the opened fd so FIFOs and special devices fail
/// closed immediately without blocking or TOCTOU races.
pub(super) fn open_regular_file_nonblocking(path: &Path, nofollow: bool) -> std::io::Result<(File, fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = if nofollow {
            libc::O_NONBLOCK | libc::O_NOFOLLOW
        } else {
            libc::O_NONBLOCK
        };
        opts.custom_flags(flags);
    }
    #[cfg(not(unix))]
    let _ = nofollow;
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok((file, meta))
}

/// Read bounded bytes from a file path, verifying `file.metadata()?.is_file()` on the opened fd
/// (non-blocking) and rejecting files larger than `max_bytes`.
pub(super) fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, RunError> {
    let (file, _) = open_regular_file_nonblocking(path, false).map_err(|err| {
        if err.kind() == std::io::ErrorKind::InvalidInput {
            RunError::Eval(format!("'{}' is not a regular file", path.display()))
        } else {
            RunError::Internal(format!("opening {}: {err}", path.display()))
        }
    })?;
    read_file_bounded(file, path, max_bytes)
}

/// Open `path` with `O_NONBLOCK | O_NOFOLLOW` on Unix, verify `file.metadata()?.is_file()` on the
/// opened fd, and return `(bytes, metadata)` without any `symlink_metadata` -> `File::open` TOCTOU
/// window or FIFO hang.
pub(super) fn read_regular_file_nofollow(path: &Path, max_bytes: u64) -> Result<(Vec<u8>, fs::Metadata), RunError> {
    let (file, meta) = open_regular_file_nonblocking(path, true).map_err(|err| {
        if err.kind() == std::io::ErrorKind::InvalidInput {
            RunError::Eval(format!("'{}' is not a regular file", path.display()))
        } else {
            RunError::Internal(format!("opening '{}' (no-follow): {err}", path.display()))
        }
    })?;
    let bytes = read_file_bounded(file, path, max_bytes)?;
    Ok((bytes, meta))
}

fn read_file_bounded(file: File, path: &Path, max_bytes: u64) -> Result<Vec<u8>, RunError> {
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading {}: {err}", path.display())))?;
    let len_u64 = u64::try_from(bytes.len())
        .map_err(|_| RunError::Internal(format!("file {} size overflows u64", path.display())))?;
    if len_u64 > max_bytes {
        return Err(RunError::Eval(format!(
            "file {} exceeds maximum bounded read size of {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Stream a regular file through a bounded buffered reader (opened `O_NONBLOCK`) to compute its
/// BLAKE3 hex digest without loading the file into memory. Returns `Ok(None)` when the file
/// exceeds `max_bytes`.
pub(super) fn hash_file_blake3_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Option<(String, u64)>> {
    let (file, _) = open_regular_file_nonblocking(path, false)?;
    stream_hash_opened_file(file, max_bytes)
}

/// Open a non-symlink regular file with `O_NONBLOCK | O_NOFOLLOW` and stream its BLAKE3 hex digest
/// up to `max_bytes`, returning `(blake3, size_bytes, metadata)`.
pub(super) fn hash_file_blake3_bounded_nofollow(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<(String, u64, fs::Metadata)>> {
    let (file, meta) = open_regular_file_nonblocking(path, true)?;
    let Some((digest, size_bytes)) = stream_hash_opened_file(file, max_bytes)? else {
        return Ok(None);
    };
    Ok(Some((digest, size_bytes, meta)))
}

fn stream_hash_opened_file(file: File, max_bytes: u64) -> std::io::Result<Option<(String, u64)>> {
    let mut reader = BufReader::with_capacity(STREAM_HASH_BUF_BYTES, file);
    let mut hasher = blake3::Hasher::new();
    let mut total: u64 = 0;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let n = chunk.len();
        let chunk_len = u64::try_from(n).unwrap_or(u64::MAX);
        total = total.saturating_add(chunk_len);
        if total > max_bytes {
            return Ok(None);
        }
        hasher.update(chunk);
        reader.consume(n);
    }
    Ok(Some((hasher.finalize().to_hex().to_string(), total)))
}

/// Stream a regular file through a bounded buffered reader (opened `O_NONBLOCK`), computing its
/// BLAKE3 digest while scanning raw bytes across chunk boundaries with a sliding overlap window
/// for any plaintext secret marker.
pub(super) fn hash_file_blake3_and_scan_secrets(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<StreamSecretScanOutcome> {
    let (file, _) = open_regular_file_nonblocking(path, false)?;
    let mut reader = BufReader::with_capacity(STREAM_HASH_BUF_BYTES, file);
    let mut hasher = blake3::Hasher::new();
    let mut total: u64 = 0;
    let overlap_len = MAX_SECRET_MARKER_LEN.saturating_sub(1);
    let mut overlap = Vec::<u8>::with_capacity(overlap_len);
    let mut boundary = Vec::<u8>::with_capacity(overlap_len.saturating_mul(2));
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let n = chunk.len();
        let chunk_len = u64::try_from(n).unwrap_or(u64::MAX);
        total = total.saturating_add(chunk_len);
        if total > max_bytes {
            return Ok(StreamSecretScanOutcome::ExceedsMaxBytes);
        }
        if chunk_or_boundary_has_secret(&overlap, chunk, overlap_len, &mut boundary) {
            return Ok(StreamSecretScanOutcome::SecretDetected);
        }
        update_sliding_overlap(&mut overlap, chunk, overlap_len);
        hasher.update(chunk);
        reader.consume(n);
    }
    Ok(StreamSecretScanOutcome::Clean {
        blake3: hasher.finalize().to_hex().to_string(),
    })
}

fn chunk_or_boundary_has_secret(overlap: &[u8], chunk: &[u8], overlap_len: usize, boundary: &mut Vec<u8>) -> bool {
    if !overlap.is_empty() {
        boundary.clear();
        boundary.extend_from_slice(overlap);
        let head_len = chunk.len().min(overlap_len);
        boundary.extend_from_slice(&chunk[..head_len]);
        if contains_plaintext_secret_marker_bytes(boundary) {
            return true;
        }
    }
    contains_plaintext_secret_marker_bytes(chunk)
}

fn update_sliding_overlap(overlap: &mut Vec<u8>, chunk: &[u8], overlap_len: usize) {
    if overlap_len == 0 {
        return;
    }
    if chunk.len() >= overlap_len {
        overlap.clear();
        overlap.extend_from_slice(&chunk[chunk.len() - overlap_len..]);
        return;
    }
    let excess = overlap.len().saturating_add(chunk.len()).saturating_sub(overlap_len);
    if excess > 0 {
        overlap.drain(..excess);
    }
    overlap.extend_from_slice(chunk);
}

/// Read bounded UTF-8 text from a file path.
pub(super) fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, RunError> {
    let bytes = read_bounded_bytes(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| RunError::Eval(format!("file {} is not valid UTF-8: {err}", path.display())))
}

/// Check that a relative path under `base_dir` has no symlink component escaping `base_dir`.
pub(super) fn verify_no_symlink_escape(base_dir: &Path, rel_path: &Path, label: &str) -> Result<(), RunError> {
    let mut current = base_dir.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(RunError::Eval(format!(
                            "{label} '{}' traverses a symlink at '{}'",
                            rel_path.display(),
                            current.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => {
                        return Err(RunError::Internal(format!("inspecting '{}': {err}", current.display())));
                    }
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(RunError::Eval(format!(
                    "{label} '{}' contains disallowed path component",
                    rel_path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Check that a relative target path under `home_dir` contains only normal components and that
/// NONE of its intermediate parent directories is a symlink or non-directory.
///
/// The leaf component itself may be a managed or adopted symlink (operations on the leaf use
/// `symlink_metadata`, `read_link`, `rename`, and `remove_file`, which never follow leaf symlinks).
pub(super) fn verify_home_target_no_symlink_escape(
    home_dir: &Path,
    rel_path: &Path,
    label: &str,
) -> Result<(), RunError> {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => parts.push(part),
            _ => {
                return Err(RunError::Eval(format!(
                    "{label} '{}' contains disallowed path component",
                    rel_path.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(RunError::Eval(format!("{label} path must not be empty")));
    }
    let mut current = home_dir.to_path_buf();
    for part in &parts[..parts.len().saturating_sub(1)] {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RunError::Eval(format!(
                    "{label} '{}' traverses a symlinked parent at '{}'",
                    rel_path.display(),
                    current.display()
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(RunError::Eval(format!(
                    "{label} '{}' has non-directory parent at '{}'",
                    rel_path.display(),
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => {
                return Err(RunError::Internal(format!("inspecting parent '{}': {err}", current.display())));
            }
        }
    }
    Ok(())
}

/// Extract Unix permission bits (`0o777`), falling back to `0o644` on non-Unix hosts.
pub(super) fn metadata_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        DEFAULT_NON_UNIX_MODE
    }
}

/// Extract full Unix permission bits including special bits (`0o7777`: setuid/setgid/sticky),
/// falling back to `0o644` on non-Unix hosts.
pub(super) fn metadata_full_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        DEFAULT_NON_UNIX_MODE
    }
}

fn evaluate_nickel_manifest(file: &Path) -> Result<String, RunError> {
    let source = read_bounded_utf8(file, MAX_MANIFEST_SOURCE_BYTES)?;
    if source.trim().is_empty() {
        return Err(RunError::Eval(format!("Nickel home manifest {} is empty", file.display())));
    }
    let mut import_paths = Vec::<OsString>::with_capacity(2);
    if let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        import_paths.push(parent.as_os_str().to_os_string());
    }
    if let Ok(stdlib_dir) = crunch_eval::stdlib::stdlib_import_path() {
        import_paths.push(stdlib_dir.into_os_string());
    }
    let source_name = file.display().to_string();
    let json_text = crunch_eval::evaluate_source_to_json(&source, &import_paths, &source_name)
        .map_err(|err| RunError::Eval(format!("evaluating {}: {err}", file.display())))?;
    if json_text.len() > MAX_EVALUATED_JSON_BYTES {
        return Err(RunError::Eval(format!(
            "evaluated Nickel manifest {} ({} bytes) exceeds maximum of {MAX_EVALUATED_JSON_BYTES} bytes",
            file.display(),
            json_text.len()
        )));
    }
    Ok(json_text)
}

fn snapshot_relative_paths(
    home_dir: &Path,
    paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, FsEntryState>, RunError> {
    let mut entries = BTreeMap::new();
    for rel in paths {
        let state = inspect_relative_target(home_dir, rel)?;
        entries.insert(rel.clone(), state);
    }
    Ok(entries)
}

fn inspect_relative_target(home_dir: &Path, rel_path: &str) -> Result<FsEntryState, RunError> {
    if let Some(blocking) = find_non_directory_ancestor(home_dir, rel_path)? {
        return Ok(FsEntryState::ParentNotDirectory {
            blocking_ancestor: blocking,
        });
    }
    let full_path = home_dir.join(rel_path);
    let meta = match fs::symlink_metadata(&full_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(FsEntryState::Absent),
        Err(err) => {
            return Err(RunError::Internal(format!("inspecting '{}': {err}", full_path.display())));
        }
    };
    if meta.file_type().is_symlink() {
        return inspect_symlink_entry(&full_path);
    }
    if meta.is_dir() {
        return Ok(FsEntryState::Directory);
    }
    if meta.is_file() {
        let hashed = hash_file_blake3_bounded_nofollow(&full_path, MAX_SOURCE_ASSET_BYTES).map_err(|err| {
            if err.kind() == std::io::ErrorKind::InvalidInput {
                RunError::Eval(format!("'{}' is not a regular file", full_path.display()))
            } else {
                RunError::Internal(format!("hashing '{}' (no-follow): {err}", full_path.display()))
            }
        })?;
        let Some((blake3, _, fd_meta)) = hashed else {
            return Err(RunError::Eval(format!(
                "file {} exceeds maximum bounded size of {MAX_SOURCE_ASSET_BYTES} bytes",
                full_path.display()
            )));
        };
        return Ok(FsEntryState::RegularFile {
            blake3,
            mode: metadata_full_mode(&fd_meta),
        });
    }
    Ok(FsEntryState::SpecialFile)
}

fn find_non_directory_ancestor(home_dir: &Path, rel_path: &str) -> Result<Option<String>, RunError> {
    let mut cursor = home_dir.to_path_buf();
    let mut prefix = String::new();
    let segments: Vec<&str> = rel_path.split('/').collect();
    if segments.len() <= 1 {
        return Ok(None);
    }
    for segment in &segments[..segments.len().saturating_sub(1)] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        cursor.push(segment);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(Some(prefix)),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(Some(prefix)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(RunError::Internal(format!("inspecting ancestor '{}': {err}", cursor.display())));
            }
        }
    }
    Ok(None)
}

fn inspect_symlink_entry(full_path: &Path) -> Result<FsEntryState, RunError> {
    let raw_target = fs::read_link(full_path)
        .map_err(|err| RunError::Internal(format!("reading symlink '{}': {err}", full_path.display())))?;
    let target = raw_target
        .to_str()
        .ok_or_else(|| {
            RunError::Eval(format!(
                "symlink '{}' has non-UTF-8 target path; refusing lossy coercion",
                full_path.display()
            ))
        })?
        .to_string();
    let target_blake3 =
        hash_file_blake3_bounded(full_path, MAX_SOURCE_ASSET_BYTES).ok().flatten().map(|(digest, _)| digest);
    Ok(FsEntryState::Symlink { target, target_blake3 })
}

fn collect_source_digests(manifest: &HomeManifest) -> Result<BTreeMap<String, SourceFileInfo>, RunError> {
    let limits = compute_source_size_limits(manifest);
    let mut digests = BTreeMap::new();
    for (src, max_bytes) in limits {
        let src_path = Path::new(&src);
        let hashed = match hash_file_blake3_bounded(src_path, max_bytes) {
            Ok(res) => res,
            Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput) => {
                continue;
            }
            Err(err) => {
                return Err(RunError::Internal(format!("hashing {}: {err}", src_path.display())));
            }
        };
        let Some((blake3, size_bytes)) = hashed else {
            return Err(RunError::Eval(format!(
                "file {} exceeds maximum bounded read size of {max_bytes} bytes",
                src_path.display()
            )));
        };
        digests.insert(src, SourceFileInfo { blake3, size_bytes });
    }
    Ok(digests)
}

fn compute_source_size_limits(manifest: &HomeManifest) -> BTreeMap<String, u64> {
    let mut limits = BTreeMap::<String, u64>::new();
    for spec in manifest.files.values() {
        let Some(src) = &spec.source_path else {
            continue;
        };
        let spec_limit = if spec.mode == FileOwnershipMode::Immutable && spec.permissions.is_none() {
            MAX_SOURCE_ASSET_BYTES
        } else {
            u64::from(MAX_CONTENT_BYTES)
        };
        limits
            .entry(src.clone())
            .and_modify(|cur| {
                if spec_limit < *cur {
                    *cur = spec_limit;
                }
            })
            .or_insert(spec_limit);
    }
    limits
}

pub(super) fn validate_cli_path(path: &Path, label: &str) -> Result<(), RunError> {
    let text = path.to_str().ok_or_else(|| RunError::Eval(format!("{label} must be valid UTF-8")))?;
    if text.trim().is_empty() {
        return Err(RunError::Eval(format!("{label} must not be empty")));
    }
    if text.contains('\0') || text.chars().any(char::is_control) {
        return Err(RunError::Eval(format!("{label} must not contain NUL or control characters")));
    }
    Ok(())
}

fn resolve_path_against_cwd(path: &Path) -> Result<PathBuf, RunError> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(current_dir_or_error()?.join(path))
}

fn has_extension_ci(path: &Path, expected: &str) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_secret_scan_catches_marker_straddling_64k_boundary_and_allows_public_cert() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Secret marker placed so it straddles the exact 64 KiB BufReader boundary!
        let straddle_path = tmp.path().join("straddle-tokens.json");
        let marker = b"-----BEGIN OPENSSH PRIVATE KEY-----";
        let mut payload = vec![b' '; STREAM_HASH_BUF_BYTES - 10];
        payload.extend_from_slice(marker);
        payload.extend_from_slice(b"\n{\"ok\":true}\n");
        fs::write(&straddle_path, &payload).expect("write straddle file");

        let outcome = hash_file_blake3_and_scan_secrets(&straddle_path, MAX_SOURCE_ASSET_BYTES).expect("scan straddle");
        assert!(
            matches!(outcome, StreamSecretScanOutcome::SecretDetected),
            "secret marker straddling 64 KiB chunk boundary must be detected"
        );

        // Public PEM certificate > 64 KiB must pass cleanly without false-positive!
        let cert_path = tmp.path().join("ca-bundle.crt");
        let mut cert_bytes = b"-----BEGIN CERTIFICATE-----\n".to_vec();
        cert_bytes.resize(STREAM_HASH_BUF_BYTES + 128, b'A');
        cert_bytes.extend_from_slice(b"\n-----END CERTIFICATE-----\n");
        fs::write(&cert_path, &cert_bytes).expect("write cert");

        let cert_outcome = hash_file_blake3_and_scan_secrets(&cert_path, MAX_SOURCE_ASSET_BYTES).expect("scan cert");
        match cert_outcome {
            StreamSecretScanOutcome::Clean { blake3 } => {
                assert_eq!(blake3, mantle_home_core::content_blake3(&cert_bytes));
            }
            StreamSecretScanOutcome::SecretDetected | StreamSecretScanOutcome::ExceedsMaxBytes => {
                panic!("public CERTIFICATE bundle must NOT be flagged as secret");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn nonblocking_hash_rejects_fifo_immediately_without_hanging() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fifo = tmp.path().join("trap.fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .expect("mkfifo");
        let err = hash_file_blake3_bounded(&fifo, MAX_SOURCE_ASSET_BYTES).expect_err("FIFO must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
