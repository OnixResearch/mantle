use vstd::prelude::*;

verus! {

// ============================================================================
// Layer 1 Deductive SMT Proofs — Nix Binary Cache Protocol & Ingress Safety
//
// Models and proves five core properties of Mantle's Nix binary cache stack
// (`src/cache_substitution.rs` and `crates/crunch-store/src/nix_cache_server.rs`):
//   1. Multi-substituter `(priority, index)` strict total order
//   2. Negative 404 memoization soundness, completeness, and no-repeat-query
//   3. Cross-cache topological closure ingestion invariant (zero dangling refs)
//   4. Fail-closed integrity & signature gate (`admit_path`)
//   5. HTTP binary cache server upload ingress safety (405 / 401 / 400 / 200)
// ============================================================================

// ----------------------------------------------------------------------------
// 1. Multi-Substituter Priority Order
// ----------------------------------------------------------------------------

/// Spec model of a configured Nix binary cache substituter with priority and
/// deterministic configuration index (tie-breaker).
pub struct Substituter {
    pub priority: nat,
    pub index: nat,
}

/// Executable mirror of `Substituter`.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct SubstituterExec {
    pub priority: u64,
    pub index: u64,
}

impl SubstituterExec {
    pub open spec fn view(&self) -> Substituter {
        Substituter { priority: self.priority as nat, index: self.index as nat }
    }
}

/// Lexicographic strict order on `(priority, index)`: lower numeric priority
/// is probed first, breaking ties by lower configuration index.
pub open spec fn sub_lt(a: Substituter, b: Substituter) -> bool {
    a.priority < b.priority || (a.priority == b.priority && a.index < b.index)
}

/// Executable strict comparison verified against `sub_lt`.
pub fn sub_lt_exec(a: SubstituterExec, b: SubstituterExec) -> (res: bool)
    ensures
        res == sub_lt(a@, b@),
{
    a.priority < b.priority || (a.priority == b.priority && a.index < b.index)
}

/// Irreflexivity: no substituter precedes itself.
pub proof fn lemma_sub_lt_irreflexive(a: Substituter)
    ensures
        !sub_lt(a, a),
{
}

/// Asymmetry: if `a` precedes `b`, then `b` does not precede `a`.
pub proof fn lemma_sub_lt_asymmetric(a: Substituter, b: Substituter)
    requires
        sub_lt(a, b),
    ensures
        !sub_lt(b, a),
{
}

/// Transitivity: `a < b` and `b < c` implies `a < c`.
pub proof fn lemma_sub_lt_transitive(a: Substituter, b: Substituter, c: Substituter)
    requires
        sub_lt(a, b),
        sub_lt(b, c),
    ensures
        sub_lt(a, c),
{
}

/// Trichotomy / Totality: for any two substituters, exactly one of
/// `sub_lt(a, b)`, `a == b`, or `sub_lt(b, a)` holds.
pub proof fn lemma_sub_lt_total(a: Substituter, b: Substituter)
    ensures
        sub_lt(a, b) || a == b || sub_lt(b, a),
        !(sub_lt(a, b) && a == b),
        !(sub_lt(a, b) && sub_lt(b, a)),
        !(a == b && sub_lt(b, a)),
{
}

/// Distinct configuration indices are always strictly comparable (eliminates
/// tie ambiguity -> 100% deterministic probe order).
pub proof fn lemma_distinct_index_strictly_ordered(a: Substituter, b: Substituter)
    requires
        a.index != b.index,
    ensures
        sub_lt(a, b) || sub_lt(b, a),
        !(sub_lt(a, b) && sub_lt(b, a)),
{
}

/// A sequence of substituters sorted strictly by `sub_lt` has a unique minimum
/// at index 0.
pub open spec fn strictly_sorted_substituters(xs: Seq<Substituter>) -> bool {
    forall|i: int, j: int| 0 <= i < j < xs.len() ==> sub_lt(xs[i], xs[j])
}

