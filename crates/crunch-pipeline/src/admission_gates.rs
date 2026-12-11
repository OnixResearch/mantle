#![forbid(unsafe_code)]
//! Pipeline-to-build admission gates enforced before any builder worker or sandbox spawns.
//!
//! Wires `crunch_glue::capabilities::CapabilityPolicy` at the `crunch-pipeline` boundary
//! and re-exports `crunch-build`'s quorum promotion and ABI early-cutoff planners so
//! callers have a single fail-closed gate surface.

pub use crunch_build::admission_gates::AbiInterfaceDigest;
pub use crunch_build::admission_gates::AbiInterfaceKind;
pub use crunch_build::admission_gates::BuildGateRejection;
pub use crunch_build::admission_gates::BuilderBuildReceipt;
pub use crunch_build::admission_gates::CapabilityBuildMode;
pub use crunch_build::admission_gates::CapabilityRejectionCode;
pub use crunch_build::admission_gates::DigestBytes;
pub use crunch_build::admission_gates::DownstreamBuildNode;
pub use crunch_build::admission_gates::DownstreamConsumerKind;
pub use crunch_build::admission_gates::DownstreamInvalidationPlan;
pub use crunch_build::admission_gates::EarlyCutoffDecision;
pub use crunch_build::admission_gates::MAX_DOWNSTREAM_CONSUMERS;
pub use crunch_build::admission_gates::QuorumCachePromotion;
pub use crunch_build::admission_gates::QuorumError;
pub use crunch_build::admission_gates::QuorumPolicy;
pub use crunch_build::admission_gates::UnitBuildDigests;
pub use crunch_build::admission_gates::UnitDigestTransition;
pub use crunch_build::admission_gates::evaluate_remote_quorum_promotion;
pub use crunch_build::admission_gates::plan_downstream_invalidation;
pub use crunch_glue::capabilities::CapabilityPolicy;
pub use crunch_glue::capabilities::CapabilityProfile;
pub use crunch_glue::capabilities::CapabilityViolation;
pub use crunch_glue::capabilities::GpuVendor;
pub use crunch_glue::capabilities::HardwareCap;
pub use crunch_glue::capabilities::NetworkCap;
pub use crunch_glue::capabilities::SandboxCap;
pub use crunch_glue::capabilities::VaultMountMode;
pub use crunch_glue::capabilities::VaultSecretCap;

/// Enforce pre-sandbox capability policy before any builder worker or sandbox spawns.
///
/// Delegates to [`CapabilityPolicy::enforce_for_build`] and converts any fail-closed
/// [`CapabilityViolation`] into a structured [`BuildGateRejection::CapabilityDenied`].
///
/// - When `is_fixed_output` is `false` (strict hermetic build): rejects any network capability
///   other than `NetworkCap::None`, any `SandboxCap::DevicePassthrough`, any non-CPU `HardwareCap`,
///   and any `vault_secrets` mount.
/// - When `is_fixed_output` is `true` (fixed-output fetch): permits `NetworkCap::None` or validated
///   `NetworkCap::FixedOutputOnly` with concrete non-wildcard hosts, while still rejecting
///   `NetworkCap::LoopbackOnly`, device passthrough, non-CPU hardware, and vault secrets.
pub fn enforce_pre_sandbox_capabilities(
    profile: &CapabilityProfile,
    is_fixed_output: bool,
) -> Result<(), BuildGateRejection> {
    let mode = build_mode_for_flag(is_fixed_output);
    match CapabilityPolicy::enforce_for_build(profile, is_fixed_output) {
        Ok(()) => {
            debug_assert!(profile.vault_secrets.is_empty(), "admitted build must not request vault secrets");
            debug_assert!(
                matches!(profile.sandbox, SandboxCap::StrictHermetic),
                "admitted build must enforce strict hermetic sandbox"
            );
            Ok(())
        }
        Err(violation) => Err(map_capability_violation(mode, &violation)),
    }
}

/// Deserialize a Nickel 1.18 capability profile JSON payload and enforce pre-sandbox
/// build capabilities fail-closed before any builder worker spawns.
pub fn enforce_pre_sandbox_capabilities_json(
    profile_json: &str,
    is_fixed_output: bool,
) -> Result<CapabilityProfile, BuildGateRejection> {
    let mode = build_mode_for_flag(is_fixed_output);
    if profile_json.is_empty() {
        return Err(BuildGateRejection::CapabilityDenied {
            mode,
            code: CapabilityRejectionCode::InvalidProfile,
            detail: "capability profile JSON payload must not be empty".to_string(),
        });
    }
    let profile = CapabilityProfile::from_json_str(profile_json).map_err(|err| map_capability_violation(mode, &err))?;
    enforce_pre_sandbox_capabilities(&profile, is_fixed_output)?;
    debug_assert!(profile.validate().is_ok(), "admitted capability profile must remain valid");
    Ok(profile)
}

fn build_mode_for_flag(is_fixed_output: bool) -> CapabilityBuildMode {
    if is_fixed_output {
        CapabilityBuildMode::FixedOutput
    } else {
        CapabilityBuildMode::Hermetic
    }
}

