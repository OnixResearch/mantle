pub use crunch_delta_core::ChunkDigestAlgorithmWire;
pub use crunch_delta_core::ChunkProfileWire;
pub use crunch_delta_core::ChunkingAlgorithmWire;
pub use crunch_delta_core::NegotiatedProtocol;
pub use crunch_delta_core::NegotiationError;
pub use crunch_delta_core::NegotiationOffer;
pub use crunch_delta_core::PROTOCOL_VERSION_V1;
pub use crunch_delta_core::chunk_profile_wire_v1;
#[cfg(test)]
pub(crate) use crunch_delta_core::validate_chunk_profile_wire;

use crate::model::ChunkProfile;
use crate::model::core_chunk_profile;

pub(crate) fn matches_runtime_profile(profile: ChunkProfileWire, runtime: &ChunkProfile) -> bool {
    profile.matches_runtime_profile(core_chunk_profile(runtime))
}

pub fn negotiate_protocol(
    sender: &NegotiationOffer,
    receiver: &NegotiationOffer,
) -> Result<NegotiatedProtocol, NegotiationError> {
    let negotiated = crunch_delta_core::negotiate_protocol(sender.clone(), receiver.clone())?;
    debug_assert!(matches_runtime_profile(negotiated.chunk_profile, &crate::model::chunk_profile_v1()));
    Ok(negotiated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk_profile_v1;

    #[test]
    fn protocol_v1_wire_profile_matches_spec() {
        let runtime = chunk_profile_v1();
        let wire = chunk_profile_wire_v1();
        validate_chunk_profile_wire(wire);
        assert!(matches_runtime_profile(wire, &runtime));
    }

    #[test]
    fn negotiation_agrees_on_protocol_version_one() {
        let sender = NegotiationOffer::protocol_v1();
        let receiver = NegotiationOffer::protocol_v1();
        let negotiated = negotiate_protocol(&sender, &receiver).expect("protocol v1 negotiation");
        assert_eq!(negotiated.version, PROTOCOL_VERSION_V1);
        assert_eq!(negotiated.chunk_profile, chunk_profile_wire_v1());
    }

    #[test]
    fn negotiation_rejects_version_mismatch() {
        let sender = NegotiationOffer::protocol_v1();
        let receiver = NegotiationOffer {
            supported_versions: vec![PROTOCOL_VERSION_V1.saturating_add(1)],
            supported_chunk_profiles: vec![chunk_profile_wire_v1()],
        };
        let err = negotiate_protocol(&sender, &receiver).expect_err("version mismatch must fail");
        assert_eq!(err, NegotiationError::VersionMismatch {
            sender_versions: vec![PROTOCOL_VERSION_V1],
            receiver_versions: vec![PROTOCOL_VERSION_V1.saturating_add(1)],
        });
    }

    #[test]
    fn negotiation_error_keeps_std_error_in_facade() {
        fn assert_error<E: std::error::Error>() {}
        assert_error::<NegotiationError>();
    }

    #[test]
    fn validate_method_matches_free_function() {
        let mut seen = std::collections::HashSet::new();
        let wire = chunk_profile_wire_v1();
        wire.validate();
        assert!(seen.insert(wire));
        assert!(wire.matches_runtime_profile(&chunk_profile_v1()));
    }
}
