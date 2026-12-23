//! Formally verified pure state machines closing Mantle's remaining Nix gaps:
//! 1. Content-addressed Nix-eval cache (`EvalCacheKey`, `EvalCacheIndex`, `decide_eval_cache_action`).
//! 2. Transparent `cache.nixos.org` -> Aspen LAN QUIC CAS pull-through (`decide_pull_through_action`).
//! 3. Cold-flake auto-locking `direnv` / devShell freshness controller (`decide_devshell_autolock`).
//!
//! Single-source dual-compiled:
//! - Verified by `verus --crate-type=lib --no-cheating crates/crunch-rust-cache-core/src/nix_accel.rs`
//!   (zero `assume`, zero `admit`, zero `external_body`, zero `assume_specification`).
//! - Compiled directly into `crunch-rust-cache-core` under `cargo`/`rustc` via `vstd`.

use vstd::prelude::*;

verus! {

/// Hard upper bound on in-memory `fast-daemon` Nix-eval cache entries.
pub const MAX_EVAL_CACHE_ENTRIES: usize = 256;

/// 512-bit cryptographic key binding both Nix input tree state (`flake.nix`,
/// `flake.lock`, imported `.nix` files) and evaluation request parameters
/// (`installables`, `--expr`, `--raw`, `--json`, host `system`).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct EvalCacheKey {
    pub inputs_hi: u128,
    pub inputs_lo: u128,
    pub expr_flags_hi: u128,
    pub expr_flags_lo: u128,
}

impl EvalCacheKey {
    pub const fn new(
        inputs_hi: u128,
        inputs_lo: u128,
        expr_flags_hi: u128,
        expr_flags_lo: u128,
    ) -> (out: Self)
        ensures
            out.inputs_hi == inputs_hi,
            out.inputs_lo == inputs_lo,
            out.expr_flags_hi == expr_flags_hi,
            out.expr_flags_lo == expr_flags_lo,
    {
        Self {
            inputs_hi,
            inputs_lo,
            expr_flags_hi,
            expr_flags_lo,
        }
    }

    pub const fn equals(&self, other: &Self) -> (eq: bool)
        ensures
            eq == (*self == *other),
    {
        self.inputs_hi == other.inputs_hi
            && self.inputs_lo == other.inputs_lo
            && self.expr_flags_hi == other.expr_flags_hi
            && self.expr_flags_lo == other.expr_flags_lo
    }
}

/// Slot metadata stored in the bounded in-memory Nix-eval LRU index.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct EvalCacheSlot {
    pub key: EvalCacheKey,
    pub value_digest_hi: u128,
    pub value_digest_lo: u128,
    pub last_used_tick: u64,
}

/// Outcome of inserting an evaluated output into `EvalCacheIndex`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum EvalInsertOutcome {
    Replaced { slot_idx: usize },
    Inserted { slot_idx: usize },
    EvictedLruAndInserted { slot_idx: usize },
}

/// Formally verified bounded LRU index for `fast-daemon`'s in-memory Nix-eval cache.
#[derive(Debug)]
pub struct EvalCacheIndex {
    slots: Vec<EvalCacheSlot>,
    capacity: usize,
    next_tick: u64,
}

impl EvalCacheIndex {
    pub closed spec fn slots_view(&self) -> Seq<EvalCacheSlot> {
        self.slots@
    }

    pub closed spec fn cap_spec(&self) -> usize {
        self.capacity
    }

    pub closed spec fn clock_spec(&self) -> u64 {
        self.next_tick
    }

    /// Inductive invariant:
    /// 1. `1 <= capacity <= MAX_EVAL_CACHE_ENTRIES`
    /// 2. `slots.len() <= capacity`
    /// 3. Pairwise-unique 512-bit `EvalCacheKey`s (zero cross-input / cross-expr aliasing)
    /// 4. Every slot's `last_used_tick <= next_tick`
    pub open spec fn wf(&self) -> bool {
        1 <= self.cap_spec()
            && self.cap_spec() <= MAX_EVAL_CACHE_ENTRIES
            && self.slots_view().len() <= self.cap_spec()
            && (forall|i: int, j: int|
                0 <= i < j < self.slots_view().len()
                    ==> self.slots_view()[i].key != self.slots_view()[j].key)
            && (forall|i: int|
                0 <= i < self.slots_view().len()
                    ==> self.slots_view()[i].last_used_tick <= self.clock_spec())
    }

