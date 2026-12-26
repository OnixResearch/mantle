//! Nickel 1.18 `lib/capabilities.ncl` and `lib/catalog.ncl` fail-closed bridge.
//!
//! Deserializes typed capability profiles (`CapabilityProfile`) and pre-admitted
//! binary catalog locks (`CatalogLock`) from both direct Nickel `Expr::to_serde()`
//! enum variants and externally-tagged JSON emitted by Nickel 1.18.
//!
//! Every boundary invariant mirrors the Nickel contracts fail-closed so raw
//! JSON or uncontracted Nickel expressions cannot bypass validation before a
//! sandbox spawns.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;

use crunch_store::store_prefix::validate_store_entry_path;
pub use mantle_store_contract::Blake3Hex;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de;
use serde::de::EnumAccess;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::VariantAccess;
use serde::de::Visitor;

use crate::types::Input;

/// Upper bound on concrete hosts admitted in `NetworkCap::FixedOutputOnly`.
pub const MAX_ALLOWED_HOSTS: usize = 64;
/// Upper bound on byte length of a single allowed hostname (RFC 1035).
pub const MAX_HOST_BYTES: usize = 253;
/// Upper bound on device nodes admitted in `SandboxCap::DevicePassthrough`.
pub const MAX_PASSTHROUGH_DEVICES: usize = 32;
/// Upper bound on byte length of a single `/dev/...` device path.
pub const MAX_DEVICE_PATH_BYTES: usize = 256;
/// Upper bound on `VaultSecretCap` entries in a `CapabilityProfile`.
pub const MAX_VAULT_SECRETS: usize = 32;
/// Upper bound on byte length of a `secret_id` coordinate.
pub const MAX_SECRET_ID_BYTES: usize = 128;
/// Upper bound on `/`-separated segments in a `secret_id` coordinate.
pub const MAX_SECRET_ID_SEGMENTS: usize = 8;
/// Upper bound on byte length of one segment in a `secret_id` coordinate.
pub const MAX_SECRET_SEGMENT_BYTES: usize = 64;
/// Upper bound on byte length of a `unit` name in `VaultSecretCap`.
pub const MAX_UNIT_NAME_BYTES: usize = 128;

/// Exact schema version required by `CatalogLock`.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;
/// Upper bound on pre-admitted package entries in one `CatalogLock`.
pub const MAX_CATALOG_PACKAGES: usize = 4096;
/// Upper bound on byte length of a `CatalogLock` package key.
pub const MAX_CATALOG_PACKAGE_NAME_BYTES: usize = 128;
/// Upper bound on byte length of a binary filename passed to `CatalogLock::bin`.
pub const MAX_CATALOG_BIN_NAME_BYTES: usize = 128;
/// Upper bound on byte length of an optional SRI `nar_hash`.
pub const MAX_NAR_HASH_BYTES: usize = 256;
/// Upper bound on output names declared in a single `CatalogEntry`.
pub const MAX_CATALOG_OUTPUTS: usize = 64;
/// Upper bound on byte length of one output name in a `CatalogEntry`.
pub const MAX_CATALOG_OUTPUT_NAME_BYTES: usize = 64;
/// Upper bound on byte length of the optional `<source_name>/` prefix in `source_rev`.
pub const MAX_CATALOG_SOURCE_NAME_BYTES: usize = 64;

/// Fail-closed validation or policy enforcement failure for `CapabilityProfile`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityViolation {
    #[error("capability profile deserialization failed: {0}")]
    Deserialization(String),

    #[error("invalid allowed host '{host}': {reason}")]
    InvalidAllowedHost { host: String, reason: String },

    #[error("invalid allowed_hosts list: {0}")]
    InvalidAllowedHostsList(String),

    #[error("invalid device passthrough path '{path}': {reason}")]
    InvalidDevicePath { path: String, reason: String },

    #[error("invalid device passthrough list: {0}")]
    InvalidDeviceList(String),

    #[error("invalid vault secret_id coordinate '{secret_id}': {reason}")]
    InvalidSecretId { secret_id: String, reason: String },

    #[error("invalid vault secret unit '{unit}': {reason}")]
    InvalidUnitName { unit: String, reason: String },

    #[error("duplicate vault secret_id coordinate '{0}'")]
    DuplicateSecretId(String),

    #[error("vault secret count {count} exceeds maximum of {max}")]
    TooManyVaultSecrets { count: usize, max: usize },

    #[error("hermetic build forbids network capability '{variant}' (expected 'None)")]
    HermeticNetworkForbidden { variant: String },

    #[error("FOD build forbids network capability '{variant}' (expected 'None or 'FixedOutputOnly)")]
    FodNetworkForbidden { variant: String },

    #[error("hermetic build forbids unauthorized device passthrough: {devices:?}")]
    UnauthorizedDevicePassthrough { devices: Vec<String> },

    #[error("hermetic build forbids non-CPU hardware capability '{variant}' (expected 'CpuOnly)")]
    HermeticHardwareForbidden { variant: String },

    #[error("hermetic build forbids vault secret mounts ({count} requested)")]
    HermeticVaultSecretsForbidden { count: usize },
}

/// Fail-closed validation or lookup error for `CatalogLock`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog lock deserialization failed: {0}")]
    Deserialization(String),

    #[error("unsupported catalog schema_version {found}; expected {expected}")]
    UnsupportedSchemaVersion { found: u32, expected: u32 },

    #[error("catalog package count {count} exceeds maximum of {max}")]
    TooManyPackages { count: usize, max: usize },

    #[error("invalid catalog package name '{name}': {reason}")]
    InvalidPackageName { name: String, reason: String },

    #[error("invalid catalog binary name '{binary}': {reason}")]
    InvalidBinaryName { binary: String, reason: String },

    #[error("invalid catalog store_path '{path}': {reason}")]
    InvalidStorePath { path: String, reason: String },

    #[error("invalid catalog blake3 digest '{digest}': expected 64-char lowercase hex")]
    InvalidBlake3 { digest: String },

    #[error(
        "invalid catalog source_rev '{rev}': expected 40-char SHA-1 or 64-char SHA-256 lowercase hex, optionally prefixed with '<source_name>/'"
    )]
    InvalidSourceRev { rev: String },

    #[error("invalid catalog nar_hash '{nar_hash}': {reason}")]
    InvalidNarHash { nar_hash: String, reason: String },

    #[error("invalid catalog output name '{output}': {reason}")]
    InvalidOutputName { output: String, reason: String },

    #[error("invalid catalog outputs list: {0}")]
    InvalidOutputsList(String),

    #[error(
        "cross-arch catalog mismatch for package '{package}': lock targets {lock_system} but entry targets {entry_system}"
    )]
    CrossArchMismatch {
        package: String,
        lock_system: CatalogSystem,
        entry_system: CatalogSystem,
    },

    #[error("package '{package}' not found in pre-admitted catalog for {system}")]
    PackageNotFound { package: String, system: CatalogSystem },
}

/// Typed network capability ADT mirroring `lib/capabilities.ncl`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub enum NetworkCap {
    #[default]
    None,
    FixedOutputOnly {
        allowed_hosts: Vec<String>,
    },
    LoopbackOnly,
}

/// Typed sandbox isolation capability ADT mirroring `lib/capabilities.ncl`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub enum SandboxCap {
    #[default]
    StrictHermetic,
    DevicePassthrough {
        devices: Vec<String>,
    },
}

/// GPU hardware accelerator vendor enum mirroring `lib/capabilities.ncl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum GpuVendor {
    Amd,
    Nvidia,
    AppleMetal,
}

/// Typed hardware capability ADT mirroring `lib/capabilities.ncl`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub enum HardwareCap {
    #[default]
    CpuOnly,
    Gpu {
        vendor: GpuVendor,
    },
    Tpm2,
}

/// Vault secret delivery mode mirroring `lib/capabilities.ncl`.
///
/// Only ephemeral socket delivery (`SocketEphemeral`) is representable;
/// plaintext disk secret mounts are structurally forbidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
pub enum VaultMountMode {
    #[default]
    SocketEphemeral,
}

/// Closed record describing a single ephemeral socket-mounted vault secret.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VaultSecretCap {
    pub secret_id: String,
    pub unit: String,
    pub mount_mode: VaultMountMode,
}

/// Closed record declaring build/runtime capabilities verified before any
/// builder sandbox spawns.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityProfile {
    #[serde(default)]
    pub network: NetworkCap,
    #[serde(default)]
    pub sandbox: SandboxCap,
    #[serde(default)]
    pub hardware: HardwareCap,
    #[serde(default)]
    pub vault_secrets: Vec<VaultSecretCap>,
}

/// Target platform architecture enum matching OnixOS/Mantle `CatalogLock` schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum CatalogSystem {
    X86_64Linux,
    Aarch64Linux,
    Aarch64Darwin,
    X86_64Darwin,
}

impl CatalogSystem {
    const fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::X86_64Linux => ("x86_64-linux", "X86_64Linux"),
            Self::Aarch64Linux => ("aarch64-linux", "Aarch64Linux"),
            Self::Aarch64Darwin => ("aarch64-darwin", "Aarch64Darwin"),
            Self::X86_64Darwin => ("x86_64-darwin", "X86_64Darwin"),
        }
    }

    /// Return the Nix/Mantle platform triple for this architecture.
    pub fn as_triple(self) -> &'static str {
        self.labels().0
    }

    /// Return the canonical Nickel/OnixOS enum tag name.
    pub fn as_tag(self) -> &'static str {
        self.labels().1
    }

    /// Parse either a canonical Nickel enum tag (`X86_64Linux`, `Aarch64Linux`,
    /// `Aarch64Darwin`, `X86_64Darwin`) or standard Nix/JSON target triple
    /// (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`, `x86_64-darwin`).
    pub fn parse_str(value: &str) -> Result<Self, String> {
        parse_catalog_system(value)
    }
}

impl fmt::Display for CatalogSystem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_tag())
    }
}

/// Closed record representing a single pre-admitted binary package entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogEntry {
    pub store_path: String,
    pub blake3: Blake3Hex,
    pub system: CatalogSystem,
    pub source_rev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nar_hash: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_bounded_outputs"
    )]
    pub outputs: Vec<String>,
}

/// Closed record matching OnixOS's `CatalogLock` schema (`schema_version = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogLock {
    pub schema_version: u32,
    pub system: CatalogSystem,
    pub packages: BTreeMap<String, CatalogEntry>,
}

