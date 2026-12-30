//! Typed `mantle.home-manifest.v1` schema, strict validation, and canonical BLAKE3 hashing.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de;

use crate::error::HomeError;

pub const HOME_MANIFEST_SCHEMA: &str = "mantle.home-manifest.v1";
pub const HOME_MANIFEST_VERSION: u32 = 1;
pub const BLAKE3_HEX_LEN: u32 = 64;
pub const SYSTEMD_USER_UNIT_DIR: &str = ".config/systemd/user";
pub const HOME_PROFILE_REL_PATH: &str = ".local/share/mantle-home/profile";

pub const MAX_PACKAGES: u32 = 4_096;
pub const MAX_FILES: u32 = 8_192;
pub const MAX_USER_UNITS: u32 = 512;
pub const MAX_ENABLED_UNIT_TARGETS: u32 = 8;
pub const MAX_CREDENTIALS: u32 = 512;
pub const MAX_RELOAD_HOOKS: u32 = 256;
pub const MAX_HOOK_ARGS: u32 = 64;
pub const MAX_HOOK_ARG_BYTES: u32 = 4_096;
pub const MAX_PATH_BYTES: u32 = 1_024;
pub const MAX_PATH_DEPTH: u32 = 32;
pub const MAX_IDENTIFIER_BYTES: u32 = 128;
pub const MAX_CONTENT_BYTES: u32 = 4 * 1024 * 1024;
pub const MAX_SOURCE_ASSET_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_UNIT_BYTES: u32 = 256 * 1024;

pub const DEFAULT_IMMUTABLE_MODE: u32 = 0o444;
pub const DEFAULT_REACTIVE_MODE: u32 = 0o644;
pub const DEFAULT_SEEDED_MODE: u32 = 0o644;
pub const DEFAULT_UNIT_MODE: u32 = 0o644;
pub const MAX_PERMISSION_MODE: u32 = 0o777;

const MANIFEST_DIGEST_DOMAIN: &[u8] = b"mantle.home-manifest.v1\0";
const POSIX_SHELL_NAMES: &[&str] = &[
    "sh", "bash", "dash", "zsh", "ash", "ksh", "mksh", "pdksh", "csh", "tcsh", "yash", "posh",
];
const MULTICALL_WRAPPER_NAMES: &[&str] = &["busybox", "toybox"];
const ALLOWED_UNIT_SUFFIXES: &[&str] = &[".service", ".path", ".timer", ".socket", ".target"];

/// Ownership tier for a managed file under `$HOME`.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileOwnershipMode {
    Immutable,
    Reactive,
    Seeded,
}

/// Supported secret credential broker providers.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum CredentialProvider {
    #[serde(rename = "aspen-vault-iroh")]
    AspenVaultIroh,
}

/// Validated POSIX file permission mode (`0o001..=0o777`, no setuid/setgid/sticky bits).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FilePermissions(u32);

impl FilePermissions {
    /// Default permissions for immutable regular files (`0444`).
    pub const IMMUTABLE_DEFAULT: Self = Self(DEFAULT_IMMUTABLE_MODE);
    /// Default permissions for executable immutable regular files (`0555`).
    pub const IMMUTABLE_EXEC: Self = Self(0o555);
    /// Default permissions for reactive and seeded regular files (`0644`).
    pub const WRITABLE_DEFAULT: Self = Self(DEFAULT_REACTIVE_MODE);
    /// Default permissions for executable reactive and seeded regular files (`0755`).
    pub const WRITABLE_EXEC: Self = Self(0o755);

    /// Construct from a raw POSIX mode in `0o001..=0o777`.
    pub fn from_mode(mode: u32) -> Result<Self, HomeError> {
        if mode == 0 || mode > MAX_PERMISSION_MODE {
            return Err(HomeError::InvalidPermissions {
                path: String::from("<permissions>"),
                reason: format!("mode 0o{mode:o} must be within 0o001..=0o777"),
            });
        }
        Ok(Self(mode))
    }

    /// Parse a 3- or 4-digit octal permission string such as `"0644"` or `"755"`.
    pub fn parse_octal(raw: &str) -> Result<Self, HomeError> {
        let len = raw.len();
        if !(len == 3 || len == 4) || !raw.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
            return Err(HomeError::InvalidPermissions {
                path: String::from("<permissions>"),
                reason: format!("'{raw}' must be a 3- or 4-digit octal string (e.g. '0644')"),
            });
        }
        let parsed = u32::from_str_radix(raw, 8).map_err(|_| HomeError::InvalidPermissions {
            path: String::from("<permissions>"),
            reason: format!("'{raw}' is not a valid octal mode"),
        })?;
        Self::from_mode(parsed)
    }

    /// Return the underlying validated POSIX mode bits (`0o001..=0o777`).
    pub const fn mode(self) -> u32 {
        self.0
    }

    /// Render canonically as a 4-digit octal string such as `"0644"`.
    pub fn to_octal_string(self) -> String {
        format!("{:04o}", self.0)
    }
}

impl Serialize for FilePermissions {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_octal_string())
    }
}

impl<'de> Deserialize<'de> for FilePermissions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PermissionsVisitor;

        impl de::Visitor<'_> for PermissionsVisitor {
            type Value = FilePermissions;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an octal permission string like \"0644\" or integer in 1..=511")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                FilePermissions::parse_octal(value).map_err(E::custom)
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                let mode = u32::try_from(value).map_err(|_| E::custom("permission mode out of range"))?;
                FilePermissions::from_mode(mode).map_err(E::custom)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                let mode = u32::try_from(value).map_err(|_| E::custom("permission mode must be positive"))?;
                FilePermissions::from_mode(mode).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(PermissionsVisitor)
    }
}

