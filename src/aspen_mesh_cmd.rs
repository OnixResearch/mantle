//! Imperative shell for live parallel Iroh mesh probing (`mantle rust-cache mesh-probe`)
//! and Aspen / Molten dataspace, capability-scoped DAG fan-out, and canary admission
//! (`mantle aspen-mesh {dataspace-emit, dag-plan, canary-admit}`).

use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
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
const DEFAULT_HEALTH_CACHE_TTL_MS: u64 = 30_000;
const FAST_PROBE_GRACE_AFTER_HEALTHY_MS: u64 = 120;
const MAX_HEALTH_CACHE_BYTES: u64 = 1024 * 1024;
const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
const MAX_JSON_INPUT_BYTES: u64 = 64 * 1024 * 1024;
const ENV_HEALTH_CACHE_DIR: &str = "MANTLE_MESH_HEALTH_CACHE_DIR";
const ENV_HEALTH_CACHE_TTL_MS: &str = "MANTLE_MESH_HEALTH_CACHE_TTL_MS";

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedMeshHealth {
    schema: String,
    manifest_blake3: String,
    snapshot: MeshHealthSnapshot,
}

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

fn manifest_fingerprint_blake3(manifest: &FleetCasPeerManifest, local_host: &str) -> String {
    assert!(!local_host.is_empty(), "local_host must not be empty");
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle-mesh-health-cache-v1\0");
    hasher.update(local_host.as_bytes());
    hasher.update(b"\0");
    hasher.update(manifest.transport.as_bytes());
    for peer in &manifest.peers {
        hasher.update(b"\x1f");
        hasher.update(peer.host.as_bytes());
        hasher.update(b"|");
        hasher.update(peer.address.as_bytes());
        hasher.update(b"|");
        hasher.update(&peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT).to_le_bytes());
        hasher.update(b"|");
        hasher.update(peer.cache_endpoint.as_bytes());
        hasher.update(b"|");
        hasher.update(peer.role.as_bytes());
        for cap in &peer.capabilities {
            hasher.update(b",");
            hasher.update(cap.as_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn mesh_health_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(ENV_HEALTH_CACHE_DIR)
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
        && Path::new(&xdg).is_dir()
    {
        return PathBuf::from(xdg).join("mantle").join("mesh-health");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
        && Path::new(&home).is_dir()
    {
        return PathBuf::from(home).join(".cache").join("mantle").join("mesh-health");
    }
    std::env::temp_dir().join("mantle-mesh-health")
}

fn mesh_health_cache_ttl_ms() -> u64 {
    std::env::var(ENV_HEALTH_CACHE_TTL_MS)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_HEALTH_CACHE_TTL_MS)
}

fn mesh_health_cache_path(cache_dir: &Path, fingerprint: &str) -> PathBuf {
    assert!(fingerprint.len() >= 32, "fingerprint must be 64-char BLAKE3 hex");
    cache_dir.join(format!("{}.json", &fingerprint[..32]))
}

fn load_cached_mesh_health_from_dir(
    cache_dir: &Path,
    manifest: &FleetCasPeerManifest,
    local_host: &str,
    ttl_ms: u64,
    now_ms: u64,
) -> Option<MeshHealthSnapshot> {
    if ttl_ms == 0 {
        return None;
    }
    let fingerprint = manifest_fingerprint_blake3(manifest, local_host);
    let path = mesh_health_cache_path(cache_dir, &fingerprint);
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > MAX_HEALTH_CACHE_BYTES {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let cached: CachedMeshHealth = serde_json::from_slice(&bytes).ok()?;
    if cached.schema != MESH_HEALTH_SCHEMA
        || cached.manifest_blake3 != fingerprint
        || cached.snapshot.local_host != local_host
    {
        return None;
    }
    if now_ms.saturating_sub(cached.snapshot.observed_epoch_ms) > ttl_ms {
        return None;
    }
    Some(cached.snapshot)
}

fn save_cached_mesh_health_to_dir(
    cache_dir: &Path,
    manifest: &FleetCasPeerManifest,
    local_host: &str,
    snapshot: &MeshHealthSnapshot,
    ttl_ms: u64,
) {
    if ttl_ms == 0 {
        return;
    }
    let fingerprint = manifest_fingerprint_blake3(manifest, local_host);
    let path = mesh_health_cache_path(cache_dir, &fingerprint);
    let payload = CachedMeshHealth {
        schema: String::from(MESH_HEALTH_SCHEMA),
        manifest_blake3: fingerprint,
        snapshot: snapshot.clone(),
    };
    let _ = write_json_atomic(&payload, Some(&path), "mesh-health-cache");
}

pub(crate) fn invalidate_cached_mesh_health(manifest: &FleetCasPeerManifest, local_host: &str) {
    let fingerprint = manifest_fingerprint_blake3(manifest, local_host);
    let path = mesh_health_cache_path(&mesh_health_cache_dir(), &fingerprint);
    let _ = fs::remove_file(path);
}

/// Probe remote peers concurrently, shortening the remaining wait to `grace_after_healthy_ms`
/// once the first live peer replies so offline peers never stall a CAS transfer for a full timeout.
pub(crate) fn probe_fleet_peers_fast(
    manifest: &FleetCasPeerManifest,
    local_host: &str,
    timeout_ms: u64,
    grace_after_healthy_ms: u64,
) -> MeshHealthSnapshot {
    assert!(!local_host.is_empty(), "local_host must not be empty");
    let bounded_timeout = timeout_ms.clamp(100, 15_000);
    let bounded_grace = grace_after_healthy_ms.clamp(20, bounded_timeout);
    let observed_ms = now_epoch_ms();
    let started = Instant::now();
    let remote_peers: Vec<FleetCasPeer> = manifest.peers.iter().filter(|p| p.host != local_host).cloned().collect();

    let (tx, rx) = mpsc::channel::<PeerHealthSample>();
    for peer in &remote_peers {
        let tx_peer = tx.clone();
        let peer_owned = peer.clone();
        let _ = std::thread::Builder::new().name(format!("mantle-probe-{}", peer_owned.host)).spawn(move || {
            let sample = probe_single_iroh_peer(&peer_owned, bounded_timeout, observed_ms);
            let _ = tx_peer.send(sample);
        });
    }
    drop(tx);

    let mut received: HashMap<String, PeerHealthSample> = HashMap::with_capacity(remote_peers.len());
    let mut deadline = started + Duration::from_millis(bounded_timeout);
    let mut healthy_seen = false;
    while received.len() < remote_peers.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(sample) => {
                if sample.is_reachable && !healthy_seen {
                    healthy_seen = true;
                    let grace_deadline = Instant::now() + Duration::from_millis(bounded_grace);
                    if grace_deadline < deadline {
                        deadline = grace_deadline;
                    }
                }
                received.insert(sample.host.clone(), sample);
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut samples: Vec<PeerHealthSample> = Vec::with_capacity(remote_peers.len());
    for peer in &remote_peers {
        if let Some(sample) = received.remove(&peer.host) {
            samples.push(sample);
        } else {
            let port = peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT);
            let circuit = classify_peer_circuit(
                PeerReachability::Unreachable,
                elapsed_ms,
                1,
                observed_ms,
                DEFAULT_CIRCUIT_COOLDOWN_MS,
            );
            samples.push(PeerHealthSample {
                host: peer.host.clone(),
                address: peer.address.clone(),
                iroh_port: port,
                is_reachable: false,
                rtt_ms: elapsed_ms,
                consecutive_failures: 1,
                observed_epoch_ms: observed_ms,
                circuit,
                error_detail: Some(String::from("probe timed out after healthy peer quorum")),
            });
        }
    }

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

/// Obtain a health snapshot for `RankedCasSession`: returns a fresh cached snapshot in <0.2ms
/// when available, or runs a fast grace-window probe and updates the local health cache.
pub(crate) fn probe_fleet_peers_for_session(
    manifest: &FleetCasPeerManifest,
    local_host: &str,
    allow_cache: bool,
) -> (MeshHealthSnapshot, bool) {
    let cache_dir = mesh_health_cache_dir();
    let ttl_ms = mesh_health_cache_ttl_ms();
    if allow_cache
        && let Some(cached) = load_cached_mesh_health_from_dir(&cache_dir, manifest, local_host, ttl_ms, now_epoch_ms())
    {
        return (cached, true);
    }
    let snapshot =
        probe_fleet_peers_fast(manifest, local_host, DEFAULT_PROBE_TIMEOUT_MS, FAST_PROBE_GRACE_AFTER_HEALTHY_MS);
    save_cached_mesh_health_to_dir(&cache_dir, manifest, local_host, &snapshot, ttl_ms);
    (snapshot, false)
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
    save_cached_mesh_health_to_dir(
        &mesh_health_cache_dir(),
        &manifest,
        request.local_host,
        &snapshot,
        mesh_health_cache_ttl_ms(),
    );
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
    save_cached_mesh_health_to_dir(
        &mesh_health_cache_dir(),
        &manifest,
        request.local_host,
        &probe,
        mesh_health_cache_ttl_ms(),
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest(port: u16) -> FleetCasPeerManifest {
        FleetCasPeerManifest {
            schema: String::from("mantle-cas-peers-v2"),
            store_prefix: String::from("/nix/store"),
            transport: String::from("iroh"),
            peers: vec![
                FleetCasPeer {
                    host: String::from("local-host"),
                    address: String::from("127.0.0.1"),
                    cache_endpoint: String::from(
                        "iroh://0000000000000000000000000000000000000000000000000000000000000001",
                    ),
                    role: String::from("workstation"),
                    capabilities: vec![String::from("rust-cache")],
                    transport: String::from("iroh"),
                    iroh_port: Some(port),
                },
                FleetCasPeer {
                    host: String::from("peer-a"),
                    address: String::from("127.0.0.1"),
                    cache_endpoint: String::from(
                        "iroh://0000000000000000000000000000000000000000000000000000000000000002",
                    ),
                    role: String::from("builder"),
                    capabilities: vec![String::from("rust-cache")],
                    transport: String::from("iroh"),
                    iroh_port: Some(port.saturating_add(1)),
                },
            ],
        }
    }

    fn sample_snapshot(observed_ms: u64) -> MeshHealthSnapshot {
        MeshHealthSnapshot {
            schema: String::from(MESH_HEALTH_SCHEMA),
            local_host: String::from("local-host"),
            observed_epoch_ms: observed_ms,
            healthy_peer_count: 1,
            open_circuit_peer_count: 0,
            samples: vec![PeerHealthSample {
                host: String::from("peer-a"),
                address: String::from("127.0.0.1"),
                iroh_port: 19002,
                is_reachable: true,
                rtt_ms: 4,
                consecutive_failures: 0,
                observed_epoch_ms: observed_ms,
                circuit: classify_peer_circuit(
                    PeerReachability::Reachable,
                    4,
                    0,
                    observed_ms,
                    DEFAULT_CIRCUIT_COOLDOWN_MS,
                ),
                error_detail: None,
            }],
        }
    }

    #[test]
    fn health_cache_roundtrip_respects_ttl_and_manifest_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = sample_manifest(19001);
        let snapshot = sample_snapshot(100_000);
        save_cached_mesh_health_to_dir(tmp.path(), &manifest, "local-host", &snapshot, 30_000);

        // Fresh hit within TTL.
        let hit = load_cached_mesh_health_from_dir(tmp.path(), &manifest, "local-host", 30_000, 110_000)
            .expect("expected fresh cache hit");
        assert_eq!(hit.healthy_peer_count, 1);
        assert_eq!(hit.samples[0].host, "peer-a");

        // Expired past TTL.
        let expired = load_cached_mesh_health_from_dir(tmp.path(), &manifest, "local-host", 30_000, 130_001);
        assert!(expired.is_none(), "expired cache entry must be rejected");

        // Disabled when TTL is 0.
        let disabled = load_cached_mesh_health_from_dir(tmp.path(), &manifest, "local-host", 0, 100_001);
        assert!(disabled.is_none(), "ttl=0 must disable cache");

        // Changed manifest fingerprint misses cleanly.
        let changed = sample_manifest(19999);
        let miss = load_cached_mesh_health_from_dir(tmp.path(), &changed, "local-host", 30_000, 100_001);
        assert!(miss.is_none(), "modified manifest must not reuse stale peer health");
    }
}
