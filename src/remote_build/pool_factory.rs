//! Pool executor factory: per-endpoint dispatches plus the placement selector.
//!
//! The pipeline hands over its opened store; this module clones the owned
//! transfer capability into each endpoint executor and builds the selector from
//! the admitted pool and the caller's scheduling preference order.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crunch_build::distributed::PoolDispatch;
use crunch_build::distributed::PoolEndpointService;
use crunch_build::distributed::PoolGoalExecutor;
use crunch_build::distributed::PoolGoalSelector;
use crunch_build::distributed::PoolSelectionError;
use crunch_build::distributed::PreparedPoolGoal;
use crunch_build::distributed::RemoteFailureDebugPolicy;
use crunch_build::distributed::RemoteResourceRequirements;
use crunch_build::distributed::RemoteTransferPolicy;
use crunch_build::distributed::RemoteWorkerResourceInventory;
use crunch_pipeline::PoolExecutorFactory;
use crunch_remote_core::p2p_protocol::is_valid_target_triple;
use crunch_remote_core::pool::AdmittedPool;
use crunch_remote_core::pool::DeclaredCapabilities;
use crunch_remote_core::pool::GoalPlacement;
use crunch_remote_core::pool::GoalRequirement;
use crunch_remote_core::pool::WorkerFacts;
use crunch_remote_core::pool::plan_goal_placement;
use crunch_remote_core::resource::Capacity;
use crunch_remote_core::resource::NamedResourceFit;
use crunch_remote_core::resource::PlacementPreference;
use mantle_iroh_mesh::SecretKey;
use mantle_iroh_mesh::UnifiedMeshConfig;
use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;

use crate::remote_build::RemoteClientBuildOptions;
use crate::remote_build::RemoteCoordinatorState;
use crate::remote_build::iroh_p2p_transport::MAX_P2P_FRAME_BYTES;
use crate::remote_build::iroh_p2p_transport::MAX_P2P_PAYLOAD_BYTES;
use crate::remote_build::iroh_p2p_transport::MAX_P2P_POOL_RPC_TIMEOUT_SECS;
use crate::remote_build::iroh_p2p_transport::MIN_P2P_POOL_RPC_TIMEOUT_SECS;
use crate::remote_build::iroh_p2p_transport::P2pMeshHandle;
use crate::remote_build::iroh_p2p_transport::P2pPoolEndpointConfig;
use crate::remote_build::iroh_p2p_transport::P2pPoolEndpointDispatch;
use crate::remote_build::iroh_p2p_transport::P2pPoolGoalExecutor;
use crate::remote_build::iroh_p2p_transport::P2pPoolMeshBinding;
use crate::remote_build::iroh_p2p_transport::StaticP2pAdmissionTokenProvider;
use crate::remote_build::iroh_p2p_transport::parse_p2p_worker_endpoint_uri;
use crate::remote_build::iroh_p2p_transport::read_p2p_admission_token_from_owned_fd;
use crate::remote_build::pool_goal_executor::PoolEndpointDispatch;
use crate::remote_build::pool_goal_executor::RemotePoolGoalExecutor;
use crate::remote_farm_config::RemoteTransportMode;

/// Transport-specific execution plan for one admitted pool endpoint.
#[derive(Clone)]
pub enum PoolEndpointTransport {
    /// Framed stdio child transport (`RemoteTransportMode::Stdio`).
    Stdio(Box<RemoteClientBuildOptions>),
    /// Native Iroh 1.5.0 QUIC P2P transport (`RemoteTransportMode::P2p`).
    P2p(Box<P2pPoolEndpointConfig>),
}

/// One endpoint's plan before the store capability is available.
#[derive(Clone)]
pub struct PoolEndpointPlan {
    pub endpoint_name: String,
    pub transport: PoolEndpointTransport,
    pub worker_generation: u64,
    pub worker_concurrency: u32,
    pub resource_inventory: Option<RemoteWorkerResourceInventory>,
    pub failure_debug: RemoteFailureDebugPolicy,
    pub transfer_policy: RemoteTransferPolicy,
    pub state_dir: PathBuf,
    pub capabilities: DeclaredCapabilities,
}

/// Factory that builds a `PoolDispatch` over the pipeline's store.
pub struct RemotePoolExecutorFactory {
    admitted: AdmittedPool,
    endpoints: Vec<PoolEndpointPlan>,
    preferences: Vec<PlacementPreference>,
    local_fallback: bool,
    resource_requirements: Option<RemoteResourceRequirements>,
}

impl std::fmt::Debug for RemotePoolExecutorFactory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemotePoolExecutorFactory")
            .field("endpoints", &self.admitted.endpoint_names())
            .finish_non_exhaustive()
    }
}

impl RemotePoolExecutorFactory {
    /// Admit pre-dispatch local fallback for this factory.
    #[must_use]
    pub fn with_local_fallback(mut self, allowed: bool) -> Self {
        self.local_fallback = allowed;
        self
    }

    /// Attach the operator-declared quantified requirements for every goal.
    #[must_use]
    pub fn with_resource_requirements(mut self, requirements: Option<RemoteResourceRequirements>) -> Self {
        self.resource_requirements = requirements;
        self
    }

    pub fn new(
        admitted: AdmittedPool,
        endpoints: Vec<PoolEndpointPlan>,
        preferences: Vec<PlacementPreference>,
    ) -> Result<Self, String> {
        if endpoints.len() != admitted.endpoint_names().len() {
            return Err("remote-pool-factory-endpoint-count-mismatch".to_string());
        }
        for endpoint in &endpoints {
            if !admitted.endpoint_names().iter().any(|name| name == &endpoint.endpoint_name) {
                return Err("remote-pool-factory-endpoint-not-admitted".to_string());
            }
            if endpoint.worker_concurrency == 0 {
                return Err("remote-pool-factory-worker-concurrency-zero".to_string());
            }
            if let PoolEndpointTransport::P2p(p2p_config) = &endpoint.transport {
                p2p_config.validate()?;
                if p2p_config.target_triple != endpoint.capabilities.system {
                    return Err("remote-pool-factory-p2p-target-triple-mismatch".to_string());
                }
            }
        }
        debug_assert!(!endpoints.is_empty());
        debug_assert!(preferences.len() <= 3);
        Ok(Self {
            admitted,
            endpoints,
            preferences,
            local_fallback: false,
            resource_requirements: None,
        })
    }
}

impl PoolExecutorFactory for RemotePoolExecutorFactory {
    fn create(&self, store: &crunch_store::StoreHandle) -> Result<Arc<PoolDispatch>, String> {
        let transfer = store.owned_transfer_objects();
        let observations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared_ephemeral_mesh = build_shared_ephemeral_p2p_mesh(&self.endpoints)?;
        let mut services = Vec::with_capacity(self.endpoints.len());
        let mut workers = Vec::with_capacity(self.endpoints.len());
        for endpoint in &self.endpoints {
            let executor: Arc<dyn PoolGoalExecutor> = match &endpoint.transport {
                PoolEndpointTransport::Stdio(options) => {
                    let dispatch = PoolEndpointDispatch {
                        options: options.as_ref().clone(),
                        worker_generation: endpoint.worker_generation,
                        worker_concurrency: endpoint.worker_concurrency,
                        resource_inventory: endpoint.resource_inventory.clone(),
                        failure_debug: endpoint.failure_debug.clone(),
                        transfer_policy: endpoint.transfer_policy,
                        state_dir: endpoint.state_dir.clone(),
                        transfer: Some(transfer.clone()),
                        observations: Some(Arc::clone(&observations)),
                    };
                    Arc::new(RemotePoolGoalExecutor::new(dispatch))
                }
                PoolEndpointTransport::P2p(p2p_config) => {
                    p2p_config.validate()?;
                    let mesh = resolve_p2p_mesh_handle(p2p_config, shared_ephemeral_mesh.as_ref())?;
                    let dispatch = P2pPoolEndpointDispatch {
                        endpoint_name: endpoint.endpoint_name.clone(),
                        worker_generation: endpoint.worker_generation,
                        worker_concurrency: endpoint.worker_concurrency,
                        config: p2p_config.as_ref().clone(),
                        mesh,
                        transfer: transfer.clone(),
                        observations: Some(Arc::clone(&observations)),
                    };
                    Arc::new(P2pPoolGoalExecutor::new(dispatch)?)
                }
            };
            services.push(PoolEndpointService::new(endpoint.endpoint_name.clone(), executor));
            workers.push(WorkerFacts {
                endpoint_name: endpoint.endpoint_name.clone(),
                capabilities: endpoint.capabilities.clone(),
                declared_accelerator_classes: Vec::new(),
                worker_generation: endpoint.worker_generation,
                remaining: Capacity {
                    cpu_units: 0,
                    memory_bytes: 0,
                    scratch_bytes: 0,
                },
                named: NamedResourceFit {
                    is_empty: true,
                    is_constrained: false,
                },
                resource_fit: 0,
                content_locality: 0,
                transfer_cost: 0,
            });
        }
        let selector: Arc<dyn PoolGoalSelector> = Arc::new(PoolPolicySelector {
            admitted: self.admitted.clone(),
            workers,
            preferences: self.preferences.clone(),
            inventories: self.endpoints.iter().map(|endpoint| endpoint.resource_inventory.clone()).collect(),
            state_dirs: self.endpoints.iter().map(|endpoint| endpoint.state_dir.clone()).collect(),
        });
        PoolDispatch::new(services, selector)
            .map(|dispatch| dispatch.with_session_limit(self.admitted.session().max_concurrency))
            .map(|dispatch| dispatch.with_local_fallback(self.local_fallback))
            .map(|dispatch| dispatch.with_resource_requirements(self.resource_requirements.clone()))
            .map(|dispatch| dispatch.with_observation_sink(Arc::clone(&observations)))
            .map(Arc::new)
            .map_err(|error| error.to_string())
    }
}

struct StoreMeshEndpointPolicy {
    is_bind_loopback_only: bool,
    is_relay_enabled: bool,
}

fn build_store_mesh_config(policy: StoreMeshEndpointPolicy, rpc_timeout: Duration) -> StoreMeshConfig {
    StoreMeshConfig {
        bind_loopback_only: policy.is_bind_loopback_only,
        relay_enabled: policy.is_relay_enabled,
        rpc_timeout,
        max_concurrent_lookup_streams: mantle_iroh_mesh::store_mesh::DEFAULT_MAX_CONCURRENT_LOOKUP_STREAMS,
        max_concurrent_blob_connections: mantle_iroh_mesh::store_mesh::DEFAULT_MAX_CONCURRENT_BLOB_CONNECTIONS,
        max_local_published_artifacts: mantle_iroh_mesh::store_mesh::MAX_LOCAL_PUBLISHED_ARTIFACTS,
        max_local_published_bytes: mantle_iroh_mesh::store_mesh::MAX_LOCAL_PUBLISHED_BYTES,
        gossip_topic_id: mantle_iroh_mesh::store_mesh::topic_id_for_label(
            mantle_iroh_mesh::store_mesh::STORE_HAVE_GOSSIP_TOPIC_LABEL,
        ),
        gossip_expiry_horizon: mantle_iroh_mesh::store_mesh::DEFAULT_GOSSIP_EXPIRY_HORIZON,
        gossip_expiry_check_interval: mantle_iroh_mesh::store_mesh::DEFAULT_GOSSIP_EXPIRY_CHECK_INTERVAL,
        clock: mantle_iroh_mesh::store_mesh::StoreMeshClock::monotonic(),
    }
}

fn default_remote_transfer_policy() -> RemoteTransferPolicy {
    RemoteTransferPolicy {
        chunk_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHUNK_BYTES,
        in_flight_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IN_FLIGHT_BYTES,
        in_flight_chunks_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IN_FLIGHT_CHUNKS,
        buffered_chunks_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_BUFFERED_CHUNKS,
        artifact_count_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_ARTIFACTS,
        chunk_count_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHUNKS,
        total_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_TOTAL_BYTES,
        checkpoint_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHECKPOINT_BYTES,
        idle_progress_steps_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IDLE_PROGRESS_STEPS,
        replay_rounds_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_REPLAY_ROUNDS,
        control_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CONTROL_BYTES,
    }
}

