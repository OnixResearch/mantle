//! Pure `#![no_std]` Aspen / Molten dataspace assertions, capability-scoped
//! build DAG fan-out planning, and canary admission gates for Mantlepkgs.
//!
//! Replaces static polling timers and single-host build bottlenecks with:
//! 1. **Syndicated Dataspace Assertions** (`HostAlive`, `DesiredGeneration`,
//!    `MinifiedCatalogReady`, `BuildScriptPeReady`) with automatic lease-TTL retraction when a host
//!    disconnects.
//! 2. **Capability-Scoped DAG Fan-Out** (`plan_aspen_dag_fanout`): schedules a `MinifyPlan` across
//!    live architecture-compatible peers and mints an attenuated [`AspenBuildTicket`]
//!    (`allow_network = false`, explicit read digests, bounded wall/memory budget) per shard.
//! 3. **Fail-Closed Canary Admission** (`admit_canary_rollout`): requires quorum-healthy live peers
//!    and valid equivalence witnesses before ordering secondary LAN peers ahead of primary hosts.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::CoreFailure;
use crate::error::Diagnostic;
use crate::minify::BLAKE3_HEX_LEN;
use crate::minify::EquivalenceWitness;
use crate::minify::MinifyPlan;
use crate::minify::MinifyStrategy;

pub const ASPEN_DATASPACE_SCHEMA: &str = "mantle-aspen-dataspace-v1";
pub const ASPEN_DAG_FANOUT_SCHEMA: &str = "mantle-aspen-dag-fanout-v1";
pub const ASPEN_BUILD_TICKET_SCHEMA: &str = "mantle-aspen-build-ticket-v1";
pub const ASPEN_CANARY_ADMISSION_SCHEMA: &str = "mantle-aspen-canary-admission-v1";
pub const MAX_DATASPACE_ASSERTIONS: usize = 4_096;
pub const MAX_FANOUT_SHARDS: usize = 256;
pub const DEFAULT_TICKET_TTL_MS: u64 = 600_000;
pub const DEFAULT_SHARD_MEMORY_MIB: u32 = 8_192;

const DATASPACE_DOMAIN: &[u8] = b"mantle.aspen.dataspace.v1\0";
const TICKET_DOMAIN: &[u8] = b"mantle.aspen.build-ticket.v1\0";
const FANOUT_DOMAIN: &[u8] = b"mantle.aspen.dag-fanout.v1\0";
const ADMISSION_DOMAIN: &[u8] = b"mantle.aspen.canary-admission.v1\0";

/// Reactive assertion published into the Aspen / Molten dataspace.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum DataspaceAssertion {
    HostAlive {
        host: String,
        system: String,
        role: String,
        iroh_endpoint_id: String,
        direct_lan_addr: String,
        rtt_ms: u64,
        capabilities: Vec<String>,
        asserted_epoch_ms: u64,
        lease_ttl_ms: u64,
    },
    DesiredGeneration {
        host: String,
        target_rev: String,
        flake_ref: String,
        generation_number: u64,
    },
    MinifiedCatalogReady {
        catalog_identity_blake3: String,
        plan_identity_blake3: String,
        minified_node_count: u32,
        cse_group_count: u32,
    },
    BuildScriptPeReady {
        crate_name: String,
        platform_key_blake3: String,
        entry_digest_blake3: String,
        stdout_blake3: String,
        out_dir_tree_blake3: String,
    },
}

/// Sealed snapshot of live Aspen / Molten dataspace assertions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AspenDataspaceSnapshot {
    pub schema: String,
    pub snapshot_digest_blake3: String,
    pub coordinator_host: String,
    pub observed_epoch_ms: u64,
    pub live_host_count: u32,
    pub retracted_host_count: u32,
    pub retracted_hosts: Vec<String>,
    pub assertions: Vec<DataspaceAssertion>,
}

/// Attenuated, time-bounded capability ticket authorizing one shard execution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AspenBuildTicket {
    pub schema: String,
    pub ticket_id_blake3: String,
    pub target_host: String,
    pub system: String,
    pub iroh_endpoint_id: String,
    pub node_ids: Vec<String>,
    pub shared_probe_group_ids: Vec<String>,
    pub allow_network: bool,
    pub max_wall_ms: u64,
    pub max_memory_mib: u32,
    pub issued_epoch_ms: u64,
    pub expires_epoch_ms: u64,
}

