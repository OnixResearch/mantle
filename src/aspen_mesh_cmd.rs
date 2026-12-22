//! Imperative shell for live parallel Iroh mesh probing (`mantle rust-cache mesh-probe`)
//! and Aspen / Molten dataspace, capability-scoped DAG fan-out, and canary admission
//! (`mantle aspen-mesh {dataspace-emit, dag-plan, canary-admit}`).

use std::fs;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_rust_cache::cas_iroh::CasIrohClient;
use crunch_rust_cache::cas_iroh::IrohCasTransport;
use crunch_rust_cache::load_fleet_cas_peers;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::DEFAULT_CAS_IROH_PORT;
use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
use crunch_rust_cache_core::cas_http::parse_iroh_endpoint_id;
use crunch_rust_cache_core::fleet_peers::FleetCasPeer;
use crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest;
use crunch_rust_cache_core::mesh_health::DEFAULT_CIRCUIT_COOLDOWN_MS;
use crunch_rust_cache_core::mesh_health::MESH_HEALTH_SCHEMA;
use crunch_rust_cache_core::mesh_health::MeshHealthSnapshot;
use crunch_rust_cache_core::mesh_health::PeerCircuitState;
use crunch_rust_cache_core::mesh_health::PeerHealthSample;
use crunch_rust_cache_core::mesh_health::PeerReachability;
use crunch_rust_cache_core::mesh_health::classify_peer_circuit;
use mantlepkgs_core::AspenDagFanoutPlan;
use mantlepkgs_core::AspenDataspaceSnapshot;
use mantlepkgs_core::CanaryAdmissionDecision;
use mantlepkgs_core::DataspaceAssertion;
use mantlepkgs_core::EquivalenceWitness;
use mantlepkgs_core::MinifyPlan;
use mantlepkgs_core::admit_canary_rollout;
use mantlepkgs_core::plan_aspen_dag_fanout;
use mantlepkgs_core::seal_dataspace_snapshot;

use crate::errors::RunError;

pub(crate) const DEFAULT_PROBE_TIMEOUT_MS: u64 = 1_200;
const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
const MAX_JSON_INPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Request for `mantle rust-cache mesh-probe`.
pub(crate) struct MeshProbeRequest<'a> {
    pub(crate) peers_path: &'a Path,
    pub(crate) local_host: &'a str,
    pub(crate) timeout_ms: u64,
    pub(crate) out: Option<&'a Path>,
    pub(crate) is_json: bool,
}

/// Request for `mantle aspen-mesh dataspace-emit`.
pub(crate) struct DataspaceEmitRequest<'a> {
    pub(crate) peers_path: &'a Path,
    pub(crate) local_host: &'a str,
    pub(crate) timeout_ms: u64,
    pub(crate) minify_plan: Option<&'a Path>,
    pub(crate) out: Option<&'a Path>,
    pub(crate) is_json: bool,
}

/// Request for `mantle aspen-mesh dag-plan`.
pub(crate) struct DagPlanRequest<'a> {
    pub(crate) minify_plan: &'a Path,
    pub(crate) dataspace: &'a Path,
    pub(crate) out: Option<&'a Path>,
    pub(crate) is_json: bool,
}

/// Request for `mantle aspen-mesh canary-admit`.
pub(crate) struct CanaryAdmitRequest<'a> {
    pub(crate) dataspace: &'a Path,
    pub(crate) witnesses: &'a [PathBuf],
    pub(crate) min_live_peers: u32,
    pub(crate) out: Option<&'a Path>,
    pub(crate) is_json: bool,
}

