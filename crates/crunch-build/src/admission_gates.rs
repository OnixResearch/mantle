#![forbid(unsafe_code)]
//! Fail-closed build admission, quorum promotion, and early-cutoff planning gates.
//!
//! Bridges Wave 25+26 pure primitives (`crunch-attestation::quorum` and
//! `crunch-action-result-core::early_cutoff`) into `crunch-build`'s orchestrator
//! boundary alongside structured pre-sandbox rejection types.

use std::fmt;

pub use crunch_action_result_core::early_cutoff::AbiInterfaceDigest;
pub use crunch_action_result_core::early_cutoff::AbiInterfaceKind;
pub use crunch_action_result_core::early_cutoff::DownstreamConsumerKind;
pub use crunch_action_result_core::early_cutoff::EarlyCutoffDecision;
pub use crunch_action_result_core::early_cutoff::UnitBuildDigests;
use crunch_action_result_core::early_cutoff::evaluate_early_cutoff;
pub use crunch_attestation::quorum::BuilderBuildReceipt;
pub use crunch_attestation::quorum::DigestBytes;
pub use crunch_attestation::quorum::QuorumError;
pub use crunch_attestation::quorum::QuorumPolicy;
pub use crunch_attestation::quorum::QuorumPromotionDecision;
use crunch_attestation::quorum::evaluate_quorum_ed25519;

/// Bounded maximum number of downstream consumer nodes classified in a single
/// early-cutoff invalidation plan.
pub const MAX_DOWNSTREAM_CONSUMERS: u32 = 65_536;

const _: () = assert!(MAX_DOWNSTREAM_CONSUMERS >= 1, "downstream consumer limit must be positive");

/// Build classification evaluated by the pre-sandbox capability gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityBuildMode {
    /// Strict hermetic build (zero network, no devices, CPU-only, no vault secrets).
    Hermetic,
    /// Fixed-output derivation build (content-addressed fetch with optional allowlisted hosts).
    FixedOutput,
}

impl fmt::Display for CapabilityBuildMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hermetic => formatter.write_str("hermetic"),
            Self::FixedOutput => formatter.write_str("fixed-output"),
        }
    }
}

/// Typed rejection taxonomy for pre-sandbox capability enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityRejectionCode {
    /// Capability profile failed structural/schema validation.
    InvalidProfile,
    /// Requested network capability is forbidden for the build mode.
    NetworkForbidden,
    /// Requested `/dev/...` device passthrough is unauthorized.
    UnauthorizedDevicePassthrough,
    /// Requested non-CPU hardware capability is forbidden for hermetic/FOD builds.
    HardwareForbidden,
    /// Requested vault secret mount is forbidden for hermetic/FOD builds.
    VaultSecretsForbidden,
}

impl fmt::Display for CapabilityRejectionCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProfile => formatter.write_str("invalid-profile"),
            Self::NetworkForbidden => formatter.write_str("network-forbidden"),
            Self::UnauthorizedDevicePassthrough => formatter.write_str("unauthorized-device-passthrough"),
            Self::HardwareForbidden => formatter.write_str("hardware-forbidden"),
            Self::VaultSecretsForbidden => formatter.write_str("vault-secrets-forbidden"),
        }
    }
}

/// Structured fail-closed rejection produced by pre-sandbox capability gates,
/// remote multi-builder quorum gates, or downstream invalidation planning.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BuildGateRejection {
    /// Pre-sandbox capability gate rejected an unauthorized capability request
    /// before any worker or sandbox spawned.
    #[error("pre-sandbox capability gate rejected {mode} build ({code}): {detail}")]
    CapabilityDenied {
        mode: CapabilityBuildMode,
        code: CapabilityRejectionCode,
        detail: String,
    },

    /// Multi-builder quorum gate rejected shared-cache auto-promotion.
    #[error("remote quorum promotion rejected: {error}")]
    QuorumDenied { error: QuorumError },

    /// Downstream invalidation input exceeded bounded graph capacity.
    #[error("downstream consumer count {actual} exceeds bounded maximum {max}")]
    DownstreamGraphTooLarge { actual: u32, max: u32 },

    /// Downstream invalidation input contained a malformed node descriptor.
    #[error("invalid downstream build node: {reason}")]
    InvalidDownstreamNode { reason: &'static str },
}

