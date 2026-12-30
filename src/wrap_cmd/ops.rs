//! Implementations for `mantle wrap inspect`, `mantle wrap build`, and `mantle wrap verify`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use mantle_application_contract::OutputFormat;
use mantle_wrap_core::FilePermissions;
use mantle_wrap_core::SealedWrapper;
use mantle_wrap_core::WrapperCredential;
use mantle_wrap_core::parse_and_verify_sealed_executable;
use mantle_wrap_core::render_sealed_executable;
use mantle_wrap_core::resolve_wrapper;
use serde::Serialize;

use crate::errors::RunError;
use crate::wrap_cmd::io::MAX_SEALED_WRAPPER_BYTES;
use crate::wrap_cmd::io::atomic_write_bytes;
use crate::wrap_cmd::io::has_extension_ci;
use crate::wrap_cmd::io::has_unsafe_mode_bits;
use crate::wrap_cmd::io::is_executable_metadata;
use crate::wrap_cmd::io::load_wrapper_spec;
use crate::wrap_cmd::io::materialize_config_files;
use crate::wrap_cmd::io::path_to_utf8;
use crate::wrap_cmd::io::read_regular_utf8_nofollow;
use crate::wrap_cmd::io::resolve_clean_abs_path;
use crate::wrap_cmd::io::validate_cli_path;
use crate::wrap_cmd::io::verify_config_files_on_disk;
use crate::wrap_cmd::io::verify_existing_dir_not_symlink;
use crate::wrap_cmd::io::verify_no_symlink_escape;

pub const WRAP_INSPECT_SCHEMA: &str = "mantle.wrapper-inspect.v1";
pub const WRAP_BUILD_SCHEMA: &str = "mantle.wrapper-build.v1";
pub const WRAP_VERIFY_SCHEMA: &str = "mantle.wrapper-verify.v1";

#[derive(Serialize)]
struct InspectPayload<'a> {
    schema: &'static str,
    source_kind: &'static str,
    digest_blake3: &'a str,
    name: &'a str,
    bin_name: &'a str,
    executable: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    argv0: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chdir: Option<&'a str>,
    config_dir: &'a str,
    clean_env: bool,
    env_keep: &'a [String],
    env_unset: &'a [String],
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env_default: &'a BTreeMap<String, String>,
    env: &'a BTreeMap<String, String>,
    path_prepend: &'a [String],
    path_append: &'a [String],
    prepend_args: &'a [String],
    append_args: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    flag_order: Option<&'a [String]>,
    config_files_digests: &'a BTreeMap<String, String>,
    credentials: &'a BTreeMap<String, WrapperCredential>,
}

#[derive(Serialize)]
struct BuildPayload {
    schema: &'static str,
    bin_path: String,
    config_dir: String,
    digest_blake3: String,
    config_file_count: usize,
}

#[derive(Serialize)]
struct VerifyPayload {
    schema: &'static str,
    ok: bool,
    sealed_bin: String,
    seal_valid: bool,
    executable_valid: bool,
    config_files_checked: usize,
    config_files_valid: bool,
    digest_blake3: Option<String>,
    errors: Vec<String>,
}

/// Execute `mantle wrap inspect <SPEC_OR_SEALED> [--config-dir <DIR>] [--json]`.
pub(super) fn run_inspect(
    target: &Path,
    explicit_config_dir: Option<&Path>,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    validate_cli_path(target, "inspect target")?;
    let resolved_target = resolve_clean_abs_path(target)?;
    let is_spec = has_extension_ci(&resolved_target, "ncl") || has_extension_ci(&resolved_target, "json");

    let (source_kind, sealed, flag_order) = if is_spec {
        let (spec, spec_abs) = load_wrapper_spec(&resolved_target)?;
        let config_dir_path = resolve_inspect_config_dir(explicit_config_dir, &spec_abs)?;
        let config_dir_str = path_to_utf8(&config_dir_path, "--config-dir")?;
        let resolved = resolve_wrapper(&spec, &config_dir_str)
            .map_err(|err| RunError::Eval(format!("resolving wrapper spec {}: {err}", spec_abs.display())))?;
        ("spec", resolved.sealed, Some(resolved.flag_order))
    } else {
        if explicit_config_dir.is_some() {
            return Err(RunError::Eval(
                "--config-dir cannot be used when inspecting an already-built sealed wrapper executable".to_string(),
            ));
        }
        let canonical_target = fs::canonicalize(&resolved_target).map_err(|err| {
            RunError::Eval(format!("resolving sealed wrapper '{}': {err}", resolved_target.display()))
        })?;
        let (raw, _) = read_regular_utf8_nofollow(&canonical_target, MAX_SEALED_WRAPPER_BYTES)?;
        let sealed = parse_and_verify_sealed_executable(&raw).map_err(|err| {
            RunError::Eval(format!("verifying sealed wrapper '{}': {err}", canonical_target.display()))
        })?;
        ("sealed", sealed, None)
    };

    if output_format == OutputFormat::Json {
        let payload = InspectPayload {
            schema: WRAP_INSPECT_SCHEMA,
            source_kind,
            digest_blake3: &sealed.digest_blake3,
            name: &sealed.name,
            bin_name: &sealed.bin_name,
            executable: &sealed.executable,
            argv0: sealed.argv0.as_deref(),
            chdir: sealed.chdir.as_deref(),
            config_dir: &sealed.config_dir,
            clean_env: sealed.clean_env,
            env_keep: &sealed.env_keep,
            env_unset: &sealed.env_unset,
            env_default: &sealed.env_default,
            env: &sealed.env,
            path_prepend: &sealed.path_prepend,
            path_append: &sealed.path_append,
            prepend_args: &sealed.prepend_args,
            append_args: &sealed.append_args,
            flag_order: flag_order.as_deref(),
            config_files_digests: &sealed.config_files_digests,
            credentials: &sealed.credentials,
        };
        let rendered = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing wrap inspect JSON: {err}")))?;
        println!("{rendered}");
        return Ok(());
    }

    print_inspect_human(source_kind, &sealed, flag_order.as_deref());
    Ok(())
}