fn now_epoch_ms() -> u64 {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn read_bounded_json_file(path: &Path, label: &str) -> Result<Vec<u8>, RunError> {
    assert!(!label.is_empty(), "label must not be empty");
    let meta = fs::metadata(path).map_err(|err| RunError::Build(format!("{label}: stat {}: {err}", path.display())))?;
    if meta.len() > MAX_JSON_INPUT_BYTES {
        return Err(RunError::Build(format!(
            "{label}: {} exceeds maximum allowed size ({MAX_JSON_INPUT_BYTES} bytes)",
            path.display()
        )));
    }
    let bytes = fs::read(path).map_err(|err| RunError::Build(format!("{label}: read {}: {err}", path.display())))?;
    assert!(u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= MAX_JSON_INPUT_BYTES);
    Ok(bytes)
}

fn probe_single_iroh_peer(peer: &FleetCasPeer, timeout_ms: u64, observed_ms: u64) -> PeerHealthSample {
    assert!(!peer.host.is_empty(), "peer host must not be empty");
    let port = peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT);
    assert!(port > 0, "iroh peer port must be non-zero");
    let started = Instant::now();
    let probe_result = (|| -> Result<(), String> {
        let endpoint_id = parse_iroh_endpoint_id(&peer.cache_endpoint).map_err(|e| e.to_string())?;
        let ip: IpAddr = peer.address.parse().map_err(|e: std::net::AddrParseError| e.to_string())?;
        let addr = SocketAddr::new(ip, port);
        let client = CasIrohClient::new(Duration::from_millis(timeout_ms)).map_err(|e| e.to_string())?;
        client.register_peer(endpoint_id, addr).map_err(|e| e.to_string())?;
        let probe_id = CasObjectId::from_bytes(b"mantle-iroh-mesh-health-probe-v1");
        let _ = client.get_object(&endpoint_id, IROH_CAS_ALPN, &probe_id).map_err(|e| e.to_string())?;
        Ok(())
    })();
    let rtt_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (reachability, is_reachable, consecutive_failures, error_detail) = match probe_result {
        Ok(()) => (PeerReachability::Reachable, true, 0, None),
        Err(detail) => (PeerReachability::Unreachable, false, 1, Some(detail)),
    };
    let circuit =
        classify_peer_circuit(reachability, rtt_ms, consecutive_failures, observed_ms, DEFAULT_CIRCUIT_COOLDOWN_MS);
    PeerHealthSample {
        host: peer.host.clone(),
        address: peer.address.clone(),
        iroh_port: port,
        is_reachable,
        rtt_ms,
        consecutive_failures,
        observed_epoch_ms: observed_ms,
        circuit,
        error_detail,
    }
}

/// Probe all remote peers in `manifest` concurrently over Ed25519-pinned Iroh QUIC.
pub(crate) fn probe_fleet_peers_parallel(
    manifest: &FleetCasPeerManifest,
    local_host: &str,
    timeout_ms: u64,
) -> MeshHealthSnapshot {
    assert!(!local_host.is_empty(), "local_host must not be empty");
    let bounded_timeout = timeout_ms.clamp(100, 15_000);
    let observed_ms = now_epoch_ms();
    let remote_peers: Vec<&FleetCasPeer> = manifest.peers.iter().filter(|p| p.host != local_host).collect();
    let mut samples: Vec<PeerHealthSample> = std::thread::scope(|scope| {
        let handles: Vec<_> = remote_peers
            .iter()
            .map(|peer| scope.spawn(move || probe_single_iroh_peer(peer, bounded_timeout, observed_ms)))
            .collect();
        handles.into_iter().filter_map(|handle| handle.join().ok()).collect()
    });
    samples.sort_by(|left, right| {
        right
            .is_reachable
            .cmp(&left.is_reachable)
            .then_with(|| left.rtt_ms.cmp(&right.rtt_ms))
            .then_with(|| left.host.cmp(&right.host))
    });
    let healthy_peer_count = u32::try_from(samples.iter().filter(|s| s.is_reachable).count()).unwrap_or(u32::MAX);
    let open_circuit_peer_count =
        u32::try_from(samples.iter().filter(|s| matches!(s.circuit, PeerCircuitState::OpenCircuit { .. })).count())
            .unwrap_or(u32::MAX);
    assert_eq!(
        healthy_peer_count.saturating_add(open_circuit_peer_count),
        u32::try_from(samples.len()).unwrap_or(u32::MAX)
    );
    MeshHealthSnapshot {
        schema: String::from(MESH_HEALTH_SCHEMA),
        local_host: String::from(local_host),
        observed_epoch_ms: observed_ms,
        healthy_peer_count,
        open_circuit_peer_count,
        samples,
    }
}

