//! Formally verified 100% Deterministic & Reproducible Build pure core shared
//! across Mantle's ABI early-cutoff canonicalizer, kernel Landlock + NetNS
//! sandbox admission gate, pure-Rust GNU `ar` / `.rlib` deterministic walker,
//! cross-builder bit-for-bit reproducibility quorum, and deterministic Verus
//! `--rlimit` proof receipt cache:
//! 1. Rust ABI Body-Retention Soundness (`AbiItemFlags`, `BodyRetentionDecision`,
//!    `decide_abi_body_retention`).
//! 2. Kernel Sandbox Admission Fail-Closed (`SandboxFacts`, `SandboxDecision`,
//!    `decide_sandbox_admission`).
//! 3. Pure-Rust GNU `ar` / `.rlib` Deterministic Header Walker Bounds & Termination
//!    (`AR_MAGIC_LEN`, `AR_HEADER_LEN`, `validate_ar_member_span`).
//! 4. Cross-Builder Bit-for-Bit Reproducibility Quorum (`ReproAttestation`, `ReproQuorumDecision`,
//!    `decide_repro_quorum`).
//! 5. Deterministic Verus `--rlimit` Proof Cache Soundness (`VerusDetReceiptFacts`,
//!    `VerusDetCacheAction`, `decide_deterministic_verus_cache`).
//!
//! Single-source dual-compiled under both `verus --crate-type=lib --no-cheating --rlimit 30`
//! and `cargo`/`rustc` via `vstd`.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// 1. Rust ABI Body-Retention Soundness
// ---------------------------------------------------------------------------

/// Syntactic & semantic flags classifying a Rust item for canonical ABI interface
/// extraction during early-cutoff digesting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbiItemFlags {
    pub is_pub: bool,
    pub is_generic: bool,
    pub is_inline: bool,
    pub is_const_fn: bool,
    pub is_macro: bool,
    pub is_trait_default: bool,
}

/// Verified decision on whether an item's body must be preserved verbatim in the
/// canonical ABI interface digest or may safely be stripped to `{}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyRetentionDecision {
    /// Cross-crate inlinable / monomorphizable / macro / const-eval / trait-default
    /// item: preserve the full normalized body in the interface digest.
    PreserveBodyInInterface,
    /// Non-generic, non-inline, non-const, non-macro, non-trait-default item:
    /// body edits cannot change downstream ABI or monomorphization.
    StripBodyFromInterface,
}

/// Pure specification predicate: item body can be inspected, expanded, evaluated,
/// or monomorphized across crate boundaries.
pub open spec fn is_cross_crate_inlinable_spec(flags: AbiItemFlags) -> bool {
    flags.is_generic
        || flags.is_inline
        || flags.is_const_fn
        || flags.is_macro
        || flags.is_trait_default
}

/// Pure specification of `decide_abi_body_retention`.
pub open spec fn decide_abi_body_retention_spec(flags: AbiItemFlags) -> BodyRetentionDecision {
    if is_cross_crate_inlinable_spec(flags) {
        BodyRetentionDecision::PreserveBodyInInterface
    } else {
        BodyRetentionDecision::StripBodyFromInterface
    }
}

/// Formally verified Rust ABI body-retention gate.
///
/// Proves:
/// - Returns `StripBodyFromInterface` iff `!flags.is_generic && !flags.is_inline
///   && !flags.is_const_fn && !flags.is_macro && !flags.is_trait_default`.
/// - Any cross-crate-inlinable item (`is_generic || is_inline || is_const_fn
///   || is_macro || is_trait_default`) deterministically returns
///   `PreserveBodyInInterface`.
pub const fn decide_abi_body_retention(flags: AbiItemFlags) -> (decision: BodyRetentionDecision)
    ensures
        decision == decide_abi_body_retention_spec(flags),
        (decision == BodyRetentionDecision::StripBodyFromInterface)
            <==> (!flags.is_generic
                && !flags.is_inline
                && !flags.is_const_fn
                && !flags.is_macro
                && !flags.is_trait_default),
        (decision == BodyRetentionDecision::PreserveBodyInInterface)
            <==> (flags.is_generic
                || flags.is_inline
                || flags.is_const_fn
                || flags.is_macro
                || flags.is_trait_default),
{
    if flags.is_generic
        || flags.is_inline
        || flags.is_const_fn
        || flags.is_macro
        || flags.is_trait_default
    {
        BodyRetentionDecision::PreserveBodyInInterface
    } else {
        BodyRetentionDecision::StripBodyFromInterface
    }
}

