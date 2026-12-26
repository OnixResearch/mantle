//! Zero-std canonical store schema, backend capability profile, root namespace,
//! and fail-closed error prefix contract shared by Mantle's `crunch-store` and
//! downstream consumers.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod domain_identity;
pub mod trust_kernel;

use alloc::string::String;
use core::fmt;
use core::str::FromStr;

pub use domain_identity::BLAKE3_HEX_LEN;
pub use domain_identity::Blake3Hex;
pub use domain_identity::DomainIdentityError;
pub use domain_identity::DomainIdentityKind;
pub use domain_identity::GIT_REVISION_HEX_LEN;
pub use domain_identity::GitRevision;
use serde::Deserialize;
use serde::Serialize;
pub use trust_kernel::TRUST_KERNEL_BLAKE3_HEX_LEN;
pub use trust_kernel::TRUST_KERNEL_DELTA_ALPN;
pub use trust_kernel::TRUST_KERNEL_ED25519_PUBKEY_HEX_LEN;
pub use trust_kernel::TRUST_KERNEL_ED25519_SIG_HEX_LEN;
pub use trust_kernel::TRUST_KERNEL_MAX_BUILDERS;
pub use trust_kernel::TRUST_KERNEL_MAX_IDENTIFIER_BYTES;
pub use trust_kernel::TRUST_KERNEL_MIN_BUILDERS;
pub use trust_kernel::TRUST_KERNEL_NOBLE_ABI_ID;
pub use trust_kernel::TRUST_KERNEL_QUORUM_STATUS_ATTESTED;
pub use trust_kernel::TRUST_KERNEL_RECEIPT_SCHEMA_V1;
pub use trust_kernel::TRUST_KERNEL_SPACEWASM_ABI_ID;
pub use trust_kernel::TrustKernelQuorumAttestationV1;
pub use trust_kernel::TrustKernelReceiptV1;
pub use trust_kernel::TrustKernelTarget;
pub use trust_kernel::TrustKernelVerificationError;
pub use trust_kernel::TrustKernelVerificationPolicy;
pub use trust_kernel::TrustKernelVerificationReport;
pub use trust_kernel::verify_trust_kernel_receipt;
pub use trust_kernel::verify_trust_kernel_receipt_with_verifier;

/// Legacy v1 state schema (`store-identity.json` without `backend` field, unambiguously `Snix`).
pub const STORE_STATE_SCHEMA: &str = "mantle-store-state-v1";
/// Current v2 state schema (`store-identity.json` with explicit `backend` field).
pub const STORE_BACKEND_STATE_SCHEMA: &str = "mantle-store-state-v2";
/// Canonical state identity file name inside a Mantle state directory.
pub const STORE_IDENTITY_FILE_NAME: &str = "store-identity.json";
/// Canonical Casita trust policy file name inside a Mantle state directory.
pub const CASITA_TRUST_FILE_NAME: &str = "casita-trusted-public-keys";
/// Maximum allowed byte length of `casita-trusted-public-keys` (64 KiB).
pub const MAX_TRUST_FILE_BYTES: u64 = 65_536;
/// Maximum allowed Ed25519 verifying keys in a layer or Casita trust policy file.
pub const MAX_LAYER_TRUST_KEYS: usize = 64;
/// Casita's atomic root-change bound per conditional publication batch.
pub const CASITA_MAX_ROOT_CHANGES: usize = 1024;
/// Canonical Mantle output root namespace prefix (`mantle/outputs/<40-hex>`).
pub const OUTPUT_ROOT_PREFIX: &str = "mantle/outputs/";
/// Canonical Mantle castore root namespace prefix (`mantle/castore/<64-hex>`).
pub const CASTORE_ROOT_PREFIX: &str = "mantle/castore/";
/// Canonical Mantle retention-interest directory name.
pub const RETENTION_INTERESTS_DIR: &str = "retention-interests";

/// Exact fail-closed diagnostic prefix for unknown backend selectors.
pub const ERR_STORE_BACKEND_UNKNOWN: &str = "store-backend-unknown";
/// Exact fail-closed diagnostic prefix for conflicting backend declarations or state.
pub const ERR_STORE_BACKEND_MISMATCH: &str = "store-backend-mismatch";
/// Exact fail-closed diagnostic prefix for logical prefix / trust policy identity mismatches.
pub const ERR_STORE_IDENTITY_MISMATCH: &str = "store-identity-mismatch";
/// Exact fail-closed diagnostic prefix when Casita trust policy is missing.
pub const ERR_CASITA_TRUST_POLICY_MISSING: &str = "casita-trust-policy-missing";
/// Exact fail-closed diagnostic prefix when Casita trust policy is malformed or invalid.
pub const ERR_CASITA_TRUST_POLICY_INVALID: &str = "casita-trust-policy-invalid";
/// Exact fail-closed diagnostic prefix when a PathInfo signature is not trusted by policy.
pub const ERR_CASITA_SIGNER_UNTRUSTED: &str = "casita-signer-untrusted";
/// Exact fail-closed diagnostic prefix for Casita root compare-and-swap / duplicate conflicts.
pub const ERR_CASITA_ROOT_CONFLICT: &str = "casita-root-conflict";
/// Exact fail-closed diagnostic prefix for malformed Casita root envelopes.
pub const ERR_CASITA_ENVELOPE_INVALID: &str = "casita-envelope-invalid";
/// Exact fail-closed diagnostic prefix when a Casita batch exceeds `CASITA_MAX_ROOT_CHANGES`.
pub const ERR_CASITA_BATCH_LIMIT: &str = "casita-batch-limit";