fn write_json_atomic<T: serde::Serialize>(value: &T, out: Option<&Path>, label: &str) -> Result<(), RunError> {
    assert!(!label.is_empty(), "label must not be empty");
    let Some(path) = out else {
        return Ok(());
    };
    if path.as_os_str().is_empty() {
        return Err(RunError::Build(format!("{label}: output path must not be empty")));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("{label}: create {}: {err}", parent.display())))?;
    }
    let encoded =
        serde_json::to_string_pretty(value).map_err(|err| RunError::Internal(format!("{label}: encode: {err}")))?;
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("out"),
        std::process::id(),
        now_epoch_ms()
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, format!("{encoded}\n"))
        .map_err(|err| RunError::Internal(format!("{label}: write {}: {err}", tmp_path.display())))?;
    fs::rename(&tmp_path, path)
        .map_err(|err| RunError::Internal(format!("{label}: rename {}: {err}", path.display())))?;
    assert!(path.is_file());
    Ok(())
}

/// Execute `mantle rust-cache mesh-probe`.
pub(crate) fn run_mesh_probe(request: MeshProbeRequest<'_>) -> Result<MeshHealthSnapshot, RunError> {
    if request.local_host.is_empty() {
        return Err(RunError::Build(String::from("mesh-probe: --host must not be empty")));
    }
    if request.timeout_ms == 0 {
        return Err(RunError::Build(String::from("mesh-probe: --timeout-ms must be positive")));
    }
    let manifest = load_fleet_cas_peers(request.peers_path).map_err(|err| RunError::Build(err.to_string()))?;
    let snapshot = probe_fleet_peers_parallel(&manifest, request.local_host, request.timeout_ms);
    write_json_atomic(&snapshot, request.out, "mesh-probe")?;
    if request.is_json {
        let compact =
            serde_json::to_string(&snapshot).map_err(|err| RunError::Internal(format!("mesh-probe: json: {err}")))?;
        println!("{compact}");
    } else {
        println!(
            "iroh mesh probe (local={}, healthy={}, open_circuit={}):",
            snapshot.local_host, snapshot.healthy_peer_count, snapshot.open_circuit_peer_count
        );
        for sample in &snapshot.samples {
            let state = if sample.is_reachable { "HEALTHY" } else { "OPEN-CIRCUIT" };
            println!(
                "  {:<18} {:<15}:{}  {:>4}ms  {}",
                sample.host, sample.address, sample.iroh_port, sample.rtt_ms, state
            );
        }
    }
    assert_eq!(snapshot.local_host, request.local_host);
    Ok(snapshot)
}

fn peer_system_triple(peer: &FleetCasPeer) -> String {
    if peer.capabilities.iter().any(|c| c == "aarch64-linux") {
        String::from("aarch64-linux")
    } else if peer.capabilities.iter().any(|c| c == "aarch64-darwin") {
        String::from("aarch64-darwin")
    } else if peer.capabilities.iter().any(|c| c == "x86_64-darwin") {
        String::from("x86_64-darwin")
    } else {
        String::from("x86_64-linux")
    }
}

fn build_host_alive_assertion(peer: &FleetCasPeer, port: u16, rtt_ms: u64, observed_ms: u64) -> DataspaceAssertion {
    assert!(!peer.host.is_empty(), "peer host must not be empty");
    assert!(port > 0, "peer port must be non-zero");
    DataspaceAssertion::HostAlive {
        host: peer.host.clone(),
        system: peer_system_triple(peer),
        role: peer.role.clone(),
        iroh_endpoint_id: peer.cache_endpoint.clone(),
        direct_lan_addr: format!("{}:{port}", peer.address),
        rtt_ms,
        capabilities: peer.capabilities.clone(),
        asserted_epoch_ms: observed_ms,
        lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
    }
}