/// Determinism theorem: two strictly sorted orderings of the exact same finite
/// set of substituters (same length and mutual containment) are element-wise
/// identical at every position.
pub proof fn lemma_strict_order_unique_min(xs: Seq<Substituter>, ys: Seq<Substituter>)
    requires
        xs.len() > 0,
        ys.len() > 0,
        strictly_sorted_substituters(xs),
        strictly_sorted_substituters(ys),
        forall|i: int| #![trigger xs[i]] 0 <= i < xs.len() ==> ys.contains(xs[i]),
        forall|j: int| #![trigger ys[j]] 0 <= j < ys.len() ==> xs.contains(ys[j]),
    ensures
        xs[0] == ys[0],
{
    assert(ys.contains(xs[0]));
    let k = choose|k: int| 0 <= k < ys.len() && ys[k] == xs[0];
    assert(xs.contains(ys[0]));
    let m = choose|m: int| 0 <= m < xs.len() && xs[m] == ys[0];

    if k > 0 {
        assert(sub_lt(ys[0], ys[k]));
        assert(sub_lt(xs[m], xs[0]));
        if m == 0 {
            lemma_sub_lt_irreflexive(xs[0]);
        } else {
            assert(sub_lt(xs[0], xs[m]));
            lemma_sub_lt_asymmetric(xs[0], xs[m]);
        }
    }
}

pub proof fn lemma_strict_order_deterministic_permutation(
    xs: Seq<Substituter>,
    ys: Seq<Substituter>,
)
    requires
        strictly_sorted_substituters(xs),
        strictly_sorted_substituters(ys),
        forall|i: int| #![trigger xs[i]] 0 <= i < xs.len() ==> ys.contains(xs[i]),
        forall|j: int| #![trigger ys[j]] 0 <= j < ys.len() ==> xs.contains(ys[j]),
    ensures
        xs =~= ys,
    decreases xs.len(),
{
    if xs.len() == 0 {
        if ys.len() > 0 {
            assert(xs.contains(ys[0]));
            let m = choose|m: int| 0 <= m < xs.len() && xs[m] == ys[0];
            assert(false);
        }
    } else {
        if ys.len() == 0 {
            assert(ys.contains(xs[0]));
            let k = choose|k: int| 0 <= k < ys.len() && ys[k] == xs[0];
            assert(false);
        } else {
            lemma_strict_order_unique_min(xs, ys);
            let xt = xs.skip(1);
            let yt = ys.skip(1);

            assert(strictly_sorted_substituters(xt)) by {
                assert forall|i: int, j: int| 0 <= i < j < xt.len() implies sub_lt(xt[i], xt[j]) by {
                    assert(xt[i] == xs[i + 1]);
                    assert(xt[j] == xs[j + 1]);
                };
            };
            assert(strictly_sorted_substituters(yt)) by {
                assert forall|i: int, j: int| 0 <= i < j < yt.len() implies sub_lt(yt[i], yt[j]) by {
                    assert(yt[i] == ys[i + 1]);
                    assert(yt[j] == ys[j + 1]);
                };
            };
            assert forall|i: int| #![trigger xt[i]] 0 <= i < xt.len() implies yt.contains(xt[i]) by {
                assert(xt[i] == xs[i + 1]);
                assert(ys.contains(xs[i + 1]));
                let k = choose|k: int| 0 <= k < ys.len() && ys[k] == xs[i + 1];
                if k == 0 {
                    assert(sub_lt(xs[0], xs[i + 1]));
                    assert(xs[0] == ys[0]);
                    assert(xs[i + 1] == ys[0]);
                    lemma_sub_lt_irreflexive(xs[0]);
                } else {
                    assert(yt[k - 1] == ys[k]);
                    assert(yt.contains(xt[i]));
                }
            };
            assert forall|j: int| #![trigger yt[j]] 0 <= j < yt.len() implies xt.contains(yt[j]) by {
                assert(yt[j] == ys[j + 1]);
                assert(xs.contains(ys[j + 1]));
                let m = choose|m: int| 0 <= m < xs.len() && xs[m] == ys[j + 1];
                if m == 0 {
                    assert(sub_lt(ys[0], ys[j + 1]));
                    assert(xs[0] == ys[0]);
                    assert(ys[j + 1] == xs[0]);
                    lemma_sub_lt_irreflexive(ys[0]);
                } else {
                    assert(xt[m - 1] == xs[m]);
                    assert(xt.contains(yt[j]));
                }
            };

            lemma_strict_order_deterministic_permutation(xt, yt);
            assert(xs.len() == ys.len());
            assert forall|i: int| 0 <= i < xs.len() implies xs[i] == ys[i] by {
                if i == 0 {
                    assert(xs[0] == ys[0]);
                } else {
                    assert(xs[i] == xt[i - 1]);
                    assert(ys[i] == yt[i - 1]);
                }
            };
        }
    }
}

