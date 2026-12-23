//! Formally verified Ed25519-pinned QUIC connection pool index and bounded
//! fail-closed RPC retry state machine.
//!
//! This module is single-source dual-compiled:
//! - Under Verus (`verus --crate-type=lib --no-cheating crates/crunch-rust-cache-core/src/quic_pool.rs`),
//!   Z3 SMT machine-checks every `exec` function, invariant, and `proof` theorem
//!   with zero `assume`, zero `admit`, and zero `external_body`.
//! - Under `cargo`/`rustc`, `vstd` erases all ghost/spec/proof constructs at
//!   compile time so `CasIrohClient` executes the exact verified Rust code with
//!   zero runtime overhead.

use vstd::prelude::*;

verus! {

/// Hard upper bound on simultaneously pooled live Ed25519-pinned QUIC connections
/// per `CasIrohClient` (prevents unbounded file descriptor / memory growth).
pub const MAX_POOLED_QUIC_CONNECTIONS: usize = 64;

/// Canonical ALPN tag for `/onix/mantle-cas/1`.
pub const ALPN_TAG_IROH_CAS_V1: u8 = 1;

/// Exact cryptographic + network identity key for a pooled QUIC connection.
///
/// The 256-bit Ed25519 endpoint ID is represented losslessly as
/// `(endpoint_id_hi, endpoint_id_lo)` alongside the validated IPv4 address,
/// UDP port, and TLS 1.3 ALPN tag.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct PoolKey {
    pub endpoint_id_hi: u128,
    pub endpoint_id_lo: u128,
    pub ipv4_bits: u32,
    pub port: u16,
    pub alpn_tag: u8,
}

impl PoolKey {
    /// Construct a `PoolKey` from its lossless scalar components.
    pub const fn new(
        endpoint_id_hi: u128,
        endpoint_id_lo: u128,
        ipv4_bits: u32,
        port: u16,
        alpn_tag: u8,
    ) -> (out: Self)
        ensures
            out.endpoint_id_hi == endpoint_id_hi,
            out.endpoint_id_lo == endpoint_id_lo,
            out.ipv4_bits == ipv4_bits,
            out.port == port,
            out.alpn_tag == alpn_tag,
    {
        Self {
            endpoint_id_hi,
            endpoint_id_lo,
            ipv4_bits,
            port,
            alpn_tag,
        }
    }

    /// Formally verified structural equality on all 5 identity fields.
    pub const fn equals(&self, other: &Self) -> (eq: bool)
        ensures
            eq == (*self == *other),
    {
        self.endpoint_id_hi == other.endpoint_id_hi
            && self.endpoint_id_lo == other.endpoint_id_lo
            && self.ipv4_bits == other.ipv4_bits
            && self.port == other.port
            && self.alpn_tag == other.alpn_tag
    }

    /// True iff this key binds the same 256-bit Ed25519 endpoint ID as `(hi, lo)`
    /// but targets a different `(ipv4_bits, port)` socket address.
    pub open spec fn endpoint_addr_mismatch(
        self,
        endpoint_id_hi: u128,
        endpoint_id_lo: u128,
        new_ipv4_bits: u32,
        new_port: u16,
    ) -> bool {
        self.endpoint_id_hi == endpoint_id_hi
            && self.endpoint_id_lo == endpoint_id_lo
            && (self.ipv4_bits != new_ipv4_bits || self.port != new_port)
    }
}

/// Metadata stored per pooled live QUIC connection slot.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct PoolSlotMeta {
    pub key: PoolKey,
    pub conn_id: u64,
    pub last_used_tick: u64,
}

/// Result of querying `QuicPoolIndex::lookup_and_touch`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum PoolLookupDecision {
    /// Reuse the live connection at `slot_idx` whose pinned identity matches `key`.
    Reuse { slot_idx: usize, conn_id: u64 },
    /// No pooled entry exists for `key`; caller must dial a fresh Ed25519-pinned connection.
    DialFresh,
}