/// Execute `mantle wrap build <SPEC> --out <OUT_DIR> [--mantle-bin <PATH>] [--json]`.
pub(super) fn run_build(
    spec_path: &Path,
    out_dir: &Path,
    explicit_mantle_bin: Option<&Path>,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    validate_cli_path(out_dir, "--out")?;
    let (mut spec, _) = load_wrapper_spec(spec_path)?;
    resolve_immutable_store_executable(&mut spec);
    let abs_out = resolve_clean_abs_path(out_dir)?;
    verify_existing_dir_not_symlink(&abs_out, "--out")?;

    let config_dir = abs_out.join("config");
    let config_dir_str = path_to_utf8(&config_dir, "output config_dir")?;

    let mantle_bin_str = resolve_mantle_bin_path(explicit_mantle_bin)?;
    let resolved = resolve_wrapper(&spec, &config_dir_str)
        .map_err(|err| RunError::Eval(format!("resolving wrapper spec '{}': {err}", spec_path.display())))?;
    let sealed_text = render_sealed_executable(&mantle_bin_str, &resolved.sealed)
        .map_err(|err| RunError::Eval(format!("rendering sealed wrapper executable: {err}")))?;

    // Guard both `<out>/bin/<bin_name>` and `<out>/config/<rel>` against symlink escapes BEFORE
    // writing.
    let bin_rel = Path::new("bin").join(&resolved.sealed.bin_name);
    verify_no_symlink_escape(&abs_out, &bin_rel, "wrapper bin output")?;
    verify_existing_dir_not_symlink(&abs_out.join("bin"), "wrapper bin directory")?;

    // Write config files first, then atomically publish the sealed executable.
    materialize_config_files(&abs_out, Some(Path::new("config")), &config_dir, &resolved.config_files)?;
    let bin_path = abs_out.join(&bin_rel);
    atomic_write_bytes(&bin_path, sealed_text.as_bytes(), FilePermissions::EXECUTABLE_DEFAULT.mode())?;

    let config_file_count = resolved.config_files.len();
    let bin_path_str = bin_path.display().to_string();
    let digest = resolved.sealed.digest_blake3;

    if output_format == OutputFormat::Json {
        let payload = BuildPayload {
            schema: WRAP_BUILD_SCHEMA,
            bin_path: bin_path_str,
            config_dir: config_dir_str,
            digest_blake3: digest,
            config_file_count,
        };
        let rendered = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing wrap build JSON: {err}")))?;
        println!("{rendered}");
        return Ok(());
    }

    let short = digest.get(..12).unwrap_or(digest.as_str());
    println!(
        "mantle wrap build: {} (config_dir={}, blake3:{short}, config_files={config_file_count})",
        bin_path_str, config_dir_str,
    );
    Ok(())
}