/// Formal theorem: Rust ABI body stripping is sound — every cross-crate-inlinable
/// item preserves its body in the interface digest, and stripping occurs iff none
/// of the 5 cross-crate body-leakage flags are set.
pub proof fn theorem_abi_body_retention_soundness(flags: AbiItemFlags)
    ensures
        (decide_abi_body_retention_spec(flags) == BodyRetentionDecision::StripBodyFromInterface)
            <==> (!flags.is_generic
                && !flags.is_inline
                && !flags.is_const_fn
                && !flags.is_macro
                && !flags.is_trait_default),
        (flags.is_generic
            || flags.is_inline
            || flags.is_const_fn
            || flags.is_macro
            || flags.is_trait_default)
            ==> (decide_abi_body_retention_spec(flags)
                == BodyRetentionDecision::PreserveBodyInInterface),
{
}

// ---------------------------------------------------------------------------
// 2. Kernel Sandbox Admission Fail-Closed
// ---------------------------------------------------------------------------

/// Observed hermeticity and kernel sandbox enforcement facts for a build action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxFacts {
    pub landlock_active: bool,
    pub net_ns_isolated: bool,
    pub env_cleared: bool,
    pub undeclared_read_blocked: bool,
    pub net_attempt_detected: bool,
    pub require_strict_sandbox: bool,
}

/// Verified hermetic output admission decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxDecision {
    /// Action satisfies all required hermeticity & sandbox invariants: admit output.
    AdmitHermeticOutput,
    /// Action violated hermeticity or lacked mandatory kernel isolation: reject.
    RejectNonHermetic,
}

/// Pure specification of `decide_sandbox_admission`.
pub open spec fn decide_sandbox_admission_spec(facts: SandboxFacts) -> SandboxDecision {
    if facts.undeclared_read_blocked || facts.net_attempt_detected || !facts.env_cleared {
        SandboxDecision::RejectNonHermetic
    } else if facts.require_strict_sandbox && (!facts.landlock_active || !facts.net_ns_isolated) {
        SandboxDecision::RejectNonHermetic
    } else {
        SandboxDecision::AdmitHermeticOutput
    }
}

/// Formally verified fail-closed kernel sandbox admission gate.
///
/// Proves:
/// - Always returns `RejectNonHermetic` if `facts.undeclared_read_blocked
///   || facts.net_attempt_detected || !facts.env_cleared`.
/// - When `facts.require_strict_sandbox`, returns `AdmitHermeticOutput` iff
///   `facts.landlock_active && facts.net_ns_isolated && facts.env_cleared
///   && !facts.undeclared_read_blocked && !facts.net_attempt_detected`.
pub const fn decide_sandbox_admission(facts: SandboxFacts) -> (decision: SandboxDecision)
    ensures
        decision == decide_sandbox_admission_spec(facts),
        (facts.undeclared_read_blocked || facts.net_attempt_detected || !facts.env_cleared)
            ==> (decision == SandboxDecision::RejectNonHermetic),
        facts.require_strict_sandbox
            ==> ((decision == SandboxDecision::AdmitHermeticOutput)
                <==> (facts.landlock_active
                    && facts.net_ns_isolated
                    && facts.env_cleared
                    && !facts.undeclared_read_blocked
                    && !facts.net_attempt_detected)),
        (decision == SandboxDecision::AdmitHermeticOutput)
            <==> (facts.env_cleared
                && !facts.undeclared_read_blocked
                && !facts.net_attempt_detected
                && (!facts.require_strict_sandbox
                    || (facts.landlock_active && facts.net_ns_isolated))),
{
    if facts.undeclared_read_blocked || facts.net_attempt_detected || !facts.env_cleared {
        SandboxDecision::RejectNonHermetic
    } else if facts.require_strict_sandbox && (!facts.landlock_active || !facts.net_ns_isolated) {
        SandboxDecision::RejectNonHermetic
    } else {
        SandboxDecision::AdmitHermeticOutput
    }
}