fn build_shared_ephemeral_p2p_mesh(endpoints: &[PoolEndpointPlan]) -> Result<Option<Arc<P2pMeshHandle>>, String> {
    let mut worker_addrs = Vec::with_capacity(endpoints.len());
    let mut max_rpc_timeout = Duration::from_secs(MIN_P2P_POOL_RPC_TIMEOUT_SECS);
    let mut is_bind_loopback_only = true;
    let mut is_relay_enabled = false;

    for endpoint in endpoints {
        if let PoolEndpointTransport::P2p(cfg) = &endpoint.transport
            && let P2pPoolMeshBinding::BindEphemeral {
                secret_key: None,
                store_config,
            } = &cfg.mesh_binding
        {
            worker_addrs.push(cfg.worker_addr.clone());
            max_rpc_timeout = max_rpc_timeout.max(cfg.rpc_timeout);
            is_bind_loopback_only = is_bind_loopback_only && store_config.bind_loopback_only;
            is_relay_enabled = is_relay_enabled || store_config.relay_enabled;
        }
    }

    if worker_addrs.is_empty() {
        return Ok(None);
    }

    let secret_key = SecretKey::generate();
    let mut allowlist = Vec::with_capacity(worker_addrs.len().saturating_add(1));
    allowlist.push(secret_key.public());
    for addr in &worker_addrs {
        allowlist.push(addr.id);
    }
    let policy = StoreMeshPeerPolicy::from_endpoint_ids(allowlist)
        .map_err(|err| format!("remote-p2p:shared-peer-policy-invalid:{err}"))?;
    let clamped_timeout = max_rpc_timeout.min(Duration::from_secs(MAX_P2P_POOL_RPC_TIMEOUT_SECS));
    let store_config = build_store_mesh_config(
        StoreMeshEndpointPolicy {
            is_bind_loopback_only,
            is_relay_enabled,
        },
        clamped_timeout,
    );
    let mesh = P2pMeshHandle::bind_ephemeral(
        secret_key,
        UnifiedMeshConfig {
            bind_port: Some(0),
            store_config,
        },
        policy,
        max_rpc_timeout,
    )?;
    let node = mesh.node()?;
    for addr in &worker_addrs {
        node.register_peer_addr(addr).map_err(|err| format!("remote-p2p:register-peer-addr-failed:{err}"))?;
    }
    Ok(Some(Arc::new(mesh)))
}

fn resolve_p2p_mesh_handle(
    config: &P2pPoolEndpointConfig,
    shared_ephemeral: Option<&Arc<P2pMeshHandle>>,
) -> Result<Arc<P2pMeshHandle>, String> {
    match &config.mesh_binding {
        #[cfg(test)]
        P2pPoolMeshBinding::ExistingNode(node) => {
            if !node.policy().is_allowed(&config.worker_addr.id) {
                return Err("remote-p2p:worker-not-allowlisted".to_owned());
            }
            node.register_peer_addr(&config.worker_addr)
                .map_err(|err| format!("remote-p2p:register-peer-addr-failed:{err}"))?;
            Ok(Arc::new(P2pMeshHandle::from_existing(Arc::clone(node))))
        }
        P2pPoolMeshBinding::BindEphemeral { secret_key: None, .. } => {
            shared_ephemeral.cloned().ok_or_else(|| "remote-p2p:shared-ephemeral-mesh-missing".to_owned())
        }
        P2pPoolMeshBinding::BindEphemeral {
            secret_key: Some(key),
            store_config,
        } => {
            let policy = StoreMeshPeerPolicy::from_endpoint_ids([key.public(), config.worker_addr.id])
                .map_err(|err| format!("remote-p2p:ephemeral-peer-policy-invalid:{err}"))?;
            let mut cfg = store_config.as_ref().clone();
            cfg.rpc_timeout = config.rpc_timeout.min(Duration::from_secs(MAX_P2P_POOL_RPC_TIMEOUT_SECS));
            let mesh = P2pMeshHandle::bind_ephemeral(
                key.as_ref().clone(),
                UnifiedMeshConfig {
                    bind_port: Some(0),
                    store_config: cfg,
                },
                policy,
                config.rpc_timeout,
            )?;
            mesh.node()?
                .register_peer_addr(&config.worker_addr)
                .map_err(|err| format!("remote-p2p:register-peer-addr-failed:{err}"))?;
            Ok(Arc::new(mesh))
        }
    }
}

/// Selects an endpoint from resolved goal facts through the pool placement core.
struct PoolPolicySelector {
    admitted: AdmittedPool,
    workers: Vec<WorkerFacts>,
    preferences: Vec<PlacementPreference>,
    inventories: Vec<Option<RemoteWorkerResourceInventory>>,
    state_dirs: Vec<PathBuf>,
}

impl PoolPolicySelector {
    /// Rebuild worker facts with the capacity currently remaining after live
    /// leases. An endpoint without a declared inventory keeps unknown (zero)
    /// capacity, so a quantified goal cannot be placed by inference.
    fn worker_facts_with_current_capacity(&self) -> Result<Vec<WorkerFacts>, PoolSelectionError> {
        debug_assert_eq!(self.workers.len(), self.inventories.len());
        debug_assert_eq!(self.workers.len(), self.state_dirs.len());
        let mut facts = self.workers.clone();
        let unique_state_dirs: std::collections::BTreeSet<&Path> = self
            .inventories
            .iter()
            .enumerate()
            .filter_map(|(index, inventory)| inventory.as_ref().map(|_| self.state_dirs[index].as_path()))
            .collect();
        let states: std::collections::BTreeMap<&Path, RemoteCoordinatorState> = unique_state_dirs
            .into_iter()
            .map(|state_dir| {
                let state = crate::remote_build::load_coordinator_state(state_dir)
                    .map_err(|_| PoolSelectionError::CapacitySnapshotInvalid)?;
                Ok((state_dir, state))
            })
            .collect::<Result<_, PoolSelectionError>>()?;
        for (index, inventory) in self.inventories.iter().enumerate() {
            let Some(inventory) = inventory else {
                continue;
            };
            let state_dir = self.state_dirs[index].as_path();
            let state = states.get(state_dir).ok_or(PoolSelectionError::CapacitySnapshotInvalid)?;
            let leases = state.resource_leases.values().cloned().collect::<Vec<_>>();
            let remaining = crunch_build::distributed::remote_resource_remaining_capacity(
                &facts[index].endpoint_name,
                inventory,
                &leases,
            )
            .map_err(|_| PoolSelectionError::CapacitySnapshotInvalid)?;
            facts[index].remaining = Capacity {
                cpu_units: remaining.cpu_units,
                memory_bytes: remaining.memory_bytes,
                scratch_bytes: remaining.scratch_bytes,
            };
        }
        Ok(facts)
    }
}

impl PoolGoalSelector for PoolPolicySelector {
    fn select(&self, goal: &PreparedPoolGoal, endpoint_ids: &[String]) -> Result<usize, PoolSelectionError> {
        let is_named_resources_required = goal.resource_requirements.as_ref().is_some_and(|requirements| {
            !requirements.quantities.accelerators.is_empty() || !requirements.quantities.named_tokens.is_empty()
        });
        let requirement = GoalRequirement {
            system: goal.system.clone(),
            sandbox_mode: goal.required_sandbox_mode.clone(),
            network_mode: goal.required_network_mode.clone(),
            required_features: goal.required_features.clone(),
            required_accelerator_classes: goal.semantic_accelerator_classes.clone(),
            requested: goal.requested,
            requires_named_resources: is_named_resources_required,
        };
        let workers = self.worker_facts_with_current_capacity()?;
        match plan_goal_placement(&self.admitted, &requirement, &workers, self.preferences.iter().copied()) {
            GoalPlacement::Selected { endpoint_name, .. } => {
                endpoint_ids.iter().position(|id| id == &endpoint_name).ok_or(PoolSelectionError::NoFit)
            }
            GoalPlacement::Unplaceable { .. } => Err(PoolSelectionError::NoFit),
        }
    }
}

/// Inputs for constructing the factory from operator configuration.
pub struct PoolFactoryInput<'a> {
    pub farm_path: &'a Path,
    pub pool_id: &'a str,
    pub bindings: &'a crate::remote_build::endpoint_config::RemoteEndpointBindingConfig,
    pub ticket_fds: &'a [String],
    pub store_prefix: &'a str,
    pub state_dir: &'a Path,
    pub now_unix_s: u64,
    pub build_time_limit_secs: u64,
    pub preferences: Vec<PlacementPreference>,
    pub resource_requirements: Option<RemoteResourceRequirements>,
}

/// Validate a pool selection without credentials, tickets, or dispatch.
///
/// Plan mode uses this: the evaluated pool must exist, every selected endpoint
/// must resolve its current binding, and each transport program must match its
/// declared BLAKE3 identity. Ticket descriptors and executor construction are
/// deliberately skipped.
pub fn plan_pool_selection(
    farm_path: &Path,
    pool_id: &str,
    bindings: &crate::remote_build::endpoint_config::RemoteEndpointBindingConfig,
) -> Result<(), crate::errors::RunError> {
    let farm = crate::remote_farm_config::load_remote_build_farm_config(farm_path)
        .map_err(|reason| crate::errors::RunError::Internal(format!("remote-pool:config-invalid:{reason}")))?;
    let pool = farm
        .pools
        .iter()
        .find(|pool| pool.pool_id == pool_id)
        .ok_or_else(|| crate::errors::RunError::Internal("remote-pool:pool-unknown".to_string()))?;
    crate::remote_build::pool_config::project_pool_selection(&farm, pool_id, bindings)?;
    crate::remote_build::pool_config::verify_transport_programs(pool)?;
    Ok(())
}

/// Project the configured pool, admit it against current bindings and caller
/// descriptors, and build the per-endpoint plans the factory needs.
pub fn plan_pool_factory(input: PoolFactoryInput<'_>) -> Result<RemotePoolExecutorFactory, crate::errors::RunError> {
    let farm = crate::remote_farm_config::load_remote_build_farm_config(input.farm_path)
        .map_err(|reason| crate::errors::RunError::Internal(format!("remote-pool:config-invalid:{reason}")))?;
    let pool = farm
        .pools
        .iter()
        .find(|pool| pool.pool_id == input.pool_id)
        .ok_or_else(|| crate::errors::RunError::Internal("remote-pool:pool-unknown".to_string()))?;
    let selection = crate::remote_build::pool_config::project_pool_selection(&farm, input.pool_id, input.bindings)?;
    let parsed = crate::remote_build::pool_config::parse_pool_ticket_fds(input.ticket_fds)?;
    crate::remote_build::pool_config::verify_owned_descriptors(&parsed)?;
    let fds: std::collections::BTreeMap<String, i32> =
        parsed.iter().map(|entry| (entry.endpoint_name.clone(), entry.fd)).collect();
    let credentials = pool
        .endpoints
        .iter()
        .map(|endpoint| crunch_remote_core::pool::CallerCredential {
            endpoint_name: endpoint.endpoint_id.clone(),
            reference: endpoint.credential_reference.clone(),
        })
        .collect::<Vec<_>>();
    let records = crate::remote_build::endpoint::EndpointBindingStore::open(&input.bindings.endpoint_state_directory)?
        .records()?;
    let table = crunch_remote_core::endpoint::EndpointBindingTable::from_records(records)
        .map_err(|_| crate::errors::RunError::Internal("remote-pool:binding-table-invalid".to_string()))?;
    let admitted = crunch_remote_core::pool::admits_pool(&selection, &table, &credentials, input.now_unix_s)
        .map_err(|error| crate::errors::RunError::Internal(format!("remote-pool:{error:?}")))?;
    crate::remote_build::pool_config::verify_transport_programs(pool)?;
    let mut plans = Vec::with_capacity(pool.endpoints.len());
    for endpoint in &pool.endpoints {
        plans.push(build_pool_endpoint_plan(&input, endpoint, &fds)?);
    }
    RemotePoolExecutorFactory::new(admitted, plans, input.preferences)
        .map(|factory| {
            factory.with_local_fallback(matches!(
                pool.fallback_policy,
                crate::remote_farm_config::RemoteFallbackPolicy::Always
            ))
        })
        .map(|factory| factory.with_resource_requirements(input.resource_requirements.clone()))
        .map_err(crate::errors::RunError::Internal)
}

