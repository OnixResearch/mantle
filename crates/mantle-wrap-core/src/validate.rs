//! Fail-closed validation for `mantle.wrapper.v1` and `mantle.wrapper-sealed.v1`.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use crate::error::WrapCoreError;
use crate::schema::BLAKE3_HEX_LEN;
use crate::schema::CONFIG_DIR_PLACEHOLDER;
use crate::schema::FlagNode;
use crate::schema::MAX_CONFIG_FILE_BYTES;
use crate::schema::MAX_CONFIG_FILES;
use crate::schema::MAX_CREDENTIALS;
use crate::schema::MAX_ENV_ENTRIES;
use crate::schema::MAX_ENV_VALUE_BYTES;
use crate::schema::MAX_FLAG_ARG_BYTES;
use crate::schema::MAX_FLAG_ARGS;
use crate::schema::MAX_FLAG_EDGES;
use crate::schema::MAX_FLAGS;
use crate::schema::MAX_PATH_BYTES;
use crate::schema::MAX_PATH_DEPTH;
use crate::schema::MAX_PATH_MUTATIONS;
use crate::schema::MAX_PERMISSION_MODE;
use crate::schema::MAX_TOKEN_BYTES;
use crate::schema::SEALED_WRAPPER_SCHEMA;
use crate::schema::SEALED_WRAPPER_VERSION;
use crate::schema::SealedWrapper;
use crate::schema::USER_ARGS_SENTINEL;
use crate::schema::WRAPPER_SPEC_SCHEMA;
use crate::schema::WRAPPER_SPEC_VERSION;
use crate::schema::WrapperConfigFile;
use crate::schema::WrapperCredential;
use crate::schema::WrapperSpec;

const MAX_VAULT_HOST_BYTES: u32 = 64;
const FORBIDDEN_ENV_VARS: &[&str] = &[
    "PATH",
    "IFS",
    "BASH_ENV",
    "ENV",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "PROMPT_COMMAND",
    "GCONV_PATH",
    "CREDENTIALS_DIRECTORY",
];
const FORBIDDEN_ENV_VAR_PREFIXES: &[&str] = &["LD_", "DYLD_", "ASPEN_VAULT_IROH_"];
const SECRET_VALUE_MARKERS: &[&str] = &[
    "sk-live-",
    "sk-proj-",
    "sk-ant-",
    "-----BEGIN ",
    "ghp_",
    "github_pat_",
    "AKIA",
];

/// Validate all schema, path, env, flag, config file, and credential invariants of `WrapperSpec`.
pub(crate) fn validate_wrapper_spec(spec: &WrapperSpec) -> Result<(), WrapCoreError> {
    if spec.schema != WRAPPER_SPEC_SCHEMA {
        return Err(WrapCoreError::InvalidSchema {
            expected: WRAPPER_SPEC_SCHEMA.to_string(),
            actual: spec.schema.clone(),
        });
    }
    if spec.version != WRAPPER_SPEC_VERSION {
        return Err(WrapCoreError::UnsupportedVersion {
            expected: WRAPPER_SPEC_VERSION,
            actual: spec.version,
        });
    }
    validate_safe_token("name", &spec.name)?;
    validate_bin_name(&spec.bin_name)?;
    validate_absolute_path("executable", &spec.executable, false)?;
    if let Some(argv0) = &spec.argv0 {
        validate_argv0(argv0)?;
    }
    if let Some(chdir) = &spec.chdir {
        validate_spec_chdir(chdir)?;
    }
    validate_env_section(&spec.env_keep, &spec.env_unset, &spec.env)?;
    validate_env_default(&spec.env_default)?;
    validate_path_mutations("path_prepend", &spec.path_prepend)?;
    validate_path_mutations("path_append", &spec.path_append)?;
    validate_flags(&spec.flags)?;
    validate_config_files(&spec.config_files)?;
    validate_credentials(&spec.credentials, &spec.env, &spec.env_default)?;
    Ok(())
}