/// Formal theorem: kernel sandbox admission fails closed on any undeclared read,
/// network attempt, or uncleared environment, and under strict sandbox mode
/// admits outputs iff both Landlock and network namespace isolation are active
/// with zero violations.
pub proof fn theorem_sandbox_admission_fail_closed(facts: SandboxFacts)
    ensures
        (facts.undeclared_read_blocked || facts.net_attempt_detected || !facts.env_cleared)
            ==> (decide_sandbox_admission_spec(facts) == SandboxDecision::RejectNonHermetic),
        facts.require_strict_sandbox
            ==> ((decide_sandbox_admission_spec(facts) == SandboxDecision::AdmitHermeticOutput)
                <==> (facts.landlock_active
                    && facts.net_ns_isolated
                    && facts.env_cleared
                    && !facts.undeclared_read_blocked
                    && !facts.net_attempt_detected)),
{
}

// ---------------------------------------------------------------------------
// 3. Pure-Rust GNU `ar` / `.rlib` Deterministic Header Walker Bounds & Termination
// ---------------------------------------------------------------------------

/// Length in bytes of the GNU `ar` global archive magic (`"!<arch>\n"`).
pub const AR_MAGIC_LEN: usize = 8;

/// Fixed length in bytes of each GNU `ar` member header.
pub const AR_HEADER_LEN: usize = 60;

/// Pure specification predicate: `(offset, member_size)` defines a valid,
/// overflow-free GNU `ar` member within an archive of `archive_len` bytes.
pub open spec fn ar_member_span_valid_spec(
    archive_len: usize,
    offset: usize,
    member_size: usize,
) -> bool {
    offset >= AR_MAGIC_LEN
        && (offset as int) + (AR_HEADER_LEN as int) <= (archive_len as int)
        && (offset as int) + (AR_HEADER_LEN as int) + (member_size as int) <= (archive_len as int)
}

/// Pure specification of `validate_ar_member_span`.
pub open spec fn validate_ar_member_span_spec(
    archive_len: usize,
    offset: usize,
    member_size: usize,
) -> Option<usize> {
    if ar_member_span_valid_spec(archive_len, offset, member_size) {
        let body_end: int = (offset as int) + (AR_HEADER_LEN as int) + (member_size as int);
        let pad: int = (member_size as int) % 2;
        if pad == 1 && body_end < (archive_len as int) {
            Some((body_end + 1) as usize)
        } else {
            Some(body_end as usize)
        }
    } else {
        None
    }
}

/// Formally verified GNU `ar` / `.rlib` member header walker step validator.
///
/// Proves that whenever `Some(next_offset)` is returned:
/// - `offset >= AR_MAGIC_LEN`
/// - `offset + AR_HEADER_LEN <= archive_len` (zero arithmetic overflow)
/// - `offset + AR_HEADER_LEN + member_size <= archive_len` (zero arithmetic overflow)
/// - `next_offset > offset` (strict progress guaranteeing loop termination)
/// - `next_offset <= archive_len`
/// - `(next_offset == offset + AR_HEADER_LEN + member_size + (member_size % 2))
///    || (next_offset == archive_len && offset + AR_HEADER_LEN + member_size == archive_len)`
pub const fn validate_ar_member_span(
    archive_len: usize,
    offset: usize,
    member_size: usize,
) -> (next_offset: Option<usize>)
    ensures
        next_offset == validate_ar_member_span_spec(archive_len, offset, member_size),
        next_offset.is_some() <==> ar_member_span_valid_spec(archive_len, offset, member_size),
        match next_offset {
            Some(next) => {
                offset >= AR_MAGIC_LEN
                    && (offset as int) + (AR_HEADER_LEN as int) <= (archive_len as int)
                    && (offset as int) + (AR_HEADER_LEN as int) + (member_size as int)
                        <= (archive_len as int)
                    && next > offset
                    && next <= archive_len
                    && (((next as int)
                        == (offset as int) + (AR_HEADER_LEN as int) + (member_size as int)
                            + ((member_size % 2) as int))
                        || (next == archive_len
                            && (offset as int) + (AR_HEADER_LEN as int) + (member_size as int)
                                == (archive_len as int)))
            },
            None => !ar_member_span_valid_spec(archive_len, offset, member_size),
        },
{
    if offset < AR_MAGIC_LEN || offset > archive_len {
        return None;
    }
    let remaining_after_offset = archive_len - offset;
    if remaining_after_offset < AR_HEADER_LEN {
        return None;
    }
    let body_start = offset + AR_HEADER_LEN;
    let remaining_after_header = archive_len - body_start;
    if remaining_after_header < member_size {
        return None;
    }
    let body_end = body_start + member_size;
    let pad = member_size % 2;
    let next = if pad == 1 && body_end < archive_len {
        body_end + 1
    } else {
        body_end
    };
    Some(next)
}

