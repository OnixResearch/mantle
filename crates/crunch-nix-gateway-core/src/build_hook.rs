//! Zero-Trust Nix `build-hook` wire protocol, routing state machine, and store admission gate.
//!
//! Adapts `fzakaria/potluck`'s dynamic `build-hook` interception (`Prefer::Here | Prefer::Pool`,
//! 8-byte padded Nix wire strings, mandatory `builders-use-substitutes = true`) and hardens it
//! with Mantle's zero-trust store admission boundary: outputs from remote pool peers are never
//! admitted blindly as ambient root — they require N-of-M distinct-builder quorum agreement,
//! explicit fleet allowlisting, or clean-sandbox replay verification, and equivocating builders
//! are quarantined fail-closed.

extern crate alloc;

use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Nix wire-format string padding alignment (8 bytes).
pub const WIRE_PADDING_BYTES: usize = 8;

/// Hard upper bound on a single Nix `build-hook` wire string (16 MiB).
pub const MAX_WIRE_STRING_BYTES: usize = 16 * 1024 * 1024;

/// Nix setting key naming remote builders.
pub const SETTING_BUILDERS: &str = "builders";

/// Nix setting key enabling workers to fetch build inputs directly from substituters.
pub const SETTING_BUILDERS_USE_SUBSTITUTES: &str = "builders-use-substitutes";

/// Who gets a build when both the local machine and the P2P pool can execute it immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPrefer {
    /// Build locally when a slot is free; only spill over to the pool when saturated.
    Here,
    /// Prefer offloading to the P2P pool even if a local slot is free.
    Pool,
}

/// Canonical stderr reply emitted by a Nix `build-hook` to `nix-daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookReply {
    Accept,
    Postpone,
    Decline,
    DeclinePermanently,
}

impl HookReply {
    pub const fn wire_line(self) -> &'static str {
        match self {
            Self::Accept => "# accept",
            Self::Postpone => "# postpone",
            Self::Decline => "# decline",
            Self::DeclinePermanently => "# decline-permanently",
        }
    }
}

/// Wire framing errors for Nix `build-hook` streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    Truncated,
    StringTooLarge,
    InvalidUtf8,
    NonZeroPadding,
}

/// Encode a UTF-8 string using Nix's 64-bit little-endian length prefix + 8-byte zero padding.
pub fn encode_wire_string(text: &str) -> Result<Vec<u8>, WireError> {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_WIRE_STRING_BYTES {
        return Err(WireError::StringTooLarge);
    }
    let pad = (WIRE_PADDING_BYTES - (bytes.len() % WIRE_PADDING_BYTES)) % WIRE_PADDING_BYTES;
    let mut out = Vec::with_capacity(8 + bytes.len() + pad);
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    out.resize(out.len() + pad, 0);
    Ok(out)
}

/// Decode one 8-byte-padded Nix wire string from `buf`, returning `(decoded, bytes_consumed)`.
pub fn decode_wire_string(buf: &[u8]) -> Result<(String, usize), WireError> {
    if buf.len() < 8 {
        return Err(WireError::Truncated);
    }
    let mut len_bytes = [0u8; 8];
    len_bytes.copy_from_slice(&buf[..8]);
    let raw_len = u64::from_le_bytes(len_bytes);
    if raw_len > MAX_WIRE_STRING_BYTES as u64 {
        return Err(WireError::StringTooLarge);
    }
    let len = raw_len as usize;
    let pad = (WIRE_PADDING_BYTES - (len % WIRE_PADDING_BYTES)) % WIRE_PADDING_BYTES;
    let total = 8usize
        .checked_add(len)
        .and_then(|n| n.checked_add(pad))
        .ok_or(WireError::StringTooLarge)?;
    if buf.len() < total {
        return Err(WireError::Truncated);
    }
    let payload = &buf[8..8 + len];
    let padding = &buf[8 + len..total];
    if padding.iter().any(|&b| b != 0) {
        return Err(WireError::NonZeroPadding);
    }
    let text = core::str::from_utf8(payload)
        .map_err(|_| WireError::InvalidUtf8)?
        .to_string();
    Ok((text, total))
}

/// A single `try` build question sent by `nix-daemon` to the hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildQuestion {
    pub free_slots_here: u64,
    pub system: String,
    pub derivation: String,
    pub required_features: BTreeSet<String>,
}

/// Status of static `/etc/nix/machines` builders before consulting the P2P pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticBuildersStatus {
    Accepted,
    Busy,
    Nobody,
}

/// Status returned by the P2P pool scheduler for a build question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolAnswer {
    Assigned { builder_uri: String },
    Busy,
    Nobody,
}

/// Action taken by the `build-hook` controller for one `try` question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    Reply(HookReply),
    DelegateStaticBuilder,
    DelegatePoolPeer { builder_uri: String },
}

