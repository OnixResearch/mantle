//! crunch-glue: Convert deserialized Nickel derivation records into
//! `nix_compat::Derivation` structs with BLAKE3 store paths.
//!
//! The pipeline: `Expr::to_serde::<CrunchDerivation>()` -> `convert()` ->
//! `(StorePath, nix_compat::Derivation)`.

#![forbid(unsafe_code)]

// The current Cairn profile scans `crates/`, while Mantle's CLI shell is in
// `src/`. These markers link to the implementation modules there until the
// repository profile also scans that shell.
// r[impl foreign_derivation_import.prefix_aware_aterm]
// r[impl foreign_derivation_import.exact_graph_compilation]
// r[impl foreign_derivation_import.foreign_builtin_lowering]
// r[impl foreign_derivation_import.executable_plan]
// r[impl foreign_derivation_import.cache_only_preserved_paths]

pub mod capabilities;
mod conversion_cache;
mod convert;
mod error;
pub mod nickel_string;
pub mod source_adt;
pub mod symbolic_string;
mod types;

pub use capabilities::CATALOG_SCHEMA_VERSION;
pub use capabilities::CapabilityPolicy;
pub use capabilities::CapabilityProfile;
pub use capabilities::CapabilityViolation;
pub use capabilities::CatalogEntry;
pub use capabilities::CatalogError;
pub use capabilities::CatalogLock;
pub use capabilities::CatalogSystem;
pub use capabilities::GpuVendor;
pub use capabilities::HardwareCap;
pub use capabilities::MAX_ALLOWED_HOSTS;
pub use capabilities::MAX_CATALOG_PACKAGES;
pub use capabilities::MAX_PASSTHROUGH_DEVICES;
pub use capabilities::MAX_VAULT_SECRETS;
pub use capabilities::NetworkCap;
pub use capabilities::SandboxCap;
pub use capabilities::VaultMountMode;
pub use capabilities::VaultSecretCap;
pub use conversion_cache::ConversionCache;
pub use conversion_cache::ConversionEntry;
pub use conversion_cache::InsertCaEntry;
pub use convert::ResolvedDerivationRequest;
pub use convert::convert;
pub use convert::resolve_derivation_registration;
pub use error::Error;
pub use source_adt::MAX_SOURCE_PATTERNS;
pub use source_adt::SOURCE_ADT_GIT_PROFILE;
pub use source_adt::SOURCE_ADT_LOCAL_PROFILE;
pub use source_adt::SOURCE_ADT_URL_FLAT_PROFILE;
pub use source_adt::SOURCE_ADT_URL_UNPACKED_PROFILE;
pub use source_adt::SourceAdt;
pub use symbolic_string::MAX_SYMBOLIC_FRAGMENTS;
pub use symbolic_string::StringOrSymbolic;
pub use symbolic_string::SymbolicFragment;
pub use symbolic_string::SymbolicString;
pub use types::*;

#[cfg(test)]
mod tests;
