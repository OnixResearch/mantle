//! CLI subcommand `mantle ucan {keygen, mint, verify}` for capability-addressed
//! Ed25519 UCAN tokens (`mantle.ucan.v1`).
//!
//! All cryptographic verification, schema validation, temporal checks, and
//! path-attenuation enforcement delegate to `crunch_rust_cache_core::ucan`.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use clap::Parser;
use clap::Subcommand;
use crunch_rust_cache_core::ucan::UCAN_ED25519_KEY_BYTES;
use crunch_rust_cache_core::ucan::UCAN_SCHEMA_V1;
use crunch_rust_cache_core::ucan::UcanCapability;
use crunch_rust_cache_core::ucan::UcanPayload;
use crunch_rust_cache_core::ucan::decode_ed25519_key_hex;
use crunch_rust_cache_core::ucan::encode_ed25519_key_hex;
use crunch_rust_cache_core::ucan::mint_ucan_token;
use crunch_rust_cache_core::ucan::verify_ucan_token;
use data_encoding::HEXLOWER;
use ed25519_dalek::SigningKey;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::Serialize;
use zeroize::Zeroizing;

use crate::errors::RunError;

const UCAN_KEYGEN_SCHEMA_V1: &str = "mantle.ucan.keygen.v1";
const UCAN_VERIFY_SCHEMA_V1: &str = "mantle.ucan.verify.v1";
const UCAN_SIGNING_KEY_FILENAME: &str = "ucan-signing.key";
const UCAN_VERIFYING_KEY_FILENAME: &str = "ucan-verifying.pub";
const UCAN_MAX_KEY_FILE_BYTES: u64 = 4_096;
const UCAN_NONCE_BYTES: usize = 16;
const UCAN_SIGNING_KEY_MODE: u32 = 0o600;
const UCAN_VERIFYING_KEY_MODE: u32 = 0o644;
const UCAN_DEFAULT_MINT_RESOURCE: &str = "*";
const UCAN_DEFAULT_VERIFY_RESOURCE: &str = "/v1/cas/";

#[derive(Parser, Debug)]
#[command(
    name = "mantle ucan",
    about = "Mint, verify, and manage Ed25519 UCAN capability tokens"
)]
struct UcanCli {
    #[command(subcommand)]
    action: UcanAction,
}

#[derive(Subcommand, Debug)]
enum UcanAction {
    /// Generate a fresh Ed25519 UCAN keypair (`ucan-signing.key` 0600 + `ucan-verifying.pub` 0644).
    Keygen {
        /// Directory where `ucan-signing.key` and `ucan-verifying.pub` will be written.
        #[arg(long = "out-dir")]
        out_dir: PathBuf,

        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Mint a signed, temporally bounded, capability-attenuated Ed25519 UCAN token.
    Mint {
        /// Path to the 64-hex Ed25519 signing key file (`ucan-signing.key`).
        #[arg(long = "signing-key")]
        signing_key: PathBuf,

        /// Intended audience host or service identifier.
        #[arg(long)]
        audience: String,

        /// Granted capability (`cas:put`, `cas:promote`, `root:set`, `receipt:append`). Repeatable.
        #[arg(long = "cap", required = true, value_delimiter = ',')]
        caps: Vec<String>,

        /// Token time-to-live in seconds (must be positive).
        #[arg(long = "ttl-secs")]
        ttl_secs: u64,

        /// Allowed resource path prefix (e.g. `/v1/cas/` or `*`).
        #[arg(long, default_value = UCAN_DEFAULT_MINT_RESOURCE)]
        resource: String,

        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Verify an Ed25519 UCAN token fail-closed against a trusted verifying key, capability, and
    /// resource.
    Verify {
        /// Serialized UCAN token (`<payload_b64url>.<128_hex_sig>`).
        #[arg(long)]
        token: String,

        /// Path to the 64-hex Ed25519 verifying public key file (`ucan-verifying.pub`).
        #[arg(long = "verifying-key")]
        verifying_key: PathBuf,

        /// Required capability (`cas:put`, `cas:promote`, `root:set`, `receipt:append`).
        #[arg(long = "required-cap")]
        required_cap: String,

        /// Requested resource path to test against the token's `resource_prefix`.
        #[arg(long, default_value = UCAN_DEFAULT_VERIFY_RESOURCE)]
        resource: String,

        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Serialize)]
pub(crate) struct UcanKeygenOutput {
    pub(crate) schema: &'static str,
    pub(crate) verifying_key_hex: String,
    pub(crate) signing_key_path: String,
    pub(crate) verifying_key_path: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct UcanMintOutput {
    pub(crate) schema: &'static str,
    pub(crate) token: String,
    pub(crate) issuer_key_hex: String,
    pub(crate) audience: String,
    pub(crate) capabilities: Vec<UcanCapability>,
    pub(crate) resource_prefix: String,
    pub(crate) issued_at_secs: u64,
    pub(crate) expires_at_secs: u64,
    pub(crate) nonce_hex: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct UcanVerifyOutput {
    pub(crate) schema: &'static str,
    pub(crate) valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) issuer_key_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) audience: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) capabilities: Option<Vec<UcanCapability>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resource_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) required_capability: Option<UcanCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) requested_resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) issued_at_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) verified_at_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token_blake3_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