/// Result of inserting a freshly handshaked connection into `QuicPoolIndex`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum PoolInsertOutcome {
    /// Replaced an existing slot for the same `key`; caller must close `evicted_conn_id`.
    Replaced { slot_idx: usize, evicted_conn_id: u64 },
    /// Appended into a free slot (`slot_idx == old_len`).
    Inserted { slot_idx: usize },
    /// Pool was at capacity; replaced the globally least-recently-used slot `slot_idx`.
    EvictedLruAndInserted { slot_idx: usize, evicted_conn_id: u64 },
    /// Rejected because `conn_id` is already registered in the pool (aliasing prevented).
    DuplicateConnIdRejected,
}

/// Formally verified bounded LRU index mirroring the shell's `Vec<quinn::Connection>`
/// in strict 1:1 slot order using pure value transitions `(Self -> (Self, Output))`.
#[derive(Debug)]
pub struct QuicPoolIndex {
    slots: Vec<PoolSlotMeta>,
    capacity: usize,
    next_tick: u64,
}

impl QuicPoolIndex {
    /// View of the underlying slot sequence for specification and proof.
    pub closed spec fn slots_view(&self) -> Seq<PoolSlotMeta> {
        self.slots@
    }

    /// Configured maximum capacity.
    pub closed spec fn cap_spec(&self) -> usize {
        self.capacity
    }

    /// Monotonic logical clock bound.
    pub closed spec fn clock_spec(&self) -> u64 {
        self.next_tick
    }

    /// Master inductive invariant preserved by every pool transition:
    /// 1. `1 <= capacity <= MAX_POOLED_QUIC_CONNECTIONS`
    /// 2. `slots.len() <= capacity` (strict DoS / FD bound)
    /// 3. Pairwise-unique `(Ed25519 endpoint_id, IPv4, port, ALPN)` keys
    /// 4. Pairwise-unique `conn_id` tokens (zero slot aliasing)
    /// 5. Every slot's `last_used_tick <= next_tick`
    pub open spec fn wf(&self) -> bool {
        1 <= self.cap_spec()
            && self.cap_spec() <= MAX_POOLED_QUIC_CONNECTIONS
            && self.slots_view().len() <= self.cap_spec()
            && (forall|i: int, j: int|
                0 <= i < j < self.slots_view().len()
                    ==> self.slots_view()[i].key != self.slots_view()[j].key)
            && (forall|i: int, j: int|
                0 <= i < j < self.slots_view().len()
                    ==> self.slots_view()[i].conn_id != self.slots_view()[j].conn_id)
            && (forall|i: int|
                0 <= i < self.slots_view().len()
                    ==> self.slots_view()[i].last_used_tick <= self.clock_spec())
    }

    /// Construct an empty bounded pool index.
    pub fn new(capacity: usize) -> (out: Self)
        requires
            1 <= capacity <= MAX_POOLED_QUIC_CONNECTIONS,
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

    /// Current number of pooled connection slots.
    pub fn len(&self) -> (out: usize)
        requires
            self.wf(),
        ensures
            out == self.slots_view().len(),
            out <= self.cap_spec(),
    {
        self.slots.len()
    }

    /// Whether the pool currently holds zero connections.
    pub fn is_empty(&self) -> (out: bool)
        requires
            self.wf(),
        ensures
            out == (self.slots_view().len() == 0),
    {
        self.slots.len() == 0
    }

    /// Saturating logical clock increment (`u64::MAX`-safe with zero overflow precondition).
    const fn next_clock_value(cur: u64) -> (next: u64)
        ensures
            next >= cur,
    {
        if cur < u64::MAX { cur + 1 } else { u64::MAX }
    }

