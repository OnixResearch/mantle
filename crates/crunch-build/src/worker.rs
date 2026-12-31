#![forbid(unsafe_code)]

//! Worker: imperative shell that drives Goal state machines.
//!
//! The Worker owns the `GoalRegistry` and orchestrates builds by:
//! 1. Creating goals lazily via `want()` — deduplicates by drv path
//! 2. Inspecting deps from `DerivationRegistry` to wire waiters
//! 3. Dispatching Ready goals through `Builder::prepare_build()`
//! 4. Spawning sandbox builds on a `JoinSet` with `Semaphore` concurrency
//! 5. Completing builds via `Builder::finish_build()`, notifying waiters
//! 6. Repeating until all root goals are terminal
//!
//! The Worker borrows `&mut Builder` for I/O — it never does I/O itself.
//! Goal state transitions are validated by the pure `Goal` API.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;

use bstr::BString;
use futures::FutureExt;
use nix_compat::derivation::Derivation;
use nix_compat::derivation::Output;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::build_ca_path_with_store_dir;
use snix_build::buildservice::BuildService;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::debug;
use tracing::info;

use crate::BuildFailureClass;
use crate::BuildFailureFacts;
use crate::BuildFailurePhase;
use crate::Error;
use crate::TypedFodMismatch;
use crate::causal_trace::CausalTraceCollector;
use crate::dynamic::DynamicAdmissionError;
use crate::dynamic::DynamicAdmissionLimits;
use crate::dynamic::DynamicParentHashFact;
use crate::dynamic::DynamicRegistrationDecision;
use crate::dynamic::ExistingDynamicRegistration;
use crate::dynamic::IdentityResolvedDynamicDerivation;
use crate::dynamic::RegistryReadyDynamicDerivation;
use crate::dynamic::ValidatedDynamicDerivation;
use crate::dynamic::admit_native_plan_derivation;
use crate::dynamic::parse_dynamic_candidate;
use crate::dynamic::plan_dynamic_registration;
use crate::dynamic::required_parent_paths;
use crate::dynamic::resolve_dynamic_identity;
use crate::dynamic::validate_dynamic_candidate;
use crate::dynamic::validate_registry_ready_batch;
use crate::dynamic_plan::AddressingMode;
use crate::dynamic_plan::CanonicalDynamicPlanV1;
use crate::dynamic_plan::CanonicalDynamicPlanV2;
use crate::dynamic_plan::DeclaredSourceInput;
use crate::dynamic_plan::DynamicInput;
use crate::dynamic_plan::DynamicPlaceholder;
use crate::dynamic_plan::DynamicUnit;
use crate::dynamic_plan::FixedOutputHashAlgo;
use crate::dynamic_plan::FixedOutputMode;
use crate::dynamic_plan::FixedOutputSpec;
use crate::dynamic_plan::MAX_DYNAMIC_PLAN_BYTES;
use crate::dynamic_plan::NarDigest;
use crate::dynamic_plan::OutputName;
use crate::dynamic_plan::SliceNodeKind;
use crate::dynamic_plan::SliceSource;
use crate::dynamic_plan::SliceTreeFact;
use crate::dynamic_plan::SourceId;
use crate::dynamic_plan::SourceV2;
use crate::dynamic_plan::StorePathString;
use crate::dynamic_plan::UnitId;
use crate::dynamic_plan::decode_validated_plan_v1;
use crate::dynamic_plan::decode_validated_plan_v2;
use crate::dynamic_plan::parse_dynamic_placeholders;
use crate::dynamic_plan::plan_slices;
use crate::dynamic_plan::resolve_dynamic_placeholders;
use crate::goal::Goal;
use crate::goal::GoalRegistry;
use crate::goal::GoalState;
use crate::goal::MAX_GOALS;
use crate::orchestrate::BuildOutcome;
use crate::orchestrate::Builder;
use crate::orchestrate::BuilderSourceSlice;
use crate::orchestrate::PrepareResult;
use crate::orchestrate::PreparedBuild;
use crate::plan_output_binding::BoundPlanRoot;
use crate::plan_output_binding::PLAN_OUTPUT_BINDINGS_ENV_KEY;
use crate::plan_output_binding::PLAN_OUTPUT_PROVENANCE_CLAIM_KEY;
use crate::plan_output_binding::PlanOutputBindingFailureKind;
use crate::plan_output_binding::PlanOutputBindingRecord;
use crate::plan_output_binding::bind_accepted_plan_root;
use crate::plan_output_binding::decode_binding_records;
use crate::registry::DerivationRegistry;
use crate::registry::MAX_ENTRIES;
use crate::scheduling::EligiblePreferenceFacts;
use crate::scheduling::HistoryBasis;
use crate::scheduling::HistoryInput;
use crate::scheduling::KnownGoalFacts;
use crate::scheduling::KnownGraphFacts;
use crate::scheduling::KnownGraphPressure;
use crate::scheduling::MAX_KNOWN_GRAPH_EDGES;
use crate::scheduling::MAX_PRIORITY_DECISIONS;
use crate::scheduling::OperatorPolicyClass;
use crate::scheduling::PriorityDecisionEvidence;
use crate::scheduling::ReadyGoalFacts;
use crate::scheduling::SchedulingPolicy;
use crate::scheduling::advance_scheduling_epoch;
use crate::scheduling::priority_decision_evidence;
use crate::scheduling::rank_ready_goals;
use crate::scheduling::recompute_affected_pressure;

type PendingRegistryEntry = (
    StorePath<String>,
    [u8; 32],
    nix_compat::derivation::Derivation,
    bool,
    Vec<String>,
    Option<crunch_attestation::Claims>,
);
type CreatedGoal = (String, Vec<StorePath<String>>);
type BuildTaskOutput = (String, Result<snix_build::buildservice::BuildResult, Error>);
type PreflightRootInputs = (StorePath<String>, Arc<Derivation>);

struct CreateGoalsBfsState {
    queue: VecDeque<StorePath<String>>,
    queued_roots: BTreeSet<String>,
    queued_demands: HashMap<String, BTreeSet<String>>,
    to_inspect: Vec<CreatedGoal>,
    to_inspect_keys: BTreeSet<String>,
}

struct FailedDepEdge<'a> {
    waiter_key: &'a str,
    dep_key: &'a str,
}

mod dynamic_plan;
#[cfg(test)]
pub(crate) mod tests;
mod watch_mode;

pub use dynamic_plan::CanonicalNativePlan;
pub use dynamic_plan::NativeDynamicPlanAccepted;
pub use dynamic_plan::NativeDynamicPlanRejection;
pub use dynamic_plan::NativeDynamicPlanRejectionKind;
pub use dynamic_plan::NativeDynamicPlanReport;
pub use dynamic_plan::NativeDynamicPlanScan;
pub use dynamic_plan::NativeDynamicSourceSliceReport;
use dynamic_plan::*;
pub use watch_mode::WatchWorkerEvent;
pub use watch_mode::WatchWorkerUpdate;

/// A derivation arriving from the eval thread.
///
/// Contains the root drv_path plus all newly-converted entries
/// (the root and its transitive deps). The Worker inserts these
/// into `DerivationRegistry` before calling `want()`, enabling
/// true eval/build overlap: leaf deps start building while later
/// roots are still being converted.
#[derive(Debug, Clone)]
pub struct EvalMessage {
    /// Human-readable label (e.g., package name).
    pub label: String,
    /// The root derivation's store path.
    pub drv_path: StorePath<String>,
    /// Derivation entries discovered during this root's conversion.
    /// Each tuple: (drv_path, hash_derivation_modulo, Derivation, is_ca, dynamic_plan_outputs,
    /// provenance_claims). Inserted into `DerivationRegistry` before `want()` so deps
    /// are known. Diamond deps already in the registry are skipped
    /// (insert is idempotent by drv path).
    pub new_entries: Vec<PendingRegistryEntry>,
}

/// Maximum supported concurrent in-flight build budget. The constructor,
/// dispatch shell, and semaphore all enforce this bound.
const MAX_IN_FLIGHT: u32 = 64;
const BLAKE3_HEX_CHARS_PER_BYTE: usize = 2;
const BLAKE3_HEX_LENGTH: usize = blake3::OUT_LEN.saturating_mul(BLAKE3_HEX_CHARS_PER_BYTE);
const MAX_FAILED_BUILD_LOG_BYTES: usize = 1_048_576;

/// A root goal that failed, with error context.
#[derive(Debug, Clone)]
pub struct FailedGoal {
    /// Absolute drv-path key.
    pub drv_key: String,
    /// Derivation that caused this root failure.
    pub origin_drv_key: String,
    /// Lifecycle phase where the originating failure occurred.
    pub phase: BuildFailurePhase,
    /// Typed failure class preserved from the originating failure.
    pub error_class: BuildFailureClass,
    /// Structured FOD hash mismatch payload when `error_class` is `FixedOutputHashMismatch`.
    pub fod_mismatch: Option<TypedFodMismatch>,
    /// Human-readable error message at the selected root.
    pub error: String,
    /// Original error from the derivation that caused the root failure.
    pub origin_error: String,
    /// Bounded build-service log retained when output admission fails after execution.
    pub build_log: Option<String>,
}

/// Result of running the Worker: outcomes for root goals.
#[derive(Debug)]
pub struct WorkerResult {
    /// Build outcomes for root derivations that succeeded.
    pub outcomes: Vec<BuildOutcome>,
    /// Build outcomes for every completed goal, including dependencies.
    pub all_outcomes: Vec<BuildOutcome>,
    /// Root goals that failed (build error or dep failure).
    pub failed: Vec<FailedGoal>,
    /// Native dynamic-plan accepted/rejected rows discovered during the run.
    pub native_dynamic_plans: Vec<NativeDynamicPlanReport>,
    /// Accepted and rejected late-bound static input rows.
    pub plan_output_bindings: Vec<NativePlanOutputBindingReport>,
    /// Bounded, redacted evidence for each selected ready goal.
    pub priority_decisions: Vec<PriorityDecisionEvidence>,
    /// Waiters woken by completed goals in this run.
    pub waiter_notifications: u32,
}

/// Observed late binding for one statically evaluated consumer input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePlanOutputBindingReport {
    pub consumer_drv_key: String,
    pub name: String,
    pub producer_drv_path: StorePath<String>,
    pub plan_output: String,
    pub root: String,
    pub unit_output: String,
    pub plan_digest: Option<String>,
    pub root_drv_path: Option<StorePath<String>>,
    pub output_path: Option<StorePath<String>>,
    pub status: String,
    pub failure_reason: Option<String>,
}

#[derive(Debug)]
struct PlanOutputBindingState {
    record: PlanOutputBindingRecord,
    root: Option<BoundPlanRoot>,
    plan_digest: Option<String>,
    realized_path: Option<StorePath<String>>,
    failure: Option<PlanOutputBindingFailureKind>,
}

struct LiveCpuWorkerCollector {
    tracker: crate::live_cpu::LiveCpuTracker,
    rx: mpsc::Receiver<snix_build::buildservice::SandboxCpuSampleEvent>,
    allocated_cores: crate::live_cpu::AllocatedCores,
    active_generations: HashMap<String, crate::live_cpu::AttemptGeneration>,
    latest_observed_at_usec: crate::live_cpu::MonotonicTimestampUsec,
}

impl LiveCpuWorkerCollector {
    fn advance_clock_from_sample(&mut self, event: &crate::live_cpu::LiveCpuSampleEvent) {
        let observed_usec = match &event.measurement {
            crate::live_cpu::LiveCpuRawMeasurement::Started { observed_at_usec, .. }
            | crate::live_cpu::LiveCpuRawMeasurement::Sampled { observed_at_usec, .. }
            | crate::live_cpu::LiveCpuRawMeasurement::Unreadable { observed_at_usec }
            | crate::live_cpu::LiveCpuRawMeasurement::Retired { observed_at_usec, .. } => *observed_at_usec,
        };
        if observed_usec.as_usec() > self.latest_observed_at_usec.as_usec() {
            self.latest_observed_at_usec = observed_usec;
        }
    }

    fn drain_channel(&mut self) {
        let drain_max_count = self.tracker.policy().channel_capacity_count.saturating_mul(2);
        for _ in 0..drain_max_count {
            match self.rx.try_recv() {
                Ok(raw_event) => {
                    if let Ok(event) = crate::live_cpu::from_snix_sample_event(&raw_event) {
                        self.advance_clock_from_sample(&event);
                        let _ = self.tracker.ingest(&event);
                    }
                }
                Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                    break;
                }
            }
        }
    }
}

// Stored in canonical artifact provenance only after an accepted plan and
// realized root have been observed. The reference name is the canonical sort key.
#[derive(serde::Serialize)]
struct BoundPlanOutputProvenance<'a> {
    name: &'a str,
    producer_drv_path: String,
    plan_output: &'a str,
    plan_digest: &'a str,
    root: &'a str,
    unit_output: &'a str,
    root_drv_path: String,
    output_path: String,
}

fn attach_observed_binding_claim(
    claims: &mut Option<crunch_attestation::Claims>,
    consumer_drv_key: &str,
    claim: String,
) -> Result<(), Error> {
    let claims = claims.get_or_insert_with(Default::default);
    if let Some(existing) = claims.extra.get(PLAN_OUTPUT_PROVENANCE_CLAIM_KEY) {
        if existing == &claim {
            return Ok(());
        }
        return Err(Error::Store(format!("plan-output-identity-conflict: {consumer_drv_key}")));
    }
    claims.extra.insert(PLAN_OUTPUT_PROVENANCE_CLAIM_KEY.to_string(), claim);
    Ok(())
}

struct AcceptedNativePlanBinding {
    plan: CanonicalNativePlan,
    registered_units: BTreeMap<UnitId, StorePath<String>>,
}

enum NativePlanBindingFact {
    Accepted(Box<AcceptedNativePlanBinding>),
    Rejected,
}

impl PlanOutputBindingState {
    fn report(&self, consumer_drv_key: &str) -> NativePlanOutputBindingReport {
        NativePlanOutputBindingReport {
            consumer_drv_key: consumer_drv_key.to_owned(),
            name: self.record.name.clone(),
            producer_drv_path: self.record.producer_drv_path.clone(),
            plan_output: self.record.plan_output.as_str().to_owned(),
            root: self.record.root.as_str().to_owned(),
            unit_output: self.record.unit_output.as_str().to_owned(),
            plan_digest: self.plan_digest.clone(),
            root_drv_path: self.root.as_ref().map(|root| root.drv_path.clone()),
            output_path: self.realized_path.clone(),
            status: if self.failure.is_some() {
                "rejected"
            } else if self.realized_path.is_some() {
                "bound"
            } else {
                "pending"
            }
            .to_owned(),
            failure_reason: self.failure.map(|failure| failure.as_str().to_owned()),
        }
    }
}

fn bounded_failed_build_log(log: Option<&str>) -> Option<String> {
    log.filter(|value| value.len() <= MAX_FAILED_BUILD_LOG_BYTES).map(str::to_string)
}

fn finish_worker_result(
    outcomes: Vec<BuildOutcome>,
    all_outcomes: Vec<BuildOutcome>,
    mut failed: Vec<FailedGoal>,
    mut native_dynamic_plans: Vec<NativeDynamicPlanReport>,
    plan_output_bindings: Vec<NativePlanOutputBindingReport>,
    priority_decisions: Vec<PriorityDecisionEvidence>,
    waiter_notifications: u32,
) -> WorkerResult {
    sort_native_dynamic_plan_reports(&mut native_dynamic_plans);
    for row in &mut failed {
        if let Some(binding) = plan_output_bindings
            .iter()
            .find(|binding| binding.consumer_drv_key == row.drv_key && binding.failure_reason.is_some())
            && let Some(reason) = binding.failure_reason.as_ref()
        {
            row.error = reason.clone();
            row.origin_error = reason.clone();
            row.origin_drv_key = row.drv_key.clone();
            row.build_log = None;
        }
    }
    debug_assert!(u32::try_from(priority_decisions.len()).is_ok_and(|count| count <= MAX_PRIORITY_DECISIONS));
    debug_assert!(
        priority_decisions
            .iter()
            .all(|decision| decision.known_graph_basis == crate::scheduling::KNOWN_GRAPH_BASIS)
    );
    WorkerResult {
        outcomes,
        all_outcomes,
        failed,
        native_dynamic_plans,
        plan_output_bindings,
        priority_decisions,
        waiter_notifications,
    }
}

/// Mutable loop state shared across worker helper methods.
///
/// Groups the recurring `&mut` references that flow through
/// dispatch, completion, and wait helpers. Keeps the method
/// signatures under the 5-parameter limit.
struct WorkerLoopState<'a> {
    sem: Arc<Semaphore>,
    join_set: JoinSet<BuildTaskOutput>,
    pending_meta: HashMap<String, PreparedBuild>,
    outcomes: &'a mut Vec<BuildOutcome>,
    all_outcomes: &'a mut Vec<BuildOutcome>,
    failed: &'a mut Vec<FailedGoal>,
    native_dynamic_plans: &'a mut Vec<NativeDynamicPlanReport>,
    completed_count: u32,
}

