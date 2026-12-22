//! Pure `#![no_std]` Aspen / Molten dataspace assertions, capability-scoped
//! build DAG fan-out planning, and canary admission gates for Mantlepkgs.
//!
//! Replaces static polling timers and single-host build bottlenecks with:
//! 1. **Syndicated Dataspace Assertions** (`HostAlive`, `DesiredGeneration`,
//!    `MinifiedCatalogReady`, `BuildScriptPeReady`) with automatic lease-TTL retraction when a host
//!    disconnects, plus cryptographic digest verification ([`verify_dataspace_snapshot`]).
//! 2. **Capability-Scoped DAG Fan-Out** (`plan_aspen_dag_fanout`): verifies dataspace integrity and
//!    live lease TTLs, schedules a `MinifyPlan` across live architecture-compatible peers, and
//!    mints an attenuated [`AspenBuildTicket`] (`allow_network = false`, explicit probe groups,
//!    bounded wall/memory budget) per shard.
//! 3. **Fail-Closed Canary Admission** (`admit_canary_rollout`): verifies dataspace integrity,
//!    unexpired quorum-healthy live peers, and cryptographically verified equivalence witnesses
//!    before ordering secondary LAN peers ahead of primary coordinator hosts.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::CoreFailure;
use crate::error::Diagnostic;
use crate::minify::BLAKE3_HEX_LEN;
use crate::minify::EquivalenceWitness;
use crate::minify::MINIFY_WITNESS_SCHEMA;
use crate::minify::MinifyPlan;
use crate::minify::MinifyStrategy;
use crate::minify::compute_witness_digest;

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

fn fail(code: &str, subject: &str, message: &str) -> CoreFailure {
    CoreFailure::from_diagnostic(Diagnostic::new(code, subject, message))
}

fn blake3_domain_json<T: Serialize>(domain: &[u8], value: &T, err_code: &str) -> Result<String, CoreFailure> {
    assert!(!domain.is_empty(), "hash domain must not be empty");
    let canonical = serde_json::to_vec(value).map_err(|_| fail(err_code, "encode", "canonical JSON encode failed"))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&canonical);
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

