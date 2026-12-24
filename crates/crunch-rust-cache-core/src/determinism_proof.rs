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
//! 6. Safe Rust Crate-Name Validator (`MAX_CRATE_NAME_LEN`, `validate_safe_crate_name`,
//!    `theorem_safe_crate_name_no_path_traversal`).
//! 7. Safe `.midx` Record Index Validator (`validate_midx_record_index`,
//!    `theorem_midx_record_index_bounds`).
//! 8. Strict GNU `ar` Exhaustion Verdict (`validate_ar_exhausted`,
//!    `theorem_ar_exhausted_fail_closed`).
//! 9. Strict Watch-Overflow / Depth Guard (`should_mark_watch_overflow`,
//!    `theorem_watch_overflow_fail_closed`).
//! 10. Strict `-O3` ABI Body-Retention Soundness (`decide_abi_body_retention_strict`,
//!     `theorem_strict_abi_pub_without_inline_never_preserved`).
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

// ---------------------------------------------------------------------------
// 6. Safe Rust Crate-Name Validator (Zero Path Traversal)
// ---------------------------------------------------------------------------

/// Maximum permitted byte length for a validated Rust crate identifier.
pub const MAX_CRATE_NAME_LEN: usize = 64;

/// ASCII byte constants used by the crate-name validator and path-safety theorem.
pub const ASCII_UPPER_A: u8 = 0x41;
pub const ASCII_UPPER_Z: u8 = 0x5A;
pub const ASCII_LOWER_A: u8 = 0x61;
pub const ASCII_LOWER_Z: u8 = 0x7A;
pub const ASCII_DIGIT_0: u8 = 0x30;
pub const ASCII_DIGIT_9: u8 = 0x39;
pub const ASCII_UNDERSCORE: u8 = 0x5F;
pub const ASCII_SLASH: u8 = 0x2F;
pub const ASCII_BACKSLASH: u8 = 0x5C;
pub const ASCII_DOT: u8 = 0x2E;

/// Pure specification predicate: ASCII Rust identifier start byte (`[A-Za-z_]`).
pub open spec fn is_ascii_ident_start(b: u8) -> bool {
    (ASCII_UPPER_A <= b && b <= ASCII_UPPER_Z)
        || (ASCII_LOWER_A <= b && b <= ASCII_LOWER_Z)
        || b == ASCII_UNDERSCORE
}

/// Pure specification predicate: ASCII Rust identifier continue byte (`[A-Za-z0-9_]`).
pub open spec fn is_ascii_ident_continue(b: u8) -> bool {
    is_ascii_ident_start(b) || (ASCII_DIGIT_0 <= b && b <= ASCII_DIGIT_9)
}

/// Pure specification predicate: `bytes` is a non-empty, length-bounded ASCII
/// Rust crate identifier (`[A-Za-z_][A-Za-z0-9_]*`, `1 <= len <= MAX_CRATE_NAME_LEN`).
pub open spec fn safe_crate_name_spec(bytes: Seq<u8>) -> bool {
    1 <= bytes.len()
        && bytes.len() <= (MAX_CRATE_NAME_LEN as int)
        && is_ascii_ident_start(bytes[0])
        && (forall|i: int| 0 <= i < bytes.len() ==> is_ascii_ident_continue(bytes[i]))
}

/// Formally verified safe Rust crate-name validator preventing path traversal
/// in workspace output directory cleanup and staging.
///
/// Proves exact equivalence:
/// `ok == (1 <= bytes@.len() <= MAX_CRATE_NAME_LEN
///        && is_ascii_ident_start(bytes@[0])
///        && forall|i: int| 0 <= i < bytes@.len() ==> is_ascii_ident_continue(bytes@[i]))`.
pub fn validate_safe_crate_name(bytes: &[u8]) -> (ok: bool)
    ensures
        ok == safe_crate_name_spec(bytes@),
        ok == (1 <= bytes@.len()
            && bytes@.len() <= (MAX_CRATE_NAME_LEN as int)
            && is_ascii_ident_start(bytes@[0])
            && (forall|i: int| 0 <= i < bytes@.len() ==> is_ascii_ident_continue(bytes@[i]))),
{
    let n = bytes.len();
    if n == 0 || n > MAX_CRATE_NAME_LEN {
        return false;
    }
    let b0 = bytes[0];
    if !((ASCII_UPPER_A <= b0 && b0 <= ASCII_UPPER_Z)
        || (ASCII_LOWER_A <= b0 && b0 <= ASCII_LOWER_Z)
        || b0 == ASCII_UNDERSCORE)
    {
        return false;
    }
    let mut i: usize = 1;
    while i < n
        invariant
            1 <= n <= MAX_CRATE_NAME_LEN,
            n == bytes@.len(),
            is_ascii_ident_start(bytes@[0]),
            1 <= i <= n,
            forall|k: int| 0 <= k < (i as int) ==> is_ascii_ident_continue(bytes@[k]),
        decreases n - i,
    {
        let b = bytes[i];
        let valid = (ASCII_UPPER_A <= b && b <= ASCII_UPPER_Z)
            || (ASCII_LOWER_A <= b && b <= ASCII_LOWER_Z)
            || (ASCII_DIGIT_0 <= b && b <= ASCII_DIGIT_9)
            || b == ASCII_UNDERSCORE;
        if !valid {
            proof {
                assert(!is_ascii_ident_continue(bytes@[i as int]));
            }
            return false;
        }
        i = i + 1;
    }
    true
}