/// Build scheduler that drives Goal state machines.
///
/// The Worker is the imperative shell. It holds mutable state
/// (goal registry, deterministic priority-ready set, in-flight tracking) and borrows
/// the Builder for all I/O. Goal transitions and scheduling are functional cores.
pub struct Worker {
    registry: GoalRegistry,
    ready_goals: BTreeMap<String, ReadyGoalFacts>,
    goal_preferences: BTreeMap<String, (OperatorPolicyClass, EligiblePreferenceFacts)>,
    scheduling_policy: SchedulingPolicy,
    scheduling_history: HistoryInput,
    scheduling_epoch: u32,
    pressure_cache: BTreeMap<String, KnownGraphPressure>,
    pressure_dirty_goals: BTreeSet<String>,
    /// Goals first requested as roots after they finished; settled before dispatch.
    late_roots: BTreeSet<String>,
    /// Failures of goals that were not roots when they failed, kept for a later root request.
    dependency_failures: BTreeMap<String, FailedGoal>,
    /// Bounded build logs of failed non-root goals, kept once per failed goal.
    dependency_failure_logs: BTreeMap<String, String>,
    /// Derivations whose outputs are already complete; their inputs are not goals.
    satisfied_drvs: BTreeSet<String>,
    priority_decisions: Vec<PriorityDecisionEvidence>,
    plan_output_bindings: BTreeMap<String, Vec<PlanOutputBindingState>>,
    native_plan_binding_facts: BTreeMap<(String, String), NativePlanBindingFact>,
    max_jobs: u32,
    causal_trace: Option<CausalTraceCollector>,
    live_cpu: Option<LiveCpuWorkerCollector>,
    // Senders and reservations outlive cancellation until each BuildService
    // future returns, including its sandbox/fetch teardown owner.
    build_cancellations: Option<HashMap<String, watch::Sender<bool>>>,
    is_watch_active: bool,
    streaming_cancellation: Option<watch::Receiver<bool>>,
    /// Waiters woken by completed goals in this run.
    waiter_notifications: u32,
    /// Union of output names demanded for each tracked goal.
    goal_demands: HashMap<String, BTreeSet<String>>,
    /// Output names satisfied by the most recent completed outcome of a Done goal.
    satisfied_outputs: HashMap<String, BTreeSet<String>>,
    /// Brand-new preflight-eligible root keys awaiting authenticated cache preflight
    /// before their `input_derivations` are expanded.
    pending_preflight_roots: VecDeque<String>,
    /// Membership index mirroring `pending_preflight_roots` for duplicate
    /// suppression and O(log N) retraction while the root stays in `Pending`.
    deferred_root_keys: BTreeSet<String>,
    /// Optional per-FOD `pasta` network namespace isolation mode.
    fod_network_isolation_mode: Option<crate::pasta_netns::FodNetworkIsolationMode>,
    /// Structured per-FOD `pasta` isolation reports (including any host fallback reports).
    fod_pasta_isolation_reports: Vec<crate::pasta_netns::PastaIsolationReport>,
}

fn format_available_outputs(derivation: &Derivation) -> String {
    let available: Vec<&str> = derivation.outputs.keys().map(String::as_str).collect();
    available.join(", ")
}

fn validate_output_selection(
    drv_name: &str,
    derivation: &Derivation,
    outputs: Option<&BTreeSet<String>>,
) -> Result<BTreeSet<String>, Error> {
    assert!(!drv_name.is_empty(), "derivation name must not be empty");
    let Some(selected) = outputs else {
        return Ok(derivation.outputs.keys().cloned().collect());
    };
    if selected.is_empty() {
        return Err(Error::InvalidOutputSelection {
            drv_name: drv_name.to_string(),
            output: "<empty>".to_string(),
            available: format_available_outputs(derivation),
        });
    }
    for output_name in selected {
        if !derivation.outputs.contains_key(output_name) {
            return Err(Error::InvalidOutputSelection {
                drv_name: drv_name.to_string(),
                output: output_name.clone(),
                available: format_available_outputs(derivation),
            });
        }
    }
    debug_assert!(selected.iter().all(|name| derivation.outputs.contains_key(name)));
    Ok(selected.clone())
}

fn upsert_build_outcome(list: &mut Vec<BuildOutcome>, mut outcome: BuildOutcome) {
    if let Some(existing) = list.iter_mut().find(|row| row.drv_path == outcome.drv_path) {
        for (name, path_info) in &existing.outputs {
            outcome.outputs.entry(name.clone()).or_insert_with(|| path_info.clone());
        }
        for (name, report) in &existing.substitutions {
            outcome.substitutions.entry(name.clone()).or_insert_with(|| report.clone());
        }
        outcome.cached = existing.cached && outcome.cached;
        *existing = outcome;
    } else {
        list.push(outcome);
    }
}

fn redacted_goal_identity(goal_key: &str) -> String {
    let digest = blake3::hash(goal_key.as_bytes()).to_hex().to_string();
    debug_assert_eq!(digest.len(), BLAKE3_HEX_LENGTH);
    debug_assert!(!digest.chars().any(char::is_control));
    digest
}

impl Worker {
    /// Create a test Worker with the default scheduling policy.
    #[cfg(test)]
    pub(crate) fn new(max_jobs: u32) -> Self {
        Self::with_scheduling_policy(max_jobs, SchedulingPolicy::default())
            .expect("default scheduling policy must be valid")
    }

    /// Create a Worker with an explicit, validated scheduling policy.
    pub fn with_scheduling_policy(max_jobs: u32, scheduling_policy: SchedulingPolicy) -> Result<Self, Error> {
        if max_jobs == 0 || max_jobs > MAX_IN_FLIGHT {
            return Err(Error::Store(format!("max_jobs must be between 1 and {MAX_IN_FLIGHT}; got {max_jobs}")));
        }
        debug_assert!(max_jobs >= 1, "max_jobs must be >= 1");
        debug_assert!(max_jobs <= MAX_IN_FLIGHT, "max_jobs exceeds MAX_IN_FLIGHT");
        scheduling_policy
            .validate()
            .map_err(|error| Error::Store(format!("invalid scheduling policy: {error}")))?;

        Ok(Self {
            registry: GoalRegistry::new(),
            ready_goals: BTreeMap::new(),
            goal_preferences: BTreeMap::new(),
            scheduling_policy,
            scheduling_history: HistoryInput::Missing,
            scheduling_epoch: 0,
            pressure_cache: BTreeMap::new(),
            pressure_dirty_goals: BTreeSet::new(),
            late_roots: BTreeSet::new(),
            dependency_failures: BTreeMap::new(),
            dependency_failure_logs: BTreeMap::new(),
            satisfied_drvs: BTreeSet::new(),
            priority_decisions: Vec::new(),
            plan_output_bindings: BTreeMap::new(),
            native_plan_binding_facts: BTreeMap::new(),
            max_jobs,
            causal_trace: None,
            live_cpu: None,
            build_cancellations: None,
            is_watch_active: false,
            streaming_cancellation: None,
            waiter_notifications: 0,
            goal_demands: HashMap::new(),
            satisfied_outputs: HashMap::new(),
            pending_preflight_roots: VecDeque::new(),
            deferred_root_keys: BTreeSet::new(),
            fod_network_isolation_mode: None,
            fod_pasta_isolation_reports: Vec::new(),
        })
    }

    /// Configure per-FOD `pasta` network namespace isolation for fixed-output derivations.
    pub fn set_fod_network_isolation_mode(&mut self, mode: Option<crate::pasta_netns::FodNetworkIsolationMode>) {
        self.fod_network_isolation_mode = mode;
    }

    /// Returns the configured per-FOD `pasta` network namespace isolation mode, if any.
    pub fn fod_network_isolation_mode(&self) -> Option<&crate::pasta_netns::FodNetworkIsolationMode> {
        self.fod_network_isolation_mode.as_ref()
    }

    /// Drain recorded per-FOD `pasta` isolation reports (including any `PastaFallbackReport`s).
    pub fn take_fod_pasta_isolation_reports(&mut self) -> Vec<crate::pasta_netns::PastaIsolationReport> {
        std::mem::take(&mut self.fod_pasta_isolation_reports)
    }

    /// Treat these derivations as complete: create their goal, but never expand
    /// their inputs into new goals. Selected roots must not be included.
    pub fn set_satisfied_drvs(&mut self, satisfied_drvs: BTreeSet<String>) {
        self.satisfied_drvs = satisfied_drvs;
    }

    /// Enable observation only for this invocation; trace state never schedules work.
    pub fn enable_causal_trace(&mut self, store_prefix: &str) {
        self.causal_trace = Some(CausalTraceCollector::with_store_prefix(store_prefix));
    }

    pub fn take_causal_trace(&mut self) -> Result<Option<crate::causal_trace::Trace>, Error> {
        self.causal_trace
            .take()
            .map(|collector| collector.finish().map_err(|reason| Error::Store(format!("causal trace: {reason:?}"))))
            .transpose()
    }

    /// Enable opt-in, bounded, non-authoritative live CPU diagnostics for owned
    /// local build attempts. Returns the bounded sender to attach to
    /// `BubblewrapBuildService::with_live_cpu_diagnostics`.
    pub fn enable_live_cpu_diagnostics(
        &mut self,
        policy: crate::live_cpu::LiveCpuClassifierPolicy,
        allocated_cores: crate::live_cpu::AllocatedCores,
    ) -> Result<mpsc::Sender<snix_build::buildservice::SandboxCpuSampleEvent>, Error> {
        policy.validate().map_err(|err| Error::Store(format!("live CPU diagnostics policy: {err}")))?;
        let tracker = crate::live_cpu::LiveCpuTracker::new(policy.clone())
            .map_err(|err| Error::Store(format!("live CPU diagnostics tracker: {err}")))?;
        let channel_len = usize::try_from(policy.channel_capacity_count)
            .map_err(|err| Error::Store(format!("live CPU channel capacity: {err}")))?;
        let (tx, rx) = mpsc::channel(channel_len);
        self.live_cpu = Some(LiveCpuWorkerCollector {
            tracker,
            rx,
            allocated_cores,
            active_generations: HashMap::new(),
            latest_observed_at_usec: crate::live_cpu::MonotonicTimestampUsec::from_usec(0),
        });
        debug_assert!(self.live_cpu.is_some());
        debug_assert!(allocated_cores.as_u32() >= 1);
        Ok(tx)
    }

    pub fn record_live_cpu_event(
        &mut self,
        event: &crate::live_cpu::LiveCpuSampleEvent,
    ) -> Option<crate::live_cpu::LiveCpuIngestDisposition> {
        let collector = self.live_cpu.as_mut()?;
        collector.advance_clock_from_sample(event);
        Some(collector.tracker.ingest(event))
    }

    pub fn live_cpu_summary(&mut self) -> Option<crate::live_cpu::LiveCpuDiagnosticsReport> {
        self.drain_live_cpu_diagnostics();
        let collector = self.live_cpu.as_ref()?;
        Some(collector.tracker.report(collector.latest_observed_at_usec))
    }

    pub fn live_cpu_summary_at(
        &mut self,
        now_usec: crate::live_cpu::MonotonicTimestampUsec,
    ) -> Option<crate::live_cpu::LiveCpuDiagnosticsReport> {
        self.drain_live_cpu_diagnostics();
        let collector = self.live_cpu.as_ref()?;
        Some(collector.tracker.report(now_usec))
    }

    pub fn take_live_cpu_diagnostics(&mut self) -> Option<crate::live_cpu::LiveCpuDiagnosticsReport> {
        self.drain_live_cpu_diagnostics();
        let collector = self.live_cpu.take()?;
        Some(collector.tracker.report(collector.latest_observed_at_usec))
    }

    fn drain_live_cpu_diagnostics(&mut self) {
        let Some(collector) = self.live_cpu.as_mut() else {
            return;
        };
        collector.drain_channel();
    }

    fn prepare_live_cpu_attempt(&mut self, drv_key: &str) -> Option<snix_build::buildservice::LiveCpuAttemptContext> {
        let collector = self.live_cpu.as_mut()?;
        collector.drain_channel();
        let generation = collector.tracker.register_attempt(drv_key.to_string(), collector.allocated_cores).ok()?;
        collector.active_generations.insert(drv_key.to_string(), generation);
        Some(snix_build::buildservice::LiveCpuAttemptContext {
            attempt_label: drv_key.to_string(),
            generation: generation.as_u64(),
        })
    }

    fn retire_live_cpu_attempt(&mut self, drv_key: &str, reason: crate::live_cpu::LiveCpuRetirementReason) {
        let Some(collector) = self.live_cpu.as_mut() else {
            return;
        };
        collector.drain_channel();
        if let Some(generation) = collector.active_generations.remove(drv_key) {
            let _ = collector.tracker.retire_attempt(drv_key, generation, reason);
        }
    }

    /// Replace optional duration-class history and invalidate only known graph
    /// components when the next priority snapshot is taken.
    pub fn set_scheduling_history(&mut self, scheduling_history: HistoryInput) {
        self.scheduling_history = scheduling_history;
        self.pressure_dirty_goals.extend(self.registry.iter().map(|(key, _)| key.to_string()));
        debug_assert_eq!(self.pressure_dirty_goals.len(), self.registry.iter().count());
        debug_assert!(u32::try_from(self.pressure_dirty_goals.len()).is_ok_and(|count| count <= MAX_GOALS));
    }

    /// Set provider-neutral preference facts for a known goal.
    pub fn set_goal_scheduling_preference(
        &mut self,
        goal_key: &str,
        operator_policy_class: OperatorPolicyClass,
        preference: EligiblePreferenceFacts,
    ) -> Result<(), Error> {
        if !self.registry.contains(goal_key) {
            return Err(Error::Store(format!(
                "scheduler preference references unknown goal identity blake3:{}",
                redacted_goal_identity(goal_key)
            )));
        }
        self.goal_preferences.insert(goal_key.to_string(), (operator_policy_class, preference));
        if let Some(ready) = self.ready_goals.get_mut(goal_key) {
            ready.operator_policy_class = operator_policy_class;
            ready.preference = preference;
        }
        debug_assert!(self.goal_preferences.contains_key(goal_key));
        debug_assert!(self.ready_goals.get(goal_key).is_none_or(|ready| {
            ready.operator_policy_class == operator_policy_class && ready.preference == preference
        }));
        Ok(())
    }

    fn enqueue_ready_goal(&mut self, goal_key: &str) -> Result<(), Error> {
        if self.ready_goals.contains_key(goal_key) {
            return Ok(());
        }
        let ready_goal_count = u32::try_from(self.ready_goals.len())
            .map_err(|_| Error::Store("ready goal count exceeds u32".to_string()))?;
        if ready_goal_count >= MAX_GOALS {
            return Err(Error::Store(format!("ready goal limit exceeded ({MAX_GOALS})")));
        }
        let goal = self.registry.get(goal_key).ok_or_else(|| {
            Error::Store(format!("ready goal identity is unknown: blake3:{}", redacted_goal_identity(goal_key)))
        })?;
        if goal.state != GoalState::Ready {
            return Err(Error::Store(format!(
                "cannot enqueue goal identity blake3:{} in state {:?}",
                redacted_goal_identity(goal_key),
                goal.state
            )));
        }
        let (operator_policy_class, preference) = self.goal_preferences.get(goal_key).copied().unwrap_or_default();
        let mut ready = ReadyGoalFacts::ordinary(goal_key.to_string(), self.scheduling_epoch);
        ready.operator_policy_class = operator_policy_class;
        ready.preference = preference;
        self.ready_goals.insert(goal_key.to_string(), ready);
        debug_assert!(self.ready_goals.contains_key(goal_key));
        debug_assert!(u32::try_from(self.ready_goals.len()).is_ok_and(|count| count <= MAX_GOALS));
        Ok(())
    }