    /// Look up `key` in the pool and update its LRU timestamp on hit.
    ///
    /// Proves:
    /// - Cryptographic Pin Soundness: `Reuse { slot_idx, conn_id }` guarantees
    ///   exact equality on all 256 Ed25519 key bits, IPv4, port, and ALPN.
    /// - Completeness: `DialFresh` guarantees no slot matches `key`.
    pub fn lookup_and_touch(self, key: PoolKey) -> (res: (Self, PoolLookupDecision))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.cap_spec() == self.cap_spec(),
            res.0.slots_view().len() == self.slots_view().len(),
            forall|k: int|
                0 <= k < res.0.slots_view().len() ==> (
                    res.0.slots_view()[k].key == self.slots_view()[k].key
                    && res.0.slots_view()[k].conn_id == self.slots_view()[k].conn_id
                ),
            match res.1 {
                PoolLookupDecision::Reuse { slot_idx, conn_id } => {
                    (slot_idx as int) < res.0.slots_view().len()
                        && res.0.slots_view()[slot_idx as int].key == key
                        && res.0.slots_view()[slot_idx as int].conn_id == conn_id
                        && res.0.slots_view()[slot_idx as int].last_used_tick == res.0.clock_spec()
                },
                PoolLookupDecision::DialFresh => {
                    forall|k: int| 0 <= k < res.0.slots_view().len() ==> res.0.slots_view()[k].key != key
                },
            },
    {
        let mut pool = self;
        let n = pool.slots.len();
        let mut i: usize = 0;
        while i < n
            invariant
                pool.wf(),
                pool.slots_view() == self.slots_view(),
                pool.cap_spec() == self.cap_spec(),
                pool.clock_spec() == self.clock_spec(),
                n == pool.slots.len(),
                0 <= i <= n,
                forall|k: int| 0 <= k < (i as int) ==> pool.slots_view()[k].key != key,
            decreases n - i,
        {
            let slot = pool.slots[i];
            if slot.key.equals(&key) {
                let tick = Self::next_clock_value(pool.next_tick);
                pool.next_tick = tick;
                let updated = PoolSlotMeta {
                    key: slot.key,
                    conn_id: slot.conn_id,
                    last_used_tick: tick,
                };
                pool.slots.set(i, updated);
                return (
                    pool,
                    PoolLookupDecision::Reuse {
                        slot_idx: i,
                        conn_id: slot.conn_id,
                    },
                );
            }
            i = i + 1;
        }
        (pool, PoolLookupDecision::DialFresh)
    }