/// Declared core capabilities for the `casita` store backend.
pub const CASITA_CORE_CAPABILITIES: &[&str] = &[
    "output-admission",
    "lookup",
    "fresh-process-reopen",
    "closure-resolution",
    "export",
    "store-archive-export",
    "store-archive-import",
    "gc-plan",
    "plan-bound-gc",
    "action-result-pathinfo-output-reuse",
    "store-sign",
];

/// Declared core capabilities for the `snix` store backend.
pub const SNIX_CORE_CAPABILITIES: &[&str] = &[
    "output-admission",
    "lookup",
    "fresh-process-reopen",
    "closure-resolution",
    "export",
    "store-archive-export",
    "store-archive-import",
    "gc-plan",
    "plan-bound-gc",
    "action-result-pathinfo-output-reuse",
    "store-sign",
    "store-repair-final-nar",
];

/// Closed error type returned by pure `mantle-store-contract` checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreContractError {
    StoreBackendUnknown(String),
    OverlayUnsupported { backend: StoreBackend },
    VerifiedSourceBatchUnsupported { backend: StoreBackend },
    VerifiedSourceBatchLimit { count: usize, max: usize },
}

impl fmt::Display for StoreContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StoreBackendUnknown(value) => write!(f, "{ERR_STORE_BACKEND_UNKNOWN}: {value}"),
            Self::OverlayUnsupported { backend } => {
                write!(f, "{}-overlay-unsupported: backend cannot compose base stores", backend.as_str())
            }
            Self::VerifiedSourceBatchUnsupported { backend } => {
                write!(
                    f,
                    "verified-source-batch-unsupported: backend {} has no atomic batch admission",
                    backend.as_str()
                )
            }
            Self::VerifiedSourceBatchLimit { count, max } => {
                write!(f, "verified-source-batch-limit: {count} roots exceed backend limit {max}")
            }
        }
    }
}

impl core::error::Error for StoreContractError {}

/// Statically declared backend capabilities; optional paths must fail closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct StoreBackendCapabilityProfile {
    pub core: &'static [&'static str],
    pub overlay_composition: bool,
    pub atomic_batch_import: bool,
    pub rust_unit_cache: bool,
    pub unsigned_admission: bool,
    /// Backend-level atomic root-change bound; `None` means no backend bound.
    pub max_root_changes: Option<usize>,
}

/// Selected durable authority for admitted store outputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreBackend {
    Snix,
    Casita,
}

impl StoreBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Snix => "snix",
            Self::Casita => "casita",
        }
    }

    #[must_use]
    pub const fn profile(self) -> StoreBackendCapabilityProfile {
        StoreBackendCapabilityProfile {
            core: match self {
                Self::Snix => SNIX_CORE_CAPABILITIES,
                Self::Casita => CASITA_CORE_CAPABILITIES,
            },
            overlay_composition: matches!(self, Self::Snix),
            atomic_batch_import: true,
            rust_unit_cache: true,
            unsigned_admission: matches!(self, Self::Snix),
            max_root_changes: match self {
                Self::Snix => None,
                Self::Casita => Some(CASITA_MAX_ROOT_CHANGES),
            },
        }
    }

    pub fn require_overlay_composition(self, profile: StoreBackendCapabilityProfile) -> Result<(), StoreContractError> {
        if profile.overlay_composition {
            return Ok(());
        }
        Err(StoreContractError::OverlayUnsupported { backend: self })
    }

    pub fn require_verified_source_batch(
        self,
        profile: StoreBackendCapabilityProfile,
        count: usize,
    ) -> Result<(), StoreContractError> {
        if !profile.atomic_batch_import {
            return Err(StoreContractError::VerifiedSourceBatchUnsupported { backend: self });
        }
        if let Some(max) = profile.max_root_changes
            && count > max
        {
            return Err(StoreContractError::VerifiedSourceBatchLimit { count, max });
        }
        Ok(())
    }
}

impl fmt::Display for StoreBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StoreBackend {
    type Err = StoreContractError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "snix" => Ok(Self::Snix),
            "casita" => Ok(Self::Casita),
            _ => Err(StoreContractError::StoreBackendUnknown(String::from(value))),
        }
    }
}

