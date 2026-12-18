use vstd::prelude::*;

verus! {

// ============================================================================
// Layer 1 Deductive SMT Proofs — CA `.doi` Realisation & `resolve_host_path`
//
// Models and proves two core properties of Mantle's content-addressed Nix stack
// (`crates/crunch-store/src/realisations.rs` and
//  `crates/crunch-build/src/orchestrate.rs`):
//   1. CA `.doi` realisation signature verification:
//        - Trust monotonicity (`K1 <= K2 ==> verify(doi, K1) ==> verify(doi, K2)`)
//        - Fail-closed rejection on empty trusted key set (`verify(doi, empty) == false`)
//        - Fingerprint-mismatch rejection even with a valid trusted key
//        - Verified executable `verify_doi_exec`
//   2. `resolve_host_path` store-prefix containment & deterministic lookup cascade:
//        - Strict containment (`is_valid_single_component_under(prefix, path)`):
//          zero traversal (`..`), zero outside-prefix escape, zero nested subpaths,
//          zero escaping/dangling symlinks
//        - `forbid_host_store_fallback == true` non-interference (host store is
//          provably NEVER consulted)
//        - Deterministic first-hit precedence (`Active > Base[0] > ... > Host`)
// ============================================================================

// ----------------------------------------------------------------------------
// 1. CA `.doi` Realisation Trust Monotonicity & Fail-Closed Rejection
// ----------------------------------------------------------------------------

/// Spec model of an Ed25519 signature attached to a Nix `.doi` realisation.
pub struct DoiSignature {
    pub key_id: nat,
    pub signed_fingerprint: nat,
    pub crypto_valid: bool,
}

/// Executable mirror of `DoiSignature`.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct DoiSignatureExec {
    pub key_id: u64,
    pub signed_fingerprint: u64,
    pub crypto_valid: bool,
}

impl DoiSignatureExec {
    pub open spec fn view(&self) -> DoiSignature {
        DoiSignature {
            key_id: self.key_id as nat,
            signed_fingerprint: self.signed_fingerprint as nat,
            crypto_valid: self.crypto_valid,
        }
    }
}

/// Spec model of a Nix `.doi` realisation payload with its computed fingerprint
/// and attached signatures.
pub struct DoiRealisation {
    pub expected_fingerprint: nat,
    pub signatures: Seq<DoiSignature>,
}

/// A single signature verifies under `trusted_keys` iff:
///   1. `sig.key_id` is in `trusted_keys`,
///   2. `sig.signed_fingerprint == expected_fingerprint`, and
///   3. the cryptographic Ed25519 signature check succeeded.
pub open spec fn sig_verifies(
    expected_fingerprint: nat,
    sig: DoiSignature,
    trusted_keys: Set<nat>,
) -> bool {
    trusted_keys.contains(sig.key_id)
        && sig.signed_fingerprint == expected_fingerprint
        && sig.crypto_valid
}

/// Fail-closed `.doi` verification predicate: succeeds iff at least one
/// attached signature verifies under `trusted_keys` against the exact computed
/// `expected_fingerprint`.
pub open spec fn verify_doi(doi: DoiRealisation, trusted_keys: Set<nat>) -> bool {
    exists|i: int|
        #![trigger doi.signatures[i]]
        0 <= i < doi.signatures.len()
            && sig_verifies(doi.expected_fingerprint, doi.signatures[i], trusted_keys)
}

/// Theorem 1.1 (Trust Monotonicity):
/// Adding more trusted public keys (`k1 <= k2`) can NEVER invalidate an
/// already-verified `.doi` realisation (`verify_doi(doi, k1) ==> verify_doi(doi, k2)`).
pub proof fn lemma_verify_doi_monotone(
    doi: DoiRealisation,
    k1: Set<nat>,
    k2: Set<nat>,
)
    requires
        k1.subset_of(k2),
        verify_doi(doi, k1),
    ensures
        verify_doi(doi, k2),
{
    let i = choose|i: int|
        #![trigger doi.signatures[i]]
        0 <= i < doi.signatures.len()
            && sig_verifies(doi.expected_fingerprint, doi.signatures[i], k1);
    assert(k2.contains(doi.signatures[i].key_id));
    assert(sig_verifies(doi.expected_fingerprint, doi.signatures[i], k2));
}