fn build_pool_endpoint_plan(
    input: &PoolFactoryInput<'_>,
    endpoint: &crate::remote_farm_config::RemoteEndpoint,
    fds: &std::collections::BTreeMap<String, i32>,
) -> Result<PoolEndpointPlan, crate::errors::RunError> {
    let fd = *fds
        .get(&endpoint.endpoint_id)
        .ok_or_else(|| crate::errors::RunError::Internal("remote-pool:pool-credential-missing".to_string()))?;
    let binding = input
        .bindings
        .build_endpoint(&endpoint.endpoint_id)
        .ok_or_else(|| crate::errors::RunError::Internal("remote-pool:pool-endpoint-binding-missing".to_string()))?;
    let trusted_output_keys: Vec<String> =
        endpoint.trusted_output_keys.iter().map(|key| key.public_key_name.clone()).collect();
    let transport = match endpoint.transport {
        RemoteTransportMode::Stdio => {
            build_stdio_endpoint_transport(input, endpoint, binding, fd, trusted_output_keys)?
        }
        RemoteTransportMode::P2p => build_p2p_endpoint_transport(input, endpoint, fd, trusted_output_keys)?,
        RemoteTransportMode::SshStdio => {
            return Err(crate::errors::RunError::Internal("remote-pool:ssh-stdio-not-wired".to_string()));
        }
    };
    Ok(PoolEndpointPlan {
        endpoint_name: endpoint.endpoint_id.clone(),
        transport,
        worker_generation: endpoint.profile.worker_generation,
        worker_concurrency: endpoint.profile.max_concurrency,
        resource_inventory: endpoint.profile.resource_inventory.clone(),
        failure_debug: crate::remote_build::pool_goal_executor::default_failure_debug_policy(),
        transfer_policy: default_remote_transfer_policy(),
        state_dir: input.state_dir.to_path_buf(),
        capabilities: DeclaredCapabilities {
            system: endpoint.profile.system.clone(),
            sandbox_mode: sandbox_mode_name(endpoint.profile.sandbox_mode).to_string(),
            network_mode: network_mode_name(endpoint.profile.network_mode).to_string(),
            features: endpoint.profile.features.clone(),
        },
    })
}

fn build_stdio_endpoint_transport(
    input: &PoolFactoryInput<'_>,
    endpoint: &crate::remote_farm_config::RemoteEndpoint,
    binding: &crate::remote_build::endpoint_config::BuildEndpointBindingConfig,
    fd: i32,
    trusted_output_keys: Vec<String>,
) -> Result<PoolEndpointTransport, crate::errors::RunError> {
    let ticket = crate::remote_build::read_remote_ticket_credential_from_owned_fd(fd)
        .map_err(crate::errors::RunError::Internal)?;
    Ok(PoolEndpointTransport::Stdio(Box::new(RemoteClientBuildOptions {
        store_prefix: input.store_prefix.to_string(),
        endpoint_binding: Some(binding.endpoint_binding.clone()),
        ticket,
        builder: crate::remote_build::RemoteStdioBuilderCommand {
            endpoint_id: endpoint.endpoint_id.clone(),
            program: PathBuf::from(&endpoint.transport_program),
            args: endpoint.transport_args.clone(),
        },
        trusted_output_keys,
        now_unix_s: input.now_unix_s,
        build_time_limit_secs: input.build_time_limit_secs,
        client_endpoint: None,
        transfer_capabilities: crate::remote_build::RemoteTransferCapabilities::full_only().with_streaming(),
    })))
}

fn build_p2p_endpoint_transport(
    input: &PoolFactoryInput<'_>,
    endpoint: &crate::remote_farm_config::RemoteEndpoint,
    fd: i32,
    trusted_output_keys: Vec<String>,
) -> Result<PoolEndpointTransport, crate::errors::RunError> {
    let worker_addr =
        parse_p2p_worker_endpoint_uri(&endpoint.p2p_endpoint_uri).map_err(crate::errors::RunError::Internal)?;
    if !is_valid_target_triple(&endpoint.profile.system) {
        return Err(crate::errors::RunError::Internal("remote-pool:p2p-target-triple-invalid".to_string()));
    }
    let timeout_secs = input
        .build_time_limit_secs
        .min(endpoint.profile.max_build_time_secs)
        .min(MAX_P2P_POOL_RPC_TIMEOUT_SECS);
    if timeout_secs < MIN_P2P_POOL_RPC_TIMEOUT_SECS {
        return Err(crate::errors::RunError::Internal("remote-pool:p2p-rpc-timeout-invalid".to_string()));
    }
    let max_payload_bytes = usize::try_from(endpoint.profile.max_upload_bytes)
        .unwrap_or(MAX_P2P_PAYLOAD_BYTES)
        .min(MAX_P2P_PAYLOAD_BYTES);
    if max_payload_bytes == 0 {
        return Err(crate::errors::RunError::Internal("remote-pool:p2p-payload-limit-invalid".to_string()));
    }
    let token = read_p2p_admission_token_from_owned_fd(fd).map_err(crate::errors::RunError::Internal)?;
    let admission_provider = Arc::new(
        StaticP2pAdmissionTokenProvider::new(token, &endpoint.profile.system, worker_addr.id)
            .map_err(crate::errors::RunError::Internal)?,
    );
    let store_config = build_store_mesh_config(
        StoreMeshEndpointPolicy {
            is_bind_loopback_only: false,
            is_relay_enabled: false,
        },
        Duration::from_secs(timeout_secs),
    );
    let config = P2pPoolEndpointConfig {
        worker_addr,
        target_triple: endpoint.profile.system.clone(),
        store_prefix: input.store_prefix.to_string(),
        trusted_output_keys,
        rpc_timeout: Duration::from_secs(timeout_secs),
        max_frame_bytes: MAX_P2P_FRAME_BYTES,
        max_payload_bytes,
        admission_provider,
        mesh_binding: P2pPoolMeshBinding::BindEphemeral {
            secret_key: None,
            store_config: Box::new(store_config),
        },
    };
    config.validate().map_err(crate::errors::RunError::Internal)?;
    Ok(PoolEndpointTransport::P2p(Box::new(config)))
}

fn sandbox_mode_name(mode: crate::remote_farm_config::RemoteSandboxMode) -> &'static str {
    match mode {
        crate::remote_farm_config::RemoteSandboxMode::Practical => "practical",
        crate::remote_farm_config::RemoteSandboxMode::Strict => "strict",
    }
}

fn network_mode_name(mode: crate::remote_farm_config::RemoteNetworkMode) -> &'static str {
    match mode {
        crate::remote_farm_config::RemoteNetworkMode::None => "none",
        crate::remote_farm_config::RemoteNetworkMode::Local => "local",
        crate::remote_farm_config::RemoteNetworkMode::Full => "full",
    }
}

#[cfg(test)]
mod tests {
    use crunch_remote_core::endpoint::EndpointBinding;
    use crunch_remote_core::endpoint::EndpointBindingSpec;
    use crunch_remote_core::endpoint::EndpointKind;
    use crunch_remote_core::pool::PoolEndpoint;
    use crunch_remote_core::pool::PoolSelection;
    use crunch_remote_core::pool::PoolSessionPolicy;

    use super::*;

    fn admitted(names: &[&str]) -> AdmittedPool {
        let endpoints = names
            .iter()
            .map(|name| PoolEndpoint {
                presented_binding: EndpointBinding {
                    spec: EndpointBindingSpec {
                        kind: EndpointKind::BuilderTicket,
                        name: name.to_string(),
                        scope: "native-build".to_string(),
                        trust_requirement: "signed".to_string(),
                        store_prefix: "/mantle/store".to_string(),
                        expires_unix_s: 10_000,
                    },
                    generation: 1,
                },
                transport: "stdio".to_string(),
                capabilities: DeclaredCapabilities {
                    system: "x86_64-linux".to_string(),
                    sandbox_mode: "practical".to_string(),
                    network_mode: "none".to_string(),
                    features: Vec::new(),
                },
                trusted_output_keys: vec![crunch_remote_core::pool::TrustedOutputKey {
                    name: format!("{name}-key"),
                    material_base64: format!("material-{name}"),
                }],
                credential_reference: format!("bearer-{name}"),
                declares_resource_inventory: false,
            })
            .collect();
        let table = crunch_remote_core::endpoint::EndpointBindingTable::from_records(
            names
                .iter()
                .map(|name| crunch_remote_core::endpoint::EndpointBindingRecord {
                    binding: EndpointBinding {
                        spec: EndpointBindingSpec {
                            kind: EndpointKind::BuilderTicket,
                            name: name.to_string(),
                            scope: "native-build".to_string(),
                            trust_requirement: "signed".to_string(),
                            store_prefix: "/mantle/store".to_string(),
                            expires_unix_s: 10_000,
                        },
                        generation: 1,
                    },
                    revoked: false,
                })
                .collect(),
        )
        .expect("fixture table");
        crunch_remote_core::pool::plans_pool(
            &PoolSelection {
                pool_id: "pool".to_string(),
                endpoints,
                session: PoolSessionPolicy {
                    max_concurrency: 1,
                    job_count_max: 10,
                    session_bytes_max: 1024,
                },
            },
            &table,
            1_000,
        )
        .expect("fixture pool admits")
    }

    fn plan(name: &str, system: &str) -> PoolEndpointPlan {
        PoolEndpointPlan {
            endpoint_name: name.to_string(),
            transport: PoolEndpointTransport::Stdio(Box::new(RemoteClientBuildOptions {
                store_prefix: "/mantle/store".to_string(),
                endpoint_binding: None,
                ticket: crate::remote_build::RemoteTicketCredential {
                    ticket_id: "ticket".to_string(),
                    secret: "secret".to_string(),
                },
                builder: crate::remote_build::RemoteStdioBuilderCommand {
                    endpoint_id: name.to_string(),
                    program: PathBuf::from("/bin/mantle"),
                    args: Vec::new(),
                },
                trusted_output_keys: vec![format!("{name}-key")],
                now_unix_s: 1,
                build_time_limit_secs: 60,
                client_endpoint: None,
                transfer_capabilities: crate::remote_build::RemoteTransferCapabilities::full_only(),
            })),
            worker_generation: 1,
            worker_concurrency: 1,
            resource_inventory: None,
            failure_debug: RemoteFailureDebugPolicy::default(),
            transfer_policy: RemoteTransferPolicy::default(),
            state_dir: PathBuf::from("/tmp/remote-pool-factory-test"),
            capabilities: DeclaredCapabilities {
                system: system.to_string(),
                sandbox_mode: "practical".to_string(),
                network_mode: "none".to_string(),
                features: Vec::new(),
            },
        }
    }

    fn goal(system: &str) -> PreparedPoolGoal {
        PreparedPoolGoal::new(crunch_build::distributed::PreparedPoolGoalFacts {
            request: snix_build::buildservice::BuildRequest::default(),
            action_ref: "action:fixture".to_string(),
            drv_path: "/mantle/store/00000000000000000000000000000000-fixture.drv".to_string(),
            derivation_json: "{}".to_string(),
            closure: Vec::new(),
            system: system.to_string(),
            required_features: Vec::new(),
            required_sandbox_mode: "practical".to_string(),
            required_network_mode: "none".to_string(),
            semantic_accelerator_classes: Vec::new(),
            requested: Capacity {
                cpu_units: 0,
                memory_bytes: 0,
                scratch_bytes: 0,
            },
            resource_requirements: None,
        })
        .expect("fixture goal")
    }

    fn goal_with_capacity(system: &str, cpu_units: u32) -> PreparedPoolGoal {
        PreparedPoolGoal::new(crunch_build::distributed::PreparedPoolGoalFacts {
            request: snix_build::buildservice::BuildRequest::default(),
            action_ref: "action:capacity-fixture".to_string(),
            drv_path: "/mantle/store/00000000000000000000000000000000-capacity.drv".to_string(),
            derivation_json: "{}".to_string(),
            closure: Vec::new(),
            system: system.to_string(),
            required_features: Vec::new(),
            required_sandbox_mode: "practical".to_string(),
            required_network_mode: "none".to_string(),
            semantic_accelerator_classes: Vec::new(),
            requested: Capacity {
                cpu_units,
                memory_bytes: 0,
                scratch_bytes: 0,
            },
            resource_requirements: None,
        })
        .expect("capacity fixture goal")
    }