// ----------------------------------------------------------------------------
// 2. Negative 404 Memoization Soundness & Completeness
// ----------------------------------------------------------------------------

/// Set of `(cache_index, digest)` pairs confirmed missing (`404 Not Found`).
pub type NegCache = Set<(nat, nat)>;

/// Probe event emitted by the cache client.
pub enum ProbeEvent {
    Query404 { cache: nat, digest: nat },
    QueryHit { cache: nat, digest: nat },
    Skipped { cache: nat, digest: nat },
}

pub open spec fn can_skip(neg: NegCache, c: nat, d: nat) -> bool {
    neg.contains((c, d))
}

pub open spec fn record_404(neg: NegCache, c: nat, d: nat) -> NegCache {
    neg.insert((c, d))
}

/// Set of `(c, d)` pairs observed as `404` anywhere in a probe trace.
pub open spec fn observed_404_in_trace(trace: Seq<ProbeEvent>) -> NegCache
    decreases trace.len(),
{
    if trace.len() == 0 {
        Set::empty()
    } else {
        let prev = observed_404_in_trace(trace.drop_last());
        match trace.last() {
            ProbeEvent::Query404 { cache, digest } => prev.insert((cache, digest)),
            ProbeEvent::QueryHit { .. } => prev,
            ProbeEvent::Skipped { .. } => prev,
        }
    }
}

/// One step of the negative-memoized cache client.
/// If `can_skip(neg, c, d)` holds, no network query is issued (`Skipped`).
/// Otherwise the cache is queried; a `404` inserts `(c, d)` into `neg`.
pub open spec fn probe_step(
    neg: NegCache,
    c: nat,
    d: nat,
    remote_has_404: bool,
) -> (NegCache, ProbeEvent) {
    if can_skip(neg, c, d) {
        (neg, ProbeEvent::Skipped { cache: c, digest: d })
    } else if remote_has_404 {
        (record_404(neg, c, d), ProbeEvent::Query404 { cache: c, digest: d })
    } else {
        (neg, ProbeEvent::QueryHit { cache: c, digest: d })
    }
}

/// Trace invariant: `neg` is always exact (`neg == observed_404_in_trace(trace)`),
/// every `Skipped` event is backed by an earlier `Query404`, and no `(c, d)` is
/// ever queried again after an earlier `Query404`.
pub open spec fn valid_probe_trace(trace: Seq<ProbeEvent>) -> bool {
    // No query occurs after an earlier Query404 for the same (cache, digest)
    (forall|i: int, j: int, c: nat, d: nat|
        0 <= i < j < trace.len()
            && trace[i] == (ProbeEvent::Query404 { cache: c, digest: d }) ==> (
            trace[j] != (ProbeEvent::Query404 { cache: c, digest: d })
                && trace[j] != (ProbeEvent::QueryHit { cache: c, digest: d })
        ))
    // Every Skipped event has a strictly earlier Query404 for the same (cache, digest)
    && (forall|j: int, c: nat, d: nat|
        0 <= j < trace.len()
            && trace[j] == (ProbeEvent::Skipped { cache: c, digest: d }) ==> exists|i: int|
            0 <= i < j && trace[i] == (ProbeEvent::Query404 { cache: c, digest: d }))
}