/// Theorem 1.2 (Fail-Closed on Empty Trusted Key Set):
/// With an empty trusted key set, `verify_doi` rejects EVERY `.doi` realisation
/// unconditionally.
pub proof fn lemma_verify_doi_empty_keys_rejects_all(doi: DoiRealisation)
    ensures
        !verify_doi(doi, Set::empty()),
{
    assert forall|i: int|
        #![trigger doi.signatures[i]]
        0 <= i < doi.signatures.len() implies !sig_verifies(
        doi.expected_fingerprint,
        doi.signatures[i],
        Set::empty(),
    ) by {
        assert(!Set::<nat>::empty().contains(doi.signatures[i].key_id));
    };
}

/// Theorem 1.3 (Fingerprint Mismatch Rejects Even With Valid Trusted Key):
/// If a signature was produced for a different fingerprint
/// (`signed_fingerprint != expected_fingerprint`), it NEVER verifies even when
/// `trusted_keys.contains(sig.key_id) && sig.crypto_valid`.
pub proof fn lemma_fingerprint_mismatch_sig_rejected(
    expected_fingerprint: nat,
    sig: DoiSignature,
    trusted_keys: Set<nat>,
)
    requires
        sig.signed_fingerprint != expected_fingerprint,
    ensures
        !sig_verifies(expected_fingerprint, sig, trusted_keys),
{
}

/// Theorem 1.4 (All-Mismatch `.doi` Rejected Even With Valid Trusted Keys):
/// If every signature on a `.doi` realisation signs a mismatched fingerprint,
/// `verify_doi` MUST return `false` regardless of `trusted_keys`.
pub proof fn lemma_verify_doi_fingerprint_mismatch_rejects(
    doi: DoiRealisation,
    trusted_keys: Set<nat>,
)
    requires
        forall|i: int|
            #![trigger doi.signatures[i]]
            0 <= i < doi.signatures.len()
                ==> doi.signatures[i].signed_fingerprint != doi.expected_fingerprint,
    ensures
        !verify_doi(doi, trusted_keys),
{
}

/// Theorem 1.5 (Unsigned `.doi` Rejected Fail-Closed):
/// A `.doi` realisation with zero signatures is always rejected.
pub proof fn lemma_verify_doi_empty_sigs_rejects(doi: DoiRealisation, trusted_keys: Set<nat>)
    requires
        doi.signatures.len() == 0,
    ensures
        !verify_doi(doi, trusted_keys),
{
}

pub open spec fn seq_sig_view(sigs: Seq<DoiSignatureExec>) -> Seq<DoiSignature> {
    Seq::new(sigs.len(), |i: int| sigs[i]@)
}