// ---------------------------------------------------------------------------
// Bounded sequence deserializers and strict payload structs
// ---------------------------------------------------------------------------

struct BoundedHosts(Vec<String>);

impl<'de> Deserialize<'de> for BoundedHosts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HostsVisitor;

        impl<'de> Visitor<'de> for HostsVisitor {
            type Value = BoundedHosts;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an array of concrete allowed host strings")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut hosts = Vec::new();
                while let Some(host) = seq.next_element::<String>()? {
                    if hosts.len() >= MAX_ALLOWED_HOSTS {
                        return Err(de::Error::custom(format!(
                            "allowed_hosts count exceeds maximum of {MAX_ALLOWED_HOSTS}"
                        )));
                    }
                    hosts.push(host);
                }
                Ok(BoundedHosts(hosts))
            }
        }

        deserializer.deserialize_seq(HostsVisitor)
    }
}

struct BoundedDevices(Vec<String>);

impl<'de> Deserialize<'de> for BoundedDevices {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DevicesVisitor;

        impl<'de> Visitor<'de> for DevicesVisitor {
            type Value = BoundedDevices;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an array of canonical /dev/... device paths")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut devices = Vec::new();
                while let Some(device) = seq.next_element::<String>()? {
                    if devices.len() >= MAX_PASSTHROUGH_DEVICES {
                        return Err(de::Error::custom(format!(
                            "devices count exceeds maximum of {MAX_PASSTHROUGH_DEVICES}"
                        )));
                    }
                    devices.push(device);
                }
                Ok(BoundedDevices(devices))
            }
        }

        deserializer.deserialize_seq(DevicesVisitor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FixedOutputOnlyPayload {
    allowed_hosts: BoundedHosts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DevicePassthroughPayload {
    devices: BoundedDevices,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GpuPayload {
    vendor: GpuVendor,
}

impl<'de> Deserialize<'de> for NetworkCap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NetworkCapVisitor;

        impl<'de> Visitor<'de> for NetworkCapVisitor {
            type Value = NetworkCap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a NetworkCap variant ('None, 'FixedOutputOnly { allowed_hosts }, 'LoopbackOnly) or externally-tagged JSON",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "None" => Ok(NetworkCap::None),
                    "LoopbackOnly" => Ok(NetworkCap::LoopbackOnly),
                    other => Err(de::Error::custom(format!(
                        "unknown unit NetworkCap variant '{other}'; expected None, LoopbackOnly, or {{ FixedOutputOnly = ... }}"
                    ))),
                }
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant): (String, _) = data.variant()?;
                match tag.as_str() {
                    "None" => {
                        variant.unit_variant()?;
                        Ok(NetworkCap::None)
                    }
                    "LoopbackOnly" => {
                        variant.unit_variant()?;
                        Ok(NetworkCap::LoopbackOnly)
                    }
                    "FixedOutputOnly" => {
                        let payload = variant.newtype_variant::<FixedOutputOnlyPayload>()?;
                        Ok(NetworkCap::FixedOutputOnly {
                            allowed_hosts: payload.allowed_hosts.0,
                        })
                    }
                    other => Err(de::Error::custom(format!(
                        "unknown NetworkCap variant '{other}'; expected None, FixedOutputOnly, or LoopbackOnly"
                    ))),
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let Some(tag) = map.next_key::<String>()? else {
                    return Err(de::Error::custom("empty NetworkCap object; expected FixedOutputOnly"));
                };
                let parsed = match tag.as_str() {
                    "FixedOutputOnly" => {
                        let payload = map.next_value::<FixedOutputOnlyPayload>()?;
                        NetworkCap::FixedOutputOnly {
                            allowed_hosts: payload.allowed_hosts.0,
                        }
                    }
                    other => {
                        return Err(de::Error::custom(format!(
                            "unknown NetworkCap object variant '{other}'; expected FixedOutputOnly"
                        )));
                    }
                };
                if let Some(extra) = map.next_key::<String>()? {
                    return Err(de::Error::custom(format!(
                        "NetworkCap object must contain exactly one variant key, found extra key '{extra}'"
                    )));
                }
                Ok(parsed)
            }
        }

        deserializer.deserialize_any(NetworkCapVisitor)
    }
}

impl<'de> Deserialize<'de> for SandboxCap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SandboxCapVisitor;

        impl<'de> Visitor<'de> for SandboxCapVisitor {
            type Value = SandboxCap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a SandboxCap variant ('StrictHermetic, 'DevicePassthrough { devices }) or externally-tagged JSON",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "StrictHermetic" => Ok(SandboxCap::StrictHermetic),
                    other => Err(de::Error::custom(format!(
                        "unknown unit SandboxCap variant '{other}'; expected StrictHermetic or {{ DevicePassthrough = ... }}"
                    ))),
                }
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant): (String, _) = data.variant()?;
                match tag.as_str() {
                    "StrictHermetic" => {
                        variant.unit_variant()?;
                        Ok(SandboxCap::StrictHermetic)
                    }
                    "DevicePassthrough" => {
                        let payload = variant.newtype_variant::<DevicePassthroughPayload>()?;
                        Ok(SandboxCap::DevicePassthrough {
                            devices: payload.devices.0,
                        })
                    }
                    other => Err(de::Error::custom(format!(
                        "unknown SandboxCap variant '{other}'; expected StrictHermetic or DevicePassthrough"
                    ))),
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let Some(tag) = map.next_key::<String>()? else {
                    return Err(de::Error::custom("empty SandboxCap object; expected DevicePassthrough"));
                };
                let parsed = match tag.as_str() {
                    "DevicePassthrough" => {
                        let payload = map.next_value::<DevicePassthroughPayload>()?;
                        SandboxCap::DevicePassthrough {
                            devices: payload.devices.0,
                        }
                    }
                    other => {
                        return Err(de::Error::custom(format!(
                            "unknown SandboxCap object variant '{other}'; expected DevicePassthrough"
                        )));
                    }
                };
                if let Some(extra) = map.next_key::<String>()? {
                    return Err(de::Error::custom(format!(
                        "SandboxCap object must contain exactly one variant key, found extra key '{extra}'"
                    )));
                }
                Ok(parsed)
            }
        }

        deserializer.deserialize_any(SandboxCapVisitor)
    }
}

impl<'de> Deserialize<'de> for GpuVendor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GpuVendorVisitor;

        impl<'de> Visitor<'de> for GpuVendorVisitor {
            type Value = GpuVendor;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a GpuVendor enum tag ('Amd, 'Nvidia, or 'AppleMetal)")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                parse_gpu_vendor(value).map_err(de::Error::custom)
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant): (String, _) = data.variant()?;
                variant.unit_variant()?;
                parse_gpu_vendor(&tag).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(GpuVendorVisitor)
    }
}

fn parse_gpu_vendor(tag: &str) -> Result<GpuVendor, String> {
    match tag {
        "Amd" => Ok(GpuVendor::Amd),
        "Nvidia" => Ok(GpuVendor::Nvidia),
        "AppleMetal" => Ok(GpuVendor::AppleMetal),
        other => Err(format!("unknown GpuVendor '{other}'; expected Amd, Nvidia, or AppleMetal")),
    }
}

impl<'de> Deserialize<'de> for HardwareCap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HardwareCapVisitor;

        impl<'de> Visitor<'de> for HardwareCapVisitor {
            type Value = HardwareCap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .write_str("a HardwareCap variant ('CpuOnly, 'Gpu { vendor }, 'Tpm2) or externally-tagged JSON")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "CpuOnly" => Ok(HardwareCap::CpuOnly),
                    "Tpm2" => Ok(HardwareCap::Tpm2),
                    other => Err(de::Error::custom(format!(
                        "unknown unit HardwareCap variant '{other}'; expected CpuOnly, Tpm2, or {{ Gpu = ... }}"
                    ))),
                }
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant): (String, _) = data.variant()?;
                match tag.as_str() {
                    "CpuOnly" => {
                        variant.unit_variant()?;
                        Ok(HardwareCap::CpuOnly)
                    }
                    "Tpm2" => {
                        variant.unit_variant()?;
                        Ok(HardwareCap::Tpm2)
                    }
                    "Gpu" => {
                        let payload = variant.newtype_variant::<GpuPayload>()?;
                        Ok(HardwareCap::Gpu { vendor: payload.vendor })
                    }
                    other => Err(de::Error::custom(format!(
                        "unknown HardwareCap variant '{other}'; expected CpuOnly, Gpu, or Tpm2"
                    ))),
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let Some(tag) = map.next_key::<String>()? else {
                    return Err(de::Error::custom("empty HardwareCap object; expected Gpu"));
                };
                let parsed = match tag.as_str() {
                    "Gpu" => {
                        let payload = map.next_value::<GpuPayload>()?;
                        HardwareCap::Gpu { vendor: payload.vendor }
                    }
                    other => {
                        return Err(de::Error::custom(format!(
                            "unknown HardwareCap object variant '{other}'; expected Gpu"
                        )));
                    }
                };
                if let Some(extra) = map.next_key::<String>()? {
                    return Err(de::Error::custom(format!(
                        "HardwareCap object must contain exactly one variant key, found extra key '{extra}'"
                    )));
                }
                Ok(parsed)
            }
        }

        deserializer.deserialize_any(HardwareCapVisitor)
    }
}

impl<'de> Deserialize<'de> for VaultMountMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct VaultMountModeVisitor;

        impl<'de> Visitor<'de> for VaultMountModeVisitor {
            type Value = VaultMountMode;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("VaultMountMode 'SocketEphemeral (plaintext disk mounts are forbidden)")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                parse_vault_mount_mode(value).map_err(de::Error::custom)
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant): (String, _) = data.variant()?;
                variant.unit_variant()?;
                parse_vault_mount_mode(&tag).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(VaultMountModeVisitor)
    }
}

fn parse_vault_mount_mode(tag: &str) -> Result<VaultMountMode, String> {
    match tag {
        "SocketEphemeral" => Ok(VaultMountMode::SocketEphemeral),
        other => Err(format!(
            "forbidden VaultMountMode '{other}'; only SocketEphemeral is permitted (plaintext disk mounts are forbidden)"
        )),
    }
}

impl<'de> Deserialize<'de> for CatalogSystem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CatalogSystemVisitor;

        impl<'de> Visitor<'de> for CatalogSystemVisitor {
            type Value = CatalogSystem;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a CatalogSystem enum tag ('X86_64Linux, 'Aarch64Linux, 'Aarch64Darwin, 'X86_64Darwin) or Nix target triple",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                parse_catalog_system(value).map_err(de::Error::custom)
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant): (String, _) = data.variant()?;
                variant.unit_variant()?;
                parse_catalog_system(&tag).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(CatalogSystemVisitor)
    }
}