pub proof fn lemma_observed_404_iff_in_trace(trace: Seq<ProbeEvent>, c: nat, d: nat)
    ensures
        observed_404_in_trace(trace).contains((c, d)) <==> exists|i: int|
            0 <= i < trace.len() && trace[i] == (ProbeEvent::Query404 { cache: c, digest: d }),
    decreases trace.len(),
{
    if trace.len() == 0 {
    } else {
        let prefix = trace.drop_last();
        lemma_observed_404_iff_in_trace(prefix, c, d);
        let last_idx = trace.len() - 1;
        assert(trace[last_idx] == trace.last());
        assert forall|i: int| 0 <= i < prefix.len() implies prefix[i] == trace[i] by {};
        if observed_404_in_trace(trace).contains((c, d)) {
            if observed_404_in_trace(prefix).contains((c, d)) {
                let i = choose|i: int|
                    0 <= i < prefix.len() && prefix[i] == (ProbeEvent::Query404 {
                        cache: c,
                        digest: d,
                    });
                assert(0 <= i < trace.len() && trace[i] == (ProbeEvent::Query404 {
                    cache: c,
                    digest: d,
                }));
            } else {
                assert(trace[last_idx] == (ProbeEvent::Query404 { cache: c, digest: d }));
            }
        }
        if exists|i: int|
            0 <= i < trace.len() && trace[i] == (ProbeEvent::Query404 { cache: c, digest: d })
        {
            let i = choose|i: int|
                0 <= i < trace.len() && trace[i] == (ProbeEvent::Query404 {
                    cache: c,
                    digest: d,
                });
            if i < prefix.len() {
                assert(prefix[i] == (ProbeEvent::Query404 { cache: c, digest: d }));
                assert(observed_404_in_trace(prefix).contains((c, d)));
                assert(observed_404_in_trace(trace).contains((c, d)));
            } else {
                assert(i == last_idx);
                assert(trace.last() == (ProbeEvent::Query404 { cache: c, digest: d }));
                assert(observed_404_in_trace(trace).contains((c, d)));
            }
        }
    }
}

/// Soundness & Completeness of `can_skip`: `can_skip(neg, c, d)` holds if and
/// only if `(c, d)` was previously observed as `404`.
pub proof fn lemma_neg_cache_sound_and_complete(
    trace: Seq<ProbeEvent>,
    neg: NegCache,
    c: nat,
    d: nat,
)
    requires
        neg == observed_404_in_trace(trace),
    ensures
        can_skip(neg, c, d) <==> exists|i: int|
            0 <= i < trace.len() && trace[i] == (ProbeEvent::Query404 { cache: c, digest: d }),
{
    lemma_observed_404_iff_in_trace(trace, c, d);
}

/// Never skips an unqueried cache `(c, d)`.
pub proof fn lemma_neg_cache_never_skips_unqueried(
    trace: Seq<ProbeEvent>,
    neg: NegCache,
    c: nat,
    d: nat,
)
    requires
        neg == observed_404_in_trace(trace),
        forall|i: int|
            0 <= i < trace.len() ==> trace[i] != (ProbeEvent::Query404 { cache: c, digest: d }),
    ensures
        !can_skip(neg, c, d),
{
    lemma_observed_404_iff_in_trace(trace, c, d);
}