impl From<QuorumError> for BuildGateRejection {
    fn from(error: QuorumError) -> Self {
        Self::QuorumDenied { error }
    }
}

/// Authorized shared-cache promotion outcome returned by [`evaluate_remote_quorum_promotion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuorumCachePromotion {
    /// Canonical BLAKE3 digest of the build action.
    pub action_digest_blake3: DigestBytes,
    /// Agreed BLAKE3 digest of the build output eligible for shared-cache promotion.
    pub output_digest_blake3: DigestBytes,
    /// Optional agreed public ABI BLAKE3 digest for downstream early cutoff.
    pub abi_digest_blake3: Option<DigestBytes>,
    /// Distinct trusted builder IDs that reproduced the identical output digest.
    pub agreeing_builders: Vec<String>,
    /// Whether the build output is authorized to auto-promote into the shared cache.
    pub is_promoted: bool,
}

/// Previous and newly produced digest pair for an upstream build unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitDigestTransition {
    /// Digests observed on the prior cached build of the upstream unit.
    pub previous: UnitBuildDigests,
    /// Digests produced by the new build of the upstream unit.
    pub current: UnitBuildDigests,
}

/// A downstream build node and how it consumes an upstream build unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownstreamBuildNode {
    /// Stable node identifier (for example, derivation path or build unit ID).
    pub node_id: String,
    /// Whether this consumer depends only on the public ABI (`AbiCompileOnly`)
    /// or incorporates full output bytes (`FinalLinkConsumer`).
    pub consumer_kind: DownstreamConsumerKind,
}

/// Partitioned downstream invalidation plan returned by [`plan_downstream_invalidation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownstreamInvalidationPlan {
    /// Underlying content-addressed ABI early-cutoff decision.
    pub decision: EarlyCutoffDecision,
    /// Downstream nodes whose builds can be skipped cleanly (cache preserved).
    pub skip_nodes: Vec<String>,
    /// Downstream nodes that must be invalidated and rebuilt or relinked.
    pub rebuild_nodes: Vec<String>,
}

/// Evaluate a multi-builder `k`-of-`n` Ed25519 quorum policy over remote build
/// receipts before auto-promoting an output into the shared cache.
///
/// Fails closed with [`BuildGateRejection::QuorumDenied`] on invalid policies,
/// insufficient quorum, untrusted builders, invalid Ed25519 signatures, duplicate
/// builders or hosts, action digest mismatches, or divergent BLAKE3 output/ABI digests.
pub fn evaluate_remote_quorum_promotion(
    policy: &QuorumPolicy,
    receipts: &[BuilderBuildReceipt],
) -> Result<QuorumCachePromotion, BuildGateRejection> {
    let decision: QuorumPromotionDecision = evaluate_quorum_ed25519(policy, receipts)?;
    let Ok(agreeing_count) = u32::try_from(decision.agreeing_builders.len()) else {
        return Err(BuildGateRejection::QuorumDenied {
            error: QuorumError::InvalidPolicy {
                reason: "agreeing builder count overflowed u32",
            },
        });
    };
    assert!(decision.promoted, "quorum evaluator returned Ok without promotion authorization");
    assert!(
        agreeing_count >= policy.min_independent_builders,
        "agreeing builder count must satisfy policy minimum"
    );
    Ok(QuorumCachePromotion {
        action_digest_blake3: decision.action_digest_blake3,
        output_digest_blake3: decision.output_digest_blake3,
        abi_digest_blake3: decision.abi_digest_blake3,
        agreeing_builders: decision.agreeing_builders,
        is_promoted: decision.promoted,
    })
}