    pub fn new(capacity: usize) -> (out: Self)
        requires
            1 <= capacity <= MAX_EVAL_CACHE_ENTRIES,
        ensures
            out.wf(),
            out.slots_view().len() == 0,
            out.cap_spec() == capacity,
    {
        Self {
            slots: Vec::new(),
            capacity,
            next_tick: 0,
        }
    }

    pub fn len(&self) -> (out: usize)
        requires
            self.wf(),
        ensures
            out == self.slots_view().len(),
            out <= self.cap_spec(),
    {
        self.slots.len()
    }

    const fn bump(cur: u64) -> (next: u64)
        ensures
            next >= cur,
    {
        if cur < u64::MAX { cur + 1 } else { u64::MAX }
    }

    /// Look up `key` and update its LRU timestamp on hit.
    /// Proves exact key match soundness and complete miss detection.
    pub fn lookup_and_touch(self, key: EvalCacheKey) -> (res: (Self, Option<usize>))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.cap_spec() == self.cap_spec(),
            res.0.slots_view().len() == self.slots_view().len(),
            forall|k: int|
                0 <= k < res.0.slots_view().len() ==> (
                    res.0.slots_view()[k].key == self.slots_view()[k].key
                    && res.0.slots_view()[k].value_digest_hi == self.slots_view()[k].value_digest_hi
                    && res.0.slots_view()[k].value_digest_lo == self.slots_view()[k].value_digest_lo
                ),
            match res.1 {
                Some(idx) => {
                    (idx as int) < res.0.slots_view().len()
                        && res.0.slots_view()[idx as int].key == key
                        && res.0.slots_view()[idx as int].last_used_tick == res.0.clock_spec()
                },
                None => {
                    forall|k: int| 0 <= k < res.0.slots_view().len() ==> res.0.slots_view()[k].key != key
                },
            },
    {
        let mut cache = self;
        let n = cache.slots.len();
        let mut i: usize = 0;
        while i < n
            invariant
                cache.wf(),
                cache.slots_view() == self.slots_view(),
                cache.cap_spec() == self.cap_spec(),
                cache.clock_spec() == self.clock_spec(),
                n == cache.slots.len(),
                0 <= i <= n,
                forall|k: int| 0 <= k < (i as int) ==> cache.slots_view()[k].key != key,
            decreases n - i,
        {
            let slot = cache.slots[i];
            if slot.key.equals(&key) {
                let tick = Self::bump(cache.next_tick);
                cache.next_tick = tick;
                let updated = EvalCacheSlot {
                    key: slot.key,
                    value_digest_hi: slot.value_digest_hi,
                    value_digest_lo: slot.value_digest_lo,
                    last_used_tick: tick,
                };
                cache.slots.set(i, updated);
                return (cache, Some(i));
            }
            i = i + 1;
        }
        (cache, None)
    }

