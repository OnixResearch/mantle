//! Formally verified Rising-Tides pure core shared across Mantle, Aspen CAS,
//! `fast-daemon`, `mantle-fast`, and `benchmarks/bench.nu`:
//! 1. `.midx` v2 trigram posting-list intersection (`intersect_sorted_u32`: sound, complete,
//!    strictly increasing, terminating).
//! 2. Immutable `/nix/store/*.drv` JSON LRU cache (`DrvStatKey`, `DrvCacheIndex`).
//! 3. Aspen QUIC keyed route validators (`validate_nixbase32_hash_32`, `validate_hex_digest_64`:
//!    zero path traversal).
//! 4. Zero-spawn pipelined batch RPC budget (`BatchFrameBudget`).
//! 5. Pooled-QUIC fleet `RUSTC_WRAPPER` fail-closed decision (`decide_rustc_fleet_action`).
//! 6. Content-addressed Verus `--no-cheating` proof cache (`decide_verus_proof_cache`).
//!
//! Single-source dual-compiled under both `verus --crate-type=lib --no-cheating`
//! and `cargo`/`rustc` via `vstd`.

use vstd::prelude::*;

verus! {

/// Maximum entries in `fast-daemon`'s immutable `.drv` parsed-JSON LRU cache.
pub const MAX_DRV_CACHE_ENTRIES: usize = 64;

/// Maximum operations allowed in a single persistent-socket batch session frame budget.
pub const MAX_BATCH_OPS: usize = 4096;

/// Maximum cumulative request bytes allowed in a single batch frame window (64 MiB).
pub const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// 1. `.midx` v2 Trigram Inverted Index Sorted Posting-List Intersection
// ---------------------------------------------------------------------------

/// Specification predicate: `s` is strictly increasing (sorted with unique doc IDs).
pub open spec fn strictly_increasing_u32(s: Seq<u32>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> s[i] < s[j]
}

/// Specification predicate: `val` occurs in `s[0..end]`.
pub open spec fn contains_u32_prefix(s: Seq<u32>, end: int, val: u32) -> bool {
    exists|k: int| 0 <= k < end && s[k] == val
}

/// Formally verified O(|a| + |b|) sorted `u32` posting-list intersection for
/// `.midx` v2 trigram search.
///
/// Proves:
/// - Strictly decreasing termination (`(a.len() - i) + (b.len() - j)`).
/// - Output is strictly increasing (sorted & deduplicated) and bounded by `min(|a|, |b|)`.
/// - **Soundness:** every emitted doc ID appears in BOTH `a` and `b`.
/// - **Completeness:** every doc ID present in both `a` and `b` is emitted.
pub fn intersect_sorted_u32(a: &[u32], b: &[u32]) -> (out: Vec<u32>)
    requires
        strictly_increasing_u32(a@),
        strictly_increasing_u32(b@),
    ensures
        strictly_increasing_u32(out@),
        out@.len() <= a@.len(),
        out@.len() <= b@.len(),
        forall|x: u32|
            contains_u32_prefix(out@, out@.len() as int, x)
                <==> (contains_u32_prefix(a@, a@.len() as int, x)
                    && contains_u32_prefix(b@, b@.len() as int, x)),
{
    let mut out: Vec<u32> = Vec::new();
    let mut i: usize = 0;
    let mut j: usize = 0;
    let na = a.len();
    let nb = b.len();

    while i < na && j < nb
        invariant
            strictly_increasing_u32(a@),
            strictly_increasing_u32(b@),
            strictly_increasing_u32(out@),
            na == a@.len(),
            nb == b@.len(),
            0 <= i <= na,
            0 <= j <= nb,
            out@.len() <= i,
            out@.len() <= j,
            forall|k: int| 0 <= k < out@.len() && i < na ==> out@[k] < a@[i as int],
            forall|k: int| 0 <= k < out@.len() && j < nb ==> out@[k] < b@[j as int],
            forall|k: int|
                0 <= k < out@.len()
                    ==> (contains_u32_prefix(a@, i as int, out@[k])
                        && contains_u32_prefix(b@, j as int, out@[k])),
            forall|p: int, q: int|
                0 <= p < na && 0 <= q < nb && a@[p] == b@[q] && (p < (i as int) || q < (j as int))
                    ==> contains_u32_prefix(out@, out@.len() as int, a@[p]),
        decreases (na - i) + (nb - j),
    {
        let va = a[i];
        let vb = b[j];
        if va == vb {
            let ghost prev_out = out@;
            out.push(va);
            assert forall|k: int|
                0 <= k < out@.len()
                implies (contains_u32_prefix(a@, (i + 1) as int, out@[k])
                    && contains_u32_prefix(b@, (j + 1) as int, out@[k]))
            by {
                if k < prev_out.len() {
                    let pa = choose|p: int| 0 <= p < (i as int) && a@[p] == prev_out[k];
                    let pb = choose|q: int| 0 <= q < (j as int) && b@[q] == prev_out[k];
                    assert(0 <= pa < ((i + 1) as int) && a@[pa] == out@[k]);
                    assert(0 <= pb < ((j + 1) as int) && b@[pb] == out@[k]);
                } else {
                    assert(a@[i as int] == out@[k]);
                    assert(b@[j as int] == out@[k]);
                }
            };
            assert forall|p: int, q: int|
                0 <= p < na && 0 <= q < nb && a@[p] == b@[q] && (p < ((i + 1) as int) || q < ((j + 1) as int))
                implies contains_u32_prefix(out@, out@.len() as int, a@[p])
            by {
                if p < (i as int) || q < (j as int) {
                    assert(contains_u32_prefix(prev_out, prev_out.len() as int, a@[p]));
                    let idx = choose|k: int| 0 <= k < prev_out.len() && prev_out[k] == a@[p];
                    assert(out@[idx] == a@[p]);
                } else {
                    if p == (i as int) {
                        assert(out@[prev_out.len() as int] == a@[p]);
                    } else {
                        assert(q == (j as int));
                        assert(a@[p] == b@[j as int]);
                        assert(a@[p] == va);
                        assert(out@[prev_out.len() as int] == a@[p]);
                    }
                }
            };
            i = i + 1;
            j = j + 1;
        } else if va < vb {
            assert forall|k: int|
                0 <= k < out@.len()
                implies contains_u32_prefix(a@, (i + 1) as int, out@[k])
            by {
                let pa = choose|p: int| 0 <= p < (i as int) && a@[p] == out@[k];
                assert(0 <= pa < ((i + 1) as int) && a@[pa] == out@[k]);
            };
            assert forall|p: int, q: int|
                0 <= p < na && 0 <= q < nb && a@[p] == b@[q] && (p < ((i + 1) as int) || q < (j as int))
                implies contains_u32_prefix(out@, out@.len() as int, a@[p])
            by {
                if p == (i as int) && q >= (j as int) {
                    if q > (j as int) {
                        assert(b@[j as int] < b@[q]);
                    }
                    assert(va < b@[q]);
                }
            };
            i = i + 1;
        } else {
            assert forall|k: int|
                0 <= k < out@.len()
                implies contains_u32_prefix(b@, (j + 1) as int, out@[k])
            by {
                let pb = choose|q: int| 0 <= q < (j as int) && b@[q] == out@[k];
                assert(0 <= pb < ((j + 1) as int) && b@[pb] == out@[k]);
            };
            assert forall|p: int, q: int|
                0 <= p < na && 0 <= q < nb && a@[p] == b@[q] && (p < (i as int) || q < ((j + 1) as int))
                implies contains_u32_prefix(out@, out@.len() as int, a@[p])
            by {
                if q == (j as int) && p >= (i as int) {
                    if p > (i as int) {
                        assert(a@[i as int] < a@[p]);
                    }
                    assert(vb < a@[p]);
                }
            };
            j = j + 1;
        }
    }

    assert forall|x: u32|
        contains_u32_prefix(out@, out@.len() as int, x)
            <==> (contains_u32_prefix(a@, a@.len() as int, x)
                && contains_u32_prefix(b@, b@.len() as int, x))
    by {
        if contains_u32_prefix(out@, out@.len() as int, x) {
            let k = choose|k: int| 0 <= k < out@.len() && out@[k] == x;
            let pa = choose|p: int| 0 <= p < (i as int) && a@[p] == out@[k];
            let pb = choose|q: int| 0 <= q < (j as int) && b@[q] == out@[k];
            assert(0 <= pa < (na as int) && a@[pa] == x);
            assert(0 <= pb < (nb as int) && b@[pb] == x);
        }
        if contains_u32_prefix(a@, a@.len() as int, x) && contains_u32_prefix(b@, b@.len() as int, x) {
            let pa = choose|p: int| 0 <= p < (na as int) && a@[p] == x;
            let pb = choose|q: int| 0 <= q < (nb as int) && b@[q] == x;
            assert(i == na || j == nb);
            assert(pa < (i as int) || pb < (j as int));
            assert(contains_u32_prefix(out@, out@.len() as int, a@[pa]));
        }
    };

    out
}

// ---------------------------------------------------------------------------
// 2. Immutable `/nix/store/*.drv` JSON LRU Cache (`B17`)
// ---------------------------------------------------------------------------

/// Exact stat + path identity key for an immutable `/nix/store/*.drv` JSON cache slot.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct DrvStatKey {
    pub path_hi: u128,
    pub path_lo: u128,
    pub dev: u64,
    pub ino: u64,
    pub mtime_secs: i64,
    pub file_len: u64,
}