/// Capability-scoped distributed build plan across live Aspen/Iroh peers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AspenDagFanoutPlan {
    pub schema: String,
    pub fanout_digest_blake3: String,
    pub source_plan_identity_blake3: String,
    pub dataspace_digest_blake3: String,
    pub total_node_count: u32,
    pub scheduled_node_count: u32,
    pub unscheduled_node_count: u32,
    pub excluded_offline_hosts: Vec<String>,
    pub tickets: Vec<AspenBuildTicket>,
}

/// Fail-closed canary rollout admission decision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum CanaryAdmissionDecision {
    Admitted {
        schema: String,
        admission_digest_blake3: String,
        canary_host_order: Vec<String>,
        verified_witness_count: u32,
        live_peer_count: u32,
    },
    Denied {
        schema: String,
        reasons: Vec<String>,
    },
}

fn is_valid_blake3_hex(value: &str) -> bool {
    if value.len() != BLAKE3_HEX_LEN {
        return false;
    }
    value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn blake3_domain_json<T: Serialize>(domain: &[u8], value: &T, err_code: &str) -> Result<String, CoreFailure> {
    assert!(!domain.is_empty(), "hash domain must not be empty");
    let canonical = serde_json::to_vec(value).map_err(|_| {
        CoreFailure::from_diagnostic(Diagnostic::new(err_code, "encode", "canonical JSON encode failed"))
    })?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&canonical);
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

/// Seal a dataspace snapshot, automatically retracting expired `HostAlive` assertions.
pub fn seal_dataspace_snapshot(
    coordinator_host: &str,
    observed_epoch_ms: u64,
    assertions: Vec<DataspaceAssertion>,
    offline_hosts: Vec<String>,
) -> Result<AspenDataspaceSnapshot, CoreFailure> {
    assert!(!coordinator_host.is_empty(), "coordinator_host must not be empty");
    if assertions.len() > MAX_DATASPACE_ASSERTIONS {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "aspen-dataspace-limit-exceeded",
            "assertions",
            "assertion count exceeds MAX_DATASPACE_ASSERTIONS",
        )));
    }
    let mut active = Vec::with_capacity(assertions.len());
    let mut retracted = offline_hosts;
    let mut live_host_count: u32 = 0;

    for assertion in assertions {
        match &assertion {
            DataspaceAssertion::HostAlive {
                host,
                asserted_epoch_ms,
                lease_ttl_ms,
                ..
            } => {
                let expires = asserted_epoch_ms.saturating_add(*lease_ttl_ms);
                if expires < observed_epoch_ms {
                    retracted.push(host.clone());
                } else {
                    live_host_count = live_host_count.saturating_add(1);
                    active.push(assertion);
                }
            }
            _ => active.push(assertion),
        }
    }
    retracted.sort();
    retracted.dedup();
    let retracted_host_count = u32::try_from(retracted.len()).unwrap_or(u32::MAX);

    let mut snapshot = AspenDataspaceSnapshot {
        schema: String::from(ASPEN_DATASPACE_SCHEMA),
        snapshot_digest_blake3: String::new(),
        coordinator_host: String::from(coordinator_host),
        observed_epoch_ms,
        live_host_count,
        retracted_host_count,
        retracted_hosts: retracted,
        assertions: active,
    };
    snapshot.snapshot_digest_blake3 = blake3_domain_json(DATASPACE_DOMAIN, &snapshot, "aspen-dataspace-encode-failed")?;
    assert_eq!(snapshot.snapshot_digest_blake3.len(), BLAKE3_HEX_LEN);
    Ok(snapshot)
}

struct LiveWorker<'a> {
    host: &'a str,
    system: &'a str,
    iroh_endpoint_id: &'a str,
    rtt_ms: u64,
}