fn compute_dataspace_digest(snapshot: &AspenDataspaceSnapshot) -> Result<String, CoreFailure> {
    assert!(!snapshot.schema.is_empty(), "dataspace schema must not be empty");
    let mut zeroed = snapshot.clone();
    zeroed.snapshot_digest_blake3.clear();
    let digest = blake3_domain_json(DATASPACE_DOMAIN, &zeroed, "aspen-dataspace-encode-failed")?;
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

/// Fail-closed verification of a sealed [`AspenDataspaceSnapshot`].
///
/// Rejects unsupported schema, tampered BLAKE3 digest, count mismatch, duplicate `HostAlive`
/// hosts, or hosts listed simultaneously as live and retracted.
pub fn verify_dataspace_snapshot(snapshot: &AspenDataspaceSnapshot) -> Result<(), CoreFailure> {
    if snapshot.schema != ASPEN_DATASPACE_SCHEMA {
        return Err(fail("aspen-dataspace-schema-unsupported", "schema", "unsupported dataspace schema"));
    }
    if snapshot.coordinator_host.is_empty() {
        return Err(fail(
            "aspen-dataspace-coordinator-empty",
            "coordinator_host",
            "coordinator_host must not be empty",
        ));
    }
    if snapshot.assertions.len() > MAX_DATASPACE_ASSERTIONS {
        return Err(fail(
            "aspen-dataspace-limit-exceeded",
            "assertions",
            "assertion count exceeds MAX_DATASPACE_ASSERTIONS",
        ));
    }
    if !is_valid_blake3_hex(&snapshot.snapshot_digest_blake3) {
        return Err(fail("aspen-dataspace-digest-invalid", "snapshot_digest_blake3", "invalid dataspace digest"));
    }
    let recomputed = compute_dataspace_digest(snapshot)?;
    if recomputed != snapshot.snapshot_digest_blake3 {
        return Err(fail(
            "aspen-dataspace-tampered",
            "snapshot_digest_blake3",
            "recomputed dataspace digest does not match snapshot_digest_blake3",
        ));
    }
    let retracted_set: BTreeSet<&str> = snapshot.retracted_hosts.iter().map(String::as_str).collect();
    if retracted_set.len() != snapshot.retracted_hosts.len()
        || u32::try_from(retracted_set.len()).unwrap_or(u32::MAX) != snapshot.retracted_host_count
    {
        return Err(fail(
            "aspen-dataspace-retracted-count-mismatch",
            "retracted_hosts",
            "retracted_hosts contains duplicates or mismatches retracted_host_count",
        ));
    }
    let mut live_hosts: BTreeSet<&str> = BTreeSet::new();
    for assertion in &snapshot.assertions {
        if let DataspaceAssertion::HostAlive { host, .. } = assertion {
            if host.is_empty() || !live_hosts.insert(host.as_str()) {
                return Err(fail(
                    "aspen-dataspace-duplicate-host",
                    "assertions",
                    "HostAlive contains empty or duplicate host",
                ));
            }
            if retracted_set.contains(host.as_str()) {
                return Err(fail(
                    "aspen-dataspace-conflicting-host",
                    "assertions",
                    "host cannot be both live and retracted",
                ));
            }
        }
    }
    if u32::try_from(live_hosts.len()).unwrap_or(u32::MAX) != snapshot.live_host_count {
        return Err(fail(
            "aspen-dataspace-live-count-mismatch",
            "live_host_count",
            "live_host_count does not match unique HostAlive assertions",
        ));
    }
    assert_eq!(recomputed, snapshot.snapshot_digest_blake3);
    Ok(())
}

struct PartitionedAssertions {
    active: Vec<DataspaceAssertion>,
    live_hosts: BTreeSet<String>,
    retracted: Vec<String>,
}

fn partition_active_assertions(
    assertions: Vec<DataspaceAssertion>,
    offline_hosts: Vec<String>,
    observed_epoch_ms: u64,
) -> Result<PartitionedAssertions, CoreFailure> {
    assert!(assertions.len() <= MAX_DATASPACE_ASSERTIONS);
    let mut active = Vec::with_capacity(assertions.len());
    let mut seen_hosts: BTreeSet<String> = BTreeSet::new();
    let mut live_hosts: BTreeSet<String> = BTreeSet::new();
    let mut retracted = offline_hosts;

    for assertion in assertions {
        match &assertion {
            DataspaceAssertion::HostAlive {
                host,
                asserted_epoch_ms,
                lease_ttl_ms,
                ..
            } => {
                if host.is_empty() || !seen_hosts.insert(host.clone()) {
                    return Err(fail(
                        "aspen-dataspace-duplicate-host",
                        "assertions",
                        "duplicate or empty HostAlive assertion",
                    ));
                }
                if asserted_epoch_ms.saturating_add(*lease_ttl_ms) < observed_epoch_ms {
                    retracted.push(host.clone());
                } else {
                    live_hosts.insert(host.clone());
                    active.push(assertion);
                }
            }
            _ => active.push(assertion),
        }
    }
    retracted.sort();
    retracted.dedup();
    if retracted.iter().any(|host| live_hosts.contains(host)) {
        return Err(fail(
            "aspen-dataspace-conflicting-host",
            "offline_hosts",
            "host cannot be declared simultaneously live and offline",
        ));
    }
    assert!(live_hosts.len() <= seen_hosts.len());
    Ok(PartitionedAssertions {
        active,
        live_hosts,
        retracted,
    })
}

/// Seal a dataspace snapshot, automatically retracting expired `HostAlive` assertions and
/// rejecting duplicate or contradictory live/offline host declarations.
pub fn seal_dataspace_snapshot(
    coordinator_host: &str,
    observed_epoch_ms: u64,
    assertions: Vec<DataspaceAssertion>,
    offline_hosts: Vec<String>,
) -> Result<AspenDataspaceSnapshot, CoreFailure> {
    if coordinator_host.is_empty() {
        return Err(fail(
            "aspen-dataspace-coordinator-empty",
            "coordinator_host",
            "coordinator_host must not be empty",
        ));
    }
    if assertions.len() > MAX_DATASPACE_ASSERTIONS {
        return Err(fail(
            "aspen-dataspace-limit-exceeded",
            "assertions",
            "assertion count exceeds MAX_DATASPACE_ASSERTIONS",
        ));
    }
    let partitioned = partition_active_assertions(assertions, offline_hosts, observed_epoch_ms)?;
    let live_host_count = u32::try_from(partitioned.live_hosts.len()).unwrap_or(u32::MAX);
    let retracted_host_count = u32::try_from(partitioned.retracted.len()).unwrap_or(u32::MAX);

    let mut snapshot = AspenDataspaceSnapshot {
        schema: String::from(ASPEN_DATASPACE_SCHEMA),
        snapshot_digest_blake3: String::new(),
        coordinator_host: String::from(coordinator_host),
        observed_epoch_ms,
        live_host_count,
        retracted_host_count,
        retracted_hosts: partitioned.retracted,
        assertions: partitioned.active,
    };
    snapshot.snapshot_digest_blake3 = compute_dataspace_digest(&snapshot)?;
    assert_eq!(snapshot.snapshot_digest_blake3.len(), BLAKE3_HEX_LEN);
    assert_eq!(snapshot.live_host_count, live_host_count);
    Ok(snapshot)
}

struct LiveWorker<'a> {
    host: &'a str,
    system: &'a str,
    iroh_endpoint_id: &'a str,
    rtt_ms: u64,
}