fn parse_catalog_system(tag: &str) -> Result<CatalogSystem, String> {
    match tag {
        "X86_64Linux" | "x86_64-linux" => Ok(CatalogSystem::X86_64Linux),
        "Aarch64Linux" | "aarch64-linux" => Ok(CatalogSystem::Aarch64Linux),
        "Aarch64Darwin" | "aarch64-darwin" => Ok(CatalogSystem::Aarch64Darwin),
        "X86_64Darwin" | "x86_64-darwin" => Ok(CatalogSystem::X86_64Darwin),
        other => Err(format!(
            "unknown CatalogSystem '{other}'; expected X86_64Linux/x86_64-linux, Aarch64Linux/aarch64-linux, Aarch64Darwin/aarch64-darwin, or X86_64Darwin/x86_64-darwin"
        )),
    }
}

fn deserialize_bounded_outputs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    struct OutputsVisitor;

    impl<'de> Visitor<'de> for OutputsVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a non-empty array of valid Nix output names")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut outputs = Vec::new();
            while let Some(output) = seq.next_element::<String>()? {
                if outputs.len() >= MAX_CATALOG_OUTPUTS {
                    return Err(de::Error::custom(format!(
                        "catalog outputs count exceeds maximum of {MAX_CATALOG_OUTPUTS}"
                    )));
                }
                outputs.push(output);
            }
            if outputs.is_empty() {
                return Err(de::Error::custom("catalog outputs list must be non-empty when explicitly present"));
            }
            debug_assert!(!outputs.is_empty());
            debug_assert!(outputs.len() <= MAX_CATALOG_OUTPUTS);
            Ok(outputs)
        }
    }

    deserializer.deserialize_seq(OutputsVisitor)
}

// ---------------------------------------------------------------------------
// CapabilityProfile validation & CapabilityPolicy enforcement
// ---------------------------------------------------------------------------

impl CapabilityProfile {
    /// Parse a `CapabilityProfile` from Nickel 1.18 JSON and validate every
    /// field fail-closed before returning.
    pub fn from_json_str(json: &str) -> Result<Self, CapabilityViolation> {
        let profile: Self =
            serde_json::from_str(json).map_err(|err| CapabilityViolation::Deserialization(err.to_string()))?;
        profile.validate()?;
        Ok(profile)
    }

    /// Validate all capability fields against the fail-closed boundary rules
    /// mirroring `lib/capabilities.ncl`.
    pub fn validate(&self) -> Result<(), CapabilityViolation> {
        match &self.network {
            NetworkCap::None | NetworkCap::LoopbackOnly => {}
            NetworkCap::FixedOutputOnly { allowed_hosts } => {
                if allowed_hosts.is_empty() {
                    return Err(CapabilityViolation::InvalidAllowedHostsList(
                        "FixedOutputOnly requires at least one concrete host".to_string(),
                    ));
                }
                if allowed_hosts.len() > MAX_ALLOWED_HOSTS {
                    return Err(CapabilityViolation::InvalidAllowedHostsList(format!(
                        "allowed_hosts count {} exceeds maximum of {MAX_ALLOWED_HOSTS}",
                        allowed_hosts.len()
                    )));
                }
                for host in allowed_hosts {
                    validate_allowed_host(host)?;
                }
            }
        }

        match &self.sandbox {
            SandboxCap::StrictHermetic => {}
            SandboxCap::DevicePassthrough { devices } => {
                if devices.is_empty() {
                    return Err(CapabilityViolation::InvalidDeviceList(
                        "DevicePassthrough requires at least one canonical /dev/... path".to_string(),
                    ));
                }
                if devices.len() > MAX_PASSTHROUGH_DEVICES {
                    return Err(CapabilityViolation::InvalidDeviceList(format!(
                        "devices count {} exceeds maximum of {MAX_PASSTHROUGH_DEVICES}",
                        devices.len()
                    )));
                }
                for path in devices {
                    validate_device_path(path)?;
                }
            }
        }

        if self.vault_secrets.len() > MAX_VAULT_SECRETS {
            return Err(CapabilityViolation::TooManyVaultSecrets {
                count: self.vault_secrets.len(),
                max: MAX_VAULT_SECRETS,
            });
        }

        let mut seen_secret_ids = BTreeSet::new();
        for secret in &self.vault_secrets {
            validate_secret_id(&secret.secret_id)?;
            validate_unit_name(&secret.unit)?;
            debug_assert_eq!(secret.mount_mode, VaultMountMode::SocketEphemeral);
            if !seen_secret_ids.insert(secret.secret_id.as_str()) {
                return Err(CapabilityViolation::DuplicateSecretId(secret.secret_id.clone()));
            }
        }

        Ok(())
    }
}

/// Deterministic capability admission policy enforced BEFORE any sandbox spawns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapabilityPolicy;

impl CapabilityPolicy {
    /// Enforce strict hermetic build invariants on a non-FOD build before any
    /// sandbox spawns.
    ///
    /// First validates all profile fields fail-closed, then deterministically
    /// rejects `'FixedOutputOnly` / `'LoopbackOnly` network, `'DevicePassthrough`
    /// sandbox, non-`'CpuOnly` hardware, and any `vault_secrets` mounts.
    pub fn enforce_hermetic_build(profile: &CapabilityProfile) -> Result<(), CapabilityViolation> {
        profile.validate()?;

        match &profile.network {
            NetworkCap::None => {}
            NetworkCap::FixedOutputOnly { .. } => {
                return Err(CapabilityViolation::HermeticNetworkForbidden {
                    variant: "FixedOutputOnly".to_string(),
                });
            }
            NetworkCap::LoopbackOnly => {
                return Err(CapabilityViolation::HermeticNetworkForbidden {
                    variant: "LoopbackOnly".to_string(),
                });
            }
        }

        match &profile.sandbox {
            SandboxCap::StrictHermetic => {}
            SandboxCap::DevicePassthrough { devices } => {
                return Err(CapabilityViolation::UnauthorizedDevicePassthrough {
                    devices: devices.clone(),
                });
            }
        }

        match &profile.hardware {
            HardwareCap::CpuOnly => {}
            HardwareCap::Gpu { .. } => {
                return Err(CapabilityViolation::HermeticHardwareForbidden {
                    variant: "Gpu".to_string(),
                });
            }
            HardwareCap::Tpm2 => {
                return Err(CapabilityViolation::HermeticHardwareForbidden {
                    variant: "Tpm2".to_string(),
                });
            }
        }

        if !profile.vault_secrets.is_empty() {
            return Err(CapabilityViolation::HermeticVaultSecretsForbidden {
                count: profile.vault_secrets.len(),
            });
        }

        Ok(())
    }

    /// Enforce fixed-output derivation (FOD) build invariants before a fetch
    /// sandbox spawns. Permits `'None` or validated `'FixedOutputOnly` network
    /// while forbidding `'LoopbackOnly`, device passthrough, non-CPU hardware,
    /// and vault secrets.
    pub fn enforce_fod_build(profile: &CapabilityProfile) -> Result<(), CapabilityViolation> {
        profile.validate()?;

        match &profile.network {
            NetworkCap::None | NetworkCap::FixedOutputOnly { .. } => {}
            NetworkCap::LoopbackOnly => {
                return Err(CapabilityViolation::FodNetworkForbidden {
                    variant: "LoopbackOnly".to_string(),
                });
            }
        }

        match &profile.sandbox {
            SandboxCap::StrictHermetic => {}
            SandboxCap::DevicePassthrough { devices } => {
                return Err(CapabilityViolation::UnauthorizedDevicePassthrough {
                    devices: devices.clone(),
                });
            }
        }

        match &profile.hardware {
            HardwareCap::CpuOnly => {}
            HardwareCap::Gpu { .. } => {
                return Err(CapabilityViolation::HermeticHardwareForbidden {
                    variant: "Gpu".to_string(),
                });
            }
            HardwareCap::Tpm2 => {
                return Err(CapabilityViolation::HermeticHardwareForbidden {
                    variant: "Tpm2".to_string(),
                });
            }
        }

        if !profile.vault_secrets.is_empty() {
            return Err(CapabilityViolation::HermeticVaultSecretsForbidden {
                count: profile.vault_secrets.len(),
            });
        }

        Ok(())
    }

    /// Enforce either FOD or non-FOD hermetic policy based on `is_fixed_output`.
    pub fn enforce_for_build(profile: &CapabilityProfile, is_fixed_output: bool) -> Result<(), CapabilityViolation> {
        if is_fixed_output {
            Self::enforce_fod_build(profile)
        } else {
            Self::enforce_hermetic_build(profile)
        }
    }
}

fn validate_allowed_host(host: &str) -> Result<(), CapabilityViolation> {
    let reject = |reason: &str| CapabilityViolation::InvalidAllowedHost {
        host: host.to_string(),
        reason: reason.to_string(),
    };
    if host.is_empty() || host.len() > MAX_HOST_BYTES {
        return Err(reject("host must be non-empty and at most 253 bytes"));
    }
    if host.contains('*') {
        return Err(reject("wildcard '*' hosts are forbidden"));
    }
    if host.contains("..") {
        return Err(reject("empty label or '..' sequence is forbidden"));
    }
    if host
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#'))
    {
        return Err(reject("host must not contain scheme, path, userinfo, query, fragment, or whitespace"));
    }

    let (hostname, port_opt) = match host.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host, None),
    };
    if hostname.is_empty() {
        return Err(reject("hostname before port must be non-empty"));
    }
    if let Some(port_str) = port_opt {
        if port_str.contains(':') || port_str.is_empty() || port_str.starts_with('0') {
            return Err(reject("port must be a canonical decimal integer in 1..=65535"));
        }
        let port: u16 = port_str.parse().map_err(|_| reject("port must be a valid integer in 1..=65535"))?;
        if port == 0 {
            return Err(reject("port must be in 1..=65535"));
        }
    }

    for label in hostname.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(reject("each DNS label must be 1..=63 bytes"));
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return Err(reject("each DNS label must start and end with an ASCII alphanumeric character"));
        }
        if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
            return Err(reject("DNS labels may only contain ASCII alphanumeric characters and '-'"));
        }
    }

    Ok(())
}