/// Named package entry referencing a store path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedPackage {
    pub name: String,
    pub store_path: String,
}

/// Package entry in `mantle.home-manifest.v1`: either a store path string or `{ name, store_path
/// }`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PackageSpec {
    StorePath(String),
    Named(NamedPackage),
}

impl PackageSpec {
    /// Return the store path string for this package entry.
    pub fn store_path(&self) -> &str {
        match self {
            Self::StorePath(path) => path.as_str(),
            Self::Named(named) => named.store_path.as_str(),
        }
    }

    /// Return the optional logical package name.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::StorePath(_) => None,
            Self::Named(named) => Some(named.name.as_str()),
        }
    }
}

/// Declarative file specification under `$HOME`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeFileSpec {
    pub mode: FileOwnershipMode,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default = "default_none_permissions", skip_serializing_if = "Option::is_none")]
    pub permissions: Option<FilePermissions>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub reload_hook: Option<String>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
}

impl HomeFileSpec {
    /// Effective POSIX permission mode for regular-file materialization.
    pub const fn effective_permissions(&self) -> u32 {
        match self.permissions {
            Some(perms) => perms.mode(),
            None => match self.mode {
                FileOwnershipMode::Immutable => DEFAULT_IMMUTABLE_MODE,
                FileOwnershipMode::Reactive => DEFAULT_REACTIVE_MODE,
                FileOwnershipMode::Seeded => DEFAULT_SEEDED_MODE,
            },
        }
    }
}

/// Declarative credential projection mediated by `aspen-vault-iroh` (zero plaintext secrets).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialSpec {
    pub provider: CredentialProvider,
    pub scope: String,
    pub artifact: String,
    pub file: String,
    pub unit: String,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub runtime_rel_path: Option<String>,
}

impl CredentialSpec {
    /// Canonical `aspen-vault` secret identifier `<scope>/<artifact>/<file>`.
    pub fn secret_id(&self) -> String {
        format!("{}/{}/{}", self.scope, self.artifact, self.file)
    }

    /// Relative destination path under `<runtime_dir>/mantle-home/credentials/`.
    pub fn effective_runtime_rel_path(&self) -> String {
        match &self.runtime_rel_path {
            Some(rel) => rel.clone(),
            None => format!("{}/{}", self.artifact, self.file),
        }
    }
}

/// Top-level `mantle.home-manifest.v1` declarative home manifest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeManifest {
    pub schema: String,
    pub version: u32,
    pub user: String,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub home_dir: Option<String>,
    #[serde(default = "default_empty_packages")]
    pub packages: Vec<PackageSpec>,
    #[serde(default = "default_empty_files")]
    pub files: BTreeMap<String, HomeFileSpec>,
    #[serde(default = "default_empty_units")]
    pub user_units: BTreeMap<String, String>,
    #[serde(default = "default_empty_enabled_units", skip_serializing_if = "BTreeMap::is_empty")]
    pub enabled_user_units: BTreeMap<String, Vec<String>>,
    #[serde(default = "default_empty_credentials")]
    pub credentials: BTreeMap<String, CredentialSpec>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub preflight_workflow: Option<String>,
    #[serde(default = "default_empty_reload_hooks")]
    pub reload_hooks: BTreeMap<String, Vec<String>>,
}