fn collect_live_workers(snapshot: &AspenDataspaceSnapshot) -> Vec<LiveWorker<'_>> {
    let mut workers = Vec::new();
    for assertion in &snapshot.assertions {
        if let DataspaceAssertion::HostAlive {
            host,
            system,
            iroh_endpoint_id,
            rtt_ms,
            ..
        } = assertion
        {
            workers.push(LiveWorker {
                host: host.as_str(),
                system: system.as_str(),
                iroh_endpoint_id: iroh_endpoint_id.as_str(),
                rtt_ms: *rtt_ms,
            });
        }
    }
    workers.sort_by(|left, right| left.rtt_ms.cmp(&right.rtt_ms).then_with(|| left.host.cmp(right.host)));
    assert!(workers.len() <= MAX_DATASPACE_ASSERTIONS);
    workers
}

fn seal_shard_ticket(
    worker: &LiveWorker<'_>,
    node_ids: Vec<String>,
    probe_groups: Vec<String>,
    issued_epoch_ms: u64,
) -> Result<AspenBuildTicket, CoreFailure> {
    assert!(!worker.host.is_empty(), "worker host must not be empty");
    assert!(!node_ids.is_empty(), "ticket must own at least one node");
    let mut sorted_groups = probe_groups;
    sorted_groups.sort();
    sorted_groups.dedup();
    let max_wall_ms = u64::try_from(node_ids.len()).unwrap_or(1).saturating_mul(30_000);
    let mut ticket = AspenBuildTicket {
        schema: String::from(ASPEN_BUILD_TICKET_SCHEMA),
        ticket_id_blake3: String::new(),
        target_host: String::from(worker.host),
        system: String::from(worker.system),
        iroh_endpoint_id: String::from(worker.iroh_endpoint_id),
        node_ids,
        shared_probe_group_ids: sorted_groups,
        allow_network: false,
        max_wall_ms,
        max_memory_mib: DEFAULT_SHARD_MEMORY_MIB,
        issued_epoch_ms,
        expires_epoch_ms: issued_epoch_ms.saturating_add(DEFAULT_TICKET_TTL_MS),
    };
    ticket.ticket_id_blake3 = blake3_domain_json(TICKET_DOMAIN, &ticket, "aspen-ticket-encode-failed")?;
    assert!(!ticket.allow_network);
    Ok(ticket)
}

/// Partition a [`MinifyPlan`] across live architecture-compatible Aspen/Iroh peers and mint
/// scope-attenuated [`AspenBuildTicket`]s (skipping all offline/retracted hosts).
pub fn plan_aspen_dag_fanout(
    plan: &MinifyPlan,
    snapshot: &AspenDataspaceSnapshot,
    issued_epoch_ms: u64,
) -> Result<AspenDagFanoutPlan, CoreFailure> {
    assert!(!plan.plan_identity_blake3.is_empty(), "plan identity must not be empty");
    assert!(!snapshot.snapshot_digest_blake3.is_empty(), "dataspace digest must not be empty");
    let workers = collect_live_workers(snapshot);
    let mut workers_by_sys: BTreeMap<&str, Vec<&LiveWorker<'_>>> = BTreeMap::new();
    for worker in &workers {
        workers_by_sys.entry(worker.system).or_default().push(worker);
    }

    let mut buckets: BTreeMap<&str, (Vec<String>, Vec<String>)> = BTreeMap::new();
    let mut cursors: BTreeMap<&str, usize> = BTreeMap::new();
    let mut scheduled_node_count: u32 = 0;
    let mut unscheduled_node_count: u32 = 0;

    for decision in &plan.decisions {
        let Some(candidates) = workers_by_sys.get(decision.system.as_str()) else {
            unscheduled_node_count = unscheduled_node_count.saturating_add(1);
            continue;
        };
        let cursor = cursors.entry(decision.system.as_str()).or_insert(0);
        let chosen = candidates[*cursor % candidates.len()];
        *cursor = cursor.saturating_add(1);
        let entry = buckets.entry(chosen.host).or_default();
        entry.0.push(decision.node_id.clone());
        if let MinifyStrategy::AutoconfConfigFreeze {
            shared_probe_group_id: Some(group_id),
            ..
        } = &decision.strategy
        {
            entry.1.push(group_id.clone());
        }
        scheduled_node_count = scheduled_node_count.saturating_add(1);
    }

    let mut tickets = Vec::new();
    for worker in &workers {
        if let Some((node_ids, groups)) = buckets.remove(worker.host)
            && !node_ids.is_empty()
        {
            if tickets.len() >= MAX_FANOUT_SHARDS {
                return Err(CoreFailure::from_diagnostic(Diagnostic::new(
                    "aspen-fanout-shard-limit-exceeded",
                    "tickets",
                    "shard count exceeds MAX_FANOUT_SHARDS",
                )));
            }
            tickets.push(seal_shard_ticket(worker, node_ids, groups, issued_epoch_ms)?);
        }
    }

    let mut fanout = AspenDagFanoutPlan {
        schema: String::from(ASPEN_DAG_FANOUT_SCHEMA),
        fanout_digest_blake3: String::new(),
        source_plan_identity_blake3: plan.plan_identity_blake3.clone(),
        dataspace_digest_blake3: snapshot.snapshot_digest_blake3.clone(),
        total_node_count: plan.total_node_count,
        scheduled_node_count,
        unscheduled_node_count,
        excluded_offline_hosts: snapshot.retracted_hosts.clone(),
        tickets,
    };
    fanout.fanout_digest_blake3 = blake3_domain_json(FANOUT_DOMAIN, &fanout, "aspen-fanout-encode-failed")?;
    assert_eq!(scheduled_node_count.saturating_add(unscheduled_node_count), plan.total_node_count);
    Ok(fanout)
}