fn validate_device_path(path: &str) -> Result<(), CapabilityViolation> {
    let reject = |reason: &str| CapabilityViolation::InvalidDevicePath {
        path: path.to_string(),
        reason: reason.to_string(),
    };
    if path.len() <= "/dev/".len() || path.len() > MAX_DEVICE_PATH_BYTES {
        return Err(reject("device path must start with '/dev/' and be at most 256 bytes"));
    }
    let Some(tail) = path.strip_prefix("/dev/") else {
        return Err(reject("device path must be rooted under '/dev/'"));
    };
    if path.contains("..") {
        return Err(reject("path traversal '..' is forbidden in device paths"));
    }
    if path.contains("//") || path.contains('\\') || path.contains('*') {
        return Err(reject("empty segments, backslashes, and wildcards are forbidden in device paths"));
    }
    if path.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err(reject("whitespace and control characters are forbidden in device paths"));
    }
    for segment in tail.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(reject("device path segments must be canonical and non-empty"));
        }
        if !segment.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')) {
            return Err(reject("device path segment contains forbidden characters"));
        }
    }
    Ok(())
}

fn validate_secret_id(secret_id: &str) -> Result<(), CapabilityViolation> {
    let reject = |reason: &str| CapabilityViolation::InvalidSecretId {
        secret_id: secret_id.to_string(),
        reason: reason.to_string(),
    };
    if secret_id.len() < 3 || secret_id.len() > MAX_SECRET_ID_BYTES {
        return Err(reject("secret_id must be 3..=128 bytes"));
    }
    if secret_id.contains("..") || secret_id.contains('*') || secret_id.contains('\\') {
        return Err(reject("secret_id must not contain '..', '*', or '\\'"));
    }
    let segments: Vec<&str> = secret_id.split('/').collect();
    if segments.len() < 2 || segments.len() > MAX_SECRET_ID_SEGMENTS {
        return Err(reject("secret_id must be a hierarchical '<namespace>/<name>' coordinate with 2..=8 segments"));
    }
    for seg in segments {
        if seg.is_empty() || seg.len() > MAX_SECRET_SEGMENT_BYTES {
            return Err(reject("each secret_id segment must be 1..=64 bytes"));
        }
        let bytes = seg.as_bytes();
        if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
            return Err(reject("each secret_id segment must start with lowercase ASCII alphanumeric"));
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(reject("secret_id segments may only contain [a-z0-9._-]"));
        }
    }
    Ok(())
}