impl HomeManifest {
    /// Parse a `mantle.home-manifest.v1` JSON document and enforce every schema invariant.
    pub fn parse_json(raw: &str) -> Result<Self, HomeError> {
        let manifest: Self = serde_json::from_str(raw).map_err(|err| HomeError::InvalidManifestJson {
            reason: err.to_string(),
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Strictly validate every schema, path, permission, unit, hook, and overlap invariant.
    pub fn validate(&self) -> Result<(), HomeError> {
        if self.schema != HOME_MANIFEST_SCHEMA {
            return Err(HomeError::InvalidSchema {
                expected: HOME_MANIFEST_SCHEMA.to_string(),
                actual: self.schema.clone(),
            });
        }
        if self.version != HOME_MANIFEST_VERSION {
            return Err(HomeError::UnsupportedVersion {
                expected: HOME_MANIFEST_VERSION,
                actual: self.version,
            });
        }
        validate_user(&self.user)?;
        if let Some(home_dir) = &self.home_dir {
            validate_absolute_path("home_dir", home_dir).map_err(|_| HomeError::InvalidHomeDir {
                value: home_dir.clone(),
                reason: String::from("must be a clean absolute path without '..' or control bytes"),
            })?;
        }
        if let Some(preflight) = &self.preflight_workflow {
            validate_preflight_workflow(preflight)?;
        }
        validate_packages(&self.packages)?;
        validate_reload_hooks(&self.reload_hooks)?;
        validate_files(&self.files, &self.reload_hooks)?;
        validate_user_units(&self.user_units)?;
        validate_enabled_user_units(&self.enabled_user_units, &self.user_units)?;
        validate_credentials(&self.credentials)?;
        validate_no_path_overlaps(&self.files, &self.user_units, &self.enabled_user_units, !self.packages.is_empty())?;
        Ok(())
    }

    /// Compute the canonical domain-separated BLAKE3 hex digest of this manifest.
    pub fn canonical_blake3(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(MANIFEST_DIGEST_DOMAIN);
        hash_str(&mut hasher, &self.schema);
        hasher.update(&self.version.to_le_bytes());
        hash_str(&mut hasher, &self.user);
        hash_opt_str(&mut hasher, self.home_dir.as_deref());
        hash_packages(&mut hasher, &self.packages);
        hash_files(&mut hasher, &self.files);
        hash_units(&mut hasher, &self.user_units);
        hash_enabled_user_units(&mut hasher, &self.enabled_user_units);
        hash_credentials(&mut hasher, &self.credentials);
        hash_opt_str(&mut hasher, self.preflight_workflow.as_deref());
        hash_reload_hooks(&mut hasher, &self.reload_hooks);
        hasher.finalize().to_hex().to_string()
    }
}

/// Compute raw content BLAKE3 lowercase hex digest (matching `b3sum`).
pub fn content_blake3(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Return the relative path under `$HOME` where a systemd user unit is materialized.
pub fn unit_relative_path(unit_name: &str) -> String {
    format!("{SYSTEMD_USER_UNIT_DIR}/{unit_name}")
}

/// Return the relative path under `$HOME` where a `.wants` enablement symlink is materialized.
pub fn unit_wants_relative_path(target: &str, unit_name: &str) -> String {
    format!("{SYSTEMD_USER_UNIT_DIR}/{target}.wants/{unit_name}")
}

/// Validate a systemd target name (`^[A-Za-z0-9][A-Za-z0-9._@-]{0,127}\.target$`, no `..`, `/`,
/// `:`).
pub fn validate_systemd_target_name(unit: &str, target: &str) -> Result<(), HomeError> {
    if target.is_empty() || target.contains('\0') || target.chars().any(char::is_control) {
        return Err(HomeError::InvalidSystemdTarget {
            unit: unit.to_string(),
            target: target.to_string(),
            reason: String::from("target name must not be empty or contain control characters"),
        });
    }
    if target.contains('/') || target.contains('\\') || target.contains("..") || target.contains(':') {
        return Err(HomeError::InvalidSystemdTarget {
            unit: unit.to_string(),
            target: target.to_string(),
            reason: String::from("target name must not contain '/', '\\\\', ':', or '..'"),
        });
    }
    let Some(stem) = target.strip_suffix(".target") else {
        return Err(HomeError::InvalidSystemdTarget {
            unit: unit.to_string(),
            target: target.to_string(),
            reason: String::from("target name must end with '.target'"),
        });
    };
    if stem.is_empty() || stem.len() > 128 {
        return Err(HomeError::InvalidSystemdTarget {
            unit: unit.to_string(),
            target: target.to_string(),
            reason: String::from("target name stem must be 1..=128 ASCII characters"),
        });
    }
    let is_first_ok = stem.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'));
    if !is_first_ok || !is_rest_ok || stem.ends_with('.') {
        return Err(HomeError::InvalidSystemdTarget {
            unit: unit.to_string(),
            target: target.to_string(),
            reason: String::from("target name must match ^[A-Za-z0-9][A-Za-z0-9._@-]{0,127}\\.target$ without '..'"),
        });
    }
    Ok(())
}

/// Validate a 64-character lowercase hex BLAKE3 digest.
pub fn validate_blake3_hex(field: &str, hex: &str) -> Result<(), HomeError> {
    let is_valid_len = u32::try_from(hex.len()).is_ok_and(|len| len == BLAKE3_HEX_LEN);
    let is_valid_hex = hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !is_valid_len || !is_valid_hex {
        return Err(HomeError::InvalidBlake3Hex {
            field: field.to_string(),
            value: hex.to_string(),
        });
    }
    Ok(())
}

/// Validate a canonical relative path under `$HOME` (rejects leading `/`, `..`, `.`, NUL, `\\`).
pub fn validate_relative_home_path(field: &str, path: &str) -> Result<(), HomeError> {
    if path.is_empty() {
        return Err(invalid_rel(field, path, "path must not be empty"));
    }
    check_byte_bound(path.len(), MAX_PATH_BYTES, field)?;
    if path.starts_with('/') || path.starts_with('\\') {
        return Err(invalid_rel(field, path, "leading path separator escapes $HOME"));
    }
    if path.ends_with('/') || path.ends_with('\\') {
        return Err(invalid_rel(field, path, "path must refer to a file, not a trailing directory"));
    }
    if path.contains('\0') || path.chars().any(char::is_control) {
        return Err(invalid_rel(field, path, "path must not contain NUL or control characters"));
    }
    if path.contains('\\') {
        return Err(invalid_rel(field, path, "backslash separators are forbidden"));
    }
    let mut depth: u32 = 0;
    for segment in path.split('/') {
        depth = depth.saturating_add(1);
        if depth > MAX_PATH_DEPTH {
            return Err(HomeError::BoundExceeded {
                field: field.to_string(),
                limit: MAX_PATH_DEPTH,
            });
        }
        if segment.is_empty() {
            return Err(invalid_rel(field, path, "empty path segment ('//') is forbidden"));
        }
        if segment == "." || segment == ".." {
            return Err(invalid_rel(field, path, "'.' and '..' traversal segments are forbidden"));
        }
    }
    Ok(())
}

/// Validate a systemd user unit filename (`*.service`, `*.path`, `*.timer`, `*.socket`, or
/// `*.target`).
pub fn validate_unit_name(name: &str) -> Result<(), HomeError> {
    if name.is_empty() {
        return Err(invalid_unit(name, "unit name must not be empty"));
    }
    check_byte_bound(name.len(), MAX_IDENTIFIER_BYTES, "user_units")?;
    if name.contains('\0') || name.chars().any(char::is_control) {
        return Err(invalid_unit(name, "unit name must not contain NUL or control characters"));
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains(':') {
        return Err(invalid_unit(name, "unit name must not contain path separators, ':', or '..'"));
    }
    let matched_suffix = ALLOWED_UNIT_SUFFIXES.iter().copied().find(|suffix| name.ends_with(suffix));
    let Some(suffix) = matched_suffix else {
        return Err(invalid_unit(name, "unit name must end with .service, .path, .timer, .socket, or .target"));
    };
    let Some(stem) = name.strip_suffix(suffix) else {
        return Err(invalid_unit(name, "unit name must end with .service, .path, .timer, .socket, or .target"));
    };
    let is_first_ok = stem.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    if !is_first_ok || stem.ends_with('.') {
        return Err(invalid_unit(
            name,
            "unit name stem must start with an ASCII alphanumeric character and not end with '.'",
        ));
    }
    let is_valid_chars = stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'));
    if !is_valid_chars {
        return Err(invalid_unit(name, "unit name contains disallowed characters"));
    }
    Ok(())
}

/// Returns `true` when `rel_path` is a valid systemd user drop-in directory
/// (`.config/systemd/user/<valid-unit>.d`).
pub fn is_systemd_drop_in_dir(rel_path: &str) -> bool {
    let Some(rest) = rel_path.strip_prefix(SYSTEMD_USER_UNIT_DIR).and_then(|s| s.strip_prefix('/')) else {
        return false;
    };
    if rest.contains('/') {
        return false;
    }
    let Some(unit_name) = rest.strip_suffix(".d") else {
        return false;
    };
    validate_unit_name(unit_name).is_ok()
}

/// Returns `true` when `rel_path` is a valid systemd user unit drop-in file
/// (`.config/systemd/user/<valid-unit>.d/<valid-name>.conf`, no `..`, no `/`, no nested subdirs).
pub fn is_valid_systemd_user_drop_in_path(rel_path: &str) -> bool {
    let Some(rest) = rel_path.strip_prefix(SYSTEMD_USER_UNIT_DIR).and_then(|s| s.strip_prefix('/')) else {
        return false;
    };
    let Some((dir_seg, file_name)) = rest.split_once('/') else {
        return false;
    };
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return false;
    }
    let Some(unit_name) = dir_seg.strip_suffix(".d") else {
        return false;
    };
    if validate_unit_name(unit_name).is_err() {
        return false;
    }
    if check_byte_bound(file_name.len(), MAX_IDENTIFIER_BYTES, "systemd_drop_in").is_err() {
        return false;
    }
    let Some(stem) = file_name.strip_suffix(".conf") else {
        return false;
    };
    let is_first_ok = stem.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    if !is_first_ok || stem.ends_with('.') {
        return false;
    }
    stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate a reload hook argv: non-empty, no empty/NUL/control args, no `sh -c`/`bash -c`.
pub fn validate_reload_hook_argv(hook: &str, argv: &[String]) -> Result<(), HomeError> {
    if argv.is_empty() {
        return Err(invalid_hook(hook, "argv must not be empty"));
    }
    check_count_bound(argv.len(), MAX_HOOK_ARGS, "reload_hooks.argv")?;
    for arg in argv {
        if arg.is_empty() {
            return Err(invalid_hook(hook, "argv must not contain empty arguments"));
        }
        check_byte_bound(arg.len(), MAX_HOOK_ARG_BYTES, "reload_hooks.arg")?;
        if arg.contains('\0') || arg.chars().any(char::is_control) {
            return Err(invalid_hook(hook, "argv must not contain NUL or control characters"));
        }
    }
    reject_posix_shell_eval(hook, argv)
}

fn validate_user(user: &str) -> Result<(), HomeError> {
    if user.is_empty() {
        return Err(HomeError::InvalidUser {
            value: user.to_string(),
            reason: String::from("user must not be empty"),
        });
    }
    check_byte_bound(user.len(), MAX_IDENTIFIER_BYTES, "user")?;
    if user.starts_with('-') || user.starts_with('.') || user.contains("..") {
        return Err(HomeError::InvalidUser {
            value: user.to_string(),
            reason: String::from("user must not start with '-' or '.' or contain '..'"),
        });
    }
    let is_valid = user.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !is_valid {
        return Err(HomeError::InvalidUser {
            value: user.to_string(),
            reason: String::from("user contains disallowed characters"),
        });
    }
    Ok(())
}

pub(crate) fn validate_identifier(field: &str, value: &str) -> Result<(), HomeError> {
    if value.is_empty() {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: value.to_string(),
            reason: String::from("must not be empty"),
        });
    }
    check_byte_bound(value.len(), MAX_IDENTIFIER_BYTES, field)?;
    if value.starts_with('-') || value.contains("..") || value.contains('/') || value.contains('\\') {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: value.to_string(),
            reason: String::from("must not start with '-' or contain path separators or '..'"),
        });
    }
    if value.contains('\0') || value.chars().any(char::is_control) || value.chars().any(char::is_whitespace) {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: value.to_string(),
            reason: String::from("must not contain whitespace, NUL, or control characters"),
        });
    }
    Ok(())
}