/// Inductive step theorem: `probe_step` preserves exactness
/// (`neg' == observed_404_in_trace(trace')`), never skips an unqueried pair,
/// and guarantees a cache is NEVER queried twice for the same missing digest.
pub proof fn lemma_probe_step_preserves_invariants(
    trace: Seq<ProbeEvent>,
    neg: NegCache,
    c: nat,
    d: nat,
    remote_has_404: bool,
)
    requires
        neg == observed_404_in_trace(trace),
        valid_probe_trace(trace),
    ensures
        ({
            let (neg_next, ev) = probe_step(neg, c, d, remote_has_404);
            let trace_next = trace.push(ev);
            neg_next == observed_404_in_trace(trace_next)
                && valid_probe_trace(trace_next)
                && neg.subset_of(neg_next)
                && (ev == (ProbeEvent::Query404 { cache: c, digest: d }) ==> can_skip(
                    neg_next,
                    c,
                    d,
                ))
        }),
{
    let (neg_next, ev) = probe_step(neg, c, d, remote_has_404);
    let trace_next = trace.push(ev);
    assert(trace_next.drop_last() =~= trace);
    assert(trace_next.last() == ev);

    assert(neg_next =~= observed_404_in_trace(trace_next));

    // Prove no query after earlier Query404
    assert forall|i: int, j: int, c0: nat, d0: nat|
        0 <= i < j < trace_next.len()
            && trace_next[i] == (ProbeEvent::Query404 { cache: c0, digest: d0 }) implies (
        trace_next[j] != (ProbeEvent::Query404 { cache: c0, digest: d0 })
            && trace_next[j] != (ProbeEvent::QueryHit { cache: c0, digest: d0 })
    ) by {
        if j < trace.len() {
            assert(trace_next[i] == trace[i]);
            assert(trace_next[j] == trace[j]);
        } else {
            assert(j == trace.len());
            assert(i < trace.len());
            assert(trace[i] == (ProbeEvent::Query404 { cache: c0, digest: d0 }));
            lemma_observed_404_iff_in_trace(trace, c0, d0);
            assert(neg.contains((c0, d0)));
            if c0 == c && d0 == d {
                assert(can_skip(neg, c, d));
                assert(ev == (ProbeEvent::Skipped { cache: c, digest: d }));
            }
        }
    };

    // Prove every Skipped has an earlier Query404
    assert forall|j: int, c0: nat, d0: nat|
        0 <= j < trace_next.len()
            && trace_next[j] == (ProbeEvent::Skipped { cache: c0, digest: d0 }) implies exists|
        i: int,
    | 0 <= i < j && trace_next[i] == (ProbeEvent::Query404 { cache: c0, digest: d0 }) by {
        if j < trace.len() {
            assert(trace[j] == (ProbeEvent::Skipped { cache: c0, digest: d0 }));
            let i = choose|i: int|
                0 <= i < j && trace[i] == (ProbeEvent::Query404 { cache: c0, digest: d0 });
            assert(0 <= i < j && trace_next[i] == (ProbeEvent::Query404 {
                cache: c0,
                digest: d0,
            }));
        } else {
            assert(j == trace.len());
            assert(ev == (ProbeEvent::Skipped { cache: c0, digest: d0 }));
            assert(c0 == c && d0 == d);
            assert(can_skip(neg, c0, d0));
            lemma_observed_404_iff_in_trace(trace, c0, d0);
            let i = choose|i: int|
                0 <= i < trace.len() && trace[i] == (ProbeEvent::Query404 {
                    cache: c0,
                    digest: d0,
                });
            assert(0 <= i < j && trace_next[i] == (ProbeEvent::Query404 {
                cache: c0,
                digest: d0,
            }));
        }
    };
}

// ----------------------------------------------------------------------------
// 3. Cross-Cache Topological Closure Ingestion Invariant
// ----------------------------------------------------------------------------

/// A store `s` is referentially closed under dependency map `refs` iff every
/// path `x` in `s` has a defined reference set in `refs` and all of its
/// references are also present in `s` (zero dangling references).
pub open spec fn referentially_closed(s: Set<nat>, refs: Map<nat, Set<nat>>) -> bool {
    forall|x: nat| #![trigger s.contains(x)] s.contains(x) ==> (refs.dom().contains(x) && refs[x].subset_of(s))
}

/// Topological order precondition: every path `order[i]` has its references
/// defined in `refs`, and every reference `r` in `refs[order[i]]` is either
/// already in the initial closed store `s0` or appears strictly earlier at some
/// index `j < i` in `order`.
pub open spec fn is_topological_ingestion_order(
    s0: Set<nat>,
    refs: Map<nat, Set<nat>>,
    order: Seq<nat>,
) -> bool {
    forall|i: int|
        #![trigger order[i]]
        0 <= i < order.len() ==> (refs.dom().contains(order[i]) && (forall|r: nat|
            #![trigger refs[order[i]].contains(r)]
            refs[order[i]].contains(r) ==> (s0.contains(r) || exists|j: int|
                0 <= j < i && order[j] == r)))
}