fn validate_unit_name(unit: &str) -> Result<(), CapabilityViolation> {
    let reject = |reason: &str| CapabilityViolation::InvalidUnitName {
        unit: unit.to_string(),
        reason: reason.to_string(),
    };
    if unit.is_empty() || unit.len() > MAX_UNIT_NAME_BYTES {
        return Err(reject("unit name must be 1..=128 bytes"));
    }
    if unit.contains("..") || unit.contains('/') || unit.contains('\\') || unit.contains('*') {
        return Err(reject("unit name must not contain '..', '/', '\\', or '*'"));
    }
    let bytes = unit.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(reject("unit name must start with an ASCII alphanumeric character"));
    }
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b':' | b'-')) {
        return Err(reject("unit name contains forbidden characters"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// CatalogLock & CatalogEntry fail-closed validation and zero-nixpkgs helpers
// ---------------------------------------------------------------------------

impl CatalogEntry {
    /// Validate a single pre-admitted binary catalog entry fail-closed.
    pub fn validate(&self) -> Result<(), CatalogError> {
        validate_catalog_store_path(&self.store_path)?;
        validate_blake3_hex(&self.blake3)?;
        validate_source_rev(&self.source_rev)?;
        if let Some(nar_hash) = &self.nar_hash {
            validate_sri_nar_hash(nar_hash)?;
        }
        if !self.outputs.is_empty() {
            validate_catalog_outputs(&self.outputs)?;
        }
        Ok(())
    }
}

impl CatalogLock {
    /// Parse a `CatalogLock` from Nickel 1.18 JSON and validate every entry
    /// (including schema version, store paths, digests, and cross-arch parity).
    pub fn from_json_str(json: &str) -> Result<Self, CatalogError> {
        let lock: Self = serde_json::from_str(json).map_err(|err| CatalogError::Deserialization(err.to_string()))?;
        lock.validate()?;
        Ok(lock)
    }

    /// Validate all catalog invariants fail-closed.
    pub fn validate(&self) -> Result<(), CatalogError> {
        if self.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(CatalogError::UnsupportedSchemaVersion {
                found: self.schema_version,
                expected: CATALOG_SCHEMA_VERSION,
            });
        }
        if self.packages.len() > MAX_CATALOG_PACKAGES {
            return Err(CatalogError::TooManyPackages {
                count: self.packages.len(),
                max: MAX_CATALOG_PACKAGES,
            });
        }
        for (name, entry) in &self.packages {
            validate_package_name(name)?;
            entry.validate()?;
            if entry.system != self.system {
                return Err(CatalogError::CrossArchMismatch {
                    package: name.clone(),
                    lock_system: self.system,
                    entry_system: entry.system,
                });
            }
        }
        Ok(())
    }

    /// Look up a pre-admitted package entry after validating package name,
    /// entry invariants, and cross-arch consistency.
    pub fn resolve(&self, package: &str) -> Result<&CatalogEntry, CatalogError> {
        if self.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(CatalogError::UnsupportedSchemaVersion {
                found: self.schema_version,
                expected: CATALOG_SCHEMA_VERSION,
            });
        }
        validate_package_name(package)?;
        let Some(entry) = self.packages.get(package) else {
            return Err(CatalogError::PackageNotFound {
                package: package.to_string(),
                system: self.system,
            });
        };
        entry.validate()?;
        if entry.system != self.system {
            return Err(CatalogError::CrossArchMismatch {
                package: package.to_string(),
                lock_system: self.system,
                entry_system: entry.system,
            });
        }
        Ok(entry)
    }

    /// Resolve `<store_path>/bin/<binary>` for a pre-admitted package without
    /// evaluating `nixpkgs`.
    pub fn bin(&self, package: &str, binary: &str) -> Result<String, CatalogError> {
        validate_bin_name(binary)?;
        let entry = self.resolve(package)?;
        Ok(format!("{}/bin/{binary}", entry.store_path))
    }

    /// Return all pre-admitted `/mantle/store/...` or `/nix/store/...` roots in
    /// deterministic package key order after validating the entire catalog lock.
    pub fn store_roots(&self) -> Result<Vec<String>, CatalogError> {
        self.validate()?;
        Ok(self.packages.values().map(|entry| entry.store_path.clone()).collect())
    }

    /// Convert a pre-admitted catalog package into a Mantle [`Input::Source`]
    /// mirroring `catalog.to_drv_input` (`'StorePath <store_path>`).
    pub fn to_drv_input(&self, package: &str) -> Result<Input, CatalogError> {
        let entry = self.resolve(package)?;
        Ok(Input::Source(entry.store_path.clone()))
    }
}

fn validate_catalog_store_path(path: &str) -> Result<(), CatalogError> {
    validate_store_entry_path(path).map_err(|err| CatalogError::InvalidStorePath {
        path: path.to_string(),
        reason: err.to_string(),
    })?;
    Ok(())
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_blake3_hex(digest: &str) -> Result<(), CatalogError> {
    if digest.len() == 64 && is_lower_hex(digest) {
        Ok(())
    } else {
        Err(CatalogError::InvalidBlake3 {
            digest: digest.to_string(),
        })
    }
}

fn is_commit_digest_hex(digest: &str) -> bool {
    (digest.len() == 40 || digest.len() == 64) && is_lower_hex(digest)
}

fn is_valid_source_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_CATALOG_SOURCE_NAME_BYTES {
        return false;
    }
    if name == "." || name == ".." || name.contains("..") {
        return false;
    }
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    let all_safe = bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    debug_assert!(!name.contains('/'));
    all_safe
}

fn validate_source_rev(rev: &str) -> Result<(), CatalogError> {
    if is_commit_digest_hex(rev) {
        debug_assert!(rev.len() == 40 || rev.len() == 64);
        debug_assert!(!rev.contains('/'));
        return Ok(());
    }
    if let Some((source_name, digest)) = rev.split_once('/')
        && is_valid_source_name(source_name)
        && is_commit_digest_hex(digest)
    {
        debug_assert!(!source_name.is_empty());
        debug_assert!(digest.len() == 40 || digest.len() == 64);
        return Ok(());
    }
    Err(CatalogError::InvalidSourceRev { rev: rev.to_string() })
}

fn validate_catalog_outputs(outputs: &[String]) -> Result<(), CatalogError> {
    if outputs.len() > MAX_CATALOG_OUTPUTS {
        return Err(CatalogError::InvalidOutputsList(format!(
            "outputs count {} exceeds maximum of {MAX_CATALOG_OUTPUTS}",
            outputs.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for output in outputs {
        validate_catalog_output_name(output)?;
        if !seen.insert(output.as_str()) {
            return Err(CatalogError::InvalidOutputsList(format!("duplicate output name '{output}'")));
        }
    }
    debug_assert_eq!(seen.len(), outputs.len());
    debug_assert!(outputs.len() <= MAX_CATALOG_OUTPUTS);
    Ok(())
}

fn validate_catalog_output_name(output: &str) -> Result<(), CatalogError> {
    let reject = |reason: &str| CatalogError::InvalidOutputName {
        output: output.to_string(),
        reason: reason.to_string(),
    };
    if output.is_empty() || output.len() > MAX_CATALOG_OUTPUT_NAME_BYTES {
        return Err(reject("output name must be 1..=64 bytes"));
    }
    if output.contains("..") || output.contains('/') || output.contains('\\') {
        return Err(reject("output name must not contain '..', '/', or '\\'"));
    }
    let bytes = output.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return Err(reject("output name must start with an ASCII letter"));
    }
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(reject("output name may only contain ASCII alphanumeric characters and '.', '_', '-'"));
    }
    debug_assert!(!output.is_empty());
    debug_assert!(!output.contains('/'));
    Ok(())
}

fn validate_sri_nar_hash(nar_hash: &str) -> Result<(), CatalogError> {
    if nar_hash.is_empty() || nar_hash.len() > MAX_NAR_HASH_BYTES {
        return Err(CatalogError::InvalidNarHash {
            nar_hash: nar_hash.to_string(),
            reason: format!("nar_hash must be non-empty and at most {MAX_NAR_HASH_BYTES} bytes"),
        });
    }
    let parsed = NixHash::from_sri(nar_hash).map_err(|err| CatalogError::InvalidNarHash {
        nar_hash: nar_hash.to_string(),
        reason: err.to_string(),
    })?;
    match parsed.algo() {
        HashAlgo::Sha256 | HashAlgo::Sha512 | HashAlgo::Blake3 => Ok(()),
        other => Err(CatalogError::InvalidNarHash {
            nar_hash: nar_hash.to_string(),
            reason: format!("unsupported NAR hash algorithm '{other}'; expected sha256, sha512, or blake3"),
        }),
    }
}

fn validate_package_name(name: &str) -> Result<(), CatalogError> {
    let reject = |reason: &str| CatalogError::InvalidPackageName {
        name: name.to_string(),
        reason: reason.to_string(),
    };
    if name.is_empty() || name.len() > MAX_CATALOG_PACKAGE_NAME_BYTES {
        return Err(reject("package name must be 1..=128 bytes"));
    }
    if name.contains("..") {
        return Err(reject("package name must not contain '..'"));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(reject("package name must start with an ASCII alphanumeric character"));
    }
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')) {
        return Err(reject("package name contains forbidden characters"));
    }
    Ok(())
}

fn validate_bin_name(binary: &str) -> Result<(), CatalogError> {
    let reject = |reason: &str| CatalogError::InvalidBinaryName {
        binary: binary.to_string(),
        reason: reason.to_string(),
    };
    if binary.is_empty() || binary.len() > MAX_CATALOG_BIN_NAME_BYTES {
        return Err(reject("binary name must be 1..=128 bytes"));
    }
    if binary == "." || binary == ".." || binary.contains('/') || binary.contains('\\') {
        return Err(reject("binary name must be a single safe filename without '/' or '..'"));
    }
    if !binary.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-')) {
        return Err(reject("binary name contains forbidden characters"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_BLAKE3: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_SHA1_REV: &str = "0123456789abcdef0123456789abcdef01234567";
    const SAMPLE_SHA256_REV: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const SAMPLE_SHA256_SRI: &str = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";
    const SAMPLE_BLAKE3_SRI: &str = "blake3-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";
    const SAMPLE_BASH_STORE_PATH: &str = "/nix/store/00000000000000000000000000000000-bash-5.2";
    const SAMPLE_COREUTILS_STORE_PATH: &str = "/nix/store/11111111111111111111111111111111-coreutils-9.5";

    #[test]
    fn capability_profile_defaults_and_json_roundtrip_all_variants() {
        let default_profile = CapabilityProfile::from_json_str("{}").expect("empty object uses hermetic defaults");
        assert_eq!(default_profile, CapabilityProfile::default());
        assert_eq!(default_profile.network, NetworkCap::None);
        assert_eq!(default_profile.sandbox, SandboxCap::StrictHermetic);
        assert_eq!(default_profile.hardware, HardwareCap::CpuOnly);
        assert!(default_profile.vault_secrets.is_empty());
        CapabilityPolicy::enforce_hermetic_build(&default_profile).expect("default profile is strictly hermetic");

        let fod_json = r#"{
            "network": { "FixedOutputOnly": { "allowed_hosts": ["cache.nixos.org", "registry.example.com:443"] } },
            "sandbox": "StrictHermetic",
            "hardware": "CpuOnly",
            "vault_secrets": []
        }"#;
        let fod = CapabilityProfile::from_json_str(fod_json).expect("valid FOD profile");
        assert_eq!(fod.network, NetworkCap::FixedOutputOnly {
            allowed_hosts: vec!["cache.nixos.org".to_string(), "registry.example.com:443".to_string(),],
        });
        assert_eq!(CapabilityProfile::from_json_str(&serde_json::to_string(&fod).unwrap()).unwrap(), fod);

        let runtime_json = r#"{
            "network": "LoopbackOnly",
            "sandbox": { "DevicePassthrough": { "devices": ["/dev/dri/renderD128", "/dev/kfd"] } },
            "hardware": { "Gpu": { "vendor": "Amd" } },
            "vault_secrets": [
                {
                    "secret_id": "prod/signing-key",
                    "unit": "mantle-builder.service",
                    "mount_mode": "SocketEphemeral"
                }
            ]
        }"#;
        let runtime = CapabilityProfile::from_json_str(runtime_json).expect("valid runtime profile");
        assert_eq!(runtime.network, NetworkCap::LoopbackOnly);
        assert_eq!(runtime.sandbox, SandboxCap::DevicePassthrough {
            devices: vec!["/dev/dri/renderD128".to_string(), "/dev/kfd".to_string()],
        });
        assert_eq!(runtime.hardware, HardwareCap::Gpu { vendor: GpuVendor::Amd });
        assert_eq!(runtime.vault_secrets.len(), 1);
        assert_eq!(CapabilityProfile::from_json_str(&serde_json::to_string(&runtime).unwrap()).unwrap(), runtime);

        let tpm_json = r#"{ "hardware": "Tpm2" }"#;
        let tpm = CapabilityProfile::from_json_str(tpm_json).expect("valid Tpm2 hardware profile");
        assert_eq!(tpm.hardware, HardwareCap::Tpm2);

        for (vendor_str, expected) in [
            ("Amd", GpuVendor::Amd),
            ("Nvidia", GpuVendor::Nvidia),
            ("AppleMetal", GpuVendor::AppleMetal),
        ] {
            let gpu = CapabilityProfile::from_json_str(&format!(
                r#"{{ "hardware": {{ "Gpu": {{ "vendor": "{vendor_str}" }} }} }}"#
            ))
            .expect("valid GPU vendor");
            assert_eq!(gpu.hardware, HardwareCap::Gpu { vendor: expected });
        }
    }

    #[test]
    fn capability_profile_rejects_unknown_fields_and_non_ephemeral_secrets() {
        let err = CapabilityProfile::from_json_str(r#"{ "unknown_field": true }"#).unwrap_err();
        assert!(matches!(err, CapabilityViolation::Deserialization(_)), "{err}");

        let err = CapabilityProfile::from_json_str(
            r#"{ "network": { "FixedOutputOnly": { "allowed_hosts": ["example.com"], "extra": 1 } } }"#,
        )
        .unwrap_err();
        assert!(matches!(err, CapabilityViolation::Deserialization(_)), "{err}");

        let err = CapabilityProfile::from_json_str(
            r#"{ "sandbox": { "DevicePassthrough": { "devices": ["/dev/kfd"], "extra": 1 } } }"#,
        )
        .unwrap_err();
        assert!(matches!(err, CapabilityViolation::Deserialization(_)), "{err}");

        let err = CapabilityProfile::from_json_str(r#"{ "hardware": { "Gpu": { "vendor": "Intel" } } }"#).unwrap_err();
        assert!(matches!(err, CapabilityViolation::Deserialization(_)), "{err}");

        for bad_mode in ["PlaintextDisk", "Disk", "File", "EnvVar", "Tmpfs"] {
            let err = CapabilityProfile::from_json_str(&format!(
                r#"{{ "vault_secrets": [{{ "secret_id": "prod/key", "unit": "builder.service", "mount_mode": "{bad_mode}" }}] }}"#
            ))
            .unwrap_err();
            assert!(
                matches!(err, CapabilityViolation::Deserialization(ref msg) if msg.contains("plaintext disk mounts are forbidden")),
                "expected forbidden mount mode for {bad_mode}, got: {err}"
            );
        }

        // Unknown field on VaultSecretCap is rejected.
        let err = CapabilityProfile::from_json_str(
            r#"{ "vault_secrets": [{ "secret_id": "prod/key", "unit": "builder.service", "mount_mode": "SocketEphemeral", "disk_path": "/tmp/leak" }] }"#,
        )
        .unwrap_err();
        assert!(matches!(err, CapabilityViolation::Deserialization(_)), "{err}");

        // Multi-key externally-tagged enum objects are rejected.
        let err = CapabilityProfile::from_json_str(
            r#"{ "network": { "FixedOutputOnly": { "allowed_hosts": ["example.com"] }, "Extra": {} } }"#,
        )
        .unwrap_err();
        assert!(matches!(err, CapabilityViolation::Deserialization(_)), "{err}");
    }

    #[test]
    fn capability_profile_rejects_wildcard_hosts_traversal_devices_and_bad_secret_ids() {
        for bad_host in [
            "*",
            "*.example.com",
            "foo*bar.example.com",
            "https://example.com",
            "example.com/path",
            "user@example.com",
            "example.com:0",
            "example.com:080",
            "example.com:70000",
            "-bad.example.com",
            "bad..example.com",
            "",
        ] {
            let err = CapabilityProfile::from_json_str(&format!(
                r#"{{ "network": {{ "FixedOutputOnly": {{ "allowed_hosts": ["{bad_host}"] }} }} }}"#
            ))
            .unwrap_err();
            assert!(
                matches!(err, CapabilityViolation::InvalidAllowedHost { .. }),
                "expected InvalidAllowedHost for '{bad_host}', got: {err}"
            );
        }

        let err = CapabilityProfile::from_json_str(r#"{ "network": { "FixedOutputOnly": { "allowed_hosts": [] } } }"#)
            .unwrap_err();
        assert!(matches!(err, CapabilityViolation::InvalidAllowedHostsList(_)), "{err}");

        for bad_dev in [
            "/dev/../etc/shadow",
            "/dev/dri/..",
            "/dev/./kfd",
            "/dev//kfd",
            "/dev/*",
            "/dev/",
            "/etc/passwd",
            "dev/kfd",
            "/dev/kfd with space",
        ] {
            let err = CapabilityProfile::from_json_str(&format!(
                r#"{{ "sandbox": {{ "DevicePassthrough": {{ "devices": ["{bad_dev}"] }} }} }}"#
            ))
            .unwrap_err();
            assert!(
                matches!(err, CapabilityViolation::InvalidDevicePath { .. }),
                "expected InvalidDevicePath for '{bad_dev}', got: {err}"
            );
        }

        let err = CapabilityProfile::from_json_str(r#"{ "sandbox": { "DevicePassthrough": { "devices": [] } } }"#)
            .unwrap_err();
        assert!(matches!(err, CapabilityViolation::InvalidDeviceList(_)), "{err}");

        for bad_secret in [
            "bare",
            "/leading/slash",
            "prod//key",
            "prod/../root",
            "prod/*",
            "PROD/key",
            "a/b/c/d/e/f/g/h/i",
        ] {
            let err = CapabilityProfile::from_json_str(&format!(
                r#"{{ "vault_secrets": [{{ "secret_id": "{bad_secret}", "unit": "builder.service", "mount_mode": "SocketEphemeral" }}] }}"#
            ))
            .unwrap_err();
            assert!(
                matches!(err, CapabilityViolation::InvalidSecretId { .. }),
                "expected InvalidSecretId for '{bad_secret}', got: {err}"
            );
        }

        // Duplicate secret_id is rejected.
        let err = CapabilityProfile::from_json_str(
            r#"{ "vault_secrets": [
                { "secret_id": "prod/key", "unit": "u1.service", "mount_mode": "SocketEphemeral" },
                { "secret_id": "prod/key", "unit": "u2.service", "mount_mode": "SocketEphemeral" }
            ] }"#,
        )
        .unwrap_err();
        assert!(matches!(err, CapabilityViolation::DuplicateSecretId(_)), "{err}");

        // Invalid unit name is rejected.
        let err = CapabilityProfile::from_json_str(
            r#"{ "vault_secrets": [{ "secret_id": "prod/key", "unit": "../evil", "mount_mode": "SocketEphemeral" }] }"#,
        )
        .unwrap_err();
        assert!(matches!(err, CapabilityViolation::InvalidUnitName { .. }), "{err}");
    }

    #[test]
    fn capability_policy_enforces_hermetic_and_fod_builds_deterministically() {
        let hermetic = CapabilityProfile::default();
        CapabilityPolicy::enforce_hermetic_build(&hermetic).expect("strict hermetic passes");
        CapabilityPolicy::enforce_fod_build(&hermetic).expect("offline FOD passes");
        CapabilityPolicy::enforce_for_build(&hermetic, false).expect("non-FOD passes");
        CapabilityPolicy::enforce_for_build(&hermetic, true).expect("FOD passes");

        // Non-FOD build requesting FixedOutputOnly network MUST be rejected.
        let fod_net = CapabilityProfile {
            network: NetworkCap::FixedOutputOnly {
                allowed_hosts: vec!["cache.nixos.org".to_string()],
            },
            ..CapabilityProfile::default()
        };
        assert_eq!(
            CapabilityPolicy::enforce_hermetic_build(&fod_net).unwrap_err(),
            CapabilityViolation::HermeticNetworkForbidden {
                variant: "FixedOutputOnly".to_string()
            }
        );
        // Same profile is permitted for an explicit FOD build.
        CapabilityPolicy::enforce_fod_build(&fod_net).expect("FOD permits concrete allowlist");

        // Non-FOD and FOD both reject LoopbackOnly.
        let loopback = CapabilityProfile {
            network: NetworkCap::LoopbackOnly,
            ..CapabilityProfile::default()
        };
        assert_eq!(
            CapabilityPolicy::enforce_hermetic_build(&loopback).unwrap_err(),
            CapabilityViolation::HermeticNetworkForbidden {
                variant: "LoopbackOnly".to_string()
            }
        );
        assert_eq!(
            CapabilityPolicy::enforce_fod_build(&loopback).unwrap_err(),
            CapabilityViolation::FodNetworkForbidden {
                variant: "LoopbackOnly".to_string()
            }
        );

        // Unauthorized device passthrough is rejected before any sandbox spawns.
        let dev_pass = CapabilityProfile {
            sandbox: SandboxCap::DevicePassthrough {
                devices: vec!["/dev/dri/renderD128".to_string()],
            },
            ..CapabilityProfile::default()
        };
        assert_eq!(
            CapabilityPolicy::enforce_hermetic_build(&dev_pass).unwrap_err(),
            CapabilityViolation::UnauthorizedDevicePassthrough {
                devices: vec!["/dev/dri/renderD128".to_string()]
            }
        );
        assert!(matches!(
            CapabilityPolicy::enforce_fod_build(&dev_pass).unwrap_err(),
            CapabilityViolation::UnauthorizedDevicePassthrough { .. }
        ));

        // GPU, TPM2, and vault secrets are rejected for hermetic builds.
        let gpu = CapabilityProfile {
            hardware: HardwareCap::Gpu {
                vendor: GpuVendor::Nvidia,
            },
            ..CapabilityProfile::default()
        };
        assert_eq!(
            CapabilityPolicy::enforce_hermetic_build(&gpu).unwrap_err(),
            CapabilityViolation::HermeticHardwareForbidden {
                variant: "Gpu".to_string()
            }
        );

        let tpm = CapabilityProfile {
            hardware: HardwareCap::Tpm2,
            ..CapabilityProfile::default()
        };
        assert_eq!(
            CapabilityPolicy::enforce_hermetic_build(&tpm).unwrap_err(),
            CapabilityViolation::HermeticHardwareForbidden {
                variant: "Tpm2".to_string()
            }
        );

        let with_secret = CapabilityProfile {
            vault_secrets: vec![VaultSecretCap {
                secret_id: "ci/signing-key".to_string(),
                unit: "mantle-builder.service".to_string(),
                mount_mode: VaultMountMode::SocketEphemeral,
            }],
            ..CapabilityProfile::default()
        };
        assert_eq!(
            CapabilityPolicy::enforce_hermetic_build(&with_secret).unwrap_err(),
            CapabilityViolation::HermeticVaultSecretsForbidden { count: 1 }
        );

        // Policy also runs profile validation first (rejects wildcard host even on FOD).
        let wildcard_fod = CapabilityProfile {
            network: NetworkCap::FixedOutputOnly {
                allowed_hosts: vec!["*.nixos.org".to_string()],
            },
            ..CapabilityProfile::default()
        };
        assert!(matches!(
            CapabilityPolicy::enforce_fod_build(&wildcard_fod).unwrap_err(),
            CapabilityViolation::InvalidAllowedHost { .. }
        ));
    }

    #[test]
    fn catalog_lock_roundtrip_and_zero_nixpkgs_helpers() {
        let json = format!(
            r#"{{
                "schema_version": 1,
                "system": "X86_64Linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "X86_64Linux",
                        "source_rev": "{SAMPLE_SHA1_REV}",
                        "nar_hash": "{SAMPLE_SHA256_SRI}"
                    }},
                    "coreutils": {{
                        "store_path": "{SAMPLE_COREUTILS_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "X86_64Linux",
                        "source_rev": "{SAMPLE_SHA256_REV}",
                        "nar_hash": "{SAMPLE_BLAKE3_SRI}"
                    }}
                }}
            }}"#
        );

        let lock = CatalogLock::from_json_str(&json).expect("valid x86_64 catalog lock");
        assert_eq!(lock.schema_version, 1);
        assert_eq!(lock.system, CatalogSystem::X86_64Linux);
        assert_eq!(lock.system.as_triple(), "x86_64-linux");
        assert_eq!(CatalogSystem::Aarch64Linux.as_triple(), "aarch64-linux");

        let bash = lock.resolve("bash").expect("bash resolves");
        assert_eq!(bash.store_path, SAMPLE_BASH_STORE_PATH);
        assert_eq!(lock.bin("bash", "bash").unwrap(), format!("{SAMPLE_BASH_STORE_PATH}/bin/bash"));
        assert_eq!(lock.bin("coreutils", "cp").unwrap(), format!("{SAMPLE_COREUTILS_STORE_PATH}/bin/cp"));
        assert_eq!(lock.store_roots().unwrap(), vec![
            SAMPLE_BASH_STORE_PATH.to_string(),
            SAMPLE_COREUTILS_STORE_PATH.to_string(),
        ]);

        match lock.to_drv_input("bash").unwrap() {
            Input::Source(path) => assert_eq!(path, SAMPLE_BASH_STORE_PATH),
            other => panic!("expected Input::Source, got {other:?}"),
        }

        // Round-trip serialization preserves exact CatalogLock and omits empty `outputs`.
        let serialized = serde_json::to_string(&lock).unwrap();
        assert!(!serialized.contains("\"outputs\""), "empty outputs must be omitted for backwards compatibility");
        let roundtripped = CatalogLock::from_json_str(&serialized).unwrap();
        assert_eq!(roundtripped, lock);
    }

    #[test]
    fn catalog_lock_parses_nickel_export_onixos_json_shape_and_all_systems() {
        // Real OnixOS `nickel export` JSON shape with Nix target triple, `outputs`, and prefixed
        // `source_rev`.
        let onixos_json = format!(
            r#"{{
                "schema_version": 1,
                "system": "x86_64-linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "x86_64-linux",
                        "source_rev": "nixpkgs/{SAMPLE_SHA1_REV}",
                        "nar_hash": "{SAMPLE_SHA256_SRI}",
                        "outputs": ["out"]
                    }},
                    "coreutils": {{
                        "store_path": "{SAMPLE_COREUTILS_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "X86_64Linux",
                        "source_rev": "onix-core/{SAMPLE_SHA256_REV}",
                        "nar_hash": "{SAMPLE_BLAKE3_SRI}",
                        "outputs": ["out", "bin", "dev_doc", "lib-1.0"]
                    }}
                }}
            }}"#
        );

        let lock = CatalogLock::from_json_str(&onixos_json).expect("OnixOS nickel export JSON must parse cleanly");
        assert_eq!(lock.schema_version, 1);
        assert_eq!(lock.system, CatalogSystem::X86_64Linux);
        let bash = lock.resolve("bash").expect("bash resolves");
        assert_eq!(bash.system, CatalogSystem::X86_64Linux);
        assert_eq!(bash.source_rev, format!("nixpkgs/{SAMPLE_SHA1_REV}"));
        assert_eq!(bash.outputs, vec!["out".to_string()]);

        let coreutils = lock.resolve("coreutils").expect("coreutils resolves");
        assert_eq!(coreutils.source_rev, format!("onix-core/{SAMPLE_SHA256_REV}"));
        assert_eq!(coreutils.outputs, vec![
            "out".to_string(),
            "bin".to_string(),
            "dev_doc".to_string(),
            "lib-1.0".to_string(),
        ]);

        // Round-trip preserves outputs and parses back cleanly.
        let serialized = serde_json::to_string(&lock).unwrap();
        assert!(serialized.contains("\"outputs\""));
        let roundtripped = CatalogLock::from_json_str(&serialized).unwrap();
        assert_eq!(roundtripped, lock);

        // Verify all 4 target systems in both Nickel enum tag and Nix triple forms,
        // plus multiple valid prefixed provenance source names.
        for (tag, triple, expected, source_prefix) in [
            ("X86_64Linux", "x86_64-linux", CatalogSystem::X86_64Linux, "nixpkgs"),
            ("Aarch64Linux", "aarch64-linux", CatalogSystem::Aarch64Linux, "aspen"),
            ("Aarch64Darwin", "aarch64-darwin", CatalogSystem::Aarch64Darwin, "mantle"),
            ("X86_64Darwin", "x86_64-darwin", CatalogSystem::X86_64Darwin, "herdr-iroh.v1_0"),
        ] {
            assert_eq!(expected.as_tag(), tag);
            assert_eq!(expected.as_triple(), triple);
            assert_eq!(CatalogSystem::parse_str(tag).unwrap(), expected);
            assert_eq!(CatalogSystem::parse_str(triple).unwrap(), expected);

            let lock_json = format!(
                r#"{{
                    "schema_version": 1,
                    "system": "{triple}",
                    "packages": {{
                        "bash": {{
                            "store_path": "{SAMPLE_BASH_STORE_PATH}",
                            "blake3": "{SAMPLE_BLAKE3}",
                            "system": "{tag}",
                            "source_rev": "{source_prefix}/{SAMPLE_SHA1_REV}",
                            "outputs": ["out"]
                        }}
                    }}
                }}"#
            );
            let parsed = CatalogLock::from_json_str(&lock_json).expect("valid system/prefix catalog");
            assert_eq!(parsed.system, expected);
            assert_eq!(parsed.resolve("bash").unwrap().system, expected);
        }
    }

    #[test]
    fn catalog_lock_rejects_malformed_outputs_prefixed_source_rev_and_unknown_systems_fail_closed() {
        // Explicit empty outputs array is rejected fail-closed.
        let empty_outputs = format!(
            r#"{{
                "schema_version": 1,
                "system": "x86_64-linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "x86_64-linux",
                        "source_rev": "nixpkgs/{SAMPLE_SHA1_REV}",
                        "outputs": []
                    }}
                }}
            }}"#
        );
        assert!(matches!(CatalogLock::from_json_str(&empty_outputs).unwrap_err(), CatalogError::Deserialization(_)));

        // Invalid output names (empty, traversal, slash, leading digit, whitespace).
        for bad_output in [
            "",
            "../escape",
            ".",
            "..",
            "out/bin",
            "out\\bin",
            "0out",
            "-out",
            "out bin",
            "a..b",
        ] {
            let bad_out_json = format!(
                r#"{{
                    "schema_version": 1,
                    "system": "x86_64-linux",
                    "packages": {{
                        "bash": {{
                            "store_path": "{SAMPLE_BASH_STORE_PATH}",
                            "blake3": "{SAMPLE_BLAKE3}",
                            "system": "x86_64-linux",
                            "source_rev": "nixpkgs/{SAMPLE_SHA1_REV}",
                            "outputs": {outputs_json}
                        }}
                    }}
                }}"#,
                outputs_json = serde_json::to_string(&vec![bad_output]).unwrap()
            );
            assert!(
                matches!(
                    CatalogLock::from_json_str(&bad_out_json).unwrap_err(),
                    CatalogError::InvalidOutputName { .. }
                ),
                "expected InvalidOutputName for '{bad_output}'"
            );
        }

        // Duplicate outputs rejected fail-closed.
        let dup_outputs = format!(
            r#"{{
                "schema_version": 1,
                "system": "x86_64-linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "x86_64-linux",
                        "source_rev": "nixpkgs/{SAMPLE_SHA1_REV}",
                        "outputs": ["out", "out"]
                    }}
                }}
            }}"#
        );
        assert!(matches!(CatalogLock::from_json_str(&dup_outputs).unwrap_err(), CatalogError::InvalidOutputsList(_)));

        // Too many outputs rejected during bounded deserialization.
        let too_many_outputs: Vec<String> = (0..=MAX_CATALOG_OUTPUTS).map(|i| format!("out{i}")).collect();
        let too_many_json = format!(
            r#"{{
                "schema_version": 1,
                "system": "x86_64-linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "x86_64-linux",
                        "source_rev": "nixpkgs/{SAMPLE_SHA1_REV}",
                        "outputs": {}
                    }}
                }}
            }}"#,
            serde_json::to_string(&too_many_outputs).unwrap()
        );
        assert!(matches!(CatalogLock::from_json_str(&too_many_json).unwrap_err(), CatalogError::Deserialization(_)));

        // Malformed source_rev values (non-hex, traversal, uppercase, empty, extra slashes).
        let uppercase_sha1 = SAMPLE_SHA1_REV.to_ascii_uppercase();
        for bad_rev in [
            "".to_string(),
            "nixpkgs/NOTHEX".to_string(),
            format!("../bad/{SAMPLE_SHA1_REV}"),
            format!("../{SAMPLE_SHA1_REV}"),
            format!("foo..bar/{SAMPLE_SHA1_REV}"),
            format!("nixpkgs/{uppercase_sha1}"),
            uppercase_sha1.clone(),
            format!("NIXPKGS/{SAMPLE_SHA1_REV}"),
            format!("/{SAMPLE_SHA1_REV}"),
            "nixpkgs/".to_string(),
            format!("a/b/{SAMPLE_SHA1_REV}"),
            format!("-bad/{SAMPLE_SHA1_REV}"),
            format!(".bad/{SAMPLE_SHA1_REV}"),
            "nixpkgs/deadbeef".to_string(),
        ] {
            let bad_rev_json = format!(
                r#"{{
                    "schema_version": 1,
                    "system": "x86_64-linux",
                    "packages": {{
                        "bash": {{
                            "store_path": "{SAMPLE_BASH_STORE_PATH}",
                            "blake3": "{SAMPLE_BLAKE3}",
                            "system": "x86_64-linux",
                            "source_rev": {rev_json}
                        }}
                    }}
                }}"#,
                rev_json = serde_json::to_string(&bad_rev).unwrap()
            );
            assert!(
                matches!(CatalogLock::from_json_str(&bad_rev_json).unwrap_err(), CatalogError::InvalidSourceRev { .. }),
                "expected InvalidSourceRev for '{bad_rev}'"
            );
        }

        // Unknown / malformed system strings rejected fail-closed.
        for bad_sys in ["riscv64-linux", "Riscv64Linux", "x86_64-windows", "X86_64-Linux", ""] {
            let bad_sys_json = format!(r#"{{ "schema_version": 1, "system": "{bad_sys}", "packages": {{}} }}"#);
            assert!(
                matches!(CatalogLock::from_json_str(&bad_sys_json).unwrap_err(), CatalogError::Deserialization(_)),
                "expected Deserialization error for system '{bad_sys}'"
            );
        }

        // Cross-arch mismatch using Nix triples fails closed.
        let cross_arch_triple = format!(
            r#"{{
                "schema_version": 1,
                "system": "x86_64-linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "aarch64-linux",
                        "source_rev": "nixpkgs/{SAMPLE_SHA1_REV}",
                        "outputs": ["out"]
                    }}
                }}
            }}"#
        );
        assert_eq!(CatalogLock::from_json_str(&cross_arch_triple).unwrap_err(), CatalogError::CrossArchMismatch {
            package: "bash".to_string(),
            lock_system: CatalogSystem::X86_64Linux,
            entry_system: CatalogSystem::Aarch64Linux,
        });
    }

    #[test]
    fn catalog_lock_fails_closed_on_cross_arch_invalid_paths_and_unknown_fields() {
        // Cross-arch mismatch: X86_64Linux lock containing Aarch64Linux entry.
        let cross_arch_json = format!(
            r#"{{
                "schema_version": 1,
                "system": "X86_64Linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "Aarch64Linux",
                        "source_rev": "{SAMPLE_SHA1_REV}"
                    }}
                }}
            }}"#
        );
        assert_eq!(CatalogLock::from_json_str(&cross_arch_json).unwrap_err(), CatalogError::CrossArchMismatch {
            package: "bash".to_string(),
            lock_system: CatalogSystem::X86_64Linux,
            entry_system: CatalogSystem::Aarch64Linux,
        });

        // Wrong schema_version.
        let bad_ver = r#"{ "schema_version": 2, "system": "Aarch64Linux", "packages": {} }"#;
        assert_eq!(CatalogLock::from_json_str(bad_ver).unwrap_err(), CatalogError::UnsupportedSchemaVersion {
            found: 2,
            expected: 1
        });

        // Unknown fields on lock and entry.
        let unknown_lock = r#"{ "schema_version": 1, "system": "X86_64Linux", "packages": {}, "extra": true }"#;
        assert!(matches!(CatalogLock::from_json_str(unknown_lock).unwrap_err(), CatalogError::Deserialization(_)));

        let unknown_entry = format!(
            r#"{{
                "schema_version": 1,
                "system": "X86_64Linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{SAMPLE_BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "X86_64Linux",
                        "source_rev": "{SAMPLE_SHA1_REV}",
                        "sneaky": 1
                    }}
                }}
            }}"#
        );
        assert!(matches!(CatalogLock::from_json_str(&unknown_entry).unwrap_err(), CatalogError::Deserialization(_)));

        // Invalid store paths (wrong prefix, non-nixbase32 char 'e', path traversal).
        for bad_path in [
            "/usr/bin/bash",
            "/nix/store/short-bash",
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bash",
            "/nix/store/00000000000000000000000000000000-../escape",
        ] {
            let bad_path_json = format!(
                r#"{{
                    "schema_version": 1,
                    "system": "X86_64Linux",
                    "packages": {{
                        "bash": {{
                            "store_path": "{bad_path}",
                            "blake3": "{SAMPLE_BLAKE3}",
                            "system": "X86_64Linux",
                            "source_rev": "{SAMPLE_SHA1_REV}"
                        }}
                    }}
                }}"#
            );
            assert!(
                matches!(
                    CatalogLock::from_json_str(&bad_path_json).unwrap_err(),
                    CatalogError::InvalidStorePath { .. }
                ),
                "expected InvalidStorePath for '{bad_path}'"
            );
        }

        // Bad blake3, bad source_rev, bad nar_hash.
        let bad_b3 = format!(
            r#"{{ "schema_version": 1, "system": "X86_64Linux", "packages": {{ "bash": {{ "store_path": "{SAMPLE_BASH_STORE_PATH}", "blake3": "deadbeef", "system": "X86_64Linux", "source_rev": "{SAMPLE_SHA1_REV}" }} }} }}"#
        );
        assert!(matches!(
            CatalogLock::from_json_str(&bad_b3).unwrap_err(),
            CatalogError::Deserialization(_) | CatalogError::InvalidBlake3 { .. }
        ));

        let bad_rev = format!(
            r#"{{ "schema_version": 1, "system": "X86_64Linux", "packages": {{ "bash": {{ "store_path": "{SAMPLE_BASH_STORE_PATH}", "blake3": "{SAMPLE_BLAKE3}", "system": "X86_64Linux", "source_rev": "refs/heads/main" }} }} }}"#
        );
        assert!(matches!(CatalogLock::from_json_str(&bad_rev).unwrap_err(), CatalogError::InvalidSourceRev { .. }));

        let bad_nar = format!(
            r#"{{ "schema_version": 1, "system": "X86_64Linux", "packages": {{ "bash": {{ "store_path": "{SAMPLE_BASH_STORE_PATH}", "blake3": "{SAMPLE_BLAKE3}", "system": "X86_64Linux", "source_rev": "{SAMPLE_SHA1_REV}", "nar_hash": "md5-1B2M2Y8AsgTpgAmY7PhCfg==" }} }} }}"#
        );
        assert!(matches!(CatalogLock::from_json_str(&bad_nar).unwrap_err(), CatalogError::InvalidNarHash { .. }));

        // Missing package & traversal binary name.
        let empty =
            CatalogLock::from_json_str(r#"{ "schema_version": 1, "system": "Aarch64Linux", "packages": {} }"#).unwrap();
        assert_eq!(empty.resolve("missing").unwrap_err(), CatalogError::PackageNotFound {
            package: "missing".to_string(),
            system: CatalogSystem::Aarch64Linux,
        });

        let valid_lock = CatalogLock::from_json_str(&format!(
            r#"{{ "schema_version": 1, "system": "Aarch64Linux", "packages": {{ "bash": {{ "store_path": "{SAMPLE_BASH_STORE_PATH}", "blake3": "{SAMPLE_BLAKE3}", "system": "Aarch64Linux", "source_rev": "{SAMPLE_SHA1_REV}" }} }} }}"#
        ))
        .unwrap();
        assert!(matches!(valid_lock.bin("bash", "../sh").unwrap_err(), CatalogError::InvalidBinaryName { .. }));
        assert!(matches!(valid_lock.bin("bash", "sub/sh").unwrap_err(), CatalogError::InvalidBinaryName { .. }));
    }

    #[test]
    fn nickel_enum_deserializer_paths_work_for_unit_and_payload_variants() {
        // Minimal serde Deserializer presenting enum variants via `visit_enum`,
        // mirroring Nickel 1.18 `Expr::to_serde()`.
        struct FakeNickelEnum {
            tag: &'static str,
            payload: Option<serde_json::Value>,
        }

        impl<'de> Deserializer<'de> for FakeNickelEnum {
            type Error = serde_json::Error;

            fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                visitor.visit_enum(self)
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }

        impl<'de> EnumAccess<'de> for FakeNickelEnum {
            type Error = serde_json::Error;
            type Variant = Self;

            fn variant_seed<V: de::DeserializeSeed<'de>>(
                self,
                seed: V,
            ) -> Result<(V::Value, Self::Variant), Self::Error> {
                let tag = seed.deserialize(serde::de::value::StrDeserializer::<serde_json::Error>::new(self.tag))?;
                Ok((tag, self))
            }
        }

        impl<'de> VariantAccess<'de> for FakeNickelEnum {
            type Error = serde_json::Error;

            fn unit_variant(self) -> Result<(), Self::Error> {
                if self.payload.is_some() {
                    return Err(de::Error::custom("unexpected payload on unit variant"));
                }
                Ok(())
            }

            fn newtype_variant_seed<T: de::DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Self::Error> {
                let value = self.payload.ok_or_else(|| de::Error::custom("missing payload for newtype variant"))?;
                seed.deserialize(value)
            }

            fn tuple_variant<V: Visitor<'de>>(self, _len: usize, _visitor: V) -> Result<V::Value, Self::Error> {
                Err(de::Error::custom("tuple variant unsupported"))
            }

            fn struct_variant<V: Visitor<'de>>(
                self,
                _fields: &'static [&'static str],
                _visitor: V,
            ) -> Result<V::Value, Self::Error> {
                Err(de::Error::custom("struct variant unsupported"))
            }
        }

        assert_eq!(
            NetworkCap::deserialize(FakeNickelEnum {
                tag: "None",
                payload: None
            })
            .unwrap(),
            NetworkCap::None
        );
        assert_eq!(
            NetworkCap::deserialize(FakeNickelEnum {
                tag: "LoopbackOnly",
                payload: None
            })
            .unwrap(),
            NetworkCap::LoopbackOnly
        );
        assert_eq!(
            NetworkCap::deserialize(FakeNickelEnum {
                tag: "FixedOutputOnly",
                payload: Some(serde_json::json!({ "allowed_hosts": ["cache.nixos.org"] })),
            })
            .unwrap(),
            NetworkCap::FixedOutputOnly {
                allowed_hosts: vec!["cache.nixos.org".to_string()],
            }
        );

        assert_eq!(
            SandboxCap::deserialize(FakeNickelEnum {
                tag: "StrictHermetic",
                payload: None
            })
            .unwrap(),
            SandboxCap::StrictHermetic
        );
        assert_eq!(
            SandboxCap::deserialize(FakeNickelEnum {
                tag: "DevicePassthrough",
                payload: Some(serde_json::json!({ "devices": ["/dev/kfd"] })),
            })
            .unwrap(),
            SandboxCap::DevicePassthrough {
                devices: vec!["/dev/kfd".to_string()],
            }
        );

        assert_eq!(
            HardwareCap::deserialize(FakeNickelEnum {
                tag: "CpuOnly",
                payload: None
            })
            .unwrap(),
            HardwareCap::CpuOnly
        );
        assert_eq!(
            HardwareCap::deserialize(FakeNickelEnum {
                tag: "Tpm2",
                payload: None
            })
            .unwrap(),
            HardwareCap::Tpm2
        );
        assert_eq!(
            HardwareCap::deserialize(FakeNickelEnum {
                tag: "Gpu",
                payload: Some(serde_json::json!({ "vendor": "AppleMetal" })),
            })
            .unwrap(),
            HardwareCap::Gpu {
                vendor: GpuVendor::AppleMetal,
            }
        );

        assert_eq!(
            VaultMountMode::deserialize(FakeNickelEnum {
                tag: "SocketEphemeral",
                payload: None
            })
            .unwrap(),
            VaultMountMode::SocketEphemeral
        );
        assert!(
            VaultMountMode::deserialize(FakeNickelEnum {
                tag: "PlaintextDisk",
                payload: None
            })
            .is_err(),
            "enum path must reject PlaintextDisk"
        );

        assert_eq!(
            CatalogSystem::deserialize(FakeNickelEnum {
                tag: "Aarch64Linux",
                payload: None
            })
            .unwrap(),
            CatalogSystem::Aarch64Linux
        );
        assert_eq!(
            CatalogSystem::deserialize(FakeNickelEnum {
                tag: "Aarch64Darwin",
                payload: None
            })
            .unwrap(),
            CatalogSystem::Aarch64Darwin
        );
        assert_eq!(
            CatalogSystem::deserialize(FakeNickelEnum {
                tag: "X86_64Darwin",
                payload: None
            })
            .unwrap(),
            CatalogSystem::X86_64Darwin
        );
        assert!(
            CatalogSystem::deserialize(FakeNickelEnum {
                tag: "Riscv64Linux",
                payload: None
            })
            .is_err(),
            "enum path must reject unknown CatalogSystem"
        );
    }

    #[test]
    fn capability_profile_enforces_sequence_bounds() {
        let too_many_hosts = vec!["cache.nixos.org"; MAX_ALLOWED_HOSTS + 1];
        let err = serde_json::from_value::<CapabilityProfile>(serde_json::json!({
            "network": { "FixedOutputOnly": { "allowed_hosts": too_many_hosts } }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("exceeds maximum"), "{err}");

        let too_many_devices = vec!["/dev/kfd"; MAX_PASSTHROUGH_DEVICES + 1];
        let err = serde_json::from_value::<CapabilityProfile>(serde_json::json!({
            "sandbox": { "DevicePassthrough": { "devices": too_many_devices } }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("exceeds maximum"), "{err}");

        let too_many_secrets: Vec<VaultSecretCap> = (0..=MAX_VAULT_SECRETS)
            .map(|idx| VaultSecretCap {
                secret_id: format!("prod/key-{idx}"),
                unit: "builder.service".to_string(),
                mount_mode: VaultMountMode::SocketEphemeral,
            })
            .collect();
        let profile = CapabilityProfile {
            vault_secrets: too_many_secrets,
            ..CapabilityProfile::default()
        };
        assert_eq!(profile.validate().unwrap_err(), CapabilityViolation::TooManyVaultSecrets {
            count: MAX_VAULT_SECRETS + 1,
            max: MAX_VAULT_SECRETS,
        });
    }

    #[test]
    fn catalog_lock_admits_mantle_store_paths_and_rejects_malformed_mantle_paths() {
        let mantle_bash = "/mantle/store/00000000000000000000000000000000-bash-5.2";
        let valid_json = format!(
            r#"{{
                "schema_version": 1,
                "system": "X86_64Linux",
                "packages": {{
                    "bash": {{
                        "store_path": "{mantle_bash}",
                        "blake3": "{SAMPLE_BLAKE3}",
                        "system": "X86_64Linux",
                        "source_rev": "{SAMPLE_SHA1_REV}"
                    }}
                }}
            }}"#
        );
        let lock = CatalogLock::from_json_str(&valid_json).expect("mantle store catalog path must be admitted");
        assert_eq!(lock.store_roots().unwrap(), vec![mantle_bash.to_string()]);
        assert_eq!(lock.bin("bash", "bash").unwrap(), format!("{mantle_bash}/bin/bash"));

        for bad_path in [
            "/mantle/store/",
            "/mantle/store//00000000000000000000000000000000-bash-5.2",
            "/mantle/store/00000000000000000000000000000000-bash-5.2/",
            "/mantle/store/00000000000000000000000000000000-../escape",
            "/mantle/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bash",
            "/mantle/storex/00000000000000000000000000000000-bash-5.2",
        ] {
            assert!(
                matches!(validate_catalog_store_path(bad_path), Err(CatalogError::InvalidStorePath { .. })),
                "expected InvalidStorePath for '{bad_path}'"
            );
        }
    }
}