/// Validate all structural invariants of a parsed `SealedWrapper` (except digest match).
pub(crate) fn validate_sealed_wrapper(sealed: &SealedWrapper) -> Result<(), WrapCoreError> {
    if sealed.schema != SEALED_WRAPPER_SCHEMA {
        return Err(WrapCoreError::InvalidSchema {
            expected: SEALED_WRAPPER_SCHEMA.to_string(),
            actual: sealed.schema.clone(),
        });
    }
    if sealed.version != SEALED_WRAPPER_VERSION {
        return Err(WrapCoreError::UnsupportedVersion {
            expected: SEALED_WRAPPER_VERSION,
            actual: sealed.version,
        });
    }
    validate_blake3_hex("digest_blake3", &sealed.digest_blake3)?;
    validate_safe_token("name", &sealed.name)?;
    validate_bin_name(&sealed.bin_name)?;
    validate_absolute_path("executable", &sealed.executable, false)?;
    if let Some(argv0) = &sealed.argv0 {
        validate_argv0(argv0)?;
    }
    if let Some(chdir) = &sealed.chdir {
        validate_chdir_absolute_path(chdir)?;
    }
    validate_absolute_path("config_dir", &sealed.config_dir, false)?;
    validate_env_section(&sealed.env_keep, &sealed.env_unset, &sealed.env)?;
    validate_env_default(&sealed.env_default)?;
    validate_path_mutations("path_prepend", &sealed.path_prepend)?;
    validate_path_mutations("path_append", &sealed.path_append)?;
    validate_arg_list("prepend_args", &sealed.prepend_args)?;
    validate_arg_list("append_args", &sealed.append_args)?;
    validate_config_digests(&sealed.config_files_digests)?;
    validate_credentials(&sealed.credentials, &sealed.env, &sealed.env_default)?;
    Ok(())
}

/// Validate a clean absolute path (`config_dir`, `executable`, or `PATH` dir).
pub(crate) fn validate_absolute_path(field: &str, path: &str, forbid_colon: bool) -> Result<(), WrapCoreError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(invalid_path(field, path, "must be an absolute path starting with '/'"));
    }
    check_bound(path.len(), MAX_PATH_BYTES, field)?;
    if path.contains('\0') || path.chars().any(char::is_control) {
        return Err(invalid_path(field, path, "must not contain NUL or control characters"));
    }
    if path.contains('\\') {
        return Err(invalid_path(field, path, "backslash separators are forbidden"));
    }
    if forbid_colon && path.contains(':') {
        return Err(invalid_path(field, path, "PATH directory entries must not contain ':'"));
    }
    let Some(trimmed) = path.strip_prefix('/') else {
        return Err(invalid_path(field, path, "must be an absolute path starting with '/'"));
    };
    if trimmed.is_empty() {
        return Err(invalid_path(field, path, "root '/' alone is not valid"));
    }
    for segment in trimmed.split('/') {
        let is_bad_seg = segment.is_empty() || segment == "." || segment == "..";
        if is_bad_seg {
            return Err(invalid_path(field, path, "empty, '.', and '..' segments are forbidden"));
        }
    }
    Ok(())
}

/// Validate `mantle_bin` for shebang embedding: clean absolute path, zero whitespace/control chars.
pub(crate) fn validate_mantle_bin(mantle_bin: &str) -> Result<(), WrapCoreError> {
    validate_absolute_path("mantle_bin", mantle_bin, false).map_err(|err| WrapCoreError::InvalidMantleBin {
        path: mantle_bin.to_string(),
        reason: err.to_string(),
    })?;
    if mantle_bin.chars().any(char::is_whitespace) {
        return Err(WrapCoreError::InvalidMantleBin {
            path: mantle_bin.to_string(),
            reason: String::from("shebang interpreter path must not contain whitespace"),
        });
    }
    Ok(())
}