/// Execute `mantle wrap verify <SEALED_BIN> [--json]`.
pub(super) fn run_verify(sealed_bin: &Path, output_format: OutputFormat) -> Result<(), RunError> {
    validate_cli_path(sealed_bin, "sealed wrapper path")?;
    let resolved_bin = resolve_clean_abs_path(sealed_bin)?;
    let mut errors = Vec::<String>::new();

    let (raw, bin_mode_valid) = match fs::canonicalize(&resolved_bin) {
        Ok(canonical_bin) => match read_regular_utf8_nofollow(&canonical_bin, MAX_SEALED_WRAPPER_BYTES) {
            Ok((text, meta)) => {
                let mut mode_ok = true;
                if !is_executable_metadata(&meta) {
                    errors.push(format!(
                        "sealed wrapper '{}' is missing execute permission bit",
                        canonical_bin.display()
                    ));
                    mode_ok = false;
                }
                if has_unsafe_mode_bits(&meta) {
                    errors.push(format!(
                        "sealed wrapper '{}' has forbidden special or world-writable mode bits",
                        canonical_bin.display()
                    ));
                    mode_ok = false;
                }
                (Some(text), mode_ok)
            }
            Err(err) => {
                errors.push(format!("reading sealed wrapper '{}': {}", canonical_bin.display(), err.message()));
                (None, false)
            }
        },
        Err(err) => {
            errors.push(format!("resolving sealed wrapper '{}': {err}", resolved_bin.display()));
            (None, false)
        }
    };

    let sealed_opt = match raw.as_deref() {
        Some(text) => match parse_and_verify_sealed_executable(text) {
            Ok(sealed) => Some(sealed),
            Err(err) => {
                errors.push(format!("BLAKE3 seal verification failed: {err}"));
                None
            }
        },
        None => None,
    };

    let seal_valid = sealed_opt.is_some();
    let mut executable_valid = false;
    let mut config_files_checked: usize = 0;
    let mut config_files_valid = false;
    let mut digest_blake3 = None;

    if let Some(sealed) = &sealed_opt {
        digest_blake3 = Some(sealed.digest_blake3.clone());
        executable_valid = verify_target_executable(&sealed.executable, &mut errors);
        let (checked, all_ok) = verify_config_files_on_disk(sealed, &mut errors);
        config_files_checked = checked;
        config_files_valid = all_ok;
    }

    let ok = bin_mode_valid && seal_valid && executable_valid && config_files_valid && errors.is_empty();
    let payload = VerifyPayload {
        schema: WRAP_VERIFY_SCHEMA,
        ok,
        sealed_bin: resolved_bin.display().to_string(),
        seal_valid,
        executable_valid,
        config_files_checked,
        config_files_valid,
        digest_blake3,
        errors,
    };

    if output_format == OutputFormat::Json {
        let rendered = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing wrap verify JSON: {err}")))?;
        println!("{rendered}");
    } else {
        print_verify_human(&payload);
    }

    if ok { Ok(()) } else { Err(RunError::Reported(1)) }
}

const MAX_EXECUTABLE_SYMLINK_HOPS: usize = 40;

fn resolve_immutable_store_executable(spec: &mut mantle_wrap_core::WrapperSpec) {
    if is_immutable_store_path_str(&spec.executable) {
        return;
    }
    let exec_path = Path::new(&spec.executable);
    let Some(resolved) = resolve_store_symlink_preserving_multicall(exec_path) else {
        return;
    };
    if resolved == exec_path {
        return;
    }
    let Some(resolved_str) = resolved.to_str() else {
        return;
    };
    if is_immutable_store_path_str(resolved_str) && fs::metadata(&resolved).is_ok_and(|meta| meta.is_file()) {
        preserve_multicall_argv0(&mut spec.argv0, exec_path, &resolved);
        spec.executable = resolved_str.to_string();
    }
}

fn is_immutable_store_path_str(path: &str) -> bool {
    path.starts_with("/nix/store/") || path.starts_with("/mantle/store/")
}

fn canonicalize_parent_preserve_leaf(path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let canon_parent = fs::canonicalize(parent).ok()?;
    Some(canon_parent.join(file_name))
}

/// Follow executable symlinks into `/nix/store/` or `/mantle/store/` while stopping
/// before an internal store-to-store multicall basename change (e.g. `bin/env -> coreutils`),
/// so both `AT_EXECFN`-based (`uutils-coreutils`) and `argv0`-based (GNU `coreutils`/BusyBox)
/// multicall binaries continue to dispatch the expected applet.
fn resolve_store_symlink_preserving_multicall(exec_path: &Path) -> Option<PathBuf> {
    let mut current = canonicalize_parent_preserve_leaf(exec_path).unwrap_or_else(|| exec_path.to_path_buf());
    for _ in 0..MAX_EXECUTABLE_SYMLINK_HOPS {
        let meta = fs::symlink_metadata(&current).ok()?;
        if !meta.file_type().is_symlink() {
            return Some(current);
        }
        let target = fs::read_link(&current).ok()?;
        let next_raw = if target.is_absolute() {
            target
        } else {
            current.parent()?.join(target)
        };
        let next = canonicalize_parent_preserve_leaf(&next_raw).unwrap_or(next_raw);
        let current_in_store = current.to_str().is_some_and(is_immutable_store_path_str);
        if current_in_store && current.file_name() != next.file_name() {
            return Some(current);
        }
        current = next;
    }
    None
}