    /// Insert or replace an evaluated result digest, evicting the globally
    /// least-recently-used slot when at capacity.
    pub fn insert_or_replace(
        self,
        key: EvalCacheKey,
        value_digest_hi: u128,
        value_digest_lo: u128,
    ) -> (res: (Self, EvalInsertOutcome))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.cap_spec() == self.cap_spec(),
            res.0.slots_view().len() <= res.0.cap_spec(),
            match res.1 {
                EvalInsertOutcome::Replaced { slot_idx } => {
                    (slot_idx as int) < res.0.slots_view().len()
                        && res.0.slots_view().len() == self.slots_view().len()
                        && res.0.slots_view()[slot_idx as int].key == key
                        && res.0.slots_view()[slot_idx as int].value_digest_hi == value_digest_hi
                        && res.0.slots_view()[slot_idx as int].value_digest_lo == value_digest_lo
                },
                EvalInsertOutcome::Inserted { slot_idx } => {
                    (slot_idx as int) == self.slots_view().len()
                        && res.0.slots_view().len() == self.slots_view().len() + 1
                        && res.0.slots_view()[slot_idx as int].key == key
                },
                EvalInsertOutcome::EvictedLruAndInserted { slot_idx } => {
                    self.slots_view().len() == res.0.cap_spec()
                        && res.0.slots_view().len() == res.0.cap_spec()
                        && (slot_idx as int) < res.0.slots_view().len()
                        && res.0.slots_view()[slot_idx as int].key == key
                        && (forall|k: int| 0 <= k < self.slots_view().len()
                            ==> self.slots_view()[slot_idx as int].last_used_tick
                                <= self.slots_view()[k].last_used_tick)
                },
            },
    {
        let mut cache = self;
        let n = cache.slots.len();
        let mut i: usize = 0;
        while i < n
            invariant
                cache.wf(),
                cache.slots_view() == self.slots_view(),
                cache.cap_spec() == self.cap_spec(),
                cache.clock_spec() == self.clock_spec(),
                n == cache.slots.len(),
                0 <= i <= n,
                forall|k: int| 0 <= k < (i as int) ==> cache.slots_view()[k].key != key,
            decreases n - i,
        {
            if cache.slots[i].key.equals(&key) {
                let tick = Self::bump(cache.next_tick);
                cache.next_tick = tick;
                let entry = EvalCacheSlot {
                    key,
                    value_digest_hi,
                    value_digest_lo,
                    last_used_tick: tick,
                };
                cache.slots.set(i, entry);
                return (cache, EvalInsertOutcome::Replaced { slot_idx: i });
            }
            i = i + 1;
        }

        if n < cache.capacity {
            let tick = Self::bump(cache.next_tick);
            cache.next_tick = tick;
            let entry = EvalCacheSlot {
                key,
                value_digest_hi,
                value_digest_lo,
                last_used_tick: tick,
            };
            cache.slots.push(entry);
            return (cache, EvalInsertOutcome::Inserted { slot_idx: n });
        }

        let mut lru_idx: usize = 0;
        let mut lru_tick: u64 = cache.slots[0].last_used_tick;
        let mut j: usize = 1;
        while j < n
            invariant
                cache.wf(),
                cache.slots_view() == self.slots_view(),
                cache.cap_spec() == self.cap_spec(),
                cache.clock_spec() == self.clock_spec(),
                n == cache.slots.len(),
                n == cache.capacity,
                n >= 1,
                0 <= lru_idx < n,
                lru_tick == cache.slots_view()[lru_idx as int].last_used_tick,
                1 <= j <= n,
                forall|k: int| 0 <= k < (n as int) ==> cache.slots_view()[k].key != key,
                forall|k: int| 0 <= k < (j as int) ==> lru_tick <= cache.slots_view()[k].last_used_tick,
            decreases n - j,
        {
            let candidate_tick = cache.slots[j].last_used_tick;
            if candidate_tick < lru_tick {
                lru_idx = j;
                lru_tick = candidate_tick;
            }
            j = j + 1;
        }

        let tick = Self::bump(cache.next_tick);
        cache.next_tick = tick;
        let entry = EvalCacheSlot {
            key,
            value_digest_hi,
            value_digest_lo,
            last_used_tick: tick,
        };
        cache.slots.set(lru_idx, entry);
        (cache, EvalInsertOutcome::EvictedLruAndInserted { slot_idx: lru_idx })
    }
}

/// 3-tier Nix-eval cache resolution decision.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum EvalCacheAction {
    /// Serve BLAKE3-verified local cache hit (0 Nix evals, 0 network calls).
    ServeLocal,
    /// Serve BLAKE3-verified Aspen LAN QUIC fleet hit and persist locally (0 Nix evals).
    ServeFromAspenAndSaveLocal,
    /// Execute real upstream `nix eval`, verify exit 0, and publish to local + Aspen CAS.
    EvaluateAndPublish,
}

/// Decide the 3-tier Nix-eval cache action.
///
/// Formally proves:
/// - Unverified / digest-mismatched bytes are NEVER served from local or Aspen cache.
/// - Verified local hits always avoid network and Nix evaluation.
/// - Verified Aspen hits avoid Nix evaluation.
pub const fn decide_eval_cache_action(
    local_hit: bool,
    local_digest_ok: bool,
    aspen_hit: bool,
    aspen_digest_ok: bool,
) -> (action: EvalCacheAction)
    ensures
        (action == EvalCacheAction::ServeLocal) <==> (local_hit && local_digest_ok),
        (action == EvalCacheAction::ServeFromAspenAndSaveLocal)
            <==> (!(local_hit && local_digest_ok) && aspen_hit && aspen_digest_ok),
        (!local_digest_ok ==> action != EvalCacheAction::ServeLocal),
        (!aspen_digest_ok ==> action != EvalCacheAction::ServeFromAspenAndSaveLocal),
{
    if local_hit && local_digest_ok {
        EvalCacheAction::ServeLocal
    } else if aspen_hit && aspen_digest_ok {
        EvalCacheAction::ServeFromAspenAndSaveLocal
    } else {
        EvalCacheAction::EvaluateAndPublish
    }
}