/// Formal theorem: every validated safe crate name is non-empty, length-bounded,
/// and contains ZERO path-traversal or NUL bytes (`'/'`, `'\\'`, `'.'`, `0u8`).
pub proof fn theorem_safe_crate_name_no_path_traversal(bytes: Seq<u8>)
    requires
        safe_crate_name_spec(bytes),
    ensures
        1 <= bytes.len() <= (MAX_CRATE_NAME_LEN as int),
        forall|i: int|
            0 <= i < bytes.len() ==> (bytes[i] != ASCII_SLASH
                && bytes[i] != ASCII_BACKSLASH
                && bytes[i] != ASCII_DOT
                && bytes[i] != 0u8),
{
}

// ---------------------------------------------------------------------------
// 7. Safe `.midx` Record Index Validator (Zero Overflow / Zero OOB Panic)
// ---------------------------------------------------------------------------

/// Pure specification predicate: record `idx` is strictly within `entry_count`
/// and its full `[base, base + record_size)` byte span lies within `file_len`
/// with zero integer overflow.
pub open spec fn midx_record_index_valid_spec(
    idx: u32,
    entry_count: u32,
    entries_off: usize,
    record_size: usize,
    file_len: usize,
) -> bool {
    idx < entry_count
        && record_size > 0
        && (entries_off as int) + (idx as int) * (record_size as int) + (record_size as int)
            <= (file_len as int)
}

/// Pure specification of `validate_midx_record_index`.
pub open spec fn validate_midx_record_index_spec(
    idx: u32,
    entry_count: u32,
    entries_off: usize,
    record_size: usize,
    file_len: usize,
) -> Option<usize> {
    if midx_record_index_valid_spec(idx, entry_count, entries_off, record_size, file_len) {
        Some(((entries_off as int) + (idx as int) * (record_size as int)) as usize)
    } else {
        None
    }
}

/// Formally verified `.midx` record byte-offset validator preventing out-of-bounds
/// panics and arithmetic overflow on untrusted/corrupt index files.
///
/// Proves:
/// - Returns `Some(base)` iff `idx < entry_count && record_size > 0
///   && entries_off + (idx as usize) * record_size + record_size <= file_len`
///   with zero integer overflow.
/// - Whenever `Some(base)` is returned, `base == entries_off + (idx as usize) * record_size`
///   and `base + record_size <= file_len`.
pub const fn validate_midx_record_index(
    idx: u32,
    entry_count: u32,
    entries_off: usize,
    record_size: usize,
    file_len: usize,
) -> (out: Option<usize>)
    ensures
        out == validate_midx_record_index_spec(
            idx,
            entry_count,
            entries_off,
            record_size,
            file_len,
        ),
        out.is_some() <==> midx_record_index_valid_spec(
            idx,
            entry_count,
            entries_off,
            record_size,
            file_len,
        ),
        match out {
            Some(base) => {
                idx < entry_count
                    && record_size > 0
                    && (base as int) == (entries_off as int) + (idx as int) * (record_size as int)
                    && (base as int) + (record_size as int) <= (file_len as int)
                    && (entries_off as int) + (idx as int) * (record_size as int)
                        + (record_size as int) <= (file_len as int)
            },
            None => !midx_record_index_valid_spec(
                idx,
                entry_count,
                entries_off,
                record_size,
                file_len,
            ),
        },
{
    if idx >= entry_count || record_size == 0 || entries_off > file_len {
        proof {
            if entries_off > file_len && record_size > 0 {
                assert((idx as int) * (record_size as int) >= 0) by (nonlinear_arith)
                    requires
                        idx >= 0,
                        record_size > 0,
                ;
            }
        }
        return None;
    }
    let remaining = file_len - entries_off;
    let idx_usize = idx as usize;
    let max_records = remaining / record_size;
    if idx_usize >= max_records {
        proof {
            assert((entries_off as int) + (idx as int) * (record_size as int)
                + (record_size as int) > (file_len as int)) by (nonlinear_arith)
                requires
                    entries_off <= file_len,
                    remaining == file_len - entries_off,
                    record_size > 0,
                    max_records == remaining / record_size,
                    (idx as int) >= (max_records as int),
            ;
        }
        return None;
    }
    proof {
        assert((idx_usize as int) * (record_size as int) + (record_size as int)
            <= (remaining as int)) by (nonlinear_arith)
            requires
                record_size > 0,
                max_records == remaining / record_size,
                (idx_usize as int) < (max_records as int),
        ;
    }
    let rel_off = idx_usize * record_size;
    let base = entries_off + rel_off;
    Some(base)
}

