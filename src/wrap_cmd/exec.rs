//! Zero-shell `wrap-exec` fast-path (`execve`), direct-LAN Iroh `aspen-vault-iroh`
//! (`ALPN /onix/secrets/1`) credential resolution, and ephemeral `mantle wrap run` executor.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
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
use zeroize::Zeroize;
use zeroize::Zeroizing;

use crate::aspen_vault_iroh::SecretFetchSpec;
use crate::aspen_vault_iroh::fetch_secrets_batch;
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

struct AmbientEnv {
    utf8: BTreeMap<String, String>,
    raw_non_utf8: Vec<(OsString, OsString)>,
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
/// 4. Any declared `aspen-vault-iroh` credentials over ALPN `/onix/secrets/1` (fail-closed exit `1`
///    if Iroh target/key/fetch fails).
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
    let resolved_creds = match resolve_vault_credentials(&sealed.credentials) {
        Ok(creds) => creds,
        Err(err) => {
            eprintln!("mantle wrap-exec: credential resolution failed: {err}");
            return ExitCode::from(1);
        }
    };

    exec_sealed_now(&sealed, &ambient, &resolved_creds, user_args)
}

/// Evaluate `<SPEC>`, materialize any `config_files` into an ephemeral `0700` temp directory
/// (cleaned up on exit), resolve any declared `aspen-vault-iroh` credentials (fail-closed),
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
    let resolved_creds = match resolve_vault_credentials(&resolved.sealed.credentials) {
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

    // Explicitly drop ephemeral config directory and zeroized credentials before returning.
    drop(resolved_creds);
    drop(temp_dir);

    forward_exit_status(status)
}

fn exec_sealed_now(
    sealed: &SealedWrapper,
    ambient: &AmbientEnv,
    resolved_creds: &BTreeMap<String, Zeroizing<String>>,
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
    resolved_creds: &BTreeMap<String, Zeroizing<String>>,
    user_args: &[OsString],
) -> Command {
    let mut final_utf8 = compute_exec_env(sealed, &ambient.utf8);
    let mutates_path = !sealed.path_prepend.is_empty() || !sealed.path_append.is_empty();

    let mut preserved_non_utf8 = Vec::new();
    let mut preserved_non_utf8_keys = BTreeSet::<&str>::new();
    for (raw_key, raw_val) in &ambient.raw_non_utf8 {
        let key_utf8 = raw_key.to_str();
        let kept_by_policy =
            !sealed.clean_env || key_utf8.is_some_and(|key| sealed.env_keep.iter().any(|keep| keep == key));
        let is_unset = key_utf8.is_some_and(|key| sealed.env_unset.iter().any(|u| u == key));
        let is_explicit_override = key_utf8.is_some_and(|key| {
            sealed.env.contains_key(key) || resolved_creds.contains_key(key) || (mutates_path && key == "PATH")
        });
        if kept_by_policy && !is_unset && !is_explicit_override {
            preserved_non_utf8.push((raw_key, raw_val));
            if let Some(key) = key_utf8 {
                preserved_non_utf8_keys.insert(key);
            }
        }
    }

    // LOW-B: env_default must NEVER overwrite an inherited env var whose value is non-UTF-8.
    for key in preserved_non_utf8_keys {
        if sealed.env_default.contains_key(key) {
            final_utf8.remove(key);
        }
    }

    let mut cmd = Command::new(&sealed.executable);
    #[cfg(unix)]
    if let Some(argv0) = &sealed.argv0 {
        use std::os::unix::process::CommandExt;
        cmd.arg0(argv0);
    }
    if let Some(chdir) = &sealed.chdir {
        cmd.current_dir(chdir);
    }
    cmd.args(&sealed.prepend_args);
    cmd.args(user_args);
    cmd.args(&sealed.append_args);
    cmd.env_clear();

    for (raw_key, raw_val) in preserved_non_utf8 {
        cmd.env(raw_key, raw_val);
    }
    cmd.envs(&final_utf8);
    for (env_var, secret_value) in resolved_creds {
        cmd.env(env_var, secret_value.as_str());
    }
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

/// Resolve all declared `aspen-vault-iroh` credentials over direct-LAN Iroh QUIC
/// (`ALPN /onix/secrets/1`), failing closed whenever `!credentials.is_empty()` and any fetch fails.
fn resolve_vault_credentials(
    credentials: &BTreeMap<String, WrapperCredential>,
) -> Result<BTreeMap<String, Zeroizing<String>>, String> {
    if credentials.is_empty() {
        return Ok(BTreeMap::new());
    }

    let mut ordered_entries = Vec::<(&str, &WrapperCredential, String)>::with_capacity(credentials.len());
    for (cred_name, cred) in credentials {
        match cred.provider {
            CredentialProvider::AspenVaultIroh => {
                ordered_entries.push((cred_name.as_str(), cred, cred.secret_id()));
            }
        }
    }
    let specs: Vec<SecretFetchSpec<'_>> = ordered_entries
        .iter()
        .map(|(_, cred, secret_id)| SecretFetchSpec {
            id: secret_id.as_str(),
            unit: cred.unit.as_str(),
            machine: None,
            capability_token: None,
        })
        .collect();

    let fetched = fetch_secrets_batch(&specs)?;
    if fetched.len() != ordered_entries.len() {
        return Err(String::from("aspen-vault-iroh batch response count mismatch"));
    }

    let mut resolved = BTreeMap::new();
    for ((cred_name, cred, _), mut secret_bytes) in ordered_entries.into_iter().zip(fetched) {
        if secret_bytes.contains(&0) {
            secret_bytes.zeroize();
            return Err(format!("aspen-vault returned NUL byte in credential '{cred_name}'"));
        }
        let raw_vec = std::mem::take(&mut *secret_bytes);
        let value = match String::from_utf8(raw_vec) {
            Ok(text) => Zeroizing::new(text),
            Err(err) => {
                let mut invalid_bytes = err.into_bytes();
                invalid_bytes.zeroize();
                return Err(format!("aspen-vault returned non-UTF-8 bytes for env credential '{cred_name}'"));
            }
        };
        resolved.insert(cred.env_var.clone(), value);
    }
    Ok(resolved)
}

fn spec_references_config_dir(spec: &WrapperSpec) -> bool {
    let in_env = spec.env.values().any(|val| val.contains(CONFIG_DIR_PLACEHOLDER));
    let in_env_default = spec.env_default.values().any(|val| val.contains(CONFIG_DIR_PLACEHOLDER));
    let in_chdir = spec.chdir.as_deref().is_some_and(|dir| dir.contains(CONFIG_DIR_PLACEHOLDER));
    let in_flags = spec.flags.iter().any(|node| node.args.iter().any(|arg| arg.contains(CONFIG_DIR_PLACEHOLDER)));
    in_env || in_env_default || in_chdir || in_flags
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