/// Execute `mantle aspen-mesh dataspace-emit`.
pub(crate) fn run_aspen_dataspace_emit(request: DataspaceEmitRequest<'_>) -> Result<AspenDataspaceSnapshot, RunError> {
    if request.local_host.is_empty() {
        return Err(RunError::Build(String::from("aspen-mesh: --host must not be empty")));
    }
    if request.timeout_ms == 0 {
        return Err(RunError::Build(String::from("aspen-mesh: --timeout-ms must be positive")));
    }
    let manifest = load_fleet_cas_peers(request.peers_path).map_err(|err| RunError::Build(err.to_string()))?;
    let probe = probe_fleet_peers_parallel(&manifest, request.local_host, request.timeout_ms);
    let mut assertions = Vec::new();
    let mut offline_hosts = Vec::new();

    if let Some(local_peer) = manifest.peers.iter().find(|p| p.host == request.local_host) {
        let port = local_peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT);
        assertions.push(build_host_alive_assertion(local_peer, port, 0, probe.observed_epoch_ms));
    }
    for sample in &probe.samples {
        if !sample.is_reachable {
            offline_hosts.push(sample.host.clone());
        } else if let Some(peer) = manifest.peers.iter().find(|p| p.host == sample.host) {
            assertions.push(build_host_alive_assertion(peer, sample.iroh_port, sample.rtt_ms, probe.observed_epoch_ms));
        }
    }
    if let Some(plan_path) = request.minify_plan {
        let bytes = read_bounded_json_file(plan_path, "aspen-mesh")?;
        let plan: MinifyPlan = serde_json::from_slice(&bytes)
            .map_err(|err| RunError::Build(format!("aspen-mesh: invalid minify plan: {err}")))?;
        assertions.push(DataspaceAssertion::MinifiedCatalogReady {
            catalog_identity_blake3: plan.catalog_identity_blake3,
            plan_identity_blake3: plan.plan_identity_blake3,
            minified_node_count: plan.minified_node_count,
            cse_group_count: plan.cohort_cse_group_count,
        });
    }

    let snapshot = seal_dataspace_snapshot(request.local_host, probe.observed_epoch_ms, assertions, offline_hosts)
        .map_err(|err| RunError::Build(format!("aspen-mesh: dataspace seal failed: {:?}", err.diagnostics)))?;
    assert!(snapshot.live_host_count <= u32::try_from(manifest.peers.len()).unwrap_or(u32::MAX));
    write_json_atomic(&snapshot, request.out, "aspen-dataspace")?;
    if request.is_json {
        println!(
            "{}",
            serde_json::to_string(&snapshot).map_err(|err| RunError::Internal(format!("aspen-mesh: json: {err}")))?
        );
    } else {
        println!(
            "aspen dataspace {}: live_hosts={}, retracted_hosts={:?}, assertions={}",
            &snapshot.snapshot_digest_blake3[..12],
            snapshot.live_host_count,
            snapshot.retracted_hosts,
            snapshot.assertions.len()
        );
    }
    Ok(snapshot)
}

