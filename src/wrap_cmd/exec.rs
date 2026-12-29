//! Zero-shell `wrap-exec` fast-path (`execve`), `aspen-vault-socket` credential resolution,
//! and ephemeral `mantle wrap run` executor.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::process::ExitCode;
use std::process::ExitStatus;

use mantle_wrap_core::CONFIG_DIR_PLACEHOLDER;
use mantle_wrap_core::CredentialProvider;
use mantle_wrap_core::SealedWrapper;
use mantle_wrap_core::WrapperCredential;
use mantle_wrap_core::WrapperSpec;
use mantle_wrap_core::compute_exec_env;
use mantle_wrap_core::parse_and_verify_sealed_executable;
use mantle_wrap_core::resolve_wrapper;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;
use crate::wrap_cmd::io::MAX_SEALED_WRAPPER_BYTES;
use crate::wrap_cmd::io::has_unsafe_mode_bits;
use crate::wrap_cmd::io::is_executable_metadata;
use crate::wrap_cmd::io::load_wrapper_spec;
use crate::wrap_cmd::io::materialize_config_files;
use crate::wrap_cmd::io::path_to_utf8;
use crate::wrap_cmd::io::read_regular_utf8_nofollow;
use crate::wrap_cmd::io::set_private_dir_mode;
use crate::wrap_cmd::io::verify_config_files_on_disk;

const DEFAULT_EMPTY_CONFIG_DIR: &str = "/var/empty";
const ASPEN_VAULT_CRED_REQ_SCHEMA: &str = "aspen-vault-cred-req.v1";
#[cfg(unix)]
const MAX_VAULT_RESPONSE_BYTES: u64 = 64 * 1024;
#[cfg(unix)]
const VAULT_IO_TIMEOUT_SECS: u64 = 2;

struct AmbientEnv {
    utf8: BTreeMap<String, String>,
    raw_non_utf8: Vec<(OsString, OsString)>,
}

#[derive(Serialize)]
struct VaultCredRequest<'a> {
    schema: &'static str,
    scope: &'a str,
    artifact: &'a str,
}

#[derive(Deserialize)]
struct VaultCredResponse {
    value: Option<String>,
    error: Option<String>,
}

/// Fast-path dispatcher invoked directly from `main()` BEFORE Clap parses arguments whenever
/// `argv[1] == "wrap-exec"`.
///
/// Expects `args[0]` to be the path to the sealed wrapper executable and `args[1..]` to be the
/// transparent user arguments. Verifies:
/// 1. Sealed executable is a non-symlink regular file without special/world-writable bits.
/// 2. BLAKE3 seal and canonical payload integrity (`parse_and_verify_sealed_executable`).
/// 3. Every `sealed.config_files_digests` file on disk (`O_NOFOLLOW`, no symlink escapes, safe mode
///    bits, constant-time BLAKE3 match).
/// 4. Any declared `aspen-vault-socket` credentials (fail-closed exit `1` if socket/fetch fails).
///
/// Then computes the final environment (never panicking on non-UTF-8 ambient env vars) and
/// replaces the process via `execve` on Unix (zero child shell, zero Clap interference).
pub fn exec_sealed_wrapper_from_os_args(args: &[OsString]) -> ExitCode {
    let Some(wrapper_os) = args.first() else {
        eprintln!("mantle wrap-exec: missing sealed wrapper path argument");
        return ExitCode::from(2);
    };
    let wrapper_path = Path::new(wrapper_os);
    let user_args = &args[1..];

    let canonical_wrapper = match std::fs::canonicalize(wrapper_path) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("mantle wrap-exec: resolving wrapper '{}': {err}", wrapper_path.display());
            return ExitCode::from(1);
        }
    };
    let (raw, wrapper_meta) = match read_regular_utf8_nofollow(&canonical_wrapper, MAX_SEALED_WRAPPER_BYTES) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("mantle wrap-exec: failed reading '{}': {}", canonical_wrapper.display(), err.message());
            return ExitCode::from(1);
        }
    };
    if !is_executable_metadata(&wrapper_meta) {
        eprintln!(
            "mantle wrap-exec: refusing wrapper '{}' without execute permission bit",
            canonical_wrapper.display()
        );
        return ExitCode::from(1);
    }
    if has_unsafe_mode_bits(&wrapper_meta) {
        eprintln!(
            "mantle wrap-exec: refusing wrapper '{}' with forbidden special or world-writable mode bits",
            canonical_wrapper.display()
        );
        return ExitCode::from(1);
    }

    let sealed = match parse_and_verify_sealed_executable(&raw) {
        Ok(sealed) => sealed,
        Err(err) => {
            eprintln!("mantle wrap-exec: refusing tampered or invalid wrapper '{}': {err}", wrapper_path.display());
            return ExitCode::from(1);
        }
    };

    let mut cfg_errors = Vec::new();
    let (_, cfg_ok) = verify_config_files_on_disk(&sealed, &mut cfg_errors);
    if !cfg_ok || !cfg_errors.is_empty() {
        for err in &cfg_errors {
            eprintln!("mantle wrap-exec: config verification failed: {err}");
        }
        return ExitCode::from(1);
    }

    let ambient = collect_ambient_env();
    let resolved_creds = match resolve_vault_credentials(&sealed.credentials, &ambient.utf8) {
        Ok(creds) => creds,
        Err(err) => {
            eprintln!("mantle wrap-exec: credential resolution failed: {err}");
            return ExitCode::from(1);
        }
    };

    exec_sealed_now(&sealed, &ambient, &resolved_creds, user_args)
}