impl DrvStatKey {
    pub const fn new(
        path_hi: u128,
        path_lo: u128,
        dev: u64,
        ino: u64,
        mtime_secs: i64,
        file_len: u64,
    ) -> (out: Self)
        ensures
            out.path_hi == path_hi,
            out.path_lo == path_lo,
            out.dev == dev,
            out.ino == ino,
            out.mtime_secs == mtime_secs,
            out.file_len == file_len,
    {
        Self {
            path_hi,
            path_lo,
            dev,
            ino,
            mtime_secs,
            file_len,
        }
    }

    pub const fn equals(&self, other: &Self) -> (eq: bool)
        ensures
            eq == (*self == *other),
    {
        self.path_hi == other.path_hi
            && self.path_lo == other.path_lo
            && self.dev == other.dev
            && self.ino == other.ino
            && self.mtime_secs == other.mtime_secs
            && self.file_len == other.file_len
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct DrvCacheSlot {
    pub key: DrvStatKey,
    pub last_used_tick: u64,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum DrvInsertOutcome {
    Replaced { slot_idx: usize },
    Inserted { slot_idx: usize },
    EvictedLruAndInserted { slot_idx: usize },
}

/// Formally verified bounded LRU index for `fast-daemon`'s immutable `.drv` JSON cache.
#[derive(Debug)]
pub struct DrvCacheIndex {
    slots: Vec<DrvCacheSlot>,
    capacity: usize,
    next_tick: u64,
}

impl DrvCacheIndex {
    pub closed spec fn slots_view(&self) -> Seq<DrvCacheSlot> {
        self.slots@
    }

    pub closed spec fn cap_spec(&self) -> usize {
        self.capacity
    }

    pub closed spec fn clock_spec(&self) -> u64 {
        self.next_tick
    }

    pub open spec fn wf(&self) -> bool {
        1 <= self.cap_spec()
            && self.cap_spec() <= MAX_DRV_CACHE_ENTRIES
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
            1 <= capacity <= MAX_DRV_CACHE_ENTRIES,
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
    {
        self.slots.len()
    }

    const fn bump(cur: u64) -> (next: u64)
        ensures
            next >= cur,
    {
        if cur < u64::MAX { cur + 1 } else { u64::MAX }
    }

    pub fn lookup_and_touch(self, key: DrvStatKey) -> (res: (Self, Option<usize>))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.slots_view().len() == self.slots_view().len(),
            match res.1 {
                Some(idx) => {
                    (idx as int) < res.0.slots_view().len()
                        && res.0.slots_view()[idx as int].key == key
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
            if cache.slots[i].key.equals(&key) {
                let tick = Self::bump(cache.next_tick);
                cache.next_tick = tick;
                cache.slots.set(i, DrvCacheSlot { key, last_used_tick: tick });
                return (cache, Some(i));
            }
            i = i + 1;
        }
        (cache, None)
    }

    pub fn insert_or_replace(self, key: DrvStatKey) -> (res: (Self, DrvInsertOutcome))
        requires
            self.wf(),
        ensures
            res.0.wf(),
            res.0.slots_view().len() <= res.0.cap_spec(),
            match res.1 {
                DrvInsertOutcome::Replaced { slot_idx } => {
                    (slot_idx as int) < res.0.slots_view().len()
                        && res.0.slots_view().len() == self.slots_view().len()
                        && res.0.slots_view()[slot_idx as int].key == key
                },
                DrvInsertOutcome::Inserted { slot_idx } => {
                    (slot_idx as int) == self.slots_view().len()
                        && res.0.slots_view().len() == self.slots_view().len() + 1
                        && res.0.slots_view()[slot_idx as int].key == key
                },
                DrvInsertOutcome::EvictedLruAndInserted { slot_idx } => {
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
                cache.slots.set(i, DrvCacheSlot { key, last_used_tick: tick });
                return (cache, DrvInsertOutcome::Replaced { slot_idx: i });
            }
            i = i + 1;
        }

        if n < cache.capacity {
            let tick = Self::bump(cache.next_tick);
            cache.next_tick = tick;
            cache.slots.push(DrvCacheSlot { key, last_used_tick: tick });
            return (cache, DrvInsertOutcome::Inserted { slot_idx: n });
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
            let t = cache.slots[j].last_used_tick;
            if t < lru_tick {
                lru_idx = j;
                lru_tick = t;
            }
            j = j + 1;
        }
        let tick = Self::bump(cache.next_tick);
        cache.next_tick = tick;
        cache.slots.set(lru_idx, DrvCacheSlot { key, last_used_tick: tick });
        (cache, DrvInsertOutcome::EvictedLruAndInserted { slot_idx: lru_idx })
    }
}

// ---------------------------------------------------------------------------
// 3. Aspen QUIC Keyed Route Validators (Zero Path Traversal)
// ---------------------------------------------------------------------------

pub const ASCII_0: u8 = 0x30;
pub const ASCII_9: u8 = 0x39;
pub const ASCII_A: u8 = 0x61;
pub const ASCII_F: u8 = 0x66;
pub const ASCII_Z: u8 = 0x7A;
pub const ASCII_SLASH: u8 = 0x2F;
pub const ASCII_BSLASH: u8 = 0x5C;
pub const ASCII_DOT: u8 = 0x2E;

pub open spec fn is_lowercase_hex_byte(b: u8) -> bool {
    (ASCII_0 <= b && b <= ASCII_9) || (ASCII_A <= b && b <= ASCII_F)
}

pub open spec fn is_nixbase32_byte(b: u8) -> bool {
    (ASCII_0 <= b && b <= ASCII_9)
        || (ASCII_A <= b && b <= ASCII_Z && b != 0x65 && b != 0x6F && b != 0x74 && b != 0x75)
}

pub open spec fn is_path_safe_byte(b: u8) -> bool {
    b != 0 && b != ASCII_SLASH && b != ASCII_BSLASH && b != ASCII_DOT
}

/// Formally verified 32-char nixbase32 validator for `/v1/cas/narinfo/<hash>.json`.
/// Proves exact length 32 and ZERO path-traversal characters (`/`, `\`, `.`, NUL).
pub fn validate_nixbase32_hash_32(bytes: &[u8]) -> (ok: bool)
    ensures
        ok ==> (bytes@.len() == 32
            && (forall|k: int| 0 <= k < bytes@.len() ==> is_nixbase32_byte(bytes@[k]) && is_path_safe_byte(bytes@[k]))),
{
    if bytes.len() != 32 {
        return false;
    }
    let mut i: usize = 0;
    while i < 32
        invariant
            bytes@.len() == 32,
            0 <= i <= 32,
            forall|k: int| 0 <= k < (i as int) ==> is_nixbase32_byte(bytes@[k]) && is_path_safe_byte(bytes@[k]),
        decreases 32 - i,
    {
        let b = bytes[i];
        let valid = (ASCII_0 <= b && b <= ASCII_9)
            || (ASCII_A <= b && b <= ASCII_Z && b != 0x65 && b != 0x6F && b != 0x74 && b != 0x75);
        if !valid {
            return false;
        }
        i = i + 1;
    }
    true
}

/// Formally verified 64-char lowercase hex BLAKE3 validator for `/v1/cas/eval-cache/<key>.json`.
/// Proves exact length 64 and ZERO path-traversal characters (`/`, `\`, `.`, NUL).
pub fn validate_hex_digest_64(bytes: &[u8]) -> (ok: bool)
    ensures
        ok ==> (bytes@.len() == 64
            && (forall|k: int| 0 <= k < bytes@.len() ==> is_lowercase_hex_byte(bytes@[k]) && is_path_safe_byte(bytes@[k]))),
{
    if bytes.len() != 64 {
        return false;
    }
    let mut i: usize = 0;
    while i < 64
        invariant
            bytes@.len() == 64,
            0 <= i <= 64,
            forall|k: int| 0 <= k < (i as int) ==> is_lowercase_hex_byte(bytes@[k]) && is_path_safe_byte(bytes@[k]),
        decreases 64 - i,
    {
        let b = bytes[i];
        let valid = (ASCII_0 <= b && b <= ASCII_9) || (ASCII_A <= b && b <= ASCII_F);
        if !valid {
            return false;
        }
        i = i + 1;
    }
    true
}

// ---------------------------------------------------------------------------
// 4. Zero-Spawn Pipelined Batch RPC Budget (`B24`)
// ---------------------------------------------------------------------------

/// Formally verified budget tracker preventing unbounded batch DoS on `fast-daemon`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct BatchFrameBudget {
    pub ops_used: usize,
    pub bytes_used: usize,
}

impl BatchFrameBudget {
    pub open spec fn wf(self) -> bool {
        self.ops_used <= MAX_BATCH_OPS && self.bytes_used <= MAX_BATCH_BYTES
    }

    pub const fn new() -> (out: Self)
        ensures
            out.wf(),
            out.ops_used == 0,
            out.bytes_used == 0,
    {
        Self {
            ops_used: 0,
            bytes_used: 0,
        }
    }

    /// Admit one batch frame of `frame_bytes` iff within `MAX_BATCH_OPS` and
    /// `MAX_BATCH_BYTES` (overflow-free, strictly monotonic consumption).
    pub const fn try_admit(self, frame_bytes: usize) -> (res: Option<Self>)
        requires
            self.wf(),
        ensures
            match res {
                Some(next) => {
                    next.wf()
                        && next.ops_used == self.ops_used + 1
                        && next.bytes_used == self.bytes_used + frame_bytes
                },
                None => {
                    self.ops_used >= MAX_BATCH_OPS
                        || frame_bytes > MAX_BATCH_BYTES - self.bytes_used
                },
            },
    {
        if self.ops_used >= MAX_BATCH_OPS {
            return None;
        }
        let rem_bytes = MAX_BATCH_BYTES - self.bytes_used;
        if frame_bytes > rem_bytes {
            return None;
        }
        Some(Self {
            ops_used: self.ops_used + 1,
            bytes_used: self.bytes_used + frame_bytes,
        })
    }
}

// ---------------------------------------------------------------------------
// 5. Pooled-QUIC Fleet `RUSTC_WRAPPER` Fail-Closed Admission (`B25`)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum RustcFleetAction {
    RestoreFromLocal,
    RestoreFromAspenAndSaveLocal,
    CompileLocallyAndPublish,
}

pub open spec fn decide_rustc_fleet_action_spec(
    local_hit: bool,
    local_blake3_ok: bool,
    aspen_hit: bool,
    aspen_blake3_ok: bool,
) -> RustcFleetAction {
    if local_hit && local_blake3_ok {
        RustcFleetAction::RestoreFromLocal
    } else if aspen_hit && aspen_blake3_ok {
        RustcFleetAction::RestoreFromAspenAndSaveLocal
    } else {
        RustcFleetAction::CompileLocallyAndPublish
    }
}

/// Pure verified decision function for pooled-QUIC fleet `RUSTC_WRAPPER`.
/// Proves corrupted local or remote artifacts NEVER restore into `--out-dir`.
pub const fn decide_rustc_fleet_action(
    local_hit: bool,
    local_blake3_ok: bool,
    aspen_hit: bool,
    aspen_blake3_ok: bool,
) -> (action: RustcFleetAction)
    ensures
        action == decide_rustc_fleet_action_spec(local_hit, local_blake3_ok, aspen_hit, aspen_blake3_ok),
        (!local_blake3_ok ==> action != RustcFleetAction::RestoreFromLocal),
        (!aspen_blake3_ok ==> action != RustcFleetAction::RestoreFromAspenAndSaveLocal),
{
    if local_hit && local_blake3_ok {
        RustcFleetAction::RestoreFromLocal
    } else if aspen_hit && aspen_blake3_ok {
        RustcFleetAction::RestoreFromAspenAndSaveLocal
    } else {
        RustcFleetAction::CompileLocallyAndPublish
    }
}

// ---------------------------------------------------------------------------
// 6. Content-Addressed Verus `--no-cheating` Proof Cache
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct VerusProofKey {
    pub source_hi: u128,
    pub source_lo: u128,
    pub tool_flags_hi: u128,
    pub tool_flags_lo: u128,
}

impl VerusProofKey {
    pub const fn new(
        source_hi: u128,
        source_lo: u128,
        tool_flags_hi: u128,
        tool_flags_lo: u128,
    ) -> (out: Self)
        ensures
            out.source_hi == source_hi,
            out.source_lo == source_lo,
            out.tool_flags_hi == tool_flags_hi,
            out.tool_flags_lo == tool_flags_lo,
    {
        Self {
            source_hi,
            source_lo,
            tool_flags_hi,
            tool_flags_lo,
        }
    }