fn map_capability_violation(mode: CapabilityBuildMode, violation: &CapabilityViolation) -> BuildGateRejection {
    let code = classify_capability_violation(violation);
    let detail = violation.to_string();
    assert!(!detail.is_empty(), "capability violation display text must not be empty");
    BuildGateRejection::CapabilityDenied { mode, code, detail }
}

fn classify_capability_violation(violation: &CapabilityViolation) -> CapabilityRejectionCode {
    match violation {
        CapabilityViolation::Deserialization(_)
        | CapabilityViolation::InvalidAllowedHost { .. }
        | CapabilityViolation::InvalidAllowedHostsList(_)
        | CapabilityViolation::InvalidDevicePath { .. }
        | CapabilityViolation::InvalidDeviceList(_)
        | CapabilityViolation::InvalidSecretId { .. }
        | CapabilityViolation::InvalidUnitName { .. }
        | CapabilityViolation::DuplicateSecretId(_)
        | CapabilityViolation::TooManyVaultSecrets { .. } => CapabilityRejectionCode::InvalidProfile,
        CapabilityViolation::HermeticNetworkForbidden { .. } | CapabilityViolation::FodNetworkForbidden { .. } => {
            CapabilityRejectionCode::NetworkForbidden
        }
        CapabilityViolation::UnauthorizedDevicePassthrough { .. } => {
            CapabilityRejectionCode::UnauthorizedDevicePassthrough
        }
        CapabilityViolation::HermeticHardwareForbidden { .. } => CapabilityRejectionCode::HardwareForbidden,
        CapabilityViolation::HermeticVaultSecretsForbidden { .. } => CapabilityRejectionCode::VaultSecretsForbidden,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_sandbox_gate_admits_strict_hermetic_default_profile() {
        let profile = CapabilityProfile::default();
        assert!(enforce_pre_sandbox_capabilities(&profile, false).is_ok());
        assert!(enforce_pre_sandbox_capabilities(&profile, true).is_ok());
    }

    #[test]
    fn pre_sandbox_gate_admits_fod_allowlisted_hosts_and_rejects_same_profile_for_hermetic_build() {
        let fod_profile = CapabilityProfile {
            network: NetworkCap::FixedOutputOnly {
                allowed_hosts: vec!["cache.nixos.org".to_string(), "releases.nixos.org:443".to_string()],
            },
            sandbox: SandboxCap::StrictHermetic,
            hardware: HardwareCap::CpuOnly,
            vault_secrets: Vec::new(),
        };

        assert!(enforce_pre_sandbox_capabilities(&fod_profile, true).is_ok());

        let rejection = enforce_pre_sandbox_capabilities(&fod_profile, false).unwrap_err();
        match rejection {
            BuildGateRejection::CapabilityDenied { mode, code, detail } => {
                assert_eq!(mode, CapabilityBuildMode::Hermetic);
                assert_eq!(code, CapabilityRejectionCode::NetworkForbidden);
                assert!(detail.contains("FixedOutputOnly"));
            }
            other => panic!("expected CapabilityDenied, got {other:?}"),
        }
    }

    #[test]
    fn pre_sandbox_gate_rejects_wildcard_fod_hosts_and_loopback_network() {
        let wildcard_fod = CapabilityProfile {
            network: NetworkCap::FixedOutputOnly {
                allowed_hosts: vec!["*.github.com".to_string()],
            },
            ..CapabilityProfile::default()
        };
        let wildcard_err = enforce_pre_sandbox_capabilities(&wildcard_fod, true).unwrap_err();
        match wildcard_err {
            BuildGateRejection::CapabilityDenied { mode, code, detail } => {
                assert_eq!(mode, CapabilityBuildMode::FixedOutput);
                assert_eq!(code, CapabilityRejectionCode::InvalidProfile);
                assert!(detail.contains("wildcard"));
            }
            other => panic!("expected CapabilityDenied, got {other:?}"),
        }

        let loopback = CapabilityProfile {
            network: NetworkCap::LoopbackOnly,
            ..CapabilityProfile::default()
        };
        let loopback_err = enforce_pre_sandbox_capabilities(&loopback, true).unwrap_err();
        match loopback_err {
            BuildGateRejection::CapabilityDenied { mode, code, detail } => {
                assert_eq!(mode, CapabilityBuildMode::FixedOutput);
                assert_eq!(code, CapabilityRejectionCode::NetworkForbidden);
                assert!(detail.contains("LoopbackOnly"));
            }
            other => panic!("expected CapabilityDenied, got {other:?}"),
        }
    }

    #[test]
    fn pre_sandbox_gate_rejects_unauthorized_device_passthrough_and_hardware() {
        let device_profile = CapabilityProfile {
            sandbox: SandboxCap::DevicePassthrough {
                devices: vec!["/dev/dri/renderD128".to_string()],
            },
            ..CapabilityProfile::default()
        };
        for is_fixed_output in [false, true] {
            let err = enforce_pre_sandbox_capabilities(&device_profile, is_fixed_output).unwrap_err();
            match err {
                BuildGateRejection::CapabilityDenied { code, detail, .. } => {
                    assert_eq!(code, CapabilityRejectionCode::UnauthorizedDevicePassthrough);
                    assert!(detail.contains("/dev/dri/renderD128"));
                }
                other => panic!("expected CapabilityDenied, got {other:?}"),
            }
        }

        let gpu_profile = CapabilityProfile {
            hardware: HardwareCap::Gpu { vendor: GpuVendor::Amd },
            ..CapabilityProfile::default()
        };
        let gpu_err = enforce_pre_sandbox_capabilities(&gpu_profile, false).unwrap_err();
        match gpu_err {
            BuildGateRejection::CapabilityDenied { mode, code, detail } => {
                assert_eq!(mode, CapabilityBuildMode::Hermetic);
                assert_eq!(code, CapabilityRejectionCode::HardwareForbidden);
                assert!(detail.contains("Gpu"));
            }
            other => panic!("expected CapabilityDenied, got {other:?}"),
        }
    }

    #[test]
    fn pre_sandbox_gate_rejects_vault_secret_mounts_before_worker_spawn() {
        let secret_profile = CapabilityProfile {
            vault_secrets: vec![VaultSecretCap {
                secret_id: "build/signing-key".to_string(),
                unit: "mantle-builder".to_string(),
                mount_mode: VaultMountMode::SocketEphemeral,
            }],
            ..CapabilityProfile::default()
        };

        for is_fixed_output in [false, true] {
            let err = enforce_pre_sandbox_capabilities(&secret_profile, is_fixed_output).unwrap_err();
            match err {
                BuildGateRejection::CapabilityDenied { code, detail, .. } => {
                    assert_eq!(code, CapabilityRejectionCode::VaultSecretsForbidden);
                    assert!(detail.contains("vault secret"));
                }
                other => panic!("expected CapabilityDenied, got {other:?}"),
            }
        }
    }

    #[test]
    fn pre_sandbox_gate_json_boundary_enforces_contracts_and_rejects_plaintext_secrets() {
        let valid_fod_json = r#"{
            "network": { "FixedOutputOnly": { "allowed_hosts": ["tarballs.nixos.org"] } },
            "sandbox": "StrictHermetic",
            "hardware": "CpuOnly",
            "vault_secrets": []
        }"#;
        let parsed = enforce_pre_sandbox_capabilities_json(valid_fod_json, true).unwrap();
        assert_eq!(parsed.network, NetworkCap::FixedOutputOnly {
            allowed_hosts: vec!["tarballs.nixos.org".to_string()],
        });

        let plaintext_secret_json = r#"{
            "network": "None",
            "sandbox": "StrictHermetic",
            "hardware": "CpuOnly",
            "vault_secrets": [{
                "secret_id": "prod/token",
                "unit": "builder",
                "mount_mode": "PlaintextDisk"
            }]
        }"#;
        let err = enforce_pre_sandbox_capabilities_json(plaintext_secret_json, false).unwrap_err();
        match err {
            BuildGateRejection::CapabilityDenied { mode, code, detail } => {
                assert_eq!(mode, CapabilityBuildMode::Hermetic);
                assert_eq!(code, CapabilityRejectionCode::InvalidProfile);
                assert!(detail.contains("SocketEphemeral"));
            }
            other => panic!("expected CapabilityDenied, got {other:?}"),
        }

        let empty_err = enforce_pre_sandbox_capabilities_json("", false).unwrap_err();
        match empty_err {
            BuildGateRejection::CapabilityDenied { code, .. } => {
                assert_eq!(code, CapabilityRejectionCode::InvalidProfile);
            }
            other => panic!("expected CapabilityDenied, got {other:?}"),
        }
    }

    #[test]
    fn pipeline_gate_surface_wires_capability_and_early_cutoff_end_to_end() {
        let profile = CapabilityProfile::default();
        enforce_pre_sandbox_capabilities(&profile, false).unwrap();

        let shared_abi =
            AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"pub fn render() -> u32;");
        let transition = UnitDigestTransition {
            previous: UnitBuildDigests::new([0x10; 32], Some(shared_abi)),
            current: UnitBuildDigests::new([0x20; 32], Some(shared_abi)),
        };
        let nodes = vec![
            DownstreamBuildNode {
                node_id: "compile-ui".to_string(),
                consumer_kind: DownstreamConsumerKind::AbiCompileOnly,
            },
            DownstreamBuildNode {
                node_id: "link-cli".to_string(),
                consumer_kind: DownstreamConsumerKind::FinalLinkConsumer,
            },
        ];

        let plan = plan_downstream_invalidation(&transition, &nodes).unwrap();
        assert_eq!(plan.decision, EarlyCutoffDecision::AbiEquivalentCutoff);
        assert_eq!(plan.skip_nodes, vec!["compile-ui".to_string()]);
        assert_eq!(plan.rebuild_nodes, vec!["link-cli".to_string()]);
    }
}