    fn known_graph_facts(&self) -> Result<KnownGraphFacts, Error> {
        let node_count = u32::try_from(self.registry.iter().count())
            .map_err(|_| Error::Store("known graph node count exceeds u32".to_string()))?;
        if node_count > MAX_GOALS {
            return Err(Error::Store(format!("known graph node limit exceeded ({MAX_GOALS})")));
        }
        let mut edge_count = 0_u32;
        let mut nodes: BTreeMap<String, (Vec<String>, BTreeSet<String>, bool)> = self
            .registry
            .iter()
            .map(|(goal_key, goal)| {
                let goal_edge_count = u32::try_from(goal.waitees.len())
                    .map_err(|_| Error::Store("goal dependency count exceeds u32".to_string()))?;
                edge_count = edge_count
                    .checked_add(goal_edge_count)
                    .ok_or_else(|| Error::Store("known graph edge count overflow".to_string()))?;
                if edge_count > MAX_KNOWN_GRAPH_EDGES {
                    return Err(Error::Store(format!("known graph edge limit exceeded ({MAX_KNOWN_GRAPH_EDGES})")));
                }
                let mut waitees = goal.waitees.clone();
                waitees.sort();
                Ok((goal_key.to_string(), (waitees, BTreeSet::new(), goal.is_root)))
            })
            .collect::<Result<_, Error>>()?;
        let dependency_edges: Vec<(String, String)> = nodes
            .iter()
            .flat_map(|(goal_key, (waitees, _, _))| {
                waitees.iter().map(|waitee| (goal_key.clone(), waitee.clone())).collect::<Vec<_>>()
            })
            .collect();
        for (waiter, waitee) in dependency_edges {
            if let Some((_, waiters, _)) = nodes.get_mut(&waitee) {
                waiters.insert(waiter);
            }
        }
        let goals: Vec<KnownGoalFacts> = nodes
            .into_iter()
            .map(|(goal_key, (waitees, waiters, requested_root))| KnownGoalFacts {
                goal_key,
                waitees,
                waiters: waiters.into_iter().collect(),
                requested_root,
            })
            .collect();
        debug_assert_eq!(self.registry.iter().count(), goals.len());
        debug_assert!(u32::try_from(goals.len()).is_ok_and(|count| count <= MAX_GOALS));
        debug_assert!(edge_count <= MAX_KNOWN_GRAPH_EDGES);
        Ok(KnownGraphFacts { goals })
    }

    fn refresh_pressure_cache(&mut self) -> Result<(HistoryBasis, Option<String>), Error> {
        let graph = self.known_graph_facts()?;
        let update = recompute_affected_pressure(
            &graph,
            &self.pressure_cache,
            &self.pressure_dirty_goals,
            &self.scheduling_policy,
            &self.scheduling_history,
        )
        .map_err(|error| Error::Store(format!("priority pressure: {error}")))?;
        self.pressure_cache = update.pressures;
        self.pressure_dirty_goals.clear();
        debug_assert_eq!(self.pressure_cache.len(), self.registry.iter().count());
        debug_assert!(self.pressure_dirty_goals.is_empty());
        Ok((update.history_basis, update.history_snapshot_digest_blake3))
    }

    fn select_next_ready_goal(&mut self) -> Result<Option<String>, Error> {
        if self.ready_goals.is_empty() {
            return Ok(None);
        }
        let next_epoch = advance_scheduling_epoch(self.scheduling_epoch)
            .map_err(|error| Error::Store(format!("priority epoch: {error}")))?;
        let (history_basis, history_digest) = self.refresh_pressure_cache()?;
        let ready_facts: Vec<ReadyGoalFacts> = self.ready_goals.values().cloned().collect();
        let ranked = rank_ready_goals(&self.scheduling_policy, next_epoch, &ready_facts, &self.pressure_cache)
            .map_err(|error| Error::Store(format!("priority ranking: {error}")))?;
        let evidence =
            priority_decision_evidence(&self.scheduling_policy, next_epoch, &ranked, history_basis, history_digest)
                .map_err(|error| Error::Store(format!("priority evidence: {error}")))?;
        let priority_decision_count = u32::try_from(self.priority_decisions.len())
            .map_err(|_| Error::Store("priority decision count exceeds u32".to_string()))?;
        if priority_decision_count >= MAX_PRIORITY_DECISIONS {
            return Err(Error::Store(format!("priority decision limit exceeded ({MAX_PRIORITY_DECISIONS})")));
        }
        let selected = ranked
            .first()
            .map(|candidate| candidate.goal_key.clone())
            .ok_or_else(|| Error::Store("ranked ready set was unexpectedly empty".to_string()))?;
        self.ready_goals.remove(&selected);
        self.priority_decisions.push(evidence);
        self.scheduling_epoch = next_epoch;
        debug_assert!(!self.ready_goals.contains_key(&selected));
        debug_assert_eq!(self.priority_decisions.last().map(|row| row.scheduling_epoch), Some(next_epoch));
        debug_assert!(self.is_watch_active || self.priority_decisions.len() as u32 == next_epoch);
        Ok(Some(selected))
    }

    /// Lazily create a goal for a derivation. If the goal already
    /// exists, this is a no-op. Inspects the derivation's
    /// `input_derivations` to discover deps, creating sub-goals
    /// and wiring waiters.
    ///
    /// `is_root`: whether this was explicitly requested by the user.
    ///
    /// Two-pass BFS: first creates all goals (so deps exist before
    /// wiring), then wires waiter edges and inspects states.
    /// Uses an explicit queue instead of recursion.
    pub fn want(
        &mut self,
        drv_path: &StorePath<String>,
        known_paths: &DerivationRegistry,
        is_root: bool,
    ) -> Result<(), Error> {
        self.want_outputs(drv_path, known_paths, is_root, None)
    }

    /// Lazily create a goal for a derivation with explicit output demand.
    ///
    /// `outputs`: `None` demands all declared outputs; `Some(set)` demands
    /// only the named outputs (rejecting empty sets or unknown output names).
    /// Unions new demand into existing goals and reopens `Done` goals whose
    /// satisfied outputs do not cover the widened demand.
    pub fn want_outputs(
        &mut self,
        drv_path: &StorePath<String>,
        known_paths: &DerivationRegistry,
        is_root: bool,
        outputs: Option<BTreeSet<String>>,
    ) -> Result<(), Error> {
        // Pass 1: BFS to create/reopen goals and coalesce demands.
        let created = self.create_goals_bfs(drv_path, known_paths, is_root, outputs)?;
        if let Some(trace) = self.causal_trace.as_mut() {
            if is_root {
                trace.root_required(&drv_path.to_absolute_path());
            }
            for (key, dependencies) in &created {
                for dependency in dependencies {
                    trace.dependency_required(key, &dependency.to_absolute_path());
                }
            }
        }

        // Pass 2: Wire deps and inspect, in creation/reopen order.
        for (key, dep_drv_paths) in &created {
            self.resolve_binding_states(key, known_paths)?;
            self.wire_deps_and_inspect(key, dep_drv_paths)?;
        }

        Ok(())
    }

    fn resolve_initial_demand(
        &self,
        drv_path: &StorePath<String>,
        known_paths: &DerivationRegistry,
        outputs: Option<BTreeSet<String>>,
    ) -> Result<BTreeSet<String>, Error> {
        let key = drv_path.to_absolute_path();
        let drv_abs = drv_path.to_absolute_path_with_prefix(known_paths.store_dir());
        if let Some(entry) = known_paths.get_by_drv_path(&drv_abs) {
            return validate_output_selection(drv_path.name(), &entry.derivation, outputs.as_ref());
        }
        if let Some(goal) = self.registry.get(&key) {
            if let Some(derivation) = goal.derivation.as_deref() {
                return validate_output_selection(drv_path.name(), derivation, outputs.as_ref());
            }
            if let Some(selected) = outputs {
                if selected.is_empty() {
                    return Err(Error::InvalidOutputSelection {
                        drv_name: drv_path.name().to_string(),
                        output: "<empty>".to_string(),
                        available: String::new(),
                    });
                }
                return Ok(selected);
            }
            return Ok(BTreeSet::new());
        }
        Err(Error::DerivationNotFound { path: drv_path.clone() })
    }

    fn validate_and_enqueue_deps(
        &self,
        derivation: &Derivation,
        known_paths: &DerivationRegistry,
        bfs: &mut CreateGoalsBfsState,
    ) -> Result<(), Error> {
        assert!(!derivation.outputs.is_empty(), "derivation must declare at least one output");
        for (dep_sp, dep_outputs) in &derivation.input_derivations {
            let dep_key = dep_sp.to_absolute_path();
            let dep_abs = dep_sp.to_absolute_path_with_prefix(known_paths.store_dir());
            if let Some(goal) = self.registry.get(&dep_key) {
                if let Some(dep_drv) = goal.derivation.as_deref() {
                    let _ = validate_output_selection(dep_sp.name(), dep_drv, Some(dep_outputs))?;
                }
            } else if let Some(entry) = known_paths.get_by_drv_path(&dep_abs) {
                let _ = validate_output_selection(dep_sp.name(), &entry.derivation, Some(dep_outputs))?;
            } else {
                return Err(Error::DerivationNotFound { path: dep_sp.clone() });
            }

            let is_missing_from_registry = !self.registry.contains(&dep_key);
            let needs_more_demand =
                self.goal_demands.get(&dep_key).is_none_or(|existing| !dep_outputs.is_subset(existing));
            let is_done_missing_output = self.registry.get(&dep_key).is_some_and(|goal| {
                goal.state == GoalState::Done
                    && self.satisfied_outputs.get(&dep_key).is_none_or(|satisfied| !dep_outputs.is_subset(satisfied))
            });
            let is_unexpanded_non_root_pending = self.registry.get(&dep_key).is_some_and(|goal| {
                !goal.is_root && goal.state == GoalState::Pending && !bfs.to_inspect_keys.contains(&dep_key)
            });
            let should_enqueue = is_missing_from_registry
                || needs_more_demand
                || is_done_missing_output
                || is_unexpanded_non_root_pending;
            if should_enqueue {
                let is_new_in_queue = !bfs.queued_demands.contains_key(&dep_key);
                bfs.queued_demands.entry(dep_key).or_default().extend(dep_outputs.iter().cloned());
                if is_new_in_queue {
                    bfs.queue.push_back(dep_sp.clone());
                }
            }
        }
        debug_assert!(bfs.queued_demands.len() >= bfs.queue.len());
        Ok(())
    }

    /// BFS pass: create or reopen Goal structs and propagate demanded outputs.
    /// Returns `(key, dep_paths)` for each goal requiring Pass 2 inspection.
    fn create_goals_bfs(
        &mut self,
        drv_path: &StorePath<String>,
        known_paths: &DerivationRegistry,
        is_root: bool,
        outputs: Option<BTreeSet<String>>,
    ) -> Result<Vec<CreatedGoal>, Error> {
        let initial_demand = self.resolve_initial_demand(drv_path, known_paths, outputs)?;
        let initial_key = drv_path.to_absolute_path();

        let mut bfs = CreateGoalsBfsState {
            queue: VecDeque::new(),
            queued_roots: BTreeSet::new(),
            queued_demands: HashMap::new(),
            to_inspect: Vec::with_capacity(64),
            to_inspect_keys: BTreeSet::new(),
        };
        if is_root {
            bfs.queued_roots.insert(initial_key.clone());
        }
        bfs.queued_demands.insert(initial_key, initial_demand);
        bfs.queue.push_back(drv_path.clone());

        self.run_create_goals_bfs_loop(&mut bfs, known_paths)?;
        Ok(bfs.to_inspect)
    }

    fn run_create_goals_bfs_loop(
        &mut self,
        bfs: &mut CreateGoalsBfsState,
        known_paths: &DerivationRegistry,
    ) -> Result<(), Error> {
        // Tiger Style: fixed iteration limit (allows diamond demand widening).
        let goal_count_max: u32 = MAX_GOALS.saturating_mul(4);
        let mut iterations: u32 = 0;

        while let Some(sp) = bfs.queue.pop_front() {
            iterations = iterations.saturating_add(1);
            if iterations > goal_count_max {
                return Err(Error::Store(format!("want() BFS exceeded iteration limit ({goal_count_max})")));
            }

            let key = sp.to_absolute_path();
            let is_root_goal = bfs.queued_roots.remove(&key);
            let req_outputs = bfs.queued_demands.remove(&key).unwrap_or_default();

            if self.registry.contains(&key) {
                self.handle_existing_goal_in_bfs(key, is_root_goal, req_outputs, bfs, known_paths)?;
            } else {
                self.create_new_goal_in_bfs(sp, is_root_goal, req_outputs, bfs, known_paths)?;
            }
        }

        debug_assert!(iterations <= goal_count_max);
        Ok(())
    }

    fn enqueue_deferred_preflight_root(&mut self, key: String) -> Result<(), Error> {
        assert!(!key.is_empty(), "deferred preflight root key must not be empty");
        let pending_count = u32::try_from(self.deferred_root_keys.len())
            .map_err(|_| Error::Store("deferred preflight root count overflow".to_string()))?;
        if pending_count >= MAX_GOALS {
            return Err(Error::Store(format!("goal limit ({MAX_GOALS}) exceeded")));
        }
        if self.deferred_root_keys.insert(key.clone()) {
            self.pending_preflight_roots.push_back(key);
        }
        debug_assert!(u32::try_from(self.deferred_root_keys.len()).is_ok_and(|count| count <= MAX_GOALS));
        Ok(())
    }

    fn handle_existing_pending_goal(
        &mut self,
        key: String,
        is_upgraded_root: bool,
        bfs: &mut CreateGoalsBfsState,
        known_paths: &DerivationRegistry,
    ) -> Result<(), Error> {
        assert!(!key.is_empty(), "existing pending goal key must not be empty");
        let (is_root, drv_path, derivation) = {
            let goal = self
                .registry
                .get(&key)
                .ok_or_else(|| Error::Store(format!("pending goal disappeared during BFS: {key}")))?;
            debug_assert_eq!(goal.state, GoalState::Pending);
            let Some(derivation) = goal.derivation.as_deref().cloned() else {
                return Ok(());
            };
            (goal.is_root, goal.drv_path.clone(), derivation)
        };
        let is_upgraded_satisfied = is_upgraded_root && self.satisfied_drvs.contains(&key);
        if is_upgraded_satisfied {
            let dep_drv_paths: Vec<StorePath<String>> = derivation.input_derivations.keys().cloned().collect();
            self.validate_and_enqueue_deps(&derivation, known_paths, bfs)?;
            if let Some(entry) = bfs.to_inspect.iter_mut().find(|(existing_key, _)| existing_key == &key) {
                entry.1 = dep_drv_paths;
            } else if bfs.to_inspect_keys.insert(key.clone()) {
                bfs.to_inspect.push((key, dep_drv_paths));
            }
            return Ok(());
        }
        if bfs.to_inspect_keys.contains(&key) {
            return Ok(());
        }
        if is_root {
            if self.deferred_root_keys.contains(&key) {
                return Ok(());
            }
            let is_eligible_preflight = !self.satisfied_drvs.contains(&key)
                && crate::orchestrate::is_preflight_eligible_root(&drv_path, known_paths);
            if is_eligible_preflight {
                return self.enqueue_deferred_preflight_root(key);
            }
        } else {
            self.deferred_root_keys.remove(&key);
        }
        let should_expand_deps = !self.satisfied_drvs.contains(&key);
        let dep_drv_paths = if should_expand_deps {
            self.validate_and_enqueue_deps(&derivation, known_paths, bfs)?;
            derivation.input_derivations.keys().cloned().collect()
        } else {
            Vec::new()
        };
        if bfs.to_inspect_keys.insert(key.clone()) {
            bfs.to_inspect.push((key, dep_drv_paths));
        }
        Ok(())
    }

    fn handle_existing_goal_in_bfs(
        &mut self,
        key: String,
        is_root_goal: bool,
        req_outputs: BTreeSet<String>,
        bfs: &mut CreateGoalsBfsState,
        known_paths: &DerivationRegistry,
    ) -> Result<(), Error> {
        assert!(!key.is_empty(), "existing goal key must not be empty");
        let (reopen_deps, is_pending_goal, is_upgraded_root) = {
            let goal = self
                .registry
                .get_mut(&key)
                .ok_or_else(|| Error::Store(format!("goal disappeared during BFS: {key}")))?;
            let is_upgraded_root = is_root_goal && !goal.is_root;
            if is_upgraded_root {
                goal.is_root = true;
                self.pressure_dirty_goals.insert(key.clone());
            }
            let demands = self.goal_demands.entry(key.clone()).or_default();
            demands.extend(req_outputs);

            let mut reopen_deps: Option<Derivation> = None;
            let mut is_pending_goal = false;
            match goal.state {
                GoalState::Done => {
                    let is_already_satisfied =
                        self.satisfied_outputs.get(&key).is_some_and(|satisfied| demands.is_subset(satisfied));
                    if is_already_satisfied {
                        if is_upgraded_root {
                            self.late_roots.insert(key.clone());
                        }
                    } else {
                        goal.reopen_for_demand()?;
                        reopen_deps = goal.derivation.as_deref().cloned();
                        self.satisfied_outputs.remove(&key);
                        self.late_roots.remove(&key);
                        self.satisfied_drvs.remove(&key);
                        self.pressure_dirty_goals.insert(key.clone());
                    }
                }
                GoalState::Failed => {
                    if is_upgraded_root {
                        self.late_roots.insert(key.clone());
                    }
                }
                GoalState::Pending => {
                    is_pending_goal = true;
                }
                GoalState::AwaitingDerivation | GoalState::Waiting { .. } | GoalState::Ready | GoalState::Building => {}
            }
            (reopen_deps, is_pending_goal, is_upgraded_root)
        };
        if let Some(derivation) = reopen_deps {
            let dep_drv_paths: Vec<StorePath<String>> = derivation.input_derivations.keys().cloned().collect();
            self.validate_and_enqueue_deps(&derivation, known_paths, bfs)?;
            if bfs.to_inspect_keys.insert(key.clone()) {
                bfs.to_inspect.push((key, dep_drv_paths));
            }
        } else if is_pending_goal {
            self.handle_existing_pending_goal(key, is_upgraded_root, bfs, known_paths)?;
        }
        debug_assert_eq!(bfs.to_inspect_keys.len(), bfs.to_inspect.len());
        Ok(())
    }