/// Evaluate `<SPEC>`, materialize any `config_files` into an ephemeral `0700` temp directory
/// (cleaned up on exit), resolve any declared `aspen-vault-socket` credentials (fail-closed),
/// apply `compute_exec_env` + DAG-resolved flags, and run `<executable>` forwarding its exact
/// exit status.
pub(super) fn run_spec_ephemeral(spec_path: &Path, user_args: &[OsString]) -> Result<(), RunError> {
    let (spec, _) = load_wrapper_spec(spec_path)?;
    let needs_temp_dir = !spec.config_files.is_empty() || spec_references_config_dir(&spec);
    let temp_dir = if needs_temp_dir {
        let dir = tempfile::Builder::new()
            .prefix("mantle-wrap-run-")
            .tempdir()
            .map_err(|err| RunError::Internal(format!("creating ephemeral config dir: {err}")))?;
        set_private_dir_mode(dir.path())?;
        Some(dir)
    } else {
        None
    };

    let config_dir_str = match &temp_dir {
        Some(dir) => path_to_utf8(dir.path(), "ephemeral config_dir")?,
        None => String::from(DEFAULT_EMPTY_CONFIG_DIR),
    };
    let resolved = resolve_wrapper(&spec, &config_dir_str)
        .map_err(|err| RunError::Eval(format!("resolving wrapper spec '{}': {err}", spec_path.display())))?;

    if let Some(dir) = &temp_dir {
        materialize_config_files(dir.path(), None, dir.path(), &resolved.config_files)?;
    }

    let ambient = collect_ambient_env();
    let resolved_creds = match resolve_vault_credentials(&resolved.sealed.credentials, &ambient.utf8) {
        Ok(creds) => creds,
        Err(err) => {
            drop(temp_dir);
            eprintln!("mantle wrap run: credential resolution failed: {err}");
            return Err(RunError::Reported(1));
        }
    };

    let mut cmd = build_exec_command(&resolved.sealed, &ambient, &resolved_creds, user_args);
    let status = cmd.status().map_err(|err| {
        RunError::Internal(format!("executing wrapped binary '{}': {err}", resolved.sealed.executable))
    })?;

    // Explicitly drop ephemeral config directory before returning exit status.
    drop(temp_dir);

    forward_exit_status(status)
}

fn exec_sealed_now(
    sealed: &SealedWrapper,
    ambient: &AmbientEnv,
    resolved_creds: &BTreeMap<String, String>,
    user_args: &[OsString],
) -> ExitCode {
    let mut cmd = build_exec_command(sealed, ambient, resolved_creds, user_args);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        let code = if err.kind() == std::io::ErrorKind::PermissionDenied {
            126
        } else {
            127
        };
        eprintln!("mantle wrap-exec: execve '{}' failed: {err}", sealed.executable);
        ExitCode::from(code)
    }

    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(status) => status_to_exit_code(status),
            Err(err) => {
                eprintln!("mantle wrap-exec: executing '{}' failed: {err}", sealed.executable);
                ExitCode::from(127)
            }
        }
    }
}

