#![forbid(unsafe_code)]

//! Watch-mode worker orchestration and incremental root replacement.

use super::*;

/// A complete replacement of the currently selected watched roots.
#[derive(Debug)]
pub struct WatchWorkerUpdate {
    pub generation: u64,
    pub roots: Vec<EvalMessage>,
}

/// CandidateReady proves stale teardown; only a matching commit token authorizes dispatch.
#[derive(Debug)]
pub enum WatchWorkerEvent {
    CandidateReady {
        generation: u64,
        commit: oneshot::Sender<()>,
    },
    /// Capacity or input policy failed before any live goal was mutated.
    Rejected {
        generation: u64,
    },
    PendingCancellation {
        generation: u64,
        stale: Vec<String>,
    },
    Settled {
        generation: u64,
        outcomes: Vec<BuildOutcome>,
        failed: Vec<FailedGoal>,
        source_generation_paths: Vec<StorePath<String>>,
    },
}

pub(super) const WATCH_CANCELLATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
pub(super) const WATCH_COMMIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) struct WatchPending {
    pub(super) generation: u64,
    pub(super) stale: Vec<String>,
    pub(super) deadline: tokio::time::Instant,
    pub(super) reported: bool,
}

impl Worker {
    pub(super) fn watch_deadline_after(duration: std::time::Duration) -> tokio::time::Instant {
        tokio::time::Instant::now() + duration
    }
    /// Run consecutive complete root selections against the same goal registry.
    /// CandidateReady follows observed stale teardown; dispatch follows its matching commit token.
    pub async fn run_watch<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        updates: &mut mpsc::Receiver<WatchWorkerUpdate>,
        events: &mpsc::Sender<WatchWorkerEvent>,
    ) -> Result<WorkerResult, Error>
    where
        BServ: BuildService + 'static,
    {
        if self.build_cancellations.is_some() {
            return Err(Error::Store("watch worker is already running".to_string()));
        }
        let max_jobs = usize::try_from(self.max_jobs)
            .map_err(|_| Error::Store("watch job capacity exceeds platform limit".to_string()))?;
        self.build_cancellations = Some(HashMap::new());
        self.is_watch_active = true;
        let mut outcomes = Vec::new();
        let mut all_outcomes = Vec::new();
        let mut failed = Vec::new();
        let mut native_dynamic_plans = Vec::new();
        let mut state = WorkerLoopState {
            sem: Arc::new(Semaphore::new(max_jobs)),
            join_set: JoinSet::new(),
            pending_meta: HashMap::new(),
            outcomes: &mut outcomes,
            all_outcomes: &mut all_outcomes,
            failed: &mut failed,
            native_dynamic_plans: &mut native_dynamic_plans,
            completed_count: 0,
        };
        let result = self.watch_loop(builder, known_paths, updates, events, &mut state).await;
        if result.is_err() {
            // An error must not drop cancellable JoinSet futures: a fetch owner
            // or sandbox may still be executing after the coordinator fails.
            let mut stale: Vec<_> = state.pending_meta.keys().cloned().collect();
            stale.sort_unstable();
            self.watch_request_cancellation(&stale);
            while let Some(join) = state.join_set.join_next().await {
                if let Err(error) = self.watch_join(join, &stale, builder, known_paths, &mut state).await {
                    tracing::error!(%error, "watch task lost during error drain");
                    // Other owned tasks must still observe teardown.
                }
            }
        }
        self.drain_live_cpu_diagnostics();
        result?;
        if !state.pending_meta.is_empty() || !state.join_set.is_empty() {
            return Err(Error::Store("watch teardown is not observed".to_string()));
        }
        self.build_cancellations = None;
        self.is_watch_active = false;
        self.drain_live_cpu_diagnostics();
        let bindings = self.final_binding_reports(known_paths)?;
        Ok(finish_worker_result(
            outcomes,
            all_outcomes,
            failed,
            native_dynamic_plans,
            bindings,
            std::mem::take(&mut self.priority_decisions),
            self.waiter_notifications,
        ))
    }

    pub(super) fn watch_request_cancellation(&mut self, stale: &[String]) {
        self.drain_live_cpu_diagnostics();
        for key in stale {
            self.retire_live_cpu_attempt(key, crate::live_cpu::LiveCpuRetirementReason::Cancelled);
        }
        if let Some(senders) = self.build_cancellations.as_ref() {
            for key in stale {
                let Some(sender) = senders.get(key) else {
                    continue;
                };
                if sender.send(true).is_err() {
                    // The receiver has completed; JoinSet still owns teardown observation.
                    debug!(goal = %key, "watch cancellation receiver already closed");
                }
            }
        }
    }

    pub(super) fn watch_preflight_update(
        &self,
        update: &WatchWorkerUpdate,
        known_paths: &DerivationRegistry,
    ) -> Result<(), Error> {
        // Reject capacity and missing-dependency errors before mutating any
        // previously admitted goal. A near-capacity replacement may need its
        // old generation drained first; never partially admit it.
        let prefix = known_paths.store_dir();
        let mut incoming: BTreeMap<String, &PendingRegistryEntry> = BTreeMap::new();
        let mut new_metadata = BTreeSet::new();
        for message in &update.roots {
            for entry in &message.new_entries {
                let (path, hdm, derivation, content_addressed, dynamic_plan_outputs, _) = entry;
                let key = path.to_absolute_path_with_prefix(prefix);
                if let Some(previous) = incoming.insert(key.clone(), entry)
                    && previous != entry
                {
                    return Err(Error::Store(format!("watch incoming derivation identity collision: {key}")));
                }
                if let Some(existing) = known_paths.get_by_drv_path(&key) {
                    let is_same_derivation =
                        existing.hash_derivation_modulo == *hdm && existing.derivation.as_ref() == derivation;
                    let is_same_policy = existing.content_addressed == *content_addressed
                        && existing.dynamic_plan_outputs == *dynamic_plan_outputs;
                    if !is_same_derivation || !is_same_policy {
                        return Err(Error::Store(format!("watch incoming registered derivation changed: {key}")));
                    }
                } else {
                    new_metadata.insert(key);
                }
            }
        }
        let new_metadata_count = u32::try_from(new_metadata.len())
            .map_err(|_| Error::Store("watch incoming derivation registry capacity exceeded".to_string()))?;
        if known_paths.len().checked_add(new_metadata_count).is_none_or(|count| count > MAX_ENTRIES) {
            return Err(Error::Store("watch incoming derivation registry capacity exceeded".to_string()));
        }
        let mut reachable: BTreeSet<String> =
            self.registry.iter().map(|(_, goal)| goal.drv_path.to_absolute_path_with_prefix(prefix)).collect();
        let mut visited = BTreeSet::new();
        let mut queue: VecDeque<_> =
            update.roots.iter().map(|message| message.drv_path.to_absolute_path_with_prefix(prefix)).collect();
        while let Some(path) = queue.pop_front() {
            reachable.insert(path.clone());
            if u32::try_from(reachable.len()).map_or(true, |count| count > MAX_GOALS) {
                return Err(Error::Store("watch incoming live goal capacity exceeded".to_string()));
            }
            if !visited.insert(path.clone()) {
                continue;
            }
            let derivation = incoming
                .get(&path)
                .map(|entry| &entry.2)
                .or_else(|| known_paths.get_by_drv_path(&path).map(|entry| entry.derivation.as_ref()))
                .ok_or_else(|| Error::Store(format!("watch incoming derivation missing: {path}")))?;
            if let Some(raw_bindings) = derivation.environment.get(PLAN_OUTPUT_BINDINGS_ENV_KEY) {
                let records = decode_binding_records(raw_bindings.as_ref(), prefix)
                    .map_err(|kind| Error::Store(format!("{}: invalid watched static input", kind.as_str())))?;
                if records.is_empty() {
                    return Err(Error::Store("plan-output-invalid: empty watched binding list".to_string()));
                }
            }
            for (dependency, selected_outputs) in &derivation.input_derivations {
                let dep_path = dependency.to_absolute_path_with_prefix(prefix);
                let dep_derivation = incoming
                    .get(&dep_path)
                    .map(|entry| &entry.2)
                    .or_else(|| known_paths.get_by_drv_path(&dep_path).map(|entry| entry.derivation.as_ref()))
                    .ok_or_else(|| Error::Store(format!("watch incoming derivation missing: {dep_path}")))?;
                let _ = validate_output_selection(dependency.name(), dep_derivation, Some(selected_outputs))?;
                queue.push_back(dep_path);
            }
        }
        Ok(())
    }

    pub(super) fn watch_begin_update(
        &mut self,
        update: WatchWorkerUpdate,
        known_paths: &mut DerivationRegistry,
    ) -> Result<WatchPending, Error> {
        // The watch loop preflights the complete generation before entering
        // this mutating phase; rejection must not cancel admitted work.
        let generation = update.generation;
        let keep: BTreeSet<_> = update.roots.iter().map(|root| root.drv_path.to_absolute_path()).collect();
        for root in update.roots {
            self.accept_eval_message(root, known_paths)?;
        }
        let stale = self.registry.watch_retract_roots(&keep)?;
        self.watch_request_cancellation(&stale);
        Ok(WatchPending {
            generation,
            stale,
            deadline: Self::watch_deadline_after(WATCH_CANCELLATION_DEADLINE),
            reported: false,
        })
    }

    pub(super) fn watch_finish_retraction<BServ>(
        &mut self,
        stale: &[String],
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        if stale.iter().any(|key| state.pending_meta.contains_key(key)) {
            return Err(Error::Store("watch stale task has not observed teardown".to_string()));
        }
        self.registry.watch_remove_stale(stale)?;
        let keys: BTreeSet<_> = stale.iter().collect();
        state.native_dynamic_plans.retain(|report| !keys.contains(&report.producer_key));
        let stale_hashes: BTreeSet<_> = stale.iter().map(|key| redacted_goal_identity(key)).collect();
        self.priority_decisions.retain(|row| !stale_hashes.contains(&row.selected_goal_key_blake3));
        self.ready_goals.retain(|key, _| !keys.contains(key));
        self.goal_preferences.retain(|key, _| !keys.contains(key));
        self.plan_output_bindings.retain(|key, _| !keys.contains(key));
        self.native_plan_binding_facts.retain(|(key, _), _| !keys.contains(key));
        self.pressure_cache.retain(|key, _| !keys.contains(key));
        self.pressure_dirty_goals.retain(|key| !keys.contains(key));
        state.outcomes.retain(|outcome| !keys.contains(&outcome.drv_path.to_absolute_path()));
        state.all_outcomes.retain(|outcome| !keys.contains(&outcome.drv_path.to_absolute_path()));
        state.failed.retain(|failure| !keys.contains(&failure.drv_key));
        self.late_roots.retain(|key| !keys.contains(key));
        self.dependency_failures.retain(|key, _| !keys.contains(key));
        self.dependency_failure_logs.retain(|key, _| !keys.contains(key));
        self.goal_demands.retain(|key, _| !keys.contains(key));
        self.satisfied_outputs.retain(|key, _| !keys.contains(key));
        self.deferred_root_keys.retain(|key| !keys.contains(key));
        self.pending_preflight_roots.retain(|key| !keys.contains(key));
        self.pressure_dirty_goals.extend(self.registry.iter().map(|(key, _)| key.to_owned()));
        self.watch_retain_metadata(builder, known_paths)?;
        Ok(())
    }

    pub(super) fn watch_retain_metadata<BServ>(
        &self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let prefix = known_paths.store_dir();
        let mut pending: VecDeque<String> =
            self.registry.iter().map(|(_, goal)| goal.drv_path.to_absolute_path_with_prefix(prefix)).collect();
        for fact in self.native_plan_binding_facts.values() {
            if let NativePlanBindingFact::Accepted(accepted) = fact {
                pending
                    .extend(accepted.registered_units.values().map(|path| path.to_absolute_path_with_prefix(prefix)));
            }
        }
        for bindings in self.plan_output_bindings.values() {
            pending.extend(bindings.iter().filter_map(|binding| {
                binding.root.as_ref().map(|root| root.drv_path.to_absolute_path_with_prefix(prefix))
            }));
        }
        let mut live = BTreeSet::new();
        let mut sources = BTreeSet::new();
        while let Some(path) = pending.pop_front() {
            if !live.insert(path.clone()) {
                continue;
            }
            if u32::try_from(live.len()).map_or(true, |count| count > MAX_GOALS) {
                return Err(Error::Store("watch retained metadata exceeds goal limit".to_string()));
            }
            let entry = known_paths
                .get_by_drv_path(&path)
                .ok_or_else(|| Error::Store(format!("watch retained derivation missing: {path}")))?;
            for derivation in std::iter::once(entry.derivation.as_ref()).chain(entry.resolved_derivation.as_deref()) {
                sources.extend(derivation.input_sources.iter().cloned());
                pending.extend(
                    derivation
                        .input_derivations
                        .keys()
                        .map(|dependency| dependency.to_absolute_path_with_prefix(prefix)),
                );
            }
        }
        known_paths.retain_watch_derivations(&live)?;
        builder.retain_watch_source_generation_paths(&sources);
        Ok(())
    }

    pub(super) async fn watch_join<BServ>(
        &mut self,
        join: Result<BuildTaskOutput, tokio::task::JoinError>,
        stale: &[String],
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let key = match &join {
            Ok((key, _)) => key,
            Err(error) => {
                // No success or admission is possible after a lost task; the
                // surrounding loop drains other owned tasks before returning.
                return Err(Error::Store(format!("watch task lost without teardown proof: {error}")));
            }
        };
        debug_assert!(stale.windows(2).all(|pair| pair[0] <= pair[1]), "watch_join stale list must be sorted");
        let is_stale = stale.binary_search(key).is_ok();
        if let Some(senders) = self.build_cancellations.as_mut() {
            senders.remove(key);
        }
        if is_stale {
            self.retire_live_cpu_attempt(key, crate::live_cpu::LiveCpuRetirementReason::Cancelled);
            state.pending_meta.remove(key);
            if let Some(trace) = self.causal_trace.as_mut() {
                trace.cancelled(key);
                trace.cleaned_up(key);
            }
        } else {
            self.process_join_result(join, builder, known_paths, state).await?;
        }
        state.completed_count = state.completed_count.saturating_add(1);
        Ok(())
    }

    pub(super) async fn watch_emit(
        events: &mpsc::Sender<WatchWorkerEvent>,
        event: WatchWorkerEvent,
    ) -> Result<(), Error> {
        events.send(event).await.map_err(|_| Error::Store("watch event receiver closed".to_string()))
    }

    pub(super) async fn watch_loop<BServ>(
        &mut self,
        builder: &mut Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        updates: &mut mpsc::Receiver<WatchWorkerUpdate>,
        events: &mpsc::Sender<WatchWorkerEvent>,
        state: &mut WorkerLoopState<'_>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let mut pending: Option<WatchPending> = None;
        let mut queued: Option<WatchWorkerUpdate> = None;
        // Staged goals cannot dispatch until the shell acknowledges its
        // matching source snapshot through the one-use commit token.
        let mut candidate: Option<(u64, oneshot::Receiver<()>, tokio::time::Instant)> = None;
        let mut active: Option<u64> = None;
        let mut settled: Option<u64> = None;
        let mut is_closed = false;
        loop {
            if pending.is_none() {
                if let Some(update) = queued.take() {
                    candidate = None;
                    if self.watch_preflight_update(&update, known_paths).is_err() {
                        Self::watch_emit(events, WatchWorkerEvent::Rejected {
                            generation: update.generation,
                        })
                        .await?;
                    } else {
                        pending = Some(self.watch_begin_update(update, known_paths)?);
                        active = None;
                    }
                } else if is_closed {
                    candidate = None;
                    let stale = self.registry.watch_retract_roots(&BTreeSet::new())?;
                    self.watch_request_cancellation(&stale);
                    pending = Some(WatchPending {
                        generation: 0,
                        stale,
                        deadline: Self::watch_deadline_after(WATCH_CANCELLATION_DEADLINE),
                        reported: false,
                    });
                    active = None;
                }
            }
            if let Some(wait) =
                pending.take_if(|wait| !wait.stale.iter().any(|key| state.pending_meta.contains_key(key)))
            {
                self.watch_finish_retraction(&wait.stale, builder, known_paths, state)?;
                if is_closed {
                    if state.join_set.is_empty() {
                        return Ok(());
                    }
                } else if queued.is_none() {
                    active = None;
                    let (commit, receiver) = oneshot::channel();
                    candidate = Some((wait.generation, receiver, Self::watch_deadline_after(WATCH_COMMIT_DEADLINE)));
                    Self::watch_emit(events, WatchWorkerEvent::CandidateReady {
                        generation: wait.generation,
                        commit,
                    })
                    .await?;
                    settled = None;
                }
            }
            if let Some(generation) = active
                && pending.is_none()
                && !is_closed
            {
                self.dispatch_ready(builder, known_paths, state, &mut None).await?;
                if self.registry.all_roots_terminal() && settled != Some(generation) {
                    let roots: BTreeSet<_> =
                        self.registry.iter().filter(|(_, goal)| goal.is_root).map(|(key, _)| key.to_owned()).collect();
                    let outcomes = state
                        .all_outcomes
                        .iter()
                        .filter(|outcome| {
                            let key = outcome.drv_path.to_absolute_path();
                            roots.contains(&key)
                                && self.registry.get(&key).is_some_and(|goal| goal.state == GoalState::Done)
                        })
                        .cloned()
                        .collect();
                    let failed: Vec<FailedGoal> =
                        state.failed.iter().filter(|failure| roots.contains(&failure.drv_key)).cloned().collect();
                    if self
                        .registry
                        .root_failed_keys()
                        .iter()
                        .any(|key| !failed.iter().any(|failure| &failure.drv_key == key))
                    {
                        return Err(Error::Store("watched failed root has no recorded failure".to_string()));
                    }
                    // The builder's observed set was pruned to the admitted
                    // metadata closure at the retraction fence. Its paths also
                    // include transitive source closure inputs.
                    let source_generation_paths = builder.source_generation_paths();
                    Self::watch_emit(events, WatchWorkerEvent::Settled {
                        generation,
                        outcomes,
                        failed,
                        source_generation_paths,
                    })
                    .await?;
                    // Watch notices carry only current outputs and sources. The
                    // one-shot reporting vectors have no consumer in this mode.
                    drop(builder.take_store_layer_selections());
                    drop(builder.take_hermeticity_audit_events());
                    drop(builder.take_build_environment_reports());
                    drop(builder.take_network_policy_reports());
                    drop(builder.take_finish_gate_reports());
                    drop(builder.take_action_result_reports());
                    settled = Some(generation);
                }
            }
            if is_closed && pending.is_none() && state.join_set.is_empty() {
                return Ok(());
            }
            let deadline = pending
                .as_ref()
                .map_or_else(|| Self::watch_deadline_after(WATCH_CANCELLATION_DEADLINE), |wait| wait.deadline);
            let mut waiting_commit = candidate.take();
            let commit_deadline = waiting_commit
                .as_ref()
                .map_or_else(|| Self::watch_deadline_after(WATCH_COMMIT_DEADLINE), |(_, _, deadline)| *deadline);
            tokio::select! {
                biased;
                join = state.join_set.join_next(), if !state.join_set.is_empty() => {
                    if let Some(join) = join {
                        self.watch_join(join, pending.as_ref().map_or(&[][..], |wait| wait.stale.as_slice()),
                            builder, known_paths, state).await?;
                    }
                }
                update = updates.recv(), if !is_closed => {
                    match update {
                        Some(update) => {
                            queued = Some(update);
                            while let Ok(update) = updates.try_recv() {
                                queued = Some(update);
                            }
                            waiting_commit = None;
                            if pending.is_none() {
                                active = None;
                            }
                        }
                        None => {
                            is_closed = true;
                            queued = None;
                            waiting_commit = None;
                        }
                    }
                }
                response = async {
                    match waiting_commit.as_mut() {
                        Some((_, receiver, _)) => receiver.await,
                        None => std::future::pending().await,
                    }
                }, if waiting_commit.is_some() => {
                    if let Some((generation, _, _)) = waiting_commit.take() {
                        let is_commit_current = pending.is_none() && queued.is_none() && !is_closed;
                        if response.is_ok() && is_commit_current {
                            active = Some(generation);
                            settled = None;
                        }
                    }
                    // A dropped token rejects the candidate without killing
                    // the watch session. Await the rollback update.
                }
                _ = tokio::time::sleep_until(commit_deadline), if waiting_commit.is_some() => {
                    waiting_commit = None;
                    active = None;
                }
                _ = tokio::time::sleep_until(deadline), if pending.as_ref().is_some_and(|wait| !wait.reported) => {
                    if let Some(wait) = pending.as_mut() {
                        let stale = wait.stale.iter().filter(|key| state.pending_meta.contains_key(*key)).cloned().collect();
                        Self::watch_emit(events, WatchWorkerEvent::PendingCancellation {
                            generation: wait.generation, stale,
                        }).await?;
                        wait.reported = true;
                    }
                }
            }
            candidate = waiting_commit;
        }
    }
}