    fn capacity_worker() -> WorkerFacts {
        WorkerFacts {
            endpoint_name: "worker-a".to_string(),
            capabilities: DeclaredCapabilities {
                system: "x86_64-linux".to_string(),
                sandbox_mode: "practical".to_string(),
                network_mode: "none".to_string(),
                features: Vec::new(),
            },
            declared_accelerator_classes: Vec::new(),
            worker_generation: 1,
            remaining: Capacity {
                cpu_units: 0,
                memory_bytes: 0,
                scratch_bytes: 0,
            },
            named: NamedResourceFit {
                is_empty: true,
                is_constrained: false,
            },
            resource_fit: 0,
            content_locality: 0,
            transfer_cost: 0,
        }
    }

    #[test]
    fn selector_uses_declared_goal_capacity_against_declared_inventory() {
        let admitted = admitted(&["worker-a"]);
        let root = tempfile::tempdir().expect("selector capacity tempdir");
        let inventory = RemoteWorkerResourceInventory {
            total: crunch_build::distributed::RemoteResourceVector {
                cpu_units: 1,
                memory_bytes: 1_024,
                scratch_bytes: 1_024,
                accelerators: Vec::new(),
                named_tokens: Vec::new(),
            },
        };
        let selector = PoolPolicySelector {
            admitted,
            workers: vec![capacity_worker()],
            preferences: Vec::new(),
            inventories: vec![Some(inventory)],
            state_dirs: vec![root.path().to_path_buf()],
        };
        let endpoints = vec!["worker-a".to_string()];
        assert_eq!(selector.select(&goal_with_capacity("x86_64-linux", 1), &endpoints), Ok(0));
        assert_eq!(selector.select(&goal_with_capacity("x86_64-linux", 2), &endpoints), Err(PoolSelectionError::NoFit));
        let unknown = PoolPolicySelector {
            inventories: vec![None],
            ..selector
        };
        assert_eq!(
            unknown.select(&goal_with_capacity("x86_64-linux", 1), &endpoints),
            Err(PoolSelectionError::NoFit),
            "an endpoint without a declared inventory cannot prove quantified capacity"
        );
    }

    #[test]
    fn selector_uses_pool_placement_and_rejects_mismatched_capabilities() {
        let admitted = admitted(&["worker-a", "worker-b"]);
        let _factory = RemotePoolExecutorFactory::new(
            admitted.clone(),
            vec![plan("worker-a", "x86_64-linux"), plan("worker-b", "aarch64-linux")],
            vec![PlacementPreference::ResourceFit],
        )
        .expect("factory");
        let selector = PoolPolicySelector {
            admitted: admitted.clone(),
            workers: vec![
                WorkerFacts {
                    endpoint_name: "worker-a".to_string(),
                    capabilities: DeclaredCapabilities {
                        system: "x86_64-linux".to_string(),
                        sandbox_mode: "practical".to_string(),
                        network_mode: "none".to_string(),
                        features: Vec::new(),
                    },
                    declared_accelerator_classes: Vec::new(),
                    worker_generation: 1,
                    remaining: Capacity {
                        cpu_units: 0,
                        memory_bytes: 0,
                        scratch_bytes: 0,
                    },
                    named: NamedResourceFit {
                        is_empty: true,
                        is_constrained: false,
                    },
                    resource_fit: 0,
                    content_locality: 0,
                    transfer_cost: 0,
                },
                WorkerFacts {
                    endpoint_name: "worker-b".to_string(),
                    capabilities: DeclaredCapabilities {
                        system: "aarch64-linux".to_string(),
                        sandbox_mode: "practical".to_string(),
                        network_mode: "none".to_string(),
                        features: Vec::new(),
                    },
                    declared_accelerator_classes: Vec::new(),
                    worker_generation: 1,
                    remaining: Capacity {
                        cpu_units: 0,
                        memory_bytes: 0,
                        scratch_bytes: 0,
                    },
                    named: NamedResourceFit {
                        is_empty: true,
                        is_constrained: false,
                    },
                    resource_fit: 0,
                    content_locality: 0,
                    transfer_cost: 0,
                },
            ],
            preferences: vec![PlacementPreference::ResourceFit],
            inventories: vec![None, None],
            state_dirs: vec![PathBuf::from("/tmp/remote-pool-factory-test"); 2],
        };
        let endpoints = vec![String::from("worker-a"), String::from("worker-b")];
        assert_eq!(selector.select(&goal("x86_64-linux"), &endpoints), Ok(0));
        assert_eq!(selector.select(&goal("riscv64-linux"), &endpoints), Err(PoolSelectionError::NoFit));
        assert!(RemotePoolExecutorFactory::new(admitted, vec![plan("worker-a", "x86_64-linux")], Vec::new(),).is_err());
    }

    #[cfg(target_os = "linux")]
    mod p2p_e2e_tests {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Mutex;
        use std::sync::atomic::AtomicU64;
        use std::sync::atomic::Ordering;

        use basalt::ucan::AudienceDid;
        use basalt::ucan::CapabilityDocument;
        use basalt::ucan::CapabilitySet;
        use basalt::ucan::Ed25519InMemorySigner;
        use basalt::ucan::HolderInvocationLimits;
        use basalt::ucan::HolderInvocationNonce;
        use basalt::ucan::HolderInvocationSigningRequest;
        use basalt::ucan::ProofReferences;
        use basalt::ucan::TokenSigner as _;
        use basalt::ucan::TokenTimeBounds;
        use basalt::ucan::VerificationLimits;
        use basalt::ucan::{self};
        use crunch_build::distributed::PreparedPoolGoalFacts;
        use crunch_build::distributed::RemoteResourceVector;
        use ed25519_dalek::SigningKey;
        use mantle_iroh_mesh::EndpointAddr;
        use mantle_iroh_mesh::EndpointId;
        use mantle_iroh_mesh::SecretKey;
        use mantle_iroh_mesh::UnifiedMeshConfig;
        use mantle_iroh_mesh::UnifiedMeshNode;
        use mantle_iroh_mesh::remote_build_mesh::BuildCapabilitySpec;
        use mantle_iroh_mesh::remote_build_mesh::BuildMeshClock;
        use mantle_iroh_mesh::remote_build_mesh::RemoteBuildAdmissionToken;
        use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutionContext;
        use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutor;
        use mantle_iroh_mesh::remote_build_mesh::RemoteBuildWorkerConfig;
        use mantle_iroh_mesh::remote_build_mesh::SignedBuildCapabilityV1;
        use mantle_iroh_mesh::remote_build_mesh::SignedCapabilityAdmissionVerifier;
        use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
        use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;

        use super::*;
        use crate::nix_gateway::authority::GatewayVerifier;
        use crate::nix_gateway::authority::Operation;
        use crate::nix_gateway::authority::OperationRequest;
        use crate::remote_build::attenuated_admission::ATTENUATED_GRANT_DENIED;
        use crate::remote_build::attenuated_admission::AttenuatedGrantPresentation;
        use crate::remote_build::attenuated_admission::bind_remote_job;
        use crate::remote_build::attenuated_admission::open_operator_authority;
        use crate::remote_build::iroh_p2p_transport::AttenuatedUcanAdmissionHook;
        use crate::remote_build::iroh_p2p_transport::P2pAdmissionTokenContext;
        use crate::remote_build::iroh_p2p_transport::P2pAdmissionTokenProvider;
        use crate::remote_build::iroh_p2p_transport::encode_ucan_admission_token;
        use crate::remote_build::iroh_p2p_transport::parse_p2p_worker_endpoint_uri;

        const SCOPE: &str = "pool-factory-p2p";
        const ACCOUNT: &str = "account-onix";
        const AUDIENCE: &str = "mantle-p2p-pool-builder";
        const GENERATION: u64 = 1;
        const ROOT_SEED: u8 = 41;
        const DELEGATE_SEED: u8 = 43;
        const HOLDER_SEED: u8 = 47;

        fn ucan_signer(seed: u8) -> Ed25519InMemorySigner {
            Ed25519InMemorySigner::from_seed_bytes([seed; 32])
        }

        fn ucan_pubkey(seed: u8) -> [u8; 32] {
            SigningKey::from_bytes(&[seed; 32]).verifying_key().to_bytes()
        }

        fn write_private_json(path: &Path, doc: &serde_json::Value) {
            use std::io::Write as _;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut file = opts.open(path).expect("open private json");
            file.write_all(&serde_json::to_vec(doc).expect("encode json")).expect("write json");
            file.sync_all().expect("sync json");
        }

        struct WorkerUcanAuthority {
            endpoint_name: String,
            state_dir: PathBuf,
            verifier: Arc<GatewayVerifier>,
            document: serde_json::Value,
            proofs: Vec<String>,
            next_nonce: u8,
            now_s: u64,
        }

        impl WorkerUcanAuthority {
            fn new(endpoint_name: &str, state_dir: &Path, now_s: u64) -> Self {
                std::fs::create_dir_all(state_dir).expect("mkdir authority dir");
                let issuer = ucan_signer(ROOT_SEED);
                let doc = serde_json::json!({
                    "version": 1,
                    "revision": 1,
                    "generation": GENERATION,
                    "issued_unix_s": now_s - 1000,
                    "expires_unix_s": now_s + 7200,
                    "endpoint": endpoint_name,
                    "audience": AUDIENCE,
                    "policy_json": basalt::DEFAULT_POLICY_JSON,
                    "policy_blake3": blake3::hash(basalt::DEFAULT_POLICY_JSON.as_bytes()).to_hex().to_string(),
                    "trusted_roots": [issuer.issuer().unwrap().as_str()],
                    "keys": [ucan_pubkey(ROOT_SEED), ucan_pubkey(DELEGATE_SEED), ucan_pubkey(HOLDER_SEED)],
                    "proofs": [],
                    "revoked": []
                });
                write_private_json(&state_dir.join("attenuation-authority.json"), &doc);
                let replay = state_dir.join("attenuation-replay");
                std::fs::create_dir_all(&replay).expect("mkdir replay");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(&replay, std::fs::Permissions::from_mode(0o700)).expect("chmod replay");
                }
                let verifier =
                    open_operator_authority(state_dir).expect("open operator authority").expect("verifier present");
                Self {
                    endpoint_name: endpoint_name.to_owned(),
                    state_dir: state_dir.to_path_buf(),
                    verifier: Arc::new(verifier),
                    document: doc,
                    proofs: Vec::new(),
                    next_nonce: 1,
                    now_s,
                }
            }