/// Validate a 64-character lowercase hex BLAKE3 digest.
pub fn validate_blake3_hex(field: &str, hex: &str) -> Result<(), WrapCoreError> {
    let is_valid_len = u32::try_from(hex.len()).is_ok_and(|len| len == BLAKE3_HEX_LEN);
    let is_valid_hex = hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !is_valid_len || !is_valid_hex {
        return Err(WrapCoreError::InvalidBlake3Hex {
            field: field.to_string(),
            value: hex.to_string(),
        });
    }
    Ok(())
}

/// Validate a clean relative config file path (`no ..`, `no leading /`, `no control chars`).
pub fn validate_relative_config_path(path: &str) -> Result<(), WrapCoreError> {
    if path.is_empty() {
        return Err(invalid_path("config_files", path, "relative path must not be empty"));
    }
    check_bound(path.len(), MAX_PATH_BYTES, "config_files")?;
    if path.starts_with('/') || path.starts_with('\\') {
        return Err(invalid_path("config_files", path, "leading path separator is forbidden"));
    }
    if path.ends_with('/') || path.ends_with('\\') {
        return Err(invalid_path("config_files", path, "trailing path separator is forbidden"));
    }
    if path.contains('\0') || path.chars().any(char::is_control) || path.contains('\\') {
        return Err(invalid_path("config_files", path, "must not contain NUL, control chars, or '\\'"));
    }
    let mut depth: u32 = 0;
    for segment in path.split('/') {
        depth = depth.saturating_add(1);
        if depth > MAX_PATH_DEPTH {
            return Err(WrapCoreError::BoundExceeded {
                field: String::from("config_files.depth"),
                limit: MAX_PATH_DEPTH,
            });
        }
        let is_bad_seg = segment.is_empty() || segment == "." || segment == "..";
        if is_bad_seg {
            return Err(invalid_path("config_files", path, "empty, '.', and '..' segments are forbidden"));
        }
    }
    Ok(())
}

/// Validate a safe token `^[A-Za-z0-9][A-Za-z0-9._-]*$` with length `1..=128` and no `".."`.
pub(crate) fn validate_safe_token(field: &str, value: &str) -> Result<(), WrapCoreError> {
    if value.is_empty() {
        return Err(invalid_token(field, value, "must not be empty"));
    }
    check_bound(value.len(), MAX_TOKEN_BYTES, field)?;
    let is_first_ok = value.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !is_first_ok || !is_rest_ok || value.contains("..") {
        return Err(invalid_token(field, value, "must match ^[A-Za-z0-9][A-Za-z0-9._-]*$ without '..'"));
    }
    Ok(())
}

fn validate_bin_name(bin_name: &str) -> Result<(), WrapCoreError> {
    if bin_name.is_empty() {
        return Err(invalid_token("bin_name", bin_name, "must not be empty"));
    }
    check_bound(bin_name.len(), MAX_TOKEN_BYTES, "bin_name")?;
    let is_first_ok = bin_name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = bin_name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if !is_first_ok || !is_rest_ok || bin_name.contains("..") {
        return Err(invalid_token("bin_name", bin_name, "must match ^[A-Za-z0-9][A-Za-z0-9._+-]*$ without '..'"));
    }
    Ok(())
}

fn validate_env_var_name(field: &str, name: &str) -> Result<(), WrapCoreError> {
    if name.is_empty() {
        return Err(invalid_env(field, name, "must not be empty"));
    }
    check_bound(name.len(), MAX_TOKEN_BYTES, field)?;
    let is_first_ok = name.as_bytes().first().is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_');
    let is_rest_ok = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !is_first_ok || !is_rest_ok {
        return Err(invalid_env(field, name, "must match ^[A-Za-z_][A-Za-z0-9_]*$"));
    }
    Ok(())
}

