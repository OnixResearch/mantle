//! Bounded I/O, Nickel/JSON wrapper spec loading, and atomic file materialization for `mantle
//! wrap`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use mantle_wrap_core::MAX_CONFIG_FILE_BYTES;
use mantle_wrap_core::WrapperConfigFile;
use mantle_wrap_core::WrapperSpec;
use mantle_wrap_core::validate_relative_config_path;

use crate::cli::current_dir_or_error;
use crate::errors::RunError;

pub(super) const MAX_SPEC_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_EVALUATED_JSON_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_SEALED_WRAPPER_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TEMP_ATTEMPTS: u32 = 64;
const TEMP_FILE_MODE: u32 = 0o600;

/// Load and strictly validate a `.ncl` or `.json` `mantle.wrapper.v1` specification.
pub(super) fn load_wrapper_spec(path: &Path) -> Result<(WrapperSpec, PathBuf), RunError> {
    validate_cli_path(path, "wrapper spec path")?;
    let resolved = resolve_clean_abs_path(path)?;
    let meta = fs::metadata(&resolved).map_err(|err| {
        RunError::Eval(format!("wrapper spec does not exist or cannot be read ({}): {err}", resolved.display()))
    })?;
    if !meta.is_file() {
        return Err(RunError::Eval(format!("wrapper spec is not a regular file: {}", resolved.display())));
    }
    let json_text = if has_extension_ci(&resolved, "ncl") {
        evaluate_nickel_spec(&resolved)?
    } else if has_extension_ci(&resolved, "json") {
        read_bounded_utf8(&resolved, MAX_SPEC_SOURCE_BYTES)?
    } else {
        return Err(RunError::Eval(format!(
            "wrapper spec '{}' must have a .ncl or .json extension",
            resolved.display()
        )));
    };
    let spec = WrapperSpec::parse_json(&json_text)
        .map_err(|err| RunError::Eval(format!("invalid wrapper spec {}: {err}", resolved.display())))?;
    Ok((spec, resolved))
}

/// Evaluate a Nickel `.ncl` wrapper specification to bounded JSON via `crunch_eval`.
fn evaluate_nickel_spec(file: &Path) -> Result<String, RunError> {
    let source = read_bounded_utf8(file, MAX_SPEC_SOURCE_BYTES)?;
    if source.trim().is_empty() {
        return Err(RunError::Eval(format!("Nickel wrapper spec {} is empty", file.display())));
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
            "evaluated Nickel wrapper spec {} ({} bytes) exceeds maximum of {MAX_EVALUATED_JSON_BYTES} bytes",
            file.display(),
            json_text.len()
        )));
    }
    Ok(json_text)
}

/// Read bounded bytes from `path`, failing closed if the file exceeds `max_bytes`.
pub(super) fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, RunError> {
    let file = File::open(path).map_err(|err| RunError::Internal(format!("opening {}: {err}", path.display())))?;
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

/// Read bounded UTF-8 text from `path`.
pub(super) fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String, RunError> {
    let bytes = read_bounded_bytes(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| RunError::Eval(format!("file {} is not valid UTF-8: {err}", path.display())))
}

/// Materialize validated config files atomically under `config_dir` with declared permissions.
pub(super) fn materialize_config_files(
    config_dir: &Path,
    files: &BTreeMap<String, WrapperConfigFile>,
) -> Result<(), RunError> {
    if files.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(config_dir)
        .map_err(|err| RunError::Internal(format!("creating config directory '{}': {err}", config_dir.display())))?;
    for (rel_path, cfg_file) in files {
        validate_relative_config_path(rel_path).map_err(|err| RunError::Eval(err.to_string()))?;
        let rel = Path::new(rel_path);
        verify_no_symlink_escape(config_dir, rel, "wrapper config_files")?;
        let dest = config_dir.join(rel);
        if u32::try_from(cfg_file.content.len()).is_err_and(|_| true)
            || u32::try_from(cfg_file.content.len()).is_ok_and(|n| n > MAX_CONFIG_FILE_BYTES)
        {
            return Err(RunError::Eval(format!(
                "config file '{rel_path}' exceeds maximum size of {MAX_CONFIG_FILE_BYTES} bytes"
            )));
        }
        atomic_write_bytes(&dest, cfg_file.content.as_bytes(), cfg_file.permissions.mode())?;
    }
    Ok(())
}

/// Atomically write `bytes` with POSIX `mode` to `dest` via sibling temp file + `sync_all` +
/// `rename`.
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

/// Ensure no existing component along `rel_path` under `base_dir` is a symlink.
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

/// Validate a CLI path argument is non-empty valid UTF-8 without NUL or control characters.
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

/// Resolve `path` against cwd and lexically normalize `.` and `..` into a clean absolute path.
pub(super) fn resolve_clean_abs_path(path: &Path) -> Result<PathBuf, RunError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        current_dir_or_error()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Ok(normalized)
}

/// Check case-insensitive file extension equality.
pub(super) fn has_extension_ci(path: &Path, expected: &str) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

/// Convert a clean path into a UTF-8 string or fail closed.
pub(super) fn path_to_utf8(path: &Path, label: &str) -> Result<String, RunError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| RunError::Eval(format!("{label} '{}' must be valid UTF-8", path.display())))
}

/// Set Unix directory permissions (`0o700`) on an ephemeral private temp directory.
pub(super) fn set_private_dir_mode(path: &Path) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|err| RunError::Internal(format!("setting 0700 permissions on '{}': {err}", path.display())))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Return `true` when `meta` represents an executable file (at least one execute bit on Unix).
pub(super) fn is_executable_metadata(meta: &fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn write_sync_chmod(file: &mut File, tmp_path: &Path, bytes: &[u8], mode: u32) -> Result<(), RunError> {
    file.write_all(bytes)
        .map_err(|err| RunError::Internal(format!("writing temp file '{}': {err}", tmp_path.display())))?;
    set_file_mode(file, tmp_path, mode)?;
    file.sync_all()
        .map_err(|err| RunError::Internal(format!("syncing temp file '{}': {err}", tmp_path.display())))?;
    Ok(())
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

fn create_sibling_temp_file(parent: &Path) -> Result<(PathBuf, File), RunError> {
    let pid = std::process::id();
    for attempt in 0..MAX_TEMP_ATTEMPTS {
        let candidate = parent.join(format!(".mantle-wrap-tmp-{pid}-{attempt}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(TEMP_FILE_MODE);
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

fn cleanup_temp_path(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!("cleanup temp path '{}' failed: {err}", path.display());
    }
}