            fn mint(
                &mut self,
                concrete: &crate::remote_build::ConcreteBuildRequest,
                caveats: Vec<ucan::CaveatDocument>,
                not_before: u64,
                expires: u64,
            ) -> RemoteBuildAdmissionToken {
                let binding = bind_remote_job(concrete, &self.endpoint_name).expect("bind remote job");
                let holder = ucan_signer(HOLDER_SEED);
                let op = OperationRequest {
                    operation: Operation::BuildSubmit,
                    subject: holder.issuer().unwrap().as_str().into(),
                    account: ACCOUNT.into(),
                    project: SCOPE.into(),
                    endpoint: self.endpoint_name.clone(),
                    audience: AUDIENCE.into(),
                    generation: GENERATION,
                    request_digest: binding.request_digest,
                    target: binding.target,
                };
                let exact = self.verifier.enforcement(&op, self.now_s).expect("enforcement");
                let cap = CapabilitySet::new(vec![
                    CapabilityDocument::with_caveats(exact.resource().into(), exact.ability().into(), caveats).unwrap(),
                ])
                .unwrap();
                let audience = AudienceDid::from(holder.issuer().unwrap());
                let proof = ucan::issue_token_with_signer(
                    &ucan_signer(ROOT_SEED),
                    &AudienceDid::from(ucan_signer(DELEGATE_SEED).issuer().unwrap()),
                    &cap,
                    &ProofReferences::empty(),
                    TokenTimeBounds::new(self.now_s - 600, self.now_s + 3600).unwrap(),
                )
                .unwrap();
                let token = ucan::issue_token_with_signer(
                    &ucan_signer(DELEGATE_SEED),
                    &audience,
                    &cap,
                    &ProofReferences::from_references(vec![ucan::proof_reference(&proof)]),
                    TokenTimeBounds::new(not_before, expires).unwrap(),
                )
                .unwrap();
                self.proofs.push(proof.as_str().to_owned());
                self.document["revision"] = serde_json::json!(self.document["revision"].as_u64().unwrap() + 1);
                self.document["proofs"] = serde_json::json!(self.proofs);
                write_private_json(&self.state_dir.join("attenuation-authority.json"), &self.document);

                let nonce_bytes = [self.next_nonce; 32];
                self.next_nonce = self.next_nonce.wrapping_add(1);
                let bound = basalt::ucan_enforcement::bind_enforcement_action(op.operation.action(), &exact).unwrap();
                let sig = ucan::sign_holder_invocation(
                    &HolderInvocationSigningRequest::new(
                        token.as_str(),
                        &audience,
                        exact.resource(),
                        exact.ability(),
                        bound,
                        HolderInvocationNonce::from_bytes(nonce_bytes),
                    ),
                    &holder,
                    VerificationLimits::default(),
                    HolderInvocationLimits::default(),
                )
                .unwrap();
                let presentation = AttenuatedGrantPresentation {
                    compact_token: token.as_str().to_owned(),
                    nonce: nonce_bytes,
                    holder_signature: sig.as_bytes().to_vec(),
                    subject: op.subject,
                    account: op.account,
                    project: op.project,
                    audience: op.audience,
                    generation: op.generation,
                };
                encode_ucan_admission_token(&presentation, concrete).expect("encode ucan token")
            }
        }

        enum UcanMintMode {
            Valid,
            Expired,
            CaveatDenied,
            MalformedJson,
        }

        struct DynamicUcanProvider {
            authority: Arc<Mutex<WorkerUcanAuthority>>,
            mode: UcanMintMode,
        }

        impl P2pAdmissionTokenProvider for DynamicUcanProvider {
            fn issue_admission_token(
                &self,
                ctx: &P2pAdmissionTokenContext<'_>,
            ) -> Result<RemoteBuildAdmissionToken, String> {
                match self.mode {
                    UcanMintMode::MalformedJson => Ok(RemoteBuildAdmissionToken::AttenuatedUcan {
                        presentation_json: b"not-valid-json".to_vec(),
                        request_json: b"{}".to_vec(),
                    }),
                    UcanMintMode::Valid => {
                        let mut auth = self.authority.lock().expect("lock ucan authority");
                        let now = auth.now_s;
                        Ok(auth.mint(ctx.concrete_request, Vec::new(), now - 60, now + 600))
                    }
                    UcanMintMode::Expired => {
                        let mut auth = self.authority.lock().expect("lock ucan authority");
                        let now = auth.now_s;
                        Ok(auth.mint(ctx.concrete_request, Vec::new(), now - 600, now - 10))
                    }
                    UcanMintMode::CaveatDenied => {
                        let mut auth = self.authority.lock().expect("lock ucan authority");
                        let now = auth.now_s;
                        let target =
                            bind_remote_job(ctx.concrete_request, &auth.endpoint_name).expect("bind job").target;
                        let reject = ucan::CaveatDocument::new(
                            "mantle".into(),
                            "filter-v1".into(),
                            "deny-job".into(),
                            format!(r#"{{"kind":"reject","pattern":"{target}"}}"#).into_bytes(),
                        )
                        .expect("caveat");
                        Ok(auth.mint(ctx.concrete_request, vec![reject], now - 60, now + 600))
                    }
                }
            }
        }

        struct DynamicSignedCapProvider {
            issuer: SigningKey,
            allowed_targets: Vec<String>,
            now_s: u64,
            next_nonce: AtomicU64,
        }

        impl P2pAdmissionTokenProvider for DynamicSignedCapProvider {
            fn issue_admission_token(
                &self,
                ctx: &P2pAdmissionTokenContext<'_>,
            ) -> Result<RemoteBuildAdmissionToken, String> {
                let seq = self.next_nonce.fetch_add(1, Ordering::SeqCst) + 1;
                let mut nonce = [0u8; 32];
                nonce[..8].copy_from_slice(&seq.to_be_bytes());
                let cap = SignedBuildCapabilityV1::sign(&self.issuer, BuildCapabilitySpec {
                    holder_endpoint_id: ctx.holder_endpoint_id,
                    worker_endpoint_id: ctx.worker_endpoint_id,
                    allowed_targets: self.allowed_targets.clone(),
                    max_capacity: Capacity {
                        cpu_units: 8,
                        memory_bytes: 16 * 1024 * 1024 * 1024,
                        scratch_bytes: 32 * 1024 * 1024 * 1024,
                    },
                    action_digest_scope: None,
                    not_before_unix_s: self.now_s - 60,
                    expires_unix_s: self.now_s + 600,
                    nonce,
                })
                .map_err(|err| err.to_string())?;
                Ok(RemoteBuildAdmissionToken::SignedCapabilityV1 { capability: cap })
            }
        }

        /// Produces a deterministic >36 KiB canonical Nix NAR payload (crossing multiple 16 KiB
        /// Bao chunk groups) derived from `derivation.json` pulled over `/onix/store-blobs/1`.
        struct CountingNarExecutor {
            label: String,
            executions: Arc<AtomicU64>,
        }

        fn expected_file_payload(label: &str, target: &str, drv_json: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(40 * 1024);
            out.extend_from_slice(b"p2p-pool-output:");
            out.extend_from_slice(label.as_bytes());
            out.push(b':');
            out.extend_from_slice(target.as_bytes());
            out.push(b':');
            out.extend_from_slice(blake3::hash(drv_json).to_hex().as_bytes());
            out.push(b'\n');
            for i in 0usize..(36 * 1024) {
                out.push(((i.wrapping_mul(31) ^ label.len()) & 0xff) as u8);
            }
            out
        }