/// Store state after ingesting the prefix `order.take(k)` into `s0`.
pub open spec fn store_after_prefix(s0: Set<nat>, order: Seq<nat>, k: int) -> Set<nat>
    recommends
        0 <= k <= order.len(),
{
    s0.union(order.take(k).to_set())
}

/// Helper: step-by-step extension of `store_after_prefix`.
pub proof fn lemma_store_after_prefix_step(s0: Set<nat>, order: Seq<nat>, k: int)
    requires
        0 <= k < order.len(),
    ensures
        store_after_prefix(s0, order, k + 1) =~= store_after_prefix(s0, order, k).insert(order[k]),
{
    let p_k = order.take(k);
    let p_k1 = order.take(k + 1);
    assert(p_k1.drop_last() =~= p_k);
    assert(p_k1.last() == order[k]);

    assert forall|x: nat|
        store_after_prefix(s0, order, k + 1).contains(x) <==> store_after_prefix(
            s0,
            order,
            k,
        ).insert(order[k]).contains(x) by {
        if p_k1.to_set().contains(x) {
            let idx = choose|idx: int| 0 <= idx < p_k1.len() && p_k1[idx] == x;
            if idx < k {
                assert(p_k[idx] == x);
                assert(p_k.to_set().contains(x));
            } else {
                assert(idx == k);
                assert(x == order[k]);
            }
        }
        if p_k.to_set().contains(x) {
            let idx = choose|idx: int| 0 <= idx < p_k.len() && p_k[idx] == x;
            assert(0 <= idx < p_k1.len() && p_k1[idx] == x);
            assert(p_k1.to_set().contains(x));
        }
        if x == order[k] {
            assert(p_k1[k] == x);
            assert(p_k1.to_set().contains(x));
        }
    };
}

/// Single-path ingestion preserves referential closure whenever all references
/// of `d` are already in `s` (or `d` itself, supporting self-references).
pub proof fn lemma_ingest_one_preserves_closure(s: Set<nat>, refs: Map<nat, Set<nat>>, d: nat)
    requires
        referentially_closed(s, refs),
        refs.dom().contains(d),
        refs[d].subset_of(s.insert(d)),
    ensures
        referentially_closed(s.insert(d), refs),
{
    let s_next = s.insert(d);
    assert forall|x: nat| #![trigger s_next.contains(x)] s_next.contains(x) implies (
        refs.dom().contains(x) && refs[x].subset_of(s_next)
    ) by {
        if x == d {
            assert(refs.dom().contains(d));
            assert(refs[d].subset_of(s_next));
        } else {
            assert(s.contains(x));
            assert(refs.dom().contains(x));
            assert(refs[x].subset_of(s));
            assert forall|r: nat| #![trigger refs[x].contains(r)] refs[x].contains(r) implies s_next.contains(r) by {
                assert(s.contains(r));
            };
        }
    };
}

/// Inductive theorem: after ingesting ANY prefix `order.take(k)` (`0 <= k <= order.len()`)
/// of a topological ingestion sequence into a referentially closed initial store `s0`,
/// referential closure holds at EVERY intermediate state `S_k` — zero dangling
/// references ever exist in the store, even on mid-closure crash!
pub proof fn lemma_topological_prefix_closure(
    s0: Set<nat>,
    refs: Map<nat, Set<nat>>,
    order: Seq<nat>,
    k: int,
)
    requires
        referentially_closed(s0, refs),
        is_topological_ingestion_order(s0, refs, order),
        0 <= k <= order.len(),
    ensures
        referentially_closed(store_after_prefix(s0, order, k), refs),
    decreases k,
{
    if k == 0 {
        assert(order.take(0) =~= Seq::<nat>::empty());
        assert(store_after_prefix(s0, order, 0) =~= s0);
    } else {
        lemma_topological_prefix_closure(s0, refs, order, k - 1);
        let prev = store_after_prefix(s0, order, k - 1);
        let d = order[k - 1];

        assert(refs.dom().contains(d));
        assert forall|r: nat| refs[d].contains(r) implies prev.insert(d).contains(r) by {
            if s0.contains(r) {
                assert(prev.contains(r));
            } else {
                let j = choose|j: int| 0 <= j < k - 1 && order[j] == r;
                let pk = order.take(k - 1);
                assert(pk[j] == r);
                assert(pk.to_set().contains(r));
                assert(prev.contains(r));
            }
        };

        lemma_ingest_one_preserves_closure(prev, refs, d);
        lemma_store_after_prefix_step(s0, order, k - 1);
        assert(store_after_prefix(s0, order, k) =~= prev.insert(d));
    }
}

