#![forbid(unsafe_code)]
#![feature(register_tool)]
#![register_tool(tigerstyle)]
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

pub const PORTABLE_CLIENT_PLAN_SCHEMA: &str = "mantle-portable-client-plan-v1";
pub const PLATFORM_PROFILE_SCHEMA: &str = "mantle-platform-support-profile-v1";
pub const ROOT_COMMAND_COUNT: usize = 48;
pub const PAYLOAD_KIND_COUNT_MAX: usize = 8;
pub const STORE_PREFIX_BYTES_MAX: usize = 256;
pub const PLATFORM_LABEL_BYTES_MAX: usize = 64;
pub const FRONTEND_PAYLOAD_KINDS: [&str; 4] = [
    "derivation-facts",
    "policy-identity",
    "source-object-reference",
    "upload-plan",
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlatformFamily {
    Linux,
    Darwin,
    Windows,
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandRole {
    PortableClient,
    PortableRemoteBuild,
    RemoteMixed,
    LinuxLocalExecutor,
    LinuxWorkerServer,
    Bootstrap,
    Proof,
    Internal,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CommandEffects {
    pub reads_files: bool,
    pub writes_files: bool,
    pub uses_network: bool,
    pub starts_processes: bool,
    pub requires_trust_material: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandProfile {
    pub root: &'static str,
    pub role: CommandRole,
    pub effects: CommandEffects,
}

const READ_ONLY: CommandEffects = CommandEffects {
    reads_files: true,
    writes_files: false,
    uses_network: false,
    starts_processes: false,
    requires_trust_material: false,
};
const LOCAL_FILE_IO: CommandEffects = CommandEffects {
    reads_files: true,
    writes_files: true,
    uses_network: false,
    starts_processes: false,
    requires_trust_material: false,
};
const WORKFLOW_IO: CommandEffects = CommandEffects {
    reads_files: true,
    writes_files: true,
    uses_network: false,
    starts_processes: true,
    requires_trust_material: false,
};
const PORTABLE_IO: CommandEffects = CommandEffects {
    reads_files: true,
    writes_files: true,
    uses_network: true,
    starts_processes: false,
    requires_trust_material: true,
};
const PIN_IO: CommandEffects = CommandEffects {
    reads_files: true,
    writes_files: true,
    uses_network: true,
    starts_processes: false,
    requires_trust_material: false,
};
const LOCAL_EXECUTION: CommandEffects = CommandEffects {
    reads_files: true,
    writes_files: true,
    uses_network: true,
    starts_processes: true,
    requires_trust_material: false,
};
const INTERNAL_EFFECTS: CommandEffects = CommandEffects {
    reads_files: true,
    writes_files: true,
    uses_network: false,
    starts_processes: true,
    requires_trust_material: true,
};

pub const COMMAND_PROFILES: [CommandProfile; ROOT_COMMAND_COUNT] = [
    profile("build", CommandRole::PortableRemoteBuild, PORTABLE_IO),
    profile("wasm-component", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("doctor", CommandRole::PortableClient, READ_ONLY),
    profile("__operator-contract", CommandRole::Internal, READ_ONLY),
    profile("import", CommandRole::PortableClient, PORTABLE_IO),
    profile("filegen", CommandRole::PortableClient, PORTABLE_IO),
    profile("graph", CommandRole::PortableClient, READ_ONLY),
    profile("why", CommandRole::PortableClient, READ_ONLY),
    profile("dependents", CommandRole::PortableClient, READ_ONLY),
    profile("refactor", CommandRole::PortableClient, PORTABLE_IO),
    profile("transcript", CommandRole::Proof, LOCAL_EXECUTION),
    profile("stage0-inventory", CommandRole::Bootstrap, LOCAL_EXECUTION),
    profile("nix-free-demo", CommandRole::Proof, LOCAL_EXECUTION),
    profile("foreign-import", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("mantlepkgs", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("profile", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("test", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("cargo-build-bundle", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("eval", CommandRole::PortableClient, READ_ONLY),
    profile("export", CommandRole::PortableClient, PORTABLE_IO),
    profile("bootstrap", CommandRole::Bootstrap, LOCAL_EXECUTION),
    profile("bootstrap-pin", CommandRole::PortableClient, PIN_IO),
    profile("log", CommandRole::PortableClient, READ_ONLY),
    profile("store", CommandRole::PortableClient, PORTABLE_IO),
    profile("source", CommandRole::PortableClient, PORTABLE_IO),
    profile("receipt", CommandRole::PortableClient, PORTABLE_IO),
    profile("remote", CommandRole::RemoteMixed, PORTABLE_IO),
    profile("nix-gateway", CommandRole::LinuxWorkerServer, PORTABLE_IO),
    profile("__remote-secret-worker", CommandRole::LinuxWorkerServer, INTERNAL_EFFECTS),
    profile("artifact", CommandRole::PortableClient, PORTABLE_IO),
    profile("attest", CommandRole::PortableClient, PORTABLE_IO),
    profile("release", CommandRole::Proof, LOCAL_EXECUTION),
    profile("init", CommandRole::PortableClient, PORTABLE_IO),
    profile("check", CommandRole::PortableClient, READ_ONLY),
    profile("show", CommandRole::PortableClient, READ_ONLY),
    profile("refresh", CommandRole::PortableClient, PORTABLE_IO),
    profile("list-stale", CommandRole::PortableClient, READ_ONLY),
    profile("upgrade", CommandRole::PortableClient, PORTABLE_IO),
    profile("self-build", CommandRole::Proof, LOCAL_EXECUTION),
    profile("rust-cache", CommandRole::LinuxWorkerServer, LOCAL_EXECUTION),
    profile("rust-plan", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("shell", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("develop", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("run", CommandRole::LinuxLocalExecutor, LOCAL_EXECUTION),
    profile("sbom", CommandRole::PortableClient, LOCAL_FILE_IO),
    profile("workflow", CommandRole::PortableClient, WORKFLOW_IO),
    profile("home", CommandRole::PortableClient, WORKFLOW_IO),
    profile("wrap", CommandRole::PortableClient, WORKFLOW_IO),
];

const fn profile(root: &'static str, role: CommandRole, effects: CommandEffects) -> CommandProfile {
    CommandProfile { root, role, effects }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdmissionFacts {
    pub remote_route_selected: bool,
    pub remote_operation_is_client: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AdmissionBlocker {
    pub code: &'static str,
    pub command_root: String,
    pub detail: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CommandAdmission {
    pub schema: &'static str,
    pub command_root: String,
    pub client_platform: PlatformFamily,
    pub local_executor_allowed: bool,
    pub remote_route_required: bool,
}

pub fn find_command_profile(root: &str) -> Option<CommandProfile> {
    COMMAND_PROFILES.iter().copied().find(|profile| profile.root == root)
}

pub fn admit_command(
    client_platform: PlatformFamily,
    root: &str,
    facts: AdmissionFacts,
) -> Result<CommandAdmission, AdmissionBlocker> {
    debug_assert!(!COMMAND_PROFILES.is_empty());
    debug_assert!(!PORTABLE_CLIENT_PLAN_SCHEMA.is_empty());
    let Some(profile) = find_command_profile(root) else {
        return Err(blocker(BlockerSpec {
            code: "portable-command-unclassified",
            root,
            detail: "command has no reviewed platform profile",
        }));
    };
    if client_platform == PlatformFamily::Linux {
        return Ok(admission(root, ExecutionRoute::Local, client_platform));
    }
    if client_platform == PlatformFamily::Other {
        return Err(blocker(BlockerSpec {
            code: "portable-client-platform-unsupported",
            root,
            detail: "the client platform is outside the reviewed Linux, Darwin, and Windows matrix",
        }));
    }
    match profile.role {
        CommandRole::PortableClient | CommandRole::Internal => {
            Ok(admission(root, ExecutionRoute::ClientOnly, client_platform))
        }
        CommandRole::PortableRemoteBuild if facts.remote_route_selected => {
            Ok(admission(root, ExecutionRoute::RemoteRequired, client_platform))
        }
        CommandRole::PortableRemoteBuild => Err(blocker(BlockerSpec {
            code: "portable-remote-route-required",
            root,
            detail: "select an admitted remote builder; local execution is unavailable on this client platform",
        })),
        CommandRole::RemoteMixed if facts.remote_operation_is_client => {
            Ok(admission(root, ExecutionRoute::ClientOnly, client_platform))
        }
        CommandRole::RemoteMixed => Err(blocker(BlockerSpec {
            code: "portable-worker-server-unsupported",
            root,
            detail: "the selected remote operation requires a Linux worker or server",
        })),
        CommandRole::LinuxLocalExecutor => Err(blocker(BlockerSpec {
            code: "portable-local-executor-unsupported",
            root,
            detail: "the command requires the Linux local executor",
        })),
        CommandRole::LinuxWorkerServer => Err(blocker(BlockerSpec {
            code: "portable-worker-server-unsupported",
            root,
            detail: "the command requires a Linux worker or server",
        })),
        CommandRole::Bootstrap => Err(blocker(BlockerSpec {
            code: "portable-bootstrap-unsupported",
            root,
            detail: "bootstrap execution is outside the portable client boundary",
        })),
        CommandRole::Proof => Err(blocker(BlockerSpec {
            code: "portable-proof-unsupported",
            root,
            detail: "proof execution is outside the portable client boundary",
        })),
    }
}

#[derive(Clone, Copy)]
enum ExecutionRoute {
    Local,
    ClientOnly,
    RemoteRequired,
}

fn admission(root: &str, route: ExecutionRoute, client_platform: PlatformFamily) -> CommandAdmission {
    let (local_executor_allowed, remote_route_required) = match route {
        ExecutionRoute::Local => (true, false),
        ExecutionRoute::ClientOnly => (false, false),
        ExecutionRoute::RemoteRequired => (false, true),
    };
    CommandAdmission {
        schema: PORTABLE_CLIENT_PLAN_SCHEMA,
        command_root: root.to_string(),
        client_platform,
        local_executor_allowed,
        remote_route_required,
    }
}

struct BlockerSpec<'a> {
    code: &'static str,
    root: &'a str,
    detail: &'static str,
}

fn blocker(spec: BlockerSpec<'_>) -> AdmissionBlocker {
    AdmissionBlocker {
        code: spec.code,
        command_root: spec.root.to_string(),
        detail: spec.detail,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortableBuildFacts<'a> {
    pub client_platform: &'a str,
    pub target_platform: &'a str,
    pub store_prefix: &'a str,
    pub remote_capability_id: Option<&'a str>,
    pub trusted_builder_key_count: u32,
    pub payload_kinds: &'a [&'a str],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PortableBuildPlan {
    pub schema: &'static str,
    pub client_platform: String,
    pub target_platform: String,
    pub store_prefix: String,
    pub remote_capability_id: String,
    pub payload_kinds: Vec<String>,
    pub materialize_output: bool,
}

pub fn plan_portable_build(facts: PortableBuildFacts<'_>) -> Result<PortableBuildPlan, AdmissionBlocker> {
    const {
        assert!(STORE_PREFIX_BYTES_MAX > 0);
        assert!(PAYLOAD_KIND_COUNT_MAX > 0);
    }
    validate_label(PlatformLabelKind::Client, facts.client_platform)?;
    validate_label(PlatformLabelKind::Target, facts.target_platform)?;
    if !facts.store_prefix.starts_with('/') || facts.store_prefix.len() > STORE_PREFIX_BYTES_MAX {
        return Err(blocker(BlockerSpec {
            code: "portable-store-prefix-invalid",
            root: "build",
            detail: "the logical store prefix must be absolute and within its size bound",
        }));
    }
    let Some(capability_id) = facts.remote_capability_id.filter(|value| !value.is_empty()) else {
        return Err(blocker(BlockerSpec {
            code: "portable-remote-capability-required",
            root: "build",
            detail: "the remote route must bind one admitted capability identity",
        }));
    };
    if facts.trusted_builder_key_count == 0 {
        return Err(blocker(BlockerSpec {
            code: "portable-builder-trust-required",
            root: "build",
            detail: "at least one trusted remote builder key is required",
        }));
    }
    if facts.payload_kinds.is_empty() || facts.payload_kinds.len() > PAYLOAD_KIND_COUNT_MAX {
        return Err(blocker(BlockerSpec {
            code: "portable-payload-count-invalid",
            root: "build",
            detail: "frontend-neutral payload kinds must be nonempty and within the bounded count",
        }));
    }
    let mut payload_kinds = Vec::with_capacity(facts.payload_kinds.len());
    for kind in facts.payload_kinds {
        if !FRONTEND_PAYLOAD_KINDS.contains(kind) {
            return Err(blocker(BlockerSpec {
                code: "portable-raw-frontend-payload-rejected",
                root: "build",
                detail: "only concrete frontend-neutral payload kinds can cross the remote boundary",
            }));
        }
        payload_kinds.push((*kind).to_string());
    }
    payload_kinds.sort();
    payload_kinds.dedup();
    Ok(PortableBuildPlan {
        schema: PORTABLE_CLIENT_PLAN_SCHEMA,
        client_platform: facts.client_platform.to_string(),
        target_platform: facts.target_platform.to_string(),
        store_prefix: facts.store_prefix.to_string(),
        remote_capability_id: capability_id.to_string(),
        payload_kinds,
        materialize_output: true,
    })
}

#[derive(Clone, Copy)]
enum PlatformLabelKind {
    Client,
    Target,
}

fn validate_label(kind: PlatformLabelKind, value: &str) -> Result<(), AdmissionBlocker> {
    if value.is_empty() || value.len() > PLATFORM_LABEL_BYTES_MAX {
        return Err(blocker(BlockerSpec {
            code: "portable-platform-label-invalid",
            root: "build",
            detail: match kind {
                PlatformLabelKind::Client => "the client platform label is invalid",
                PlatformLabelKind::Target => "the target platform label is invalid",
            },
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRUSTED_KEY_COUNT: u32 = 1;

    #[test]
    fn darwin_remote_build_is_admitted_without_local_execution() {
        let admission = admit_command(PlatformFamily::Darwin, "build", AdmissionFacts {
            remote_route_selected: true,
            remote_operation_is_client: false,
        })
        .expect("remote build must be admitted");
        assert!(!admission.local_executor_allowed);
        assert!(admission.remote_route_required);
    }

    #[test]
    fn darwin_local_build_is_rejected_before_execution() {
        let blocker = admit_command(PlatformFamily::Darwin, "build", AdmissionFacts {
            remote_route_selected: false,
            remote_operation_is_client: false,
        })
        .expect_err("local build must be rejected");
        assert_eq!(blocker.code, "portable-remote-route-required");
        assert_eq!(blocker.command_root, "build");
    }

    #[test]
    fn private_nix_gateway_never_becomes_a_portable_remote_client() {
        let no_remote_route = AdmissionFacts {
            remote_route_selected: false,
            remote_operation_is_client: false,
        };
        let linux = admit_command(PlatformFamily::Linux, "nix-gateway", no_remote_route)
            .expect("private Unix listener is a Linux worker service");
        assert!(linux.local_executor_allowed);
        let profile = find_command_profile("nix-gateway").unwrap();
        assert_eq!(profile.role, CommandRole::LinuxWorkerServer);
        assert!(profile.effects.requires_trust_material);

        for platform in [PlatformFamily::Darwin, PlatformFamily::Windows, PlatformFamily::Other] {
            let blocker = admit_command(platform, "nix-gateway", AdmissionFacts {
                remote_route_selected: true,
                remote_operation_is_client: true,
            })
            .expect_err("client route flags cannot authorize a worker service");
            assert_eq!(blocker.command_root, "nix-gateway");
            assert!(matches!(
                blocker.code,
                "portable-worker-server-unsupported" | "portable-client-platform-unsupported",
            ));
        }
        assert!(
            admit_command(PlatformFamily::Darwin, "remote", AdmissionFacts {
                remote_route_selected: false,
                remote_operation_is_client: true,
            })
            .is_ok(),
            "existing portable remote-client route must remain admitted"
        );
    }

    #[test]
    fn command_inventory_is_complete_and_unique() {
        assert_eq!(COMMAND_PROFILES.len(), ROOT_COMMAND_COUNT);
        for (index, profile) in COMMAND_PROFILES.iter().enumerate() {
            assert!(!profile.root.is_empty());
            assert!(!COMMAND_PROFILES[..index].iter().any(|prior| prior.root == profile.root));
        }
    }

    #[test]
    fn portable_plan_keeps_client_and_target_platforms_separate() {
        let plan = plan_portable_build(PortableBuildFacts {
            client_platform: "aarch64-darwin",
            target_platform: "x86_64-linux",
            store_prefix: "/mantle/store",
            remote_capability_id: Some("builder-v1"),
            trusted_builder_key_count: TRUSTED_KEY_COUNT,
            payload_kinds: &FRONTEND_PAYLOAD_KINDS,
        })
        .expect("portable plan must be valid");
        assert_eq!(plan.client_platform, "aarch64-darwin");
        assert_eq!(plan.target_platform, "x86_64-linux");
        assert_eq!(plan.store_prefix, "/mantle/store");
        assert!(plan.materialize_output);
    }

    #[test]
    fn raw_frontend_payload_is_rejected() {
        let blocker = plan_portable_build(PortableBuildFacts {
            client_platform: "x86_64-darwin",
            target_platform: "aarch64-linux",
            store_prefix: "/portable/store",
            remote_capability_id: Some("builder-v1"),
            trusted_builder_key_count: TRUSTED_KEY_COUNT,
            payload_kinds: &["nickel-source"],
        })
        .expect_err("raw frontend payload must be rejected");
        assert_eq!(blocker.code, "portable-raw-frontend-payload-rejected");
        assert!(blocker.detail.contains("frontend-neutral"));
    }

    #[test]
    fn portable_plan_requires_remote_capability_and_trust() {
        let missing_capability = plan_portable_build(PortableBuildFacts {
            client_platform: "aarch64-darwin",
            target_platform: "x86_64-linux",
            store_prefix: "/mantle/store",
            remote_capability_id: None,
            trusted_builder_key_count: TRUSTED_KEY_COUNT,
            payload_kinds: &["derivation-facts"],
        })
        .expect_err("remote capability must be required");
        assert_eq!(missing_capability.code, "portable-remote-capability-required");
        assert!(missing_capability.detail.contains("capability"));

        let missing_trust = plan_portable_build(PortableBuildFacts {
            client_platform: "aarch64-darwin",
            target_platform: "x86_64-linux",
            store_prefix: "/mantle/store",
            remote_capability_id: Some("builder-v1"),
            trusted_builder_key_count: 0,
            payload_kinds: &["derivation-facts"],
        })
        .expect_err("trusted builder key must be required");
        assert_eq!(missing_trust.code, "portable-builder-trust-required");
        assert!(missing_trust.detail.contains("trusted"));
    }

    #[test]
    fn portable_plan_has_no_fixed_nix_store_assumption() {
        let plan = plan_portable_build(PortableBuildFacts {
            client_platform: "x86_64-darwin",
            target_platform: "x86_64-linux",
            store_prefix: "/custom/store",
            remote_capability_id: Some("builder-v1"),
            trusted_builder_key_count: TRUSTED_KEY_COUNT,
            payload_kinds: &["derivation-facts", "upload-plan"],
        })
        .expect("custom store prefix must be accepted");
        assert_eq!(plan.store_prefix, "/custom/store");
        assert!(plan.store_prefix.starts_with('/'));
    }

    #[test]
    fn windows_remote_build_is_admitted_without_local_execution() {
        let admission = admit_command(PlatformFamily::Windows, "build", AdmissionFacts {
            remote_route_selected: true,
            remote_operation_is_client: false,
        })
        .expect("Windows remote build must be admitted");
        assert_eq!(admission.client_platform, PlatformFamily::Windows);
        assert!(!admission.local_executor_allowed);
        assert!(admission.remote_route_required);
    }

    #[test]
    fn windows_local_build_and_linux_only_commands_are_gated_cleanly() {
        let local_build = admit_command(PlatformFamily::Windows, "build", AdmissionFacts {
            remote_route_selected: false,
            remote_operation_is_client: false,
        })
        .expect_err("Windows local build must require a remote builder");
        assert_eq!(local_build.code, "portable-remote-route-required");
        assert_eq!(local_build.command_root, "build");
        assert!(local_build.detail.contains("remote builder"));

        for local_cmd in ["shell", "develop", "run", "test", "mantlepkgs", "rust-plan"] {
            let blocker = admit_command(PlatformFamily::Windows, local_cmd, AdmissionFacts {
                remote_route_selected: true,
                remote_operation_is_client: true,
            })
            .expect_err("Linux local executor command must be gated on Windows");
            assert_eq!(blocker.code, "portable-local-executor-unsupported");
            assert_eq!(blocker.command_root, local_cmd);
            assert!(blocker.detail.contains("Linux local executor"));
        }

        let worker_remote = admit_command(PlatformFamily::Windows, "remote", AdmissionFacts {
            remote_route_selected: true,
            remote_operation_is_client: false,
        })
        .expect_err("remote worker operation must be gated on Windows");
        assert_eq!(worker_remote.code, "portable-worker-server-unsupported");

        let bootstrap = admit_command(PlatformFamily::Windows, "bootstrap", AdmissionFacts {
            remote_route_selected: true,
            remote_operation_is_client: true,
        })
        .expect_err("bootstrap must be gated on Windows");
        assert_eq!(bootstrap.code, "portable-bootstrap-unsupported");

        let proof = admit_command(PlatformFamily::Windows, "release", AdmissionFacts {
            remote_route_selected: true,
            remote_operation_is_client: true,
        })
        .expect_err("proof command must be gated on Windows");
        assert_eq!(proof.code, "portable-proof-unsupported");
    }

    #[test]
    fn windows_portable_client_commands_and_remote_eval_plan_are_admitted() {
        for client_cmd in ["eval", "doctor", "check", "show", "store", "attest", "graph"] {
            let admission = admit_command(PlatformFamily::Windows, client_cmd, AdmissionFacts {
                remote_route_selected: false,
                remote_operation_is_client: false,
            })
            .expect("portable client command must be admitted on Windows");
            assert_eq!(admission.client_platform, PlatformFamily::Windows);
            assert!(!admission.local_executor_allowed);
            assert!(!admission.remote_route_required);
        }

        let remote_client = admit_command(PlatformFamily::Windows, "remote", AdmissionFacts {
            remote_route_selected: false,
            remote_operation_is_client: true,
        })
        .expect("remote client subcommand must be admitted on Windows");
        assert_eq!(remote_client.client_platform, PlatformFamily::Windows);
        assert!(!remote_client.local_executor_allowed);

        let plan = plan_portable_build(PortableBuildFacts {
            client_platform: "x86_64-windows",
            target_platform: "x86_64-linux",
            store_prefix: "/mantle/store",
            remote_capability_id: Some("builder-linux-v1"),
            trusted_builder_key_count: TRUSTED_KEY_COUNT,
            payload_kinds: &FRONTEND_PAYLOAD_KINDS,
        })
        .expect("Windows client targeting Linux remote builder must produce a valid plan");
        assert_eq!(plan.client_platform, "x86_64-windows");
        assert_eq!(plan.target_platform, "x86_64-linux");
        assert_eq!(plan.store_prefix, "/mantle/store");
    }

    #[test]
    fn sbom_is_admitted_on_linux_darwin_and_windows() {
        let profile = find_command_profile("sbom").expect("sbom must be registered in COMMAND_PROFILES");
        assert_eq!(profile.role, CommandRole::PortableClient);
        assert!(profile.effects.reads_files);
        assert!(profile.effects.writes_files);
        assert!(!profile.effects.uses_network);
        assert!(!profile.effects.starts_processes);

        let facts = AdmissionFacts {
            remote_route_selected: false,
            remote_operation_is_client: false,
        };
        let linux = admit_command(PlatformFamily::Linux, "sbom", facts).expect("sbom must be admitted on Linux");
        assert_eq!(linux.command_root, "sbom");
        assert_eq!(linux.client_platform, PlatformFamily::Linux);
        assert!(linux.local_executor_allowed);
        assert!(!linux.remote_route_required);

        for platform in [PlatformFamily::Darwin, PlatformFamily::Windows] {
            let admitted = admit_command(platform, "sbom", facts)
                .expect("sbom must be admitted as a portable client command on Darwin and Windows");
            assert_eq!(admitted.command_root, "sbom");
            assert_eq!(admitted.client_platform, platform);
            assert!(!admitted.local_executor_allowed);
            assert!(!admitted.remote_route_required);
        }

        let unsupported = admit_command(PlatformFamily::Other, "sbom", facts)
            .expect_err("unreviewed platforms must still be rejected for sbom");
        assert_eq!(unsupported.code, "portable-client-platform-unsupported");
        assert_eq!(unsupported.command_root, "sbom");
    }

    #[test]
    fn workflow_is_admitted_on_linux_darwin_and_windows() {
        let profile = find_command_profile("workflow").expect("workflow must be registered in COMMAND_PROFILES");
        assert_eq!(profile.role, CommandRole::PortableClient);
        assert!(profile.effects.reads_files);
        assert!(profile.effects.writes_files);
        assert!(!profile.effects.uses_network);
        assert!(profile.effects.starts_processes);

        let facts = AdmissionFacts {
            remote_route_selected: false,
            remote_operation_is_client: false,
        };
        let linux =
            admit_command(PlatformFamily::Linux, "workflow", facts).expect("workflow must be admitted on Linux");
        assert_eq!(linux.command_root, "workflow");
        assert_eq!(linux.client_platform, PlatformFamily::Linux);
        assert!(linux.local_executor_allowed);
        assert!(!linux.remote_route_required);

        for platform in [PlatformFamily::Darwin, PlatformFamily::Windows] {
            let admitted = admit_command(platform, "workflow", facts)
                .expect("workflow must be admitted as a portable client command on Darwin and Windows");
            assert_eq!(admitted.command_root, "workflow");
            assert_eq!(admitted.client_platform, platform);
            assert!(!admitted.local_executor_allowed);
            assert!(!admitted.remote_route_required);
        }

        let unsupported = admit_command(PlatformFamily::Other, "workflow", facts)
            .expect_err("unreviewed platforms must still be rejected for workflow");
        assert_eq!(unsupported.code, "portable-client-platform-unsupported");
        assert_eq!(unsupported.command_root, "workflow");
    }

    #[test]
    fn home_is_admitted_on_linux_darwin_and_windows() {
        let profile = find_command_profile("home").expect("home must be registered in COMMAND_PROFILES");
        assert_eq!(profile.role, CommandRole::PortableClient);
        assert!(profile.effects.reads_files);
        assert!(profile.effects.writes_files);
        assert!(!profile.effects.uses_network);
        assert!(profile.effects.starts_processes);

        let facts = AdmissionFacts {
            remote_route_selected: false,
            remote_operation_is_client: false,
        };
        let linux = admit_command(PlatformFamily::Linux, "home", facts).expect("home must be admitted on Linux");
        assert_eq!(linux.command_root, "home");
        assert_eq!(linux.client_platform, PlatformFamily::Linux);
        assert!(linux.local_executor_allowed);
        assert!(!linux.remote_route_required);

        for platform in [PlatformFamily::Darwin, PlatformFamily::Windows] {
            let admitted = admit_command(platform, "home", facts)
                .expect("home must be admitted as a portable client command on Darwin and Windows");
            assert_eq!(admitted.command_root, "home");
            assert_eq!(admitted.client_platform, platform);
            assert!(!admitted.local_executor_allowed);
            assert!(!admitted.remote_route_required);
        }

        let unsupported = admit_command(PlatformFamily::Other, "home", facts)
            .expect_err("unreviewed platforms must still be rejected for home");
        assert_eq!(unsupported.code, "portable-client-platform-unsupported");
        assert_eq!(unsupported.command_root, "home");
    }
}
