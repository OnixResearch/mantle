//! Typed `mantle.wrapper.v1` and `mantle.wrapper-sealed.v1` schema definitions.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de;

use crate::error::WrapCoreError;
use crate::validate::validate_wrapper_spec;

pub const WRAPPER_SPEC_SCHEMA: &str = "mantle.wrapper.v1";
pub const WRAPPER_SPEC_VERSION: u32 = 1;
pub const SEALED_WRAPPER_SCHEMA: &str = "mantle.wrapper-sealed.v1";
pub const SEALED_WRAPPER_VERSION: u32 = 1;
pub const USER_ARGS_SENTINEL: &str = "user-args";
pub const CONFIG_DIR_PLACEHOLDER: &str = "${CONFIG_DIR}";
pub const BLAKE3_HEX_LEN: u32 = 64;

pub const MAX_SHEBANG_LINE_BYTES: u32 = 125;
pub const MAX_CONFIG_FILE_BYTES: u32 = 2 * 1024 * 1024;
pub const MAX_TOKEN_BYTES: u32 = 128;
pub const MAX_PATH_BYTES: u32 = 1_024;
pub const MAX_PATH_DEPTH: u32 = 32;
pub const MAX_ENV_ENTRIES: u32 = 512;
pub const MAX_ENV_VALUE_BYTES: u32 = 64 * 1024;
pub const MAX_PATH_MUTATIONS: u32 = 256;
pub const MAX_FLAGS: u32 = 512;
pub const MAX_FLAG_ARGS: u32 = 64;
pub const MAX_FLAG_ARG_BYTES: u32 = 16 * 1024;
pub const MAX_FLAG_EDGES: u32 = 64;
pub const MAX_CONFIG_FILES: u32 = 512;
pub const MAX_CREDENTIALS: u32 = 128;
pub const DEFAULT_CONFIG_FILE_MODE: u32 = 0o444;
pub const MAX_PERMISSION_MODE: u32 = 0o777;

/// Supported secret credential broker providers (zero plaintext secrets).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum CredentialProvider {
    #[serde(rename = "aspen-vault-iroh")]
    AspenVaultIroh,
}

/// Validated POSIX file permission mode (`0o001..=0o777`, no setuid/setgid/sticky bits).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FilePermissions(u32);

impl FilePermissions {
    /// Default permissions for immutable wrapper config files (`0444`).
    pub const READ_ONLY_DEFAULT: Self = Self(DEFAULT_CONFIG_FILE_MODE);
    /// Default executable permissions (`0755`).
    pub const EXECUTABLE_DEFAULT: Self = Self(0o755);

    /// Construct from a raw POSIX mode in `0o001..=0o777`.
    pub fn from_mode(mode: u32) -> Result<Self, WrapCoreError> {
        let is_in_range = mode >= 1 && mode <= MAX_PERMISSION_MODE;
        if !is_in_range {
            return Err(WrapCoreError::InvalidPermissions {
                path: String::from("<permissions>"),
                reason: format!("mode 0o{mode:o} must be within 0o001..=0o777"),
            });
        }
        Ok(Self(mode))
    }

    /// Parse a 3- or 4-digit octal permission string such as `"0444"` or `"644"`.
    pub fn parse_octal(raw: &str) -> Result<Self, WrapCoreError> {
        let len = raw.len();
        let is_valid_len = len == 3 || len == 4;
        let is_octal = raw.bytes().all(|byte| (b'0'..=b'7').contains(&byte));
        if !is_valid_len || !is_octal {
            return Err(WrapCoreError::InvalidPermissions {
                path: String::from("<permissions>"),
                reason: format!("'{raw}' must be a 3- or 4-digit octal string (e.g. '0444')"),
            });
        }
        let parsed = u32::from_str_radix(raw, 8).map_err(|_| WrapCoreError::InvalidPermissions {
            path: String::from("<permissions>"),
            reason: format!("'{raw}' is not a valid octal mode"),
        })?;
        Self::from_mode(parsed)
    }

    /// Return the underlying validated POSIX mode bits (`0o001..=0o777`).
    pub const fn mode(self) -> u32 {
        self.0
    }

    /// Render canonically as a 4-digit octal string such as `"0444"`.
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
                formatter.write_str("an octal permission string like \"0444\" or integer in 1..=511")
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

/// One DAG-ordered CLI flag group node in a `mantle.wrapper.v1` specification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlagNode {
    pub id: String,
    pub args: Vec<String>,
    #[serde(default = "default_empty_strings")]
    pub before: Vec<String>,
    #[serde(default = "default_empty_strings")]
    pub after: Vec<String>,
}

