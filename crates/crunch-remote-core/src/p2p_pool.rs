//! Pure stateless P2P builder-pool placement, speed-normalized decaying credit,
//! `built_by` cache-warmth affinity, and quorum multi-owner scheduling.
//!
//! Adapted from `fzakaria/potluck`'s pure `schedule::place` + `credit` + `speed` design,
//! implemented deterministically in `#![no_std]` fixed-point milli-units (zero float drift)
//! and extended with zero-trust multi-owner quorum selection and equivocation quarantine.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

/// Fixed-point scale factor: `1_000` milli-credits = `1.0` reference CPU-second.
pub const CREDIT_SCALE: i64 = 1_000;

/// Half-life period for credit and debt decay: 7 days (604,800 seconds).
pub const CREDIT_HALF_LIFE_SECS: u64 = 7 * 24 * 60 * 60;

/// Readiness credit multiplier: 10% (`1 / 10`) of active build rate on physical cores only.
pub const READINESS_DIVISOR: u64 = 10;

/// Benchmarked single-core speed normalized against a reference machine (`1_000` = `1.0x`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeedBenchmark {
    peak_speed_milli: u64,
}

impl SpeedBenchmark {
    pub const fn new(initial_speed_milli: u64) -> Self {
        let clamped = if initial_speed_milli == 0 {
            1
        } else {
            initial_speed_milli
        };
        Self {
            peak_speed_milli: clamped,
        }
    }

    /// Record a new benchmark sample, retaining the peak score (a loaded host can only look
    /// slower than its true capacity).
    pub fn observe(&mut self, sample_speed_milli: u64) {
        if sample_speed_milli > self.peak_speed_milli {
            self.peak_speed_milli = sample_speed_milli;
        }
    }

    pub const fn speed_milli(self) -> u64 {
        self.peak_speed_milli
    }
}

/// Apply deterministic weekly half-life decay to `credit_milli` (both positive credit and debt
/// decay symmetrically toward zero). Uses exact bit-shifts per full week plus linear fractional
/// halving within a week (`no_std`, zero floats).
pub fn decay_credit_milli(credit_milli: i64, elapsed_secs: u64) -> i64 {
    if credit_milli == 0 || elapsed_secs == 0 {
        return credit_milli;
    }
    let full_weeks = elapsed_secs / CREDIT_HALF_LIFE_SECS;
    if full_weeks >= 63 {
        return 0;
    }
    let rem_secs = elapsed_secs % CREDIT_HALF_LIFE_SECS;
    let abs_val = credit_milli.unsigned_abs();
    let shifted = abs_val >> full_weeks;
    // Within one half-life, linearly interpolate from `shifted` down to `shifted / 2`.
    let half_drop = ((shifted as u128) * (rem_secs as u128)) / ((2 * CREDIT_HALF_LIFE_SECS) as u128);
    let decayed = shifted.saturating_sub(half_drop as u64);
    let signed = decayed.min(i64::MAX as u64) as i64;
    if credit_milli < 0 {
        -signed
    } else {
        signed
    }
}

/// Speed-normalized build credit transfer in milli-CPU-seconds:
/// `delta = cpu_secs * speed_milli`. Worker owner gains `delta`; requester loses `delta`.
pub fn build_credit_delta_milli(cpu_secs: u64, worker_speed_milli: u64) -> i64 {
    let product = (cpu_secs as u128).saturating_mul(worker_speed_milli as u128);
    product.min(i64::MAX as u128) as i64
}

/// Readiness credit earned by an idle worker over `idle_secs` on `physical_cores` (never SMT
/// hyperthreads): `(physical_cores * idle_secs * speed_milli) / 10`.
pub fn readiness_credit_milli(
    physical_cores: u32,
    idle_secs: u64,
    worker_speed_milli: u64,
) -> i64 {
    let numerator = (physical_cores as u128)
        .saturating_mul(idle_secs as u128)
        .saturating_mul(worker_speed_milli as u128);
    let earned = numerator / (READINESS_DIVISOR as u128);
    earned.min(i64::MAX as u128) as i64
}