fn build_exec_command(
    sealed: &SealedWrapper,
    ambient: &AmbientEnv,
    resolved_creds: &BTreeMap<String, String>,
    user_args: &[OsString],
) -> Command {
    let mut final_utf8 = compute_exec_env(sealed, &ambient.utf8);
    for (env_var, secret_value) in resolved_creds {
        final_utf8.insert(env_var.clone(), secret_value.clone());
    }

    let mut cmd = Command::new(&sealed.executable);
    cmd.args(&sealed.prepend_args);
    cmd.args(user_args);
    cmd.args(&sealed.append_args);
    cmd.env_clear();

    if !sealed.clean_env {
        let mutates_path = !sealed.path_prepend.is_empty() || !sealed.path_append.is_empty();
        for (raw_key, raw_val) in &ambient.raw_non_utf8 {
            let is_overridden = raw_key.to_str().is_some_and(|key| {
                sealed.env_unset.iter().any(|u| u == key)
                    || final_utf8.contains_key(key)
                    || (mutates_path && key == "PATH")
            });
            if !is_overridden {
                cmd.env(raw_key, raw_val);
            }
        }
    }
    cmd.envs(&final_utf8);
    cmd
}

/// Collect ambient environment variables using `std::env::vars_os()` so non-UTF-8 ambient values
/// never panic.
fn collect_ambient_env() -> AmbientEnv {
    let mut utf8 = BTreeMap::new();
    let mut raw_non_utf8 = Vec::new();
    for (key_os, val_os) in std::env::vars_os() {
        match (key_os.to_str(), val_os.to_str()) {
            (Some(k), Some(v)) => {
                utf8.insert(k.to_string(), v.to_string());
            }
            _ => {
                raw_non_utf8.push((key_os, val_os));
            }
        }
    }
    AmbientEnv { utf8, raw_non_utf8 }
}

/// Resolve all declared `aspen-vault-socket` credentials over the local Unix socket, failing
/// closed whenever `!credentials.is_empty()` and the socket is unavailable or any fetch fails.
fn resolve_vault_credentials(
    credentials: &BTreeMap<String, WrapperCredential>,
    ambient_utf8: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    if credentials.is_empty() {
        return Ok(BTreeMap::new());
    }

    #[cfg(not(unix))]
    {
        let _ = ambient_utf8;
        Err(String::from("aspen-vault-socket credentials require a Unix host"))
    }

    #[cfg(unix)]
    {
        let sock_path = discover_aspen_vault_socket(ambient_utf8)?;
        let mut resolved = BTreeMap::new();
        for (cred_name, cred) in credentials {
            match cred.provider {
                CredentialProvider::AspenVaultSocket => {
                    let value = fetch_vault_credential(&sock_path, cred_name, cred)?;
                    resolved.insert(cred.env_var.clone(), value);
                }
            }
        }
        Ok(resolved)
    }
}

#[cfg(unix)]
fn discover_aspen_vault_socket(ambient_utf8: &BTreeMap<String, String>) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::FileTypeExt;
    use std::path::PathBuf;

    if let Some(explicit_os) = std::env::var_os("ASPEN_VAULT_SOCKET") {
        let is_blank = explicit_os.is_empty() || explicit_os.to_str().is_some_and(|text| text.trim().is_empty());
        if !is_blank {
            let explicit_path = PathBuf::from(&explicit_os);
            if let Ok(meta) = std::fs::metadata(&explicit_path)
                && meta.file_type().is_socket()
            {
                return Ok(explicit_path);
            }
            return Err(format!(
                "explicit $ASPEN_VAULT_SOCKET '{}' is missing or not a Unix socket",
                explicit_path.display()
            ));
        }
    }

    let mut candidates = Vec::<PathBuf>::with_capacity(4);
    if let Some(xdg_runtime) = ambient_utf8.get("XDG_RUNTIME_DIR")
        && !xdg_runtime.trim().is_empty()
    {
        let base = PathBuf::from(xdg_runtime);
        candidates.push(base.join("aspen-vault/vault.sock"));
        candidates.push(base.join("aspen-vault.sock"));
    }
    candidates.push(PathBuf::from("/run/aspen-vault/vault.sock"));
    candidates.push(PathBuf::from("/run/aspen-vault.sock"));

    for candidate in &candidates {
        if let Ok(meta) = std::fs::metadata(candidate)
            && meta.file_type().is_socket()
        {
            return Ok(candidate.clone());
        }
    }

    Err(String::from(
        "aspen-vault-socket unavailable (checked $XDG_RUNTIME_DIR/aspen-vault/vault.sock, $XDG_RUNTIME_DIR/aspen-vault.sock, /run/aspen-vault/vault.sock, /run/aspen-vault.sock)",
    ))
}