/// Fast-path CLI dispatcher invoked from `cli::main()` for `mantle ucan ...`.
pub(crate) fn try_ucan_cli_main() -> Option<ExitCode> {
    let raw: Vec<String> = std::env::args().collect();
    let (is_global_json, tail) = match raw.as_slice() {
        [_, cmd, rest @ ..] if cmd == "ucan" => (false, rest),
        [_, flag, cmd, rest @ ..] if flag == "--json" && cmd == "ucan" => (true, rest),
        _ => return None,
    };
    Some(run_ucan_cli_args(tail, is_global_json))
}

fn run_ucan_cli_args(tail: &[String], is_global_json: bool) -> ExitCode {
    let argv = std::iter::once("mantle ucan").chain(tail.iter().map(String::as_str));
    let parsed = match UcanCli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            let raw_code = u8::try_from(err.exit_code()).unwrap_or(2);
            return ExitCode::from(raw_code);
        }
    };

    match parsed.action {
        UcanAction::Keygen { out_dir, json } => {
            let is_json = is_global_json || json;
            match execute_ucan_keygen(&out_dir) {
                Ok(output) => emit_keygen_output(&output, is_json),
                Err(err) => emit_cli_error(&err, is_json),
            }
        }
        UcanAction::Mint {
            signing_key,
            audience,
            caps,
            ttl_secs,
            resource,
            json,
        } => {
            let is_json = is_global_json || json;
            match execute_ucan_mint(&signing_key, &audience, &caps, ttl_secs, &resource) {
                Ok(output) => emit_mint_output(&output, is_json),
                Err(err) => emit_cli_error(&err, is_json),
            }
        }
        UcanAction::Verify {
            token,
            verifying_key,
            required_cap,
            resource,
            json,
        } => {
            let is_json = is_global_json || json;
            match execute_ucan_verify(&token, &verifying_key, &required_cap, &resource) {
                Ok(verdict) => emit_verify_output(&verdict, is_json),
                Err(err) => emit_cli_error(&err, is_json),
            }
        }
    }
}

fn now_unix_secs() -> Result<u64, RunError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|err| RunError::Internal(format!("ucan-clock-before-epoch:{err}")))
}

fn read_bounded_key_file(path: &Path, label: &str) -> Result<Zeroizing<String>, RunError> {
    assert!(!label.is_empty());
    let metadata = fs::symlink_metadata(path)
        .map_err(|err| RunError::Build(format!("ucan: stat {label} {}: {err}", path.display())))?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() || metadata.len() > UCAN_MAX_KEY_FILE_BYTES
    {
        return Err(RunError::Build(format!(
            "ucan: {label} {} must be a bounded regular file (<= {UCAN_MAX_KEY_FILE_BYTES} bytes)",
            path.display()
        )));
    }
    let raw = Zeroizing::new(fs::read(path).map_err(|err| RunError::Build(format!("ucan: read {label}: {err}")))?);
    let text = std::str::from_utf8(&raw)
        .map_err(|_| RunError::Build(format!("ucan: {label} {} is not valid UTF-8", path.display())))?;
    let trimmed = Zeroizing::new(text.trim().to_string());
    assert!(trimmed.len() <= usize::try_from(UCAN_MAX_KEY_FILE_BYTES).unwrap_or(usize::MAX));
    Ok(trimmed)
}