/// A connected worker machine in the P2P build pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolWorker {
    pub worker_id: String,
    pub owner_member: String,
    pub pools: BTreeSet<String>,
    pub systems: BTreeSet<String>,
    pub features: BTreeSet<String>,
    pub speed_milli: u64,
    pub physical_cores: u32,
    pub free_slots: u32,
}

/// One queued build request asking the pool for placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolWant {
    pub client_id: String,
    pub member: String,
    /// Pools in join-preference order.
    pub pools: Vec<String>,
    pub system: String,
    pub required_features: BTreeSet<String>,
    /// Workers that already built this derivation (instant store/cache hit).
    pub built_by: BTreeSet<String>,
    /// Monotonic arrival sequence number (lower = asked earlier).
    pub turn: u64,
}

/// Result of pure stateless pool placement for `wants[asking]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolPlacementVerdict {
    /// Assigned one (standard) or `N` distinct-owner (quorum) workers under `pool`.
    Place {
        workers: Vec<String>,
        pool: String,
    },
    /// At least one compatible non-quarantined worker exists, but slots are currently full.
    Busy,
    /// No compatible non-quarantined worker exists (or not enough distinct owners for quorum).
    Nobody,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnershipPass {
    OwnOnly,
    Anybody,
}

fn shared_pool_fit(
    want: &PoolWant,
    worker: &PoolWorker,
    quarantined: &BTreeSet<String>,
) -> Option<String> {
    if worker.worker_id == want.client_id
        || quarantined.contains(&worker.worker_id)
        || !worker.systems.contains(&want.system)
        || !want.required_features.is_subset(&worker.features)
    {
        return None;
    }
    want.pools
        .iter()
        .find(|pool| worker.pools.contains(*pool))
        .cloned()
}

fn select_best_workers(
    want: &PoolWant,
    workers: &[PoolWorker],
    free: &[u32],
    quarantined: &BTreeSet<String>,
    pass: OwnershipPass,
    quorum_required: usize,
) -> Option<(Vec<usize>, String)> {
    // Rank all eligible free workers:
    // 1. `built_by` cache-warmth hit first
    // 2. Highest benchmarked `speed_milli`
    // 3. Most `free_slots`
    // 4. Canonical `worker_id` tie-break
    let mut candidates: Vec<(usize, String, bool, u64, u32)> = Vec::new();
    for (idx, worker) in workers.iter().enumerate() {
        if free[idx] == 0 {
            continue;
        }
        if pass == OwnershipPass::OwnOnly && worker.owner_member != want.member {
            continue;
        }
        let Some(pool) = shared_pool_fit(want, worker, quarantined) else {
            continue;
        };
        let warm_hit = want.built_by.contains(&worker.worker_id);
        candidates.push((idx, pool, warm_hit, worker.speed_milli, free[idx]));
    }
    candidates.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| b.4.cmp(&a.4))
            .then_with(|| workers[a.0].worker_id.cmp(&workers[b.0].worker_id))
    });

    if quorum_required <= 1 {
        let (idx, pool, _, _, _) = candidates.into_iter().next()?;
        return Some((alloc::vec![idx], pool));
    }

    // For N-of-M zero-trust quorum, pick N workers sharing a pool with DISTINCT owner_members
    // so one compromised member cannot satisfy quorum alone.
    let mut chosen_indices = Vec::with_capacity(quorum_required);
    let mut chosen_owners: BTreeSet<&str> = BTreeSet::new();
    let mut target_pool: Option<String> = None;
    for (idx, pool, _, _, _) in candidates {
        if let Some(ref p) = target_pool
            && p != &pool
        {
            continue;
        }
        let owner = workers[idx].owner_member.as_str();
        if chosen_owners.insert(owner) {
            if target_pool.is_none() {
                target_pool = Some(pool);
            }
            chosen_indices.push(idx);
            if chosen_indices.len() == quorum_required {
                return Some((chosen_indices, target_pool?));
            }
        }
    }
    None
}