fn validate_env_section(
    env_keep: &[String],
    env_unset: &[String],
    env: &BTreeMap<String, String>,
) -> Result<(), WrapCoreError> {
    check_bound(env_keep.len(), MAX_ENV_ENTRIES, "env_keep")?;
    for name in env_keep {
        validate_env_var_name("env_keep", name)?;
    }
    check_bound(env_unset.len(), MAX_ENV_ENTRIES, "env_unset")?;
    for name in env_unset {
        validate_env_var_name("env_unset", name)?;
    }
    check_bound(env.len(), MAX_ENV_ENTRIES, "env")?;
    for (name, value) in env {
        validate_env_var_name("env", name)?;
        reject_forbidden_env_var("env", name)?;
        check_bound(value.len(), MAX_ENV_VALUE_BYTES, "env.value")?;
        if value.contains('\0') {
            return Err(WrapCoreError::InvalidEnvValue {
                name: name.clone(),
                reason: String::from("environment variable value must not contain NUL bytes"),
            });
        }
        reject_secret_pattern(name, value)?;
    }
    Ok(())
}

fn validate_path_mutations(field: &str, dirs: &[String]) -> Result<(), WrapCoreError> {
    check_bound(dirs.len(), MAX_PATH_MUTATIONS, field)?;
    for dir in dirs {
        validate_absolute_path(field, dir, true)?;
    }
    Ok(())
}

fn validate_flags(flags: &[FlagNode]) -> Result<(), WrapCoreError> {
    check_bound(flags.len(), MAX_FLAGS, "flags")?;
    let mut ids = BTreeSet::<&str>::new();
    for node in flags {
        validate_safe_token("flags.id", &node.id)?;
        if node.id == USER_ARGS_SENTINEL {
            return Err(invalid_token("flags.id", &node.id, "'user-args' is a reserved sentinel"));
        }
        if !ids.insert(node.id.as_str()) {
            return Err(WrapCoreError::DuplicateFlagId { id: node.id.clone() });
        }
        if node.args.is_empty() {
            return Err(invalid_token("flags.args", &node.id, "flag args must not be empty"));
        }
        check_bound(node.args.len(), MAX_FLAG_ARGS, "flags.args")?;
        for arg in &node.args {
            check_bound(arg.len(), MAX_FLAG_ARG_BYTES, "flags.arg")?;
            if arg.contains('\0') {
                return Err(invalid_token("flags.args", &node.id, "flag argument must not contain NUL bytes"));
            }
        }
        check_bound(node.before.len(), MAX_FLAG_EDGES, "flags.before")?;
        check_bound(node.after.len(), MAX_FLAG_EDGES, "flags.after")?;
    }
    for node in flags {
        for target in node.before.iter().chain(node.after.iter()) {
            let is_known = target == USER_ARGS_SENTINEL || ids.contains(target.as_str());
            if !is_known {
                return Err(WrapCoreError::UnknownFlagEdge {
                    from: node.id.clone(),
                    target: target.clone(),
                });
            }
        }
    }
    Ok(())
}

fn validate_arg_list(field: &str, args: &[String]) -> Result<(), WrapCoreError> {
    let max_total = MAX_FLAGS.saturating_mul(MAX_FLAG_ARGS);
    check_bound(args.len(), max_total, field)?;
    for arg in args {
        check_bound(arg.len(), MAX_FLAG_ARG_BYTES, field)?;
        if arg.contains('\0') {
            return Err(invalid_token(field, arg, "argument must not contain NUL bytes"));
        }
    }
    Ok(())
}

fn validate_config_files(files: &BTreeMap<String, WrapperConfigFile>) -> Result<(), WrapCoreError> {
    check_bound(files.len(), MAX_CONFIG_FILES, "config_files")?;
    let mut keys = Vec::with_capacity(files.len());
    for (path, file) in files {
        validate_relative_config_path(path)?;
        check_bound(file.content.len(), MAX_CONFIG_FILE_BYTES, "config_files.content")?;
        let mode = file.permissions.mode();
        if mode == 0 || mode > MAX_PERMISSION_MODE {
            return Err(WrapCoreError::InvalidPermissions {
                path: path.clone(),
                reason: String::from("permissions must be within 0o001..=0o777"),
            });
        }
        keys.push(path.as_str());
    }
    validate_no_config_overlaps(&keys)
}