fn validate_absolute_path(field: &str, path: &str) -> Result<(), HomeError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(HomeError::InvalidAbsolutePath {
            field: field.to_string(),
            path: path.to_string(),
            reason: String::from("must be an absolute path starting with '/'"),
        });
    }
    check_byte_bound(path.len(), MAX_PATH_BYTES, field)?;
    if path.contains('\0') || path.chars().any(char::is_control) {
        return Err(HomeError::InvalidAbsolutePath {
            field: field.to_string(),
            path: path.to_string(),
            reason: String::from("must not contain NUL or control characters"),
        });
    }
    if path.contains('\\') {
        return Err(HomeError::InvalidAbsolutePath {
            field: field.to_string(),
            path: path.to_string(),
            reason: String::from("backslash separators are forbidden"),
        });
    }
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(HomeError::InvalidAbsolutePath {
            field: field.to_string(),
            path: path.to_string(),
            reason: String::from("root '/' alone is not a valid target path"),
        });
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(HomeError::InvalidAbsolutePath {
                field: field.to_string(),
                path: path.to_string(),
                reason: String::from("empty, '.', and '..' segments are forbidden"),
            });
        }
    }
    Ok(())
}

fn validate_preflight_workflow(path: &str) -> Result<(), HomeError> {
    validate_relative_home_path("preflight_workflow", path).map_err(|err| HomeError::InvalidPreflightWorkflow {
        path: path.to_string(),
        reason: err.to_string(),
    })?;
    if !path.ends_with(".ncl") {
        return Err(HomeError::InvalidPreflightWorkflow {
            path: path.to_string(),
            reason: String::from("preflight_workflow must reference a .ncl Lattice workflow"),
        });
    }
    Ok(())
}