    /// Insert a freshly handshaked connection `(key, conn_id)` into the pool,
    /// replacing any existing entry for `key`, or evicting the globally
    /// least-recently-used slot when at capacity.
    ///
    /// Proves:
    /// - Inductive `wf()` preservation and strict `len <= capacity` cap.
    /// - Zero `conn_id` aliasing (rejects duplicate `conn_id` without mutating state).
    /// - Exact LRU minimality on capacity eviction.
    /// - Post-insert existence of `(key, conn_id)` at the returned `slot_idx`.
    pub fn insert_or_replace(self, key: PoolKey, conn_id: u64) -> (res: (Self, PoolInsertOutcome))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.cap_spec() == self.cap_spec(),
            res.0.slots_view().len() <= res.0.cap_spec(),
            match res.1 {
                PoolInsertOutcome::DuplicateConnIdRejected => {
                    res.0.slots_view() == self.slots_view()
                        && exists|k: int| 0 <= k < res.0.slots_view().len()
                            && res.0.slots_view()[k].conn_id == conn_id
                },
                PoolInsertOutcome::Replaced { slot_idx, evicted_conn_id } => {
                    (slot_idx as int) < res.0.slots_view().len()
                        && res.0.slots_view().len() == self.slots_view().len()
                        && self.slots_view()[slot_idx as int].key == key
                        && self.slots_view()[slot_idx as int].conn_id == evicted_conn_id
                        && res.0.slots_view()[slot_idx as int].key == key
                        && res.0.slots_view()[slot_idx as int].conn_id == conn_id
                },
                PoolInsertOutcome::Inserted { slot_idx } => {
                    (slot_idx as int) == self.slots_view().len()
                        && res.0.slots_view().len() == self.slots_view().len() + 1
                        && res.0.slots_view()[slot_idx as int].key == key
                        && res.0.slots_view()[slot_idx as int].conn_id == conn_id
                },
                PoolInsertOutcome::EvictedLruAndInserted { slot_idx, evicted_conn_id } => {
                    self.slots_view().len() == res.0.cap_spec()
                        && res.0.slots_view().len() == res.0.cap_spec()
                        && (slot_idx as int) < res.0.slots_view().len()
                        && self.slots_view()[slot_idx as int].conn_id == evicted_conn_id
                        && res.0.slots_view()[slot_idx as int].key == key
                        && res.0.slots_view()[slot_idx as int].conn_id == conn_id
                        && (forall|k: int| 0 <= k < self.slots_view().len()
                            ==> self.slots_view()[slot_idx as int].last_used_tick
                                <= self.slots_view()[k].last_used_tick)
                },
            },
    {
        let mut pool = self;
        let n = pool.slots.len();

        // 1. Guard against duplicate `conn_id` aliasing unconditionally.
        let mut c: usize = 0;
        while c < n
            invariant
                pool.wf(),
                pool.slots_view() == self.slots_view(),
                pool.cap_spec() == self.cap_spec(),
                pool.clock_spec() == self.clock_spec(),
                n == pool.slots.len(),
                0 <= c <= n,
                forall|k: int| 0 <= k < (c as int) ==> pool.slots_view()[k].conn_id != conn_id,
            decreases n - c,
        {
            if pool.slots[c].conn_id == conn_id {
                return (pool, PoolInsertOutcome::DuplicateConnIdRejected);
            }
            c = c + 1;
        }

        // 2. Replace existing slot if `key` is already present.
        let mut i: usize = 0;
        while i < n
            invariant
                pool.wf(),
                pool.slots_view() == self.slots_view(),
                pool.cap_spec() == self.cap_spec(),
                pool.clock_spec() == self.clock_spec(),
                n == pool.slots.len(),
                0 <= i <= n,
                forall|k: int| 0 <= k < (n as int) ==> pool.slots_view()[k].conn_id != conn_id,
                forall|k: int| 0 <= k < (i as int) ==> pool.slots_view()[k].key != key,
            decreases n - i,
        {
            let existing = pool.slots[i];
            if existing.key.equals(&key) {
                let tick = Self::next_clock_value(pool.next_tick);
                pool.next_tick = tick;
                let entry = PoolSlotMeta {
                    key,
                    conn_id,
                    last_used_tick: tick,
                };
                pool.slots.set(i, entry);
                return (
                    pool,
                    PoolInsertOutcome::Replaced {
                        slot_idx: i,
                        evicted_conn_id: existing.conn_id,
                    },
                );
            }
            i = i + 1;
        }

        // 3. Append if below capacity.
        if n < pool.capacity {
            let tick = Self::next_clock_value(pool.next_tick);
            pool.next_tick = tick;
            let entry = PoolSlotMeta {
                key,
                conn_id,
                last_used_tick: tick,
            };
            pool.slots.push(entry);
            return (pool, PoolInsertOutcome::Inserted { slot_idx: n });
        }

        // 4. Pool is full (`n == pool.capacity >= 1`): find the globally minimum
        //    `last_used_tick` slot and replace it in place.
        let mut lru_idx: usize = 0;
        let mut lru_tick: u64 = pool.slots[0].last_used_tick;
        let mut j: usize = 1;
        while j < n
            invariant
                pool.wf(),
                pool.slots_view() == self.slots_view(),
                pool.cap_spec() == self.cap_spec(),
                pool.clock_spec() == self.clock_spec(),
                n == pool.slots.len(),
                n == pool.capacity,
                n >= 1,
                0 <= lru_idx < n,
                lru_tick == pool.slots_view()[lru_idx as int].last_used_tick,
                1 <= j <= n,
                forall|k: int| 0 <= k < (n as int) ==> pool.slots_view()[k].conn_id != conn_id,
                forall|k: int| 0 <= k < (n as int) ==> pool.slots_view()[k].key != key,
                forall|k: int| 0 <= k < (j as int) ==> lru_tick <= pool.slots_view()[k].last_used_tick,
            decreases n - j,
        {
            let candidate_tick = pool.slots[j].last_used_tick;
            if candidate_tick < lru_tick {
                lru_idx = j;
                lru_tick = candidate_tick;
            }
            j = j + 1;
        }

        let evicted_conn_id = pool.slots[lru_idx].conn_id;
        let tick = Self::next_clock_value(pool.next_tick);
        pool.next_tick = tick;
        let entry = PoolSlotMeta {
            key,
            conn_id,
            last_used_tick: tick,
        };
        pool.slots.set(lru_idx, entry);
        (
            pool,
            PoolInsertOutcome::EvictedLruAndInserted {
                slot_idx: lru_idx,
                evicted_conn_id,
            },
        )
    }