/// On-disk `store-identity.json` record binding a state directory to its backend and policy.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StoreIdentityRecord {
    pub schema: String,
    pub logical_prefix: String,
    pub trust_policy_id: String,
    /// Absent only in legacy v1 records, which unambiguously select Snix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;

    #[test]
    fn backend_parse_and_display_are_canonical() {
        assert_eq!(StoreBackend::from_str("snix"), Ok(StoreBackend::Snix));
        assert_eq!(StoreBackend::from_str("casita"), Ok(StoreBackend::Casita));
        assert_eq!(StoreBackend::Snix.to_string(), "snix");
        assert_eq!(StoreBackend::Casita.to_string(), "casita");

        let err = StoreBackend::from_str("bogus").err();
        assert_eq!(err.map(|e| e.to_string()).as_deref(), Some("store-backend-unknown: bogus"));
    }

    #[test]
    fn backend_profiles_match_declared_bounds() {
        let snix = StoreBackend::Snix.profile();
        assert!(snix.overlay_composition);
        assert!(snix.atomic_batch_import);
        assert!(snix.rust_unit_cache);
        assert!(snix.unsigned_admission);
        assert_eq!(snix.max_root_changes, None);
        assert_eq!(snix.core, SNIX_CORE_CAPABILITIES);

        let casita = StoreBackend::Casita.profile();
        assert!(!casita.overlay_composition);
        assert!(casita.atomic_batch_import);
        assert!(casita.rust_unit_cache);
        assert!(!casita.unsigned_admission);
        assert_eq!(casita.max_root_changes, Some(CASITA_MAX_ROOT_CHANGES));
        assert_eq!(casita.core, CASITA_CORE_CAPABILITIES);
    }

    #[test]
    fn capability_gates_fail_closed_with_exact_messages() {
        let casita = StoreBackend::Casita;
        let profile = casita.profile();
        let overlay_err = casita.require_overlay_composition(profile).err();
        assert_eq!(
            overlay_err.map(|e| e.to_string()).as_deref(),
            Some("casita-overlay-unsupported: backend cannot compose base stores")
        );

        assert_eq!(casita.require_verified_source_batch(profile, CASITA_MAX_ROOT_CHANGES), Ok(()));
        let limit_err = casita.require_verified_source_batch(profile, CASITA_MAX_ROOT_CHANGES + 1).err();
        assert_eq!(
            limit_err.map(|e| e.to_string()).as_deref(),
            Some("verified-source-batch-limit: 1025 roots exceed backend limit 1024")
        );

        let mut no_batch = profile;
        no_batch.atomic_batch_import = false;
        let unsupported_err = casita.require_verified_source_batch(no_batch, 1).err();
        assert_eq!(
            unsupported_err.map(|e| e.to_string()).as_deref(),
            Some("verified-source-batch-unsupported: backend casita has no atomic batch admission")
        );
    }

    #[test]
    fn canonical_schema_root_and_error_constants_are_stable() {
        assert_eq!(STORE_STATE_SCHEMA, "mantle-store-state-v1");
        assert_eq!(STORE_BACKEND_STATE_SCHEMA, "mantle-store-state-v2");
        assert_eq!(STORE_IDENTITY_FILE_NAME, "store-identity.json");
        assert_eq!(CASITA_TRUST_FILE_NAME, "casita-trusted-public-keys");
        assert_eq!(MAX_TRUST_FILE_BYTES, 65_536);
        assert_eq!(MAX_LAYER_TRUST_KEYS, 64);
        assert_eq!(CASITA_MAX_ROOT_CHANGES, 1024);
        assert_eq!(OUTPUT_ROOT_PREFIX, "mantle/outputs/");
        assert_eq!(CASTORE_ROOT_PREFIX, "mantle/castore/");
        assert_eq!(RETENTION_INTERESTS_DIR, "retention-interests");
        assert_eq!(ERR_STORE_BACKEND_UNKNOWN, "store-backend-unknown");
        assert_eq!(ERR_STORE_BACKEND_MISMATCH, "store-backend-mismatch");
        assert_eq!(ERR_STORE_IDENTITY_MISMATCH, "store-identity-mismatch");
        assert_eq!(ERR_CASITA_TRUST_POLICY_MISSING, "casita-trust-policy-missing");
        assert_eq!(ERR_CASITA_TRUST_POLICY_INVALID, "casita-trust-policy-invalid");
        assert_eq!(ERR_CASITA_SIGNER_UNTRUSTED, "casita-signer-untrusted");
        assert_eq!(ERR_CASITA_ROOT_CONFLICT, "casita-root-conflict");
        assert_eq!(ERR_CASITA_ENVELOPE_INVALID, "casita-envelope-invalid");
        assert_eq!(ERR_CASITA_BATCH_LIMIT, "casita-batch-limit");
    }
}