fn validate_packages(packages: &[PackageSpec]) -> Result<(), HomeError> {
    check_count_bound(packages.len(), MAX_PACKAGES, "packages")?;
    let mut seen_names = BTreeSet::<&str>::new();
    for package in packages {
        validate_absolute_path("packages.store_path", package.store_path())?;
        if let Some(name) = package.name() {
            validate_identifier("packages.name", name)?;
            if !seen_names.insert(name) {
                return Err(HomeError::DuplicatePackageName { name: name.to_string() });
            }
        }
    }
    Ok(())
}

fn validate_reload_hooks(hooks: &BTreeMap<String, Vec<String>>) -> Result<(), HomeError> {
    check_count_bound(hooks.len(), MAX_RELOAD_HOOKS, "reload_hooks")?;
    for (name, argv) in hooks {
        validate_identifier("reload_hooks.name", name)?;
        validate_reload_hook_argv(name, argv)?;
    }
    Ok(())
}

fn is_under_systemd_user_drop_in_dir(path: &str) -> bool {
    let Some(rest) = path.strip_prefix(SYSTEMD_USER_UNIT_DIR).and_then(|s| s.strip_prefix('/')) else {
        return false;
    };
    rest.split('/').next().is_some_and(|seg| seg.ends_with(".d"))
}

fn validate_files(
    files: &BTreeMap<String, HomeFileSpec>,
    hooks: &BTreeMap<String, Vec<String>>,
) -> Result<(), HomeError> {
    check_count_bound(files.len(), MAX_FILES, "files")?;
    for (path, spec) in files {
        validate_relative_home_path("files", path)?;
        if is_under_systemd_user_drop_in_dir(path) && !is_valid_systemd_user_drop_in_path(path) {
            return Err(invalid_rel(
                "files",
                path,
                "systemd user drop-in path must match .config/systemd/user/<valid-unit>.d/<valid-name>.conf",
            ));
        }
        validate_file_spec(path, spec, hooks)?;
    }
    Ok(())
}

fn validate_file_spec(path: &str, spec: &HomeFileSpec, hooks: &BTreeMap<String, Vec<String>>) -> Result<(), HomeError> {
    match (&spec.source_path, &spec.content) {
        (None, None) => return Err(HomeError::MissingFileSource { path: path.to_string() }),
        (Some(_), Some(_)) => return Err(HomeError::AmbiguousFileSource { path: path.to_string() }),
        (Some(src), None) => validate_absolute_path("files.source_path", src)?,
        (None, Some(text)) => {
            check_byte_bound(text.len(), MAX_CONTENT_BYTES, "files.content")?;
            if text.contains('\0') {
                return Err(invalid_rel("files.content", path, "inline content must not contain NUL bytes"));
            }
        }
    }
    if let Some(perms) = spec.permissions {
        let mode = perms.mode();
        if mode == 0 || mode > MAX_PERMISSION_MODE {
            return Err(HomeError::InvalidPermissions {
                path: path.to_string(),
                reason: format!("mode 0o{mode:o} out of range 0o001..=0o777"),
            });
        }
    }
    if let Some(expected_hex) = &spec.blake3 {
        validate_blake3_hex(path, expected_hex)?;
        if let Some(text) = &spec.content {
            let actual = content_blake3(text.as_bytes());
            if actual != *expected_hex {
                return Err(HomeError::ContentDigestMismatch {
                    path: path.to_string(),
                    expected: expected_hex.clone(),
                    actual,
                });
            }
        }
    }
    if let Some(hook_name) = &spec.reload_hook {
        if spec.mode != FileOwnershipMode::Reactive {
            return Err(HomeError::ReloadHookRequiresReactive {
                path: path.to_string(),
                hook: hook_name.clone(),
            });
        }
        validate_identifier("files.reload_hook", hook_name)?;
        if !hooks.contains_key(hook_name) {
            return Err(HomeError::UnknownReloadHook {
                path: path.to_string(),
                hook: hook_name.clone(),
            });
        }
    }
    Ok(())
}