fn preserve_multicall_argv0(argv0: &mut Option<String>, original: &Path, resolved: &Path) {
    if argv0.is_some() {
        return;
    }
    let Some(orig_name) = original.file_name().and_then(std::ffi::OsStr::to_str) else {
        return;
    };
    let Some(resolved_name) = resolved.file_name().and_then(std::ffi::OsStr::to_str) else {
        return;
    };
    if orig_name != resolved_name
        && !orig_name.is_empty()
        && !orig_name.contains('\0')
        && !orig_name.chars().any(char::is_control)
    {
        *argv0 = Some(orig_name.to_string());
    }
}

fn verify_target_executable(executable: &str, errors: &mut Vec<String>) -> bool {
    let exec_path = Path::new(executable);
    match fs::metadata(exec_path) {
        Ok(meta) if is_executable_metadata(&meta) => true,
        Ok(meta) if !meta.is_file() => {
            errors.push(format!("target executable '{executable}' is not a regular file"));
            false
        }
        Ok(_) => {
            errors.push(format!("target executable '{executable}' is not executable"));
            false
        }
        Err(err) => {
            errors.push(format!("target executable '{executable}' missing or unreadable: {err}"));
            false
        }
    }
}

fn resolve_inspect_config_dir(explicit: Option<&Path>, spec_abs: &Path) -> Result<PathBuf, RunError> {
    if let Some(dir) = explicit {
        validate_cli_path(dir, "--config-dir")?;
        return resolve_clean_abs_path(dir);
    }
    let parent = spec_abs.parent().unwrap_or_else(|| Path::new("/"));
    Ok(parent.join("config"))
}

fn resolve_mantle_bin_path(explicit: Option<&Path>) -> Result<String, RunError> {
    if let Some(raw) = explicit {
        validate_cli_path(raw, "--mantle-bin")?;
        let abs = resolve_clean_abs_path(raw)?;
        return path_to_utf8(&abs, "--mantle-bin");
    }
    let current = std::env::current_exe().map_err(|err| {
        RunError::Internal(format!("resolving current mantle binary path (pass --mantle-bin): {err}"))
    })?;
    let chosen = fs::canonicalize(&current).unwrap_or(current);
    path_to_utf8(&chosen, "mantle binary path")
}

fn print_inspect_human(source_kind: &str, sealed: &SealedWrapper, flag_order: Option<&[String]>) {
    let short = sealed.digest_blake3.get(..12).unwrap_or(sealed.digest_blake3.as_str());
    println!("wrapper {} (bin={}, source={source_kind}, blake3:{short})", sealed.name, sealed.bin_name);
    println!("  executable:    {}", sealed.executable);
    if let Some(argv0) = &sealed.argv0 {
        println!("  argv0:         {argv0}");
    }
    if let Some(chdir) = &sealed.chdir {
        println!("  chdir:         {chdir}");
    }
    println!("  config_dir:    {}", sealed.config_dir);
    println!("  clean_env:     {}", sealed.clean_env);
    if let Some(order) = flag_order {
        println!("  flag_order:    {order:?}");
    }
    println!("  prepend_args:  {:?}", sealed.prepend_args);
    println!("  append_args:   {:?}", sealed.append_args);
    if !sealed.env_keep.is_empty() {
        println!("  env_keep:      {:?}", sealed.env_keep);
    }
    if !sealed.env_unset.is_empty() {
        println!("  env_unset:     {:?}", sealed.env_unset);
    }
    if !sealed.env_default.is_empty() {
        println!("  env_default:   {} var(s)", sealed.env_default.len());
    }
    if !sealed.env.is_empty() {
        println!("  env:           {} var(s)", sealed.env.len());
    }
    if !sealed.path_prepend.is_empty() {
        println!("  path_prepend:  {:?}", sealed.path_prepend);
    }
    if !sealed.path_append.is_empty() {
        println!("  path_append:   {:?}", sealed.path_append);
    }
    println!("  config_files:  {} file(s)", sealed.config_files_digests.len());
    println!("  credentials:   {} binding(s)", sealed.credentials.len());
}

fn print_verify_human(payload: &VerifyPayload) {
    if payload.ok {
        let short = payload.digest_blake3.as_deref().and_then(|d| d.get(..12)).unwrap_or("unknown");
        println!(
            "mantle wrap verify: PASS {} (blake3:{short}, config_files={})",
            payload.sealed_bin, payload.config_files_checked
        );
        return;
    }
    println!("mantle wrap verify: FAIL {}", payload.sealed_bin);
    for err in &payload.errors {
        println!("  - {err}");
    }
}