/// Corollary for an empty initial store: `order.take(k).to_set()` is
/// referentially closed for every prefix length `k`.
pub proof fn lemma_empty_store_topological_prefix_closure(
    refs: Map<nat, Set<nat>>,
    order: Seq<nat>,
    k: int,
)
    requires
        is_topological_ingestion_order(Set::empty(), refs, order),
        0 <= k <= order.len(),
    ensures
        referentially_closed(order.take(k).to_set(), refs),
{
    let empty = Set::<nat>::empty();
    assert(referentially_closed(empty, refs));
    lemma_topological_prefix_closure(empty, refs, order, k);
    assert(store_after_prefix(empty, order, k) =~= order.take(k).to_set());
}

// ----------------------------------------------------------------------------
// 4. Fail-Closed Integrity & Signature Gate
// ----------------------------------------------------------------------------

/// Verification checks performed before committing a fetched `PathInfo`.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct IngestCheck {
    pub store_dir_ok: bool,
    pub file_size_ok: bool,
    pub file_hash_ok: bool,
    pub nar_size_ok: bool,
    pub nar_hash_ok: bool,
    pub sig_trusted: bool,
    pub trust_unsigned: bool,
}

pub open spec fn admit_path_spec(c: IngestCheck) -> bool {
    c.store_dir_ok
        && c.file_size_ok
        && c.file_hash_ok
        && c.nar_size_ok
        && c.nar_hash_ok
        && (c.sig_trusted || c.trust_unsigned)
}

/// Executable admission gate verified against `admit_path_spec`.
pub fn admit_path(c: IngestCheck) -> (ok: bool)
    ensures
        ok == admit_path_spec(c),
        ok ==> (c.store_dir_ok && c.file_size_ok && c.file_hash_ok && c.nar_size_ok
            && c.nar_hash_ok && (c.sig_trusted || c.trust_unsigned)),
{
    if !c.store_dir_ok {
        return false;
    }
    if !c.file_size_ok || !c.file_hash_ok {
        return false;
    }
    if !c.nar_size_ok || !c.nar_hash_ok {
        return false;
    }
    c.sig_trusted || c.trust_unsigned
}

/// Store commit transition gated by `admit_path_spec`.
pub open spec fn try_commit_path_info(store: Set<nat>, path_id: nat, c: IngestCheck) -> Set<nat> {
    if admit_path_spec(c) {
        store.insert(path_id)
    } else {
        store
    }
}

/// Soundness: `admit_path_spec(c) == true` implies EVERY integrity check passed
/// and either a trusted signature verified or `trust_unsigned` was explicitly enabled.
pub proof fn lemma_admit_path_fail_closed(c: IngestCheck)
    ensures
        admit_path_spec(c) ==> (c.store_dir_ok && c.file_size_ok && c.file_hash_ok
            && c.nar_size_ok && c.nar_hash_ok && (c.sig_trusted || c.trust_unsigned)),
{
}

/// Even when `trust_unsigned == true`, any StoreDir mismatch or transport/NAR
/// hash/size corruption is unconditionally rejected and never commits `PathInfo`.
pub proof fn lemma_corrupted_payload_never_commits(store: Set<nat>, path_id: nat, c: IngestCheck)
    requires
        !c.store_dir_ok || !c.file_size_ok || !c.file_hash_ok || !c.nar_size_ok || !c.nar_hash_ok,
    ensures
        !admit_path_spec(c),
        try_commit_path_info(store, path_id, c) == store,
{
}