/// Pure routing precedence for Nix `build-hook`:
/// 1. Local machine (if `prefer == Here` and `local_can_build_now`).
/// 2. Static `/etc/nix/machines` builders.
/// 3. P2P pool peer (with `builders-use-substitutes = true`).
/// 4. Postpone if any candidate could build once free; Decline otherwise.
pub fn route_hook_question(
    prefer: HookPrefer,
    local_can_build_now: bool,
    static_builders: StaticBuildersStatus,
    pool_answer: PoolAnswer,
) -> HookAction {
    if prefer == HookPrefer::Here && local_can_build_now {
        return HookAction::Reply(HookReply::Decline);
    }
    match static_builders {
        StaticBuildersStatus::Accepted => return HookAction::DelegateStaticBuilder,
        StaticBuildersStatus::Busy | StaticBuildersStatus::Nobody => {}
    }
    match pool_answer {
        PoolAnswer::Assigned { builder_uri } => HookAction::DelegatePoolPeer { builder_uri },
        PoolAnswer::Busy => HookAction::Reply(HookReply::Postpone),
        PoolAnswer::Nobody => {
            if matches!(static_builders, StaticBuildersStatus::Busy) {
                HookAction::Reply(HookReply::Postpone)
            } else {
                HookAction::Reply(HookReply::Decline)
            }
        }
    }
}

/// Rewrite forwarded `nix-daemon` settings for delegating to a single P2P pool builder:
/// - Sets `builders` exclusively to `peer_builder_uri`.
/// - Forces `builders-use-substitutes = true` so remote workers fetch inputs from caches
///   instead of uploading closures from the client.
pub fn rewrite_settings_for_peer(
    settings: &[(String, String)],
    peer_builder_uri: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(settings.len() + 2);
    let mut saw_builders = false;
    let mut saw_substitutes = false;
    for (key, value) in settings {
        if key == SETTING_BUILDERS {
            out.push((SETTING_BUILDERS.to_string(), peer_builder_uri.to_string()));
            saw_builders = true;
        } else if key == SETTING_BUILDERS_USE_SUBSTITUTES {
            out.push((
                SETTING_BUILDERS_USE_SUBSTITUTES.to_string(),
                "true".to_string(),
            ));
            saw_substitutes = true;
        } else {
            out.push((key.clone(), value.clone()));
        }
    }
    if !saw_builders {
        out.push((SETTING_BUILDERS.to_string(), peer_builder_uri.to_string()));
    }
    if !saw_substitutes {
        out.push((
            SETTING_BUILDERS_USE_SUBSTITUTES.to_string(),
            "true".to_string(),
        ));
    }
    out
}

/// Zero-trust admission policy governing when an output produced by a P2P pool builder
/// may enter the local store (hardening Potluck's ambient-root trust model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZeroTrustAdmissionPolicy {
    /// Require at least `min_distinct_builders` (>= 2) distinct, non-quarantined builders
    /// to attest the exact same BLAKE3 output digest for the derivation.
    QuorumVerified { min_distinct_builders: u8 },
    /// Admit outputs only from explicitly allowlisted fleet builder keys (e.g. owned machines).
    TrustedFleetOnly { trusted_builder_keys: BTreeSet<String> },
    /// Require bit-for-bit equality with a clean local/microVM replay digest.
    ReplayVerified { expected_replay_digest: [u8; 32] },
}

/// One signed builder attestation for a derivation output (signature verified by shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolOutputAttestation {
    pub builder_key_id: String,
    pub drv_hash: [u8; 32],
    pub output_digest: [u8; 32],
    pub signature_verified: bool,
}

/// Deterministic store-admission verdict for P2P builder outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreAdmissionVerdict {
    Admitted {
        output_digest: [u8; 32],
        attesting_builders: BTreeSet<String>,
    },
    DeniedInsufficientQuorum {
        observed: usize,
        required: usize,
    },
    DeniedUntrustedBuilder {
        builder_key_id: String,
    },
    DeniedUnverifiedSignature {
        builder_key_id: String,
    },
    DeniedDerivationMismatch,
    DeniedReplayMismatch {
        observed_digest: [u8; 32],
        expected_digest: [u8; 32],
    },
    EquivocationQuarantined {
        conflicting_builders: BTreeSet<String>,
    },
}