    fn create_new_goal_in_bfs(
        &mut self,
        sp: StorePath<String>,
        is_root_goal: bool,
        req_outputs: BTreeSet<String>,
        bfs: &mut CreateGoalsBfsState,
        known_paths: &DerivationRegistry,
    ) -> Result<(), Error> {
        let key = sp.to_absolute_path();
        assert!(!key.is_empty(), "new goal key must not be empty");
        let drv_abs = sp.to_absolute_path_with_prefix(known_paths.store_dir());
        let entry = known_paths
            .get_by_drv_path(&drv_abs)
            .ok_or_else(|| Error::DerivationNotFound { path: sp.clone() })?;
        let derivation = entry.derivation.clone();
        let validated_req = if req_outputs.is_empty() {
            validate_output_selection(sp.name(), &derivation, None)?
        } else {
            validate_output_selection(sp.name(), &derivation, Some(&req_outputs))?
        };
        let dep_drv_paths: Vec<StorePath<String>> = derivation.input_derivations.keys().cloned().collect();
        self.record_new_goal_plan_bindings(&key, &derivation, known_paths)?;

        let goal = if is_root_goal {
            Goal::new_root(sp.clone(), derivation.clone())
        } else {
            Goal::new(sp.clone(), derivation.clone())
        };
        self.registry.insert(key.clone(), goal)?;
        self.pressure_dirty_goals.insert(key.clone());
        self.goal_demands.insert(key.clone(), validated_req);

        let is_deferred_preflight_root = is_root_goal
            && !self.satisfied_drvs.contains(&key)
            && crate::orchestrate::is_preflight_eligible_root(&sp, known_paths);
        if is_deferred_preflight_root {
            return self.enqueue_deferred_preflight_root(key);
        }

        // A complete derivation is realized as-is; expanding its build-only
        // inputs would schedule work no realized path needs.
        let should_expand_deps = is_root_goal || !self.satisfied_drvs.contains(&key);
        if should_expand_deps {
            self.validate_and_enqueue_deps(&derivation, known_paths, bfs)?;
        }

        if bfs.to_inspect_keys.insert(key.clone()) {
            bfs.to_inspect.push((key, if should_expand_deps { dep_drv_paths } else { Vec::new() }));
        }
        debug_assert_eq!(bfs.to_inspect_keys.len(), bfs.to_inspect.len());
        Ok(())
    }

    fn record_new_goal_plan_bindings(
        &mut self,
        key: &str,
        derivation: &Derivation,
        known_paths: &DerivationRegistry,
    ) -> Result<(), Error> {
        let Some(raw_bindings) = derivation.environment.get(PLAN_OUTPUT_BINDINGS_ENV_KEY) else {
            return Ok(());
        };
        let records = decode_binding_records(raw_bindings.as_ref(), known_paths.store_dir())
            .map_err(|kind| Error::Store(format!("{}: invalid static input in {key}", kind.as_str())))?;
        if records.is_empty() {
            return Err(Error::Store(format!("plan-output-invalid: empty binding list in {key}")));
        }
        let bindings = records
            .into_iter()
            .map(|record| {
                let has_declared_edge = derivation
                    .input_derivations
                    .get(&record.producer_drv_path)
                    .is_some_and(|outputs| outputs.contains(record.plan_output.as_str()));
                let producer_abs = record.producer_drv_path.to_absolute_path_with_prefix(known_paths.store_dir());
                let has_declared_plan = known_paths.get_by_drv_path(&producer_abs).is_some_and(|producer| {
                    producer.dynamic_plan_outputs.iter().any(|output| output == record.plan_output.as_str())
                });
                PlanOutputBindingState {
                    record,
                    root: None,
                    plan_digest: None,
                    realized_path: None,
                    failure: (!has_declared_edge || !has_declared_plan)
                        .then_some(PlanOutputBindingFailureKind::Undeclared),
                }
            })
            .collect();
        self.plan_output_bindings.insert(key.to_string(), bindings);
        Ok(())
    }

    fn expand_deferred_root_deps(
        &mut self,
        drv_key: &str,
        known_paths: &DerivationRegistry,
        failed: &mut Vec<FailedGoal>,
    ) -> Result<(), Error> {
        assert!(!self.deferred_root_keys.contains(drv_key), "deferred root key must be popped before expansion");
        let derivation = {
            let goal = self
                .registry
                .get(drv_key)
                .ok_or_else(|| Error::Store(format!("deferred root vanished before expansion: {drv_key}")))?;
            assert_eq!(goal.state, GoalState::Pending, "deferred root must be Pending before expansion");
            goal.derivation
                .as_ref()
                .ok_or_else(|| Error::Store(format!("deferred root {drv_key} has no derivation")))?
                .clone()
        };
        let dep_drv_paths: Vec<StorePath<String>> = derivation.input_derivations.keys().cloned().collect();
        let mut bfs = CreateGoalsBfsState {
            queue: VecDeque::new(),
            queued_roots: BTreeSet::new(),
            queued_demands: HashMap::new(),
            to_inspect: Vec::with_capacity(dep_drv_paths.len()),
            to_inspect_keys: BTreeSet::new(),
        };
        self.validate_and_enqueue_deps(&derivation, known_paths, &mut bfs)?;
        self.run_create_goals_bfs_loop(&mut bfs, known_paths)?;

        if let Some(trace) = self.causal_trace.as_mut() {
            for dep in &dep_drv_paths {
                trace.dependency_required(drv_key, &dep.to_absolute_path());
            }
            for (key, dependencies) in &bfs.to_inspect {
                for dep in dependencies {
                    trace.dependency_required(key, &dep.to_absolute_path());
                }
            }
        }

        self.resolve_binding_states(drv_key, known_paths)?;
        self.wire_deps_and_inspect(drv_key, &dep_drv_paths)?;
        for (key, deps) in &bfs.to_inspect {
            self.resolve_binding_states(key, known_paths)?;
            self.wire_deps_and_inspect(key, deps)?;
        }
        self.propagate_existing_dep_failures(drv_key, &bfs.to_inspect, failed)?;
        Ok(())
    }

    fn propagate_existing_dep_failures(
        &mut self,
        root_key: &str,
        created: &[CreatedGoal],
        failed: &mut Vec<FailedGoal>,
    ) -> Result<(), Error> {
        let keys_to_check: Vec<String> = created
            .iter()
            .rev()
            .map(|(key, _)| key.clone())
            .chain(std::iter::once(root_key.to_string()))
            .collect();
        for key in keys_to_check {
            let failed_dep_key = {
                let Some(goal) = self.registry.get(&key) else {
                    continue;
                };
                if !matches!(goal.state, GoalState::Waiting { .. }) {
                    continue;
                }
                goal.waitees
                    .iter()
                    .find(|dep_key| self.registry.get(dep_key).is_some_and(|dep| dep.state == GoalState::Failed))
                    .cloned()
            };
            if let Some(dep_key) = failed_dep_key {
                self.propagate_single_failed_dep(
                    FailedDepEdge {
                        waiter_key: &key,
                        dep_key: &dep_key,
                    },
                    failed,
                )?;
            }
        }
        Ok(())
    }

    fn propagate_single_failed_dep(
        &mut self,
        edge: FailedDepEdge<'_>,
        failed: &mut Vec<FailedGoal>,
    ) -> Result<(), Error> {
        let dep_name = self
            .registry
            .get(edge.dep_key)
            .map_or_else(String::new, |dep_goal| dep_goal.drv_path.name().to_string());
        let failure = self
            .dependency_failures
            .get(edge.dep_key)
            .or_else(|| failed.iter().find(|row| row.drv_key == edge.dep_key))
            .cloned();
        match failure {
            Some(dep_failure) => {
                let failure_facts = BuildFailureFacts {
                    phase: dep_failure.phase,
                    error_class: dep_failure.error_class,
                    fod_mismatch: dep_failure.fod_mismatch.clone(),
                };
                let build_log =
                    self.dependency_failure_logs.get(&dep_failure.origin_drv_key).cloned().or(dep_failure.build_log);
                self.propagate_failure(
                    edge.waiter_key,
                    &dep_failure.origin_drv_key,
                    edge.dep_key,
                    &dep_name,
                    &dep_failure.origin_error,
                    &failure_facts,
                    build_log.as_deref(),
                    failed,
                )
            }
            None => self.propagate_failure(
                edge.waiter_key,
                edge.dep_key,
                edge.dep_key,
                &dep_name,
                "dependency build failed",
                &BuildFailureFacts::builder(),
                None,
                failed,
            ),
        }
    }

    fn resolve_binding_plan_roots(&mut self, key: &str) {
        let Some(bindings) = self.plan_output_bindings.get_mut(key) else {
            return;
        };
        for binding in bindings {
            if binding.failure.is_some() || binding.realized_path.is_some() || binding.root.is_some() {
                continue;
            }
            let producer_key = binding.record.producer_drv_path.to_absolute_path();
            match self
                .native_plan_binding_facts
                .get(&(producer_key.clone(), binding.record.plan_output.as_str().to_owned()))
            {
                Some(NativePlanBindingFact::Accepted(accepted)) => {
                    binding.plan_digest = Some(accepted.plan.digest().to_owned());
                    match bind_accepted_plan_root(&binding.record, &accepted.plan, &accepted.registered_units) {
                        Ok(root) => binding.root = Some(root),
                        Err(failure) => binding.failure = Some(failure),
                    }
                }
                Some(NativePlanBindingFact::Rejected) => {
                    binding.failure = Some(PlanOutputBindingFailureKind::PlanRejected);
                }
                None if self.registry.get(&producer_key).is_some_and(|goal| goal.state == GoalState::Failed) => {
                    binding.failure = Some(PlanOutputBindingFailureKind::ProducerFailed);
                }
                None => {}
            }
        }
    }

    fn widen_binding_root_demands(&mut self, key: &str, known_paths: &DerivationRegistry) -> Result<(), Error> {
        let Some(bindings) = self.plan_output_bindings.get(key) else {
            return Ok(());
        };
        let mut pending_roots: Vec<(StorePath<String>, String)> = Vec::with_capacity(bindings.len());
        for binding in bindings {
            if binding.failure.is_some() || binding.realized_path.is_some() {
                continue;
            }
            let Some(root) = &binding.root else {
                continue;
            };
            let root_key = root.drv_path.to_absolute_path();
            if root_key != key && self.registry.contains(&root_key) {
                pending_roots.push((root.drv_path.clone(), root.output.as_str().to_owned()));
            }
        }
        for (root_drv_path, output_name) in pending_roots {
            let created =
                self.create_goals_bfs(&root_drv_path, known_paths, false, Some(BTreeSet::from([output_name])))?;
            for (reopened_key, dep_drv_paths) in &created {
                self.wire_deps_and_inspect(reopened_key, dep_drv_paths)?;
            }
        }
        Ok(())
    }

    fn resolve_binding_realized_paths(&mut self, key: &str, known_paths: &DerivationRegistry) {
        let Some(bindings) = self.plan_output_bindings.get_mut(key) else {
            return;
        };
        for binding in bindings {
            if binding.failure.is_some() || binding.realized_path.is_some() {
                continue;
            }
            if let Some(root) = &binding.root {
                let root_key = root.drv_path.to_absolute_path();
                if root_key == key {
                    binding.failure = Some(PlanOutputBindingFailureKind::RootFailed);
                    continue;
                }
                match self.registry.get(&root_key).map(|goal| &goal.state) {
                    Some(GoalState::Done) => {
                        binding.realized_path = known_paths.get_output_path(
                            &root.drv_path.to_absolute_path_with_prefix(known_paths.store_dir()),
                            root.output.as_str(),
                        );
                        if binding.realized_path.is_none() {
                            binding.failure = Some(PlanOutputBindingFailureKind::RootFailed);
                        }
                    }
                    Some(GoalState::Failed) | None => binding.failure = Some(PlanOutputBindingFailureKind::RootFailed),
                    _ => {}
                }
            }
        }
    }

    fn resolve_binding_states(&mut self, key: &str, known_paths: &DerivationRegistry) -> Result<(), Error> {
        self.resolve_binding_plan_roots(key);
        self.widen_binding_root_demands(key, known_paths)?;
        self.resolve_binding_realized_paths(key, known_paths);
        Ok(())
    }

    fn binding_failure(&self, key: &str) -> Option<PlanOutputBindingFailureKind> {
        self.plan_output_bindings.get(key)?.iter().find_map(|binding| binding.failure)
    }

    fn binding_root_keys(&self, key: &str) -> Vec<String> {
        self.plan_output_bindings
            .get(key)
            .into_iter()
            .flat_map(|bindings| bindings.iter())
            .filter(|binding| binding.failure.is_none() && binding.realized_path.is_none())
            .filter_map(|binding| binding.root.as_ref().map(|root| root.drv_path.to_absolute_path()))
            .collect()
    }

    fn attach_binding_roots(&mut self, key: &str) -> Result<(), Error> {
        for root_key in self.binding_root_keys(key) {
            let Some(root_goal) = self.registry.get(&root_key) else {
                return Err(Error::Store(format!("registered plan root goal missing: {root_key}")));
            };
            if root_goal.state == GoalState::Done
                || self.registry.get(key).is_some_and(|goal| goal.waitees.contains(&root_key))
            {
                continue;
            }
            let goal =
                self.registry.get_mut(key).ok_or_else(|| Error::Store(format!("binding consumer missing: {key}")))?;
            debug_assert!(
                matches!(goal.state, GoalState::Waiting { .. } | GoalState::Failed),
                "binding consumer {key} must be Waiting or Failed before attaching root {root_key}"
            );
            if let GoalState::Waiting { remaining_deps } = &mut goal.state {
                *remaining_deps = remaining_deps
                    .checked_add(1)
                    .ok_or_else(|| Error::Store("binding dependency count overflow".to_owned()))?;
                goal.waitees.push(root_key.clone());
                self.registry
                    .get_mut(&root_key)
                    .ok_or_else(|| Error::Store(format!("registered plan root goal missing: {root_key}")))?
                    .waiters
                    .push(key.to_owned());
                self.pressure_dirty_goals.insert(key.to_owned());
                if let Some(trace) = self.causal_trace.as_mut() {
                    trace.dependency_required(key, &root_key);
                }
                self.pressure_dirty_goals.insert(root_key);
            }
        }
        Ok(())
    }

    fn binding_reports(&self) -> Vec<NativePlanOutputBindingReport> {
        self.plan_output_bindings
            .iter()
            .flat_map(|(key, bindings)| bindings.iter().map(move |binding| binding.report(key)))
            .collect()
    }

