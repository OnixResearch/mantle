//! Speculative hybrid racing executor with live in-flight action de-duplication and quorum flip.
//!
//! - [`ExecutionStrategy::HybridRace`] races local execution against remote workers; the loser is
//!   aborted the moment the winner finishes (and a local run that has not started yet because of
//!   the remote head start never starts at all).
//! - [`InFlightActionRegistry`] coalesces N concurrent callers for the same `action_digest` into a
//!   single execution; followers receive [`ExecutionWinner::DedupShared`].
//! - [`ExecutionStrategy::QuorumVerify`] runs on several runners and only accepts an output once
//!   `threshold` *distinct* workers agree on the same `output_blake3` (and, optionally, the same
//!   `sandbox_profile_hash`). Poisoned or divergent outputs fail closed.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use tokio::sync::broadcast;
use tokio::task::JoinSet;

use crate::errors::RunError;

/// Maximum number of runners (local + remote) accepted for one action.
const MAX_RUNNERS_PER_ACTION: usize = 64;

/// How an action should be executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionStrategy {
    /// Run only the local runner.
    LocalOnly,
    /// Race only the remote runners; first valid result wins.
    RemoteOnly,
    /// Start remotes immediately and the local runner after `remote_head_start_ms`.
    HybridRace { remote_head_start_ms: u64 },
    /// Require `threshold` distinct workers to agree on the output.
    QuorumVerify {
        threshold: usize,
        require_matching_sandbox_hash: bool,
    },
}

/// Identity of the action being executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionExecSpec {
    /// Content digest identifying the action (dedup key).
    pub action_digest: String,
    /// Human-readable label (diagnostics only).
    pub label: String,
    /// Sandbox profile hash the action must run under.
    pub sandbox_profile_hash: String,
}

/// Result produced by one runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionExecResult {
    /// Action digest this result answers.
    pub action_digest: String,
    /// Lowercase hex BLAKE3 of `payload`.
    pub output_blake3: String,
    /// Sandbox profile hash the runner actually used.
    pub sandbox_profile_hash: String,
    /// Identity of the worker that produced the result.
    pub worker_id: String,
    /// Wall-clock execution time in milliseconds.
    pub elapsed_ms: u64,
    /// Output bytes.
    pub payload: Vec<u8>,
}

impl ActionExecResult {
    /// Build a result whose `output_blake3` is computed from `payload`.
    #[must_use]
    pub fn new(
        action_digest: impl Into<String>,
        worker_id: impl Into<String>,
        sandbox_profile_hash: impl Into<String>,
        elapsed_ms: u64,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            action_digest: action_digest.into(),
            output_blake3: blake3::hash(&payload).to_hex().to_string(),
            sandbox_profile_hash: sandbox_profile_hash.into(),
            worker_id: worker_id.into(),
            elapsed_ms,
            payload,
        }
    }
}

/// Which execution path produced the accepted result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionWinner {
    /// The local runner won.
    Local,
    /// A remote runner won.
    Remote { worker_id: String },
    /// The caller joined an execution that was already in flight.
    DedupShared { original_winner: Box<ExecutionWinner> },
    /// A quorum of workers agreed.
    Quorum { agreed_workers: Vec<String> },
}

/// Outcome of [`HybridExecutor::execute_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridExecOutcome {
    /// Accepted result.
    pub result: ActionExecResult,
    /// Who produced it.
    pub winner: ExecutionWinner,
    /// Number of runners aborted because they lost.
    pub cancelled_losers: usize,
    /// `true` when this caller shared another caller's in-flight execution.
    pub dedup_coalesced: bool,
}

/// Future returned by an [`ExecRunner`].
pub type ExecFuture = Pin<Box<dyn Future<Output = Result<ActionExecResult, RunError>> + Send + 'static>>;

/// One lazily started runner (local or remote).
pub type ExecRunner = Box<dyn FnOnce() -> ExecFuture + Send + 'static>;

/// Box an async closure into an [`ExecRunner`].
pub fn exec_runner<F, Fut>(f: F) -> ExecRunner
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<ActionExecResult, RunError>> + Send + 'static,
{
    Box::new(move || Box::pin(f()))
}

#[derive(Debug, Clone)]
struct SharedSuccess {
    result: ActionExecResult,
    winner: ExecutionWinner,
    cancelled_losers: usize,
}