/// Formal theorem: every accepted GNU `ar` member span is strictly in-bounds,
/// overflow-free, preserves 2-byte alignment (or terminates at `archive_len`),
/// and strictly reduces remaining archive bytes (`archive_len - next < archive_len - offset`),
/// guaranteeing deterministic walker termination.
pub proof fn theorem_ar_member_span_bounds_and_termination(
    archive_len: usize,
    offset: usize,
    member_size: usize,
    next: usize,
)
    requires
        validate_ar_member_span_spec(archive_len, offset, member_size) == Some(next),
    ensures
        offset >= AR_MAGIC_LEN,
        (offset as int) + (AR_HEADER_LEN as int) <= (archive_len as int),
        (offset as int) + (AR_HEADER_LEN as int) + (member_size as int) <= (archive_len as int),
        next > offset,
        next <= archive_len,
        (archive_len as int) - (next as int) < (archive_len as int) - (offset as int),
        ((next as int)
            == (offset as int) + (AR_HEADER_LEN as int) + (member_size as int)
                + ((member_size % 2) as int))
            || (next == archive_len
                && (offset as int) + (AR_HEADER_LEN as int) + (member_size as int)
                    == (archive_len as int)),
{
}

// ---------------------------------------------------------------------------
// 4. Cross-Builder Bit-for-Bit Reproducibility Quorum
// ---------------------------------------------------------------------------

/// Signed 256-bit build output attestation produced by a single builder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReproAttestation {
    pub builder_id: u64,
    pub digest_hi: u128,
    pub digest_lo: u128,
    pub signature_valid: bool,
}

/// Verified reproducibility quorum decision over two build attestations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReproQuorumDecision {
    /// Both signatures valid, digests bit-identical, and builder distinctness satisfied.
    PromoteTrusted,
    /// Both signatures valid and digests bit-identical, but distinct builders were required.
    InsufficientDistinctBuilders,
    /// Both signatures valid, but the 256-bit output digests diverge.
    RejectDivergent,
    /// At least one attestation failed cryptographic signature verification.
    RejectInvalidSignature,
}

/// Pure specification of `decide_repro_quorum`.
pub open spec fn decide_repro_quorum_spec(
    a: ReproAttestation,
    b: ReproAttestation,
    require_distinct_builders: bool,
) -> ReproQuorumDecision {
    if !a.signature_valid || !b.signature_valid {
        ReproQuorumDecision::RejectInvalidSignature
    } else if a.digest_hi != b.digest_hi || a.digest_lo != b.digest_lo {
        ReproQuorumDecision::RejectDivergent
    } else if require_distinct_builders && a.builder_id == b.builder_id {
        ReproQuorumDecision::InsufficientDistinctBuilders
    } else {
        ReproQuorumDecision::PromoteTrusted
    }
}