/// One materialized read-only or mode-bounded configuration file bundled with a wrapper.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WrapperConfigFile {
    pub content: String,
    #[serde(default = "default_config_permissions")]
    pub permissions: FilePermissions,
}

/// One runtime credential binding mediated by `aspen-vault-iroh` (zero plaintext secrets).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WrapperCredential {
    pub provider: CredentialProvider,
    pub scope: String,
    pub artifact: String,
    pub file: String,
    pub unit: String,
    pub env_var: String,
}

impl WrapperCredential {
    /// Return the canonical `aspen-vault` secret identifier `<scope>/<artifact>/<file>`.
    pub fn secret_id(&self) -> String {
        format!("{}/{}/{}", self.scope, self.artifact, self.file)
    }
}

/// Top-level `mantle.wrapper.v1` declarative wrapper specification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WrapperSpec {
    pub schema: String,
    pub version: u32,
    pub name: String,
    pub bin_name: String,
    pub executable: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv0: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chdir: Option<String>,
    #[serde(default = "default_false")]
    pub clean_env: bool,
    #[serde(default = "default_empty_strings")]
    pub env_keep: Vec<String>,
    #[serde(default = "default_empty_strings")]
    pub env_unset: Vec<String>,
    #[serde(default = "default_empty_string_map", skip_serializing_if = "BTreeMap::is_empty")]
    pub env_default: BTreeMap<String, String>,
    #[serde(default = "default_empty_string_map")]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_empty_strings")]
    pub path_prepend: Vec<String>,
    #[serde(default = "default_empty_strings")]
    pub path_append: Vec<String>,
    #[serde(default = "default_empty_flags")]
    pub flags: Vec<FlagNode>,
    #[serde(default = "default_empty_config_files")]
    pub config_files: BTreeMap<String, WrapperConfigFile>,
    #[serde(default = "default_empty_credentials")]
    pub credentials: BTreeMap<String, WrapperCredential>,
}

impl WrapperSpec {
    /// Parse a `mantle.wrapper.v1` JSON document and enforce every schema invariant.
    pub fn parse_json(raw: &str) -> Result<Self, WrapCoreError> {
        let spec: Self = serde_json::from_str(raw).map_err(|err| WrapCoreError::InvalidJson {
            reason: alloc::string::ToString::to_string(&err),
        })?;
        spec.validate()?;
        Ok(spec)
    }

    /// Strictly validate every schema, path, env, flag, config file, and credential invariant.
    pub fn validate(&self) -> Result<(), WrapCoreError> {
        validate_wrapper_spec(self)
    }
}

/// Canonical BLAKE3-sealed executable wrapper payload (`mantle.wrapper-sealed.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedWrapper {
    pub schema: String,
    pub version: u32,
    pub digest_blake3: String,
    pub name: String,
    pub bin_name: String,
    pub executable: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv0: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chdir: Option<String>,
    pub config_dir: String,
    pub clean_env: bool,
    pub env_keep: Vec<String>,
    pub env_unset: Vec<String>,
    #[serde(default = "default_empty_string_map", skip_serializing_if = "BTreeMap::is_empty")]
    pub env_default: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub path_prepend: Vec<String>,
    pub path_append: Vec<String>,
    pub prepend_args: Vec<String>,
    pub append_args: Vec<String>,
    pub config_files_digests: BTreeMap<String, String>,
    pub credentials: BTreeMap<String, WrapperCredential>,
}

/// Pure resolution result containing the sealed wrapper, config files to materialize, and flag
/// topological order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResolvedWrapper {
    pub sealed: SealedWrapper,
    pub config_files: BTreeMap<String, WrapperConfigFile>,
    pub flag_order: Vec<String>,
}

const fn default_false() -> bool {
    false
}

const fn default_config_permissions() -> FilePermissions {
    FilePermissions::READ_ONLY_DEFAULT
}

const fn default_empty_strings() -> Vec<String> {
    Vec::new()
}

const fn default_empty_flags() -> Vec<FlagNode> {
    Vec::new()
}

const fn default_empty_string_map() -> BTreeMap<String, String> {
    BTreeMap::new()
}

const fn default_empty_config_files() -> BTreeMap<String, WrapperConfigFile> {
    BTreeMap::new()
}

const fn default_empty_credentials() -> BTreeMap<String, WrapperCredential> {
    BTreeMap::new()
}