/// Classify downstream build nodes into `skip_nodes` and `rebuild_nodes` given
/// an upstream unit's previous and newly produced digests.
///
/// Wraps [`crunch_action_result_core::early_cutoff::evaluate_early_cutoff`] fail-closed:
/// - Exact output match: 0 downstream rebuilds (`skip_nodes` gets all consumers).
/// - Output changed, identical public ABI digest: 0 downstream compile-only rebuilds
///   (`AbiCompileOnly` -> `skip_nodes`, `FinalLinkConsumer` -> `rebuild_nodes`).
/// - ABI changed, ABI kind mismatched, or ABI absent on changed output: all downstream consumers
///   move to `rebuild_nodes`.
pub fn plan_downstream_invalidation(
    transition: &UnitDigestTransition,
    downstream_nodes: &[DownstreamBuildNode],
) -> Result<DownstreamInvalidationPlan, BuildGateRejection> {
    let Ok(actual_count) = u32::try_from(downstream_nodes.len()) else {
        return Err(BuildGateRejection::DownstreamGraphTooLarge {
            actual: MAX_DOWNSTREAM_CONSUMERS.saturating_add(1),
            max: MAX_DOWNSTREAM_CONSUMERS,
        });
    };
    if actual_count > MAX_DOWNSTREAM_CONSUMERS {
        return Err(BuildGateRejection::DownstreamGraphTooLarge {
            actual: actual_count,
            max: MAX_DOWNSTREAM_CONSUMERS,
        });
    }

    let decision = evaluate_early_cutoff(&transition.previous, &transition.current);
    let mut skip_nodes = Vec::with_capacity(downstream_nodes.len());
    let mut rebuild_nodes = Vec::with_capacity(downstream_nodes.len());

    for node in downstream_nodes {
        if node.node_id.is_empty() {
            return Err(BuildGateRejection::InvalidDownstreamNode {
                reason: "downstream node_id must not be empty",
            });
        }
        if decision.must_rebuild_consumer(node.consumer_kind) {
            rebuild_nodes.push(node.node_id.clone());
        } else {
            skip_nodes.push(node.node_id.clone());
        }
    }

    let partitioned_total = skip_nodes.len().saturating_add(rebuild_nodes.len());
    assert_eq!(partitioned_total, downstream_nodes.len(), "every downstream node must be partitioned exactly once");
    if decision.requires_full_downstream_rebuild() {
        debug_assert!(skip_nodes.is_empty(), "full downstream rebuild must skip zero nodes");
    }

    Ok(DownstreamInvalidationPlan {
        decision,
        skip_nodes,
        rebuild_nodes,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crunch_attestation::quorum::UnsignedBuilderReceipt;
    use crunch_attestation::quorum::ed25519_public_key_bytes;
    use crunch_attestation::quorum::sign_builder_receipt;
    use ed25519_dalek::SigningKey;

    use super::*;

    fn signing_key_from_seed(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn policy_2_of_3(require_distinct_hosts: bool) -> (QuorumPolicy, SigningKey, SigningKey, SigningKey) {
        let key_a = signing_key_from_seed(0x11);
        let key_b = signing_key_from_seed(0x22);
        let key_c = signing_key_from_seed(0x33);

        let mut trusted = BTreeMap::new();
        trusted.insert("builder-aspen1".to_string(), ed25519_public_key_bytes(&key_a));
        trusted.insert("builder-aspen2".to_string(), ed25519_public_key_bytes(&key_b));
        trusted.insert("builder-aspen3".to_string(), ed25519_public_key_bytes(&key_c));

        (QuorumPolicy::new(2, trusted, require_distinct_hosts), key_a, key_b, key_c)
    }

    fn signed_receipt(
        key: &SigningKey,
        builder_id: &str,
        host_id: &str,
        action_digest: DigestBytes,
        output_digest: DigestBytes,
        abi_digest: Option<DigestBytes>,
    ) -> BuilderBuildReceipt {
        sign_builder_receipt(key, UnsignedBuilderReceipt {
            builder_id: builder_id.to_string(),
            host_id: host_id.to_string(),
            action_digest_blake3: action_digest,
            output_digest_blake3: output_digest,
            abi_digest_blake3: abi_digest,
        })
    }

    fn sample_downstream_graph() -> Vec<DownstreamBuildNode> {
        vec![
            DownstreamBuildNode {
                node_id: "compile-crate-a".to_string(),
                consumer_kind: DownstreamConsumerKind::AbiCompileOnly,
            },
            DownstreamBuildNode {
                node_id: "compile-crate-b".to_string(),
                consumer_kind: DownstreamConsumerKind::AbiCompileOnly,
            },
            DownstreamBuildNode {
                node_id: "link-app-bin".to_string(),
                consumer_kind: DownstreamConsumerKind::FinalLinkConsumer,
            },
            DownstreamBuildNode {
                node_id: "link-integration-test".to_string(),
                consumer_kind: DownstreamConsumerKind::FinalLinkConsumer,
            },
        ]
    }

    #[test]
    fn quorum_promotion_admits_matching_2_of_3_distinct_hosts() {
        let (policy, key_a, key_b, _key_c) = policy_2_of_3(true);
        let action = *blake3::hash(b"mantle-build-action:libcore").as_bytes();
        let output = *blake3::hash(b"mantle-build-output:libcore.rlib").as_bytes();
        let abi = Some(*blake3::hash(b"mantle-build-abi:libcore.rmeta").as_bytes());

        let receipt_a = signed_receipt(&key_a, "builder-aspen1", "aspen1", action, output, abi);
        let receipt_b = signed_receipt(&key_b, "builder-aspen2", "aspen2", action, output, abi);

        let promotion = evaluate_remote_quorum_promotion(&policy, &[receipt_a, receipt_b]).unwrap();
        assert!(promotion.is_promoted);
        assert_eq!(promotion.action_digest_blake3, action);
        assert_eq!(promotion.output_digest_blake3, output);
        assert_eq!(promotion.abi_digest_blake3, abi);
        assert_eq!(promotion.agreeing_builders, vec!["builder-aspen1".to_string(), "builder-aspen2".to_string()]);
    }

    #[test]
    fn quorum_promotion_rejects_output_divergence_fail_closed() {
        let (policy, key_a, key_b, _key_c) = policy_2_of_3(true);
        let action = *blake3::hash(b"mantle-build-action:nondet").as_bytes();
        let output_a = *blake3::hash(b"output-a").as_bytes();
        let output_b = *blake3::hash(b"output-b").as_bytes();

        let receipt_a = signed_receipt(&key_a, "builder-aspen1", "aspen1", action, output_a, None);
        let receipt_b = signed_receipt(&key_b, "builder-aspen2", "aspen2", action, output_b, None);

        let rejection = evaluate_remote_quorum_promotion(&policy, &[receipt_a, receipt_b]).unwrap_err();
        assert_eq!(rejection, BuildGateRejection::QuorumDenied {
            error: QuorumError::OutputDivergence {
                expected: output_a,
                actual: output_b,
                builder_id: "builder-aspen2".to_string(),
            },
        });
    }

    #[test]
    fn quorum_promotion_rejects_same_host_collusion_and_forged_signature() {
        let (policy, key_a, key_b, _key_c) = policy_2_of_3(true);
        let action = [0x31; 32];
        let output = [0x32; 32];

        let receipt_a = signed_receipt(&key_a, "builder-aspen1", "aspen1", action, output, None);
        let same_host_b = signed_receipt(&key_b, "builder-aspen2", "aspen1", action, output, None);
        let same_host_err = evaluate_remote_quorum_promotion(&policy, &[receipt_a.clone(), same_host_b]).unwrap_err();
        assert_eq!(same_host_err, BuildGateRejection::QuorumDenied {
            error: QuorumError::DuplicateHost {
                host_id: "aspen1".to_string(),
                builder_id: "builder-aspen2".to_string(),
            },
        });

        let mut forged_b = signed_receipt(&key_b, "builder-aspen2", "aspen2", action, output, None);
        forged_b.signature_bytes[0] ^= 0xFF;
        let forged_err = evaluate_remote_quorum_promotion(&policy, &[receipt_a, forged_b]).unwrap_err();
        assert_eq!(forged_err, BuildGateRejection::QuorumDenied {
            error: QuorumError::InvalidSignature {
                builder_id: "builder-aspen2".to_string(),
            },
        });
    }

    #[test]
    fn quorum_promotion_rejects_insufficient_receipts_and_untrusted_builder() {
        let (policy, key_a, _key_b, _key_c) = policy_2_of_3(true);
        let rogue_key = signing_key_from_seed(0x99);
        let action = [0x41; 32];
        let output = [0x42; 32];

        let receipt_a = signed_receipt(&key_a, "builder-aspen1", "aspen1", action, output, None);
        let insufficient = evaluate_remote_quorum_promotion(&policy, std::slice::from_ref(&receipt_a)).unwrap_err();
        assert_eq!(insufficient, BuildGateRejection::QuorumDenied {
            error: QuorumError::InsufficientQuorum { required: 2, actual: 1 },
        });

        let rogue = signed_receipt(&rogue_key, "builder-rogue", "rogue-host", action, output, None);
        let untrusted = evaluate_remote_quorum_promotion(&policy, &[receipt_a, rogue]).unwrap_err();
        assert_eq!(untrusted, BuildGateRejection::QuorumDenied {
            error: QuorumError::UntrustedBuilder {
                builder_id: "builder-rogue".to_string(),
            },
        });
    }

    #[test]
    fn early_cutoff_skips_zero_compile_rebuilds_when_only_internal_code_changes() {
        let output_v1 = *blake3::hash(b"libfoo.rlib-internal-v1").as_bytes();
        let output_v2 = *blake3::hash(b"libfoo.rlib-internal-v2").as_bytes();
        let shared_abi =
            AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"pub fn solve(n: u64) -> u64;");

        let transition = UnitDigestTransition {
            previous: UnitBuildDigests::new(output_v1, Some(shared_abi)),
            current: UnitBuildDigests::new(output_v2, Some(shared_abi)),
        };

        let plan = plan_downstream_invalidation(&transition, &sample_downstream_graph()).unwrap();
        assert_eq!(plan.decision, EarlyCutoffDecision::AbiEquivalentCutoff);
        assert_eq!(plan.skip_nodes, vec!["compile-crate-a".to_string(), "compile-crate-b".to_string()]);
        assert_eq!(plan.rebuild_nodes, vec!["link-app-bin".to_string(), "link-integration-test".to_string()]);
    }

    #[test]
    fn early_cutoff_skips_all_nodes_on_exact_output_match() {
        let output = *blake3::hash(b"libfoo.rlib-identical").as_bytes();
        let abi =
            AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"pub fn solve(n: u64) -> u64;");
        let transition = UnitDigestTransition {
            previous: UnitBuildDigests::new(output, Some(abi)),
            current: UnitBuildDigests::new(output, Some(abi)),
        };

        let plan = plan_downstream_invalidation(&transition, &sample_downstream_graph()).unwrap();
        assert_eq!(plan.decision, EarlyCutoffDecision::ExactOutputMatch);
        assert_eq!(plan.skip_nodes.len(), 4);
        assert!(plan.rebuild_nodes.is_empty());
    }

    #[test]
    fn early_cutoff_rebuilds_all_nodes_on_abi_change_or_missing_abi() {
        let output_v1 = *blake3::hash(b"libfoo.rlib-v1").as_bytes();
        let output_v2 = *blake3::hash(b"libfoo.rlib-v2").as_bytes();
        let abi_v1 = AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"pub fn solve(n: u64);");
        let abi_v2 =
            AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"pub fn solve(n: u64, m: u64);");

        let abi_changed = UnitDigestTransition {
            previous: UnitBuildDigests::new(output_v1, Some(abi_v1)),
            current: UnitBuildDigests::new(output_v2, Some(abi_v2)),
        };
        let changed_plan = plan_downstream_invalidation(&abi_changed, &sample_downstream_graph()).unwrap();
        assert_eq!(changed_plan.decision, EarlyCutoffDecision::AbiChangedRebuildRequired);
        assert!(changed_plan.skip_nodes.is_empty());
        assert_eq!(changed_plan.rebuild_nodes.len(), 4);

        let missing_abi = UnitDigestTransition {
            previous: UnitBuildDigests::new(output_v1, Some(abi_v1)),
            current: UnitBuildDigests::without_abi(output_v2),
        };
        let missing_plan = plan_downstream_invalidation(&missing_abi, &sample_downstream_graph()).unwrap();
        assert_eq!(missing_plan.decision, EarlyCutoffDecision::AbiChangedRebuildRequired);
        assert!(missing_plan.skip_nodes.is_empty());
        assert_eq!(missing_plan.rebuild_nodes.len(), 4);
    }

    #[test]
    fn early_cutoff_rejects_empty_downstream_node_id_fail_closed() {
        let output = [0xAA; 32];
        let transition = UnitDigestTransition {
            previous: UnitBuildDigests::without_abi(output),
            current: UnitBuildDigests::without_abi(output),
        };
        let invalid_nodes = vec![DownstreamBuildNode {
            node_id: String::new(),
            consumer_kind: DownstreamConsumerKind::AbiCompileOnly,
        }];

        let err = plan_downstream_invalidation(&transition, &invalid_nodes).unwrap_err();
        assert_eq!(err, BuildGateRejection::InvalidDownstreamNode {
            reason: "downstream node_id must not be empty",
        });
    }
}