fn write_key_file_atomic(path: &Path, contents: &[u8], mode: u32, label: &str) -> Result<(), RunError> {
    assert!(!label.is_empty());
    assert!(!contents.is_empty());
    let parent = path
        .parent()
        .ok_or_else(|| RunError::Build(format!("ucan: missing parent directory for {label}")))?;
    let mut nonce = [0_u8; 8];
    OsRng.fill_bytes(&mut nonce);
    let tmp_name = format!(".{label}.tmp.{}", HEXLOWER.encode(&nonce));
    let tmp_path = parent.join(tmp_name);

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let mut file = options
        .open(&tmp_path)
        .map_err(|err| RunError::Internal(format!("ucan: create {label} temp: {err}")))?;
    if let Err(err) = file.write_all(contents).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!("ucan: write {label}: {err}")));
    }
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(RunError::Internal(format!("ucan: chmod {label}: {err}")));
        }
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!("ucan: publish {label}: {err}")));
    }
    Ok(())
}

/// Generate a fresh Ed25519 UCAN keypair in `out_dir` without ever returning private key material.
pub(crate) fn execute_ucan_keygen(out_dir: &Path) -> Result<UcanKeygenOutput, RunError> {
    if out_dir.as_os_str().is_empty() {
        return Err(RunError::Build("ucan keygen: --out-dir must not be empty".to_string()));
    }
    fs::create_dir_all(out_dir)
        .map_err(|err| RunError::Internal(format!("ucan keygen: create {}: {err}", out_dir.display())))?;

    let mut seed = Zeroizing::new([0_u8; UCAN_ED25519_KEY_BYTES]);
    OsRng.fill_bytes(&mut *seed);
    let signing_key = SigningKey::from_bytes(&seed);
    let verifying_key_bytes = signing_key.verifying_key().to_bytes();
    let verifying_key_hex = encode_ed25519_key_hex(&verifying_key_bytes);
    let signing_key_line = Zeroizing::new(format!("{}\n", encode_ed25519_key_hex(&seed)));
    let verifying_key_line = format!("{verifying_key_hex}\n");

    let signing_key_path = out_dir.join(UCAN_SIGNING_KEY_FILENAME);
    let verifying_key_path = out_dir.join(UCAN_VERIFYING_KEY_FILENAME);

    write_key_file_atomic(&signing_key_path, signing_key_line.as_bytes(), UCAN_SIGNING_KEY_MODE, "ucan-signing-key")?;
    write_key_file_atomic(
        &verifying_key_path,
        verifying_key_line.as_bytes(),
        UCAN_VERIFYING_KEY_MODE,
        "ucan-verifying-key",
    )?;

    assert!(signing_key_path.is_file());
    assert!(verifying_key_path.is_file());
    Ok(UcanKeygenOutput {
        schema: UCAN_KEYGEN_SCHEMA_V1,
        verifying_key_hex,
        signing_key_path: signing_key_path.display().to_string(),
        verifying_key_path: verifying_key_path.display().to_string(),
    })
}

/// Mint a signed Ed25519 UCAN token from a key file on disk.
pub(crate) fn execute_ucan_mint(
    signing_key_path: &Path,
    audience: &str,
    cap_strs: &[String],
    ttl_secs: u64,
    resource_prefix: &str,
) -> Result<UcanMintOutput, RunError> {
    if ttl_secs == 0 {
        return Err(RunError::Build("ucan mint: --ttl-secs must be positive".to_string()));
    }
    let key_hex = read_bounded_key_file(signing_key_path, "signing-key")?;
    let key_bytes = Zeroizing::new(
        decode_ed25519_key_hex(&key_hex)
            .map_err(|err| RunError::Build(format!("ucan mint: invalid signing key: {err}")))?,
    );
    let signing_key = SigningKey::from_bytes(&key_bytes);
    let issuer_key_hex = encode_ed25519_key_hex(&signing_key.verifying_key().to_bytes());

    let mut capabilities = Vec::with_capacity(cap_strs.len());
    for raw_cap in cap_strs {
        let cap =
            UcanCapability::from_str(raw_cap.trim()).map_err(|err| RunError::Build(format!("ucan mint: {err}")))?;
        if !capabilities.contains(&cap) {
            capabilities.push(cap);
        }
    }

    let issued_at_secs = now_unix_secs()?;
    let expires_at_secs = issued_at_secs
        .checked_add(ttl_secs)
        .ok_or_else(|| RunError::Build("ucan mint: --ttl-secs overflow".to_string()))?;

    let mut nonce_bytes = [0_u8; UCAN_NONCE_BYTES];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce_hex = HEXLOWER.encode(&nonce_bytes);

    let payload = UcanPayload {
        schema: UCAN_SCHEMA_V1.to_string(),
        issuer_key_hex: issuer_key_hex.clone(),
        audience: audience.to_string(),
        capabilities: capabilities.clone(),
        resource_prefix: resource_prefix.to_string(),
        issued_at_secs,
        expires_at_secs,
        nonce_hex: nonce_hex.clone(),
    };

    let token = mint_ucan_token(&key_bytes, &payload).map_err(|err| RunError::Build(format!("ucan mint: {err}")))?;
    assert!(!token.is_empty());
    assert!(expires_at_secs > issued_at_secs);
    Ok(UcanMintOutput {
        schema: UCAN_SCHEMA_V1,
        token,
        issuer_key_hex,
        audience: audience.to_string(),
        capabilities,
        resource_prefix: resource_prefix.to_string(),
        issued_at_secs,
        expires_at_secs,
        nonce_hex,
    })
}