fn collect_live_workers(snapshot: &AspenDataspaceSnapshot, now_epoch_ms: u64) -> (Vec<LiveWorker<'_>>, Vec<String>) {
    let mut workers = Vec::new();
    let mut excluded = snapshot.retracted_hosts.clone();
    for assertion in &snapshot.assertions {
        if let DataspaceAssertion::HostAlive {
            host,
            system,
            iroh_endpoint_id,
            rtt_ms,
            asserted_epoch_ms,
            lease_ttl_ms,
            ..
        } = assertion
        {
            let expires = asserted_epoch_ms.saturating_add(*lease_ttl_ms);
            if expires < now_epoch_ms {
                excluded.push(host.clone());
            } else {
                workers.push(LiveWorker {
                    host: host.as_str(),
                    system: system.as_str(),
                    iroh_endpoint_id: iroh_endpoint_id.as_str(),
                    rtt_ms: *rtt_ms,
                });
            }
        }
    }
    workers.sort_by(|left, right| left.rtt_ms.cmp(&right.rtt_ms).then_with(|| left.host.cmp(right.host)));
    excluded.sort();
    excluded.dedup();
    assert!(workers.len() <= MAX_DATASPACE_ASSERTIONS);
    (workers, excluded)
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

struct NodeAssignment<'a> {
    buckets: BTreeMap<&'a str, (Vec<String>, Vec<String>)>,
    scheduled_node_count: u32,
    unscheduled_node_count: u32,
}