fn validate_config_digests(digests: &BTreeMap<String, String>) -> Result<(), WrapCoreError> {
    check_bound(digests.len(), MAX_CONFIG_FILES, "config_files_digests")?;
    let mut keys = Vec::with_capacity(digests.len());
    for (path, digest) in digests {
        validate_relative_config_path(path)?;
        validate_blake3_hex(path, digest)?;
        keys.push(path.as_str());
    }
    validate_no_config_overlaps(&keys)
}

fn validate_no_config_overlaps(sorted_keys: &[&str]) -> Result<(), WrapCoreError> {
    for pair in sorted_keys.windows(2) {
        let first = pair[0];
        let second = pair[1];
        if second.starts_with(first) && second.as_bytes().get(first.len()) == Some(&b'/') {
            return Err(WrapCoreError::ConfigPathOverlap {
                first: first.to_string(),
                second: second.to_string(),
            });
        }
    }
    Ok(())
}

fn validate_argv0(argv0: &str) -> Result<(), WrapCoreError> {
    if argv0.is_empty() {
        return Err(invalid_token("argv0", argv0, "must not be empty"));
    }
    check_bound(argv0.len(), MAX_PATH_BYTES, "argv0")?;
    if argv0.contains('\0') || argv0.chars().any(char::is_control) {
        return Err(invalid_token("argv0", argv0, "must not contain NUL or control characters"));
    }
    Ok(())
}

fn validate_chdir_absolute_path(path: &str) -> Result<(), WrapCoreError> {
    if path == "/" {
        return Ok(());
    }
    validate_absolute_path("chdir", path, false)
}

fn validate_spec_chdir(chdir: &str) -> Result<(), WrapCoreError> {
    if chdir == CONFIG_DIR_PLACEHOLDER {
        return Ok(());
    }
    if let Some(rest) = chdir.strip_prefix(CONFIG_DIR_PLACEHOLDER) {
        let Some(rel) = rest.strip_prefix('/') else {
            return Err(invalid_path("chdir", chdir, "${CONFIG_DIR} must be followed by '/' or end of path"));
        };
        return validate_relative_config_path(rel).map_err(|err| invalid_path("chdir", chdir, &err.to_string()));
    }
    if chdir.contains(CONFIG_DIR_PLACEHOLDER) {
        return Err(invalid_path("chdir", chdir, "${CONFIG_DIR} is only permitted at the start of chdir"));
    }
    validate_chdir_absolute_path(chdir)
}

fn validate_vault_scope(field: &str, scope: &str) -> Result<(), WrapCoreError> {
    if scope == "shared" {
        return Ok(());
    }
    let Some(host) = scope.strip_prefix("machine:") else {
        return Err(invalid_token(field, scope, "must be 'shared' or 'machine:<host>'"));
    };
    if host.is_empty() {
        return Err(invalid_token(field, scope, "machine host must not be empty"));
    }
    check_bound(host.len(), MAX_VAULT_HOST_BYTES, field)?;
    let is_first_ok = host.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !is_first_ok || !is_rest_ok || host.contains("..") {
        return Err(invalid_token(
            field,
            scope,
            "machine host must match ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ without '..'",
        ));
    }
    Ok(())
}

fn validate_vault_unit(field: &str, unit: &str) -> Result<(), WrapCoreError> {
    if unit.is_empty() {
        return Err(invalid_token(field, unit, "must not be empty"));
    }
    check_bound(unit.len(), MAX_TOKEN_BYTES, field)?;
    let is_first_ok = unit.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = unit.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'));
    if !is_first_ok || !is_rest_ok || unit.contains("..") {
        return Err(invalid_token(field, unit, "must match ^[A-Za-z0-9][A-Za-z0-9._@-]{0,127}$ without '..'"));
    }
    Ok(())
}

