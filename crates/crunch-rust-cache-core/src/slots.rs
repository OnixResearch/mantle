//! Pure, bounded machine-wide compile admission. Time is supplied by the shell.
use alloc::collections::BTreeMap;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

pub const SLOT_POLICY_SCHEMA: &str = "mantle-compile-slot-policy-v1";
pub const SLOT_RECEIPT_SCHEMA: &str = "mantle-compile-slot-receipt-v1";
pub const MAX_SLOTS: u32 = 4_096;
pub const MAX_QUEUE: u32 = 65_536;
pub const MAX_BUILD_ID_BYTES: usize = 256;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 3_600_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotFairness {
    RoundRobin,
    FewestHeldFirst,
}

/// Bounded occupancy and fairness snapshot for a [`SlotState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotStats {
    pub active_slots: u32,
    pub queued_requests: u32,
    pub active_builds: u32,
    pub max_held_by_single_build: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotPolicy {
    pub schema: String,
    pub total_slots: u32,
    pub per_build_max: u32,
    pub total_queue: u32,
    pub per_build_queue: u32,
    pub wait_timeout_ms: u64,
    pub fairness: SlotFairness,
}

impl SlotPolicy {
    pub fn validate(&self) -> Result<(), SlotRejectReason> {
        if self.schema != SLOT_POLICY_SCHEMA {
            return Err(SlotRejectReason::InvalidPolicy);
        }
        if self.total_slots == 0 || self.total_slots > MAX_SLOTS {
            return Err(SlotRejectReason::InvalidPolicy);
        }
        if self.per_build_max == 0 || self.per_build_max > self.total_slots {
            return Err(SlotRejectReason::InvalidPolicy);
        }
        if self.total_queue == 0 || self.total_queue > MAX_QUEUE {
            return Err(SlotRejectReason::InvalidPolicy);
        }
        if self.per_build_queue == 0 || self.per_build_queue > self.total_queue {
            return Err(SlotRejectReason::InvalidPolicy);
        }
        if self.wait_timeout_ms == 0 || self.wait_timeout_ms > MAX_WAIT_TIMEOUT_MS {
            return Err(SlotRejectReason::InvalidPolicy);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotRejectReason {
    InvalidPolicy,
    InvalidBuildId,
    DuplicateRequest,
    TotalQueueFull,
    BuildQueueFull,
    WaitTimeout,
    Cancelled,
    UnknownRequest,
    RequestIdExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotDecision {
    Queued,
    Granted,
    Released,
    Cancelled,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotRequest {
    pub request_id: u64,
    pub build_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotReceipt {
    pub schema: String,
    pub request_id: u64,
    pub build_id: String,
    pub decision: SlotDecision,
    pub reason: Option<SlotRejectReason>,
    pub fairness: SlotFairness,
    pub observed_ms: u64,
    pub waited_ms: u64,
    pub active_slots: u32,
    pub queued_requests: u32,
    pub total_slots: u32,
    pub per_build_max: u32,
    pub total_queue: u32,
    pub per_build_queue: u32,
    pub wait_timeout_ms: u64,
}

impl SlotReceipt {
    /// Validate an untrusted authority grant before starting a leased child.
    /// Scheduling receipts cannot enlarge the client's declared protocol bounds.
    pub fn is_grant_for(&self, build_id: &str) -> bool {
        self.schema == SLOT_RECEIPT_SCHEMA
            && self.request_id != 0
            && self.build_id == build_id
            && !build_id.is_empty()
            && build_id.len() <= MAX_BUILD_ID_BYTES
            && self.decision == SlotDecision::Granted
            && self.reason.is_none()
            && self.total_slots > 0
            && self.total_slots <= MAX_SLOTS
            && self.per_build_max > 0
            && self.per_build_max <= self.total_slots
            && self.total_queue > 0
            && self.total_queue <= MAX_QUEUE
            && self.per_build_queue > 0
            && self.per_build_queue <= self.total_queue
            && self.wait_timeout_ms > 0
            && self.wait_timeout_ms <= MAX_WAIT_TIMEOUT_MS
            && self.waited_ms < self.wait_timeout_ms
            && self.waited_ms <= self.observed_ms
            && self.active_slots > 0
            && self.active_slots <= self.total_slots
            && self.queued_requests <= self.total_queue
    }
}

#[derive(Debug)]
struct Pending {
    request: SlotRequest,
    admitted_ms: u64,
}

#[derive(Debug)]
struct Reservation {
    request: SlotRequest,
    admitted_ms: u64,
    granted_ms: u64,
}

/// The identity and timing facts a slot receipt reports.
struct SlotReceiptFacts {
    request_id: u64,
    build_id: String,
    decision: SlotDecision,
    reason: Option<SlotRejectReason>,
    observed_ms: u64,
    waited_ms: u64,
}

/// No completed-request history is retained. Occupancy is bounded by policy.
#[derive(Debug)]
pub struct SlotState {
    policy: SlotPolicy,
    queue: VecDeque<Pending>,
    active: VecDeque<Reservation>,
    build_order: VecDeque<String>,
    last_build: Option<String>,
}

// r[impl mantle.compile_slots.bounded_fairness]
impl SlotState {
    pub fn new(policy: SlotPolicy) -> Result<Self, SlotRejectReason> {
        policy.validate()?;
        Ok(Self {
            policy,
            queue: VecDeque::new(),
            active: VecDeque::new(),
            build_order: VecDeque::new(),
            last_build: None,
        })
    }

    pub fn policy(&self) -> &SlotPolicy {
        &self.policy
    }

    pub fn active_count(&self) -> u32 {
        self.active.len() as u32
    }

    pub fn queued_count(&self) -> u32 {
        self.queue.len() as u32
    }

    /// Snapshot current occupancy and per-build fairness counts while asserting
    /// core bounded-admission invariants.
    pub fn stats(&self) -> SlotStats {
        let held_by_build = self.active_count_by_build();
        let active_slots = self.active_count();
        let sum_held: u32 = held_by_build.values().copied().sum();
        let active_builds = held_by_build.len() as u32;
        let max_held_by_single_build = held_by_build.values().copied().max().unwrap_or(0);
        assert_eq!(active_slots, sum_held);
        assert!(active_slots <= self.policy.total_slots);
        assert!(max_held_by_single_build <= self.policy.per_build_max);
        SlotStats {
            active_slots,
            queued_requests: self.queued_count(),
            active_builds,
            max_held_by_single_build,
        }
    }

    fn active_count_by_build(&self) -> BTreeMap<&str, u32> {
        let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
        for reservation in &self.active {
            let count = counts.entry(reservation.request.build_id.as_str()).or_insert(0);
            *count = count.saturating_add(1);
        }
        counts
    }

    pub fn rejection(&self, request: &SlotRequest, now_ms: u64, reason: SlotRejectReason) -> SlotReceipt {
        self.receipt(request, SlotDecision::Rejected, Some(reason), now_ms, 0)
    }

    /// Build a cancellation receipt for a request that was already pruned as
    /// expired before its connection woke to observe the timeout.
    pub fn cancelled_receipt(
        &self,
        request: &SlotRequest,
        admitted_ms: u64,
        now_ms: u64,
        reason: SlotRejectReason,
    ) -> SlotReceipt {
        self.receipt(request, SlotDecision::Cancelled, Some(reason), now_ms, now_ms.saturating_sub(admitted_ms))
    }

    /// Remove expired queued waiters and clean up any builds that become idle.
    pub fn prune_expired(&mut self, now_ms: u64) -> usize {
        let before = self.queue.len();
        let timeout_ms = self.policy.wait_timeout_ms;
        let mut removed_builds = Vec::new();
        self.queue.retain(|pending| {
            let unexpired = now_ms.saturating_sub(pending.admitted_ms) < timeout_ms;
            if !unexpired {
                removed_builds.push(pending.request.build_id.clone());
            }
            unexpired
        });
        for build_id in removed_builds {
            self.remove_idle_build(&build_id);
        }
        before.saturating_sub(self.queue.len())
    }

    pub fn admit(&mut self, request: SlotRequest, now_ms: u64) -> SlotReceipt {
        self.prune_expired(now_ms);
        if let Some(reason) = self.admission_rejection(&request) {
            return self.rejection(&request, now_ms, reason);
        }
        if !self.build_order.contains(&request.build_id) {
            let index = if self.build_order.back() == self.last_build.as_ref() {
                self.build_order.len().saturating_sub(1)
            } else {
                self.build_order.len()
            };
            self.build_order.insert(index, request.build_id.clone());
        }
        let request_id = request.request_id;
        let build_id = request.build_id.clone();
        self.queue.push_back(Pending {
            request,
            admitted_ms: now_ms,
        });
        assert!(self.queued_count() <= self.policy.total_queue);
        assert!(self.active_count() <= self.policy.total_slots);
        self.receipt_fields(SlotReceiptFacts {
            request_id,
            build_id,
            decision: SlotDecision::Queued,
            reason: None,
            observed_ms: now_ms,
            waited_ms: 0,
        })
    }

    /// Reject admissions that duplicate a live request or exceed the queue
    /// bounds of the policy.
    fn admission_rejection(&self, request: &SlotRequest) -> Option<SlotRejectReason> {
        if request.build_id.is_empty() || request.build_id.len() > MAX_BUILD_ID_BYTES {
            return Some(SlotRejectReason::InvalidBuildId);
        }
        let is_duplicate = self.queue.iter().any(|p| p.request.request_id == request.request_id)
            || self.active.iter().any(|p| p.request.request_id == request.request_id);
        if is_duplicate {
            return Some(SlotRejectReason::DuplicateRequest);
        }
        if self.queued_count() >= self.policy.total_queue {
            return Some(SlotRejectReason::TotalQueueFull);
        }
        let queued_for_build = self.queue.iter().filter(|p| p.request.build_id == request.build_id).count() as u64;
        if queued_for_build >= u64::from(self.policy.per_build_queue) {
            return Some(SlotRejectReason::BuildQueueFull);
        }
        None
    }

    /// Grants the next eligible unexpired queued waiter according to
    /// `policy.fairness` (`RoundRobin` rotates eligible builds FIFO within each
    /// build; `FewestHeldFirst` picks the eligible build holding the fewest
    /// active slots, breaking ties deterministically by earliest `request_id`).
    /// Expired requests cannot reserve even when their connection has not yet woken.
    pub fn reserve(&mut self, now_ms: u64) -> Option<SlotReceipt> {
        if self.active_count() >= self.policy.total_slots {
            return None;
        }
        let Some(index) = self.select_next_queue_index(now_ms) else {
            let held_by_build = self.active_count_by_build();
            let has_eligible_waiter = self.queue.iter().any(|pending| {
                let unexpired = now_ms.saturating_sub(pending.admitted_ms) < self.policy.wait_timeout_ms;
                let held = held_by_build.get(pending.request.build_id.as_str()).copied().unwrap_or(0);
                unexpired && held < self.policy.per_build_max
            });
            assert!(!has_eligible_waiter);
            return None;
        };
        let pending = self.queue.remove(index)?;
        self.last_build = Some(pending.request.build_id.clone());
        let waited_ms = now_ms.saturating_sub(pending.admitted_ms);
        let request_id = pending.request.request_id;
        let build_id = pending.request.build_id.clone();
        self.active.push_back(Reservation {
            request: pending.request,
            admitted_ms: pending.admitted_ms,
            granted_ms: now_ms,
        });
        assert!(self.active_count() <= self.policy.total_slots);
        assert!(self.queued_count() < self.policy.total_queue);
        Some(self.receipt_fields(SlotReceiptFacts {
            request_id,
            build_id,
            decision: SlotDecision::Granted,
            reason: None,
            observed_ms: now_ms,
            waited_ms,
        }))
    }

    fn select_next_queue_index(&mut self, now_ms: u64) -> Option<usize> {
        let unexpired = |pending: &Pending| now_ms.saturating_sub(pending.admitted_ms) < self.policy.wait_timeout_ms;
        match self.policy.fairness {
            SlotFairness::RoundRobin => {
                let build_index = self.build_order.iter().position(|build| {
                    let active = self.active.iter().filter(|r| r.request.build_id == *build).count() as u64;
                    active < u64::from(self.policy.per_build_max)
                        && self.queue.iter().any(|pending| pending.request.build_id == *build && unexpired(pending))
                })?;
                let next_build = &self.build_order[build_index];
                let index = self.queue.iter().position(|p| p.request.build_id == *next_build && unexpired(p))?;
                self.build_order.rotate_left(build_index.saturating_add(1));
                Some(index)
            }
            SlotFairness::FewestHeldFirst => {
                let held_by_build = self.active_count_by_build();
                let aging_threshold_ms = self.policy.wait_timeout_ms.div_ceil(2);
                self.queue
                    .iter()
                    .enumerate()
                    .filter(|(_, pending)| unexpired(pending))
                    .filter_map(|(index, pending)| {
                        let held = held_by_build.get(pending.request.build_id.as_str()).copied().unwrap_or(0);
                        if held >= self.policy.per_build_max {
                            return None;
                        }
                        let waited_ms = now_ms.saturating_sub(pending.admitted_ms);
                        // Starvation protection: any eligible waiter that has waited at least
                        // half of `wait_timeout_ms` is promoted into priority band 0 ahead of
                        // newly-arriving `held == 0` builds (band 1), ordered by earliest
                        // `admitted_ms` and then `request_id`.
                        let sort_key = if waited_ms >= aging_threshold_ms {
                            (0_u8, 0_u32, pending.admitted_ms, pending.request.request_id)
                        } else {
                            (1_u8, held, 0_u64, pending.request.request_id)
                        };
                        Some((sort_key, index))
                    })
                    .min_by_key(|(key, _)| *key)
                    .map(|(_, index)| index)
            }
        }
    }

    pub fn grant(&self, request_id: u64) -> Option<SlotReceipt> {
        let active = self.active.iter().find(|r| r.request.request_id == request_id)?;
        Some(self.receipt(
            &active.request,
            SlotDecision::Granted,
            None,
            active.granted_ms,
            active.granted_ms.saturating_sub(active.admitted_ms),
        ))
    }

    /// The shell MUST establish actual child completion before calling this.
    pub fn release(&mut self, request_id: u64, now_ms: u64) -> Option<SlotReceipt> {
        let index = self.active.iter().position(|r| r.request.request_id == request_id)?;
        let active = self.active.remove(index)?;
        self.remove_idle_build(&active.request.build_id);
        assert!(self.active_count() < self.policy.total_slots);
        assert!(self.queued_count() <= self.policy.total_queue);
        Some(self.receipt(
            &active.request,
            SlotDecision::Released,
            None,
            now_ms,
            active.granted_ms.saturating_sub(active.admitted_ms),
        ))
    }

    /// Only pending requests can be cancelled. Reservations require release.
    pub fn cancel(&mut self, request_id: u64, now_ms: u64, reason: SlotRejectReason) -> Option<SlotReceipt> {
        let index = self.queue.iter().position(|r| r.request.request_id == request_id)?;
        let pending = self.queue.remove(index)?;
        self.remove_idle_build(&pending.request.build_id);
        Some(self.receipt(
            &pending.request,
            SlotDecision::Cancelled,
            Some(reason),
            now_ms,
            now_ms.saturating_sub(pending.admitted_ms),
        ))
    }

    fn remove_idle_build(&mut self, build_id: &str) {
        if !self.queue.iter().any(|p| p.request.build_id == build_id)
            && !self.active.iter().any(|p| p.request.build_id == build_id)
            && let Some(index) = self.build_order.iter().position(|build| build == build_id)
        {
            self.build_order.remove(index);
        }
    }

    fn receipt(
        &self,
        request: &SlotRequest,
        decision: SlotDecision,
        reason: Option<SlotRejectReason>,
        observed_ms: u64,
        waited_ms: u64,
    ) -> SlotReceipt {
        self.receipt_fields(SlotReceiptFacts {
            request_id: request.request_id,
            build_id: request.build_id.clone(),
            decision,
            reason,
            observed_ms,
            waited_ms,
        })
    }

    /// Build a receipt from already owned identity fields, so callers that
    /// consumed their request do not have to look it up again.
    fn receipt_fields(&self, facts: SlotReceiptFacts) -> SlotReceipt {
        SlotReceipt {
            schema: SLOT_RECEIPT_SCHEMA.to_string(),
            request_id: facts.request_id,
            build_id: facts.build_id,
            decision: facts.decision,
            reason: facts.reason,
            fairness: self.policy.fairness,
            observed_ms: facts.observed_ms,
            waited_ms: facts.waited_ms,
            active_slots: self.active_count(),
            queued_requests: self.queued_count(),
            total_slots: self.policy.total_slots,
            per_build_max: self.policy.per_build_max,
            total_queue: self.policy.total_queue,
            per_build_queue: self.policy.per_build_queue,
            wait_timeout_ms: self.policy.wait_timeout_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> SlotPolicy {
        SlotPolicy {
            schema: SLOT_POLICY_SCHEMA.to_string(),
            total_slots: 1,
            per_build_max: 1,
            total_queue: 4,
            per_build_queue: 3,
            wait_timeout_ms: 100,
            fairness: SlotFairness::RoundRobin,
        }
    }

    fn request(request_id: u64, build_id: &str) -> SlotRequest {
        SlotRequest {
            request_id,
            build_id: build_id.to_string(),
        }
    }

    #[test]
    fn grants_require_matching_identity_and_possible_policy_state() {
        let mut state = SlotState::new(policy()).unwrap();
        state.admit(request(1, "consumer"), 10);
        let grant = state.reserve(12).unwrap();
        assert!(grant.is_grant_for("consumer"));
        assert!(!grant.is_grant_for("other-build"));
        let corruptions: [fn(&mut SlotReceipt); 12] = [
            |r| r.request_id = 0,
            |r| r.schema.clear(),
            |r| r.reason = Some(SlotRejectReason::WaitTimeout),
            |r| r.total_slots = MAX_SLOTS + 1,
            |r| r.per_build_max = r.total_slots + 1,
            |r| r.total_queue = MAX_QUEUE + 1,
            |r| r.per_build_queue = r.total_queue + 1,
            |r| r.wait_timeout_ms = MAX_WAIT_TIMEOUT_MS + 1,
            |r| r.waited_ms = r.wait_timeout_ms,
            |r| r.active_slots = 0,
            |r| r.active_slots = r.total_slots + 1,
            |r| r.queued_requests = r.total_queue + 1,
        ];
        for corrupt in corruptions {
            let mut invalid = grant.clone();
            corrupt(&mut invalid);
            assert!(!invalid.is_grant_for("consumer"), "accepted invalid grant: {invalid:?}");
        }
        assert!(!state.release(1, 13).unwrap().is_grant_for("consumer"));
    }
    #[test]
    fn monopolizing_build_yields_to_other_waiting_build() {
        let mut state = SlotState::new(policy()).unwrap();
        state.admit(request(1, "large"), 0);
        assert_eq!(state.reserve(0).unwrap().request_id, 1);
        state.admit(request(2, "large"), 1);
        state.admit(request(3, "small"), 2);
        assert!(state.reserve(2).is_none());
        state.release(1, 3).unwrap();
        assert_eq!(state.reserve(3).unwrap().request_id, 3);
        state.release(3, 4).unwrap();
        assert_eq!(state.reserve(4).unwrap().request_id, 2);
    }

    #[test]
    fn three_builds_rotate_without_fifo_interleaving_bias() {
        let mut state = SlotState::new(policy()).unwrap();
        state.admit(request(1, "a"), 0);
        state.admit(request(2, "a"), 0);
        state.admit(request(3, "b"), 0);
        state.admit(request(4, "c"), 0);
        for expected in [1, 3, 4, 2] {
            let receipt = state.reserve(1).unwrap();
            assert_eq!(receipt.request_id, expected);
            state.release(expected, 2).unwrap();
        }
    }

    #[test]
    fn queue_bounds_timeout_and_cancellation_are_explicit() {
        let mut state = SlotState::new(policy()).unwrap();
        for id in 1..=3 {
            state.admit(request(id, "a"), 0);
        }
        assert_eq!(state.admit(request(4, "a"), 0).reason, Some(SlotRejectReason::BuildQueueFull));
        state.admit(request(4, "b"), 0);
        assert_eq!(state.admit(request(5, "c"), 0).reason, Some(SlotRejectReason::TotalQueueFull));
        assert!(state.reserve(100).is_none());
        let cancelled = state.cancel(1, 100, SlotRejectReason::WaitTimeout).unwrap();
        assert_eq!(cancelled.waited_ms, 100);
        assert_eq!(cancelled.queued_requests, 3);
        assert!(state.cancel(1, 100, SlotRejectReason::Cancelled).is_none());
    }

    #[test]
    fn per_build_cap_and_exactly_once_release() {
        let mut p = policy();
        p.total_slots = 2;
        let mut state = SlotState::new(p).unwrap();
        state.admit(request(1, "a"), 0);
        state.admit(request(2, "a"), 0);
        state.admit(request(3, "b"), 0);
        assert_eq!(state.reserve(0).unwrap().request_id, 1);
        assert_eq!(state.reserve(0).unwrap().request_id, 3);
        assert!(state.cancel(1, 1, SlotRejectReason::Cancelled).is_none());
        assert!(state.release(1, 1).is_some());
        assert!(state.release(1, 1).is_none());
        assert_eq!(state.reserve(1).unwrap().request_id, 2);
        assert_eq!(state.active_count(), 2);
    }

    fn fewest_held_policy(total_slots: u32, per_build_max: u32) -> SlotPolicy {
        SlotPolicy {
            schema: SLOT_POLICY_SCHEMA.to_string(),
            total_slots,
            per_build_max,
            total_queue: 64,
            per_build_queue: 32,
            wait_timeout_ms: 1_000,
            fairness: SlotFairness::FewestHeldFirst,
        }
    }

    #[test]
    fn fewest_held_first_serde_round_trip() {
        assert_eq!(serde_json::to_string(&SlotFairness::RoundRobin).unwrap(), "\"round_robin\"");
        assert_eq!(serde_json::to_string(&SlotFairness::FewestHeldFirst).unwrap(), "\"fewest_held_first\"");
        assert_eq!(
            serde_json::from_str::<SlotFairness>("\"fewest_held_first\"").unwrap(),
            SlotFairness::FewestHeldFirst
        );
        let p = fewest_held_policy(4, 4);
        let encoded = serde_json::to_string(&p).unwrap();
        let decoded: SlotPolicy = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, p);
        let mut state = SlotState::new(decoded).unwrap();
        state.admit(request(1, "probe"), 0);
        let grant = state.reserve(5).unwrap();
        assert_eq!(grant.fairness, SlotFairness::FewestHeldFirst);
        assert!(grant.is_grant_for("probe"));
    }

    #[test]
    fn fewest_held_first_vs_round_robin_j16_burst_and_serial_probes() {
        let mut fhf = SlotState::new(fewest_held_policy(4, 4)).unwrap();
        let mut rr_policy = fewest_held_policy(4, 4);
        rr_policy.fairness = SlotFairness::RoundRobin;
        let mut rr = SlotState::new(rr_policy).unwrap();

        // Heavy -j16 burst submits 16 requests; first 4 fill all slots, 12 stay queued.
        for id in 1..=16 {
            assert_eq!(fhf.admit(request(id, "heavy-j16"), 0).decision, SlotDecision::Queued);
            assert_eq!(rr.admit(request(id, "heavy-j16"), 0).decision, SlotDecision::Queued);
        }
        for expected in 1..=4 {
            assert_eq!(fhf.reserve(0).unwrap().request_id, expected);
            assert_eq!(rr.reserve(0).unwrap().request_id, expected);
        }
        assert!(fhf.reserve(0).is_none());
        assert!(rr.reserve(0).is_none());
        assert_eq!(fhf.stats(), SlotStats {
            active_slots: 4,
            queued_requests: 12,
            active_builds: 1,
            max_held_by_single_build: 4,
        });

        // Serial probe 1 arrives after all 12 queued heavy waiters.
        fhf.admit(request(17, "configure-probe"), 1);
        rr.admit(request(17, "configure-probe"), 1);
        fhf.release(1, 2).unwrap();
        rr.release(1, 2).unwrap();
        assert_eq!(fhf.reserve(2).unwrap().build_id, "configure-probe");
        assert_eq!(rr.reserve(2).unwrap().build_id, "configure-probe");
        assert_eq!(fhf.stats(), SlotStats {
            active_slots: 4,
            queued_requests: 12,
            active_builds: 2,
            max_held_by_single_build: 3,
        });

        // Probe 1 finishes quickly (now holds 0 slots) and submits serial probe 2
        // while heavy-j16 still holds 3 slots and has 12 queued waiters.
        fhf.release(17, 3).unwrap();
        rr.release(17, 3).unwrap();
        fhf.admit(request(18, "configure-probe"), 3);
        rr.admit(request(18, "configure-probe"), 3);

        // Under FewestHeldFirst, configure-probe holds 0 < 3 so probe 2 gets the
        // freed slot immediately. Under RoundRobin, configure-probe was last_build
        // so it rotates behind heavy-j16 and waits while heavy-j16 takes all 4 slots.
        let fhf_next = fhf.reserve(3).unwrap();
        let rr_next = rr.reserve(3).unwrap();
        assert_eq!(fhf_next.build_id, "configure-probe");
        assert_eq!(fhf_next.request_id, 18);
        assert_eq!(rr_next.build_id, "heavy-j16");
        assert_eq!(rr_next.request_id, 5);

        // Sustained serial configure probes (3..=6) continue to get zero queueing
        // behind heavy-j16 under FewestHeldFirst.
        let mut prev_probe = 18;
        for step in 19..=22 {
            fhf.release(prev_probe, step).unwrap();
            fhf.admit(request(step, "configure-probe"), step);
            let granted = fhf.reserve(step).unwrap();
            assert_eq!(granted.build_id, "configure-probe");
            assert_eq!(granted.request_id, step);
            assert_eq!(fhf.stats().active_builds, 2);
            assert_eq!(fhf.stats().max_held_by_single_build, 3);
            prev_probe = step;
        }
    }

    #[test]
    fn fewest_held_first_tie_breaks_by_earliest_request_id_without_starvation() {
        let mut state = SlotState::new(fewest_held_policy(4, 4)).unwrap();

        // Heavy fills 4 slots and queues 2 more.
        for id in 1..=6 {
            state.admit(request(id, "heavy"), 0);
        }
        for _ in 0..4 {
            assert_eq!(state.reserve(0).unwrap().build_id, "heavy");
        }

        // Three 0-slot builds arrive in order: probe-a (7), probe-b (8), probe-c (9).
        state.admit(request(7, "probe-a"), 1);
        state.admit(request(8, "probe-b"), 1);
        state.admit(request(9, "probe-c"), 1);

        // Releasing one heavy slot leaves heavy=3 vs probes=0; earliest request_id (7) wins.
        state.release(1, 2).unwrap();
        assert_eq!(state.reserve(2).unwrap().request_id, 7);

        // Even if probe-a immediately releases (back to 0 held) and re-queues with id 10,
        // probe-b (id 8) and probe-c (id 9) MUST precede probe-a (id 10) -> zero starvation.
        state.release(7, 3).unwrap();
        state.admit(request(10, "probe-a"), 3);
        assert_eq!(state.reserve(3).unwrap().request_id, 8);

        state.release(2, 4).unwrap();
        assert_eq!(state.reserve(4).unwrap().request_id, 9);

        state.release(3, 5).unwrap();
        assert_eq!(state.reserve(5).unwrap().request_id, 10);

        // Now heavy=1, probe-b=1, probe-c=1, probe-a=1. Queue ties at held=1:
        // probe-c queues id 11, heavy already has id 5 and 6 queued.
        state.admit(request(11, "probe-c"), 6);
        state.release(8, 6).unwrap();
        // Now probe-b=0 (no waiters), heavy=1 (id 5), probe-c=1 (id 11) -> id 5 wins tie at held=1.
        let tie_at_one = state.reserve(6).unwrap();
        assert_eq!(tie_at_one.build_id, "heavy");
        assert_eq!(tie_at_one.request_id, 5);
    }

    #[test]
    fn fewest_held_first_timeout_expiration_and_cancellation() {
        let mut p = fewest_held_policy(2, 2);
        p.wait_timeout_ms = 100;
        let mut state = SlotState::new(p).unwrap();

        state.admit(request(1, "heavy"), 0);
        state.admit(request(2, "heavy"), 0);
        assert_eq!(state.reserve(0).unwrap().request_id, 1);
        assert_eq!(state.reserve(0).unwrap().request_id, 2);

        // probe-expired admitted at t=0, probe-cancelled at t=20, heavy waiter at t=50.
        state.admit(request(3, "probe-expired"), 0);
        state.admit(request(4, "probe-cancelled"), 20);
        state.admit(request(5, "heavy"), 50);

        // Cancel probe-cancelled before slot frees.
        let cancelled = state.cancel(4, 60, SlotRejectReason::Cancelled).unwrap();
        assert_eq!(cancelled.decision, SlotDecision::Cancelled);
        assert_eq!(cancelled.fairness, SlotFairness::FewestHeldFirst);
        assert_eq!(state.stats().queued_requests, 2);

        // At t=100, probe-expired (admitted at 0) has waited 100ms >= 100ms -> ineligible.
        // heavy waiter (admitted at 50) has waited 50ms < 100ms -> granted despite holding 1 slot.
        state.release(1, 100).unwrap();
        let granted = state.reserve(100).unwrap();
        assert_eq!(granted.request_id, 5);
        assert_eq!(granted.build_id, "heavy");

        // Releasing another slot at t=100 leaves only expired request 3 -> reserve returns None.
        state.release(2, 100).unwrap();
        assert!(state.reserve(100).is_none());
        assert_eq!(state.stats().active_slots, 1);
        assert_eq!(state.stats().queued_requests, 1);
    }

    #[test]
    fn fewest_held_first_per_build_cap_and_stats_invariants() {
        let mut state = SlotState::new(fewest_held_policy(4, 2)).unwrap();

        // Build "a" admits 3 requests, build "b" admits 1 request.
        state.admit(request(1, "a"), 0);
        state.admit(request(2, "a"), 0);
        state.admit(request(3, "a"), 0);
        state.admit(request(4, "b"), 0);

        // Reserve drains all eligible waiters:
        // 1st: a (0, id 1), 2nd: b (0, id 4), 3rd: a (1, id 2).
        // 4th: a holds 2 == per_build_max, so request 3 cannot reserve even though active_slots (3) <
        // total_slots (4).
        assert_eq!(state.reserve(0).unwrap().request_id, 1);
        assert_eq!(state.reserve(0).unwrap().request_id, 4);
        assert_eq!(state.reserve(0).unwrap().request_id, 2);
        assert!(state.reserve(0).is_none());
        assert_eq!(state.stats(), SlotStats {
            active_slots: 3,
            queued_requests: 1,
            active_builds: 2,
            max_held_by_single_build: 2,
        });

        // Admitting an eligible build "c" immediately drains queue for "c" up to total_slots.
        state.admit(request(5, "c"), 1);
        assert_eq!(state.reserve(1).unwrap().request_id, 5);
        assert_eq!(state.stats(), SlotStats {
            active_slots: 4,
            queued_requests: 1,
            active_builds: 3,
            max_held_by_single_build: 2,
        });

        // Releasing all slots drains request 3 and leaves queued == 0 when active < total.
        state.release(1, 2).unwrap();
        assert_eq!(state.reserve(2).unwrap().request_id, 3);
        assert_eq!(state.stats().queued_requests, 0);
        for id in [2, 3, 4, 5] {
            state.release(id, 3).unwrap();
        }
        assert_eq!(state.stats(), SlotStats {
            active_slots: 0,
            queued_requests: 0,
            active_builds: 0,
            max_held_by_single_build: 0,
        });
    }

    #[test]
    fn fewest_held_first_aging_prevents_starvation_under_continuous_zero_held_churn() {
        let mut p = fewest_held_policy(2, 2);
        p.wait_timeout_ms = 100;
        let mut state = SlotState::new(p).unwrap();

        // Heavy build holds 1 slot continuously; slot 2 is occupied by rotating 0-held probes.
        assert_eq!(state.admit(request(1, "heavy"), 0).decision, SlotDecision::Queued);
        assert_eq!(state.admit(request(2, "probe-0"), 0).decision, SlotDecision::Queued);
        assert_eq!(state.reserve(0).unwrap().request_id, 1);
        assert_eq!(state.reserve(0).unwrap().request_id, 2);

        // Heavy queues a 2nd waiter (request 3) at t=0 while holding 1 slot.
        assert_eq!(state.admit(request(3, "heavy"), 0).decision, SlotDecision::Queued);

        // Before aging threshold (t=10, 20, 30, 40 < 50ms), newly-arriving 0-held probes
        // legitimately preempt heavy's queued waiter.
        let mut active_probe_id = 2_u64;
        let mut next_id = 10_u64;
        for step_ms in [10_u64, 20, 30, 40] {
            state.release(active_probe_id, step_ms).unwrap();
            let probe_name = alloc::format!("probe-{next_id}");
            assert_eq!(state.admit(request(next_id, &probe_name), step_ms).decision, SlotDecision::Queued);
            let grant = state.reserve(step_ms).unwrap();
            assert_eq!(grant.request_id, next_id, "before aging threshold, 0-held probe should run first");
            active_probe_id = next_id;
            next_id += 1;
        }

        // At t=50 (waited_ms == 50 >= wait_timeout_ms / 2 == 50), another 0-held probe arrives
        // right as the slot frees. Aging MUST promote heavy (request 3) ahead of the fresh 0-held
        // probe so heavy is NEVER starved to WaitTimeout!
        state.release(active_probe_id, 50).unwrap();
        assert_eq!(state.admit(request(next_id, "probe-at-50"), 50).decision, SlotDecision::Queued);
        let promoted = state.reserve(50).unwrap();
        assert_eq!(promoted.request_id, 3);
        assert_eq!(promoted.build_id, "heavy");
        assert_eq!(promoted.waited_ms, 50);
        assert!(promoted.is_grant_for("heavy"));

        // The 0-held probe is still queued and gets the very next freed slot.
        state.release(3, 55).unwrap();
        let next_grant = state.reserve(55).unwrap();
        assert_eq!(next_grant.request_id, next_id);
        assert_eq!(next_grant.build_id, "probe-at-50");
    }

    #[test]
    fn admit_prunes_expired_waiters_before_queue_capacity_checks() {
        let mut p = fewest_held_policy(1, 1);
        p.total_queue = 2;
        p.per_build_queue = 1;
        p.wait_timeout_ms = 100;
        let mut state = SlotState::new(p).unwrap();

        // Fill the single active slot and fill the entire queue (2/2, 1 per build) at t=0.
        state.admit(request(1, "holder"), 0);
        assert_eq!(state.reserve(0).unwrap().request_id, 1);
        assert_eq!(state.admit(request(2, "build-a"), 0).decision, SlotDecision::Queued);
        assert_eq!(state.admit(request(3, "build-b"), 0).decision, SlotDecision::Queued);
        assert_eq!(state.stats().queued_requests, 2);

        // At t=50 (unexpired), queue bounds reject both per-build and total queue overflows.
        assert_eq!(state.admit(request(4, "build-a"), 50).reason, Some(SlotRejectReason::TotalQueueFull));

        // At t=100, requests 2 and 3 have expired (waited 100ms >= 100ms).
        // Calling admit() MUST prune them so neither BuildQueueFull nor TotalQueueFull triggers!
        let fresh_a = state.admit(request(5, "build-a"), 100);
        assert_eq!(fresh_a.decision, SlotDecision::Queued);
        assert_eq!(fresh_a.queued_requests, 1);
        assert_eq!(state.stats().queued_requests, 1);

        let fresh_c = state.admit(request(6, "build-c"), 100);
        assert_eq!(fresh_c.decision, SlotDecision::Queued);
        assert_eq!(fresh_c.queued_requests, 2);
        assert_eq!(state.stats().queued_requests, 2);
    }
}