/// Formally verified cross-builder bit-for-bit reproducibility quorum decider.
///
/// Proves an exact 4-way mutually exclusive partition:
/// - `RejectInvalidSignature` iff `!a.signature_valid || !b.signature_valid`.
/// - `RejectDivergent` iff valid signatures and `(a.digest_hi != b.digest_hi || a.digest_lo != b.digest_lo)`.
/// - `InsufficientDistinctBuilders` iff valid signatures, bit-identical digests, and
///   `require_distinct_builders && a.builder_id == b.builder_id`.
/// - `PromoteTrusted` iff valid signatures, bit-identical digests, and
///   `(!require_distinct_builders || a.builder_id != b.builder_id)`.
pub const fn decide_repro_quorum(
    a: ReproAttestation,
    b: ReproAttestation,
    require_distinct_builders: bool,
) -> (decision: ReproQuorumDecision)
    ensures
        decision == decide_repro_quorum_spec(a, b, require_distinct_builders),
        (decision == ReproQuorumDecision::RejectInvalidSignature)
            <==> (!a.signature_valid || !b.signature_valid),
        (decision == ReproQuorumDecision::RejectDivergent)
            <==> (a.signature_valid
                && b.signature_valid
                && (a.digest_hi != b.digest_hi || a.digest_lo != b.digest_lo)),
        (decision == ReproQuorumDecision::InsufficientDistinctBuilders)
            <==> (a.signature_valid
                && b.signature_valid
                && a.digest_hi == b.digest_hi
                && a.digest_lo == b.digest_lo
                && require_distinct_builders
                && a.builder_id == b.builder_id),
        (decision == ReproQuorumDecision::PromoteTrusted)
            <==> (a.signature_valid
                && b.signature_valid
                && a.digest_hi == b.digest_hi
                && a.digest_lo == b.digest_lo
                && (!require_distinct_builders || a.builder_id != b.builder_id)),
{
    if !a.signature_valid || !b.signature_valid {
        ReproQuorumDecision::RejectInvalidSignature
    } else if a.digest_hi != b.digest_hi || a.digest_lo != b.digest_lo {
        ReproQuorumDecision::RejectDivergent
    } else if require_distinct_builders && a.builder_id == b.builder_id {
        ReproQuorumDecision::InsufficientDistinctBuilders
    } else {
        ReproQuorumDecision::PromoteTrusted
    }
}

/// Formal theorem: reproducibility quorum is order-independent (symmetric),
/// fails closed on invalid signatures or any 1-bit digest divergence, enforces
/// distinct-builder separation when requested, and promotes iff all soundness
/// criteria hold simultaneously.
pub proof fn theorem_repro_quorum_soundness_and_symmetry(
    a: ReproAttestation,
    b: ReproAttestation,
    require_distinct_builders: bool,
)
    ensures
        decide_repro_quorum_spec(a, b, require_distinct_builders)
            == decide_repro_quorum_spec(b, a, require_distinct_builders),
        (!a.signature_valid || !b.signature_valid)
            ==> (decide_repro_quorum_spec(a, b, require_distinct_builders)
                == ReproQuorumDecision::RejectInvalidSignature),
        (a.signature_valid
            && b.signature_valid
            && (a.digest_hi != b.digest_hi || a.digest_lo != b.digest_lo))
            ==> (decide_repro_quorum_spec(a, b, require_distinct_builders)
                == ReproQuorumDecision::RejectDivergent),
        (a.signature_valid
            && b.signature_valid
            && a.digest_hi == b.digest_hi
            && a.digest_lo == b.digest_lo
            && require_distinct_builders
            && a.builder_id == b.builder_id)
            ==> (decide_repro_quorum_spec(a, b, require_distinct_builders)
                == ReproQuorumDecision::InsufficientDistinctBuilders),
        (decide_repro_quorum_spec(a, b, require_distinct_builders)
            == ReproQuorumDecision::PromoteTrusted)
            <==> (a.signature_valid
                && b.signature_valid
                && a.digest_hi == b.digest_hi
                && a.digest_lo == b.digest_lo
                && (!require_distinct_builders || a.builder_id != b.builder_id)),
{
}

// ---------------------------------------------------------------------------
// 5. Deterministic Verus `--rlimit` Proof Cache Soundness
// ---------------------------------------------------------------------------

/// Verification facts for reusing a content-addressed deterministic Verus
/// `--no-cheating --rlimit` proof receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerusDetReceiptFacts {
    pub use_cache: bool,
    pub receipt_exists: bool,
    pub source_hash_match: bool,
    pub verus_store_hash_match: bool,
    pub z3_store_hash_match: bool,
    pub rlimit_match: bool,
    pub no_cheating_flag: bool,
    pub receipt_errors: u32,
}