/// Fail-closed signature enforcement: when `trust_unsigned == false`, an
/// untrusted signature can NEVER commit `PathInfo`.
pub proof fn lemma_untrusted_sig_never_commits_fail_closed(
    store: Set<nat>,
    path_id: nat,
    c: IngestCheck,
)
    requires
        !c.trust_unsigned,
        !c.sig_trusted,
    ensures
        !admit_path_spec(c),
        try_commit_path_info(store, path_id, c) == store,
{
}

// ----------------------------------------------------------------------------
// 5. HTTP Binary Cache Server Upload Ingress Safety
// ----------------------------------------------------------------------------

/// Model of a `PUT` upload request to `nix_cache_server`.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct UploadCheck {
    pub allow_upload: bool,
    /// True iff a bearer token is configured on the server AND matches the
    /// presented `Authorization: Bearer <token>` in constant time.
    pub token_eq: bool,
    pub file_hash_ok: bool,
    pub nar_hash_ok: bool,
    pub nar_size_ok: bool,
}

pub open spec fn upload_status_spec(u: UploadCheck) -> u16 {
    if !u.allow_upload {
        405u16
    } else if !u.token_eq {
        401u16
    } else if !(u.file_hash_ok && u.nar_hash_ok && u.nar_size_ok) {
        400u16
    } else {
        200u16
    }
}

pub open spec fn handle_upload_spec(
    store: Set<nat>,
    path_id: nat,
    u: UploadCheck,
) -> (u16, Set<nat>) {
    let status = upload_status_spec(u);
    if status == 200u16 {
        (200u16, store.insert(path_id))
    } else {
        (status, store)
    }
}

/// Executable upload ingress gate verified against `upload_status_spec`.
pub fn evaluate_upload_ingress(u: UploadCheck) -> (status: u16)
    ensures
        status == upload_status_spec(u),
        !u.allow_upload ==> status == 405u16,
        u.allow_upload && !u.token_eq ==> status == 401u16,
        status == 200u16 ==> (u.allow_upload && u.token_eq && u.file_hash_ok && u.nar_hash_ok
            && u.nar_size_ok),
{
    if !u.allow_upload {
        return 405u16;
    }
    if !u.token_eq {
        return 401u16;
    }
    if !u.file_hash_ok || !u.nar_hash_ok || !u.nar_size_ok {
        return 400u16;
    }
    200u16
}

/// Disabled upload (`allow_upload == false`) ALWAYS returns `405 Method Not Allowed`
/// and leaves the store completely unchanged.
pub proof fn lemma_upload_disabled_405(store: Set<nat>, path_id: nat, u: UploadCheck)
    requires
        !u.allow_upload,
    ensures
        handle_upload_spec(store, path_id, u) == (405u16, store),
{
}

/// Enabled upload with missing/mismatched bearer token ALWAYS returns `401 Unauthorized`
/// and leaves the store completely unchanged.
pub proof fn lemma_upload_unauthorized_401(store: Set<nat>, path_id: nat, u: UploadCheck)
    requires
        u.allow_upload,
        !u.token_eq,
    ensures
        handle_upload_spec(store, path_id, u) == (401u16, store),
{
}

/// Upload returning `200 OK` implies upload is enabled, auth token matched, and
/// `file_hash_ok && nar_hash_ok && nar_size_ok` all verified.
pub proof fn lemma_upload_200_requires_verified_payload(
    store: Set<nat>,
    path_id: nat,
    u: UploadCheck,
)
    requires
        handle_upload_spec(store, path_id, u).0 == 200u16,
    ensures
        u.allow_upload && u.token_eq && u.file_hash_ok && u.nar_hash_ok && u.nar_size_ok,
{
}

/// Any store mutation on upload can ONLY occur on a `200 OK` verified upload.
pub proof fn lemma_upload_store_mutation_implies_200(
    store: Set<nat>,
    path_id: nat,
    u: UploadCheck,
)
    requires
        handle_upload_spec(store, path_id, u).1 != store,
    ensures
        handle_upload_spec(store, path_id, u).0 == 200u16,
        u.allow_upload && u.token_eq && u.file_hash_ok && u.nar_hash_ok && u.nar_size_ok,
{
}

} // verus!

fn main() {}