/// Verified facts observed during a transparent `cache.nixos.org` -> Aspen CAS pull-through.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct PullThroughFacts {
    pub local_present: bool,
    pub aspen_hit: bool,
    pub aspen_blake3_ok: bool,
    pub upstream_hit: bool,
    pub upstream_nar_sha256_ok: bool,
    pub upstream_sig_ok: bool,
    pub size_within_bound: bool,
}

/// Verified action for the transparent `cache.nixos.org` -> Aspen LAN QUIC pull-through.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum PullThroughAction {
    /// Already materialized in local store / local cache (0 network I/O).
    ServeLocal,
    /// Verified BLAKE3 hit fetched over pooled Ed25519-pinned Aspen LAN QUIC.
    ServeFromAspen,
    /// Verified signed `.narinfo` + SHA-256 NAR from upstream `cache.nixos.org`;
    /// safe to publish into Aspen LAN QUIC CAS for all fleet peers.
    ServeUpstreamAndPublishToAspen,
    /// Fail closed: reject missing, unsigned, digest-mismatched, or oversized artifacts.
    RejectFailClosed,
}

/// Pure specification of `decide_pull_through_action`.
pub open spec fn decide_pull_through_action_spec(facts: PullThroughFacts) -> PullThroughAction {
    if facts.local_present {
        PullThroughAction::ServeLocal
    } else if facts.aspen_hit && facts.aspen_blake3_ok && facts.size_within_bound {
        PullThroughAction::ServeFromAspen
    } else if facts.upstream_hit
        && facts.upstream_nar_sha256_ok
        && facts.upstream_sig_ok
        && facts.size_within_bound
    {
        PullThroughAction::ServeUpstreamAndPublishToAspen
    } else {
        PullThroughAction::RejectFailClosed
    }
}

/// Pure verified decision function governing `cache.nixos.org` -> Aspen CAS pull-through.
///
/// Proves:
/// 1. Strict tier ordering: Local > Verified Aspen > Verified Upstream > Fail-Closed.
/// 2. Corrupted Aspen bytes (`!aspen_blake3_ok`) are NEVER served.
/// 3. Unverified, unsigned, SHA-256-mismatched, or oversized upstream bytes are
///    NEVER published to Aspen CAS.
pub const fn decide_pull_through_action(facts: PullThroughFacts) -> (action: PullThroughAction)
    ensures
        action == decide_pull_through_action_spec(facts),
        facts.local_present ==> action == PullThroughAction::ServeLocal,
        (!facts.local_present && facts.aspen_hit && facts.aspen_blake3_ok && facts.size_within_bound)
            ==> action == PullThroughAction::ServeFromAspen,
        (action == PullThroughAction::ServeFromAspen)
            ==> (!facts.local_present && facts.aspen_hit && facts.aspen_blake3_ok && facts.size_within_bound),
        (action == PullThroughAction::ServeUpstreamAndPublishToAspen)
            ==> (!facts.local_present
                && facts.upstream_hit
                && facts.upstream_nar_sha256_ok
                && facts.upstream_sig_ok
                && facts.size_within_bound),
{
    if facts.local_present {
        PullThroughAction::ServeLocal
    } else if facts.aspen_hit && facts.aspen_blake3_ok && facts.size_within_bound {
        PullThroughAction::ServeFromAspen
    } else if facts.upstream_hit
        && facts.upstream_nar_sha256_ok
        && facts.upstream_sig_ok
        && facts.size_within_bound
    {
        PullThroughAction::ServeUpstreamAndPublishToAspen
    } else {
        PullThroughAction::RejectFailClosed
    }
}

/// Formal security theorem: no unverified, unsigned, digest-mismatched, or oversized
/// upstream artifact can EVER be published into the Aspen fleet CAS.
pub proof fn theorem_never_publish_unverified_to_aspen(facts: PullThroughFacts)
    requires
        !facts.upstream_hit || !facts.upstream_nar_sha256_ok || !facts.upstream_sig_ok || !facts.size_within_bound,
    ensures
        decide_pull_through_action_spec(facts) != PullThroughAction::ServeUpstreamAndPublishToAspen,
{
}

/// 768-bit cryptographic fingerprint binding a flake devShell lock to exact
/// `flake.nix`, `flake.lock`, and `(attr, system)` inputs.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct DevShellLockFingerprint {
    pub flake_nix_hi: u128,
    pub flake_nix_lo: u128,
    pub flake_lock_hi: u128,
    pub flake_lock_lo: u128,
    pub attr_system_hi: u128,
    pub attr_system_lo: u128,
}