    /// Compare-and-swap eviction: removes a slot ONLY if both `key` AND `conn_id`
    /// match. Guarantees that a stale task failing on an old `conn_id` can NEVER
    /// evict a newer connection installed concurrently for the same `key`.
    pub fn evict_matching(self, key: PoolKey, conn_id: u64) -> (res: (Self, Option<usize>))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.cap_spec() == self.cap_spec(),
            match res.1 {
                Some(idx) => {
                    (idx as int) < self.slots_view().len()
                        && self.slots_view()[idx as int].key == key
                        && self.slots_view()[idx as int].conn_id == conn_id
                        && res.0.slots_view() == self.slots_view().remove(idx as int)
                        && (forall|k: int| 0 <= k < res.0.slots_view().len()
                            ==> res.0.slots_view()[k].conn_id != conn_id)
                },
                None => {
                    res.0.slots_view() == self.slots_view()
                        && (forall|k: int| 0 <= k < res.0.slots_view().len()
                            ==> !(res.0.slots_view()[k].key == key
                                && res.0.slots_view()[k].conn_id == conn_id))
                },
            },
            // Race-free preservation: any slot with a different `conn_id` survives intact.
            forall|k: int|
                0 <= k < self.slots_view().len()
                    && self.slots_view()[k].conn_id != conn_id
                    ==> exists|m: int|
                        0 <= m < res.0.slots_view().len()
                            && res.0.slots_view()[m] == self.slots_view()[k],
    {
        let mut pool = self;
        let n = pool.slots.len();
        let mut i: usize = 0;
        while i < n
            invariant
                pool.wf(),
                pool.slots_view() == self.slots_view(),
                pool.cap_spec() == self.cap_spec(),
                pool.clock_spec() == self.clock_spec(),
                n == pool.slots.len(),
                0 <= i <= n,
                forall|k: int|
                    0 <= k < (i as int)
                        ==> !(pool.slots_view()[k].key == key && pool.slots_view()[k].conn_id == conn_id),
            decreases n - i,
        {
            if pool.slots[i].key.equals(&key) && pool.slots[i].conn_id == conn_id {
                let _ = pool.slots.remove(i);
                assert forall|k: int|
                    0 <= k < self.slots_view().len() && self.slots_view()[k].conn_id != conn_id
                    implies exists|m: int|
                        0 <= m < pool.slots_view().len()
                            && pool.slots_view()[m] == self.slots_view()[k]
                by {
                    if k < (i as int) {
                        assert(pool.slots_view()[k] == self.slots_view()[k]);
                    } else {
                        assert(k != (i as int));
                        let m = k - 1;
                        assert(0 <= m < pool.slots_view().len());
                        assert(pool.slots_view()[m] == self.slots_view()[k]);
                    }
                };
                return (pool, Some(i));
            }
            i = i + 1;
        }
        (pool, None)
    }