/// Verify an Ed25519 UCAN token against a verifying key file on disk.
pub(crate) fn execute_ucan_verify(
    token: &str,
    verifying_key_path: &Path,
    required_cap_str: &str,
    requested_resource: &str,
) -> Result<UcanVerifyOutput, RunError> {
    let key_hex = read_bounded_key_file(verifying_key_path, "verifying-key")?;
    let verifying_key_bytes = decode_ed25519_key_hex(&key_hex)
        .map_err(|err| RunError::Build(format!("ucan verify: invalid verifying key: {err}")))?;
    let required_cap = UcanCapability::from_str(required_cap_str.trim())
        .map_err(|err| RunError::Build(format!("ucan verify: {err}")))?;
    let now_secs = now_unix_secs()?;

    match verify_ucan_token(token, &verifying_key_bytes, required_cap, requested_resource, now_secs) {
        Ok(verified) => {
            assert_eq!(verified.verified_capability(), required_cap);
            assert_eq!(verified.verified_resource(), requested_resource);
            Ok(UcanVerifyOutput {
                schema: UCAN_VERIFY_SCHEMA_V1,
                valid: true,
                issuer_key_hex: Some(verified.issuer_key_hex().to_string()),
                audience: Some(verified.audience().to_string()),
                capabilities: Some(verified.capabilities().to_vec()),
                resource_prefix: Some(verified.resource_prefix().to_string()),
                required_capability: Some(verified.verified_capability()),
                requested_resource: Some(verified.verified_resource().to_string()),
                issued_at_secs: Some(verified.issued_at_secs()),
                expires_at_secs: Some(verified.expires_at_secs()),
                verified_at_secs: Some(verified.verified_at_secs()),
                token_blake3_hex: Some(verified.token_blake3_hex().to_string()),
                error_code: None,
                detail: None,
            })
        }
        Err(err) => Ok(UcanVerifyOutput {
            schema: UCAN_VERIFY_SCHEMA_V1,
            valid: false,
            issuer_key_hex: None,
            audience: None,
            capabilities: None,
            resource_prefix: None,
            required_capability: Some(required_cap),
            requested_resource: Some(requested_resource.to_string()),
            issued_at_secs: None,
            expires_at_secs: None,
            verified_at_secs: Some(now_secs),
            token_blake3_hex: None,
            error_code: Some(err.code().to_string()),
            detail: Some(err.to_string()),
        }),
    }
}