/// Evaluate whether `attestations` satisfy `policy` for `expected_drv_hash`, failing closed
/// on unverified signatures, derivation mismatches, insufficient quorum, untrusted keys, or
/// bit-for-bit equivocation between builders.
pub fn evaluate_zero_trust_admission(
    policy: &ZeroTrustAdmissionPolicy,
    expected_drv_hash: [u8; 32],
    quarantined_builders: &BTreeSet<String>,
    attestations: &[PoolOutputAttestation],
) -> StoreAdmissionVerdict {
    let mut valid_by_builder: Vec<(&str, [u8; 32])> = Vec::new();
    let mut seen_builders: BTreeSet<String> = BTreeSet::new();

    for att in attestations {
        if !att.signature_verified {
            return StoreAdmissionVerdict::DeniedUnverifiedSignature {
                builder_key_id: att.builder_key_id.clone(),
            };
        }
        if att.drv_hash != expected_drv_hash {
            return StoreAdmissionVerdict::DeniedDerivationMismatch;
        }
        if quarantined_builders.contains(&att.builder_key_id) {
            return StoreAdmissionVerdict::DeniedUntrustedBuilder {
                builder_key_id: att.builder_key_id.clone(),
            };
        }
        if seen_builders.insert(att.builder_key_id.clone()) {
            valid_by_builder.push((att.builder_key_id.as_str(), att.output_digest));
        }
    }

    // Detect equivocation across all attestations before applying policy thresholds.
    if let Some((_, first_digest)) = valid_by_builder.first().copied()
        && valid_by_builder.iter().any(|(_, d)| *d != first_digest)
    {
        return StoreAdmissionVerdict::EquivocationQuarantined {
            conflicting_builders: seen_builders,
        };
    }

    match policy {
        ZeroTrustAdmissionPolicy::QuorumVerified {
            min_distinct_builders,
        } => {
            let required = usize::from((*min_distinct_builders).max(2));
            if valid_by_builder.len() < required {
                return StoreAdmissionVerdict::DeniedInsufficientQuorum {
                    observed: valid_by_builder.len(),
                    required,
                };
            }
            StoreAdmissionVerdict::Admitted {
                output_digest: valid_by_builder[0].1,
                attesting_builders: seen_builders,
            }
        }
        ZeroTrustAdmissionPolicy::TrustedFleetOnly {
            trusted_builder_keys,
        } => {
            if valid_by_builder.is_empty() {
                return StoreAdmissionVerdict::DeniedInsufficientQuorum {
                    observed: 0,
                    required: 1,
                };
            }
            for (builder, _) in &valid_by_builder {
                if !trusted_builder_keys.contains(*builder) {
                    return StoreAdmissionVerdict::DeniedUntrustedBuilder {
                        builder_key_id: (*builder).to_string(),
                    };
                }
            }
            StoreAdmissionVerdict::Admitted {
                output_digest: valid_by_builder[0].1,
                attesting_builders: seen_builders,
            }
        }
        ZeroTrustAdmissionPolicy::ReplayVerified {
            expected_replay_digest,
        } => {
            let Some((_, observed_digest)) = valid_by_builder.first().copied() else {
                return StoreAdmissionVerdict::DeniedInsufficientQuorum {
                    observed: 0,
                    required: 1,
                };
            };
            if observed_digest != *expected_replay_digest {
                return StoreAdmissionVerdict::DeniedReplayMismatch {
                    observed_digest,
                    expected_digest: *expected_replay_digest,
                };
            }
            StoreAdmissionVerdict::Admitted {
                output_digest: observed_digest,
                attesting_builders: seen_builders,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn wire_string_roundtrips_with_8_byte_padding_and_rejects_bad_padding() {
        for sample in ["", "a", "try", "x86_64-linux", "12345678", "123456789"] {
            let encoded = encode_wire_string(sample).expect("encode");
            assert_eq!(encoded.len() % WIRE_PADDING_BYTES, 0);
            let (decoded, consumed) = decode_wire_string(&encoded).expect("decode");
            assert_eq!(decoded, sample);
            assert_eq!(consumed, encoded.len());
        }

        let mut bad_pad = encode_wire_string("abc").expect("encode");
        *bad_pad.last_mut().expect("padding byte") = 1;
        assert_eq!(decode_wire_string(&bad_pad), Err(WireError::NonZeroPadding));

        let mut oversize = [0u8; 8];
        oversize.copy_from_slice(&((MAX_WIRE_STRING_BYTES as u64) + 1).to_le_bytes());
        assert_eq!(
            decode_wire_string(&oversize),
            Err(WireError::StringTooLarge)
        );
    }

    #[test]
    fn hook_routing_respects_local_static_pool_precedence_and_rewrites_substitutes() {
        assert_eq!(
            route_hook_question(
                HookPrefer::Here,
                true,
                StaticBuildersStatus::Nobody,
                PoolAnswer::Assigned {
                    builder_uri: "iroh://peer-a".to_string()
                }
            ),
            HookAction::Reply(HookReply::Decline)
        );
        assert_eq!(
            route_hook_question(
                HookPrefer::Pool,
                true,
                StaticBuildersStatus::Nobody,
                PoolAnswer::Assigned {
                    builder_uri: "iroh://peer-a".to_string()
                }
            ),
            HookAction::DelegatePoolPeer {
                builder_uri: "iroh://peer-a".to_string()
            }
        );
        assert_eq!(
            route_hook_question(
                HookPrefer::Here,
                false,
                StaticBuildersStatus::Busy,
                PoolAnswer::Nobody
            ),
            HookAction::Reply(HookReply::Postpone)
        );
        assert_eq!(HookReply::Accept.wire_line(), "# accept");
        assert_eq!(HookReply::Postpone.wire_line(), "# postpone");
        assert_eq!(HookReply::Decline.wire_line(), "# decline");

        let original = vec![
            (
                SETTING_BUILDERS.to_string(),
                "ssh-ng://old-host x86_64-linux".to_string(),
            ),
            (
                SETTING_BUILDERS_USE_SUBSTITUTES.to_string(),
                "false".to_string(),
            ),
            ("max-jobs".to_string(), "4".to_string()),
        ];
        let rewritten = rewrite_settings_for_peer(&original, "iroh://worker-42 x86_64-linux");
        assert_eq!(
            rewritten,
            vec![
                (
                    SETTING_BUILDERS.to_string(),
                    "iroh://worker-42 x86_64-linux".to_string()
                ),
                (
                    SETTING_BUILDERS_USE_SUBSTITUTES.to_string(),
                    "true".to_string()
                ),
                ("max-jobs".to_string(), "4".to_string()),
            ]
        );
    }

    #[test]
    fn zero_trust_admission_requires_quorum_and_quarantines_equivocation() {
        let drv = [0x11u8; 32];
        let digest_a = [0xAAu8; 32];
        let digest_b = [0xBBu8; 32];
        let policy = ZeroTrustAdmissionPolicy::QuorumVerified {
            min_distinct_builders: 2,
        };
        let empty_quarantine = BTreeSet::new();

        // Single attestation fails closed under 2-of-2 quorum.
        let one = [PoolOutputAttestation {
            builder_key_id: "aspen3".to_string(),
            drv_hash: drv,
            output_digest: digest_a,
            signature_verified: true,
        }];
        assert_eq!(
            evaluate_zero_trust_admission(&policy, drv, &empty_quarantine, &one),
            StoreAdmissionVerdict::DeniedInsufficientQuorum {
                observed: 1,
                required: 2
            }
        );

        // Two distinct builders agreeing bit-for-bit succeed.
        let quorum_ok = [
            one[0].clone(),
            PoolOutputAttestation {
                builder_key_id: "leviathan".to_string(),
                drv_hash: drv,
                output_digest: digest_a,
                signature_verified: true,
            },
        ];
        assert_eq!(
            evaluate_zero_trust_admission(&policy, drv, &empty_quarantine, &quorum_ok),
            StoreAdmissionVerdict::Admitted {
                output_digest: digest_a,
                attesting_builders: BTreeSet::from([
                    "aspen3".to_string(),
                    "leviathan".to_string()
                ]),
            }
        );

        // Conflicting output digests trigger equivocation quarantine fail-closed.
        let equivocating = [
            one[0].clone(),
            PoolOutputAttestation {
                builder_key_id: "rogue-peer".to_string(),
                drv_hash: drv,
                output_digest: digest_b,
                signature_verified: true,
            },
        ];
        assert_eq!(
            evaluate_zero_trust_admission(&policy, drv, &empty_quarantine, &equivocating),
            StoreAdmissionVerdict::EquivocationQuarantined {
                conflicting_builders: BTreeSet::from([
                    "aspen3".to_string(),
                    "rogue-peer".to_string()
                ]),
            }
        );

        // Unverified signature fails closed immediately.
        let unverified = [PoolOutputAttestation {
            builder_key_id: "unsigned".to_string(),
            drv_hash: drv,
            output_digest: digest_a,
            signature_verified: false,
        }];
        assert_eq!(
            evaluate_zero_trust_admission(&policy, drv, &empty_quarantine, &unverified),
            StoreAdmissionVerdict::DeniedUnverifiedSignature {
                builder_key_id: "unsigned".to_string()
            }
        );

        // Trusted-fleet policy rejects unknown peers fail-closed.
        let fleet_policy = ZeroTrustAdmissionPolicy::TrustedFleetOnly {
            trusted_builder_keys: BTreeSet::from(["aspen3".to_string()]),
        };
        assert_eq!(
            evaluate_zero_trust_admission(&fleet_policy, drv, &empty_quarantine, &quorum_ok),
            StoreAdmissionVerdict::DeniedUntrustedBuilder {
                builder_key_id: "leviathan".to_string()
            }
        );
    }
}