        impl RemoteBuildExecutor for CountingNarExecutor {
            fn execute<'a>(
                &'a self,
                ctx: RemoteBuildExecutionContext,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<(String, Vec<u8>)>, String>> + Send + 'a>> {
                let label = self.label.clone();
                let counter = Arc::clone(&self.executions);
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let drv_json = ctx
                        .verified_inputs
                        .get("derivation.json")
                        .ok_or_else(|| "missing derivation.json in Bao CAS inputs".to_owned())?;
                    let payload = expected_file_payload(&label, &ctx.target_triple, drv_json);
                    let mut nar_buf = Vec::new();
                    let nar = nix_compat::nar::writer::open(&mut nar_buf).map_err(|err| err.to_string())?;
                    nar.file(false, payload.len() as u64, &mut std::io::Cursor::new(&payload))
                        .map_err(|err| err.to_string())?;
                    Ok(vec![("out.nar".to_owned(), nar_buf)])
                })
            }
        }

        fn admitted_p2p_pool(specs: &[(&str, &str)]) -> AdmittedPool {
            let endpoints = specs
                .iter()
                .map(|(name, system)| PoolEndpoint {
                    presented_binding: EndpointBinding {
                        spec: EndpointBindingSpec {
                            kind: EndpointKind::BuilderTicket,
                            name: (*name).to_string(),
                            scope: "native-build".to_string(),
                            trust_requirement: "signed".to_string(),
                            store_prefix: "/mantle/store".to_string(),
                            expires_unix_s: 2_000_000_000,
                        },
                        generation: 1,
                    },
                    transport: "p2p".to_string(),
                    capabilities: DeclaredCapabilities {
                        system: (*system).to_string(),
                        sandbox_mode: "practical".to_string(),
                        network_mode: "none".to_string(),
                        features: Vec::new(),
                    },
                    trusted_output_keys: vec![crunch_remote_core::pool::TrustedOutputKey {
                        name: format!("{name}-key"),
                        material_base64: format!("material-{name}"),
                    }],
                    credential_reference: format!("p2p-cred-{name}"),
                    declares_resource_inventory: false,
                })
                .collect();
            let table = crunch_remote_core::endpoint::EndpointBindingTable::from_records(
                specs
                    .iter()
                    .map(|(name, _)| crunch_remote_core::endpoint::EndpointBindingRecord {
                        binding: EndpointBinding {
                            spec: EndpointBindingSpec {
                                kind: EndpointKind::BuilderTicket,
                                name: (*name).to_string(),
                                scope: "native-build".to_string(),
                                trust_requirement: "signed".to_string(),
                                store_prefix: "/mantle/store".to_string(),
                                expires_unix_s: 2_000_000_000,
                            },
                            generation: 1,
                        },
                        revoked: false,
                    })
                    .collect(),
            )
            .expect("p2p fixture table");
            crunch_remote_core::pool::plans_pool(
                &PoolSelection {
                    pool_id: "p2p-pool".to_string(),
                    endpoints,
                    session: PoolSessionPolicy {
                        max_concurrency: 1,
                        job_count_max: 64,
                        session_bytes_max: 64 * 1024 * 1024,
                    },
                },
                &table,
                1_000,
            )
            .expect("p2p fixture pool admits")
        }

        fn p2p_goal(system: &str, out_basename: &str) -> (PreparedPoolGoal, String) {
            let drv_out_path = format!("/nix/store/{out_basename}");
            let drv_json = serde_json::json!({
                "args": ["-c", "echo p2p"],
                "builder": "/bin/sh",
                "env": { "out": drv_out_path },
                "inputDrvs": {},
                "inputSrcs": [],
                "outputs": { "out": { "path": drv_out_path } },
                "system": system,
            })
            .to_string();
            let mut request = snix_build::buildservice::BuildRequest::default();
            request.command_args = vec!["/bin/sh".to_owned(), "-c".to_owned(), "echo p2p".to_owned()];
            request.outputs = vec![PathBuf::from(out_basename)];
            let goal = PreparedPoolGoal::new(PreparedPoolGoalFacts {
                request,
                action_ref: format!("action:p2p-{system}-{out_basename}"),
                drv_path: format!("/mantle/store/00000000000000000000000000000000-{system}.drv"),
                derivation_json: drv_json.clone(),
                closure: Vec::new(),
                system: system.to_owned(),
                required_features: Vec::new(),
                required_sandbox_mode: "practical".to_owned(),
                required_network_mode: "none".to_owned(),
                semantic_accelerator_classes: Vec::new(),
                requested: Capacity {
                    cpu_units: 2,
                    memory_bytes: 1024 * 1024,
                    scratch_bytes: 1024 * 1024,
                },
                resource_requirements: Some(RemoteResourceRequirements {
                    quantities: RemoteResourceVector {
                        cpu_units: 2,
                        memory_bytes: 1024 * 1024,
                        scratch_bytes: 1024 * 1024,
                        accelerators: Vec::new(),
                        named_tokens: Vec::new(),
                    },
                    semantic_accelerator_classes: Vec::new(),
                }),
            })
            .expect("p2p prepared pool goal");
            (goal, drv_json)
        }

        async fn open_test_store(root: &Path) -> crunch_store::StoreHandle {
            crunch_store::StoreHandle::open(crunch_store::StoreConfig {
                source_admission: None,
                backend: crunch_store::StoreBackend::Snix,
                state_dir: root.join("store-state"),
                output_dir: root.join("store-out"),
                remote_cache_urls: Vec::new(),
                fallback_mode: crunch_store::StoreFallbackMode::Practical,
                store_dir: "/mantle/store".to_owned(),
                base_state_dirs: Vec::new(),
            })
            .await
            .expect("open test store")
        }

        fn loopback_mesh_config() -> UnifiedMeshConfig {
            UnifiedMeshConfig {
                bind_port: Some(0),
                store_config: StoreMeshConfig::loopback(),
            }
        }

        fn make_p2p_plan(
            endpoint_name: &str,
            system: &str,
            worker_addr: EndpointAddr,
            state_dir: &Path,
            _now_s: u64,
            admission_provider: Arc<dyn P2pAdmissionTokenProvider>,
            mesh_binding: P2pPoolMeshBinding,
        ) -> PoolEndpointPlan {
            PoolEndpointPlan {
                endpoint_name: endpoint_name.to_owned(),
                transport: PoolEndpointTransport::P2p(Box::new(P2pPoolEndpointConfig {
                    worker_addr,
                    target_triple: system.to_owned(),
                    store_prefix: "/mantle/store".to_owned(),
                    trusted_output_keys: vec![format!("{endpoint_name}-key")],
                    rpc_timeout: Duration::from_secs(20),
                    max_frame_bytes: MAX_P2P_FRAME_BYTES,
                    max_payload_bytes: MAX_P2P_PAYLOAD_BYTES,
                    admission_provider,
                    mesh_binding,
                })),
                worker_generation: 1,
                worker_concurrency: 2,
                resource_inventory: Some(RemoteWorkerResourceInventory {
                    total: RemoteResourceVector {
                        cpu_units: 8,
                        memory_bytes: 16 * 1024 * 1024 * 1024,
                        scratch_bytes: 32 * 1024 * 1024 * 1024,
                        accelerators: Vec::new(),
                        named_tokens: Vec::new(),
                    },
                }),
                failure_debug: RemoteFailureDebugPolicy::default(),
                transfer_policy: RemoteTransferPolicy::default(),
                state_dir: state_dir.to_path_buf(),
                capabilities: DeclaredCapabilities {
                    system: system.to_owned(),
                    sandbox_mode: "practical".to_owned(),
                    network_mode: "none".to_owned(),
                    features: Vec::new(),
                },
            }
        }

        #[tokio::test]
        async fn p2p_pool_factory_live_multi_endpoint_executes_verifies_bao_cas_and_hits_cache_on_second_call() {
            let root = tempfile::tempdir().expect("tempdir");
            let now_s = crate::unix_time_now_s().expect("unix time");

            let x86_auth =
                Arc::new(Mutex::new(WorkerUcanAuthority::new("worker-x86", &root.path().join("auth-x86"), now_s)));
            let arm_auth =
                Arc::new(Mutex::new(WorkerUcanAuthority::new("worker-arm", &root.path().join("auth-arm"), now_s)));

            let client_key = SecretKey::generate();
            let x86_key = SecretKey::generate();
            let arm_key = SecretKey::generate();
            let policy =
                StoreMeshPeerPolicy::from_endpoint_ids([client_key.public(), x86_key.public(), arm_key.public()])
                    .expect("peer policy");

            let x86_execs = Arc::new(AtomicU64::new(0));
            let arm_execs = Arc::new(AtomicU64::new(0));

            let worker_x86 = UnifiedMeshNode::bind_with_remote_build(
                x86_key,
                loopback_mesh_config(),
                policy.clone(),
                RemoteBuildWorkerConfig {
                    supported_targets: vec!["x86_64-linux".to_owned()],
                    total_capacity: Capacity {
                        cpu_units: 8,
                        memory_bytes: 16 * 1024 * 1024 * 1024,
                        scratch_bytes: 32 * 1024 * 1024 * 1024,
                    },
                    admission: Arc::new(AttenuatedUcanAdmissionHook::new(
                        Some(Arc::clone(&x86_auth.lock().expect("lock").verifier)),
                        "worker-x86".to_owned(),
                        SCOPE.to_owned(),
                    )),
                    executor: Arc::new(CountingNarExecutor {
                        label: "worker-x86".to_owned(),
                        executions: Arc::clone(&x86_execs),
                    }),
                    clock: BuildMeshClock::fixed(now_s),
                    rpc_timeout: Duration::from_secs(20),
                    max_concurrent_streams: 16,
                },
            )
            .await
            .expect("bind x86 worker");

            let worker_arm = UnifiedMeshNode::bind_with_remote_build(
                arm_key,
                loopback_mesh_config(),
                policy.clone(),
                RemoteBuildWorkerConfig {
                    supported_targets: vec!["aarch64-linux".to_owned()],
                    total_capacity: Capacity {
                        cpu_units: 8,
                        memory_bytes: 16 * 1024 * 1024 * 1024,
                        scratch_bytes: 32 * 1024 * 1024 * 1024,
                    },
                    admission: Arc::new(AttenuatedUcanAdmissionHook::new(
                        Some(Arc::clone(&arm_auth.lock().expect("lock").verifier)),
                        "worker-arm".to_owned(),
                        SCOPE.to_owned(),
                    )),
                    executor: Arc::new(CountingNarExecutor {
                        label: "worker-arm".to_owned(),
                        executions: Arc::clone(&arm_execs),
                    }),
                    clock: BuildMeshClock::fixed(now_s),
                    rpc_timeout: Duration::from_secs(20),
                    max_concurrent_streams: 16,
                },
            )
            .await
            .expect("bind arm worker");

            let client_node = Arc::new(
                UnifiedMeshNode::bind_with_secret_key(client_key, loopback_mesh_config(), policy)
                    .await
                    .expect("bind client node"),
            );

            let admitted = admitted_p2p_pool(&[("worker-x86", "x86_64-linux"), ("worker-arm", "aarch64-linux")]);
            let plans = vec![
                make_p2p_plan(
                    "worker-x86",
                    "x86_64-linux",
                    worker_x86.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicUcanProvider {
                        authority: Arc::clone(&x86_auth),
                        mode: UcanMintMode::Valid,
                    }),
                    P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                ),
                make_p2p_plan(
                    "worker-arm",
                    "aarch64-linux",
                    worker_arm.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicUcanProvider {
                        authority: Arc::clone(&arm_auth),
                        mode: UcanMintMode::Valid,
                    }),
                    P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                ),
            ];
            let factory = RemotePoolExecutorFactory::new(admitted, plans, vec![PlacementPreference::ResourceFit])
                .expect("p2p pool factory constructs");
            let store = open_test_store(root.path()).await;
            let dispatch = factory.create(&store).expect("p2p pool dispatch creates inside async context");

            // 1. First execution on x86_64-linux: executes remotely over Iroh QUIC + Bao CAS.
            let x86_out_name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x86-out";
            let (x86_goal, x86_drv_json) = p2p_goal("x86_64-linux", x86_out_name);
            let res1 = dispatch.dispatch(x86_goal.clone()).await.expect("first p2p x86 build succeeds");
            assert_eq!(x86_execs.load(Ordering::SeqCst), 1);
            assert_eq!(arm_execs.load(Ordering::SeqCst), 0);
            assert_eq!(res1.outputs.len(), 1);
            let log1 = res1.log.as_deref().unwrap_or("");
            assert!(log1.contains("cache_hit=false"), "expected fresh execution receipt, got {log1}");
            let materialized_x86 = root.path().join("store-out").join(x86_out_name);
            assert_eq!(
                std::fs::read(&materialized_x86).expect("read materialized x86 output"),
                expected_file_payload("worker-x86", "x86_64-linux", x86_drv_json.as_bytes())
            );

            // 2. Second execution of the identical goal: hits verified remote worker cache (zero re-exec)!
            let res2 = dispatch.dispatch(x86_goal).await.expect("second p2p x86 build hits cache");
            assert_eq!(x86_execs.load(Ordering::SeqCst), 1, "verified cache hit must not re-execute");
            assert_eq!(res2.outputs.len(), 1);
            assert_eq!(res2.outputs[0].node, res1.outputs[0].node);
            let log2 = res2.log.as_deref().unwrap_or("");
            assert!(log2.contains("cache_hit=true"), "expected verified cache hit receipt, got {log2}");

            // 3. Dispatch aarch64-linux goal through the same pool -> routes to worker-arm!
            let arm_out_name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-arm-out";
            let (arm_goal, arm_drv_json) = p2p_goal("aarch64-linux", arm_out_name);
            let res_arm = dispatch.dispatch(arm_goal).await.expect("arm64 p2p build succeeds");
            assert_eq!(arm_execs.load(Ordering::SeqCst), 1);
            assert_eq!(x86_execs.load(Ordering::SeqCst), 1);
            assert_eq!(res_arm.outputs.len(), 1);
            let materialized_arm = root.path().join("store-out").join(arm_out_name);
            assert_eq!(
                std::fs::read(&materialized_arm).expect("read materialized arm output"),
                expected_file_payload("worker-arm", "aarch64-linux", arm_drv_json.as_bytes())
            );

            let observations = dispatch.observations();
            assert_eq!(observations.len(), 3);
            assert_eq!(observations[0].endpoint_id, "worker-x86");
            assert_eq!(observations[1].endpoint_id, "worker-x86");
            assert_eq!(observations[2].endpoint_id, "worker-arm");

            drop(dispatch);
            drop(factory);
            if let Ok(node) = Arc::try_unwrap(client_node) {
                node.shutdown().await;
            }
            worker_arm.shutdown().await;
            worker_x86.shutdown().await;
        }

        #[tokio::test]
        async fn p2p_pool_factory_rejects_unauthorized_invalid_ucan_and_mismatched_target_triple() {
            let root = tempfile::tempdir().expect("tempdir");
            let now_s = crate::unix_time_now_s().expect("unix time");

            let x86_auth =
                Arc::new(Mutex::new(WorkerUcanAuthority::new("worker-x86", &root.path().join("auth-x86"), now_s)));
            let client_key = SecretKey::generate();
            let x86_key = SecretKey::generate();
            let policy =
                StoreMeshPeerPolicy::from_endpoint_ids([client_key.public(), x86_key.public()]).expect("peer policy");

            let x86_execs = Arc::new(AtomicU64::new(0));
            let worker_x86 = UnifiedMeshNode::bind_with_remote_build(
                x86_key,
                loopback_mesh_config(),
                policy.clone(),
                RemoteBuildWorkerConfig {
                    supported_targets: vec!["x86_64-linux".to_owned()],
                    total_capacity: Capacity {
                        cpu_units: 8,
                        memory_bytes: 16 * 1024 * 1024 * 1024,
                        scratch_bytes: 32 * 1024 * 1024 * 1024,
                    },
                    admission: Arc::new(AttenuatedUcanAdmissionHook::new(
                        Some(Arc::clone(&x86_auth.lock().expect("lock").verifier)),
                        "worker-x86".to_owned(),
                        SCOPE.to_owned(),
                    )),
                    executor: Arc::new(CountingNarExecutor {
                        label: "worker-x86".to_owned(),
                        executions: Arc::clone(&x86_execs),
                    }),
                    clock: BuildMeshClock::fixed(now_s),
                    rpc_timeout: Duration::from_secs(20),
                    max_concurrent_streams: 16,
                },
            )
            .await
            .expect("bind x86 worker");

            let client_node = Arc::new(
                UnifiedMeshNode::bind_with_secret_key(client_key, loopback_mesh_config(), policy)
                    .await
                    .expect("bind client node"),
            );
            let store = open_test_store(root.path()).await;
            let (x86_goal, _) = p2p_goal("x86_64-linux", "cccccccccccccccccccccccccccccccc-out");

            // A. Expired UCAN -> rejected fail-closed by live AttenuatedUcanAdmissionHook!
            let expired_factory = RemotePoolExecutorFactory::new(
                admitted_p2p_pool(&[("worker-x86", "x86_64-linux")]),
                vec![make_p2p_plan(
                    "worker-x86",
                    "x86_64-linux",
                    worker_x86.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicUcanProvider {
                        authority: Arc::clone(&x86_auth),
                        mode: UcanMintMode::Expired,
                    }),
                    P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                )],
                Vec::new(),
            )
            .expect("expired UCAN factory");
            let expired_err = expired_factory
                .create(&store)
                .expect("dispatch")
                .dispatch(x86_goal.clone())
                .await
                .expect_err("expired UCAN must fail closed");
            assert!(
                expired_err.to_string().contains(ATTENUATED_GRANT_DENIED),
                "expected constant attenuated denial, got {expired_err}"
            );
            assert_eq!(x86_execs.load(Ordering::SeqCst), 0);

            // B. Caveat-rejected UCAN -> rejected fail-closed!
            let caveat_factory = RemotePoolExecutorFactory::new(
                admitted_p2p_pool(&[("worker-x86", "x86_64-linux")]),
                vec![make_p2p_plan(
                    "worker-x86",
                    "x86_64-linux",
                    worker_x86.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicUcanProvider {
                        authority: Arc::clone(&x86_auth),
                        mode: UcanMintMode::CaveatDenied,
                    }),
                    P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                )],
                Vec::new(),
            )
            .expect("caveat factory");
            let caveat_err = caveat_factory
                .create(&store)
                .expect("dispatch")
                .dispatch(x86_goal.clone())
                .await
                .expect_err("caveat-denied UCAN must fail closed");
            assert!(
                caveat_err.to_string().contains(ATTENUATED_GRANT_DENIED),
                "expected constant attenuated denial, got {caveat_err}"
            );
            assert_eq!(x86_execs.load(Ordering::SeqCst), 0);

            // C. Malformed/invalid UCAN token -> rejected fail-closed before touching worker!
            let bad_token_factory = RemotePoolExecutorFactory::new(
                admitted_p2p_pool(&[("worker-x86", "x86_64-linux")]),
                vec![make_p2p_plan(
                    "worker-x86",
                    "x86_64-linux",
                    worker_x86.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicUcanProvider {
                        authority: Arc::clone(&x86_auth),
                        mode: UcanMintMode::MalformedJson,
                    }),
                    P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                )],
                Vec::new(),
            )
            .expect("bad token factory");
            let bad_err = bad_token_factory
                .create(&store)
                .expect("dispatch")
                .dispatch(x86_goal)
                .await
                .expect_err("malformed UCAN must fail closed");
            assert!(
                bad_err.to_string().contains("ucan-presentation-malformed"),
                "expected malformed UCAN error, got {bad_err}"
            );
            assert_eq!(x86_execs.load(Ordering::SeqCst), 0);

            // D. Mismatched target triple (riscv64-linux goal against x86_64-linux pool) -> fails closed!
            let valid_dispatch = RemotePoolExecutorFactory::new(
                admitted_p2p_pool(&[("worker-x86", "x86_64-linux")]),
                vec![make_p2p_plan(
                    "worker-x86",
                    "x86_64-linux",
                    worker_x86.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicUcanProvider {
                        authority: Arc::clone(&x86_auth),
                        mode: UcanMintMode::Valid,
                    }),
                    P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                )],
                Vec::new(),
            )
            .expect("valid factory")
            .create(&store)
            .expect("valid dispatch");
            let (riscv_goal, _) = p2p_goal("riscv64-linux", "dddddddddddddddddddddddddddddddd-out");
            let no_fit_err = valid_dispatch
                .dispatch(riscv_goal)
                .await
                .expect_err("mismatched target triple must fail closed at placement");
            assert_eq!(x86_execs.load(Ordering::SeqCst), 0, "err={no_fit_err}");

            // E. Endpoint declares aarch64-linux but live worker only supports x86_64-linux -> fails closed!
            let mismatch_dispatch = RemotePoolExecutorFactory::new(
                admitted_p2p_pool(&[("worker-x86", "aarch64-linux")]),
                vec![make_p2p_plan(
                    "worker-x86",
                    "aarch64-linux",
                    worker_x86.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicUcanProvider {
                        authority: Arc::clone(&x86_auth),
                        mode: UcanMintMode::Valid,
                    }),
                    P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                )],
                Vec::new(),
            )
            .expect("mismatched-worker factory")
            .create(&store)
            .expect("mismatched-worker dispatch");
            let (arm_goal, _) = p2p_goal("aarch64-linux", "11111111111111111111111111111111-out");
            let wire_mismatch_err = mismatch_dispatch
                .dispatch(arm_goal)
                .await
                .expect_err("live worker target mismatch must fail closed");
            assert!(
                wire_mismatch_err.to_string().contains("p2p-dispatch-failed"),
                "expected P2P dispatch rejection, got {wire_mismatch_err}"
            );
            assert_eq!(x86_execs.load(Ordering::SeqCst), 0);

            // F. Fail-closed config validation: invalid URI, invalid target triple, bad timeouts/limits.
            assert!(parse_p2p_worker_endpoint_uri("https://example.com").is_err());
            assert!(parse_p2p_worker_endpoint_uri("iroh://deadbeef").is_err());
            assert!(parse_p2p_worker_endpoint_uri(&format!("iroh://{}?foo=bar", worker_x86.endpoint_id())).is_err());

            let bad_cfg = P2pPoolEndpointConfig {
                worker_addr: worker_x86.endpoint_addr(),
                target_triple: "INVALID/TRIPLE".to_owned(),
                store_prefix: "/mantle/store".to_owned(),
                trusted_output_keys: vec!["k".to_owned()],
                rpc_timeout: Duration::from_secs(0),
                max_frame_bytes: 0,
                max_payload_bytes: 0,
                admission_provider: Arc::new(DynamicUcanProvider {
                    authority: Arc::clone(&x86_auth),
                    mode: UcanMintMode::Valid,
                }),
                mesh_binding: P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
            };
            assert!(bad_cfg.validate().is_err());

            // Target triple mismatch between P2pPoolEndpointConfig and DeclaredCapabilities fails closed.
            let mut contradictory_plan = make_p2p_plan(
                "worker-x86",
                "x86_64-linux",
                worker_x86.endpoint_addr(),
                &root.path().join("coord"),
                now_s,
                Arc::new(DynamicUcanProvider {
                    authority: Arc::clone(&x86_auth),
                    mode: UcanMintMode::Valid,
                }),
                P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
            );
            contradictory_plan.capabilities.system = "aarch64-linux".to_owned();
            assert!(
                RemotePoolExecutorFactory::new(
                    admitted_p2p_pool(&[("worker-x86", "aarch64-linux")]),
                    vec![contradictory_plan],
                    Vec::new(),
                )
                .is_err()
            );

            drop(valid_dispatch);
            drop(mismatch_dispatch);
            drop(expired_factory);
            drop(caveat_factory);
            drop(bad_token_factory);
            if let Ok(node) = Arc::try_unwrap(client_node) {
                node.shutdown().await;
            }
            worker_x86.shutdown().await;
        }

        #[tokio::test]
        async fn p2p_pool_factory_ephemeral_runtime_drops_safely_in_async_and_sync_contexts() {
            let root = tempfile::tempdir().expect("tempdir");
            let now_s = crate::unix_time_now_s().expect("unix time");
            let issuer = SigningKey::from_bytes(&[77u8; 32]);
            let client_key = SecretKey::generate();
            let worker_key = SecretKey::generate();
            let policy = StoreMeshPeerPolicy::from_endpoint_ids([client_key.public(), worker_key.public()])
                .expect("peer policy");

            let execs = Arc::new(AtomicU64::new(0));
            let worker = UnifiedMeshNode::bind_with_remote_build(
                worker_key.clone(),
                loopback_mesh_config(),
                policy,
                RemoteBuildWorkerConfig {
                    supported_targets: vec!["x86_64-linux".to_owned()],
                    total_capacity: Capacity {
                        cpu_units: 8,
                        memory_bytes: 16 * 1024 * 1024 * 1024,
                        scratch_bytes: 32 * 1024 * 1024 * 1024,
                    },
                    admission: Arc::new(
                        SignedCapabilityAdmissionVerifier::new(worker_key.public(), [issuer.verifying_key()])
                            .expect("verifier"),
                    ),
                    executor: Arc::new(CountingNarExecutor {
                        label: "ephemeral-worker".to_owned(),
                        executions: Arc::clone(&execs),
                    }),
                    clock: BuildMeshClock::fixed(now_s),
                    rpc_timeout: Duration::from_secs(20),
                    max_concurrent_streams: 16,
                },
            )
            .await
            .expect("bind worker");

            let store = open_test_store(root.path()).await;
            let factory = RemotePoolExecutorFactory::new(
                admitted_p2p_pool(&[("worker-x86", "x86_64-linux")]),
                vec![make_p2p_plan(
                    "worker-x86",
                    "x86_64-linux",
                    worker.endpoint_addr(),
                    &root.path().join("coord"),
                    now_s,
                    Arc::new(DynamicSignedCapProvider {
                        issuer,
                        allowed_targets: vec!["x86_64-linux".to_owned()],
                        now_s,
                        next_nonce: AtomicU64::new(0),
                    }),
                    P2pPoolMeshBinding::BindEphemeral {
                        secret_key: Some(Box::new(client_key)),
                        store_config: Box::new(StoreMeshConfig::loopback()),
                    },
                )],
                Vec::new(),
            )
            .expect("ephemeral factory");

            // 1. Construct, execute live P2P build, and drop INSIDE async Tokio context (no panic!).
            let dispatch = factory.create(&store).expect("ephemeral dispatch in async context");
            let (goal, _) = p2p_goal("x86_64-linux", "ffffffffffffffffffffffffffffffff-out");
            let res = dispatch.dispatch(goal).await.expect("ephemeral p2p build succeeds");
            assert_eq!(res.outputs.len(), 1);
            assert_eq!(execs.load(Ordering::SeqCst), 1);
            drop(dispatch);

            // 2. Construct and drop OUTSIDE any Tokio runtime (synchronous OS thread, no panic!).
            let worker_addr = worker.endpoint_addr();
            let store_sync = store;
            std::thread::spawn(move || {
                let sync_dispatch = factory.create(&store_sync).expect("ephemeral dispatch in sync thread");
                assert_eq!(sync_dispatch.endpoint_ids(), &["worker-x86".to_string()]);
                drop(sync_dispatch);
                drop(worker_addr);
            })
            .join()
            .expect("sync thread must not panic on create or drop");

            worker.shutdown().await;
        }

        #[test]
        fn plan_pool_factory_wires_p2p_from_config_and_rejects_non_token_fd() {
            use std::io::Seek as _;
            use std::io::Write as _;
            #[cfg(unix)]
            use std::os::fd::AsRawFd as _;

            let root = tempfile::tempdir().expect("tempdir");
            let now_s = 1_000u64;
            let worker_key = SecretKey::generate();
            let client_key = SecretKey::generate();
            let issuer = SigningKey::from_bytes(&[91u8; 32]);
            let worker_id: EndpointId = worker_key.public();
            let worker_uri = format!("iroh://{worker_id}?addr=127.0.0.1:4433");

            let binding_dir = root.path().join("bindings");
            let store =
                crate::remote_build::endpoint::EndpointBindingStore::open(&binding_dir).expect("open binding store");
            let spec = EndpointBindingSpec {
                kind: EndpointKind::BuilderTicket,
                name: "p2p-worker".to_owned(),
                scope: "native-build".to_owned(),
                trust_requirement: "signed".to_owned(),
                store_prefix: "/mantle/store".to_owned(),
                expires_unix_s: 10_000,
            };
            store.create(spec.clone(), None, now_s).expect("create binding");
            let bindings = crate::remote_build::endpoint_config::RemoteEndpointBindingConfig::from_build_endpoints(
                binding_dir,
                vec![crate::remote_build::endpoint_config::BuildEndpointBindingConfig {
                    endpoint_binding: EndpointBinding { spec, generation: 1 },
                    scope: "native-build".to_owned(),
                    trust_requirement: "signed".to_owned(),
                }],
            )
            .expect("binding config");

            let farm_path = root.path().join("remote-builders.ncl");
            let contract_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/remote-builders.ncl");
            let farm_ncl = format!(
                r#"
let remote = import "{}" in
{{
  pools = [({{
    pool_id = "p2p-pool",
    endpoints = [{{
      endpoint_id = "p2p-worker",
      transport = 'p2p,
      credential_reference = "p2p-worker-cap",
      p2p_endpoint_uri = "{worker_uri}",
      profile = {{
        system = "x86_64-linux",
        sandbox_mode = 'practical,
        network_mode = 'none,
        worker_generation = 1,
        max_concurrency = 1,
      }},
      trusted_output_keys = [{{
        public_key_name = "p2p-worker-1",
        public_key_base64 = "dGVzdC1rZXk=",
      }}],
    }}],
    session = {{
      max_concurrency = 1,
      job_count_max = 16,
      session_bytes_max = 1048576,
    }},
  }} | remote.RemoteBuilderPool)],
}}
"#,
                contract_path.display()
            );
            std::fs::write(&farm_path, farm_ncl).expect("write farm");

            // Negative: plain stdio ticket_id:secret on FD fails closed for p2p endpoint!
            let mut bad_fd_file = tempfile::tempfile().expect("bad fd file");
            bad_fd_file.write_all(b"ticket-1:plain-secret\n").expect("write bad fd");
            bad_fd_file.rewind().expect("rewind bad fd");
            let bad_fds = vec![format!("p2p-worker={}", bad_fd_file.as_raw_fd())];
            let err = plan_pool_factory(PoolFactoryInput {
                farm_path: &farm_path,
                pool_id: "p2p-pool",
                bindings: &bindings,
                ticket_fds: &bad_fds,
                store_prefix: "/mantle/store",
                state_dir: root.path(),
                now_unix_s: now_s,
                build_time_limit_secs: 60,
                preferences: Vec::new(),
                resource_requirements: None,
            })
            .expect_err("plain bearer ticket must fail closed for p2p endpoint");
            assert!(err.to_string().contains("admission-token-malformed"), "got {err}");

            // Positive: valid JSON RemoteBuildAdmissionToken on FD wires P2P factory cleanly!
            let cap = SignedBuildCapabilityV1::sign(&issuer, BuildCapabilitySpec {
                holder_endpoint_id: client_key.public(),
                worker_endpoint_id: worker_id,
                allowed_targets: vec!["x86_64-linux".to_owned()],
                max_capacity: Capacity {
                    cpu_units: 4,
                    memory_bytes: 1024 * 1024,
                    scratch_bytes: 1024 * 1024,
                },
                action_digest_scope: None,
                not_before_unix_s: now_s - 60,
                expires_unix_s: now_s + 600,
                nonce: [5u8; 32],
            })
            .expect("sign cap");
            let token = RemoteBuildAdmissionToken::SignedCapabilityV1 { capability: cap };
            let mut good_fd_file = tempfile::tempfile().expect("good fd file");
            good_fd_file.write_all(&serde_json::to_vec(&token).expect("encode token")).expect("write good fd");
            good_fd_file.rewind().expect("rewind good fd");
            let good_fds = vec![format!("p2p-worker={}", good_fd_file.as_raw_fd())];
            let factory = plan_pool_factory(PoolFactoryInput {
                farm_path: &farm_path,
                pool_id: "p2p-pool",
                bindings: &bindings,
                ticket_fds: &good_fds,
                store_prefix: "/mantle/store",
                state_dir: root.path(),
                now_unix_s: now_s,
                build_time_limit_secs: 60,
                preferences: Vec::new(),
                resource_requirements: None,
            })
            .expect("plan_pool_factory admits p2p endpoint with JSON admission token");
            assert_eq!(factory.admitted.endpoint_names(), &["p2p-worker".to_string()]);
        }

        struct TrailingBytesNarExecutor {
            payload: Vec<u8>,
            trailing: Vec<u8>,
        }

        impl RemoteBuildExecutor for TrailingBytesNarExecutor {
            fn execute<'a>(
                &'a self,
                _ctx: RemoteBuildExecutionContext,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<(String, Vec<u8>)>, String>> + Send + 'a>> {
                let payload = self.payload.clone();
                let trailing = self.trailing.clone();
                Box::pin(async move {
                    let mut nar_buf = Vec::new();
                    let nar = nix_compat::nar::writer::open(&mut nar_buf).map_err(|err| err.to_string())?;
                    nar.file(false, payload.len() as u64, &mut std::io::Cursor::new(&payload))
                        .map_err(|err| err.to_string())?;
                    nar_buf.extend_from_slice(&trailing);
                    Ok(vec![("out.nar".to_owned(), nar_buf)])
                })
            }
        }

        fn fod_goal(out_basename: &str, expected_nar_sha256_hex: &str) -> PreparedPoolGoal {
            let drv_out_path = format!("/nix/store/{out_basename}");
            let drv_json = serde_json::json!({
                "args": ["-c", "echo fod"],
                "builder": "/bin/sh",
                "env": { "out": drv_out_path },
                "inputDrvs": {},
                "inputSrcs": [],
                "outputs": {
                    "out": {
                        "path": drv_out_path,
                        "hashAlgo": "r:sha256",
                        "hash": expected_nar_sha256_hex,
                    }
                },
                "system": "x86_64-linux",
            })
            .to_string();
            let mut request = snix_build::buildservice::BuildRequest::default();
            request.command_args = vec!["/bin/sh".to_owned(), "-c".to_owned(), "echo fod".to_owned()];
            request.outputs = vec![PathBuf::from(out_basename)];
            PreparedPoolGoal::new(PreparedPoolGoalFacts {
                request,
                action_ref: format!("action:fod-{out_basename}"),
                drv_path: format!("/mantle/store/00000000000000000000000000000000-fod-{out_basename}.drv"),
                derivation_json: drv_json,
                closure: Vec::new(),
                system: "x86_64-linux".to_owned(),
                required_features: Vec::new(),
                required_sandbox_mode: "practical".to_owned(),
                required_network_mode: "none".to_owned(),
                semantic_accelerator_classes: Vec::new(),
                requested: Capacity {
                    cpu_units: 1,
                    memory_bytes: 1024 * 1024,
                    scratch_bytes: 1024 * 1024,
                },
                resource_requirements: Some(RemoteResourceRequirements {
                    quantities: RemoteResourceVector {
                        cpu_units: 1,
                        memory_bytes: 1024 * 1024,
                        scratch_bytes: 1024 * 1024,
                        accelerators: Vec::new(),
                        named_tokens: Vec::new(),
                    },
                    semantic_accelerator_classes: Vec::new(),
                }),
            })
            .expect("fod prepared goal")
        }

        #[tokio::test]
        async fn p2p_pool_factory_rejects_wrong_ca_hash_and_trailing_nar_bytes() {
            use sha2::Digest as _;

            let root = tempfile::tempdir().expect("tempdir");
            let now_s = crate::unix_time_now_s().expect("unix time");
            let issuer = SigningKey::from_bytes(&[83u8; 32]);
            let client_key = SecretKey::generate();
            let good_worker_key = SecretKey::generate();
            let trailing_small_key = SecretKey::generate();
            let trailing_large_key = SecretKey::generate();
            let policy = StoreMeshPeerPolicy::from_endpoint_ids([
                client_key.public(),
                good_worker_key.public(),
                trailing_small_key.public(),
                trailing_large_key.public(),
            ])
            .expect("peer policy");

            let clean_payload = b"fod-verified-content-12345".to_vec();
            let mut expected_nar = Vec::new();
            nix_compat::nar::writer::open(&mut expected_nar)
                .expect("open nar")
                .file(false, clean_payload.len() as u64, &mut std::io::Cursor::new(&clean_payload))
                .expect("write nar");
            let expected_sha256_hex = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(&expected_nar));
            let wrong_sha256_hex = "0".repeat(64);

            let bind_worker = |key: SecretKey, trailing: Vec<u8>| {
                let policy = policy.clone();
                let payload = clean_payload.clone();
                let verifying = issuer.verifying_key();
                async move {
                    let id = key.public();
                    UnifiedMeshNode::bind_with_remote_build(
                        key,
                        loopback_mesh_config(),
                        policy,
                        RemoteBuildWorkerConfig {
                            supported_targets: vec!["x86_64-linux".to_owned()],
                            total_capacity: Capacity {
                                cpu_units: 8,
                                memory_bytes: 16 * 1024 * 1024 * 1024,
                                scratch_bytes: 32 * 1024 * 1024 * 1024,
                            },
                            admission: Arc::new(
                                SignedCapabilityAdmissionVerifier::new(id, [verifying]).expect("verifier"),
                            ),
                            executor: Arc::new(TrailingBytesNarExecutor { payload, trailing }),
                            clock: BuildMeshClock::fixed(now_s),
                            rpc_timeout: Duration::from_secs(20),
                            max_concurrent_streams: 16,
                        },
                    )
                    .await
                    .expect("bind worker")
                }
            };

            let good_worker = bind_worker(good_worker_key, Vec::new()).await;
            let trailing_small_worker = bind_worker(trailing_small_key, vec![0xDE; 16]).await;
            let trailing_large_worker = bind_worker(trailing_large_key, vec![0xAD; 16 * 1024]).await;
            let client_node = Arc::new(
                UnifiedMeshNode::bind_with_secret_key(client_key, loopback_mesh_config(), policy)
                    .await
                    .expect("bind client"),
            );
            let store = open_test_store(root.path()).await;

            let make_dispatch = |worker_addr: EndpointAddr| {
                let factory = RemotePoolExecutorFactory::new(
                    admitted_p2p_pool(&[("worker-x86", "x86_64-linux")]),
                    vec![make_p2p_plan(
                        "worker-x86",
                        "x86_64-linux",
                        worker_addr,
                        &root.path().join("coord"),
                        now_s,
                        Arc::new(DynamicSignedCapProvider {
                            issuer: issuer.clone(),
                            allowed_targets: vec!["x86_64-linux".to_owned()],
                            now_s,
                            next_nonce: AtomicU64::new(0),
                        }),
                        P2pPoolMeshBinding::ExistingNode(Arc::clone(&client_node)),
                    )],
                    Vec::new(),
                )
                .expect("factory");
                factory.create(&store).expect("dispatch")
            };

            // 1. B2: Declared CAHash mismatch fails closed and does NOT export output to store.
            let good_dispatch = make_dispatch(good_worker.endpoint_addr());
            let bad_fod_name = "22222222222222222222222222222222-bad-fod";
            let ca_err = good_dispatch
                .dispatch(fod_goal(bad_fod_name, &wrong_sha256_hex))
                .await
                .expect_err("wrong declared CAHash must fail closed");
            assert!(ca_err.to_string().contains("p2p-output-nar-ingest"), "got {ca_err}");
            assert!(!root.path().join("store-out").join(bad_fod_name).exists());

            // 2. B2 positive: Matching declared CAHash succeeds and exports verified output.
            let ok_fod_name = "33333333333333333333333333333333-ok-fod";
            good_dispatch
                .dispatch(fod_goal(ok_fod_name, &expected_sha256_hex))
                .await
                .expect("matching declared CAHash succeeds");
            assert_eq!(
                std::fs::read(root.path().join("store-out").join(ok_fod_name)).expect("read ok fod"),
                clean_payload
            );

            // 3. B2: Trailing 16 bytes after NAR EOF (inside BufReader window) fails closed!
            let small_trail_dispatch = make_dispatch(trailing_small_worker.endpoint_addr());
            let small_trail_name = "44444444444444444444444444444444-trail-16";
            let (small_goal, _) = p2p_goal("x86_64-linux", small_trail_name);
            let small_err = small_trail_dispatch
                .dispatch(small_goal)
                .await
                .expect_err("16 trailing bytes after NAR EOF must fail closed");
            assert!(
                small_err.to_string().contains("p2p-output-nar-trailing-bytes")
                    || small_err.to_string().contains("p2p-output-nar-size-mismatch"),
                "got {small_err}"
            );
            assert!(!root.path().join("store-out").join(small_trail_name).exists());

            // 4. B2: Trailing 16 KiB after NAR EOF (beyond BufReader window) fails closed!
            let large_trail_dispatch = make_dispatch(trailing_large_worker.endpoint_addr());
            let large_trail_name = "55555555555555555555555555555555-trail-16k";
            let (large_goal, _) = p2p_goal("x86_64-linux", large_trail_name);
            let large_err = large_trail_dispatch
                .dispatch(large_goal)
                .await
                .expect_err("16 KiB trailing bytes after NAR EOF must fail closed");
            assert!(
                large_err.to_string().contains("p2p-output-nar-size-mismatch")
                    || large_err.to_string().contains("p2p-output-nar-trailing-bytes"),
                "got {large_err}"
            );
            assert!(!root.path().join("store-out").join(large_trail_name).exists());

            drop(good_dispatch);
            drop(small_trail_dispatch);
            drop(large_trail_dispatch);
            if let Ok(node) = Arc::try_unwrap(client_node) {
                node.shutdown().await;
            }
            trailing_large_worker.shutdown().await;
            trailing_small_worker.shutdown().await;
            good_worker.shutdown().await;
        }
    }
}