/// Formal theorem: every validated `.midx` record base offset is overflow-free,
/// respects `idx < entry_count` and `record_size > 0`, and keeps the entire
/// `[base, base + record_size)` slice strictly within `file_len`.
pub proof fn theorem_midx_record_index_bounds(
    idx: u32,
    entry_count: u32,
    entries_off: usize,
    record_size: usize,
    file_len: usize,
    base: usize,
)
    requires
        validate_midx_record_index_spec(idx, entry_count, entries_off, record_size, file_len)
            == Some(base),
    ensures
        idx < entry_count,
        record_size > 0,
        entries_off <= base,
        (base as int) == (entries_off as int) + (idx as int) * (record_size as int),
        (base as int) + (record_size as int) <= (file_len as int),
{
    assert((idx as int) * (record_size as int) >= 0) by (nonlinear_arith)
        requires
            idx >= 0,
            record_size > 0,
    ;
}

// ---------------------------------------------------------------------------
// 8. Strict GNU `ar` Exhaustion Verdict (Fail-Closed Walker Completion)
// ---------------------------------------------------------------------------

/// Pure specification of `validate_ar_exhausted`.
pub open spec fn validate_ar_exhausted_spec(
    final_offset: usize,
    archive_len: usize,
    malformed_seen: bool,
) -> bool {
    !malformed_seen && final_offset == archive_len
}

/// Formally verified fail-closed GNU `ar` walker exhaustion verdict.
///
/// Proves `ok <==> (!malformed_seen && final_offset == archive_len)`.
pub const fn validate_ar_exhausted(
    final_offset: usize,
    archive_len: usize,
    malformed_seen: bool,
) -> (ok: bool)
    ensures
        ok == validate_ar_exhausted_spec(final_offset, archive_len, malformed_seen),
        ok <==> (!malformed_seen && final_offset == archive_len),
{
    !malformed_seen && final_offset == archive_len
}

/// Formal theorem: GNU `ar` archive canonicalization fails closed whenever any
/// malformed member was observed or trailing unconsumed bytes remain.
pub proof fn theorem_ar_exhausted_fail_closed(
    final_offset: usize,
    archive_len: usize,
    malformed_seen: bool,
)
    ensures
        validate_ar_exhausted_spec(final_offset, archive_len, malformed_seen)
            <==> (!malformed_seen && final_offset == archive_len),
        (malformed_seen || final_offset != archive_len)
            ==> !validate_ar_exhausted_spec(final_offset, archive_len, malformed_seen),
{
}

// ---------------------------------------------------------------------------
// 9. Strict Watch-Overflow / Depth Guard (Zero Silent Watch Misses)
// ---------------------------------------------------------------------------

/// Pure specification of `should_mark_watch_overflow`.
pub open spec fn should_mark_watch_overflow_spec(
    depth: usize,
    max_depth: usize,
    dir_removed_or_moved: bool,
    watch_error_unwatched: bool,
    queue_overflow: bool,
) -> bool {
    depth > max_depth || dir_removed_or_moved || watch_error_unwatched || queue_overflow
}

/// Formally verified fail-closed watch-daemon overflow and recursion-depth guard.
///
/// Proves:
/// `overflow <==> (depth > max_depth || dir_removed_or_moved
///                 || watch_error_unwatched || queue_overflow)`.
pub const fn should_mark_watch_overflow(
    depth: usize,
    max_depth: usize,
    dir_removed_or_moved: bool,
    watch_error_unwatched: bool,
    queue_overflow: bool,
) -> (overflow: bool)
    ensures
        overflow == should_mark_watch_overflow_spec(
            depth,
            max_depth,
            dir_removed_or_moved,
            watch_error_unwatched,
            queue_overflow,
        ),
        overflow
            <==> (depth > max_depth
                || dir_removed_or_moved
                || watch_error_unwatched
                || queue_overflow),
{
    depth > max_depth || dir_removed_or_moved || watch_error_unwatched || queue_overflow
}