/// Fail-closed quorum admission and canary rollout ordering across live peers.
///
/// Secondary builder peers (`role != coordinator+builder`) are ordered before
/// the coordinator so canary verification gates primary host activation.
pub fn admit_canary_rollout(
    snapshot: &AspenDataspaceSnapshot,
    witnesses: &[EquivalenceWitness],
    min_live_peers: u32,
) -> Result<CanaryAdmissionDecision, CoreFailure> {
    assert!(min_live_peers >= 1, "min_live_peers must be at least 1");
    let mut reasons = Vec::new();
    if snapshot.live_host_count < min_live_peers {
        reasons.push(format!("live-peer-quorum-unmet:{}/{}", snapshot.live_host_count, min_live_peers));
    }
    if witnesses.is_empty() {
        reasons.push(String::from("no-equivalence-witnesses-supplied"));
    }
    for witness in witnesses {
        if !is_valid_blake3_hex(&witness.witness_digest_blake3) || !is_valid_blake3_hex(&witness.output_blake3) {
            reasons.push(format!("invalid-witness-digest:{}", witness.package_name));
        }
    }
    if !reasons.is_empty() {
        reasons.sort();
        return Ok(CanaryAdmissionDecision::Denied {
            schema: String::from(ASPEN_CANARY_ADMISSION_SCHEMA),
            reasons,
        });
    }

    let mut secondary_hosts = Vec::new();
    let mut primary_hosts = Vec::new();
    for assertion in &snapshot.assertions {
        if let DataspaceAssertion::HostAlive { host, role, .. } = assertion {
            if role.contains("coordinator") {
                primary_hosts.push(host.clone());
            } else {
                secondary_hosts.push(host.clone());
            }
        }
    }
    secondary_hosts.sort();
    primary_hosts.sort();
    let mut canary_host_order = secondary_hosts;
    canary_host_order.extend(primary_hosts);

    let verified_witness_count = u32::try_from(witnesses.len()).unwrap_or(u32::MAX);
    let mut decision = CanaryAdmissionDecision::Admitted {
        schema: String::from(ASPEN_CANARY_ADMISSION_SCHEMA),
        admission_digest_blake3: String::new(),
        canary_host_order,
        verified_witness_count,
        live_peer_count: snapshot.live_host_count,
    };
    let digest = blake3_domain_json(ADMISSION_DOMAIN, &decision, "aspen-admission-encode-failed")?;
    if let CanaryAdmissionDecision::Admitted {
        admission_digest_blake3,
        ..
    } = &mut decision
    {
        *admission_digest_blake3 = digest;
    }
    assert!(snapshot.live_host_count >= min_live_peers);
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::minify::CohortMinifyInput;
    use crate::minify::EquivalenceWitnessInput;
    use crate::minify::MinifyNodeFact;
    use crate::minify::plan_cohort_minification;
    use crate::minify::seal_equivalence_witness;

    fn hex(ch: char) -> String {
        core::iter::repeat_n(ch, BLAKE3_HEX_LEN).collect()
    }

    fn host_alive(host: &str, system: &str, role: &str, rtt_ms: u64, asserted_ms: u64) -> DataspaceAssertion {
        DataspaceAssertion::HostAlive {
            host: String::from(host),
            system: String::from(system),
            role: String::from(role),
            iroh_endpoint_id: hex('a'),
            direct_lan_addr: String::from("192.168.1.10:7781"),
            rtt_ms,
            capabilities: vec![String::from(system), String::from("rust-cache")],
            asserted_epoch_ms: asserted_ms,
            lease_ttl_ms: 30_000,
        }
    }

    #[test]
    fn retracts_expired_hosts_fans_out_dag_and_admits_canary_order() {
        let now = 100_000;
        let snapshot = seal_dataspace_snapshot(
            "britton-desktop",
            now,
            vec![
                host_alive("britton-desktop", "x86_64-linux", "coordinator+builder", 0, now),
                host_alive("aspen2", "x86_64-linux", "builder", 3, now),
                host_alive("britton-mac-pro", "aarch64-linux", "builder", 5, now),
                // Expired assertion -> automatically retracted!
                host_alive("aspen1", "x86_64-linux", "builder", 10, 1_000),
            ],
            vec![String::from("aspen3")],
        )
        .expect("snapshot should seal");

        assert_eq!(snapshot.live_host_count, 3);
        assert_eq!(snapshot.retracted_hosts, vec![String::from("aspen1"), String::from("aspen3")]);

        let make_node = |id: &str, sys: &str| MinifyNodeFact {
            node_id: String::from(id),
            name: String::from(id),
            system: String::from(sys),
            builder: String::from("/bin/sh"),
            stdenv_digest_blake3: hex('b'),
            cc_digest_blake3: None,
            configure_flags: String::new(),
            native_build_inputs: Vec::new(),
            source_files: Vec::new(),
            output_files: Vec::new(),
            observed_exec_count: 30,
            conftest_compile_count: 20,
            config_h_blake3: None,
            has_autoconf_configure: true,
            has_ninja_bootstrap: false,
            has_meson_build: false,
        };
        let plan = plan_cohort_minification(&CohortMinifyInput {
            catalog_identity_blake3: hex('c'),
            cohort_graph_digest_blake3: hex('d'),
            nodes: vec![
                make_node("nix:a.drv", "x86_64-linux"),
                make_node("nix:b.drv", "x86_64-linux"),
                make_node("nix:c.drv", "aarch64-linux"),
            ],
        })
        .expect("plan ok");

        let fanout = plan_aspen_dag_fanout(&plan, &snapshot, now).expect("fanout ok");
        assert_eq!(fanout.scheduled_node_count, 3);
        assert_eq!(fanout.unscheduled_node_count, 0);
        assert!(fanout.tickets.iter().all(|t| !t.allow_network));
        assert!(fanout.tickets.iter().all(|t| t.target_host != "aspen1" && t.target_host != "aspen3"));

        let witness = seal_equivalence_witness(EquivalenceWitnessInput {
            package_name: String::from("miniwhich"),
            strategy_kind: String::from("autoconf-config-freeze"),
            platform_digest_blake3: hex('e'),
            original_output_blake3: hex('1'),
            minified_output_blake3: hex('1'),
            original_wall_ms: 2500,
            minified_wall_ms: 70,
            original_exec_count: 59,
            minified_exec_count: 9,
            configure_input_digests: BTreeMap::new(),
        })
        .expect("witness ok");

        let admission = admit_canary_rollout(&snapshot, &[witness], 2).expect("admission ok");
        match admission {
            CanaryAdmissionDecision::Admitted { canary_host_order, .. } => {
                // Secondary peers (aspen2, britton-mac-pro) precede coordinator (britton-desktop).
                assert_eq!(canary_host_order, vec!["aspen2", "britton-mac-pro", "britton-desktop"]);
            }
            other => panic!("expected Admitted, got {other:?}"),
        }
    }
}