    pub const fn equals(&self, other: &Self) -> (eq: bool)
        ensures
            eq == (*self == *other),
    {
        self.source_hi == other.source_hi
            && self.source_lo == other.source_lo
            && self.tool_flags_hi == other.tool_flags_hi
            && self.tool_flags_lo == other.tool_flags_lo
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum VerusProofCacheAction {
    ReuseVerifiedReceipt,
    RunVerusNoCheatingAndCache,
}

pub open spec fn decide_verus_proof_cache_spec(
    has_cached: bool,
    cached_key: VerusProofKey,
    current_key: VerusProofKey,
    cached_errors: u32,
) -> VerusProofCacheAction {
    if has_cached && cached_key == current_key && cached_errors == 0 {
        VerusProofCacheAction::ReuseVerifiedReceipt
    } else {
        VerusProofCacheAction::RunVerusNoCheatingAndCache
    }
}

pub const fn decide_verus_proof_cache(
    has_cached: bool,
    cached_key: VerusProofKey,
    current_key: VerusProofKey,
    cached_errors: u32,
) -> (action: VerusProofCacheAction)
    ensures
        action == decide_verus_proof_cache_spec(has_cached, cached_key, current_key, cached_errors),
        (action == VerusProofCacheAction::ReuseVerifiedReceipt)
            <==> (has_cached && cached_key == current_key && cached_errors == 0),
{
    if has_cached && cached_key.equals(&current_key) && cached_errors == 0 {
        VerusProofCacheAction::ReuseVerifiedReceipt
    } else {
        VerusProofCacheAction::RunVerusNoCheatingAndCache
    }
}

/// Formal theorem: any 1-bit mutation in source file, Verus binary, or flags — or
/// any prior verification error — invalidates the proof cache and forces Z3 re-check.
pub proof fn theorem_verus_proof_cache_invalidates_on_any_mutation(
    has_cached: bool,
    cached_key: VerusProofKey,
    current_key: VerusProofKey,
    cached_errors: u32,
)
    requires
        !has_cached || cached_key != current_key || cached_errors != 0,
    ensures
        decide_verus_proof_cache_spec(has_cached, cached_key, current_key, cached_errors)
            == VerusProofCacheAction::RunVerusNoCheatingAndCache,
{
}

} // verus!