#[cfg(unix)]
fn fetch_vault_credential(sock_path: &Path, cred_name: &str, cred: &WrapperCredential) -> Result<String, String> {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let timeout = Duration::from_secs(VAULT_IO_TIMEOUT_SECS);
    let mut stream = UnixStream::connect(sock_path).map_err(|err| {
        format!("connecting to aspen-vault socket '{}' for '{cred_name}': {err}", sock_path.display())
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| format!("setting read timeout on aspen-vault socket: {err}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| format!("setting write timeout on aspen-vault socket: {err}"))?;

    let req = VaultCredRequest {
        schema: ASPEN_VAULT_CRED_REQ_SCHEMA,
        scope: &cred.scope,
        artifact: &cred.artifact,
    };
    let mut req_line =
        serde_json::to_string(&req).map_err(|err| format!("serializing vault request for '{cred_name}': {err}"))?;
    req_line.push('\n');
    stream
        .write_all(req_line.as_bytes())
        .map_err(|err| format!("sending vault request for '{cred_name}': {err}"))?;
    stream.flush().map_err(|err| format!("flushing vault request for '{cred_name}': {err}"))?;

    let mut reader = BufReader::new(stream.take(MAX_VAULT_RESPONSE_BYTES.saturating_add(1)));
    let mut resp_line = String::new();
    let read_bytes = reader
        .read_line(&mut resp_line)
        .map_err(|err| format!("reading vault response for '{cred_name}': {err}"))?;
    if read_bytes == 0 {
        return Err(format!("aspen-vault closed connection without response for '{cred_name}'"));
    }
    let exceeds = u64::try_from(resp_line.len()).map_or(true, |n| n > MAX_VAULT_RESPONSE_BYTES);
    if exceeds {
        return Err(format!("aspen-vault response for '{cred_name}' exceeds {MAX_VAULT_RESPONSE_BYTES} byte limit"));
    }

    let trimmed = resp_line.trim_end_matches(['\r', '\n']);
    let parsed: VaultCredResponse = serde_json::from_str(trimmed)
        .map_err(|err| format!("invalid JSON from aspen-vault for '{cred_name}': {err}"))?;
    if let Some(err_msg) = parsed.error {
        return Err(format!("aspen-vault denied '{cred_name}': {err_msg}"));
    }
    let Some(value) = parsed.value else {
        return Err(format!("aspen-vault response for '{cred_name}' missing 'value' field"));
    };
    if value.contains('\0') {
        return Err(format!("aspen-vault returned NUL byte in credential '{cred_name}'"));
    }
    Ok(value)
}

fn spec_references_config_dir(spec: &WrapperSpec) -> bool {
    let in_env = spec.env.values().any(|val| val.contains(CONFIG_DIR_PLACEHOLDER));
    let in_flags = spec.flags.iter().any(|node| node.args.iter().any(|arg| arg.contains(CONFIG_DIR_PLACEHOLDER)));
    in_env || in_flags
}

fn forward_exit_status(status: ExitStatus) -> Result<(), RunError> {
    if status.success() {
        return Ok(());
    }
    Err(RunError::Reported(status_to_u8(status)))
}

#[cfg(not(unix))]
fn status_to_exit_code(status: ExitStatus) -> ExitCode {
    ExitCode::from(status_to_u8(status))
}

fn status_to_u8(status: ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return u8::try_from(code).unwrap_or(1);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            let sig_u8 = u8::try_from(sig).unwrap_or(1);
            return 128u8.saturating_add(sig_u8);
        }
    }
    1
}