fn reject_forbidden_env_var(field: &str, name: &str) -> Result<(), WrapCoreError> {
    let is_exact = FORBIDDEN_ENV_VARS.iter().any(|&forbidden| forbidden.eq_ignore_ascii_case(name));
    let is_prefix = FORBIDDEN_ENV_VAR_PREFIXES.iter().any(|&prefix| {
        name.len() >= prefix.len() && name.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    });
    if is_exact || is_prefix {
        return Err(invalid_env(field, name, "forbidden security-sensitive environment variable"));
    }
    Ok(())
}

fn reject_secret_pattern(name: &str, value: &str) -> Result<(), WrapCoreError> {
    for &marker in SECRET_VALUE_MARKERS {
        if value.contains(marker) {
            return Err(WrapCoreError::InvalidEnvValue {
                name: name.to_string(),
                reason: String::from(
                    "environment variable value matches forbidden plaintext secret pattern; use aspen-vault-iroh credentials",
                ),
            });
        }
    }
    Ok(())
}

fn validate_env_default(env_default: &BTreeMap<String, String>) -> Result<(), WrapCoreError> {
    check_bound(env_default.len(), MAX_ENV_ENTRIES, "env_default")?;
    for (name, value) in env_default {
        validate_env_var_name("env_default", name)?;
        reject_forbidden_env_var("env_default", name)?;
        check_bound(value.len(), MAX_ENV_VALUE_BYTES, "env_default.value")?;
        if value.contains('\0') {
            return Err(WrapCoreError::InvalidEnvValue {
                name: name.clone(),
                reason: String::from("environment variable value must not contain NUL bytes"),
            });
        }
        reject_secret_pattern(name, value)?;
    }
    Ok(())
}

fn validate_credentials(
    credentials: &BTreeMap<String, WrapperCredential>,
    env: &BTreeMap<String, String>,
    env_default: &BTreeMap<String, String>,
) -> Result<(), WrapCoreError> {
    check_bound(credentials.len(), MAX_CREDENTIALS, "credentials")?;
    let mut seen_env_vars = BTreeSet::<&str>::new();
    for (name, cred) in credentials {
        validate_safe_token("credentials.name", name)?;
        validate_vault_scope("credentials.scope", &cred.scope)?;
        validate_safe_token("credentials.artifact", &cred.artifact)?;
        validate_safe_token("credentials.file", &cred.file)?;
        validate_vault_unit("credentials.unit", &cred.unit)?;
        validate_env_var_name("credentials.env_var", &cred.env_var)?;
        reject_forbidden_env_var("credentials.env_var", &cred.env_var)?;
        if !seen_env_vars.insert(cred.env_var.as_str()) {
            return Err(WrapCoreError::DuplicateCredentialEnvVar {
                env_var: cred.env_var.clone(),
            });
        }
        if env.contains_key(&cred.env_var) || env_default.contains_key(&cred.env_var) {
            return Err(WrapCoreError::CredentialEnvConflict {
                env_var: cred.env_var.clone(),
            });
        }
    }
    Ok(())
}

pub(crate) fn check_bound(len: usize, limit: u32, field: &str) -> Result<(), WrapCoreError> {
    let is_within = u32::try_from(len).is_ok_and(|n| n <= limit);
    if !is_within {
        return Err(WrapCoreError::BoundExceeded {
            field: field.to_string(),
            limit,
        });
    }
    Ok(())
}

fn invalid_token(field: &str, value: &str, reason: &str) -> WrapCoreError {
    WrapCoreError::InvalidToken {
        field: field.to_string(),
        value: value.to_string(),
        reason: reason.to_string(),
    }
}

fn invalid_path(field: &str, path: &str, reason: &str) -> WrapCoreError {
    WrapCoreError::InvalidPath {
        field: field.to_string(),
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

fn invalid_env(field: &str, name: &str, reason: &str) -> WrapCoreError {
    WrapCoreError::InvalidEnvVar {
        field: field.to_string(),
        name: name.to_string(),
        reason: reason.to_string(),
    }
}