fn emit_keygen_output(output: &UcanKeygenOutput, is_json: bool) -> ExitCode {
    if is_json {
        match serde_json::to_string(output) {
            Ok(line) => println!("{line}"),
            Err(err) => {
                eprintln!("ucan keygen: json encode failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        println!(
            "ucan keygen: verifying_key={} pub={} key={}",
            output.verifying_key_hex, output.verifying_key_path, output.signing_key_path
        );
    }
    ExitCode::from(0)
}

fn emit_mint_output(output: &UcanMintOutput, is_json: bool) -> ExitCode {
    if is_json {
        match serde_json::to_string(output) {
            Ok(line) => println!("{line}"),
            Err(err) => {
                eprintln!("ucan mint: json encode failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        println!("{}", output.token);
    }
    ExitCode::from(0)
}

fn emit_verify_output(output: &UcanVerifyOutput, is_json: bool) -> ExitCode {
    if is_json {
        match serde_json::to_string(output) {
            Ok(line) => println!("{line}"),
            Err(err) => {
                eprintln!("ucan verify: json encode failed: {err}");
                return ExitCode::from(1);
            }
        }
    } else if output.valid {
        println!(
            "VALID ucan: cap={} resource={} audience={}",
            output.required_capability.map_or("unknown", UcanCapability::as_str),
            output.requested_resource.as_deref().unwrap_or(""),
            output.audience.as_deref().unwrap_or("")
        );
    } else {
        eprintln!(
            "INVALID ucan ({}): {}",
            output.error_code.as_deref().unwrap_or("ucan-invalid"),
            output.detail.as_deref().unwrap_or("verification failed")
        );
    }
    if output.valid {
        ExitCode::from(0)
    } else {
        ExitCode::from(1)
    }
}

fn emit_cli_error(error: &RunError, is_json: bool) -> ExitCode {
    if is_json {
        eprintln!("{}", error.format_json());
    } else {
        eprintln!("error: {error}");
    }
    error.exit_code()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keygen_mint_and_verify_cli_roundtrip_and_fail_closed_checks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let key_dir = tmp.path().join("keys");

        let keygen = execute_ucan_keygen(&key_dir).expect("keygen");
        assert_eq!(keygen.schema, UCAN_KEYGEN_SCHEMA_V1);
        assert_eq!(keygen.verifying_key_hex.len(), 64);

        let signing_path = PathBuf::from(&keygen.signing_key_path);
        let verifying_path = PathBuf::from(&keygen.verifying_key_path);
        let signing_hex = fs::read_to_string(&signing_path).expect("read signing key").trim().to_string();
        let verifying_hex = fs::read_to_string(&verifying_path).expect("read verifying key").trim().to_string();
        assert_eq!(signing_hex.len(), 64);
        assert_eq!(verifying_hex, keygen.verifying_key_hex);

        // Private signing key material must NEVER appear in serialized keygen output.
        let keygen_json = serde_json::to_string(&keygen).expect("keygen json");
        assert!(!keygen_json.contains(&signing_hex), "private key leaked in keygen output");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sk_mode = fs::metadata(&signing_path).expect("stat sk").permissions().mode() & 0o777;
            let vk_mode = fs::metadata(&verifying_path).expect("stat vk").permissions().mode() & 0o777;
            assert_eq!(sk_mode, 0o600, "signing key must have 0600 permissions");
            assert_eq!(vk_mode, 0o644, "verifying key must have 0644 permissions");
        }

        // Mint attenuated token scoped to /v1/cas/eval-cache/ for cas:put.
        let minted = execute_ucan_mint(&signing_path, "aspen2", &[String::from("cas:put")], 300, "/v1/cas/eval-cache/")
            .expect("mint token");
        assert_eq!(minted.schema, UCAN_SCHEMA_V1);
        assert_eq!(minted.issuer_key_hex, keygen.verifying_key_hex);

        // Valid verification succeeds.
        let ok_verdict = execute_ucan_verify(
            &minted.token,
            &verifying_path,
            "cas:put",
            "/v1/cas/eval-cache/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json",
        )
        .expect("verify valid");
        assert!(ok_verdict.valid);
        assert_eq!(ok_verdict.error_code, None);

        // Wrong capability fails closed.
        let bad_cap = execute_ucan_verify(
            &minted.token,
            &verifying_path,
            "root:set",
            "/v1/cas/eval-cache/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json",
        )
        .expect("verify wrong cap");
        assert!(!bad_cap.valid);
        assert_eq!(bad_cap.error_code.as_deref(), Some("ucan-missing-capability"));

        // Out-of-scope resource fails closed.
        let bad_scope = execute_ucan_verify(
            &minted.token,
            &verifying_path,
            "cas:put",
            "/v1/cas/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .expect("verify wrong resource");
        assert!(!bad_scope.valid);
        assert_eq!(bad_scope.error_code.as_deref(), Some("ucan-resource-denied"));

        // Zero TTL rejected fail-closed.
        let zero_ttl = execute_ucan_mint(&signing_path, "aspen2", &[String::from("cas:put")], 0, "*");
        assert!(zero_ttl.is_err());
    }
}