/// Verified action for deterministic Verus proof execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerusDetCacheAction {
    /// All 8 soundness invariants hold: reuse cached verified proof receipt.
    ReuseVerifiedReceipt,
    /// Any soundness invariant is missing or mismatched: run fresh Verus with `--rlimit`.
    RunFreshVerusWithRlimit,
}

/// Pure specification predicate: all 8 deterministic proof-cache soundness
/// conditions hold simultaneously.
pub open spec fn verus_det_receipt_sound_spec(facts: VerusDetReceiptFacts) -> bool {
    facts.use_cache
        && facts.receipt_exists
        && facts.source_hash_match
        && facts.verus_store_hash_match
        && facts.z3_store_hash_match
        && facts.rlimit_match
        && facts.no_cheating_flag
        && facts.receipt_errors == 0
}

/// Pure specification of `decide_deterministic_verus_cache`.
pub open spec fn decide_deterministic_verus_cache_spec(
    facts: VerusDetReceiptFacts,
) -> VerusDetCacheAction {
    if verus_det_receipt_sound_spec(facts) {
        VerusDetCacheAction::ReuseVerifiedReceipt
    } else {
        VerusDetCacheAction::RunFreshVerusWithRlimit
    }
}

/// Formally verified deterministic Verus `--rlimit` proof cache gate.
///
/// Proves:
/// - Returns `ReuseVerifiedReceipt` iff ALL 8 soundness fields hold (`use_cache`,
///   `receipt_exists`, `source_hash_match`, `verus_store_hash_match`,
///   `z3_store_hash_match`, `rlimit_match`, `no_cheating_flag`, and
///   `receipt_errors == 0`).
/// - Fails closed to `RunFreshVerusWithRlimit` whenever any single field fails.
pub const fn decide_deterministic_verus_cache(
    facts: VerusDetReceiptFacts,
) -> (action: VerusDetCacheAction)
    ensures
        action == decide_deterministic_verus_cache_spec(facts),
        (action == VerusDetCacheAction::ReuseVerifiedReceipt)
            <==> (facts.use_cache
                && facts.receipt_exists
                && facts.source_hash_match
                && facts.verus_store_hash_match
                && facts.z3_store_hash_match
                && facts.rlimit_match
                && facts.no_cheating_flag
                && facts.receipt_errors == 0),
        (action == VerusDetCacheAction::RunFreshVerusWithRlimit)
            <==> (!facts.use_cache
                || !facts.receipt_exists
                || !facts.source_hash_match
                || !facts.verus_store_hash_match
                || !facts.z3_store_hash_match
                || !facts.rlimit_match
                || !facts.no_cheating_flag
                || facts.receipt_errors != 0),
{
    if facts.use_cache
        && facts.receipt_exists
        && facts.source_hash_match
        && facts.verus_store_hash_match
        && facts.z3_store_hash_match
        && facts.rlimit_match
        && facts.no_cheating_flag
        && facts.receipt_errors == 0
    {
        VerusDetCacheAction::ReuseVerifiedReceipt
    } else {
        VerusDetCacheAction::RunFreshVerusWithRlimit
    }
}

/// Formal theorem: deterministic Verus proof receipt reuse is strictly sound —
/// any change in source hash, Verus store path, Z3 store path, `--rlimit`,
/// `--no-cheating`, cache enablement, receipt existence, or non-zero error count
/// forces fresh Z3 verification with `--rlimit`.
pub proof fn theorem_deterministic_verus_cache_soundness(facts: VerusDetReceiptFacts)
    ensures
        (decide_deterministic_verus_cache_spec(facts) == VerusDetCacheAction::ReuseVerifiedReceipt)
            <==> (facts.use_cache
                && facts.receipt_exists
                && facts.source_hash_match
                && facts.verus_store_hash_match
                && facts.z3_store_hash_match
                && facts.rlimit_match
                && facts.no_cheating_flag
                && facts.receipt_errors == 0),
        (!facts.use_cache
            || !facts.receipt_exists
            || !facts.source_hash_match
            || !facts.verus_store_hash_match
            || !facts.z3_store_hash_match
            || !facts.rlimit_match
            || !facts.no_cheating_flag
            || facts.receipt_errors != 0)
            ==> (decide_deterministic_verus_cache_spec(facts)
                == VerusDetCacheAction::RunFreshVerusWithRlimit),
{
}

} // verus!
