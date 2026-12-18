use vstd::prelude::*;

verus! {

// ============================================================================
// Layer 1 Deductive SMT Proofs — `nix develop` Isolation & Profile GC Safety
//
// Models and proves three core properties of Mantle's Nix shell & profile stack
// (`crates/crunch-shell-core/src/plan.rs` and `--profile` GC-root state machine):
//   1. Pure shell non-interference (`-i` / `--keep`) and authoritative marker
//      tamper-resistance (`IN_MANTLE_SHELL`, `IN_NIX_SHELL`, `CRUNCH_SHELL`, `PATH`)
//   2. `PATH` deduplication & first-occurrence precedence (`--with` > `sidecar` > `host`)
//   3. Crash-safe `--profile` GC-root 3-phase re-pin state machine
//      (`PinNew -> SwapSymlink -> UnpinOld`) with multi-profile isolation and
//      zero permanent root leak
// ============================================================================

// ----------------------------------------------------------------------------
// 1. Pure Shell Non-Interference (`-i` / `--keep`) & Authoritative Markers
// ----------------------------------------------------------------------------

// Distinct symbolic keys for reserved shell environment markers.
pub spec const KEY_IN_MANTLE_SHELL: int = 1;
pub spec const KEY_IN_NIX_SHELL: int = 2;
pub spec const KEY_CRUNCH_SHELL: int = 3;
pub spec const KEY_PATH: int = 4;

// Authoritative symbolic values for shell markers.
pub spec const VAL_IN_MANTLE_SHELL_ONE: int = 1001; // "1"
pub spec const VAL_IN_NIX_SHELL_PURE: int = 1002;   // "pure"
pub spec const VAL_IN_NIX_SHELL_IMPURE: int = 1003; // "impure"

pub open spec fn is_reserved_marker(k: int) -> bool {
    k == KEY_IN_MANTLE_SHELL || k == KEY_IN_NIX_SHELL || k == KEY_CRUNCH_SHELL || k == KEY_PATH
}

pub open spec fn authoritative_nix_shell_val(pure_mode: bool) -> int {
    if pure_mode {
        VAL_IN_NIX_SHELL_PURE
    } else {
        VAL_IN_NIX_SHELL_IMPURE
    }
}

/// Overlay `top` on top of `base`: keys in `top` take precedence over `base`.
pub open spec fn map_overlay(base: Map<int, int>, top: Map<int, int>) -> Map<int, int> {
    Map::new(
        |k: int| base.dom().contains(k) || top.dom().contains(k),
        |k: int| if top.dom().contains(k) { top[k] } else { base[k] },
    )
}

/// Filter `host_env` to only keys in `keep` (excluding `KEY_PATH`, which is
/// composed separately via `dedup_path`). Mirrors `clear_host_env` in `plan.rs`.
pub open spec fn kept_host_env(host_env: Map<int, int>, keep: Set<int>) -> Map<int, int> {
    Map::new(
        |k: int| host_env.dom().contains(k) && keep.contains(k) && k != KEY_PATH,
        |k: int| host_env[k],
    )
}

/// Construct the child environment for `mantle develop` in either pure (`-i`)
/// or impure mode:
///   - In pure mode: starts from `sidecar_env`, overlays ONLY `kept_host_env(host_env, keep)`.
///   - In impure mode: starts from `host_env`, overlays `sidecar_env`.
///   - In BOTH modes, reserved authoritative markers (`PATH`, `CRUNCH_SHELL`,
///     `IN_MANTLE_SHELL`, `IN_NIX_SHELL`) are written LAST and cannot be spoofed
///     by either `host_env` or `sidecar_env`.
pub open spec fn build_child_env(
    host_env: Map<int, int>,
    keep: Set<int>,
    sidecar_env: Map<int, int>,
    pure_mode: bool,
    computed_path: int,
    crunch_shell_path: int,
) -> Map<int, int> {
    let base = if pure_mode {
        map_overlay(sidecar_env, kept_host_env(host_env, keep))
    } else {
        map_overlay(host_env, sidecar_env)
    };
    base
        .insert(KEY_PATH, computed_path)
        .insert(KEY_CRUNCH_SHELL, crunch_shell_path)
        .insert(KEY_IN_MANTLE_SHELL, VAL_IN_MANTLE_SHELL_ONE)
        .insert(KEY_IN_NIX_SHELL, authoritative_nix_shell_val(pure_mode))
}

pub open spec fn pure_child_env(
    host_env: Map<int, int>,
    keep: Set<int>,
    sidecar_env: Map<int, int>,
    computed_path: int,
    crunch_shell_path: int,
) -> Map<int, int> {
    build_child_env(host_env, keep, sidecar_env, true, computed_path, crunch_shell_path)
}

/// Two host environments agree on every key in `keep` (the public / low-security
/// slice), while potentially differing arbitrarily on all unkept ambient secrets.
pub open spec fn host_agrees_on_keep(
    host_a: Map<int, int>,
    host_b: Map<int, int>,
    keep: Set<int>,
) -> bool {
    forall|k: int|
        #![trigger keep.contains(k)]
        keep.contains(k) ==> (host_a.dom().contains(k) == host_b.dom().contains(k)
            && (host_a.dom().contains(k) ==> host_a[k] == host_b[k]))
}

/// Provenance theorem: in pure mode, no non-reserved key `k` outside `keep`
/// can originate from `host_env`. If `k` is in `pure_child_env` and is neither
/// a reserved marker nor in `keep`, then `k` MUST come from `sidecar_env` with
/// the exact sidecar value.
pub proof fn lemma_pure_env_no_unkept_host_key(
    host_env: Map<int, int>,
    keep: Set<int>,
    sidecar_env: Map<int, int>,
    computed_path: int,
    crunch_shell_path: int,
    k: int,
)
    requires
        !is_reserved_marker(k),
        !keep.contains(k),
    ensures
        pure_child_env(host_env, keep, sidecar_env, computed_path, crunch_shell_path).dom().contains(k)
            <==> sidecar_env.dom().contains(k),
        sidecar_env.dom().contains(k) ==> pure_child_env(
            host_env,
            keep,
            sidecar_env,
            computed_path,
            crunch_shell_path,
        )[k] == sidecar_env[k],
{
}

/// Strong Non-Interference (Hyperproperty): for ANY two host environments that
/// agree on `keep`, mutating/inserting/deleting ANY unkept ambient host secrets
/// produces an IDENTICAL `pure_child_env`!
pub proof fn lemma_pure_env_non_interference(
    host_a: Map<int, int>,
    host_b: Map<int, int>,
    keep: Set<int>,
    sidecar_env: Map<int, int>,
    computed_path: int,
    crunch_shell_path: int,
)
    requires
        host_agrees_on_keep(host_a, host_b, keep),
    ensures
        pure_child_env(host_a, keep, sidecar_env, computed_path, crunch_shell_path)
            =~= pure_child_env(host_b, keep, sidecar_env, computed_path, crunch_shell_path),
{
    let env_a = pure_child_env(host_a, keep, sidecar_env, computed_path, crunch_shell_path);
    let env_b = pure_child_env(host_b, keep, sidecar_env, computed_path, crunch_shell_path);
    assert(kept_host_env(host_a, keep) =~= kept_host_env(host_b, keep)) by {
        assert forall|k: int|
            kept_host_env(host_a, keep).dom().contains(k)
                == kept_host_env(host_b, keep).dom().contains(k) by {
            if keep.contains(k) {
                assert(host_a.dom().contains(k) == host_b.dom().contains(k));
            }
        };
        assert forall|k: int|
            #![trigger kept_host_env(host_a, keep)[k]]
            kept_host_env(host_a, keep).dom().contains(k) implies kept_host_env(host_a, keep)[k]
            == kept_host_env(host_b, keep)[k] by {
            assert(keep.contains(k));
            assert(host_a[k] == host_b[k]);
        };
    };
    assert(env_a =~= env_b);
}

/// Single-secret mutation corollary: inserting or overwriting ANY unkept ambient
/// secret `(secret_k, secret_v)` in `host_env` leaves `pure_child_env` unchanged.
pub proof fn lemma_pure_env_secret_mutation_invisible(
    host_env: Map<int, int>,
    keep: Set<int>,
    sidecar_env: Map<int, int>,
    computed_path: int,
    crunch_shell_path: int,
    secret_k: int,
    secret_v: int,
)
    requires
        !keep.contains(secret_k),
    ensures
        pure_child_env(
            host_env.insert(secret_k, secret_v),
            keep,
            sidecar_env,
            computed_path,
            crunch_shell_path,
        ) == pure_child_env(host_env, keep, sidecar_env, computed_path, crunch_shell_path),
{
    let host_mut = host_env.insert(secret_k, secret_v);
    assert(host_agrees_on_keep(host_mut, host_env, keep));
    lemma_pure_env_non_interference(
        host_mut,
        host_env,
        keep,
        sidecar_env,
        computed_path,
        crunch_shell_path,
    );
}

/// Authoritative marker tamper-resistance: `IN_MANTLE_SHELL` ALWAYS equals `"1"`
/// and `IN_NIX_SHELL` ALWAYS equals `"pure"` (in pure mode) or `"impure"` (in
/// impure mode), regardless of spoofed host values, `--keep` list, or spoofed
/// sidecar values!
pub proof fn lemma_authoritative_shell_markers_unforgeable(
    host_env: Map<int, int>,
    keep: Set<int>,
    sidecar_env: Map<int, int>,
    pure_mode: bool,
    computed_path: int,
    crunch_shell_path: int,
)
    ensures
        ({
            let env = build_child_env(
                host_env,
                keep,
                sidecar_env,
                pure_mode,
                computed_path,
                crunch_shell_path,
            );
            env.dom().contains(KEY_IN_MANTLE_SHELL)
                && env[KEY_IN_MANTLE_SHELL] == VAL_IN_MANTLE_SHELL_ONE
                && env.dom().contains(KEY_IN_NIX_SHELL)
                && env[KEY_IN_NIX_SHELL] == (if pure_mode {
                    VAL_IN_NIX_SHELL_PURE
                } else {
                    VAL_IN_NIX_SHELL_IMPURE
                })
                && env.dom().contains(KEY_CRUNCH_SHELL)
                && env[KEY_CRUNCH_SHELL] == crunch_shell_path
                && env.dom().contains(KEY_PATH)
                && env[KEY_PATH] == computed_path
        }),
{
}

// ----------------------------------------------------------------------------
// 2. `PATH` Deduplication & First-Occurrence Precedence
// ----------------------------------------------------------------------------

/// Left-to-right deduplication preserving first occurrence.
pub open spec fn dedup_acc(xs: Seq<int>, seen: Set<int>) -> Seq<int>
    decreases xs.len(),
{
    if xs.len() == 0 {
        Seq::empty()
    } else {
        let h = xs[0];
        let t = xs.skip(1);
        if seen.contains(h) {
            dedup_acc(t, seen)
        } else {
            seq![h] + dedup_acc(t, seen.insert(h))
        }
    }
}

pub open spec fn dedup_path(xs: Seq<int>) -> Seq<int> {
    dedup_acc(xs, Set::empty())
}

/// First index of `x` in `xs` (defined when `xs.contains(x)`).
pub open spec fn first_index(xs: Seq<int>, x: int) -> int
    decreases xs.len(),
{
    if xs.len() == 0 {
        0
    } else if xs[0] == x {
        0
    } else {
        1 + first_index(xs.skip(1), x)
    }
}

pub open spec fn has_no_duplicates(s: Seq<int>) -> bool {
    forall|i: int, j: int|
        #![trigger s[i], s[j]]
        0 <= i < s.len() && 0 <= j < s.len() && i != j ==> s[i] != s[j]
}

pub proof fn lemma_first_index_spec(xs: Seq<int>, x: int)
    requires
        xs.contains(x),
    ensures
        0 <= first_index(xs, x) < xs.len(),
        xs[first_index(xs, x)] == x,
        forall|k: int| #![trigger xs[k]] 0 <= k < first_index(xs, x) ==> xs[k] != x,
    decreases xs.len(),
{
    if xs[0] == x {
    } else {
        let idx = choose|i: int| 0 <= i < xs.len() && xs[i] == x;
        assert(idx > 0);
        let t = xs.skip(1);
        assert(t[idx - 1] == x);
        assert(t.contains(x));
        lemma_first_index_spec(t, x);
        assert(xs[1 + first_index(t, x)] == t[first_index(t, x)]);
        assert forall|k: int|
            #![trigger xs[k]]
            0 <= k < 1 + first_index(t, x) implies xs[k] != x by {
            if k > 0 {
                assert(xs[k] == t[k - 1]);
            }
        };
    }
}

/// Membership & disjoint-from-`seen` characterization of `dedup_acc`.
pub proof fn lemma_dedup_acc_membership(xs: Seq<int>, seen: Set<int>, x: int)
    ensures
        dedup_acc(xs, seen).contains(x) <==> (xs.contains(x) && !seen.contains(x)),
    decreases xs.len(),
{
    if xs.len() == 0 {
    } else {
        let h = xs[0];
        let t = xs.skip(1);
        if seen.contains(h) {
            lemma_dedup_acc_membership(t, seen, x);
            if xs.contains(x) && !seen.contains(x) {
                let idx = choose|i: int| 0 <= i < xs.len() && xs[i] == x;
                assert(idx > 0);
                assert(t[idx - 1] == x);
                assert(t.contains(x));
            }
            if t.contains(x) {
                let idx = choose|i: int| 0 <= i < t.len() && t[i] == x;
                assert(xs[idx + 1] == x);
                assert(xs.contains(x));
            }
        } else {
            let tail_out = dedup_acc(t, seen.insert(h));
            let out = seq![h] + tail_out;
            lemma_dedup_acc_membership(t, seen.insert(h), x);
            if out.contains(x) {
                let idx = choose|i: int| 0 <= i < out.len() && out[i] == x;
                if idx == 0 {
                    assert(x == h);
                    assert(xs[0] == x);
                    assert(xs.contains(x));
                    assert(!seen.contains(x));
                } else {
                    assert(tail_out[idx - 1] == x);
                    assert(tail_out.contains(x));
                    let tidx = choose|i: int| 0 <= i < t.len() && t[i] == x;
                    assert(xs[tidx + 1] == x);
                    assert(xs.contains(x));
                }
            }
            if xs.contains(x) && !seen.contains(x) {
                if x == h {
                    assert(out[0] == x);
                    assert(out.contains(x));
                } else {
                    let idx = choose|i: int| 0 <= i < xs.len() && xs[i] == x;
                    assert(idx > 0);
                    assert(t[idx - 1] == x);
                    assert(t.contains(x));
                    assert(!seen.insert(h).contains(x));
                    assert(tail_out.contains(x));
                    let oidx = choose|i: int| 0 <= i < tail_out.len() && tail_out[i] == x;
                    assert(out[oidx + 1] == x);
                    assert(out.contains(x));
                }
            }
        }
    }
}

/// Zero-duplicates proof for `dedup_acc`.
pub proof fn lemma_dedup_acc_no_duplicates(xs: Seq<int>, seen: Set<int>)
    ensures
        has_no_duplicates(dedup_acc(xs, seen)),
    decreases xs.len(),
{
    if xs.len() == 0 {
    } else {
        let h = xs[0];
        let t = xs.skip(1);
        if seen.contains(h) {
            lemma_dedup_acc_no_duplicates(t, seen);
        } else {
            let tail_out = dedup_acc(t, seen.insert(h));
            let out = seq![h] + tail_out;
            lemma_dedup_acc_no_duplicates(t, seen.insert(h));
            lemma_dedup_acc_membership(t, seen.insert(h), h);
            assert(!tail_out.contains(h));
            assert forall|i: int, j: int|
                #![trigger out[i], out[j]]
                0 <= i < out.len() && 0 <= j < out.len() && i != j implies out[i] != out[j] by {
                if i == 0 {
                    assert(out[0] == h);
                    assert(out[j] == tail_out[j - 1]);
                    if out[j] == h {
                        assert(tail_out.contains(h));
                    }
                } else if j == 0 {
                    assert(out[0] == h);
                    assert(out[i] == tail_out[i - 1]);
                    if out[i] == h {
                        assert(tail_out.contains(h));
                    }
                } else {
                    assert(out[i] == tail_out[i - 1]);
                    assert(out[j] == tail_out[j - 1]);
                }
            };
        }
    }
}

/// Pointwise first-occurrence order preservation for `dedup_acc`: if `out[i]`
/// precedes `out[j]` (`i < j`), then `first_index(xs, out[i]) < first_index(xs, out[j])`.
pub proof fn lemma_dedup_acc_preserves_first_order_pair(
    xs: Seq<int>,
    seen: Set<int>,
    i: int,
    j: int,
)
    requires
        0 <= i < j < dedup_acc(xs, seen).len(),
    ensures
        xs.contains(dedup_acc(xs, seen)[i]),
        xs.contains(dedup_acc(xs, seen)[j]),
        first_index(xs, dedup_acc(xs, seen)[i]) < first_index(xs, dedup_acc(xs, seen)[j]),
    decreases xs.len(),
{
    let h = xs[0];
    let t = xs.skip(1);
    let x = dedup_acc(xs, seen)[i];
    let y = dedup_acc(xs, seen)[j];
    if seen.contains(h) {
        assert(dedup_acc(xs, seen) =~= dedup_acc(t, seen));
        lemma_dedup_acc_preserves_first_order_pair(t, seen, i, j);
        assert(dedup_acc(t, seen).contains(x));
        assert(dedup_acc(t, seen).contains(y));
        lemma_dedup_acc_membership(t, seen, x);
        lemma_dedup_acc_membership(t, seen, y);
        assert(x != h && y != h);
        let ti = choose|k: int| 0 <= k < t.len() && t[k] == x;
        assert(xs[ti + 1] == x);
        let tj = choose|k: int| 0 <= k < t.len() && t[k] == y;
        assert(xs[tj + 1] == y);
        assert(first_index(xs, x) == 1 + first_index(t, x));
        assert(first_index(xs, y) == 1 + first_index(t, y));
    } else {
        let tail_out = dedup_acc(t, seen.insert(h));
        assert(dedup_acc(xs, seen) =~= seq![h] + tail_out);
        if i == 0 {
            assert(x == h);
            assert(xs[0] == x);
            assert(first_index(xs, x) == 0);
            assert(y == tail_out[j - 1]);
            assert(tail_out.contains(y));
            lemma_dedup_acc_membership(t, seen.insert(h), y);
            assert(y != h);
            let tj = choose|k: int| 0 <= k < t.len() && t[k] == y;
            assert(xs[tj + 1] == y);
            lemma_first_index_spec(t, y);
            assert(first_index(xs, y) == 1 + first_index(t, y));
        } else {
            assert(x == tail_out[i - 1]);
            assert(y == tail_out[j - 1]);
            lemma_dedup_acc_preserves_first_order_pair(t, seen.insert(h), i - 1, j - 1);
            assert(tail_out.contains(x));
            assert(tail_out.contains(y));
            lemma_dedup_acc_membership(t, seen.insert(h), x);
            lemma_dedup_acc_membership(t, seen.insert(h), y);
            assert(x != h && y != h);
            let ti = choose|k: int| 0 <= k < t.len() && t[k] == x;
            assert(xs[ti + 1] == x);
            let tj = choose|k: int| 0 <= k < t.len() && t[k] == y;
            assert(xs[tj + 1] == y);
            assert(first_index(xs, x) == 1 + first_index(t, x));
            assert(first_index(xs, y) == 1 + first_index(t, y));
        }
    }
}

/// Universally quantified first-occurrence order preservation for `dedup_acc`.
pub proof fn lemma_dedup_acc_preserves_first_order(xs: Seq<int>, seen: Set<int>)
    ensures
        forall|i: int, j: int|
            #![trigger dedup_acc(xs, seen)[i], dedup_acc(xs, seen)[j]]
            0 <= i < j < dedup_acc(xs, seen).len() ==> first_index(xs, dedup_acc(xs, seen)[i])
                < first_index(xs, dedup_acc(xs, seen)[j]),
{
    assert forall|i: int, j: int|
        #![trigger dedup_acc(xs, seen)[i], dedup_acc(xs, seen)[j]]
        0 <= i < j < dedup_acc(xs, seen).len() implies first_index(xs, dedup_acc(xs, seen)[i])
        < first_index(xs, dedup_acc(xs, seen)[j]) by {
        lemma_dedup_acc_preserves_first_order_pair(xs, seen, i, j);
    };
}

/// Master `dedup_path` theorem:
///   1. Zero duplicates (`forall i != j, out[i] != out[j]`)
///   2. Exact membership preservation (`out.to_set() =~= xs.to_set()`)
///   3. Strictly preserves first-occurrence order
pub proof fn lemma_dedup_path_correct(xs: Seq<int>)
    ensures
        has_no_duplicates(dedup_path(xs)),
        dedup_path(xs).to_set() =~= xs.to_set(),
        forall|i: int, j: int|
            #![trigger dedup_path(xs)[i], dedup_path(xs)[j]]
            0 <= i < j < dedup_path(xs).len() ==> first_index(xs, dedup_path(xs)[i]) < first_index(
                xs,
                dedup_path(xs)[j],
            ),
{
    let out = dedup_path(xs);
    lemma_dedup_acc_no_duplicates(xs, Set::empty());
    lemma_dedup_acc_preserves_first_order(xs, Set::empty());
    assert forall|x: int| out.to_set().contains(x) <==> xs.to_set().contains(x) by {
        lemma_dedup_acc_membership(xs, Set::empty(), x);
    };
}

/// Precedence corollary for 3-tier `PATH` composition:
/// `xs = with_paths + sidecar_paths + host_paths`.
/// Any element `a` whose first occurrence is strictly before `b`'s first
/// occurrence (e.g., `a` in `--with`, `b` only in `sidecar`/`host`; or `a` in
/// `sidecar` and `b` only in `host`) MUST appear strictly before `b` in `dedup_path(xs)`!
pub proof fn lemma_dedup_path_tier_precedence(xs: Seq<int>, a: int, b: int)
    requires
        xs.contains(a),
        xs.contains(b),
        first_index(xs, a) < first_index(xs, b),
    ensures
        exists|ia: int, ib: int|
            0 <= ia < ib < dedup_path(xs).len()
                && dedup_path(xs)[ia] == a
                && dedup_path(xs)[ib] == b,
{
    let out = dedup_path(xs);
    lemma_dedup_path_correct(xs);
    assert(xs.to_set().contains(a));
    assert(xs.to_set().contains(b));
    assert(out.to_set().contains(a));
    assert(out.to_set().contains(b));
    let ia = choose|i: int| 0 <= i < out.len() && out[i] == a;
    let ib = choose|j: int| 0 <= j < out.len() && out[j] == b;
    if ia == ib {
        assert(a == b);
    } else if ia > ib {
        assert(first_index(xs, out[ib]) < first_index(xs, out[ia]));
        assert(first_index(xs, b) < first_index(xs, a));
    }
    assert(0 <= ia < ib < out.len() && out[ia] == a && out[ib] == b);
}

/// Explicit 3-tier `--with` > `sidecar` > `host` precedence theorem.
pub proof fn lemma_compose_path_three_tier_precedence(
    with_paths: Seq<int>,
    sidecar_paths: Seq<int>,
    host_paths: Seq<int>,
    w: int,
    s: int,
    h: int,
)
    requires
        with_paths.contains(w),
        sidecar_paths.contains(s),
        !with_paths.contains(s),
        host_paths.contains(h),
        !with_paths.contains(h),
        !sidecar_paths.contains(h),
    ensures
        ({
            let composed = dedup_path(with_paths + sidecar_paths + host_paths);
            exists|iw: int, is_: int, ih: int|
                0 <= iw < is_ < ih < composed.len()
                    && composed[iw] == w
                    && composed[is_] == s
                    && composed[ih] == h
        }),
{
    let ws = with_paths + sidecar_paths;
    let full = ws + host_paths;

    let kw = choose|k: int| 0 <= k < with_paths.len() && with_paths[k] == w;
    assert(full[kw] == w);
    assert(full.contains(w));
    lemma_first_index_spec(full, w);
    if first_index(full, w) > kw {
        assert(full[kw] != w);
    }
    assert(first_index(full, w) < with_paths.len());

    let ks = choose|k: int| 0 <= k < sidecar_paths.len() && sidecar_paths[k] == s;
    assert(full[with_paths.len() + ks] == s);
    assert(full.contains(s));
    lemma_first_index_spec(full, s);
    if first_index(full, s) < with_paths.len() {
        assert(with_paths[first_index(full, s)] == full[first_index(full, s)]);
        assert(with_paths.contains(s));
    }
    if first_index(full, s) > with_paths.len() + ks {
        assert(full[with_paths.len() + ks] != s);
    }
    assert(with_paths.len() <= first_index(full, s) < ws.len());

    let kh = choose|k: int| 0 <= k < host_paths.len() && host_paths[k] == h;
    assert(full[ws.len() + kh] == h);
    assert(full.contains(h));
    lemma_first_index_spec(full, h);
    if first_index(full, h) < ws.len() {
        if first_index(full, h) < with_paths.len() {
            assert(with_paths[first_index(full, h)] == full[first_index(full, h)]);
            assert(with_paths.contains(h));
        } else {
            let idx = first_index(full, h) - with_paths.len();
            assert(sidecar_paths[idx] == full[first_index(full, h)]);
            assert(sidecar_paths.contains(h));
        }
    }
    assert(ws.len() <= first_index(full, h));

    let out = dedup_path(full);
    lemma_dedup_path_correct(full);
    assert(out.to_set().contains(w));
    assert(out.to_set().contains(s));
    assert(out.to_set().contains(h));
    let iw = choose|i: int| 0 <= i < out.len() && out[i] == w;
    let is_ = choose|i: int| 0 <= i < out.len() && out[i] == s;
    let ih = choose|i: int| 0 <= i < out.len() && out[i] == h;

    if iw >= is_ {
        if iw == is_ {
            assert(w == s);
        } else {
            assert(first_index(full, out[is_]) < first_index(full, out[iw]));
        }
    }
    if is_ >= ih {
        if is_ == ih {
            assert(s == h);
        } else {
            assert(first_index(full, out[ih]) < first_index(full, out[is_]));
        }
    }
    assert(0 <= iw < is_ < ih < out.len() && out[iw] == w && out[is_] == s && out[ih] == h);
}

// Helper for verified exec `dedup_path_exec`
proof fn lemma_dedup_acc_append_one(xs: Seq<int>, seen: Set<int>, v: int)
    ensures
        dedup_acc(xs.push(v), seen) =~= if seen.contains(v) || xs.contains(v) {
            dedup_acc(xs, seen)
        } else {
            dedup_acc(xs, seen).push(v)
        },
    decreases xs.len(),
{
    if xs.len() == 0 {
        let p = xs.push(v);
        assert(p.len() == 1);
        assert(p[0] == v);
        assert(p.skip(1) =~= Seq::<int>::empty());
        assert(!xs.contains(v));
        if seen.contains(v) {
            assert(dedup_acc(p, seen) == dedup_acc(p.skip(1), seen));
            assert(dedup_acc(p.skip(1), seen) =~= Seq::<int>::empty());
        } else {
            assert(dedup_acc(p, seen) == seq![v] + dedup_acc(p.skip(1), seen.insert(v)));
            assert(dedup_acc(p.skip(1), seen.insert(v)) =~= Seq::<int>::empty());
            assert((seq![v] + Seq::<int>::empty()) =~= Seq::<int>::empty().push(v));
        }
    } else {
        let p = xs.push(v);
        assert(p[0] == xs[0]);
        assert(p.skip(1) =~= xs.skip(1).push(v));
        let h = xs[0];
        let t = xs.skip(1);
        if seen.contains(h) {
            lemma_dedup_acc_append_one(t, seen, v);
            assert(dedup_acc(p, seen) == dedup_acc(t.push(v), seen));
            assert(xs.contains(v) <==> (v == h || t.contains(v))) by {
                if xs.contains(v) && v != h {
                    let idx = choose|i: int| 0 <= i < xs.len() && xs[i] == v;
                    assert(t[idx - 1] == v);
                }
                if t.contains(v) {
                    let idx = choose|i: int| 0 <= i < t.len() && t[i] == v;
                    assert(xs[idx + 1] == v);
                }
            };
        } else {
            lemma_dedup_acc_append_one(t, seen.insert(h), v);
            assert(dedup_acc(p, seen) == seq![h] + dedup_acc(t.push(v), seen.insert(h)));
            assert(xs.contains(v) <==> (v == h || t.contains(v))) by {
                if xs.contains(v) && v != h {
                    let idx = choose|i: int| 0 <= i < xs.len() && xs[i] == v;
                    assert(t[idx - 1] == v);
                }
                if t.contains(v) {
                    let idx = choose|i: int| 0 <= i < t.len() && t[i] == v;
                    assert(xs[idx + 1] == v);
                }
            };
            if seen.contains(v) || xs.contains(v) {
                assert(seen.insert(h).contains(v) || t.contains(v));
                assert(dedup_acc(t.push(v), seen.insert(h)) =~= dedup_acc(t, seen.insert(h)));
                assert(dedup_acc(p, seen) =~= dedup_acc(xs, seen));
            } else {
                assert(!seen.insert(h).contains(v) && !t.contains(v));
                assert(dedup_acc(t.push(v), seen.insert(h)) =~= dedup_acc(t, seen.insert(h)).push(v));
                assert((seq![h] + dedup_acc(t, seen.insert(h)).push(v)) =~= (seq![h] + dedup_acc(
                    t,
                    seen.insert(h),
                )).push(v));
                assert(dedup_acc(p, seen) =~= dedup_acc(xs, seen).push(v));
            }
        }
    }
}

pub open spec fn seq_u64_to_int(xs: Seq<u64>) -> Seq<int> {
    Seq::new(xs.len(), |i: int| xs[i] as int)
}

fn vec_contains_u64(v: &Vec<u64>, target: u64) -> (found: bool)
    ensures
        found <==> v@.contains(target),
{
    let mut i: usize = 0;
    while i < v.len()
        invariant
            0 <= i <= v.len(),
            forall|k: int| 0 <= k < i ==> v@[k] != target,
        decreases v.len() - i,
    {
        if v[i] == target {
            assert(v@[i as int] == target);
            return true;
        }
        i += 1;
    }
    false
}

/// Verified executable `PATH` deduplicator: proven equal to `dedup_path(xs)`,
/// duplicate-free, membership-preserving, and first-occurrence order-preserving!
pub fn dedup_path_exec(xs: &Vec<u64>) -> (out: Vec<u64>)
    ensures
        seq_u64_to_int(out@) =~= dedup_path(seq_u64_to_int(xs@)),
        has_no_duplicates(seq_u64_to_int(out@)),
        seq_u64_to_int(out@).to_set() =~= seq_u64_to_int(xs@).to_set(),
{
    let mut out: Vec<u64> = Vec::new();
    let mut i: usize = 0;
    proof {
        assert(seq_u64_to_int(xs@.take(0)) =~= Seq::<int>::empty());
    }
    while i < xs.len()
        invariant
            0 <= i <= xs.len(),
            seq_u64_to_int(out@) =~= dedup_path(seq_u64_to_int(xs@.take(i as int))),
        decreases xs.len() - i,
    {
        let item = xs[i];
        let already = vec_contains_u64(&out, item);
        let ghost prev_prefix = seq_u64_to_int(xs@.take(i as int));
        let ghost next_prefix = seq_u64_to_int(xs@.take((i + 1) as int));
        proof {
            assert(next_prefix =~= prev_prefix.push(item as int));
            lemma_dedup_acc_append_one(prev_prefix, Set::empty(), item as int);
            lemma_dedup_acc_membership(prev_prefix, Set::empty(), item as int);
            assert(out@.contains(item) <==> seq_u64_to_int(out@).contains(item as int)) by {
                if out@.contains(item) {
                    let idx = choose|k: int| 0 <= k < out@.len() && out@[k] == item;
                    assert(seq_u64_to_int(out@)[idx] == item as int);
                }
                if seq_u64_to_int(out@).contains(item as int) {
                    let idx = choose|k: int|
                        0 <= k < seq_u64_to_int(out@).len() && seq_u64_to_int(out@)[k] == item as int;
                    assert(out@[idx] == item);
                }
            };
        }
        if !already {
            out.push(item);
            proof {
                assert(seq_u64_to_int(out@) =~= dedup_path(prev_prefix).push(item as int));
            }
        }
        i += 1;
    }
    proof {
        assert(xs@.take(xs.len() as int) =~= xs@);
        lemma_dedup_path_correct(seq_u64_to_int(xs@));
    }
    out
}

// ----------------------------------------------------------------------------
// 3. Crash-Safe `--profile` GC-Root Retention State Machine
// ----------------------------------------------------------------------------

pub type Store = Set<nat>;
pub type Roots = Map<nat, Set<nat>>;

/// State of a `--profile` symlink alongside the store and GC root table.
pub struct ProfileState {
    pub store: Store,
    pub roots: Roots,
    pub symlink_target: nat,
}

/// True iff at least one GC root owner currently pins `p`.
pub open spec fn pinned_by_any(roots: Roots, p: nat) -> bool {
    exists|owner: nat| #![trigger roots[owner]] roots.dom().contains(owner) && roots[owner].contains(p)
}

/// A path is GC-eligible iff NO owner pins it.
pub open spec fn gc_eligible(roots: Roots, p: nat) -> bool {
    !pinned_by_any(roots, p)
}

/// Safety invariant: the active profile symlink target is ALWAYS protected from GC
/// and exists in the store.
pub open spec fn profile_safe(st: ProfileState) -> bool {
    st.store.contains(st.symlink_target) && !gc_eligible(st.roots, st.symlink_target)
}

/// Phase 1 (`PinNew`): atomically add `new_set` to `owner`'s GC roots while
/// keeping `owner`'s old roots intact and before touching the symlink.
pub open spec fn step_pin_new(st: ProfileState, owner: nat, new_set: Set<nat>) -> ProfileState {
    let existing = if st.roots.dom().contains(owner) {
        st.roots[owner]
    } else {
        Set::empty()
    };
    ProfileState {
        store: st.store,
        roots: st.roots.insert(owner, existing.union(new_set)),
        symlink_target: st.symlink_target,
    }
}

/// Phase 2 (`SwapSymlink`): atomically rename/swap the profile symlink to
/// `new_target` (which is already pinned by Phase 1).
pub open spec fn step_swap_symlink(st: ProfileState, new_target: nat) -> ProfileState {
    ProfileState {
        store: st.store,
        roots: st.roots,
        symlink_target: new_target,
    }
}

/// Phase 3 (`UnpinOld`): shrink `owner`'s GC roots to `new_set` so superseded
/// paths (not pinned by any other profile) become GC-eligible.
pub open spec fn step_unpin_old(st: ProfileState, owner: nat, new_set: Set<nat>) -> ProfileState {
    ProfileState {
        store: st.store,
        roots: st.roots.insert(owner, new_set),
        symlink_target: st.symlink_target,
    }
}

/// Theorem 3.1 (Crash-Safety Across All 3 Phases):
/// Starting from any valid profile state `s0` where `owner` pins `s0.symlink_target`,
/// and given `new_target in new_set <= s0.store`, at EVERY intermediate state:
///   - `s0` (initial)
///   - `s1 = PinNew(s0)` (crash after PinNew)
///   - `s2 = SwapSymlink(s1)` (crash after SwapSymlink)
///   - `s3 = UnpinOld(s2)` (completed re-pin)
/// `symlink_target` is ALWAYS protected from GC (`!gc_eligible(roots, symlink_target)`),
/// AND in `s1` & `s2` BOTH the old and new targets are simultaneously protected!
pub proof fn lemma_repin_crash_safe_all_phases(
    s0: ProfileState,
    owner: nat,
    new_set: Set<nat>,
    new_target: nat,
)
    requires
        s0.store.contains(s0.symlink_target),
        s0.roots.dom().contains(owner),
        s0.roots[owner].contains(s0.symlink_target),
        new_set.subset_of(s0.store),
        new_set.contains(new_target),
    ensures
        ({
            let s1 = step_pin_new(s0, owner, new_set);
            let s2 = step_swap_symlink(s1, new_target);
            let s3 = step_unpin_old(s2, owner, new_set);
            // Initial state safe
            profile_safe(s0)
            // Crash after Phase 1 (PinNew): old symlink target AND new_target both protected
            && profile_safe(s1)
            && !gc_eligible(s1.roots, s1.symlink_target)
            && !gc_eligible(s1.roots, new_target)
            // Crash after Phase 2 (SwapSymlink): new symlink target AND old target both protected
            && profile_safe(s2)
            && !gc_eligible(s2.roots, s2.symlink_target)
            && !gc_eligible(s2.roots, s0.symlink_target)
            // After Phase 3 (UnpinOld): new symlink target protected
            && profile_safe(s3)
            && !gc_eligible(s3.roots, s3.symlink_target)
            && s3.symlink_target == new_target
        }),
{
    let s1 = step_pin_new(s0, owner, new_set);
    let s2 = step_swap_symlink(s1, new_target);
    let s3 = step_unpin_old(s2, owner, new_set);

    // Witness `owner` for s0
    assert(s0.roots.dom().contains(owner) && s0.roots[owner].contains(s0.symlink_target));
    assert(pinned_by_any(s0.roots, s0.symlink_target));

    // Witness `owner` for s1 (both old target and new target)
    assert(s1.roots.dom().contains(owner));
    assert(s1.roots[owner].contains(s0.symlink_target));
    assert(s1.roots[owner].contains(new_target));
    assert(pinned_by_any(s1.roots, s1.symlink_target));
    assert(pinned_by_any(s1.roots, new_target));

    // Witness `owner` for s2
    assert(s2.roots == s1.roots);
    assert(s2.store.contains(new_target));
    assert(pinned_by_any(s2.roots, s2.symlink_target));
    assert(pinned_by_any(s2.roots, s0.symlink_target));

    // Witness `owner` for s3
    assert(s3.roots.dom().contains(owner) && s3.roots[owner].contains(new_target));
    assert(pinned_by_any(s3.roots, s3.symlink_target));
}

/// Theorem 3.2 (Multi-Profile Isolation):
/// Unpinning `owner_a` (or replacing `owner_a`'s roots with `new_set`, even `Set::empty()`)
/// NEVER makes a path `p` GC-eligible if a distinct profile `owner_b != owner_a`
/// still pins `p`.
pub proof fn lemma_multi_profile_isolation(
    st: ProfileState,
    owner_a: nat,
    owner_b: nat,
    new_set: Set<nat>,
    p: nat,
)
    requires
        owner_a != owner_b,
        st.roots.dom().contains(owner_b),
        st.roots[owner_b].contains(p),
    ensures
        ({
            let s_after = step_unpin_old(st, owner_a, new_set);
            s_after.roots.dom().contains(owner_b)
                && s_after.roots[owner_b] == st.roots[owner_b]
                && !gc_eligible(s_after.roots, p)
        }),
{
    let s_after = step_unpin_old(st, owner_a, new_set);
    assert(s_after.roots.dom().contains(owner_b));
    assert(s_after.roots[owner_b] == st.roots[owner_b]);
    assert(s_after.roots[owner_b].contains(p));
    assert(pinned_by_any(s_after.roots, p));
}

/// Theorem 3.3 (Zero Permanent Root Leak):
/// After full 3-phase re-pin completes (`UnpinOld`), any old path `p` that is
/// NOT in `new_set` and NOT pinned by any other owner `owner_b != owner` IS
/// provably GC-eligible (`gc_eligible(s3.roots, p) == true`).
pub proof fn lemma_repin_zero_permanent_root_leak(
    s0: ProfileState,
    owner: nat,
    new_set: Set<nat>,
    new_target: nat,
    p: nat,
)
    requires
        !new_set.contains(p),
        forall|other: nat|
            #![trigger s0.roots[other]]
            other != owner && s0.roots.dom().contains(other) ==> !s0.roots[other].contains(p),
    ensures
        ({
            let s1 = step_pin_new(s0, owner, new_set);
            let s2 = step_swap_symlink(s1, new_target);
            let s3 = step_unpin_old(s2, owner, new_set);
            gc_eligible(s3.roots, p)
        }),
{
    let s1 = step_pin_new(s0, owner, new_set);
    let s2 = step_swap_symlink(s1, new_target);
    let s3 = step_unpin_old(s2, owner, new_set);

    assert forall|o: nat|
        #![trigger s3.roots[o]]
        s3.roots.dom().contains(o) implies !s3.roots[o].contains(p) by {
        if o == owner {
            assert(s3.roots[o] == new_set);
            assert(!new_set.contains(p));
        } else {
            assert(s0.roots.dom().contains(o));
            assert(s3.roots[o] == s0.roots[o]);
            assert(!s0.roots[o].contains(p));
        }
    };
}

} // verus!

fn main() {}