    /// Evict every pooled slot pinned to `(endpoint_id_hi, endpoint_id_lo)` whose
    /// socket address differs from `(new_ipv4_bits, new_port)`.
    ///
    /// Returns the sequence of slot indices removed in exact order of removal so
    /// the shell can mirror `conns.remove(idx)` in 1:1 lockstep.
    ///
    /// Proves:
    /// - Zero mismatched slots for that Ed25519 endpoint remain in the pool.
    /// - Every returned removal index is strictly in bounds for sequential removal.
    pub fn evict_endpoint_mismatch(
        self,
        endpoint_id_hi: u128,
        endpoint_id_lo: u128,
        new_ipv4_bits: u32,
        new_port: u16,
    ) -> (res: (Self, Vec<usize>))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.cap_spec() == self.cap_spec(),
            res.0.slots_view().len() + res.1@.len() == self.slots_view().len(),
            forall|k: int|
                0 <= k < res.0.slots_view().len()
                    ==> !res.0.slots_view()[k].key.endpoint_addr_mismatch(
                        endpoint_id_hi,
                        endpoint_id_lo,
                        new_ipv4_bits,
                        new_port,
                    ),
            forall|r: int|
                0 <= r < res.1@.len()
                    ==> (res.1@[r] as int) < self.slots_view().len() - r,
    {
        let mut pool = self;
        let mut removed: Vec<usize> = Vec::new();
        let mut i: usize = 0;
        while i < pool.slots.len()
            invariant
                pool.wf(),
                pool.cap_spec() == self.cap_spec(),
                0 <= i <= pool.slots.len(),
                pool.slots_view().len() + removed@.len() == self.slots_view().len(),
                forall|k: int|
                    0 <= k < (i as int)
                        ==> !pool.slots_view()[k].key.endpoint_addr_mismatch(
                            endpoint_id_hi,
                            endpoint_id_lo,
                            new_ipv4_bits,
                            new_port,
                        ),
                forall|r: int|
                    0 <= r < removed@.len()
                        ==> (removed@[r] as int) < self.slots_view().len() - r,
            decreases pool.slots.len() - i,
        {
            let k = pool.slots[i].key;
            if k.endpoint_id_hi == endpoint_id_hi
                && k.endpoint_id_lo == endpoint_id_lo
                && (k.ipv4_bits != new_ipv4_bits || k.port != new_port)
            {
                let _ = pool.slots.remove(i);
                removed.push(i);
            } else {
                i = i + 1;
            }
        }
        (pool, removed)
    }

    /// Clear all slots from the pool while preserving capacity and monotonicity.
    pub fn clear(self) -> (out: Self)
        requires
            self.wf(),
        ensures
            out.wf(),
            out.slots_view().len() == 0,
            out.cap_spec() == self.cap_spec(),
    {
        let mut pool = self;
        pool.slots.clear();
        pool
    }
}

/// Execution state of a single logical CAS RPC over the pooled QUIC client.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RpcAttemptState {
    pub from_pool: bool,
    pub dials_so_far: u8,
    pub attempts_so_far: u8,
}

impl RpcAttemptState {
    pub open spec fn start_pool_hit_spec() -> Self {
        Self {
            from_pool: true,
            dials_so_far: 0,
            attempts_so_far: 1,
        }
    }

    pub open spec fn start_cold_dial_spec() -> Self {
        Self {
            from_pool: false,
            dials_so_far: 1,
            attempts_so_far: 1,
        }
    }

    pub open spec fn after_stale_retry_dial_spec() -> Self {
        Self {
            from_pool: false,
            dials_so_far: 1,
            attempts_so_far: 2,
        }
    }

    /// Initial state when an RPC acquires a live connection from the pool (0 dials).
    pub const fn start_pool_hit() -> (out: Self)
        ensures
            out == Self::start_pool_hit_spec(),
            out.from_pool,
            out.dials_so_far == 0,
            out.attempts_so_far == 1,
            out.valid(),
    {
        Self {
            from_pool: true,
            dials_so_far: 0,
            attempts_so_far: 1,
        }
    }

    /// Initial state when an RPC performs a cold QUIC handshake dial (1 dial).
    pub const fn start_cold_dial() -> (out: Self)
        ensures
            out == Self::start_cold_dial_spec(),
            !out.from_pool,
            out.dials_so_far == 1,
            out.attempts_so_far == 1,
            out.valid(),
    {
        Self {
            from_pool: false,
            dials_so_far: 1,
            attempts_so_far: 1,
        }
    }

