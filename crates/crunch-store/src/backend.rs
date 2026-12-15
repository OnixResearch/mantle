//! Closed backend selection for persistent Mantle store state.

use std::fmt;
use std::str::FromStr;

pub use mantle_store_contract::StoreBackendCapabilityProfile;

use crate::Error;

/// Selected durable authority for admitted store outputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord, Hash)]
pub enum StoreBackend {
    Snix,
    Casita,
}

impl StoreBackend {
    #[must_use]
    pub const fn to_contract(self) -> mantle_store_contract::StoreBackend {
        match self {
            Self::Snix => mantle_store_contract::StoreBackend::Snix,
            Self::Casita => mantle_store_contract::StoreBackend::Casita,
        }
    }

    #[must_use]
    pub const fn from_contract(backend: mantle_store_contract::StoreBackend) -> Self {
        match backend {
            mantle_store_contract::StoreBackend::Snix => Self::Snix,
            mantle_store_contract::StoreBackend::Casita => Self::Casita,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.to_contract().as_str()
    }

    #[must_use]
    pub const fn profile(self) -> StoreBackendCapabilityProfile {
        self.to_contract().profile()
    }

    pub(crate) fn require_overlay_composition(self, profile: StoreBackendCapabilityProfile) -> Result<(), Error> {
        self.to_contract()
            .require_overlay_composition(profile)
            .map_err(|error| Error::Store(error.to_string()))
    }

    pub(crate) fn require_verified_source_batch(
        self,
        profile: StoreBackendCapabilityProfile,
        count: usize,
    ) -> Result<(), Error> {
        self.to_contract()
            .require_verified_source_batch(profile, count)
            .map_err(|error| Error::Store(error.to_string()))
    }
}

impl From<StoreBackend> for mantle_store_contract::StoreBackend {
    fn from(value: StoreBackend) -> Self {
        value.to_contract()
    }
}

impl From<mantle_store_contract::StoreBackend> for StoreBackend {
    fn from(value: mantle_store_contract::StoreBackend) -> Self {
        Self::from_contract(value)
    }
}

impl fmt::Display for StoreBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StoreBackend {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        mantle_store_contract::StoreBackend::from_str(value)
            .map(Self::from_contract)
            .map_err(|error| Error::Store(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use mantle_store_contract::STORE_BACKEND_STATE_SCHEMA;
    use mantle_store_contract::STORE_STATE_SCHEMA;
    use mantle_store_contract::StoreIdentityRecord;

    use super::StoreBackend;
    use crate::StoreConfig;

    #[test]
    fn undeclared_overlay_rejects_before_accessing_writable_or_base_state() {
        let root = tempfile::tempdir().unwrap();
        let writable = root.path().join("not-a-state-directory");
        let base = root.path().join("unopened-base");
        std::fs::write(&writable, b"original").unwrap();
        let mut profile = StoreBackend::Snix.profile();
        profile.overlay_composition = false;

        let error = StoreConfig::preflight_backend_identity_with_profile(
            StoreBackend::Snix,
            profile,
            &writable,
            "/nix/store",
            std::slice::from_ref(&base),
            Some(&crate::source_admission::TestSourceAdmission),
        )
        .unwrap_err();
        assert!(error.to_string().contains("snix-overlay-unsupported"), "{error}");
        assert_eq!(std::fs::read(&writable).unwrap(), b"original");
        assert!(!base.exists());

        // This unusable state would fail the identity read if the capability
        // gate were moved behind even the first layer's preflight.
        profile.overlay_composition = true;
        let error = StoreConfig::preflight_backend_identity_with_profile(
            StoreBackend::Snix,
            profile,
            &writable,
            "/nix/store",
            std::slice::from_ref(&base),
            Some(&crate::source_admission::TestSourceAdmission),
        )
        .unwrap_err();
        assert!(error.to_string().contains("reading state directory"), "{error}");
        assert!(!base.exists());
    }

    #[test]
    fn store_identity_record_wire_serde_preserves_v1_and_rejects_unknown_fields() {
        let legacy = StoreIdentityRecord {
            schema: STORE_STATE_SCHEMA.to_string(),
            logical_prefix: "/nix/store".to_string(),
            trust_policy_id: "policy-v1".to_string(),
            backend: None,
        };
        let encoded = serde_json::to_string(&legacy).unwrap();
        assert!(!encoded.contains("\"backend\""), "v1 record must omit backend: {encoded}");
        let decoded: StoreIdentityRecord = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, legacy);

        let v2 = StoreIdentityRecord {
            schema: STORE_BACKEND_STATE_SCHEMA.to_string(),
            logical_prefix: "/nix/store".to_string(),
            trust_policy_id: "policy-v1".to_string(),
            backend: Some("casita".to_string()),
        };
        let encoded_v2 = serde_json::to_string(&v2).unwrap();
        assert!(encoded_v2.contains("\"backend\":\"casita\""), "{encoded_v2}");
        let decoded_v2: StoreIdentityRecord = serde_json::from_str(&encoded_v2).unwrap();
        assert_eq!(decoded_v2, v2);

        let unknown_field = r#"{"schema":"mantle-store-state-v2","logical_prefix":"/nix/store","trust_policy_id":"p","backend":"casita","extra":true}"#;
        assert!(serde_json::from_str::<StoreIdentityRecord>(unknown_field).is_err());

        let err = StoreBackend::from_str("unknown-backend").unwrap_err();
        assert!(err.to_string().contains("store-backend-unknown: unknown-backend"), "{err}");
    }
}