/// Pure stateless placement for `wants[asking]`.
///
/// - Owners never queue behind guests on their own machines (`OwnOnly` pass runs first).
/// - Requests are ordered by `(credit DESC, turn ASC)`; members in debt are never starved when
///   slots remain free.
/// - Quarantined equivocators are excluded completely.
/// - When `quorum_required >= 2`, requires `quorum_required` distinct-owner builders.
pub fn place_p2p_build(
    asking: usize,
    wants: &[PoolWant],
    workers: &[PoolWorker],
    credits: &BTreeMap<(String, String), i64>,
    quarantined: &BTreeSet<String>,
    quorum_required: u8,
) -> PoolPlacementVerdict {
    if asking >= wants.len() {
        return PoolPlacementVerdict::Nobody;
    }
    let quorum = usize::from(quorum_required.max(1));

    // Verify compatible capacity exists at all for `wants[asking]` (including distinct owners for quorum).
    let asking_want = &wants[asking];
    let mut compatible_owners: BTreeSet<&str> = BTreeSet::new();
    for worker in workers {
        if shared_pool_fit(asking_want, worker, quarantined).is_some() {
            compatible_owners.insert(worker.owner_member.as_str());
        }
    }
    if compatible_owners.len() < quorum {
        return PoolPlacementVerdict::Nobody;
    }

    // Order wants by `(member credit DESC, turn ASC)`.
    let mut order: Vec<(usize, i64)> = wants
        .iter()
        .enumerate()
        .map(|(idx, want)| {
            let standing = workers
                .iter()
                .find_map(|w| shared_pool_fit(want, w, quarantined))
                .and_then(|pool| credits.get(&(want.member.clone(), pool)).copied())
                .unwrap_or(0);
            (idx, standing)
        })
        .collect();
    order.sort_by(|(a_idx, a_credit), (b_idx, b_credit)| {
        b_credit
            .cmp(a_credit)
            .then_with(|| wants[*a_idx].turn.cmp(&wants[*b_idx].turn))
    });

    let mut free: Vec<u32> = workers.iter().map(|w| w.free_slots).collect();
    let mut dealt: BTreeSet<usize> = BTreeSet::new();

    // Pass 1 (single-builder own-machine priority) only applies when quorum == 1;
    // multi-owner quorum always requires distinct owners across the pool.
    let passes: &[OwnershipPass] = if quorum == 1 {
        &[OwnershipPass::OwnOnly, OwnershipPass::Anybody]
    } else {
        &[OwnershipPass::Anybody]
    };

    for &pass in passes {
        for &(idx, _) in &order {
            if dealt.contains(&idx) {
                continue;
            }
            let Some((chosen, pool)) =
                select_best_workers(&wants[idx], workers, &free, quarantined, pass, quorum)
            else {
                continue;
            };
            if idx == asking {
                return PoolPlacementVerdict::Place {
                    workers: chosen
                        .into_iter()
                        .map(|w| workers[w].worker_id.clone())
                        .collect(),
                    pool,
                };
            }
            for w_idx in chosen {
                free[w_idx] = free[w_idx].saturating_sub(1);
            }
            dealt.insert(idx);
        }
    }

    PoolPlacementVerdict::Busy
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn worker(
        id: &str,
        owner: &str,
        speed: u64,
        free_slots: u32,
    ) -> PoolWorker {
        PoolWorker {
            worker_id: id.to_string(),
            owner_member: owner.to_string(),
            pools: BTreeSet::from(["onix-club".to_string()]),
            systems: BTreeSet::from(["x86_64-linux".to_string()]),
            features: BTreeSet::from(["kvm".to_string()]),
            speed_milli: speed,
            physical_cores: 16,
            free_slots,
        }
    }

    fn want(client: &str, member: &str, turn: u64, built_by: &[&str]) -> PoolWant {
        PoolWant {
            client_id: client.to_string(),
            member: member.to_string(),
            pools: vec!["onix-club".to_string()],
            system: "x86_64-linux".to_string(),
            required_features: BTreeSet::from(["kvm".to_string()]),
            built_by: built_by.iter().map(|s| (*s).to_string()).collect(),
            turn,
        }
    }

    #[test]
    fn speed_benchmark_keeps_peak_and_credit_decays_symmetrically_weekly() {
        let mut bench = SpeedBenchmark::new(1_200);
        bench.observe(900);
        assert_eq!(bench.speed_milli(), 1_200);
        bench.observe(1_850);
        assert_eq!(bench.speed_milli(), 1_850);

        assert_eq!(build_credit_delta_milli(10, 1_500), 15_000);
        assert_eq!(readiness_credit_milli(16, 60, 1_000), 96_000);

        // Weekly halving for both credit and debt.
        assert_eq!(decay_credit_milli(10_000, CREDIT_HALF_LIFE_SECS), 5_000);
        assert_eq!(decay_credit_milli(-10_000, CREDIT_HALF_LIFE_SECS), -5_000);
        assert_eq!(
            decay_credit_milli(10_000, 2 * CREDIT_HALF_LIFE_SECS),
            2_500
        );
    }

    #[test]
    fn owner_never_queues_at_home_and_built_by_beats_raw_speed() {
        let workers = vec![
            worker("slow-warm", "alice", 1_000, 1),
            worker("fast-cold", "bob", 3_000, 1),
        ];
        // Even though bob has higher credit, alice owns `slow-warm` and claims it first.
        let wants = vec![
            want("bob-laptop", "bob", 1, &["slow-warm"]),
            want("alice-laptop", "alice", 2, &[]),
        ];
        let credits = BTreeMap::from([
            (("bob".to_string(), "onix-club".to_string()), 50_000),
            (("alice".to_string(), "onix-club".to_string()), -10_000),
        ]);
        let quarantined = BTreeSet::new();

        assert_eq!(
            place_p2p_build(1, &wants, &workers, &credits, &quarantined, 1),
            PoolPlacementVerdict::Place {
                workers: vec!["slow-warm".to_string()],
                pool: "onix-club".to_string(),
            }
        );

        // With `slow-warm` free for a guest whose derivation was built there, `built_by` wins.
        let guest_wants = vec![want("carol-laptop", "carol", 1, &["slow-warm"])];
        let debt_credits = BTreeMap::from([(("carol".to_string(), "onix-club".to_string()), -999_999)]);
        assert_eq!(
            place_p2p_build(0, &guest_wants, &workers, &debt_credits, &quarantined, 1),
            PoolPlacementVerdict::Place {
                workers: vec!["slow-warm".to_string()],
                pool: "onix-club".to_string(),
            }
        );
    }

    #[test]
    fn quorum_placement_requires_distinct_owners_and_excludes_quarantined_peers() {
        let workers = vec![
            worker("aspen3", "britton", 2_000, 2),
            worker("leviathan", "britton", 3_000, 2),
            worker("peer-bob", "bob", 1_500, 2),
            worker("rogue-1", "eve", 9_000, 4),
        ];
        let wants = vec![want("laptop", "carol", 1, &[])];
        let credits = BTreeMap::new();
        let quarantined = BTreeSet::from(["rogue-1".to_string()]);

        // 2-of-2 quorum picks fastest worker per distinct owner (`leviathan` + `peer-bob`),
        // skipping quarantined `rogue-1` and refusing to double-count `aspen3` + `leviathan`.
        assert_eq!(
            place_p2p_build(0, &wants, &workers, &credits, &quarantined, 2),
            PoolPlacementVerdict::Place {
                workers: vec!["leviathan".to_string(), "peer-bob".to_string()],
                pool: "onix-club".to_string(),
            }
        );

        // Requesting 3 distinct owners when only 2 non-quarantined owners exist returns Nobody.
        assert_eq!(
            place_p2p_build(0, &wants, &workers, &credits, &quarantined, 3),
            PoolPlacementVerdict::Nobody
        );
    }
}