/// Execute `mantle aspen-mesh dag-plan`.
pub(crate) fn run_aspen_dag_plan(request: DagPlanRequest<'_>) -> Result<AspenDagFanoutPlan, RunError> {
    let plan_bytes = read_bounded_json_file(request.minify_plan, "aspen-mesh")?;
    let plan: MinifyPlan = serde_json::from_slice(&plan_bytes)
        .map_err(|err| RunError::Build(format!("aspen-mesh: invalid minify plan: {err}")))?;
    let ds_bytes = read_bounded_json_file(request.dataspace, "aspen-mesh")?;
    let snapshot: AspenDataspaceSnapshot = serde_json::from_slice(&ds_bytes)
        .map_err(|err| RunError::Build(format!("aspen-mesh: invalid dataspace snapshot: {err}")))?;

    let fanout = plan_aspen_dag_fanout(&plan, &snapshot, now_epoch_ms())
        .map_err(|err| RunError::Build(format!("aspen-mesh: dag fanout failed: {:?}", err.diagnostics)))?;
    assert!(fanout.scheduled_node_count <= fanout.total_node_count);
    write_json_atomic(&fanout, request.out, "aspen-dag-plan")?;
    if request.is_json {
        println!(
            "{}",
            serde_json::to_string(&fanout).map_err(|err| RunError::Internal(format!("aspen-mesh: json: {err}")))?
        );
    } else {
        println!(
            "aspen dag fanout {}: {}/{} nodes scheduled across {} tickets (excluded offline: {:?})",
            &fanout.fanout_digest_blake3[..12],
            fanout.scheduled_node_count,
            fanout.total_node_count,
            fanout.tickets.len(),
            fanout.excluded_offline_hosts
        );
        for ticket in &fanout.tickets {
            println!(
                "  ticket {} -> {} ({}) nodes={} cse_groups={} allow_network={}",
                &ticket.ticket_id_blake3[..12],
                ticket.target_host,
                ticket.system,
                ticket.node_ids.len(),
                ticket.shared_probe_group_ids.len(),
                ticket.allow_network
            );
        }
    }
    Ok(fanout)
}

/// Execute `mantle aspen-mesh canary-admit`.
pub(crate) fn run_aspen_canary_admit(request: CanaryAdmitRequest<'_>) -> Result<CanaryAdmissionDecision, RunError> {
    if request.min_live_peers == 0 {
        return Err(RunError::Build(String::from("aspen-mesh: --min-live-peers must be at least 1")));
    }
    let ds_bytes = read_bounded_json_file(request.dataspace, "aspen-mesh")?;
    let snapshot: AspenDataspaceSnapshot = serde_json::from_slice(&ds_bytes)
        .map_err(|err| RunError::Build(format!("aspen-mesh: invalid dataspace snapshot: {err}")))?;
    let mut witnesses = Vec::with_capacity(request.witnesses.len());
    for path in request.witnesses {
        let bytes = read_bounded_json_file(path, "aspen-mesh")?;
        let witness: EquivalenceWitness = serde_json::from_slice(&bytes)
            .map_err(|err| RunError::Build(format!("aspen-mesh: invalid witness {}: {err}", path.display())))?;
        witnesses.push(witness);
    }
    let decision = admit_canary_rollout(&snapshot, &witnesses, request.min_live_peers, now_epoch_ms())
        .map_err(|err| RunError::Build(format!("aspen-mesh: canary admit failed: {:?}", err.diagnostics)))?;
    assert!(!request.witnesses.is_empty() || matches!(decision, CanaryAdmissionDecision::Denied { .. }));
    write_json_atomic(&decision, request.out, "aspen-canary-admit")?;
    if request.is_json {
        println!(
            "{}",
            serde_json::to_string(&decision).map_err(|err| RunError::Internal(format!("aspen-mesh: json: {err}")))?
        );
    }
    match &decision {
        CanaryAdmissionDecision::Admitted {
            admission_digest_blake3,
            canary_host_order,
            verified_witness_count,
            live_peer_count,
            ..
        } => {
            if !request.is_json {
                println!(
                    "ADMITTED canary rollout {}: order={:?} witnesses={} live_peers={}",
                    &admission_digest_blake3[..12],
                    canary_host_order,
                    verified_witness_count,
                    live_peer_count
                );
            }
            Ok(decision)
        }
        CanaryAdmissionDecision::Denied { reasons, .. } => {
            Err(RunError::Build(format!("aspen-canary-denied:{}", reasons.join(","))))
        }
    }
}