    /// State after evicting a stale pooled connection and dialing a single fresh link.
    pub const fn after_stale_retry_dial() -> (out: Self)
        ensures
            out == Self::after_stale_retry_dial_spec(),
            !out.from_pool,
            out.dials_so_far == 1,
            out.attempts_so_far == 2,
            out.valid(),
    {
        Self {
            from_pool: false,
            dials_so_far: 1,
            attempts_so_far: 2,
        }
    }

    /// Valid state invariant: at most 2 attempts and at most 1 dial per RPC;
    /// pooled attempts never have a prior dial.
    pub open spec fn valid(self) -> bool {
        (self.from_pool && self.dials_so_far == 0 && self.attempts_so_far == 1)
            || (!self.from_pool && self.dials_so_far == 1
                && (self.attempts_so_far == 1 || self.attempts_so_far == 2))
    }
}

/// Classification of a single QUIC stream RPC outcome.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum RpcOutcomeClass {
    /// Valid 2xx application response (integrity verified).
    Success,
    /// Valid 404 Not Found application response.
    NotFound,
    /// Cryptographic / protocol / integrity failure (e.g., BLAKE3 digest mismatch,
    /// Bao Merkle chunk rejection, payload bound exceeded, malformed framing).
    ProtocolOrIntegrityFailure,
    /// Server-side HTTP error (e.g., 4xx/5xx) over an intact QUIC stream.
    ServerApplicationError,
    /// Transport / QUIC stream failure (stale idle close, reset, I/O error, timeout).
    TransportFailure,
}

/// Verified transition decision for `CasIrohClient` after one stream attempt.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum RpcNextAction {
    /// Return the application response and keep the connection open in the pool.
    Finish,
    /// Close and evict the connection from the pool and return the error (NEVER retry).
    FailClosedAndEvict,
    /// Return the error without retrying (intact connection kept).
    FailClosed,
    /// Evict the stale pooled connection, dial at most 1 fresh Ed25519-pinned connection, and retry once.
    EvictAndDialRetry,
}

/// Pure verified decision function governing every QUIC CAS RPC attempt.
///
/// Formally enforces:
/// 1. **Fail-Closed Integrity:** `ProtocolOrIntegrityFailure` ALWAYS yields
///    `FailClosedAndEvict` (never retries corrupted data, always quarantines the link).
/// 2. **Zero Retry on Application Responses:** `Success`, `NotFound`, and
///    `ServerApplicationError` terminate immediately (`Finish` / `FailClosed`).
/// 3. **Bounded Single-Dial Recovery:** `EvictAndDialRetry` is emitted ONLY when
///    `state.from_pool && state.dials_so_far == 0 && state.attempts_so_far == 1`
///    on a `TransportFailure`.
pub fn decide_next_rpc_action(state: RpcAttemptState, outcome: RpcOutcomeClass) -> (action: RpcNextAction)
    requires
        state.valid(),
    ensures
        outcome == RpcOutcomeClass::ProtocolOrIntegrityFailure
            ==> action == RpcNextAction::FailClosedAndEvict,
        (outcome == RpcOutcomeClass::Success || outcome == RpcOutcomeClass::NotFound)
            ==> action == RpcNextAction::Finish,
        outcome == RpcOutcomeClass::ServerApplicationError
            ==> action == RpcNextAction::FailClosed,
        !state.from_pool ==> action != RpcNextAction::EvictAndDialRetry,
        state.dials_so_far >= 1 ==> action != RpcNextAction::EvictAndDialRetry,
        action == RpcNextAction::EvictAndDialRetry ==> (
            outcome == RpcOutcomeClass::TransportFailure
                && state.from_pool
                && state.dials_so_far == 0
                && state.attempts_so_far == 1
        ),
{
    match outcome {
        RpcOutcomeClass::Success | RpcOutcomeClass::NotFound => RpcNextAction::Finish,
        RpcOutcomeClass::ProtocolOrIntegrityFailure => RpcNextAction::FailClosedAndEvict,
        RpcOutcomeClass::ServerApplicationError => RpcNextAction::FailClosed,
        RpcOutcomeClass::TransportFailure => {
            if state.from_pool && state.dials_so_far == 0 && state.attempts_so_far == 1 {
                RpcNextAction::EvictAndDialRetry
            } else {
                RpcNextAction::FailClosedAndEvict
            }
        },
    }
}