fn assign_plan_nodes_to_workers<'a>(plan: &MinifyPlan, workers: &'a [LiveWorker<'a>]) -> NodeAssignment<'a> {
    let mut workers_by_sys: BTreeMap<&str, Vec<&LiveWorker<'a>>> = BTreeMap::new();
    for worker in workers {
        workers_by_sys.entry(worker.system).or_default().push(worker);
    }
    let mut buckets: BTreeMap<&'a str, (Vec<String>, Vec<String>)> = BTreeMap::new();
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
    assert_eq!(scheduled_node_count.saturating_add(unscheduled_node_count), plan.total_node_count);
    NodeAssignment {
        buckets,
        scheduled_node_count,
        unscheduled_node_count,
    }
}

/// Partition a [`MinifyPlan`] across live, unexpired, architecture-compatible Aspen/Iroh peers
/// and mint scope-attenuated [`AspenBuildTicket`]s (skipping offline and lease-expired hosts).
pub fn plan_aspen_dag_fanout(
    plan: &MinifyPlan,
    snapshot: &AspenDataspaceSnapshot,
    issued_epoch_ms: u64,
) -> Result<AspenDagFanoutPlan, CoreFailure> {
    if !is_valid_blake3_hex(&plan.plan_identity_blake3) {
        return Err(fail("aspen-fanout-plan-identity-invalid", "plan_identity_blake3", "invalid minify plan digest"));
    }
    if usize::try_from(plan.total_node_count).ok() != Some(plan.decisions.len()) {
        return Err(fail(
            "aspen-fanout-plan-node-count-mismatch",
            "total_node_count",
            "plan total_node_count does not match decisions length",
        ));
    }
    verify_dataspace_snapshot(snapshot)?;
    let (workers, excluded_offline_hosts) = collect_live_workers(snapshot, issued_epoch_ms);
    let mut assigned = assign_plan_nodes_to_workers(plan, &workers);

    let mut tickets = Vec::new();
    for worker in &workers {
        if let Some((node_ids, groups)) = assigned.buckets.remove(worker.host)
            && !node_ids.is_empty()
        {
            if tickets.len() >= MAX_FANOUT_SHARDS {
                return Err(fail(
                    "aspen-fanout-shard-limit-exceeded",
                    "tickets",
                    "shard count exceeds MAX_FANOUT_SHARDS",
                ));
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
        scheduled_node_count: assigned.scheduled_node_count,
        unscheduled_node_count: assigned.unscheduled_node_count,
        excluded_offline_hosts,
        tickets,
    };
    fanout.fanout_digest_blake3 = blake3_domain_json(FANOUT_DOMAIN, &fanout, "aspen-fanout-encode-failed")?;
    assert_eq!(fanout.fanout_digest_blake3.len(), BLAKE3_HEX_LEN);
    Ok(fanout)
}

fn validate_canary_witness(witness: &EquivalenceWitness) -> Option<String> {
    if witness.schema != MINIFY_WITNESS_SCHEMA {
        return Some(format!("unsupported-witness-schema:{}", witness.package_name));
    }
    if witness.package_name.is_empty()
        || !is_valid_blake3_hex(&witness.witness_digest_blake3)
        || !is_valid_blake3_hex(&witness.output_blake3)
        || !is_valid_blake3_hex(&witness.platform_digest_blake3)
    {
        return Some(format!("invalid-witness-digest:{}", witness.package_name));
    }
    match compute_witness_digest(witness) {
        Ok(recomputed) if recomputed == witness.witness_digest_blake3 => None,
        _ => Some(format!("tampered-witness-digest:{}", witness.package_name)),
    }
}

fn collect_canary_host_order(snapshot: &AspenDataspaceSnapshot, now_epoch_ms: u64) -> Vec<String> {
    let mut secondary_hosts = Vec::new();
    let mut primary_hosts = Vec::new();
    for assertion in &snapshot.assertions {
        if let DataspaceAssertion::HostAlive {
            host,
            role,
            asserted_epoch_ms,
            lease_ttl_ms,
            ..
        } = assertion
            && asserted_epoch_ms.saturating_add(*lease_ttl_ms) >= now_epoch_ms
        {
            if role.contains("coordinator") {
                primary_hosts.push(host.clone());
            } else {
                secondary_hosts.push(host.clone());
            }
        }
    }
    secondary_hosts.sort();
    primary_hosts.sort();
    let mut ordered = secondary_hosts;
    ordered.extend(primary_hosts);
    assert!(ordered.len() <= MAX_DATASPACE_ASSERTIONS);
    ordered
}

/// Fail-closed quorum admission and canary rollout ordering across live, unexpired peers.
///
/// Verifies dataspace digest integrity, enforces live lease TTLs against `now_epoch_ms`,
/// cryptographically verifies every [`EquivalenceWitness`] digest, and orders secondary
/// builder peers before coordinator hosts.
pub fn admit_canary_rollout(
    snapshot: &AspenDataspaceSnapshot,
    witnesses: &[EquivalenceWitness],
    min_live_peers: u32,
    now_epoch_ms: u64,
) -> Result<CanaryAdmissionDecision, CoreFailure> {
    if min_live_peers == 0 {
        return Err(fail("aspen-canary-min-peers-invalid", "min_live_peers", "min_live_peers must be at least 1"));
    }
    verify_dataspace_snapshot(snapshot)?;
    let canary_host_order = collect_canary_host_order(snapshot, now_epoch_ms);
    let live_peer_count = u32::try_from(canary_host_order.len()).unwrap_or(u32::MAX);

    let mut reasons = Vec::new();
    if live_peer_count < min_live_peers {
        reasons.push(format!("live-peer-quorum-unmet:{live_peer_count}/{min_live_peers}"));
    }
    if witnesses.is_empty() {
        reasons.push(String::from("no-equivalence-witnesses-supplied"));
    }
    for witness in witnesses {
        if let Some(reason) = validate_canary_witness(witness) {
            reasons.push(reason);
        }
    }
    if !reasons.is_empty() {
        reasons.sort();
        return Ok(CanaryAdmissionDecision::Denied {
            schema: String::from(ASPEN_CANARY_ADMISSION_SCHEMA),
            reasons,
        });
    }

    let verified_witness_count = u32::try_from(witnesses.len()).unwrap_or(u32::MAX);
    let mut decision = CanaryAdmissionDecision::Admitted {
        schema: String::from(ASPEN_CANARY_ADMISSION_SCHEMA),
        admission_digest_blake3: String::new(),
        canary_host_order,
        verified_witness_count,
        live_peer_count,
    };
    let digest = blake3_domain_json(ADMISSION_DOMAIN, &decision, "aspen-admission-encode-failed")?;
    if let CanaryAdmissionDecision::Admitted {
        admission_digest_blake3,
        ..
    } = &mut decision
    {
        *admission_digest_blake3 = digest;
    }
    assert!(live_peer_count >= min_live_peers);
    assert!(verified_witness_count >= 1);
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

    fn sample_plan() -> MinifyPlan {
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
        plan_cohort_minification(&CohortMinifyInput {
            catalog_identity_blake3: hex('c'),
            cohort_graph_digest_blake3: hex('d'),
            nodes: vec![
                make_node("nix:a.drv", "x86_64-linux"),
                make_node("nix:b.drv", "x86_64-linux"),
                make_node("nix:c.drv", "aarch64-linux"),
            ],
        })
        .expect("plan ok")
    }

    fn sample_witness() -> EquivalenceWitness {
        seal_equivalence_witness(EquivalenceWitnessInput {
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
        .expect("witness ok")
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
                host_alive("aspen1", "x86_64-linux", "builder", 10, 1_000),
            ],
            vec![String::from("aspen3")],
        )
        .expect("snapshot should seal");

        assert_eq!(snapshot.live_host_count, 3);
        assert_eq!(snapshot.retracted_hosts, vec![String::from("aspen1"), String::from("aspen3")]);
        verify_dataspace_snapshot(&snapshot).expect("sealed snapshot must verify");

        let fanout = plan_aspen_dag_fanout(&sample_plan(), &snapshot, now).expect("fanout ok");
        assert_eq!(fanout.scheduled_node_count, 3);
        assert_eq!(fanout.unscheduled_node_count, 0);
        assert!(fanout.tickets.iter().all(|t| !t.allow_network));
        assert!(fanout.tickets.iter().all(|t| t.target_host != "aspen1" && t.target_host != "aspen3"));

        let admission = admit_canary_rollout(&snapshot, &[sample_witness()], 2, now).expect("admission ok");
        match admission {
            CanaryAdmissionDecision::Admitted { canary_host_order, .. } => {
                assert_eq!(canary_host_order, vec!["aspen2", "britton-mac-pro", "britton-desktop"]);
            }
            other => panic!("expected Admitted, got {other:?}"),
        }
    }

    #[test]
    fn fails_closed_on_tampered_snapshot_expired_leases_and_forged_witnesses() {
        let now = 100_000;
        let snapshot = seal_dataspace_snapshot(
            "britton-desktop",
            now,
            vec![
                host_alive("britton-desktop", "x86_64-linux", "coordinator+builder", 0, now),
                host_alive("aspen2", "x86_64-linux", "builder", 3, now),
            ],
            Vec::new(),
        )
        .expect("snapshot ok");

        // 1. Tampering live_host_count must fail snapshot verification in both DAG & canary gates.
        let mut tampered = snapshot.clone();
        tampered.live_host_count = 99;
        assert!(plan_aspen_dag_fanout(&sample_plan(), &tampered, now).is_err());
        assert!(admit_canary_rollout(&tampered, &[sample_witness()], 1, now).is_err());

        // 2. Expired leases at T + 60s must retract hosts dynamically during DAG fan-out & canary.
        let expired_time = now + 60_000;
        let expired_fanout = plan_aspen_dag_fanout(&sample_plan(), &snapshot, expired_time).expect("fanout ok");
        assert_eq!(expired_fanout.scheduled_node_count, 0);
        assert_eq!(expired_fanout.unscheduled_node_count, 3);
        assert_eq!(expired_fanout.excluded_offline_hosts, vec![
            String::from("aspen2"),
            String::from("britton-desktop")
        ]);
        let expired_canary = admit_canary_rollout(&snapshot, &[sample_witness()], 1, expired_time).expect("canary ok");
        assert!(matches!(expired_canary, CanaryAdmissionDecision::Denied { .. }));

        // 3. Forged EquivalenceWitness digest must be denied fail-closed.
        let mut forged = sample_witness();
        forged.output_blake3 = hex('9');
        let denied = admit_canary_rollout(&snapshot, &[forged], 1, now).expect("canary returns Denied");
        match denied {
            CanaryAdmissionDecision::Denied { reasons, .. } => {
                assert!(reasons.iter().any(|r| r.starts_with("tampered-witness-digest:")));
            }
            other => panic!("expected Denied for forged witness, got {other:?}"),
        }

        // 4. Duplicate live host or contradictory live+offline host must be rejected.
        assert!(
            seal_dataspace_snapshot(
                "britton-desktop",
                now,
                vec![
                    host_alive("aspen2", "x86_64-linux", "builder", 3, now),
                    host_alive("aspen2", "x86_64-linux", "builder", 3, now),
                ],
                Vec::new(),
            )
            .is_err()
        );
        assert!(
            seal_dataspace_snapshot(
                "britton-desktop",
                now,
                vec![host_alive("aspen2", "x86_64-linux", "builder", 3, now)],
                vec![String::from("aspen2")],
            )
            .is_err()
        );

        // 5. min_live_peers == 0 and mismatched plan.total_node_count return Err (never panic).
        assert!(admit_canary_rollout(&snapshot, &[sample_witness()], 0, now).is_err());
        let mut bad_plan = sample_plan();
        bad_plan.total_node_count = 999;
        assert!(plan_aspen_dag_fanout(&bad_plan, &snapshot, now).is_err());
    }
}