pub open spec fn seq_u64_to_nat_set(keys: Seq<u64>) -> Set<nat> {
    Set::new(|k: nat| exists|i: int| #![trigger keys[i]] 0 <= i < keys.len() && keys[i] as nat == k)
}

fn key_in_slice(keys: &Vec<u64>, key_id: u64) -> (found: bool)
    ensures
        found == seq_u64_to_nat_set(keys@).contains(key_id as nat),
{
    let mut j: usize = 0;
    while j < keys.len()
        invariant
            0 <= j <= keys.len(),
            forall|m: int| #![trigger keys@[m]] 0 <= m < j ==> keys@[m] != key_id,
        decreases keys.len() - j,
    {
        if keys[j] == key_id {
            assert(keys@[j as int] as nat == key_id as nat);
            return true;
        }
        j += 1;
    }
    false
}

/// Verified executable `.doi` verifier mirroring `Realisation::verify_required`
/// in `crates/crunch-store/src/realisations.rs`.
pub fn verify_doi_exec(
    expected_fingerprint: u64,
    signatures: &Vec<DoiSignatureExec>,
    trusted_keys: &Vec<u64>,
) -> (ok: bool)
    ensures
        ok == verify_doi(
            DoiRealisation {
                expected_fingerprint: expected_fingerprint as nat,
                signatures: seq_sig_view(signatures@),
            },
            seq_u64_to_nat_set(trusted_keys@),
        ),
{
    let ghost doi = DoiRealisation {
        expected_fingerprint: expected_fingerprint as nat,
        signatures: seq_sig_view(signatures@),
    };
    let ghost key_set = seq_u64_to_nat_set(trusted_keys@);

    if trusted_keys.len() == 0 {
        proof {
            assert(key_set =~= Set::<nat>::empty());
            lemma_verify_doi_empty_keys_rejects_all(doi);
        }
        return false;
    }

    let mut i: usize = 0;
    while i < signatures.len()
        invariant
            0 <= i <= signatures.len(),
            doi == (DoiRealisation {
                expected_fingerprint: expected_fingerprint as nat,
                signatures: seq_sig_view(signatures@),
            }),
            key_set == seq_u64_to_nat_set(trusted_keys@),
            forall|k: int|
                #![trigger doi.signatures[k]]
                0 <= k < i ==> !sig_verifies(doi.expected_fingerprint, doi.signatures[k], key_set),
        decreases signatures.len() - i,
    {
        let sig = signatures[i];
        let trusted = key_in_slice(trusted_keys, sig.key_id);
        if trusted && sig.signed_fingerprint == expected_fingerprint && sig.crypto_valid {
            proof {
                assert(doi.signatures[i as int] == sig@);
                assert(sig_verifies(doi.expected_fingerprint, doi.signatures[i as int], key_set));
            }
            return true;
        }
        proof {
            assert(doi.signatures[i as int] == sig@);
            assert(!sig_verifies(doi.expected_fingerprint, doi.signatures[i as int], key_set));
        }
        i += 1;
    }
    false
}

// ----------------------------------------------------------------------------
// 2. `resolve_host_path` Store-Prefix Containment & Deterministic Lookup Priority
// ----------------------------------------------------------------------------

/// Model of a store prefix (e.g., `/nix/store` or `/tmp/active-store`).
/// Mirrors `validate_contained_host_store_path` in `orchestrate.rs`:
/// a valid store prefix must be absolute and non-root (not `"/"`, not relative).
pub struct StorePrefix {
    pub id: nat,
    pub is_absolute: bool,
    pub is_root: bool,
}

pub open spec fn valid_store_prefix(p: StorePrefix) -> bool {
    p.is_absolute && !p.is_root
}

/// Structural path component inside a candidate store path.
pub enum PathComp {
    Normal { name: nat },
    DotDot,
    CurDot,
    Empty,
}

/// Candidate filesystem path resolved during a store probe.
pub struct CandidatePath {
    /// Prefix root ID under which the candidate resides.
    pub prefix_id: nat,
    /// Relative path components after `prefix_id`.
    pub components: Seq<PathComp>,
    /// Whether the entry is a symlink whose target escapes `prefix_id` or dangles.
    pub symlink_escapes_or_dangles: bool,
    /// Whether the single component matches valid Nix store-path syntax (`<digest>-<name>`).
    pub valid_store_path_syntax: bool,
}

/// Containment predicate: `path` is a valid single normal component strictly
/// contained under `prefix` (no `..`, no `.`, no empty component, no nested
/// subdirectories, valid store-path syntax, valid non-root absolute prefix,
/// and no escaping/dangling symlink).
pub open spec fn is_valid_single_component_under(
    prefix: StorePrefix,
    path: CandidatePath,
) -> bool {
    valid_store_prefix(prefix)
        && path.prefix_id == prefix.id
        && path.components.len() == 1
        && match path.components[0] {
            PathComp::Normal { .. } => true,
            _ => false,
        }
        && !path.symlink_escapes_or_dangles
        && path.valid_store_path_syntax
}

/// True iff `path` contains a `..` parent traversal component anywhere.
pub open spec fn contains_dotdot(path: CandidatePath) -> bool {
    exists|i: int| #![trigger path.components[i]] 0 <= i < path.components.len() && path.components[i]
        == PathComp::DotDot
}

/// Probe a single store root map for `key`, returning `Some(path)` iff present
/// AND strictly contained under `prefix`.
pub open spec fn probe_store_root(
    store: Map<nat, CandidatePath>,
    prefix: StorePrefix,
    key: nat,
) -> Option<CandidatePath> {
    if store.dom().contains(key) && is_valid_single_component_under(prefix, store[key]) {
        Some(store[key])
    } else {
        None
    }
}

/// Tagged origin of a resolved store path in the lookup cascade.
pub enum LookupSource {
    Active,
    Base { idx: nat },
    Host,
}

pub struct ResolvedPath {
    pub source: LookupSource,
    pub path: CandidatePath,
}

/// Ordered store layer `(prefix, entries)` for `--base-store`.
pub struct StoreLayer {
    pub prefix: StorePrefix,
    pub entries: Map<nat, CandidatePath>,
}

/// Deterministic first-hit probe across `base_stores[start..]` in index order.
pub open spec fn probe_base_stores_from(
    base_stores: Seq<StoreLayer>,
    start: nat,
    key: nat,
) -> Option<ResolvedPath>
    decreases base_stores.len() - start,
{
    if start >= base_stores.len() {
        None
    } else {
        let layer = base_stores[start as int];
        match probe_store_root(layer.entries, layer.prefix, key) {
            Some(p) => Some(ResolvedPath { source: LookupSource::Base { idx: start }, path: p }),
            None => probe_base_stores_from(base_stores, start + 1, key),
        }
    }
}

/// Complete `resolve_host_path` lookup cascade model:
///   1. Active `--store` (`active_store`)
///   2. `--base-store` layers in exact order `0, 1, ..., base_stores.len() - 1`
///   3. Host `store_prefix` (`host_store`) ONLY when `!forbid_host_store_fallback`
pub open spec fn resolve_host_path(
    active_store: StoreLayer,
    base_stores: Seq<StoreLayer>,
    host_store: StoreLayer,
    forbid_host_store_fallback: bool,
    key: nat,
) -> Option<ResolvedPath> {
    match probe_store_root(active_store.entries, active_store.prefix, key) {
        Some(p) => Some(ResolvedPath { source: LookupSource::Active, path: p }),
        None => match probe_base_stores_from(base_stores, 0, key) {
            Some(hit) => Some(hit),
            None => {
                if forbid_host_store_fallback {
                    None
                } else {
                    match probe_store_root(host_store.entries, host_store.prefix, key) {
                        Some(p) => Some(ResolvedPath { source: LookupSource::Host, path: p }),
                        None => None,
                    }
                }
            },
        },
    }
}

/// Helper: properties of `probe_base_stores_from`:
///   - If it returns `Some(hit)`, `hit.source` is `Base { idx }` with `start <= idx < base_stores.len()`,
///     `hit.path` is valid under `base_stores[idx].prefix`, and EVERY earlier layer `start <= k < idx` missed!
///   - If it returns `None`, EVERY layer `start <= k < base_stores.len()` missed!
pub proof fn lemma_probe_base_stores_spec(
    base_stores: Seq<StoreLayer>,
    start: nat,
    key: nat,
)
    ensures
        match probe_base_stores_from(base_stores, start, key) {
            Some(hit) => exists|idx: nat|
                #![trigger base_stores[idx as int]]
                start <= idx < base_stores.len()
                    && hit.source == (LookupSource::Base { idx })
                    && probe_store_root(
                        base_stores[idx as int].entries,
                        base_stores[idx as int].prefix,
                        key,
                    ) == Some(hit.path)
                    && is_valid_single_component_under(
                        base_stores[idx as int].prefix,
                        hit.path,
                    )
                    && (forall|k: int|
                        #![trigger base_stores[k]]
                        start <= k < idx ==> probe_store_root(
                            base_stores[k].entries,
                            base_stores[k].prefix,
                            key,
                        ).is_none()),
            None => forall|k: int|
                #![trigger base_stores[k]]
                start <= k < base_stores.len() ==> probe_store_root(
                    base_stores[k].entries,
                    base_stores[k].prefix,
                    key,
                ).is_none(),
        },
    decreases base_stores.len() - start,
{
    if start >= base_stores.len() {
    } else {
        let layer = base_stores[start as int];
        match probe_store_root(layer.entries, layer.prefix, key) {
            Some(p) => {
                assert(start < base_stores.len());
                assert(is_valid_single_component_under(layer.prefix, p));
            },
            None => {
                lemma_probe_base_stores_spec(base_stores, start + 1, key);
                match probe_base_stores_from(base_stores, start + 1, key) {
                    Some(hit) => {
                        let idx = choose|idx: nat|
                            #![trigger base_stores[idx as int]]
                            start + 1 <= idx < base_stores.len()
                                && hit.source == (LookupSource::Base { idx })
                                && probe_store_root(
                                    base_stores[idx as int].entries,
                                    base_stores[idx as int].prefix,
                                    key,
                                ) == Some(hit.path)
                                && is_valid_single_component_under(
                                    base_stores[idx as int].prefix,
                                    hit.path,
                                )
                                && (forall|k: int|
                                    #![trigger base_stores[k]]
                                    start + 1 <= k < idx ==> probe_store_root(
                                        base_stores[k].entries,
                                        base_stores[k].prefix,
                                        key,
                                    ).is_none());
                        assert forall|k: int|
                            #![trigger base_stores[k]]
                            start <= k < idx implies probe_store_root(
                            base_stores[k].entries,
                            base_stores[k].prefix,
                            key,
                        ).is_none() by {
                            if k == start as int {
                                assert(base_stores[k] == layer);
                            }
                        };
                        assert(start <= idx < base_stores.len());
                    },
                    None => {
                        assert forall|k: int|
                            #![trigger base_stores[k]]
                            start <= k < base_stores.len() implies probe_store_root(
                            base_stores[k].entries,
                            base_stores[k].prefix,
                            key,
                        ).is_none() by {
                            if k == start as int {
                                assert(base_stores[k] == layer);
                            }
                        };
                    },
                }
            },
        }
    }
}

/// Prefix expected for a given `LookupSource`.
pub open spec fn prefix_for_source(
    active_store: StoreLayer,
    base_stores: Seq<StoreLayer>,
    host_store: StoreLayer,
    src: LookupSource,
) -> StorePrefix {
    match src {
        LookupSource::Active => active_store.prefix,
        LookupSource::Base { idx } => base_stores[idx as int].prefix,
        LookupSource::Host => host_store.prefix,
    }
}

/// Theorem 2.1 (Store-Prefix Containment — Zero Traversal / Zero Escape):
/// Whenever `resolve_host_path` returns `Some(hit)`:
///   - `hit.path` satisfies `is_valid_single_component_under(expected_prefix, hit.path)`
///   - `hit.path` NEVER contains a `..` traversal component (`!contains_dotdot(hit.path)`)
///   - `hit.path` is NEVER outside its store prefix (`hit.path.prefix_id == expected_prefix.id`)
///   - `hit.path` is NEVER a nested multi-component path (`hit.path.components.len() == 1`)
///   - `hit.path` is NEVER an escaping or dangling symlink
pub proof fn lemma_resolve_host_path_containment(
    active_store: StoreLayer,
    base_stores: Seq<StoreLayer>,
    host_store: StoreLayer,
    forbid_host_store_fallback: bool,
    key: nat,
)
    ensures
        match resolve_host_path(
            active_store,
            base_stores,
            host_store,
            forbid_host_store_fallback,
            key,
        ) {
            Some(hit) => {
                let pfx = prefix_for_source(active_store, base_stores, host_store, hit.source);
                is_valid_single_component_under(pfx, hit.path)
                    && !contains_dotdot(hit.path)
                    && hit.path.prefix_id == pfx.id
                    && hit.path.components.len() == 1
                    && !hit.path.symlink_escapes_or_dangles
                    && valid_store_prefix(pfx)
            },
            None => true,
        },
{
    lemma_probe_base_stores_spec(base_stores, 0, key);
    if let Some(hit) = resolve_host_path(
        active_store,
        base_stores,
        host_store,
        forbid_host_store_fallback,
        key,
    ) {
        let pfx = prefix_for_source(active_store, base_stores, host_store, hit.source);
        assert(is_valid_single_component_under(pfx, hit.path));
        assert forall|i: int|
            #![trigger hit.path.components[i]]
            0 <= i < hit.path.components.len() implies hit.path.components[i]
            != PathComp::DotDot by {
            assert(i == 0);
        };
    }
}

/// Theorem 2.2 (`forbid_host_store_fallback == true` — Host Store NEVER Consulted):
/// When `forbid_host_store_fallback == true`:
///   1. `resolve_host_path` NEVER returns `LookupSource::Host`, AND
///   2. Strong Non-Interference: replacing `host_store` with ANY arbitrary
///      `host_store_alt` produces the EXACT SAME `resolve_host_path` result!
pub proof fn lemma_forbid_host_fallback_never_consults_host(
    active_store: StoreLayer,
    base_stores: Seq<StoreLayer>,
    host_store_a: StoreLayer,
    host_store_b: StoreLayer,
    key: nat,
)
    ensures
        resolve_host_path(active_store, base_stores, host_store_a, true, key)
            == resolve_host_path(active_store, base_stores, host_store_b, true, key),
        match resolve_host_path(active_store, base_stores, host_store_a, true, key) {
            Some(hit) => hit.source != LookupSource::Host,
            None => true,
        },
{
    lemma_probe_base_stores_spec(base_stores, 0, key);
}

/// Theorem 2.3a (Active `--store` Strictly Shadows `--base-store` and Host):
/// If `active_store` has a valid contained entry `p` for `key`, `resolve_host_path`
/// ALWAYS returns `Some(Active, p)` regardless of `base_stores`, `host_store`,
/// or `forbid_host_store_fallback`.
pub proof fn lemma_active_store_strictly_shadows_base_and_host(
    active_store: StoreLayer,
    base_stores: Seq<StoreLayer>,
    host_store: StoreLayer,
    forbid_host_store_fallback: bool,
    key: nat,
    p: CandidatePath,
)
    requires
        probe_store_root(active_store.entries, active_store.prefix, key) == Some(p),
    ensures
        resolve_host_path(active_store, base_stores, host_store, forbid_host_store_fallback, key)
            == Some(ResolvedPath { source: LookupSource::Active, path: p }),
{
}

/// Theorem 2.3b (`--base-store` Strictly Shadows Later Base Stores and Host):
/// If `active_store` misses, every earlier base store `0 <= j < k` misses, and
/// `base_stores[k]` has a valid contained entry `p`, then `resolve_host_path`
/// ALWAYS returns `Some(Base { idx: k }, p)` regardless of later base stores
/// or `host_store`!
pub proof fn lemma_base_store_first_hit_shadows_later_and_host(
    active_store: StoreLayer,
    base_stores: Seq<StoreLayer>,
    host_store: StoreLayer,
    forbid_host_store_fallback: bool,
    key: nat,
    k: nat,
    p: CandidatePath,
)
    requires
        probe_store_root(active_store.entries, active_store.prefix, key).is_none(),
        k < base_stores.len(),
        forall|j: int|
            #![trigger base_stores[j]]
            0 <= j < k ==> probe_store_root(
                base_stores[j].entries,
                base_stores[j].prefix,
                key,
            ).is_none(),
        probe_store_root(base_stores[k as int].entries, base_stores[k as int].prefix, key)
            == Some(p),
    ensures
        resolve_host_path(active_store, base_stores, host_store, forbid_host_store_fallback, key)
            == Some(ResolvedPath { source: LookupSource::Base { idx: k }, path: p }),
{
    lemma_probe_base_stores_spec(base_stores, 0, key);
    match probe_base_stores_from(base_stores, 0, key) {
        Some(hit) => {
            let idx = choose|idx: nat|
                #![trigger base_stores[idx as int]]
                0 <= idx < base_stores.len()
                    && hit.source == (LookupSource::Base { idx })
                    && probe_store_root(
                        base_stores[idx as int].entries,
                        base_stores[idx as int].prefix,
                        key,
                    ) == Some(hit.path)
                    && is_valid_single_component_under(
                        base_stores[idx as int].prefix,
                        hit.path,
                    )
                    && (forall|m: int|
                        #![trigger base_stores[m]]
                        0 <= m < idx ==> probe_store_root(
                            base_stores[m].entries,
                            base_stores[m].prefix,
                            key,
                        ).is_none());
            if idx < k {
                assert(probe_store_root(
                    base_stores[idx as int].entries,
                    base_stores[idx as int].prefix,
                    key,
                ).is_none());
            } else if idx > k {
                assert(probe_store_root(
                    base_stores[k as int].entries,
                    base_stores[k as int].prefix,
                    key,
                ).is_none());
            } else {
                assert(idx == k);
                assert(hit.path == p);
                assert(hit.source == (LookupSource::Base { idx: k }));
            }
        },
        None => {
            assert(probe_store_root(
                base_stores[k as int].entries,
                base_stores[k as int].prefix,
                key,
            ).is_none());
        },
    }
}

/// Theorem 2.3c (Host Store Reached Iff Fallback Allowed and All Higher Tiers Miss):
/// `resolve_host_path` returns a `LookupSource::Host` hit if and only if
/// `!forbid_host_store_fallback`, `active_store` misses, EVERY `base_stores[j]`
/// misses, and `host_store` has a valid contained hit `p`.
pub proof fn lemma_host_store_reached_iff_all_higher_tiers_miss(
    active_store: StoreLayer,
    base_stores: Seq<StoreLayer>,
    host_store: StoreLayer,
    forbid_host_store_fallback: bool,
    key: nat,
    p: CandidatePath,
)
    ensures
        (resolve_host_path(
            active_store,
            base_stores,
            host_store,
            forbid_host_store_fallback,
            key,
        ) == Some(ResolvedPath { source: LookupSource::Host, path: p })) <==> (
            !forbid_host_store_fallback
                && probe_store_root(active_store.entries, active_store.prefix, key).is_none()
                && (forall|j: int|
                    #![trigger base_stores[j]]
                    0 <= j < base_stores.len() ==> probe_store_root(
                        base_stores[j].entries,
                        base_stores[j].prefix,
                        key,
                    ).is_none())
                && probe_store_root(host_store.entries, host_store.prefix, key) == Some(p)
        ),
{
    lemma_probe_base_stores_spec(base_stores, 0, key);
}

} // verus!

fn main() {}