type SharedOutcome = Result<SharedSuccess, String>;

enum Join {
    Leader {
        tx: broadcast::Sender<Arc<SharedOutcome>>,
        rx: broadcast::Receiver<Arc<SharedOutcome>>,
    },
    Follower(broadcast::Receiver<Arc<SharedOutcome>>),
}

/// Concurrent registry mapping `action_digest` to its in-flight broadcast channel.
#[derive(Debug, Default)]
pub struct InFlightActionRegistry {
    inflight: Mutex<HashMap<String, broadcast::Sender<Arc<SharedOutcome>>>>,
    dedup_hits: AtomicU64,
    executions_started: AtomicU64,
}

impl InFlightActionRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of callers that were coalesced into an already running execution.
    #[must_use]
    pub fn dedup_hits(&self) -> u64 {
        self.dedup_hits.load(Ordering::SeqCst)
    }

    /// Number of distinct executions actually started (leaders).
    #[must_use]
    pub fn executions_started(&self) -> u64 {
        self.executions_started.load(Ordering::SeqCst)
    }

    /// Number of actions currently in flight.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.inflight.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    fn join_or_lead(&self, digest: &str) -> Join {
        let mut map = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = map.get(digest) {
            self.dedup_hits.fetch_add(1, Ordering::SeqCst);
            return Join::Follower(tx.subscribe());
        }
        let (tx, rx) = broadcast::channel(1);
        map.insert(digest.to_string(), tx.clone());
        self.executions_started.fetch_add(1, Ordering::SeqCst);
        Join::Leader { tx, rx }
    }

    fn remove(&self, digest: &str) {
        self.inflight.lock().unwrap_or_else(PoisonError::into_inner).remove(digest);
    }
}

struct EntryGuard {
    registry: Arc<InFlightActionRegistry>,
    digest: String,
}

impl Drop for EntryGuard {
    fn drop(&mut self) {
        self.registry.remove(&self.digest);
    }
}

/// Hybrid racing / quorum executor with live in-flight de-duplication.
#[derive(Debug, Clone, Default)]
pub struct HybridExecutor {
    registry: Arc<InFlightActionRegistry>,
}

impl HybridExecutor {
    /// Create an executor with a fresh registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an executor sharing an existing registry.
    #[must_use]
    pub fn with_registry(registry: Arc<InFlightActionRegistry>) -> Self {
        Self { registry }
    }

    /// The in-flight registry (for metrics).
    #[must_use]
    pub fn registry(&self) -> &Arc<InFlightActionRegistry> {
        &self.registry
    }

