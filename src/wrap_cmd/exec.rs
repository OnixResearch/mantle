//! Zero-shell `wrap-exec` fast-path (`execve`) and ephemeral `mantle wrap run` executor.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::process::ExitCode;
use std::process::ExitStatus;

use mantle_wrap_core::CONFIG_DIR_PLACEHOLDER;
use mantle_wrap_core::SealedWrapper;
use mantle_wrap_core::WrapperSpec;
use mantle_wrap_core::compute_exec_env;
use mantle_wrap_core::parse_and_verify_sealed_executable;
use mantle_wrap_core::resolve_wrapper;

use crate::errors::RunError;
use crate::wrap_cmd::io::MAX_SEALED_WRAPPER_BYTES;
use crate::wrap_cmd::io::load_wrapper_spec;
use crate::wrap_cmd::io::materialize_config_files;
use crate::wrap_cmd::io::path_to_utf8;
use crate::wrap_cmd::io::read_bounded_utf8;
use crate::wrap_cmd::io::set_private_dir_mode;

const DEFAULT_EMPTY_CONFIG_DIR: &str = "/var/empty";

/// Fast-path dispatcher invoked directly from `main()` BEFORE Clap parses arguments whenever
/// `argv[1] == "wrap-exec"`.
///
/// Expects `args[0]` to be the path to the sealed wrapper executable and `args[1..]` to be the
/// transparent user arguments. Verifies the BLAKE3 seal, computes the clean/mutated environment,
/// builds `[prepend_args..., user_args..., append_args...]`, and replaces the process via `execve`
/// on Unix (zero child shell, zero Clap interference).
pub fn exec_sealed_wrapper_from_os_args(args: &[OsString]) -> ExitCode {
    let Some(wrapper_os) = args.first() else {
        eprintln!("mantle wrap-exec: missing sealed wrapper path argument");
        return ExitCode::from(2);
    };
    let wrapper_path = Path::new(wrapper_os);
    let user_args = &args[1..];

    let raw = match read_bounded_utf8(wrapper_path, MAX_SEALED_WRAPPER_BYTES) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("mantle wrap-exec: failed reading '{}': {}", wrapper_path.display(), err.message());
            return ExitCode::from(1);
        }
    };
    let sealed = match parse_and_verify_sealed_executable(&raw) {
        Ok(sealed) => sealed,
        Err(err) => {
            eprintln!("mantle wrap-exec: refusing tampered or invalid wrapper '{}': {err}", wrapper_path.display());
            return ExitCode::from(1);
        }
    };

    exec_sealed_now(&sealed, user_args)
}

/// Evaluate `<SPEC>`, materialize any `config_files` into an ephemeral `0700` temp directory
/// (cleaned up on exit), apply `compute_exec_env` + DAG-resolved flags, and run `<executable>`
/// forwarding its exact exit status.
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
        materialize_config_files(dir.path(), &resolved.config_files)?;
    }

    let inherited = collect_inherited_env();
    let final_env = compute_exec_env(&resolved.sealed, &inherited);
    let mut cmd = build_exec_command(&resolved.sealed, &final_env, user_args);
    let status = cmd.status().map_err(|err| {
        RunError::Internal(format!("executing wrapped binary '{}': {err}", resolved.sealed.executable))
    })?;

    // Explicitly drop ephemeral config directory before returning exit status.
    drop(temp_dir);

    forward_exit_status(status)
}

fn exec_sealed_now(sealed: &SealedWrapper, user_args: &[OsString]) -> ExitCode {
    let inherited = collect_inherited_env();
    let final_env = compute_exec_env(sealed, &inherited);
    let mut cmd = build_exec_command(sealed, &final_env, user_args);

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

fn build_exec_command(sealed: &SealedWrapper, final_env: &BTreeMap<String, String>, user_args: &[OsString]) -> Command {
    let mut cmd = Command::new(&sealed.executable);
    cmd.args(&sealed.prepend_args);
    cmd.args(user_args);
    cmd.args(&sealed.append_args);
    cmd.env_clear();
    cmd.envs(final_env);
    cmd
}

fn collect_inherited_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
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