fn validate_user_units(units: &BTreeMap<String, String>) -> Result<(), HomeError> {
    check_count_bound(units.len(), MAX_USER_UNITS, "user_units")?;
    for (unit_name, text) in units {
        validate_unit_name(unit_name)?;
        if text.trim().is_empty() {
            return Err(HomeError::InvalidUnitContent {
                name: unit_name.clone(),
                reason: String::from("unit text must not be empty"),
            });
        }
        check_byte_bound(text.len(), MAX_UNIT_BYTES, "user_units.content")?;
        if text.contains('\0') {
            return Err(HomeError::InvalidUnitContent {
                name: unit_name.clone(),
                reason: String::from("unit text must not contain NUL bytes"),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_enabled_user_units<V>(
    enabled: &BTreeMap<String, Vec<String>>,
    declared_units: &BTreeMap<String, V>,
) -> Result<(), HomeError> {
    check_count_bound(enabled.len(), MAX_USER_UNITS, "enabled_user_units")?;
    for (unit_name, targets) in enabled {
        validate_unit_name(unit_name)?;
        if !declared_units.contains_key(unit_name) {
            return Err(HomeError::UnknownEnabledUnit {
                unit: unit_name.clone(),
            });
        }
        if targets.is_empty() {
            return Err(HomeError::InvalidSystemdTarget {
                unit: unit_name.clone(),
                target: String::new(),
                reason: String::from("enabled_user_units target list must not be empty"),
            });
        }
        check_count_bound(targets.len(), MAX_ENABLED_UNIT_TARGETS, "enabled_user_units.targets")?;
        let mut seen = BTreeSet::<&str>::new();
        for target in targets {
            validate_systemd_target_name(unit_name, target)?;
            if !seen.insert(target.as_str()) {
                return Err(HomeError::DuplicateEnabledTarget {
                    unit: unit_name.clone(),
                    target: target.clone(),
                });
            }
        }
    }
    Ok(())
}

const MAX_VAULT_HOST_BYTES: u32 = 64;

fn validate_vault_scope(field: &str, scope: &str) -> Result<(), HomeError> {
    if scope == "shared" {
        return Ok(());
    }
    let Some(host) = scope.strip_prefix("machine:") else {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: scope.to_string(),
            reason: String::from("must be 'shared' or 'machine:<host>'"),
        });
    };
    if host.is_empty() {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: scope.to_string(),
            reason: String::from("machine host must not be empty"),
        });
    }
    check_byte_bound(host.len(), MAX_VAULT_HOST_BYTES, field)?;
    let is_first_ok = host.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !is_first_ok || !is_rest_ok || host.contains("..") {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: scope.to_string(),
            reason: String::from("machine host must match ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ without '..'"),
        });
    }
    Ok(())
}

fn validate_vault_segment(field: &str, value: &str) -> Result<(), HomeError> {
    if value.is_empty() {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: value.to_string(),
            reason: String::from("must not be empty"),
        });
    }
    check_byte_bound(value.len(), MAX_IDENTIFIER_BYTES, field)?;
    let is_first_ok = value.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !is_first_ok || !is_rest_ok || value.contains("..") {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: value.to_string(),
            reason: String::from("must match ^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$ without '..'"),
        });
    }
    Ok(())
}

fn validate_vault_unit(field: &str, unit: &str) -> Result<(), HomeError> {
    if unit.is_empty() {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: unit.to_string(),
            reason: String::from("must not be empty"),
        });
    }
    check_byte_bound(unit.len(), MAX_IDENTIFIER_BYTES, field)?;
    let is_first_ok = unit.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let is_rest_ok = unit.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'));
    if !is_first_ok || !is_rest_ok || unit.contains("..") {
        return Err(HomeError::InvalidIdentifier {
            field: field.to_string(),
            value: unit.to_string(),
            reason: String::from("must match ^[A-Za-z0-9][A-Za-z0-9._@-]{0,127}$ without '..'"),
        });
    }
    Ok(())
}

fn validate_credentials(credentials: &BTreeMap<String, CredentialSpec>) -> Result<(), HomeError> {
    check_count_bound(credentials.len(), MAX_CREDENTIALS, "credentials")?;
    let mut runtime_paths = BTreeSet::<String>::new();
    for (name, cred) in credentials {
        validate_identifier("credentials.name", name)?;
        validate_vault_scope("credentials.scope", &cred.scope)?;
        validate_vault_segment("credentials.artifact", &cred.artifact)?;
        validate_vault_segment("credentials.file", &cred.file)?;
        validate_vault_unit("credentials.unit", &cred.unit)?;
        if let Some(rel) = &cred.runtime_rel_path {
            validate_relative_home_path("credentials.runtime_rel_path", rel)?;
        }
        let eff_rel = cred.effective_runtime_rel_path();
        if !runtime_paths.insert(eff_rel.clone()) {
            return Err(HomeError::DuplicateTargetPath { path: eff_rel });
        }
    }
    check_path_set_overlaps(&runtime_paths)
}

fn validate_no_path_overlaps(
    files: &BTreeMap<String, HomeFileSpec>,
    units: &BTreeMap<String, String>,
    enabled_units: &BTreeMap<String, Vec<String>>,
    has_packages: bool,
) -> Result<(), HomeError> {
    let mut all_paths = BTreeSet::<String>::new();
    for path in files.keys() {
        if !all_paths.insert(path.clone()) {
            return Err(HomeError::DuplicateTargetPath { path: path.clone() });
        }
    }
    for unit_name in units.keys() {
        let rel = unit_relative_path(unit_name);
        if !all_paths.insert(rel.clone()) {
            return Err(HomeError::DuplicateTargetPath { path: rel });
        }
    }
    for (unit_name, targets) in enabled_units {
        for target in targets {
            let rel = unit_wants_relative_path(target, unit_name);
            if !all_paths.insert(rel.clone()) {
                return Err(HomeError::DuplicateTargetPath { path: rel });
            }
        }
    }
    if has_packages && !all_paths.insert(String::from(HOME_PROFILE_REL_PATH)) {
        return Err(HomeError::DuplicateTargetPath {
            path: String::from(HOME_PROFILE_REL_PATH),
        });
    }
    check_path_set_overlaps(&all_paths)
}