    fn bound_binding_claim(&self, key: &str, store_dir: &str) -> Result<Option<String>, Error> {
        let Some(bindings) = self.plan_output_bindings.get(key) else {
            return Ok(None);
        };
        let mut facts = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let plan_digest = binding.plan_digest.as_deref().ok_or_else(|| {
                Error::Store(format!("plan output {} has no accepted plan digest at dispatch", binding.record.name))
            })?;
            let root = binding.root.as_ref().ok_or_else(|| {
                Error::Store(format!("plan output {} has no bound root at dispatch", binding.record.name))
            })?;
            let output = binding.realized_path.as_ref().ok_or_else(|| {
                Error::Store(format!("plan output {} has no realized root output at dispatch", binding.record.name))
            })?;
            if binding.failure.is_some() {
                return Err(Error::Store(format!(
                    "failed plan output {} cannot publish provenance",
                    binding.record.name
                )));
            }
            facts.push(BoundPlanOutputProvenance {
                name: &binding.record.name,
                producer_drv_path: binding.record.producer_drv_path.to_absolute_path_with_prefix(store_dir),
                plan_output: binding.record.plan_output.as_str(),
                plan_digest,
                root: binding.record.root.as_str(),
                unit_output: binding.record.unit_output.as_str(),
                root_drv_path: root.drv_path.to_absolute_path_with_prefix(store_dir),
                output_path: output.to_absolute_path_with_prefix(store_dir),
            });
        }
        facts.sort_unstable_by(|left, right| left.name.cmp(right.name));
        let claim = serde_json::to_string(&facts)
            .map_err(|error| Error::Store(format!("serializing observed plan output provenance: {error}")))?;
        Ok(Some(claim))
    }

    fn final_binding_reports(
        &mut self,
        known_paths: &DerivationRegistry,
    ) -> Result<Vec<NativePlanOutputBindingReport>, Error> {
        if self.plan_output_bindings.is_empty() {
            return Ok(Vec::new());
        }
        let consumers: Vec<String> = self.plan_output_bindings.keys().cloned().collect();
        for consumer in consumers {
            self.resolve_binding_states(&consumer, known_paths)?;
        }
        Ok(self.binding_reports())
    }
    /// Wire waiter edges for a goal's deps and inspect (Pending →
    /// Waiting/Ready). All deps must already exist in the registry.
    fn wire_deps_and_inspect(&mut self, key: &str, dep_drv_paths: &[StorePath<String>]) -> Result<(), Error> {
        // A streaming consumer may arrive after its producer (and even its root)
        // has completed. Retained plan facts make that ordering indistinguishable.
        // The old static edge stays part of the derivation identity.
        // Resolution is repeated at dispatch to cover roots completed meanwhile.
        let mut unbuilt_dep_keys: Vec<String> = dep_drv_paths
            .iter()
            .map(|sp| sp.to_absolute_path())
            .filter(|dep_key| {
                self.registry.get(dep_key).is_some_and(|goal| {
                    goal.state != GoalState::Done
                        && (goal.state != GoalState::Failed || self.binding_failure(key).is_none())
                })
            })
            .collect();
        if self.plan_output_bindings.contains_key(key) {
            for root_key in self.binding_root_keys(key) {
                if !unbuilt_dep_keys.contains(&root_key)
                    && self.registry.get(&root_key).is_some_and(|goal| goal.state != GoalState::Done)
                {
                    unbuilt_dep_keys.push(root_key);
                }
            }
        }

        for dep_key in &unbuilt_dep_keys {
            if let Some(dep_goal) = self.registry.get_mut(dep_key) {
                dep_goal.waiters.push(key.to_string());
            }
            self.pressure_dirty_goals.insert(dep_key.clone());
        }
        self.pressure_dirty_goals.insert(key.to_string());

        let goal = self
            .registry
            .get_mut(key)
            .ok_or_else(|| Error::Store(format!("worker: goal not found in registry: {key}")))?;
        let state = goal.inspect(unbuilt_dep_keys)?;

        let is_ready_after_inspection = *state == GoalState::Ready;
        if is_ready_after_inspection {
            self.enqueue_ready_goal(key)?;
        }

        debug_assert_eq!(is_ready_after_inspection, self.ready_goals.contains_key(key));
        Ok(())
    }

    /// Run the build loop until all root goals are terminal.
    ///
    /// Dispatches Ready goals through the Builder, spawns sandbox
    /// builds on a JoinSet, and processes completions. Cache hits
    /// and fetchers complete synchronously via `prepare_build`.
    pub async fn run<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<WorkerResult, Error>
    where
        BServ: BuildService + 'static,
    {
        let total_goals = self.registry.len();
        let root_count = self.registry.root_count();
        info!(goals = total_goals, roots = root_count, jobs = self.max_jobs, "worker starting");

        debug_assert!(root_count > 0, "no root goals to build");
        debug_assert!(total_goals <= MAX_GOALS, "goal count exceeds limit");

        let mut outcomes: Vec<BuildOutcome> = Vec::new();
        let mut all_outcomes: Vec<BuildOutcome> = Vec::new();
        let mut failed: Vec<FailedGoal> = Vec::new();
        let mut native_dynamic_plans: Vec<NativeDynamicPlanReport> = Vec::new();
        let mut state = WorkerLoopState {
            sem: Arc::new(Semaphore::new(
                usize::try_from(self.max_jobs).map_err(|e| Error::Store(format!("max_jobs overflow: {e}")))?,
            )),
            join_set: JoinSet::new(),
            pending_meta: HashMap::new(),
            outcomes: &mut outcomes,
            all_outcomes: &mut all_outcomes,
            failed: &mut failed,
            native_dynamic_plans: &mut native_dynamic_plans,
            completed_count: 0,
        };
        let iteration_count_max: u32 = MAX_GOALS.saturating_mul(4);
        let mut live_observer = None;

        for _ in 0..iteration_count_max {
            let dispatched = self.dispatch_ready(builder, known_paths, &mut state, &mut live_observer).await?;

            if self.registry.all_roots_terminal() {
                info!(
                    completed = state.completed_count,
                    succeeded = state.outcomes.len(),
                    failed = state.failed.len(),
                    "worker finished"
                );
                let priority_decisions = std::mem::take(&mut self.priority_decisions);
                let binding_rows = self.final_binding_reports(known_paths)?;
                outcomes.retain(|outcome| {
                    self.registry
                        .get(&outcome.drv_path.to_absolute_path())
                        .is_some_and(|goal| goal.state == GoalState::Done)
                });
                all_outcomes.retain(|outcome| {
                    self.registry
                        .get(&outcome.drv_path.to_absolute_path())
                        .is_some_and(|goal| goal.state == GoalState::Done)
                });
                return Ok(finish_worker_result(
                    outcomes,
                    all_outcomes,
                    failed,
                    native_dynamic_plans,
                    binding_rows,
                    priority_decisions,
                    self.waiter_notifications,
                ));
            }

            if state.join_set.is_empty() {
                if dispatched == 0 {
                    return Err(Error::Store("worker deadlock: no ready goals and no in-flight builds".into()));
                }
                continue;
            }

            let Some(join_result) = state.join_set.join_next().await else {
                continue;
            };
            self.process_join_result(join_result, builder, known_paths, &mut state).await?;
            state.completed_count = state.completed_count.saturating_add(1);
        }
        Err(Error::Store(format!("worker loop exceeded iteration limit ({iteration_count_max})")))
    }

    /// Run the build loop, receiving new roots from an eval channel.
    ///
    /// The eval thread converts derivations and sends `EvalMessage`s.
    /// The Worker calls `want()` for each arrival, interleaving new
    /// root discovery with build dispatch and completion. Builds
    /// start as soon as leaf derivations are ready — no waiting for
    /// all eval to finish.
    ///
    /// Terminates when: the channel is closed (eval done) AND all
    /// root goals are terminal.
    pub async fn run_streaming<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        rx: &mut mpsc::Receiver<EvalMessage>,
    ) -> Result<WorkerResult, Error>
    where
        BServ: BuildService + 'static,
    {
        self.run_streaming_observed(builder, known_paths, rx, None).await
    }

    /// Use the ordinary streaming scheduler, but request per-build cancellation
    /// and await every owned teardown before returning. Late results are discarded.
    pub async fn run_streaming_cancellable<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        rx: &mut mpsc::Receiver<EvalMessage>,
        live_observer: Option<&mut dyn FnMut(&GoalRegistry)>,
        cancellation: watch::Receiver<bool>,
    ) -> Result<WorkerResult, Error>
    where
        BServ: BuildService + 'static,
    {
        if self.build_cancellations.is_some() {
            return Err(Error::Store("cancellable worker is already running".to_string()));
        }
        self.build_cancellations = Some(HashMap::new());
        self.streaming_cancellation = Some(cancellation);
        let result = self.run_streaming_observed(builder, known_paths, rx, live_observer).await;
        self.streaming_cancellation = None;
        self.build_cancellations = None;
        result
    }

    fn streaming_cancelled(&self) -> bool {
        self.streaming_cancellation
            .as_ref()
            .is_some_and(|receiver| *receiver.borrow() || receiver.has_changed().is_err())
    }

    /// The observer sees the real goal registry after discovery, each
    /// dispatch, and completion. It must be best-effort and nonblocking;
    /// it has no authority to change Worker state or build results.
    pub async fn run_streaming_observed<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        rx: &mut mpsc::Receiver<EvalMessage>,
        mut live_observer: Option<&mut dyn FnMut(&GoalRegistry)>,
    ) -> Result<WorkerResult, Error>
    where
        BServ: BuildService + 'static,
    {
        let mut outcomes: Vec<BuildOutcome> = Vec::new();
        let mut all_outcomes: Vec<BuildOutcome> = Vec::new();
        let mut failed: Vec<FailedGoal> = Vec::new();
        let mut native_dynamic_plans: Vec<NativeDynamicPlanReport> = Vec::new();
        let mut state = WorkerLoopState {
            sem: Arc::new(Semaphore::new(
                usize::try_from(self.max_jobs).map_err(|e| Error::Store(format!("max_jobs overflow: {e}")))?,
            )),
            join_set: JoinSet::new(),
            pending_meta: HashMap::new(),
            outcomes: &mut outcomes,
            all_outcomes: &mut all_outcomes,
            failed: &mut failed,
            native_dynamic_plans: &mut native_dynamic_plans,
            completed_count: 0,
        };
        let mut is_eval_done = false;
        let iteration_count_max: u32 = MAX_GOALS.saturating_mul(4);

        info!(jobs = self.max_jobs, "worker streaming started");

        let result = async {
            for _ in 0..iteration_count_max {
                if self.streaming_cancelled() {
                    return Ok(());
                }
                if !is_eval_done {
                    self.drain_eval_messages(rx, known_paths, &mut is_eval_done)?;
                }
                if let Some(observer) = live_observer.as_mut() {
                    observer(&self.registry);
                }

                self.dispatch_ready(builder, known_paths, &mut state, &mut live_observer).await?;
                if self.streaming_cancelled() {
                    return Ok(());
                }
                if is_eval_done && self.registry.all_roots_terminal() {
                    return Ok(());
                }

                self.wait_for_event(&mut is_eval_done, rx, builder, known_paths, &mut state).await?;
                if let Some(observer) = live_observer.as_mut() {
                    observer(&self.registry);
                }
            }
            Err(Error::Store(format!("worker loop exceeded iteration limit ({iteration_count_max})")))
        }
        .await;

        let is_cancelled = self.streaming_cancelled();
        if self.streaming_cancellation.is_some() && (is_cancelled || result.is_err()) {
            rx.close();
            let mut stale: Vec<_> = state.pending_meta.keys().cloned().collect();
            stale.sort_unstable();
            self.watch_request_cancellation(&stale);
            let mut drain_error = None;
            while let Some(join) = state.join_set.join_next().await {
                if let Err(error) = self.watch_join(join, &stale, builder, known_paths, &mut state).await {
                    drain_error.get_or_insert(error);
                }
            }
            if let Some(error) = drain_error {
                return Err(error);
            }
            if !state.pending_meta.is_empty() {
                return Err(Error::Store("streaming teardown is not observed".to_string()));
            }
            if is_cancelled {
                self.pending_preflight_roots.clear();
                self.deferred_root_keys.clear();
                let goals: Vec<_> = self
                    .registry
                    .iter()
                    .filter(|(_, goal)| !matches!(goal.state, GoalState::Done | GoalState::Failed))
                    .map(|(key, _)| key.to_owned())
                    .collect();
                for key in goals {
                    match self.registry.get(&key).map(|goal| &goal.state) {
                        Some(GoalState::Waiting { .. } | GoalState::AwaitingDerivation) => {
                            let cancel_facts = BuildFailureFacts::builder();
                            self.propagate_failure(
                                &key,
                                &key,
                                &key,
                                "cancelled build",
                                "build cancelled after owned teardown",
                                &cancel_facts,
                                None,
                                state.failed,
                            )?;
                        }
                        Some(GoalState::Pending) => {
                            if let Some(goal) = self.registry.get_mut(&key) {
                                let _ = goal.inspect(Vec::new())?;
                            }
                            self.fail_goal(
                                &key,
                                "build cancelled after owned teardown",
                                BuildFailureFacts::builder(),
                                None,
                                state.failed,
                            )?;
                        }
                        Some(GoalState::Ready | GoalState::Building) => {
                            self.fail_goal(
                                &key,
                                "build cancelled after owned teardown",
                                BuildFailureFacts::builder(),
                                None,
                                state.failed,
                            )?;
                        }
                        Some(GoalState::Done | GoalState::Failed) | None => {}
                    }
                }
                if let Some(observer) = live_observer.as_mut() {
                    observer(&self.registry);
                }
            }
        }
        self.drain_live_cpu_diagnostics();
        result?;
        info!(
            completed = state.completed_count,
            succeeded = state.outcomes.len(),
            failed = state.failed.len(),
            roots = self.registry.root_count(),
            "worker streaming finished"
        );
        let priority_decisions = std::mem::take(&mut self.priority_decisions);
        let binding_rows = self.final_binding_reports(known_paths)?;
        outcomes.retain(|outcome| {
            self.registry
                .get(&outcome.drv_path.to_absolute_path())
                .is_some_and(|goal| goal.state == GoalState::Done)
        });
        all_outcomes.retain(|outcome| {
            self.registry
                .get(&outcome.drv_path.to_absolute_path())
                .is_some_and(|goal| goal.state == GoalState::Done)
        });
        Ok(finish_worker_result(
            outcomes,
            all_outcomes,
            failed,
            native_dynamic_plans,
            binding_rows,
            priority_decisions,
            self.waiter_notifications,
        ))
    }

    /// Wait for either a build completion or an eval message.
    /// Centralized select! to avoid duplicating handle_build_completion.
    async fn wait_for_event<BServ>(
        &mut self,
        is_eval_done: &mut bool,
        rx: &mut mpsc::Receiver<EvalMessage>,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let mut cancellation = self.streaming_cancellation.clone();
        let has_running_builds = !state.join_set.is_empty();
        if *is_eval_done && !has_running_builds {
            return Ok(());
        }
        enum Event {
            Build(Option<Result<BuildTaskOutput, tokio::task::JoinError>>),
            Evaluation(Option<EvalMessage>),
            Cancelled,
        }
        let event = if let Some(receiver) = cancellation.as_mut() {
            tokio::select! {
                biased;
                _ = async {
                    while !*receiver.borrow_and_update() {
                        if receiver.changed().await.is_err() {
                            break;
                        }
                    }
                } => Event::Cancelled,
                result = state.join_set.join_next(), if has_running_builds => Event::Build(result),
                message = rx.recv(), if !*is_eval_done => Event::Evaluation(message),
            }
        } else {
            // Preserve the existing default build's unbiased event policy.
            tokio::select! {
                result = state.join_set.join_next(), if has_running_builds => Event::Build(result),
                message = rx.recv(), if !*is_eval_done => Event::Evaluation(message),
            }
        };
        match event {
            Event::Build(Some(join)) => {
                if self.streaming_cancelled() {
                    let mut stale: Vec<_> = state.pending_meta.keys().cloned().collect();
                    stale.sort_unstable();
                    self.watch_join(join, &stale, builder, known_paths, state).await?;
                } else {
                    self.process_join_result(join, builder, known_paths, state).await?;
                    state.completed_count = state.completed_count.saturating_add(1);
                }
            }
            Event::Evaluation(Some(message)) => self.accept_eval_message(message, known_paths)?,
            Event::Evaluation(None) => *is_eval_done = true,
            Event::Build(None) | Event::Cancelled => {}
        }
        Ok(())
    }

    /// Drain buffered eval messages without blocking.
    /// Tiger Style: fixed limit prevents unbounded iteration.
    fn drain_eval_messages(
        &mut self,
        rx: &mut mpsc::Receiver<EvalMessage>,
        known_paths: &mut DerivationRegistry,
        is_eval_done: &mut bool,
    ) -> Result<(), Error> {
        let drain_count_max: u32 = 256;
        for _ in 0..drain_count_max {
            match rx.try_recv() {
                Ok(msg) => {
                    self.accept_eval_message(msg, known_paths)?;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    *is_eval_done = true;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Process a single eval message: insert new entries into the
    /// registry, then create a root goal.
    ///
    /// Entries arrive from the convert thread. Diamond deps that
    /// were already registered by an earlier message are silently
    /// skipped (DerivationRegistry.insert is idempotent by drv path).
    fn accept_eval_message(&mut self, msg: EvalMessage, known_paths: &mut DerivationRegistry) -> Result<(), Error> {
        debug!(
            label = %msg.label,
            drv = %msg.drv_path,
            new_entries = msg.new_entries.len(),
            "received derivation from eval",
        );

        if self.is_watch_active {
            // A rollback can replay full conversion entries. Replacing a live
            // registry entry would erase its resolved CA output and action
            // identity, so only reinsert entries pruned by an older generation.
            for (drv_path, hdm, derivation, content_addressed, dynamic_plan_outputs, _) in &msg.new_entries {
                let key = drv_path.to_absolute_path_with_prefix(known_paths.store_dir());
                if let Some(existing) = known_paths.get_by_drv_path(&key)
                    && (existing.hash_derivation_modulo != *hdm
                        || existing.derivation.as_ref() != derivation
                        || existing.content_addressed != *content_addressed
                        || existing.dynamic_plan_outputs != *dynamic_plan_outputs)
                {
                    return Err(Error::Store(format!("watch replay changed registered derivation: {key}")));
                }
            }
        }
        for (drv_path, hdm, derivation, content_addressed, dynamic_plan_outputs, provenance_claims) in msg.new_entries {
            if self.is_watch_active
                && known_paths
                    .get_by_drv_path(&drv_path.to_absolute_path_with_prefix(known_paths.store_dir()))
                    .is_some()
            {
                continue;
            }
            known_paths.insert_with_dynamic_plan_outputs(
                drv_path,
                hdm,
                derivation,
                content_addressed,
                dynamic_plan_outputs,
                provenance_claims,
            );
        }

        self.want(&msg.drv_path, known_paths, true)
    }

    /// Process a JoinSet result: unwrap the join, then handle success
    /// or failure. Build errors are caught and routed to
    /// instead of aborting the entire Worker.
    async fn process_join_result<BServ>(
        &mut self,
        join_result: Result<BuildTaskOutput, tokio::task::JoinError>,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        if let Ok((key, _)) = &join_result
            && let Some(senders) = self.build_cancellations.as_mut()
        {
            senders.remove(key);
        }
        self.drain_live_cpu_diagnostics();
        match join_result {
            Ok((drv_key, Ok(build_result))) => {
                self.retire_live_cpu_attempt(&drv_key, crate::live_cpu::LiveCpuRetirementReason::Completed);
                self.handle_build_completion(&drv_key, build_result, builder, known_paths, state).await
            }
            Ok((drv_key, Err(build_err))) => {
                self.retire_live_cpu_attempt(&drv_key, crate::live_cpu::LiveCpuRetirementReason::Failed);
                let prepared = state
                    .pending_meta
                    .remove(&drv_key)
                    .ok_or_else(|| Error::Store(format!("BUG: failed build has no pending metadata: {drv_key}")))?;
                let failure_facts = build_err.failure_facts();
                let mut err_msg = format!("{build_err}");
                if let Err(report_error) = builder.record_failed_finish_gates(&prepared, &err_msg) {
                    err_msg.push_str(&format!("; finish-gate report unavailable: {report_error}"));
                }
                tracing::warn!(drv = %drv_key, err = %err_msg, "sandbox build failed");
                self.fail_goal(&drv_key, &err_msg, failure_facts, None, state.failed)?;
                if let Some(trace) = self.causal_trace.as_mut() {
                    trace.cleaned_up(&drv_key);
                }
                Ok(())
            }
            Err(join_err) => {
                tracing::error!(err = %join_err, "build task panicked");
                Err(Error::Store(format!("task join: {join_err}")))
            }
        }
    }

    /// Handle a completed sandbox build: finish_build, detect dynamic
    /// derivations, and notify waiters. Errors from finish_build are
    /// caught and routed to  for partial failure.
    async fn handle_build_completion<BServ>(
        &mut self,
        drv_key: &str,
        build_result: snix_build::buildservice::BuildResult,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let mut prepared = state
            .pending_meta
            .remove(drv_key)
            .ok_or_else(|| Error::Store(format!("BUG: completed build has no pending metadata: {drv_key}")))?;
        // A root request can arrive while the build runs; export follows the current request.
        prepared.is_root = self.registry.get(drv_key).is_some_and(|goal| goal.is_root);

        let build_log = bounded_failed_build_log(build_result.log.as_deref());
        let outcome = match builder.finish_build(&prepared, build_result, known_paths).await {
            Ok(outcome) => outcome,
            Err(e) => {
                let failure_facts = e.failure_facts();
                let err_msg = format!("{e}");
                tracing::warn!(drv = drv_key, err = %err_msg, "build failed, marking goal as failed");
                self.fail_goal(drv_key, &err_msg, failure_facts, build_log.as_deref(), state.failed)?;
                if let Some(trace) = self.causal_trace.as_mut() {
                    trace.cleaned_up(drv_key);
                }
                return Ok(());
            }
        };

        let completed = self.handle_completed_outcome(drv_key, outcome, builder, known_paths, state).await;
        if completed.is_ok()
            && let Some(trace) = self.causal_trace.as_mut()
        {
            trace.cleaned_up(drv_key);
        }
        completed
    }

    async fn handle_completed_outcome<BServ>(
        &mut self,
        drv_key: &str,
        outcome: BuildOutcome,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let declared_native_outputs = self.declared_native_dynamic_outputs(&outcome, known_paths);
        let mut native_scan = self
            .scan_native_dynamic_plans(drv_key, &outcome, builder, known_paths.store_dir(), &declared_native_outputs)
            .await?;
        let mut admitted_plan_rows = Vec::with_capacity(native_scan.accepted.len());
        for mut accepted in native_scan.accepted.drain(..) {
            let mut staged = None;
            match self.admit_v2_source_slices(&mut accepted, &outcome, known_paths, builder, &mut staged).await? {
                Some(rejection) => native_scan.rejected.push(rejection),
                None => {
                    admitted_plan_rows.push(native_plan_report_from_accepted(&accepted));
                    info!(
                        producer = %accepted.producer_key,
                        output = %accepted.output_name,
                        plan_digest = %accepted.canonical_plan_digest,
                        accepted_units = accepted.accepted_unit_ids.len(),
                        "accepted native dynamic plan output"
                    );
                    self.register_accepted_native_dynamic_plan(accepted, staged, known_paths)?;
                }
            }
        }
        self.log_native_dynamic_plan_scan(&native_scan);
        state.native_dynamic_plans.extend(admitted_plan_rows);
        state.native_dynamic_plans.extend(native_plan_reports_from_scan(&native_scan));
        for rejected in native_scan.rejected {
            self.native_plan_binding_facts
                .insert((rejected.producer_key, rejected.output_name), NativePlanBindingFact::Rejected);
        }
        // The producer is still Building: install root waits before notifying
        // its static consumers, including when the plan came from cache.
        let consumers: Vec<String> = self
            .plan_output_bindings
            .iter()
            .filter(|(_, bindings)| {
                bindings.iter().any(|binding| binding.record.producer_drv_path.to_absolute_path() == drv_key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for consumer in &consumers {
            self.resolve_binding_states(consumer, known_paths)?;
            self.attach_binding_roots(consumer)?;
        }

        self.detect_dynamic_derivations(drv_key, &outcome, builder, known_paths, &declared_native_outputs)
            .await?;

        let is_demand_satisfied = self
            .goal_demands
            .get(drv_key)
            .is_none_or(|demanded| demanded.iter().all(|name| outcome.outputs.contains_key(name)));
        if !is_demand_satisfied {
            return Err(Error::Store(format!("completed outcome for {drv_key} is missing demanded outputs")));
        }
        let satisfied: BTreeSet<String> = outcome.outputs.keys().cloned().collect();
        self.satisfied_outputs.insert(drv_key.to_owned(), satisfied);

        self.complete_goal(drv_key, outcome, state.outcomes, state.all_outcomes, state.failed)?;
        for consumer in consumers {
            if let Some(failure) = self.binding_failure(&consumer) {
                self.fail_binding_consumer(&consumer, failure, state.failed)?;
            }
        }
        Ok(())
    }

    /// Dispatch all Ready goals. Returns the number dispatched.
    ///
    /// For each Ready goal:
    /// - Call `prepare_build` (may resolve as cache hit or fetcher)
    /// - If cache/fetcher: complete immediately, notify waiters
    /// - If sandbox build: spawn on JoinSet with Semaphore
    fn pending_preflight_root_inputs(&self, drv_key: &str) -> Result<Option<PreflightRootInputs>, Error> {
        let Some(goal) = self.registry.get(drv_key) else {
            return Ok(None);
        };
        if !goal.is_root {
            return Ok(None);
        }
        if goal.state != GoalState::Pending {
            return Ok(None);
        }
        let derivation = goal
            .derivation
            .as_ref()
            .ok_or_else(|| Error::Store(format!("deferred root {drv_key} has no derivation")))?
            .clone();
        Ok(Some((goal.drv_path.clone(), derivation)))
    }

    async fn handle_preflight_result<BServ>(
        &mut self,
        drv_key: &str,
        preflight_result: Result<Option<BuildOutcome>, Error>,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<bool, Error>
    where
        BServ: BuildService + 'static,
    {
        match preflight_result {
            Ok(Some(outcome)) => {
                let goal = self
                    .registry
                    .get_mut(drv_key)
                    .ok_or_else(|| Error::Store(format!("preflight root vanished: {drv_key}")))?;
                let _ = goal.inspect(Vec::new())?;
                if let Some(trace) = self.causal_trace.as_mut() {
                    trace.cache_decided(drv_key, outcome.cached);
                }
                self.handle_completed_outcome(drv_key, outcome, builder, known_paths, state).await?;
                Ok(true)
            }
            Ok(None) => {
                if let Some(trace) = self.causal_trace.as_mut() {
                    trace.cache_decided(drv_key, false);
                }
                self.expand_deferred_root_deps(drv_key, known_paths, state.failed)?;
                Ok(false)
            }
            Err(err) => {
                let failure_facts = err.failure_facts();
                let err_msg = format!("{err}");
                tracing::warn!(drv = %drv_key, err = %err_msg, "preflight_cached_root failed");
                let goal = self
                    .registry
                    .get_mut(drv_key)
                    .ok_or_else(|| Error::Store(format!("preflight root vanished: {drv_key}")))?;
                let _ = goal.inspect(Vec::new())?;
                self.fail_goal(drv_key, &err_msg, failure_facts, None, state.failed)?;
                Ok(true)
            }
        }
    }

    fn drain_demoted_preflight_roots(
        &mut self,
        demoted: Vec<String>,
        known_paths: &DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
        live_observer: &mut Option<&mut dyn FnMut(&GoalRegistry)>,
    ) -> Result<(), Error> {
        let demoted_count = u32::try_from(demoted.len())
            .map_err(|_| Error::Store("demoted preflight root count overflow".to_string()))?;
        assert!(demoted_count <= MAX_GOALS, "demoted preflight root count exceeds MAX_GOALS");
        let mut iter = demoted.into_iter();
        for _ in 0..MAX_GOALS {
            if self.streaming_cancelled() {
                break;
            }
            let Some(drv_key) = iter.next() else {
                break;
            };
            if !self.deferred_root_keys.remove(&drv_key) {
                continue;
            }
            let Some(goal) = self.registry.get(&drv_key) else {
                continue;
            };
            if goal.is_root {
                continue;
            }
            if goal.state != GoalState::Pending {
                continue;
            }
            if goal.waiters.is_empty() {
                continue;
            }
            self.expand_deferred_root_deps(&drv_key, known_paths, state.failed)?;
            if let Some(observer) = live_observer.as_mut() {
                observer(&self.registry);
            }
        }
        if !self.streaming_cancelled() {
            debug_assert!(self.pending_preflight_roots.is_empty());
        }
        Ok(())
    }

    async fn drain_pending_preflight_roots<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
        live_observer: &mut Option<&mut dyn FnMut(&GoalRegistry)>,
    ) -> Result<u32, Error>
    where
        BServ: BuildService + 'static,
    {
        assert!(self.max_jobs > 0, "worker max_jobs must be positive");
        let mut dispatched: u32 = 0;
        let mut demoted: Vec<String> = Vec::with_capacity(self.pending_preflight_roots.len());
        for _ in 0..MAX_GOALS {
            if self.streaming_cancelled() {
                break;
            }
            let Some(drv_key) = self.pending_preflight_roots.pop_front() else {
                break;
            };
            let is_demoted_pending =
                self.registry.get(&drv_key).is_some_and(|goal| !goal.is_root && goal.state == GoalState::Pending);
            if is_demoted_pending {
                if self.deferred_root_keys.contains(&drv_key) {
                    demoted.push(drv_key);
                }
                continue;
            }
            if !self.deferred_root_keys.remove(&drv_key) {
                continue;
            }
            let Some((drv_path, derivation)) = self.pending_preflight_root_inputs(&drv_key)? else {
                continue;
            };
            if let Some(trace) = self.causal_trace.as_mut() {
                trace.cache_checked(&drv_key);
            }
            let demanded_outputs = self.goal_demands.get(&drv_key);
            let preflight_result = builder
                .preflight_cached_root(
                    crate::orchestrate::PreflightRootInput {
                        drv_path: &drv_path,
                        derivation,
                        demanded_outputs,
                        cancellation: self.streaming_cancellation.as_ref(),
                    },
                    known_paths,
                )
                .await;
            if self.streaming_cancelled() {
                break;
            }
            let is_dispatched =
                self.handle_preflight_result(&drv_key, preflight_result, builder, known_paths, state).await?;
            if let Some(observer) = live_observer.as_mut() {
                observer(&self.registry);
            }
            if is_dispatched {
                dispatched =
                    dispatched.checked_add(1).ok_or_else(|| Error::Store("dispatch count overflow".to_string()))?;
            }
        }
        self.drain_demoted_preflight_roots(demoted, known_paths, state, live_observer)?;
        debug_assert!(dispatched <= MAX_GOALS);
        Ok(dispatched)
    }

    async fn dispatch_ready<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
        live_observer: &mut Option<&mut dyn FnMut(&GoalRegistry)>,
    ) -> Result<u32, Error>
    where
        BServ: BuildService + 'static,
    {
        self.settle_late_roots(builder, state).await?;
        let mut dispatched = self.drain_pending_preflight_roots(builder, known_paths, state, live_observer).await?;
        let running_jobs = u32::try_from(state.join_set.len())
            .map_err(|_| Error::Store("running job count exceeds u32".to_string()))?;
        let mut available_build_slots = self.max_jobs.checked_sub(running_jobs).ok_or_else(|| {
            Error::Store(format!("running job count {running_jobs} exceeds configured max_jobs {}", self.max_jobs))
        })?;
        while available_build_slots > 0 {
            if self.streaming_cancelled() {
                break;
            }
            if self.registry.all_roots_terminal() {
                break;
            }
            let Some(drv_key) = self.select_next_ready_goal()? else {
                break;
            };
            self.resolve_binding_states(&drv_key, known_paths)?;
            let mut bound_paths = Vec::new();
            if let Some(bindings) = self.plan_output_bindings.get(&drv_key) {
                if let Some(failure) = bindings.iter().find_map(|binding| binding.failure) {
                    self.fail_binding_consumer(&drv_key, failure, state.failed)?;
                    dispatched =
                        dispatched.checked_add(1).ok_or_else(|| Error::Store("dispatch count overflow".to_string()))?;
                    continue;
                }
                if bindings.iter().any(|binding| binding.realized_path.is_none()) {
                    if let Some(binding) = self
                        .plan_output_bindings
                        .get_mut(&drv_key)
                        .and_then(|bindings| bindings.iter_mut().find(|binding| binding.realized_path.is_none()))
                    {
                        binding.failure = Some(PlanOutputBindingFailureKind::Unbound);
                    }
                    self.fail_binding_consumer(&drv_key, PlanOutputBindingFailureKind::Unbound, state.failed)?;
                    dispatched =
                        dispatched.checked_add(1).ok_or_else(|| Error::Store("dispatch count overflow".to_string()))?;
                    continue;
                }
                bound_paths.extend(bindings.iter().filter_map(|binding| {
                    binding.realized_path.as_ref().map(|path| (binding.record.placeholder.clone(), path.clone()))
                }));
                debug_assert_eq!(bound_paths.len(), bindings.len(), "every binding was checked as realized");
            }
            if let Some(claim) = self.bound_binding_claim(&drv_key, builder.store_dir())? {
                // Goal keys use the default prefix; the registry is keyed under
                // the active logical store directory.
                let registry_key = self
                    .registry
                    .get(&drv_key)
                    .map(|goal| goal.drv_path.to_absolute_path_with_prefix(known_paths.store_dir()))
                    .ok_or_else(|| Error::Store(format!("bound consumer goal vanished: {drv_key}")))?;
                let entry = known_paths
                    .get_by_drv_path_mut(&registry_key)
                    .ok_or_else(|| Error::Store(format!("bound consumer registry entry vanished: {registry_key}")))?;
                attach_observed_binding_claim(&mut entry.provenance_claims, &drv_key, claim)?;
            }
            let (drv_path, is_root, derivation) = self.ready_goal_inputs(&drv_key)?;
            if let Some(trace) = self.causal_trace.as_mut() {
                trace.cache_checked(&drv_key);
            }
            let demanded_outputs = self.goal_demands.get(&drv_key);
            let prepare_result = builder
                .prepare_build_with_demand(
                    crate::orchestrate::PrepareBuildInput {
                        drv_path: &drv_path,
                        derivation,
                        is_root,
                        bound_plan_outputs: &bound_paths,
                        demanded_outputs,
                    },
                    known_paths,
                )
                .await;
            if self.streaming_cancelled() {
                break;
            }
            let is_spawned = self.handle_prepare_result(&drv_key, prepare_result, builder, known_paths, state).await?;
            if let Some(observer) = live_observer.as_mut() {
                observer(&self.registry);
            }
            if is_spawned {
                available_build_slots = available_build_slots
                    .checked_sub(1)
                    .ok_or_else(|| Error::Store("available build slot underflow".to_string()))?;
            }
            dispatched =
                dispatched.checked_add(1).ok_or_else(|| Error::Store("dispatch count overflow".to_string()))?;
        }
        debug_assert!(dispatched <= MAX_GOALS);
        debug_assert!(u32::try_from(state.join_set.len()).is_ok_and(|count| count <= self.max_jobs));
        Ok(dispatched)
    }

    fn ready_goal_inputs(
        &self,
        drv_key: &str,
    ) -> Result<(StorePath<String>, bool, Arc<nix_compat::derivation::Derivation>), Error> {
        let goal = self
            .registry
            .get(drv_key)
            .ok_or_else(|| Error::Store(format!("ready goal missing from registry: {drv_key}")))?;
        debug_assert_eq!(goal.state, GoalState::Ready, "goal selected from ready set but state is {:?}", goal.state);
        let derivation = goal
            .derivation
            .as_ref()
            .ok_or_else(|| Error::Store(format!("goal {drv_key} in Ready state but has no derivation")))?
            .clone();
        Ok((goal.drv_path.clone(), goal.is_root, derivation))
    }

    async fn handle_prepare_result<BServ>(
        &mut self,
        drv_key: &str,
        prepare_result: Result<PrepareResult, Error>,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<bool, Error>
    where
        BServ: BuildService + 'static,
    {
        match prepare_result {
            Ok(PrepareResult::Done(outcome)) => {
                if let Some(trace) = self.causal_trace.as_mut() {
                    trace.cache_decided(drv_key, outcome.cached);
                }
                self.handle_completed_outcome(drv_key, outcome, builder, known_paths, state).await?;
                Ok(false)
            }
            Err(err) => {
                let failure_facts = err.failure_facts();
                let err_msg = format!("{err}");
                tracing::warn!(drv = %drv_key, err = %err_msg, "prepare_build failed");
                self.fail_goal(drv_key, &err_msg, failure_facts, None, state.failed)?;
                Ok(false)
            }
            Ok(PrepareResult::NeedsBuild {
                prepared,
                build_request,
            }) => {
                if let Some(trace) = self.causal_trace.as_mut() {
                    trace.cache_decided(drv_key, false);
                }
                self.spawn_prepared_build(drv_key, prepared, *build_request, builder, state)?;
                Ok(true)
            }
        }
    }

    fn spawn_prepared_build<BServ>(
        &mut self,
        drv_key: &str,
        prepared: PreparedBuild,
        mut build_request: snix_build::buildservice::BuildRequest,
        builder: &Builder<BServ>,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        if let Some(mode) = self.fod_network_isolation_mode.clone()
            && crate::fod::is_fixed_output_derivation(prepared.derivation.as_ref())
        {
            let env_pairs: Vec<(String, String)> = build_request
                .environment_vars
                .iter()
                .filter_map(|var| {
                    std::str::from_utf8(&var.value).ok().map(|value| (var.key.clone(), value.to_string()))
                })
                .collect();
            let dns_servers: Vec<std::net::IpAddr> =
                build_request.dns_config.as_ref().map(|cfg| cfg.nameservers.clone()).unwrap_or_default();
            let wrapped = wrap_fod_command_with_pasta_if_configured(
                prepared.derivation.as_ref(),
                &mode,
                &env_pairs,
                &dns_servers,
                &build_request.command_args,
            )
            .map_err(|err| Error::Store(format!("fod pasta isolation failed for {drv_key}: {err}")))?;
            build_request.command_args = wrapped.command_args;
            if let Some(report) = wrapped.isolation_report {
                if let Some(fallback) = &report.fallback_report {
                    tracing::warn!(
                        drv = %drv_key,
                        warning = %fallback.warning,
                        reason = %fallback.reason,
                        "FOD executing without pasta isolation (allow_host_fallback=true)"
                    );
                }
                self.fod_pasta_isolation_reports.push(report);
            }
        }

        let goal = self
            .registry
            .get_mut(drv_key)
            .ok_or_else(|| Error::Store(format!("worker: goal vanished during dispatch: {drv_key}")))?;
        goal.mark_building()?;
        if let Some(trace) = self.causal_trace.as_mut() {
            trace.dispatched(drv_key);
        }

        // A bare BuildRequest cannot express pool placement requirements, so the
        // resolved facts travel with it when a pool executor is attached.
        let pool_requirements = builder.pool_dispatch().and_then(|dispatch| dispatch.resource_requirements()).cloned();
        let pool_requested = pool_requirements
            .as_ref()
            .map(|requirements| crunch_remote_core::resource::Capacity {
                cpu_units: requirements.quantities.cpu_units,
                memory_bytes: requirements.quantities.memory_bytes,
                scratch_bytes: requirements.quantities.scratch_bytes,
            })
            .unwrap_or(crunch_remote_core::resource::Capacity {
                cpu_units: 0,
                memory_bytes: 0,
                scratch_bytes: 0,
            });
        let pool_goal = match builder.pool_dispatch() {
            Some(_) => Some(
                crate::distributed::PreparedPoolGoal::new(crate::distributed::PreparedPoolGoalFacts {
                    request: build_request.clone(),
                    action_ref: prepared.action_ref.clone(),
                    drv_path: prepared.resolved_drv_path.to_absolute_path_with_prefix(builder.store_dir()),
                    derivation_json: serde_json::to_string(prepared.derivation.as_ref())
                        .map_err(|error| Error::Store(format!("remote-pool:derivation-serialize:{error}")))?,
                    closure: prepared.pool_closure.clone(),
                    system: prepared.derivation.system.clone(),
                    required_features: Vec::new(),
                    required_sandbox_mode: builder.hermeticity_mode().as_str().to_string(),
                    required_network_mode: "none".to_string(),
                    semantic_accelerator_classes: pool_requirements
                        .as_ref()
                        .map(|requirements| requirements.semantic_accelerator_classes.clone())
                        .unwrap_or_default(),
                    requested: pool_requested,
                    resource_requirements: pool_requirements.clone(),
                })
                .map_err(|error| Error::Store(format!("remote-pool:{error}")))?,
            ),
            None => None,
        };
        let pool = builder.pool_dispatch().cloned();

        let replaced = state.pending_meta.insert(drv_key.to_string(), prepared);
        debug_assert!(replaced.is_none(), "pending_meta already had entry for {drv_key}");

        let bs = builder.build_service();
        let build_context = builder.build_context().clone();
        let build_cores = builder.build_cores();
        let sem = state.sem.clone();
        let key = drv_key.to_string();
        let live_cpu_ctx = self.prepare_live_cpu_attempt(&key);
        let cancellation = self.build_cancellations.as_mut().map(|senders| {
            let (sender, receiver) = watch::channel(false);
            senders.insert(key.clone(), sender);
            receiver
        });
        state.join_set.spawn(async move {
            let run_future = async move {
                let _permit = sem.acquire_owned().await.map_err(|e| Error::Store(format!("semaphore: {e}")));
                let _global_lease = match &_permit {
                    Ok(_) => build_context.acquire_build_slot(key.clone(), build_cores).await,
                    Err(_) => Ok(None),
                };
                let build_result = match (_permit, _global_lease) {
                    (Ok(_p), Ok(_lease)) if pool.is_some() => match (pool, pool_goal) {
                        (Some(dispatch), Some(goal)) => {
                            let is_fallback_allowed = dispatch.allows_local_fallback();
                            let fallback_cancellation = cancellation.clone();
                            let attempt = match cancellation {
                                Some(receiver) => dispatch.dispatch_cancellable(goal, receiver).await,
                                None => dispatch.dispatch(goal).await,
                            };
                            match attempt {
                                Ok(result) => Ok(result),
                                Err(error) if is_fallback_allowed && error.kind() == std::io::ErrorKind::WouldBlock => {
                                    // The fallback is still an owned sandbox build:
                                    // watch cancellation reaches the sandbox and its
                                    // child teardown instead of waiting for the goal.
                                    match fallback_cancellation {
                                        Some(receiver) => {
                                            match std::panic::AssertUnwindSafe(
                                                bs.do_build_cancellable(build_request, receiver),
                                            )
                                            .catch_unwind()
                                            .await
                                            {
                                                Err(_) => Err(Error::Store(
                                                    "local fallback build service panicked; goal failed while owned child teardown remains supervised"
                                                        .to_string(),
                                                )),
                                                Ok(Ok(result)) => Ok(result),
                                                Ok(Err(error)) => {
                                                    Err(classify_build_service_error("local fallback", error))
                                                }
                                            }
                                        }
                                        None => {
                                            match std::panic::AssertUnwindSafe(bs.do_build(build_request))
                                                .catch_unwind()
                                                .await
                                            {
                                                Err(_) => Err(Error::Store(
                                                    "local fallback build service panicked; goal failed while owned child teardown remains supervised"
                                                        .to_string(),
                                                )),
                                                Ok(Ok(result)) => Ok(result),
                                                Ok(Err(error)) => {
                                                    Err(classify_build_service_error("local fallback", error))
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(error) => Err(classify_build_service_error("build", error)),
                            }
                        }
                        _ => Err(Error::Store("remote-pool:prepared-goal-missing".to_string())),
                    },
                    (Ok(_p), Ok(_lease)) => match cancellation {
                        Some(receiver) => {
                            match std::panic::AssertUnwindSafe(bs.do_build_cancellable(build_request, receiver))
                                .catch_unwind()
                                .await
                            {
                                Err(_) => Err(Error::Store(
                                    "build service panicked; goal failed and the scheduler permit is released, while any owned child teardown remains quarantined"
                                        .to_string(),
                                )),
                                Ok(Ok(result)) => Ok(result),
                                Ok(Err(error)) => {
                                    // An unobserved fetch or sandbox reports this
                                    // classification itself. The service owns the
                                    // quarantine and releases it when teardown is
                                    // finally observed; the worker must not park a
                                    // JoinSet task forever waiting for that.
                                    Err(classify_build_service_error("build", error))
                                }
                            }
                        }
                        None => match std::panic::AssertUnwindSafe(bs.do_build(build_request))
                            .catch_unwind()
                            .await
                        {
                            Err(_) => Err(Error::Store(
                                "build service panicked; goal failed and the scheduler permit is released, while any owned child teardown remains supervised"
                                    .to_string(),
                            )),
                            Ok(Ok(result)) => Ok(result),
                            Ok(Err(error)) => Err(classify_build_service_error("build", error)),
                        },
                    },
                    (Err(e), _) | (_, Err(e)) => Err(e),
                };
                (key, build_result)
            };
            match live_cpu_ctx {
                Some(ctx) => snix_build::buildservice::scope_live_cpu_attempt(ctx, run_future).await,
                None => run_future.await,
            }
        });
        Ok(())
    }

    /// Mark a goal as Done, collect its outcome, and notify waiters.
    /// If a waiter becomes Ready, admit it to the priority-ready set.
    fn complete_goal(
        &mut self,
        drv_key: &str,
        outcome: BuildOutcome,
        outcomes: &mut Vec<BuildOutcome>,
        all_outcomes: &mut Vec<BuildOutcome>,
        _failed: &mut Vec<FailedGoal>,
    ) -> Result<(), Error> {
        let goal = self
            .registry
            .get_mut(drv_key)
            .ok_or_else(|| Error::Store(format!("completing unknown goal: {drv_key}")))?;

        // Transition: Ready or Building → Done.
        // Cache hits are still in Ready state. Sandbox builds are in Building.
        match goal.state {
            GoalState::Ready => {
                // Cache hit / fetcher — skip Building, go directly to Done.
                goal.mark_building()?;
                goal.mark_done()?;
            }
            GoalState::Building => {
                goal.mark_done()?;
            }
            _ => {
                return Err(Error::Store(format!("completing goal {drv_key} in {:?} state", goal.state)));
            }
        }

        let is_root = goal.is_root;
        let waiters = std::mem::take(&mut goal.waiters);
        let waiter_count =
            u32::try_from(waiters.len()).map_err(|_| Error::Store(format!("waiter count overflow for {drv_key}")))?;
        self.waiter_notifications = self.waiter_notifications.saturating_add(waiter_count);
        if let Some(trace) = self.causal_trace.as_mut() {
            trace.completed(drv_key, outcome.cached, None);
        }

        upsert_build_outcome(all_outcomes, outcome.clone());
        if is_root {
            upsert_build_outcome(outcomes, outcome);
        }

        debug!(drv = drv_key, waiters = waiters.len(), "goal completed");

        // Notify waiters.
        for waiter_key in &waiters {
            let waiter = self
                .registry
                .get_mut(waiter_key)
                .ok_or_else(|| Error::Store(format!("waiter goal missing: {waiter_key}")))?;

            let is_now_ready = waiter.notify_dep_done()?;
            if is_now_ready {
                self.enqueue_ready_goal(waiter_key)?;
            }
        }

        debug_assert!(u32::try_from(self.ready_goals.len()).is_ok_and(|count| count <= MAX_GOALS));
        Ok(())
    }

    /// Report a root failure now. A dependency failure is kept without a log
    /// copy so that a later root request for the goal reports it once.
    fn record_goal_failure(&mut self, is_root: bool, mut failure: FailedGoal, failed: &mut Vec<FailedGoal>) {
        assert!(!failure.drv_key.is_empty(), "a failed goal has a key");
        if is_root {
            failed.push(failure);
            return;
        }
        failure.build_log = None;
        self.dependency_failures.insert(failure.drv_key.clone(), failure);
        debug_assert!(u32::try_from(self.dependency_failures.len()).is_ok_and(|count| count <= MAX_GOALS));
    }

    /// Settle goals that were requested as roots only after they finished.
    ///
    /// A streamed root can name a goal that already finished as a dependency.
    /// Its signed outputs were persisted without a physical export, and its
    /// terminal state was not reported as a root result.
    async fn settle_late_roots<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let late_roots = std::mem::take(&mut self.late_roots);
        assert!(u32::try_from(late_roots.len()).is_ok_and(|count| count <= MAX_GOALS));
        state.outcomes.reserve(late_roots.len());
        state.failed.reserve(late_roots.len());
        for key in late_roots {
            let (is_root, goal_state) = self
                .registry
                .get(&key)
                .map(|goal| (goal.is_root, goal.state.clone()))
                .ok_or_else(|| Error::Store(format!("late root goal vanished: {key}")))?;
            if !is_root {
                continue;
            }
            match goal_state {
                GoalState::Done => {
                    if state.outcomes.iter().any(|outcome| outcome.drv_path.to_absolute_path() == key) {
                        continue;
                    }
                    let outcome = state
                        .all_outcomes
                        .iter()
                        .find(|outcome| outcome.drv_path.to_absolute_path() == key)
                        .cloned()
                        .ok_or_else(|| Error::Store(format!("late root has no completed outcome: {key}")))?;
                    builder.export_late_root(&outcome).await?;
                    state.outcomes.push(outcome);
                }
                GoalState::Failed => {
                    if state.failed.iter().any(|failure| failure.drv_key == key) {
                        continue;
                    }
                    let mut failure = self
                        .dependency_failures
                        .remove(&key)
                        .ok_or_else(|| Error::Store(format!("late root has no recorded failure: {key}")))?;
                    let build_log = self.dependency_failure_logs.get(&failure.origin_drv_key).cloned().or_else(|| {
                        let origin = state.failed.iter().find(|row| row.drv_key == failure.origin_drv_key);
                        origin.and_then(|row| row.build_log.clone())
                    });
                    failure.build_log = build_log;
                    state.failed.push(failure);
                }
                _ => return Err(Error::Store(format!("late root is not terminal: {key}"))),
            }
        }
        assert!(self.late_roots.is_empty(), "settling late roots admits no new roots");
        Ok(())
    }

    /// Reject a bound consumer before dispatch, regardless of which other
    /// static dependencies have already completed.
    fn fail_binding_consumer(
        &mut self,
        key: &str,
        failure: PlanOutputBindingFailureKind,
        failed: &mut Vec<FailedGoal>,
    ) -> Result<(), Error> {
        let goal =
            self.registry.get_mut(key).ok_or_else(|| Error::Store(format!("binding consumer missing: {key}")))?;
        if goal.state == GoalState::Failed {
            return Ok(());
        }
        match goal.state {
            GoalState::Waiting { .. } => goal.notify_dep_failed()?,
            GoalState::Ready => goal.mark_build_failed()?,
            _ => return Err(Error::Store(format!("binding consumer {key} cannot fail in {:?} state", goal.state))),
        }
        let is_root = goal.is_root;
        let waiters = std::mem::take(&mut goal.waiters);
        let name = goal.drv_path.name().to_owned();
        self.ready_goals.remove(key);
        let reason = failure.as_str();
        if let Some(trace) = self.causal_trace.as_mut() {
            trace.failed(key, reason);
        }
        let binding_facts = BuildFailureFacts::builder();
        self.record_goal_failure(
            is_root,
            FailedGoal {
                drv_key: key.to_owned(),
                origin_drv_key: key.to_owned(),
                phase: binding_facts.phase,
                error_class: binding_facts.error_class,
                fod_mismatch: binding_facts.fod_mismatch.clone(),
                error: reason.to_owned(),
                origin_error: reason.to_owned(),
                build_log: None,
            },
            failed,
        );
        for waiter in waiters {
            self.propagate_failure(&waiter, key, key, &name, reason, &binding_facts, None, failed)?;
        }
        Ok(())
    }

    fn mark_failed_binding_dependencies(&mut self, key: &str) {
        let Some(bindings) = self.plan_output_bindings.get_mut(key) else {
            return;
        };
        for binding in bindings {
            if binding.failure.is_some() || binding.realized_path.is_some() {
                continue;
            }
            let producer_key = binding.record.producer_drv_path.to_absolute_path();
            if self.registry.get(&producer_key).is_some_and(|goal| goal.state == GoalState::Failed) {
                binding.failure = Some(PlanOutputBindingFailureKind::ProducerFailed);
            } else if binding.root.as_ref().is_some_and(|root| {
                self.registry
                    .get(&root.drv_path.to_absolute_path())
                    .is_some_and(|goal| goal.state == GoalState::Failed)
            }) {
                binding.failure = Some(PlanOutputBindingFailureKind::RootFailed);
            }
        }
    }

    /// The error message is stored in `FailedGoal` for root goals.
    fn fail_goal(
        &mut self,
        drv_key: &str,
        error_msg: &str,
        failure_facts: BuildFailureFacts,
        build_log: Option<&str>,
        failed: &mut Vec<FailedGoal>,
    ) -> Result<(), Error> {
        let goal = self
            .registry
            .get_mut(drv_key)
            .ok_or_else(|| Error::Store(format!("failing unknown goal: {drv_key}")))?;

        goal.mark_build_failed()?;
        self.satisfied_outputs.remove(drv_key);

        let is_root = goal.is_root;
        let waiters = std::mem::take(&mut goal.waiters);
        let drv_name = goal.drv_path.name().to_string();
        if let Some(trace) = self.causal_trace.as_mut() {
            trace.failed(drv_key, error_msg);
        }
        if !self.plan_output_bindings.is_empty() {
            let consumers: Vec<String> = self.plan_output_bindings.keys().cloned().collect();
            for consumer in consumers {
                self.mark_failed_binding_dependencies(&consumer);
            }
        }

        if !is_root && let Some(log) = build_log {
            self.dependency_failure_logs.insert(drv_key.to_string(), log.to_string());
        }
        self.record_goal_failure(
            is_root,
            FailedGoal {
                drv_key: drv_key.to_string(),
                origin_drv_key: drv_key.to_string(),
                phase: failure_facts.phase,
                error_class: failure_facts.error_class,
                fod_mismatch: failure_facts.fod_mismatch.clone(),
                error: error_msg.to_string(),
                origin_error: error_msg.to_string(),
                build_log: build_log.map(str::to_string),
            },
            failed,
        );

        info!(
            drv = drv_key,
            name = %drv_name,
            waiters = waiters.len(),
            "goal failed"
        );

        // Propagate failure to waiters.
        for waiter_key in &waiters {
            self.propagate_failure(
                waiter_key,
                drv_key,
                drv_key,
                &drv_name,
                error_msg,
                &failure_facts,
                build_log,
                failed,
            )?;
        }

        Ok(())
    }

    /// Recursively propagate dep failure to waiting goals.
    fn propagate_failure(
        &mut self,
        drv_key: &str,
        origin_drv_key: &str,
        immediate_failed_dep_key: &str,
        failed_dep_name: &str,
        origin_error: &str,
        failure_facts: &BuildFailureFacts,
        build_log: Option<&str>,
        failed: &mut Vec<FailedGoal>,
    ) -> Result<(), Error> {
        self.mark_failed_binding_dependencies(drv_key);
        let goal = self
            .registry
            .get_mut(drv_key)
            .ok_or_else(|| Error::Store(format!("propagating failure to unknown goal: {drv_key}")))?;

        // Only propagate to goals still Waiting or AwaitingDerivation.
        if !matches!(goal.state, GoalState::Waiting { .. } | GoalState::AwaitingDerivation) {
            return Ok(());
        }

        goal.notify_dep_failed()?;

        let is_root = goal.is_root;
        let waiters = std::mem::take(&mut goal.waiters);
        let drv_name = goal.drv_path.name().to_string();
        if let Some(trace) = self.causal_trace.as_mut() {
            trace.dependency_failed(drv_key, immediate_failed_dep_key, origin_error);
        }

        self.record_goal_failure(
            is_root,
            FailedGoal {
                drv_key: drv_key.to_string(),
                origin_drv_key: origin_drv_key.to_string(),
                phase: failure_facts.phase,
                error_class: failure_facts.error_class,
                fod_mismatch: failure_facts.fod_mismatch.clone(),
                error: format!("dependency {failed_dep_name} failed"),
                origin_error: origin_error.to_string(),
                build_log: build_log.map(str::to_string),
            },
            failed,
        );

        for waiter_key in &waiters {
            self.propagate_failure(
                waiter_key,
                origin_drv_key,
                drv_key,
                &drv_name,
                origin_error,
                failure_facts,
                build_log,
                failed,
            )?;
        }

        Ok(())
    }

    /// Read-only access to the goal registry (for testing/inspection).
    pub fn registry(&self) -> &GoalRegistry {
        &self.registry
    }
}

fn classify_build_service_error(prefix: &str, error: std::io::Error) -> Error {
    debug_assert!(!prefix.is_empty());
    debug_assert!(!error.to_string().is_empty());
    if let Some(classified) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<snix_build::buildservice::ClassifiedBuildServiceError>())
    {
        return match classified.class {
            snix_build::buildservice::SandboxFailureClass::SandboxStartup => {
                Error::Sandbox(std::io::Error::new(error.kind(), format!("{prefix}: {}", classified.message)))
            }
            snix_build::buildservice::SandboxFailureClass::MissingOutputs => Error::OutputMissing {
                output: format!("{prefix}: {}", classified.message),
            },
            snix_build::buildservice::SandboxFailureClass::Builder => {
                Error::Store(format!("{prefix}: {}", classified.message))
            }
            snix_build::buildservice::SandboxFailureClass::WallDeadlineExceeded => {
                Error::SandboxWallTimeout(format!("{prefix}: {}", classified.message))
            }
            snix_build::buildservice::SandboxFailureClass::SilenceBudgetExceeded => {
                Error::SandboxSilenceTimeout(format!("{prefix}: {}", classified.message))
            }
            snix_build::buildservice::SandboxFailureClass::ResourceBudgetExceeded => {
                Error::SandboxResourceBudget(format!("{prefix}: {}", classified.message))
            }
            snix_build::buildservice::SandboxFailureClass::ResourceEnforcementUnavailable => {
                Error::SandboxResourceEnforcementUnavailable(format!("{prefix}: {}", classified.message))
            }
        };
    }
    match error.downcast::<crate::fetcher::FetchError>() {
        Ok(fetch_error) => Error::Fetcher(fetch_error),
        Err(other) => Error::Store(format!("{prefix}: {other}")),
    }
}

/// Result of applying optional per-FOD `pasta` network namespace wrapping to a sandbox command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedFodCommand {
    /// Final argv (`[program, arg1, ...]`) ready to execute.
    pub command_args: Vec<String>,
    /// `true` when `command_args` was wrapped in an executable `pasta` invocation.
    pub wrapped_with_pasta: bool,
    /// Structured per-FOD `pasta` isolation audit report when `drv` is a fixed-output derivation.
    pub isolation_report: Option<crate::pasta_netns::PastaIsolationReport>,
    /// Explicit host fallback warning report when `pasta` was missing and
    /// `allow_host_fallback: true` was configured.
    pub fallback_report: Option<crate::pasta_netns::PastaFallbackReport>,
}

/// Wraps a fixed-output derivation's sandbox command in `pasta` when
/// [`crate::pasta_netns::FodNetworkIsolationMode::Pasta`] is configured and `pasta` resolves.
///
/// Non-FOD derivations are returned unchanged without consulting `pasta`.
/// For FOD derivations:
/// - Merges `env` with any proxy variables declared on `drv` (derivation values override caller
///   values for the same key).
/// - Plans deterministic `pasta` flags via [`crate::pasta_netns::plan_pasta_fod_launch`].
/// - Resolves the `pasta` binary from an explicit override or `PATH`, failing closed with
///   [`crate::pasta_netns::PastaNetnsError::PastaBinaryNotFound`] unless `allow_host_fallback` is
///   `true` (in which case [`crate::pasta_netns::PastaFallbackReport`] is recorded).
pub fn wrap_fod_command_with_pasta_if_configured(
    drv: &Derivation,
    mode: &crate::pasta_netns::FodNetworkIsolationMode,
    env: &[(String, String)],
    dns: &[std::net::IpAddr],
    cmd: &[String],
) -> Result<WrappedFodCommand, crate::pasta_netns::PastaNetnsError> {
    let path_env = std::env::var_os("PATH");
    wrap_fod_command_with_pasta_with_search_path(drv, mode, env, dns, cmd, path_env.as_deref())
}

fn wrap_fod_command_with_pasta_with_search_path(
    drv: &Derivation,
    mode: &crate::pasta_netns::FodNetworkIsolationMode,
    env: &[(String, String)],
    dns: &[std::net::IpAddr],
    cmd: &[String],
    search_path: Option<&std::ffi::OsStr>,
) -> Result<WrappedFodCommand, crate::pasta_netns::PastaNetnsError> {
    if !crate::fod::is_fixed_output_derivation(drv) {
        return Ok(WrappedFodCommand {
            command_args: cmd.to_vec(),
            wrapped_with_pasta: false,
            isolation_report: None,
            fallback_report: None,
        });
    }

    let mut merged_env = env.to_vec();
    merged_env.extend(crate::fod::extract_derivation_proxy_env(drv)?);

    let launch_spec = crate::pasta_netns::plan_pasta_fod_launch(mode, &merged_env, dns, cmd)?;
    let (invocation, report) = launch_spec.resolve_with_report(search_path)?;

    match invocation {
        crate::pasta_netns::ResolvedPastaInvocation::PastaWrapped { pasta_binary, args, .. } => {
            let mut command_args = Vec::with_capacity(args.len().saturating_add(1));
            command_args.push(pasta_binary.to_string_lossy().into_owned());
            command_args.extend(args);
            Ok(WrappedFodCommand {
                command_args,
                wrapped_with_pasta: true,
                isolation_report: Some(report),
                fallback_report: None,
            })
        }
        crate::pasta_netns::ResolvedPastaInvocation::HostDirect {
            program,
            args,
            fallback_report,
            ..
        } => {
            let mut command_args = Vec::with_capacity(args.len().saturating_add(1));
            command_args.push(program);
            command_args.extend(args);
            Ok(WrappedFodCommand {
                command_args,
                wrapped_with_pasta: false,
                isolation_report: Some(report),
                fallback_report,
            })
        }
    }
}

#[cfg(test)]
mod pasta_fod_tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::net::IpAddr;
    use std::net::Ipv4Addr;

    use nix_compat::derivation::Derivation;
    use nix_compat::derivation::Output;
    use nix_compat::nixhash::CAHash;
    use nix_compat::nixhash::NixHash;

    use super::*;
    use crate::pasta_netns::FodNetworkIsolationMode;
    use crate::pasta_netns::PastaNetnsError;

    fn sample_fod_drv() -> Derivation {
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), Output {
            path: None,
            ca_hash: Some(CAHash::Flat(NixHash::Sha256([0x5a; 32]))),
        });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), "fod-fetch".into());
        environment.insert("out".to_string(), "".into());
        Derivation {
            arguments: Vec::new(),
            builder: "/bin/sh".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "x86_64-linux".to_string(),
        }
    }

    fn sample_non_fod_drv() -> Derivation {
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), Output {
            path: None,
            ca_hash: None,
        });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), "ordinary-build".into());
        environment.insert("out".to_string(), "".into());
        Derivation {
            arguments: Vec::new(),
            builder: "/bin/sh".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "x86_64-linux".to_string(),
        }
    }

    fn create_fake_executable(path: &std::path::Path) {
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn wrap_fod_command_with_pasta_wraps_fod_and_fails_closed_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_pasta = tmp.path().join("pasta");
        create_fake_executable(&fake_pasta);

        let fod_drv = sample_fod_drv();
        let non_fod_drv = sample_non_fod_drv();
        let cmd = vec![
            "/usr/bin/bwrap".to_string(),
            "--".to_string(),
            "/bin/sh".to_string(),
            "-c".to_string(),
            "fetch".to_string(),
        ];
        let env = vec![("HTTPS_PROXY".to_string(), "http://127.0.0.1:8118".to_string())];
        let dns = vec![IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))];

        // 1) Resolved pasta wraps the FOD command with loopback proxy forwarding and DNS forward.
        let mode_resolved = FodNetworkIsolationMode::Pasta {
            pasta_binary: Some(fake_pasta.clone()),
            allow_host_fallback: false,
        };
        let wrapped = wrap_fod_command_with_pasta_if_configured(&fod_drv, &mode_resolved, &env, &dns, &cmd).unwrap();
        assert!(wrapped.wrapped_with_pasta);
        assert!(wrapped.fallback_report.is_none());
        assert_eq!(wrapped.command_args[0], fake_pasta.to_string_lossy());
        assert!(wrapped.command_args.iter().any(|arg| arg == "--config-net"));
        assert!(wrapped.command_args.iter().any(|arg| arg == "--no-map-gw"));
        assert!(wrapped.command_args.windows(2).any(|w| w == ["-T", "8118"]));
        assert!(wrapped.command_args.windows(2).any(|w| w == ["--dns-forward", "9.9.9.9"]));
        assert!(wrapped.command_args.ends_with(&cmd));
        let report = wrapped.isolation_report.expect("FOD must produce isolation report");
        assert!(report.isolated_netns);
        assert_eq!(report.forwarded_loopback_ports, vec![8118]);

        // 2) Missing pasta with allow_host_fallback=false fails closed.
        let missing_pasta = tmp.path().join("no-such-pasta");
        let mode_fail_closed = FodNetworkIsolationMode::Pasta {
            pasta_binary: Some(missing_pasta.clone()),
            allow_host_fallback: false,
        };
        let err = wrap_fod_command_with_pasta_if_configured(&fod_drv, &mode_fail_closed, &env, &dns, &cmd).unwrap_err();
        assert!(matches!(
            err,
            PastaNetnsError::PastaBinaryNotFound {
                searched_override: Some(ref p),
                ..
            } if p == &missing_pasta
        ));

        // 3) Missing pasta with allow_host_fallback=true records PastaFallbackReport and preserves cmd.
        let mode_fallback = FodNetworkIsolationMode::Pasta {
            pasta_binary: Some(missing_pasta),
            allow_host_fallback: true,
        };
        let fallback = wrap_fod_command_with_pasta_if_configured(&fod_drv, &mode_fallback, &env, &dns, &cmd).unwrap();
        assert!(!fallback.wrapped_with_pasta);
        assert_eq!(fallback.command_args, cmd);
        let fb_report = fallback.fallback_report.expect("fallback must record PastaFallbackReport");
        assert!(!fb_report.abstract_socket_mitigation.isolated_netns);
        let iso_report = fallback.isolation_report.expect("fallback must record isolation report");
        assert!(!iso_report.isolated_netns);
        assert!(iso_report.fallback_report.is_some());

        // 4) Non-FOD derivations pass through untouched even when fail-closed Pasta mode is active.
        let passthrough =
            wrap_fod_command_with_pasta_if_configured(&non_fod_drv, &mode_fail_closed, &env, &dns, &cmd).unwrap();
        assert!(!passthrough.wrapped_with_pasta);
        assert_eq!(passthrough.command_args, cmd);
        assert!(passthrough.isolation_report.is_none());
        assert!(passthrough.fallback_report.is_none());
    }
}