/// Pure specification of the multi-step RPC transition relation for formal
/// termination & zero-handshake-on-warm-hit proofs.
pub open spec fn rpc_decision_spec(state: RpcAttemptState, outcome: RpcOutcomeClass) -> RpcNextAction {
    match outcome {
        RpcOutcomeClass::Success | RpcOutcomeClass::NotFound => RpcNextAction::Finish,
        RpcOutcomeClass::ProtocolOrIntegrityFailure => RpcNextAction::FailClosedAndEvict,
        RpcOutcomeClass::ServerApplicationError => RpcNextAction::FailClosed,
        RpcOutcomeClass::TransportFailure => {
            if state.from_pool && state.dials_so_far == 0 && state.attempts_so_far == 1 {
                RpcNextAction::EvictAndDialRetry
            } else {
                RpcNextAction::FailClosedAndEvict
            }
        },
    }
}

/// Formal theorem: every RPC starting from a warm pool hit or cold dial
/// terminates in at most 2 attempts and performs at most 1 QUIC handshake dial;
/// a successful warm pool hit performs strictly 0 QUIC handshake dials; and any
/// cryptographic/protocol failure terminates immediately in `FailClosedAndEvict`.
pub proof fn theorem_rpc_bounded_termination_and_zero_handshake_warm_hit(
    start_from_pool: bool,
    first_outcome: RpcOutcomeClass,
    second_outcome: RpcOutcomeClass,
)
    ensures
        // 1. Warm hit success/404 incurs 0 QUIC handshakes.
        (start_from_pool
            && (first_outcome == RpcOutcomeClass::Success || first_outcome == RpcOutcomeClass::NotFound))
            ==> (
                RpcAttemptState::start_pool_hit_spec().dials_so_far == 0
                    && rpc_decision_spec(RpcAttemptState::start_pool_hit_spec(), first_outcome)
                        == RpcNextAction::Finish
            ),
        // 2. Any protocol/integrity failure on attempt 1 fails closed & evicts without retry.
        first_outcome == RpcOutcomeClass::ProtocolOrIntegrityFailure
            ==> (
                rpc_decision_spec(
                    if start_from_pool {
                        RpcAttemptState::start_pool_hit_spec()
                    } else {
                        RpcAttemptState::start_cold_dial_spec()
                    },
                    first_outcome,
                ) == RpcNextAction::FailClosedAndEvict
            ),
        // 3. Cold dial NEVER retries (max 1 attempt, max 1 dial).
        !start_from_pool
            ==> rpc_decision_spec(RpcAttemptState::start_cold_dial_spec(), first_outcome)
                != RpcNextAction::EvictAndDialRetry,
        // 4. Stale pool retry ALWAYS terminates on attempt 2 (strict upper bound: <= 2 attempts, <= 1 dial).
        rpc_decision_spec(RpcAttemptState::after_stale_retry_dial_spec(), second_outcome)
            != RpcNextAction::EvictAndDialRetry,
{
}

/// Formal theorem: in any well-formed pool, distinct keys map to distinct
/// `conn_id` tokens (zero cross-peer / cross-ALPN / cross-address aliasing).
pub proof fn theorem_pool_pin_binding_uniqueness(
    slots: Seq<PoolSlotMeta>,
    i: int,
    j: int,
    key: PoolKey,
    other_key: PoolKey,
)
    requires
        forall|a: int, b: int| 0 <= a < b < slots.len() ==> slots[a].key != slots[b].key,
        forall|a: int, b: int| 0 <= a < b < slots.len() ==> slots[a].conn_id != slots[b].conn_id,
        0 <= i < slots.len(),
        0 <= j < slots.len(),
        slots[i].key == key,
        slots[j].key == other_key,
        key != other_key,
    ensures
        i != j,
        slots[i].conn_id != slots[j].conn_id,
{
}

} // verus!