fn check_path_set_overlaps(all_paths: &BTreeSet<String>) -> Result<(), HomeError> {
    for path in all_paths {
        for (idx, byte) in path.bytes().enumerate() {
            if byte == b'/' {
                let ancestor = &path[..idx];
                if all_paths.contains(ancestor) {
                    return Err(HomeError::OverlappingPaths {
                        parent: ancestor.to_string(),
                        child: path.clone(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn reject_posix_shell_eval(hook: &str, argv: &[String]) -> Result<(), HomeError> {
    let Some((cmd_index, cmd_base)) = unwrap_command_wrappers(hook, argv)? else {
        return Err(invalid_hook(hook, "env wrapper must name a target executable"));
    };
    if !is_posix_shell_name(cmd_base) {
        return Ok(());
    }
    for arg in argv.iter().skip(cmd_index.saturating_add(1)) {
        if arg == "--" {
            break;
        }
        if is_shell_command_flag(arg) {
            return Err(invalid_hook(
                hook,
                "shell command evaluation (sh -c / bash -c) is forbidden; pass direct argv",
            ));
        }
    }
    Ok(())
}

fn unwrap_command_wrappers<'a>(hook: &str, argv: &'a [String]) -> Result<Option<(usize, &'a str)>, HomeError> {
    let mut idx: usize = 0;
    for _ in 0..argv.len() {
        let Some(raw) = argv.get(idx) else {
            return Ok(None);
        };
        let base = path_basename(raw.as_str());
        if base.eq_ignore_ascii_case("env") {
            idx = advance_past_env_args(hook, argv, idx.saturating_add(1))?;
            continue;
        }
        if is_multicall_wrapper(base) {
            let Some(next_idx) = unwrap_multicall_wrapper(hook, argv, idx)? else {
                return Ok(Some((idx, base)));
            };
            idx = next_idx;
            continue;
        }
        return Ok(Some((idx, base)));
    }
    Ok(None)
}

fn unwrap_multicall_wrapper(hook: &str, argv: &[String], idx: usize) -> Result<Option<usize>, HomeError> {
    let next_idx = idx.saturating_add(1);
    let Some(sub_raw) = argv.get(next_idx) else {
        return Ok(None);
    };
    let sub_base = path_basename(sub_raw.as_str());
    if is_posix_shell_name(sub_base) {
        return Err(invalid_hook(
            hook,
            "busybox/toybox shell subcommand is forbidden in reload_hooks; pass direct argv",
        ));
    }
    if sub_base.eq_ignore_ascii_case("env") || is_multicall_wrapper(sub_base) {
        return Ok(Some(next_idx));
    }
    Ok(None)
}

fn advance_past_env_args(hook: &str, argv: &[String], start_idx: usize) -> Result<usize, HomeError> {
    let mut idx = start_idx;
    for _ in start_idx..argv.len() {
        let Some(arg) = argv.get(idx) else {
            return Ok(idx);
        };
        if arg == "--" {
            return Ok(idx.saturating_add(1));
        }
        if is_env_split_string_flag(arg) {
            reject_env_split_string(hook, argv, idx, arg)?;
        }
        if matches!(arg.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
            let val_idx = idx.saturating_add(1);
            if argv.get(val_idx).is_none() {
                return Err(invalid_hook(hook, "env flag requires an argument"));
            }
            idx = idx.saturating_add(2);
            continue;
        }
        if is_allowed_env_single_flag(arg) {
            idx = idx.saturating_add(1);
            continue;
        }
        if arg.starts_with('-') {
            return Err(invalid_hook(hook, "unsupported env flag in reload_hooks; pass direct argv"));
        }
        if is_env_var_assignment(arg) {
            idx = idx.saturating_add(1);
            continue;
        }
        return Ok(idx);
    }
    Ok(idx)
}

fn is_env_split_string_flag(arg: &str) -> bool {
    matches!(arg, "-S" | "--split-string") || arg.starts_with("-S") || arg.starts_with("--split-string=")
}

fn reject_env_split_string(hook: &str, argv: &[String], idx: usize, arg: &str) -> Result<(), HomeError> {
    if matches!(arg, "-S" | "--split-string") {
        if let Some(next) = argv.get(idx.saturating_add(1)) {
            reject_split_string_shell(hook, next.as_str())?;
        }
    } else if let Some(rest) = arg.strip_prefix("-S").or_else(|| arg.strip_prefix("--split-string=")) {
        reject_split_string_shell(hook, rest)?;
    }
    Err(invalid_hook(hook, "env -S / --split-string is forbidden in reload_hooks"))
}

fn is_allowed_env_single_flag(arg: &str) -> bool {
    matches!(arg, "-i" | "--ignore-environment") || arg.starts_with("--unset=") || arg.starts_with("--chdir=")
}

fn is_env_var_assignment(arg: &str) -> bool {
    match arg.split_once('=') {
        Some((key, _)) => !key.is_empty(),
        None => false,
    }
}

fn is_multicall_wrapper(name: &str) -> bool {
    MULTICALL_WRAPPER_NAMES.iter().any(|wrapper| name.eq_ignore_ascii_case(wrapper))
}

fn reject_split_string_shell(hook: &str, split_payload: &str) -> Result<(), HomeError> {
    let tokens: Vec<&str> = split_payload.split_whitespace().collect();
    if let Some(first) = tokens.first()
        && is_posix_shell_name(path_basename(first))
        && tokens.iter().skip(1).any(|tok| is_shell_command_flag(tok))
    {
        return Err(invalid_hook(hook, "shell command evaluation via env -S (sh -c / bash -c) is forbidden"));
    }
    Ok(())
}

fn is_posix_shell_name(name: &str) -> bool {
    POSIX_SHELL_NAMES.iter().any(|shell| name.eq_ignore_ascii_case(shell))
}

fn is_shell_command_flag(arg: &str) -> bool {
    if arg == "-c" || arg == "--command" || arg.starts_with("--command=") {
        return true;
    }
    if let Some(flags) = arg.strip_prefix('-')
        && !flags.starts_with('-')
        && !flags.is_empty()
        && flags.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return flags.bytes().any(|b| b == b'c');
    }
    false
}

fn path_basename(raw: &str) -> &str {
    match raw.rsplit('/').next() {
        Some(base) => base,
        None => raw,
    }
}

fn check_byte_bound(len: usize, limit: u32, field: &str) -> Result<(), HomeError> {
    let is_within = u32::try_from(len).is_ok_and(|value| value <= limit);
    if !is_within {
        return Err(HomeError::BoundExceeded {
            field: field.to_string(),
            limit,
        });
    }
    Ok(())
}

pub(crate) fn check_count_bound(len: usize, limit: u32, field: &str) -> Result<(), HomeError> {
    let is_within = u32::try_from(len).is_ok_and(|value| value <= limit);
    if !is_within {
        return Err(HomeError::BoundExceeded {
            field: field.to_string(),
            limit,
        });
    }
    Ok(())
}

fn invalid_rel(field: &str, path: &str, reason: &str) -> HomeError {
    HomeError::InvalidRelativePath {
        field: field.to_string(),
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

fn invalid_unit(name: &str, reason: &str) -> HomeError {
    HomeError::InvalidUnitName {
        name: name.to_string(),
        reason: reason.to_string(),
    }
}

fn invalid_hook(hook: &str, reason: &str) -> HomeError {
    HomeError::InvalidReloadHookArgv {
        hook: hook.to_string(),
        reason: reason.to_string(),
    }
}

fn hash_len(hasher: &mut blake3::Hasher, len: usize) {
    if let Ok(len_u64) = u64::try_from(len) {
        hasher.update(&len_u64.to_le_bytes());
    }
}

fn hash_str(hasher: &mut blake3::Hasher, value: &str) {
    hash_len(hasher, value.len());
    hasher.update(value.as_bytes());
}

fn hash_opt_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hash_str(hasher, text);
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn hash_packages(hasher: &mut blake3::Hasher, packages: &[PackageSpec]) {
    hash_len(hasher, packages.len());
    for package in packages {
        match package {
            PackageSpec::StorePath(path) => {
                hasher.update(&[0]);
                hash_str(hasher, path);
            }
            PackageSpec::Named(named) => {
                hasher.update(&[1]);
                hash_str(hasher, &named.name);
                hash_str(hasher, &named.store_path);
            }
        }
    }
}

fn hash_files(hasher: &mut blake3::Hasher, files: &BTreeMap<String, HomeFileSpec>) {
    hash_len(hasher, files.len());
    for (path, spec) in files {
        hash_str(hasher, path);
        let mode_tag: u8 = match spec.mode {
            FileOwnershipMode::Immutable => 1,
            FileOwnershipMode::Reactive => 2,
            FileOwnershipMode::Seeded => 3,
        };
        hasher.update(&[mode_tag]);
        hash_opt_str(hasher, spec.source_path.as_deref());
        hash_opt_str(hasher, spec.content.as_deref());
        match spec.permissions {
            Some(perms) => {
                hasher.update(&[1]);
                hasher.update(&perms.mode().to_le_bytes());
            }
            None => {
                hasher.update(&[0]);
            }
        }
        hash_opt_str(hasher, spec.reload_hook.as_deref());
        hash_opt_str(hasher, spec.blake3.as_deref());
    }
}

fn hash_units(hasher: &mut blake3::Hasher, units: &BTreeMap<String, String>) {
    hash_len(hasher, units.len());
    for (name, text) in units {
        hash_str(hasher, name);
        hash_str(hasher, text);
    }
}

fn hash_enabled_user_units(hasher: &mut blake3::Hasher, enabled: &BTreeMap<String, Vec<String>>) {
    hash_len(hasher, enabled.len());
    for (unit_name, targets) in enabled {
        hash_str(hasher, unit_name);
        hash_len(hasher, targets.len());
        for target in targets {
            hash_str(hasher, target);
        }
    }
}

fn hash_credentials(hasher: &mut blake3::Hasher, credentials: &BTreeMap<String, CredentialSpec>) {
    hash_len(hasher, credentials.len());
    for (name, cred) in credentials {
        hash_str(hasher, name);
        hash_str(hasher, "aspen-vault-iroh");
        hash_str(hasher, &cred.unit);
        hash_str(hasher, &cred.scope);
        hash_str(hasher, &cred.artifact);
        hash_str(hasher, &cred.file);
        hash_opt_str(hasher, cred.runtime_rel_path.as_deref());
    }
}

fn hash_reload_hooks(hasher: &mut blake3::Hasher, hooks: &BTreeMap<String, Vec<String>>) {
    hash_len(hasher, hooks.len());
    for (name, argv) in hooks {
        hash_str(hasher, name);
        hash_len(hasher, argv.len());
        for arg in argv {
            hash_str(hasher, arg);
        }
    }
}

pub(crate) fn default_none_string() -> Option<String> {
    None
}

fn default_none_permissions() -> Option<FilePermissions> {
    None
}

pub(crate) fn default_empty_packages() -> Vec<PackageSpec> {
    Vec::new()
}

fn default_empty_files() -> BTreeMap<String, HomeFileSpec> {
    BTreeMap::new()
}

fn default_empty_units() -> BTreeMap<String, String> {
    BTreeMap::new()
}

pub(crate) fn default_empty_enabled_units() -> BTreeMap<String, Vec<String>> {
    BTreeMap::new()
}

pub(crate) fn default_empty_credentials() -> BTreeMap<String, CredentialSpec> {
    BTreeMap::new()
}

pub(crate) fn default_empty_reload_hooks() -> BTreeMap<String, Vec<String>> {
    BTreeMap::new()
}