/// Formal theorem: any depth overrun, directory move/delete, watch error/unwatch,
/// or kernel event-queue overflow forces watch overflow marking (preventing silent
/// stale zero-stat hits).
pub proof fn theorem_watch_overflow_fail_closed(
    depth: usize,
    max_depth: usize,
    dir_removed_or_moved: bool,
    watch_error_unwatched: bool,
    queue_overflow: bool,
)
    ensures
        should_mark_watch_overflow_spec(
            depth,
            max_depth,
            dir_removed_or_moved,
            watch_error_unwatched,
            queue_overflow,
        ) <==> (depth > max_depth
            || dir_removed_or_moved
            || watch_error_unwatched
            || queue_overflow),
        (!should_mark_watch_overflow_spec(
            depth,
            max_depth,
            dir_removed_or_moved,
            watch_error_unwatched,
            queue_overflow,
        )) <==> (depth <= max_depth
            && !dir_removed_or_moved
            && !watch_error_unwatched
            && !queue_overflow),
{
}

// ---------------------------------------------------------------------------
// 10. Strict `-O3` ABI Body-Retention Soundness
// ---------------------------------------------------------------------------

/// Pure specification of `decide_abi_body_retention_strict`.
pub open spec fn decide_abi_body_retention_strict_spec(
    flags: AbiItemFlags,
    is_explicit_inline_never: bool,
) -> BodyRetentionDecision {
    if is_cross_crate_inlinable_spec(flags) || (flags.is_pub && !is_explicit_inline_never) {
        BodyRetentionDecision::PreserveBodyInInterface
    } else {
        BodyRetentionDecision::StripBodyFromInterface
    }
}

/// Formally verified strict `-O3` Rust ABI body-retention gate closing
/// compiler-inferred cross-crate inlining of plain `pub` functions.
///
/// Proves:
/// - Returns `StripBodyFromInterface` iff `!flags.is_generic && !flags.is_inline
///   && !flags.is_const_fn && !flags.is_macro && !flags.is_trait_default
///   && (!flags.is_pub || is_explicit_inline_never)`.
/// - Any `pub` function without explicit `#[inline(never)]` deterministically
///   returns `PreserveBodyInInterface`.
pub const fn decide_abi_body_retention_strict(
    flags: AbiItemFlags,
    is_explicit_inline_never: bool,
) -> (decision: BodyRetentionDecision)
    ensures
        decision == decide_abi_body_retention_strict_spec(flags, is_explicit_inline_never),
        (decision == BodyRetentionDecision::StripBodyFromInterface)
            <==> (!flags.is_generic
                && !flags.is_inline
                && !flags.is_const_fn
                && !flags.is_macro
                && !flags.is_trait_default
                && (!flags.is_pub || is_explicit_inline_never)),
        (decision == BodyRetentionDecision::PreserveBodyInInterface)
            <==> (flags.is_generic
                || flags.is_inline
                || flags.is_const_fn
                || flags.is_macro
                || flags.is_trait_default
                || (flags.is_pub && !is_explicit_inline_never)),
{
    if flags.is_generic
        || flags.is_inline
        || flags.is_const_fn
        || flags.is_macro
        || flags.is_trait_default
        || (flags.is_pub && !is_explicit_inline_never)
    {
        BodyRetentionDecision::PreserveBodyInInterface
    } else {
        BodyRetentionDecision::StripBodyFromInterface
    }
}

/// Formal theorem: under strict `-O3` ABI body retention, ANY `pub` function
/// without explicit `#[inline(never)]` MUST preserve its body in the canonical
/// interface digest, and stripping is strictly stronger than legacy body retention.
pub proof fn theorem_strict_abi_pub_without_inline_never_preserved(
    flags: AbiItemFlags,
    is_explicit_inline_never: bool,
)
    ensures
        (flags.is_pub && !is_explicit_inline_never)
            ==> (decide_abi_body_retention_strict_spec(flags, is_explicit_inline_never)
                == BodyRetentionDecision::PreserveBodyInInterface),
        (decide_abi_body_retention_strict_spec(flags, is_explicit_inline_never)
            == BodyRetentionDecision::StripBodyFromInterface)
            <==> (!flags.is_generic
                && !flags.is_inline
                && !flags.is_const_fn
                && !flags.is_macro
                && !flags.is_trait_default
                && (!flags.is_pub || is_explicit_inline_never)),
        (decide_abi_body_retention_strict_spec(flags, is_explicit_inline_never)
            == BodyRetentionDecision::StripBodyFromInterface)
            ==> (decide_abi_body_retention_spec(flags)
                == BodyRetentionDecision::StripBodyFromInterface),
{
}

} // verus!