    /// Execute `spec` according to `strategy`, coalescing concurrent callers on the same digest.
    pub async fn execute_action(
        &self,
        spec: &ActionExecSpec,
        strategy: &ExecutionStrategy,
        local_fn: Option<ExecRunner>,
        remote_fns: Vec<ExecRunner>,
    ) -> Result<HybridExecOutcome, RunError> {
        let (mut rx, coalesced) = match self.registry.join_or_lead(&spec.action_digest) {
            Join::Follower(rx) => (rx, true),
            Join::Leader { tx, rx } => {
                let guard = EntryGuard {
                    registry: Arc::clone(&self.registry),
                    digest: spec.action_digest.clone(),
                };
                let spec = spec.clone();
                let strategy = strategy.clone();
                // Detached so that dropping the leading caller never cancels followers.
                tokio::spawn(async move {
                    let outcome = run_strategy(&spec, &strategy, local_fn, remote_fns).await;
                    let shared: SharedOutcome = outcome.map_err(|err| err.message().to_string());
                    drop(guard);
                    let _ = tx.send(Arc::new(shared));
                });
                (rx, false)
            }
        };
        let shared = rx.recv().await.map_err(|err| {
            RunError::Build(format!(
                "in-flight execution of action {} ended without a result: {err}",
                spec.action_digest
            ))
        })?;
        match shared.as_ref() {
            Ok(success) if coalesced => Ok(HybridExecOutcome {
                result: success.result.clone(),
                winner: ExecutionWinner::DedupShared {
                    original_winner: Box::new(success.winner.clone()),
                },
                cancelled_losers: 0,
                dedup_coalesced: true,
            }),
            Ok(success) => Ok(HybridExecOutcome {
                result: success.result.clone(),
                winner: success.winner.clone(),
                cancelled_losers: success.cancelled_losers,
                dedup_coalesced: false,
            }),
            Err(message) => Err(RunError::Build(message.clone())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Local,
    Remote,
}

struct Planned {
    origin: Origin,
    delay: Duration,
    runner: ExecRunner,
}

fn spawn_planned(set: &mut JoinSet<(Origin, Result<ActionExecResult, RunError>)>, planned: Planned) {
    set.spawn(async move {
        if !planned.delay.is_zero() {
            tokio::time::sleep(planned.delay).await;
        }
        let result = (planned.runner)().await;
        (planned.origin, result)
    });
}

/// Abort every remaining task and wait until each future has actually been dropped.
async fn cancel_rest(set: &mut JoinSet<(Origin, Result<ActionExecResult, RunError>)>) -> usize {
    let remaining = set.len();
    set.abort_all();
    while set.join_next().await.is_some() {}
    remaining
}

fn winner_for(origin: Origin, result: &ActionExecResult) -> ExecutionWinner {
    match origin {
        Origin::Local => ExecutionWinner::Local,
        Origin::Remote => ExecutionWinner::Remote {
            worker_id: result.worker_id.clone(),
        },
    }
}

fn check_digest(spec: &ActionExecSpec, result: &ActionExecResult) -> Result<(), String> {
    if result.action_digest == spec.action_digest {
        Ok(())
    } else {
        Err(format!(
            "worker '{}' answered action '{}' instead of '{}'",
            result.worker_id, result.action_digest, spec.action_digest
        ))
    }
}

fn check_payload_integrity(result: &ActionExecResult) -> Result<(), String> {
    if result.payload.is_empty() {
        return Ok(());
    }
    let actual = blake3::hash(&result.payload).to_hex().to_string();
    if actual == result.output_blake3 {
        Ok(())
    } else {
        Err(format!(
            "worker '{}' output integrity failure: claimed blake3 {} but payload hashes to {}",
            result.worker_id, result.output_blake3, actual
        ))
    }
}

async fn run_strategy(
    spec: &ActionExecSpec,
    strategy: &ExecutionStrategy,
    local_fn: Option<ExecRunner>,
    remote_fns: Vec<ExecRunner>,
) -> Result<SharedSuccess, RunError> {
    let runner_count = remote_fns.len() + usize::from(local_fn.is_some());
    if runner_count > MAX_RUNNERS_PER_ACTION {
        return Err(RunError::Build(format!(
            "action {} has {runner_count} runners, exceeding the limit of {MAX_RUNNERS_PER_ACTION}",
            spec.action_digest
        )));
    }
    let mut plan: Vec<Planned> = Vec::with_capacity(runner_count);
    match strategy {
        ExecutionStrategy::LocalOnly => {
            let runner = local_fn.ok_or_else(|| {
                RunError::Build(format!("LocalOnly action {} has no local runner", spec.action_digest))
            })?;
            plan.push(Planned { origin: Origin::Local, delay: Duration::ZERO, runner });
        }
        ExecutionStrategy::RemoteOnly => {
            plan.extend(remote_fns.into_iter().map(|runner| Planned {
                origin: Origin::Remote,
                delay: Duration::ZERO,
                runner,
            }));
        }
        ExecutionStrategy::HybridRace { remote_head_start_ms } => {
            plan.extend(remote_fns.into_iter().map(|runner| Planned {
                origin: Origin::Remote,
                delay: Duration::ZERO,
                runner,
            }));
            if let Some(runner) = local_fn {
                let delay = if plan.is_empty() {
                    Duration::ZERO
                } else {
                    Duration::from_millis(*remote_head_start_ms)
                };
                plan.push(Planned { origin: Origin::Local, delay, runner });
            }
        }
        ExecutionStrategy::QuorumVerify { threshold, .. } => {
            if *threshold == 0 {
                return Err(RunError::Build("QuorumVerify threshold must be >= 1".to_string()));
            }
            if runner_count < *threshold {
                return Err(RunError::Build(format!(
                    "QuorumVerify for action {} needs {threshold} runners but only {runner_count} supplied",
                    spec.action_digest
                )));
            }
            plan.extend(local_fn.map(|runner| Planned {
                origin: Origin::Local,
                delay: Duration::ZERO,
                runner,
            }));
            plan.extend(remote_fns.into_iter().map(|runner| Planned {
                origin: Origin::Remote,
                delay: Duration::ZERO,
                runner,
            }));
        }
    }
    if plan.is_empty() {
        return Err(RunError::Build(format!(
            "action {} has no runner for strategy {strategy:?}",
            spec.action_digest
        )));
    }
    let mut set = JoinSet::new();
    for planned in plan {
        spawn_planned(&mut set, planned);
    }
    match strategy {
        ExecutionStrategy::QuorumVerify {
            threshold,
            require_matching_sandbox_hash,
        } => run_quorum(spec, &mut set, *threshold, *require_matching_sandbox_hash).await,
        _ => run_first_success(spec, &mut set).await,
    }
}

async fn run_first_success(
    spec: &ActionExecSpec,
    set: &mut JoinSet<(Origin, Result<ActionExecResult, RunError>)>,
) -> Result<SharedSuccess, RunError> {
    let mut errors: Vec<String> = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((origin, Ok(result))) => {
                if let Err(reason) = check_digest(spec, &result) {
                    errors.push(reason);
                    continue;
                }
                let cancelled_losers = cancel_rest(set).await;
                return Ok(SharedSuccess {
                    winner: winner_for(origin, &result),
                    result,
                    cancelled_losers,
                });
            }
            Ok((origin, Err(err))) => errors.push(format!("{origin:?} runner failed: {}", err.message())),
            Err(join_err) => errors.push(format!("runner task aborted: {join_err}")),
        }
    }
    Err(RunError::Build(format!(
        "all runners failed for action {}: {}",
        spec.action_digest,
        errors.join("; ")
    )))
}

async fn run_quorum(
    spec: &ActionExecSpec,
    set: &mut JoinSet<(Origin, Result<ActionExecResult, RunError>)>,
    threshold: usize,
    require_matching_sandbox_hash: bool,
) -> Result<SharedSuccess, RunError> {
    // key -> (distinct workers in completion order, first result)
    type GroupKey = (String, Option<String>);
    let mut groups: Vec<(GroupKey, Vec<String>, ActionExecResult)> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    while let Some(joined) = set.join_next().await {
        let result = match joined {
            Ok((_, Ok(result))) => result,
            Ok((origin, Err(err))) => {
                rejected.push(format!("{origin:?} runner failed: {}", err.message()));
                continue;
            }
            Err(join_err) => {
                rejected.push(format!("runner task aborted: {join_err}"));
                continue;
            }
        };
        if let Err(reason) = check_digest(spec, &result).and_then(|()| check_payload_integrity(&result)) {
            rejected.push(reason);
            continue;
        }
        let key: GroupKey = (
            result.output_blake3.clone(),
            require_matching_sandbox_hash.then(|| result.sandbox_profile_hash.clone()),
        );
        let idx = match groups.iter().position(|(k, _, _)| *k == key) {
            Some(idx) => idx,
            None => {
                groups.push((key, Vec::new(), result.clone()));
                groups.len() - 1
            }
        };
        let workers = &mut groups[idx].1;
        if !workers.contains(&result.worker_id) {
            workers.push(result.worker_id.clone());
        }
        if workers.len() >= threshold {
            let agreed_workers = workers.clone();
            let accepted = groups[idx].2.clone();
            let cancelled_losers = cancel_rest(set).await;
            return Ok(SharedSuccess {
                result: accepted,
                winner: ExecutionWinner::Quorum { agreed_workers },
                cancelled_losers,
            });
        }
    }
    let summary: Vec<String> = groups
        .iter()
        .map(|((hash, sandbox), workers, _)| {
            format!(
                "output {hash}{} from [{}]",
                sandbox.as_ref().map(|s| format!(" sandbox {s}")).unwrap_or_default(),
                workers.join(",")
            )
        })
        .collect();
    let distinct: BTreeSet<&String> = groups.iter().map(|(k, _, _)| &k.0).collect();
    let divergent = if distinct.len() > 1 || (require_matching_sandbox_hash && groups.len() > 1) {
        "divergent or poisoned outputs detected"
    } else {
        "insufficient agreeing workers"
    };
    Err(RunError::Build(format!(
        "quorum of {threshold} not reached for action {} ({divergent}): [{}]; rejected: [{}]",
        spec.action_digest,
        summary.join(" | "),
        rejected.join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    const DIGEST: &str = "sha256:action-0001";
    const SANDBOX: &str = "sbx-aaaa";

    fn spec() -> ActionExecSpec {
        ActionExecSpec {
            action_digest: DIGEST.to_string(),
            label: "unit".to_string(),
            sandbox_profile_hash: SANDBOX.to_string(),
        }
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn runner(
        worker: &str,
        sandbox: &str,
        payload: &[u8],
        delay_ms: u64,
        dropped: Option<Arc<AtomicBool>>,
    ) -> ExecRunner {
        let worker = worker.to_string();
        let sandbox = sandbox.to_string();
        let payload = payload.to_vec();
        exec_runner(move || async move {
            let _flag = dropped.map(DropFlag);
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            Ok(ActionExecResult::new(DIGEST, worker, sandbox, delay_ms, payload))
        })
    }

    #[tokio::test]
    async fn faster_remote_beats_slow_local_and_cancels_local() {
        let exec = HybridExecutor::new();
        let local_dropped = Arc::new(AtomicBool::new(false));
        let out = exec
            .execute_action(
                &spec(),
                &ExecutionStrategy::HybridRace { remote_head_start_ms: 0 },
                Some(runner("local", SANDBOX, b"out", 5_000, Some(Arc::clone(&local_dropped)))),
                vec![runner("aspen1", SANDBOX, b"out", 20, None)],
            )
            .await
            .expect("hybrid race");
        assert_eq!(out.winner, ExecutionWinner::Remote { worker_id: "aspen1".into() });
        assert_eq!(out.cancelled_losers, 1);
        assert!(!out.dedup_coalesced);
        assert!(local_dropped.load(Ordering::SeqCst), "slow local future must be dropped");
        assert_eq!(exec.registry().in_flight(), 0);
    }

    #[tokio::test]
    async fn faster_local_beats_slow_remote_and_cancels_remote() {
        let exec = HybridExecutor::new();
        let remote_dropped = Arc::new(AtomicBool::new(false));
        let out = exec
            .execute_action(
                &spec(),
                &ExecutionStrategy::HybridRace { remote_head_start_ms: 0 },
                Some(runner("local", SANDBOX, b"out", 20, None)),
                vec![runner("aspen1", SANDBOX, b"out", 5_000, Some(Arc::clone(&remote_dropped)))],
            )
            .await
            .expect("hybrid race");
        assert_eq!(out.winner, ExecutionWinner::Local);
        assert_eq!(out.cancelled_losers, 1);
        assert!(remote_dropped.load(Ordering::SeqCst), "slow remote future must be dropped");
    }

    #[tokio::test]
    async fn remote_head_start_prevents_local_from_ever_starting() {
        let exec = HybridExecutor::new();
        let local_started = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&local_started);
        let local = exec_runner(move || async move {
            flag.store(true, Ordering::SeqCst);
            Ok(ActionExecResult::new(DIGEST, "local", SANDBOX, 0, b"x".to_vec()))
        });
        let out = exec
            .execute_action(
                &spec(),
                &ExecutionStrategy::HybridRace { remote_head_start_ms: 2_000 },
                Some(local),
                vec![runner("aspen1", SANDBOX, b"x", 10, None)],
            )
            .await
            .expect("race");
        assert!(matches!(out.winner, ExecutionWinner::Remote { .. }));
        assert_eq!(out.cancelled_losers, 1);
        assert!(!local_started.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn hybrid_race_survives_one_failing_runner() {
        let exec = HybridExecutor::new();
        let failing = exec_runner(|| async { Err(RunError::Build("remote down".into())) });
        let out = exec
            .execute_action(
                &spec(),
                &ExecutionStrategy::HybridRace { remote_head_start_ms: 0 },
                Some(runner("local", SANDBOX, b"ok", 30, None)),
                vec![failing],
            )
            .await
            .expect("local should win after remote failure");
        assert_eq!(out.winner, ExecutionWinner::Local);
        assert_eq!(out.cancelled_losers, 0);
    }

    #[tokio::test]
    async fn all_runners_failing_is_an_error() {
        let exec = HybridExecutor::new();
        let err = exec
            .execute_action(
                &spec(),
                &ExecutionStrategy::RemoteOnly,
                None,
                vec![exec_runner(|| async { Err(RunError::Build("boom".into())) })],
            )
            .await
            .expect_err("must fail");
        assert!(err.message().contains("all runners failed"), "{}", err.message());
        assert_eq!(exec.registry().in_flight(), 0);
    }

    #[tokio::test]
    async fn local_only_and_missing_runner() {
        let exec = HybridExecutor::new();
        let out = exec
            .execute_action(
                &spec(),
                &ExecutionStrategy::LocalOnly,
                Some(runner("local", SANDBOX, b"l", 1, None)),
                vec![],
            )
            .await
            .expect("local only");
        assert_eq!(out.winner, ExecutionWinner::Local);
        let err = exec
            .execute_action(&spec(), &ExecutionStrategy::LocalOnly, None, vec![])
            .await
            .expect_err("no local runner");
        assert!(err.message().contains("no local runner"));
    }

    #[tokio::test]
    async fn five_concurrent_callers_execute_exactly_one_build() {
        let exec = Arc::new(HybridExecutor::new());
        let builds = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let exec = Arc::clone(&exec);
            let builds = Arc::clone(&builds);
            handles.push(tokio::spawn(async move {
                let local = exec_runner(move || async move {
                    builds.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(ActionExecResult::new(DIGEST, "local", SANDBOX, 200, b"built".to_vec()))
                });
                exec.execute_action(&spec(), &ExecutionStrategy::LocalOnly, Some(local), vec![])
                    .await
            }));
        }
        let mut outcomes = Vec::new();
        for handle in handles {
            outcomes.push(handle.await.expect("join").expect("outcome"));
        }
        assert_eq!(builds.load(Ordering::SeqCst), 1, "exactly one real execution");
        assert_eq!(outcomes.iter().filter(|o| o.dedup_coalesced).count(), 4);
        assert_eq!(outcomes.iter().filter(|o| !o.dedup_coalesced).count(), 1);
        for o in &outcomes {
            assert_eq!(o.result.payload, b"built");
            if o.dedup_coalesced {
                assert_eq!(
                    o.winner,
                    ExecutionWinner::DedupShared { original_winner: Box::new(ExecutionWinner::Local) }
                );
            }
        }
        assert_eq!(exec.registry().dedup_hits(), 4);
        assert_eq!(exec.registry().executions_started(), 1);
        assert_eq!(exec.registry().in_flight(), 0);
    }

    #[tokio::test]
    async fn dedup_shares_errors_and_then_allows_fresh_execution() {
        let exec = Arc::new(HybridExecutor::new());
        let mut handles = Vec::new();
        for _ in 0..3 {
            let exec = Arc::clone(&exec);
            handles.push(tokio::spawn(async move {
                let local = exec_runner(|| async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Err(RunError::Build("compile error".into()))
                });
                exec.execute_action(&spec(), &ExecutionStrategy::LocalOnly, Some(local), vec![])
                    .await
            }));
        }
        for handle in handles {
            assert!(handle.await.expect("join").is_err());
        }
        let out = exec
            .execute_action(
                &spec(),
                &ExecutionStrategy::LocalOnly,
                Some(runner("local", SANDBOX, b"retry", 1, None)),
                vec![],
            )
            .await
            .expect("fresh execution after completion");
        assert!(!out.dedup_coalesced);
    }

    fn quorum(threshold: usize, sandbox: bool) -> ExecutionStrategy {
        ExecutionStrategy::QuorumVerify {
            threshold,
            require_matching_sandbox_hash: sandbox,
        }
    }

    #[tokio::test]
    async fn quorum_accepts_two_matching_peers() {
        let exec = HybridExecutor::new();
        let out = exec
            .execute_action(
                &spec(),
                &quorum(2, true),
                None,
                vec![
                    runner("p1", SANDBOX, b"same", 10, None),
                    runner("p2", SANDBOX, b"same", 20, None),
                ],
            )
            .await
            .expect("quorum");
        assert_eq!(
            out.winner,
            ExecutionWinner::Quorum { agreed_workers: vec!["p1".into(), "p2".into()] }
        );
        assert_eq!(out.result.payload, b"same");
        assert_eq!(out.cancelled_losers, 0);
    }

    #[tokio::test]
    async fn quorum_rejects_poisoned_peer_output() {
        let exec = HybridExecutor::new();
        let err = exec
            .execute_action(
                &spec(),
                &quorum(2, true),
                None,
                vec![
                    runner("honest", SANDBOX, b"good", 10, None),
                    runner("poisoned", SANDBOX, b"EVIL", 10, None),
                ],
            )
            .await
            .expect_err("poisoned output must be rejected");
        assert!(err.message().contains("quorum of 2 not reached"), "{}", err.message());
        assert!(err.message().contains("poisoned"), "{}", err.message());
    }

    #[tokio::test]
    async fn quorum_rejects_mismatched_sandbox_hash_only_when_required() {
        let exec = HybridExecutor::new();
        let runners = || {
            vec![
                runner("p1", "sbx-aaaa", b"same", 10, None),
                runner("p2", "sbx-bbbb", b"same", 10, None),
            ]
        };
        let err = exec
            .execute_action(&spec(), &quorum(2, true), None, runners())
            .await
            .expect_err("mismatched sandbox hash");
        assert!(err.message().contains("quorum of 2 not reached"), "{}", err.message());
        let out = exec
            .execute_action(&spec(), &quorum(2, false), None, runners())
            .await
            .expect("sandbox hash not required");
        assert!(matches!(out.winner, ExecutionWinner::Quorum { .. }));
    }

    #[tokio::test]
    async fn quorum_ignores_one_poisoned_peer_in_three_and_cancels_stragglers() {
        let exec = HybridExecutor::new();
        let dropped = Arc::new(AtomicBool::new(false));
        let out = exec
            .execute_action(
                &spec(),
                &quorum(2, true),
                Some(runner("local", SANDBOX, b"good", 5, None)),
                vec![
                    runner("poisoned", SANDBOX, b"EVIL", 1, None),
                    runner("p2", SANDBOX, b"good", 10, None),
                    runner("slow", SANDBOX, b"good", 5_000, Some(Arc::clone(&dropped))),
                ],
            )
            .await
            .expect("2 of 4 agree");
        assert_eq!(out.result.payload, b"good");
        assert_eq!(out.cancelled_losers, 1);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn quorum_rejects_forged_hash_duplicate_workers_and_bad_thresholds() {
        let exec = HybridExecutor::new();
        // Forged claim: output_blake3 does not match payload.
        let forged = exec_runner(|| async {
            let mut r = ActionExecResult::new(DIGEST, "forger", SANDBOX, 1, b"evil".to_vec());
            r.output_blake3 = blake3::hash(b"good").to_hex().to_string();
            Ok(r)
        });
        let err = exec
            .execute_action(
                &spec(),
                &quorum(2, true),
                None,
                vec![runner("p1", SANDBOX, b"good", 1, None), forged],
            )
            .await
            .expect_err("forged hash");
        assert!(err.message().contains("integrity failure"), "{}", err.message());
        // Same worker id twice must not count as two votes.
        let err = exec
            .execute_action(
                &spec(),
                &quorum(2, true),
                None,
                vec![
                    runner("sybil", SANDBOX, b"good", 1, None),
                    runner("sybil", SANDBOX, b"good", 1, None),
                ],
            )
            .await
            .expect_err("sybil");
        assert!(err.message().contains("quorum of 2 not reached"));
        let err = exec
            .execute_action(&spec(), &quorum(3, true), None, vec![runner("p1", SANDBOX, b"g", 1, None)])
            .await
            .expect_err("too few runners");
        assert!(err.message().contains("needs 3 runners"));
        let err = exec
            .execute_action(&spec(), &quorum(0, true), None, vec![])
            .await
            .expect_err("zero threshold");
        assert!(err.message().contains("threshold must be >= 1"));
    }

    #[test]
    fn strategy_and_result_serde_roundtrip() {
        let strategy = quorum(2, true);
        let json = serde_json::to_string(&strategy).expect("serialize");
        assert_eq!(serde_json::from_str::<ExecutionStrategy>(&json).expect("de"), strategy);
        let result = ActionExecResult::new(DIGEST, "w", SANDBOX, 3, b"abc".to_vec());
        let json = serde_json::to_string(&result).expect("serialize");
        assert_eq!(serde_json::from_str::<ActionExecResult>(&json).expect("de"), result);
    }
}
