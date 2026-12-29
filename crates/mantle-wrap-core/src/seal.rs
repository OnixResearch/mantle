//! Pure wrapper resolution, BLAKE3 sealing/verification, and deterministic exec env computation.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Serialize;

use crate::dag::resolve_flag_dag;
use crate::error::WrapCoreError;
use crate::schema::CONFIG_DIR_PLACEHOLDER;
use crate::schema::MAX_SHEBANG_LINE_BYTES;
use crate::schema::ResolvedWrapper;
use crate::schema::SEALED_WRAPPER_SCHEMA;
use crate::schema::SEALED_WRAPPER_VERSION;
use crate::schema::SealedWrapper;
use crate::schema::WrapperCredential;
use crate::schema::WrapperSpec;
use crate::validate::validate_absolute_path;
use crate::validate::validate_mantle_bin;
use crate::validate::validate_sealed_wrapper;

const SHEBANG_PREFIX: &str = "#!";
const SHEBANG_SUFFIX: &str = " wrap-exec";

#[derive(Serialize)]
struct CanonicalSealedDigestView<'a> {
    schema: &'a str,
    version: u32,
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
    config_files_digests: &'a BTreeMap<String, String>,
    credentials: &'a BTreeMap<String, WrapperCredential>,
}

/// Compute raw content BLAKE3 lowercase hex digest (matching `b3sum`).
pub fn content_blake3(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Pure resolver: validates `spec` and `config_dir`, topologically sorts `flags`, substitutes
/// literal `${CONFIG_DIR}`, hashes `config_files`, and computes the canonical BLAKE3 seal.
pub fn resolve_wrapper(spec: &WrapperSpec, config_dir: &str) -> Result<ResolvedWrapper, WrapCoreError> {
    spec.validate()?;
    validate_absolute_path("config_dir", config_dir, false)?;

    let flag_resolution = resolve_flag_dag(&spec.flags)?;
    let prepend_args = substitute_arg_list(&flag_resolution.prepend_args, config_dir);
    let append_args = substitute_arg_list(&flag_resolution.append_args, config_dir);

    let mut resolved_env_default = BTreeMap::new();
    for (key, value) in &spec.env_default {
        resolved_env_default.insert(key.clone(), substitute_config_dir(value, config_dir));
    }

    let mut resolved_env = BTreeMap::new();
    for (key, value) in &spec.env {
        resolved_env.insert(key.clone(), substitute_config_dir(value, config_dir));
    }

    let resolved_chdir = spec.chdir.as_deref().map(|dir| substitute_config_dir(dir, config_dir));

    let mut config_files_digests = BTreeMap::new();
    for (rel_path, cfg_file) in &spec.config_files {
        config_files_digests.insert(rel_path.clone(), content_blake3(cfg_file.content.as_bytes()));
    }

    let mut sealed = SealedWrapper {
        schema: SEALED_WRAPPER_SCHEMA.to_string(),
        version: SEALED_WRAPPER_VERSION,
        digest_blake3: String::new(),
        name: spec.name.clone(),
        bin_name: spec.bin_name.clone(),
        executable: spec.executable.clone(),
        argv0: spec.argv0.clone(),
        chdir: resolved_chdir,
        config_dir: config_dir.to_string(),
        clean_env: spec.clean_env,
        env_keep: spec.env_keep.clone(),
        env_unset: spec.env_unset.clone(),
        env_default: resolved_env_default,
        env: resolved_env,
        path_prepend: spec.path_prepend.clone(),
        path_append: spec.path_append.clone(),
        prepend_args,
        append_args,
        config_files_digests,
        credentials: spec.credentials.clone(),
    };
    sealed.digest_blake3 = compute_sealed_digest(&sealed)?;
    validate_sealed_wrapper(&sealed)?;

    Ok(ResolvedWrapper {
        sealed,
        config_files: spec.config_files.clone(),
        flag_order: flag_resolution.flag_order,
    })
}

/// Compute the deterministic BLAKE3 digest over the canonical JSON of `sealed` with
/// `digest_blake3` cleared to `""`.
pub fn compute_sealed_digest(sealed: &SealedWrapper) -> Result<String, WrapCoreError> {
    let view = CanonicalSealedDigestView {
        schema: &sealed.schema,
        version: sealed.version,
        digest_blake3: "",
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
        config_files_digests: &sealed.config_files_digests,
        credentials: &sealed.credentials,
    };
    let canonical_json = serde_json::to_string(&view).map_err(|err| WrapCoreError::SerializationFailed {
        reason: err.to_string(),
    })?;
    Ok(content_blake3(canonical_json.as_bytes()))
}

/// Render a sealed single-file executable wrapper:
/// `#!<mantle_bin> wrap-exec\n<single-line canonical JSON of SealedWrapper>\n`.
///
/// Enforces clean `mantle_bin`, Linux `BINPRM_BUF_SIZE` safety (`shebang.len() <= 125`), and
/// verifies `sealed` integrity before rendering.
pub fn render_sealed_executable(mantle_bin: &str, sealed: &SealedWrapper) -> Result<String, WrapCoreError> {
    validate_mantle_bin(mantle_bin)?;
    validate_sealed_wrapper(sealed)?;
    verify_sealed_digest(sealed)?;

    let shebang = format!("{SHEBANG_PREFIX}{mantle_bin}{SHEBANG_SUFFIX}");
    let shebang_len = u32::try_from(shebang.len()).unwrap_or(u32::MAX);
    if shebang_len > MAX_SHEBANG_LINE_BYTES {
        return Err(WrapCoreError::ShebangTooLong {
            length: shebang_len,
            limit: MAX_SHEBANG_LINE_BYTES,
        });
    }

    let json_line = serde_json::to_string(sealed).map_err(|err| WrapCoreError::SerializationFailed {
        reason: err.to_string(),
    })?;
    if json_line.contains('\n') || json_line.contains('\r') {
        return Err(WrapCoreError::SerializationFailed {
            reason: String::from("sealed JSON payload must serialize to a single line"),
        });
    }
    Ok(format!("{shebang}\n{json_line}\n"))
}

/// Parse a sealed executable file and verify its shebang, schema, invariants, and BLAKE3 digest.
///
/// Fails closed on any payload tampering, digest mismatch, malformed shebang, or trailing data.
pub fn parse_and_verify_sealed_executable(content: &str) -> Result<SealedWrapper, WrapCoreError> {
    let Some((shebang_line, rest)) = content.split_once('\n') else {
        return Err(WrapCoreError::InvalidSealedFormat {
            reason: String::from("missing newline separating shebang and JSON payload"),
        });
    };
    validate_shebang_line(shebang_line)?;

    let payload = rest.strip_suffix('\n').unwrap_or(rest);
    if payload.is_empty() || payload.contains('\n') || payload.contains('\r') {
        return Err(WrapCoreError::InvalidSealedFormat {
            reason: String::from("sealed wrapper payload must be a single non-empty JSON line"),
        });
    }

    let sealed: SealedWrapper = serde_json::from_str(payload).map_err(|err| WrapCoreError::InvalidJson {
        reason: err.to_string(),
    })?;
    validate_sealed_wrapper(&sealed)?;
    verify_sealed_digest(&sealed)?;
    let canonical_line = serde_json::to_string(&sealed).map_err(|err| WrapCoreError::SerializationFailed {
        reason: err.to_string(),
    })?;
    if !constant_time_eq(payload.as_bytes(), canonical_line.as_bytes()) {
        return Err(WrapCoreError::InvalidSealedFormat {
            reason: String::from("sealed wrapper JSON payload must match canonical single-line form"),
        });
    }
    Ok(sealed)
}

/// Compute the final deterministic environment map for `execve` given a `SealedWrapper` and the
/// inherited parent environment.
pub fn compute_exec_env(sealed: &SealedWrapper, inherited: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if sealed.clean_env {
        for keep_key in &sealed.env_keep {
            if let Some(val) = inherited.get(keep_key) {
                env.insert(keep_key.clone(), val.clone());
            }
        }
    } else {
        env.clone_from(inherited);
    }

    for unset_key in &sealed.env_unset {
        env.remove(unset_key);
    }

    for (key, val) in &sealed.env_default {
        env.entry(key.clone()).or_insert_with(|| val.clone());
    }

    for (key, val) in &sealed.env {
        env.insert(key.clone(), val.clone());
    }

    let mutates_path = !sealed.path_prepend.is_empty() || !sealed.path_append.is_empty();
    if mutates_path {
        let mut segments = Vec::new();
        for dir in &sealed.path_prepend {
            segments.push(dir.as_str());
        }
        if let Some(existing) = env.get("PATH")
            && !existing.is_empty()
        {
            segments.push(existing.as_str());
        }
        for dir in &sealed.path_append {
            segments.push(dir.as_str());
        }
        let joined = segments.join(":");
        env.insert(String::from("PATH"), joined);
    }

    env
}

fn validate_shebang_line(line: &str) -> Result<(), WrapCoreError> {
    let len = u32::try_from(line.len()).unwrap_or(u32::MAX);
    if len > MAX_SHEBANG_LINE_BYTES {
        return Err(WrapCoreError::ShebangTooLong {
            length: len,
            limit: MAX_SHEBANG_LINE_BYTES,
        });
    }
    let Some(after_prefix) = line.strip_prefix(SHEBANG_PREFIX) else {
        return Err(WrapCoreError::InvalidSealedFormat {
            reason: String::from("line 1 must start with '#!'"),
        });
    };
    let Some(mantle_bin) = after_prefix.strip_suffix(SHEBANG_SUFFIX) else {
        return Err(WrapCoreError::InvalidSealedFormat {
            reason: String::from("shebang line must end with ' wrap-exec'"),
        });
    };
    validate_mantle_bin(mantle_bin)
}

fn verify_sealed_digest(sealed: &SealedWrapper) -> Result<(), WrapCoreError> {
    let expected = compute_sealed_digest(sealed)?;
    if !constant_time_eq(expected.as_bytes(), sealed.digest_blake3.as_bytes()) {
        return Err(WrapCoreError::DigestMismatch {
            expected,
            actual: sealed.digest_blake3.clone(),
        });
    }
    Ok(())
}

/// Constant-time byte slice equality check for cryptographic digests and canonical payloads.
pub fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (a, b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn substitute_config_dir(input: &str, config_dir: &str) -> String {
    input.replace(CONFIG_DIR_PLACEHOLDER, config_dir)
}

fn substitute_arg_list(args: &[String], config_dir: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        out.push(substitute_config_dir(arg, config_dir));
    }
    out
}