impl DevShellLockFingerprint {
    pub const fn new(
        flake_nix_hi: u128,
        flake_nix_lo: u128,
        flake_lock_hi: u128,
        flake_lock_lo: u128,
        attr_system_hi: u128,
        attr_system_lo: u128,
    ) -> (out: Self)
        ensures
            out.flake_nix_hi == flake_nix_hi,
            out.flake_nix_lo == flake_nix_lo,
            out.flake_lock_hi == flake_lock_hi,
            out.flake_lock_lo == flake_lock_lo,
            out.attr_system_hi == attr_system_hi,
            out.attr_system_lo == attr_system_lo,
    {
        Self {
            flake_nix_hi,
            flake_nix_lo,
            flake_lock_hi,
            flake_lock_lo,
            attr_system_hi,
            attr_system_lo,
        }
    }

    pub const fn equals(&self, other: &Self) -> (eq: bool)
        ensures
            eq == (*self == *other),
    {
        self.flake_nix_hi == other.flake_nix_hi
            && self.flake_nix_lo == other.flake_nix_lo
            && self.flake_lock_hi == other.flake_lock_hi
            && self.flake_lock_lo == other.flake_lock_lo
            && self.attr_system_hi == other.attr_system_hi
            && self.attr_system_lo == other.attr_system_lo
    }
}

/// Verified decision for cold-flake auto-locking `direnv` / `devshell`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum DevShellAutoLockAction {
    /// Existing lock matches exact `(flake.nix, flake.lock, attr, system)` fingerprint
    /// and referenced store paths are present: reuse in <1 ms with 0 Nix invocations.
    ReuseExistingLock,
    /// Cold flake (no lock yet), edited `flake.nix` / `flake.lock`, or GC'd store path:
    /// automatically materialize via upstream Nix and atomically write `.mantle/devshell-lock/<name>.json`.
    MaterializeAndWriteLockAtomically,
}

/// Pure specification of `decide_devshell_autolock`.
pub open spec fn decide_devshell_autolock_spec(
    has_existing_lock: bool,
    existing_fp: DevShellLockFingerprint,
    current_fp: DevShellLockFingerprint,
    store_paths_present: bool,
) -> DevShellAutoLockAction {
    if has_existing_lock && existing_fp == current_fp && store_paths_present {
        DevShellAutoLockAction::ReuseExistingLock
    } else {
        DevShellAutoLockAction::MaterializeAndWriteLockAtomically
    }
}

/// Pure verified decision function for zero-manual-step cold-flake devShell auto-locking.
///
/// Proves:
/// 1. `ReuseExistingLock` occurs iff an existing lock is present, its 768-bit
///    fingerprint matches `current_fp` bit-for-bit, and store paths are present.
/// 2. Cold flakes (`!has_existing_lock`) and mutated flakes (`existing_fp != current_fp`)
///    ALWAYS trigger `MaterializeAndWriteLockAtomically` (never serve stale env).
pub const fn decide_devshell_autolock(
    has_existing_lock: bool,
    existing_fp: DevShellLockFingerprint,
    current_fp: DevShellLockFingerprint,
    store_paths_present: bool,
) -> (action: DevShellAutoLockAction)
    ensures
        action == decide_devshell_autolock_spec(has_existing_lock, existing_fp, current_fp, store_paths_present),
        (action == DevShellAutoLockAction::ReuseExistingLock)
            <==> (has_existing_lock && existing_fp == current_fp && store_paths_present),
        (!has_existing_lock ==> action == DevShellAutoLockAction::MaterializeAndWriteLockAtomically),
        ((existing_fp != current_fp || !store_paths_present)
            ==> action == DevShellAutoLockAction::MaterializeAndWriteLockAtomically),
{
    if has_existing_lock && existing_fp.equals(&current_fp) && store_paths_present {
        DevShellAutoLockAction::ReuseExistingLock
    } else {
        DevShellAutoLockAction::MaterializeAndWriteLockAtomically
    }
}

/// Formal theorem: changing any single bit of `flake.nix`, `flake.lock`, `attr`,
/// or `system` invalidates the lock and forces atomic refresh.
pub proof fn theorem_autolock_never_serves_stale(
    has_existing_lock: bool,
    existing_fp: DevShellLockFingerprint,
    current_fp: DevShellLockFingerprint,
    store_paths_present: bool,
)
    requires
        !has_existing_lock || existing_fp != current_fp || !store_paths_present,
    ensures
        decide_devshell_autolock_spec(has_existing_lock, existing_fp, current_fp, store_paths_present)
            == DevShellAutoLockAction::MaterializeAndWriteLockAtomically,
{
}

} // verus!
