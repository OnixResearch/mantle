//! Formally verified Build-Singularity pure core shared across Mantle's local
//! zero-stat watch daemon, ABI early-cutoff engine, zero-copy materializer,
//! 0-RTT inline QUIC remote execution router, FastCDC delta transfer planner,
//! and `.rmeta`-first fleet build pipeliner:
//! 1. ABI Early-Cutoff Soundness (`AbiCutoffDigest`, `AbiCutoffAction`, `decide_abi_early_cutoff`).
//! 2. In-Memory Watch DAG Dirty Frontier (`MAX_WATCH_NODES`, `WatchDagState`, `WatchAction`,
//!    `decide_watch_dag_action`).
//! 3. Zero-Copy Materialization Strategy (`MaterializeStrategy`, `decide_materialize_strategy`).
//! 4. 0-RTT Inline QUIC Remote Exec vs Local Routing (`MAX_INLINE_QUIC_PAYLOAD_BYTES`,
//!    `RemoteExecDecision`, `decide_inline_quic_exec`).
//! 5. Content-Defined Chunking (CDC) Delta Transfer Planner (`CdcPlanSummary`,
//!    `plan_cdc_delta_transfer`).
//! 6. `.rmeta`-First Fleet Pipelining Readiness (`RmetaPipelineAction`,
//!    `decide_rmeta_pipeline_action`).
//!
//! Single-source dual-compiled under both `verus --crate-type=lib --no-cheating`
//! and `cargo`/`rustc` via `vstd`.

use vstd::prelude::*;

verus! {

/// Hard upper bound on watched nodes tracked in-memory before falling back to a full rescan.
pub const MAX_WATCH_NODES: usize = 65_536;

/// Maximum input payload size (256 KiB) eligible for 0-RTT inline QUIC remote execution.
pub const MAX_INLINE_QUIC_PAYLOAD_BYTES: usize = 262_144;

// ---------------------------------------------------------------------------
// 1. ABI Early-Cutoff Soundness
// ---------------------------------------------------------------------------

/// 512-bit split digest binding a crate's canonical public ABI/interface
/// (`interface_hi`, `interface_lo`) separately from its full compiled artifact
/// bytes (`artifact_hi`, `artifact_lo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbiCutoffDigest {
    pub interface_hi: u128,
    pub interface_lo: u128,
    pub artifact_hi: u128,
    pub artifact_lo: u128,
}

/// Verified early-cutoff scheduling decision for downstream dependents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbiCutoffAction {
    /// Interface digest is canonically identical and sound: skip downstream rebuilds.
    SkipDownstreamRebuilds,
    /// Interface changed, missing, non-canonical, or tainted by undeclared read: propagate.
    PropagateInvalidation,
}

/// Pure specification predicate: two digests agree on their 256-bit public ABI interface.
pub open spec fn abi_interface_matches_spec(
    prior: AbiCutoffDigest,
    current: AbiCutoffDigest,
) -> bool {
    prior.interface_hi == current.interface_hi && prior.interface_lo == current.interface_lo
}

/// Pure specification of `decide_abi_early_cutoff`.
pub open spec fn decide_abi_early_cutoff_spec(
    has_prior: bool,
    prior: AbiCutoffDigest,
    current: AbiCutoffDigest,
    interface_canonical: bool,
    undeclared_read_detected: bool,
) -> AbiCutoffAction {
    if has_prior
        && interface_canonical
        && !undeclared_read_detected
        && abi_interface_matches_spec(prior, current)
    {
        AbiCutoffAction::SkipDownstreamRebuilds
    } else {
        AbiCutoffAction::PropagateInvalidation
    }
}

/// Formally verified ABI early-cutoff decision.
///
/// Proves:
/// - Returns `SkipDownstreamRebuilds` iff a prior digest exists, the interface
///   extraction is canonical, zero undeclared reads occurred, and the 256-bit
///   interface digest matches (independent of artifact byte changes).
/// - Fails closed (`PropagateInvalidation`) on undeclared reads, non-canonical
///   interface extraction, missing prior digest, or any 1-bit interface change.
pub const fn decide_abi_early_cutoff(
    has_prior: bool,
    prior: AbiCutoffDigest,
    current: AbiCutoffDigest,
    interface_canonical: bool,
    undeclared_read_detected: bool,
) -> (action: AbiCutoffAction)
    ensures
        action == decide_abi_early_cutoff_spec(
            has_prior,
            prior,
            current,
            interface_canonical,
            undeclared_read_detected,
        ),
        (action == AbiCutoffAction::SkipDownstreamRebuilds)
            <==> (has_prior
                && interface_canonical
                && !undeclared_read_detected
                && prior.interface_hi == current.interface_hi
                && prior.interface_lo == current.interface_lo),
        (action == AbiCutoffAction::PropagateInvalidation)
            <==> (!has_prior
                || !interface_canonical
                || undeclared_read_detected
                || prior.interface_hi != current.interface_hi
                || prior.interface_lo != current.interface_lo),
{
    if has_prior
        && interface_canonical
        && !undeclared_read_detected
        && prior.interface_hi == current.interface_hi
        && prior.interface_lo == current.interface_lo
    {
        AbiCutoffAction::SkipDownstreamRebuilds
    } else {
        AbiCutoffAction::PropagateInvalidation
    }
}

/// Formal theorem: ABI early cutoff fails closed whenever an undeclared read is
/// detected, the interface representation is non-canonical, no prior digest exists,
/// or any bit of the public interface digest diverges.
pub proof fn theorem_abi_early_cutoff_fail_closed(
    has_prior: bool,
    prior: AbiCutoffDigest,
    current: AbiCutoffDigest,
    interface_canonical: bool,
    undeclared_read_detected: bool,
)
    requires
        !has_prior
            || !interface_canonical
            || undeclared_read_detected
            || prior.interface_hi != current.interface_hi
            || prior.interface_lo != current.interface_lo,
    ensures
        decide_abi_early_cutoff_spec(
            has_prior,
            prior,
            current,
            interface_canonical,
            undeclared_read_detected,
        ) == AbiCutoffAction::PropagateInvalidation,
{
}

/// Formal theorem: when interface soundness holds, arbitrary private-body edits
/// that mutate `artifact_hi` / `artifact_lo` still preserve `SkipDownstreamRebuilds`.
pub proof fn theorem_abi_early_cutoff_artifact_independence(
    prior: AbiCutoffDigest,
    current: AbiCutoffDigest,
    alt_artifact_hi: u128,
    alt_artifact_lo: u128,
)
    requires
        prior.interface_hi == current.interface_hi,
        prior.interface_lo == current.interface_lo,
    ensures
        decide_abi_early_cutoff_spec(true, prior, current, true, false)
            == AbiCutoffAction::SkipDownstreamRebuilds,
        decide_abi_early_cutoff_spec(
            true,
            prior,
            AbiCutoffDigest {
                interface_hi: current.interface_hi,
                interface_lo: current.interface_lo,
                artifact_hi: alt_artifact_hi,
                artifact_lo: alt_artifact_lo,
            },
            true,
            false,
        ) == AbiCutoffAction::SkipDownstreamRebuilds,
{
}

// ---------------------------------------------------------------------------
// 2. In-Memory Watch DAG Dirty Frontier
// ---------------------------------------------------------------------------

/// Snapshot of the persistent in-memory filesystem watcher DAG state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchDagState {
    pub epoch: u64,
    pub watched_files: usize,
    pub dirty_files: usize,
    pub overflowed: bool,
    pub initialized: bool,
}

/// Verified build-graph query execution mode for `mantle watch query`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchAction {
    /// Zero-stat null build: watcher is healthy and dirty frontier is empty.
    ZeroStatNullBuild,
    /// Bounded incremental evaluation over the exact non-empty dirty frontier.
    IncrementalDirtyFrontier,
    /// Fail-closed full filesystem rescan fallback.
    FullRescanFallback,
}

/// Pure specification of `decide_watch_dag_action`.
pub open spec fn decide_watch_dag_action_spec(
    state: WatchDagState,
    force_full: bool,
) -> WatchAction {
    if !force_full
        && state.initialized
        && !state.overflowed
        && state.watched_files <= MAX_WATCH_NODES
    {
        if state.dirty_files == 0 {
            WatchAction::ZeroStatNullBuild
        } else {
            WatchAction::IncrementalDirtyFrontier
        }
    } else {
        WatchAction::FullRescanFallback
    }
}

/// Formally verified watch DAG action partitioner.
///
/// Proves an exact 3-way partition:
/// - `ZeroStatNullBuild` iff healthy, unforced, within `MAX_WATCH_NODES`, and `dirty_files == 0`.
/// - `IncrementalDirtyFrontier` iff healthy, unforced, within `MAX_WATCH_NODES`, and `dirty_files > 0`.
/// - `FullRescanFallback` iff forced, uninitialized, overflowed, or `watched_files > MAX_WATCH_NODES`.
pub const fn decide_watch_dag_action(
    state: WatchDagState,
    force_full: bool,
) -> (action: WatchAction)
    ensures
        action == decide_watch_dag_action_spec(state, force_full),
        (action == WatchAction::ZeroStatNullBuild)
            <==> (!force_full
                && state.initialized
                && !state.overflowed
                && state.dirty_files == 0
                && state.watched_files <= MAX_WATCH_NODES),
        (action == WatchAction::IncrementalDirtyFrontier)
            <==> (!force_full
                && state.initialized
                && !state.overflowed
                && state.dirty_files > 0
                && state.watched_files <= MAX_WATCH_NODES),
        (action == WatchAction::FullRescanFallback)
            <==> (force_full
                || !state.initialized
                || state.overflowed
                || state.watched_files > MAX_WATCH_NODES),
{
    if !force_full
        && state.initialized
        && !state.overflowed
        && state.watched_files <= MAX_WATCH_NODES
    {
        if state.dirty_files == 0 {
            WatchAction::ZeroStatNullBuild
        } else {
            WatchAction::IncrementalDirtyFrontier
        }
    } else {
        WatchAction::FullRescanFallback
    }
}

/// Formal theorem: `decide_watch_dag_action_spec` forms an exact exhaustive,
/// mutually exclusive partition and always falls back on overflow, uninitialized
/// state, forced rescan, or watch-node overflow past `MAX_WATCH_NODES`.
pub proof fn theorem_watch_dag_action_exact_partition(
    state: WatchDagState,
    force_full: bool,
)
    ensures
        (decide_watch_dag_action_spec(state, force_full) == WatchAction::ZeroStatNullBuild)
            <==> (!force_full
                && state.initialized
                && !state.overflowed
                && state.dirty_files == 0
                && state.watched_files <= MAX_WATCH_NODES),
        (decide_watch_dag_action_spec(state, force_full) == WatchAction::IncrementalDirtyFrontier)
            <==> (!force_full
                && state.initialized
                && !state.overflowed
                && state.dirty_files > 0
                && state.watched_files <= MAX_WATCH_NODES),
        (decide_watch_dag_action_spec(state, force_full) == WatchAction::FullRescanFallback)
            <==> (force_full
                || !state.initialized
                || state.overflowed
                || state.watched_files > MAX_WATCH_NODES),
{
}

// ---------------------------------------------------------------------------
// 3. Zero-Copy Materialization Strategy
// ---------------------------------------------------------------------------

/// Verified strategy for exposing a CAS-backed artifact to a build consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializeStrategy {
    /// Consumer does not need local bytes yet: pass a lazy CAS digest handle.
    DeferredCasHandle,
    /// Same filesystem with CoW support: clone via zero-copy reflink.
    ReflinkZeroCopy,
    /// Same filesystem without reflink on an immutable target: zero-copy hardlink.
    HardlinkImmutable,
    /// Portable streaming copy fallback when zero-copy primitives do not apply.
    StreamingCopyFallback,
}

/// Pure specification of `decide_materialize_strategy`.
pub open spec fn decide_materialize_strategy_spec(
    consumer_needs_local_bytes: bool,
    same_filesystem: bool,
    supports_reflink: bool,
    target_immutable: bool,
    blake3_verified: bool,
) -> Option<MaterializeStrategy> {
    if !blake3_verified {
        None
    } else if !consumer_needs_local_bytes {
        Some(MaterializeStrategy::DeferredCasHandle)
    } else if same_filesystem && supports_reflink {
        Some(MaterializeStrategy::ReflinkZeroCopy)
    } else if same_filesystem && target_immutable {
        Some(MaterializeStrategy::HardlinkImmutable)
    } else {
        Some(MaterializeStrategy::StreamingCopyFallback)
    }
}

/// Formally verified zero-copy materialization selector.
///
/// Proves:
/// - Fails closed (`None`) whenever `!blake3_verified`.
/// - Emits `Some(DeferredCasHandle)` whenever verified and local bytes are not needed.
/// - Strictly prefers `ReflinkZeroCopy` over `HardlinkImmutable` when both are available
///   on the same filesystem.
/// - Never hardlinks across filesystems or onto mutable targets.
pub const fn decide_materialize_strategy(
    consumer_needs_local_bytes: bool,
    same_filesystem: bool,
    supports_reflink: bool,
    target_immutable: bool,
    blake3_verified: bool,
) -> (strategy: Option<MaterializeStrategy>)
    ensures
        strategy == decide_materialize_strategy_spec(
            consumer_needs_local_bytes,
            same_filesystem,
            supports_reflink,
            target_immutable,
            blake3_verified,
        ),
        strategy.is_none() <==> !blake3_verified,
        (strategy == Some(MaterializeStrategy::DeferredCasHandle))
            <==> (blake3_verified && !consumer_needs_local_bytes),
        (strategy == Some(MaterializeStrategy::ReflinkZeroCopy))
            <==> (blake3_verified
                && consumer_needs_local_bytes
                && same_filesystem
                && supports_reflink),
        (strategy == Some(MaterializeStrategy::HardlinkImmutable))
            <==> (blake3_verified
                && consumer_needs_local_bytes
                && same_filesystem
                && !supports_reflink
                && target_immutable),
        (strategy == Some(MaterializeStrategy::StreamingCopyFallback))
            <==> (blake3_verified
                && consumer_needs_local_bytes
                && (!same_filesystem || (!supports_reflink && !target_immutable))),
{
    if !blake3_verified {
        None
    } else if !consumer_needs_local_bytes {
        Some(MaterializeStrategy::DeferredCasHandle)
    } else if same_filesystem && supports_reflink {
        Some(MaterializeStrategy::ReflinkZeroCopy)
    } else if same_filesystem && target_immutable {
        Some(MaterializeStrategy::HardlinkImmutable)
    } else {
        Some(MaterializeStrategy::StreamingCopyFallback)
    }
}

/// Formal theorem: unverified artifacts can never be materialized under any
/// strategy, reflink strictly dominates hardlink when both are eligible, and
/// hardlinks are strictly confined to immutable targets on the same filesystem.
pub proof fn theorem_materialize_strategy_soundness_and_priority(
    consumer_needs_local_bytes: bool,
    same_filesystem: bool,
    supports_reflink: bool,
    target_immutable: bool,
    blake3_verified: bool,
)
    ensures
        !blake3_verified
            ==> decide_materialize_strategy_spec(
                consumer_needs_local_bytes,
                same_filesystem,
                supports_reflink,
                target_immutable,
                blake3_verified,
            ).is_none(),
        (blake3_verified && consumer_needs_local_bytes && same_filesystem && supports_reflink)
            ==> decide_materialize_strategy_spec(
                consumer_needs_local_bytes,
                same_filesystem,
                supports_reflink,
                target_immutable,
                blake3_verified,
            ) == Some(MaterializeStrategy::ReflinkZeroCopy),
        (decide_materialize_strategy_spec(
            consumer_needs_local_bytes,
            same_filesystem,
            supports_reflink,
            target_immutable,
            blake3_verified,
        ) == Some(MaterializeStrategy::HardlinkImmutable))
            ==> (blake3_verified && same_filesystem && target_immutable && !supports_reflink),
{
}

// ---------------------------------------------------------------------------
// 4. 0-RTT Inline QUIC Remote Exec vs Local Routing
// ---------------------------------------------------------------------------

/// Verified execution routing decision between inline QUIC, CDC-chunked QUIC,
/// and local execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteExecDecision {
    /// Small payload + profitable RTT: ship inputs inline on a 0-RTT QUIC stream.
    InlineQuicRemoteExec,
    /// Large payload + profitable RTT + CDC delta chunks available: stream deltas.
    ChunkedCdcRemoteExec,
    /// Peer unavailable, RTT unprofitable, or large payload without CDC deltas: run locally.
    LocalExecFallback,
}

/// Pure specification of `u32::saturating_mul(2)` (overflow-free exact semantics).
pub open spec fn saturating_double_u32_spec(x: u32) -> u32 {
    if (x as int) * 2 > (u32::MAX as int) {
        u32::MAX
    } else {
        ((x as int) * 2) as u32
    }
}

/// Verified overflow-free `x.saturating_mul(2)` for `u32`.
pub const fn saturating_double_u32(x: u32) -> (out: u32)
    ensures
        out == saturating_double_u32_spec(x),
        out as int == if (x as int) * 2 > (u32::MAX as int) {
            u32::MAX as int
        } else {
            (x as int) * 2
        },
{
    if x > u32::MAX / 2 {
        u32::MAX
    } else {
        x * 2
    }
}

/// Pure specification of `decide_inline_quic_exec`.
pub open spec fn decide_inline_quic_exec_spec(
    healthy_peer_available: bool,
    input_bytes: usize,
    estimated_local_ms: u32,
    peer_rtt_ms: u32,
    delta_chunks_available: bool,
) -> RemoteExecDecision {
    if !healthy_peer_available || estimated_local_ms <= saturating_double_u32_spec(peer_rtt_ms) {
        RemoteExecDecision::LocalExecFallback
    } else if input_bytes <= MAX_INLINE_QUIC_PAYLOAD_BYTES {
        RemoteExecDecision::InlineQuicRemoteExec
    } else if delta_chunks_available {
        RemoteExecDecision::ChunkedCdcRemoteExec
    } else {
        RemoteExecDecision::LocalExecFallback
    }
}

/// Formally verified 0-RTT inline QUIC vs CDC remote vs local execution router.
///
/// Proves:
/// - Always falls back locally if no healthy peer exists or `estimated_local_ms <= peer_rtt_ms.saturating_mul(2)`.
/// - Uses `InlineQuicRemoteExec` iff remote is profitable and `input_bytes <= MAX_INLINE_QUIC_PAYLOAD_BYTES`.
/// - Uses `ChunkedCdcRemoteExec` iff remote is profitable, payload exceeds the inline cap, and CDC deltas are available.
/// - Otherwise falls back locally.
pub const fn decide_inline_quic_exec(
    healthy_peer_available: bool,
    input_bytes: usize,
    estimated_local_ms: u32,
    peer_rtt_ms: u32,
    delta_chunks_available: bool,
) -> (decision: RemoteExecDecision)
    ensures
        decision == decide_inline_quic_exec_spec(
            healthy_peer_available,
            input_bytes,
            estimated_local_ms,
            peer_rtt_ms,
            delta_chunks_available,
        ),
        (decision == RemoteExecDecision::InlineQuicRemoteExec)
            <==> (healthy_peer_available
                && estimated_local_ms > saturating_double_u32_spec(peer_rtt_ms)
                && input_bytes <= MAX_INLINE_QUIC_PAYLOAD_BYTES),
        (decision == RemoteExecDecision::ChunkedCdcRemoteExec)
            <==> (healthy_peer_available
                && estimated_local_ms > saturating_double_u32_spec(peer_rtt_ms)
                && input_bytes > MAX_INLINE_QUIC_PAYLOAD_BYTES
                && delta_chunks_available),
        (decision == RemoteExecDecision::LocalExecFallback)
            <==> (!healthy_peer_available
                || estimated_local_ms <= saturating_double_u32_spec(peer_rtt_ms)
                || (input_bytes > MAX_INLINE_QUIC_PAYLOAD_BYTES && !delta_chunks_available)),
{
    let two_rtt_ms = saturating_double_u32(peer_rtt_ms);
    if !healthy_peer_available || estimated_local_ms <= two_rtt_ms {
        RemoteExecDecision::LocalExecFallback
    } else if input_bytes <= MAX_INLINE_QUIC_PAYLOAD_BYTES {
        RemoteExecDecision::InlineQuicRemoteExec
    } else if delta_chunks_available {
        RemoteExecDecision::ChunkedCdcRemoteExec
    } else {
        RemoteExecDecision::LocalExecFallback
    }
}

/// Formal theorem: remote execution (inline or chunked) is only chosen when a
/// healthy peer is available and the true mathematical `2 * peer_rtt_ms` is
/// strictly below `estimated_local_ms`, and inline QUIC never exceeds
/// `MAX_INLINE_QUIC_PAYLOAD_BYTES`.
pub proof fn theorem_inline_quic_exec_profitability_and_bounds(
    healthy_peer_available: bool,
    input_bytes: usize,
    estimated_local_ms: u32,
    peer_rtt_ms: u32,
    delta_chunks_available: bool,
)
    ensures
        (decide_inline_quic_exec_spec(
            healthy_peer_available,
            input_bytes,
            estimated_local_ms,
            peer_rtt_ms,
            delta_chunks_available,
        ) != RemoteExecDecision::LocalExecFallback)
            ==> (healthy_peer_available
                && (estimated_local_ms as int) > 2 * (peer_rtt_ms as int)),
        (decide_inline_quic_exec_spec(
            healthy_peer_available,
            input_bytes,
            estimated_local_ms,
            peer_rtt_ms,
            delta_chunks_available,
        ) == RemoteExecDecision::InlineQuicRemoteExec)
            ==> (input_bytes <= MAX_INLINE_QUIC_PAYLOAD_BYTES),
        (decide_inline_quic_exec_spec(
            healthy_peer_available,
            input_bytes,
            estimated_local_ms,
            peer_rtt_ms,
            delta_chunks_available,
        ) == RemoteExecDecision::ChunkedCdcRemoteExec)
            ==> (input_bytes > MAX_INLINE_QUIC_PAYLOAD_BYTES && delta_chunks_available),
{
}

// ---------------------------------------------------------------------------
// 5. Content-Defined Chunking (CDC) Delta Transfer Planner
// ---------------------------------------------------------------------------

/// Verified summary of a FastCDC delta transfer plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdcPlanSummary {
    pub total_chunks: usize,
    pub missing_chunks: usize,
    pub use_delta: bool,
}

/// Pure specification of `min(matched_chunks, total_chunks)`.
pub open spec fn clamped_matched_chunks_spec(total_chunks: usize, matched_chunks: usize) -> usize {
    if matched_chunks > total_chunks {
        total_chunks
    } else {
        matched_chunks
    }
}

/// Pure specification of `plan_cdc_delta_transfer`.
pub open spec fn plan_cdc_delta_transfer_spec(
    total_chunks: usize,
    matched_chunks: usize,
) -> CdcPlanSummary {
    let clamped = clamped_matched_chunks_spec(total_chunks, matched_chunks);
    let missing = (total_chunks - clamped) as usize;
    let use_delta = total_chunks > 0 && matched_chunks > 0 && missing < total_chunks;
    CdcPlanSummary {
        total_chunks,
        missing_chunks: missing,
        use_delta,
    }
}

/// Formally verified Content-Defined Chunking (CDC) delta transfer planner.
///
/// Proves:
/// - Zero underflow even when `matched_chunks > total_chunks`.
/// - Exact conservation: `missing_chunks == total_chunks - min(matched_chunks, total_chunks)`.
/// - Bounded transfer: `missing_chunks <= total_chunks`.
/// - Delta mode iff `total_chunks > 0 && matched_chunks > 0 && missing_chunks < total_chunks`.
pub const fn plan_cdc_delta_transfer(
    total_chunks: usize,
    matched_chunks: usize,
) -> (plan: CdcPlanSummary)
    ensures
        plan == plan_cdc_delta_transfer_spec(total_chunks, matched_chunks),
        plan.total_chunks == total_chunks,
        plan.missing_chunks == total_chunks - clamped_matched_chunks_spec(total_chunks, matched_chunks),
        plan.missing_chunks <= total_chunks,
        plan.use_delta
            == (total_chunks > 0 && matched_chunks > 0 && plan.missing_chunks < total_chunks),
{
    let clamped_matched = if matched_chunks > total_chunks {
        total_chunks
    } else {
        matched_chunks
    };
    let missing_chunks = total_chunks - clamped_matched;
    let use_delta = total_chunks > 0 && matched_chunks > 0 && missing_chunks < total_chunks;
    CdcPlanSummary {
        total_chunks,
        missing_chunks,
        use_delta,
    }
}

/// Formal theorem: CDC delta planning conserves total chunks without underflow,
/// sends zero chunks when all chunks match, and disables delta overhead when
/// no chunks match or the artifact is empty.
pub proof fn theorem_cdc_delta_transfer_conservation_and_extremes(
    total_chunks: usize,
    matched_chunks: usize,
)
    ensures
        plan_cdc_delta_transfer_spec(total_chunks, matched_chunks).missing_chunks <= total_chunks,
        (plan_cdc_delta_transfer_spec(total_chunks, matched_chunks).missing_chunks as int)
            + (clamped_matched_chunks_spec(total_chunks, matched_chunks) as int)
            == (total_chunks as int),
        (matched_chunks >= total_chunks)
            ==> (plan_cdc_delta_transfer_spec(total_chunks, matched_chunks).missing_chunks == 0),
        (total_chunks == 0 || matched_chunks == 0)
            ==> !plan_cdc_delta_transfer_spec(total_chunks, matched_chunks).use_delta,
        (total_chunks > 0 && matched_chunks > 0)
            ==> (plan_cdc_delta_transfer_spec(total_chunks, matched_chunks).use_delta
                && plan_cdc_delta_transfer_spec(total_chunks, matched_chunks).missing_chunks
                    < total_chunks),
{
}

// ---------------------------------------------------------------------------
// 6. `.rmeta`-First Fleet Pipelining Readiness
// ---------------------------------------------------------------------------

/// Verified scheduling decision for `.rmeta`-first pipelined Rust compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmetaPipelineAction {
    /// `.rmeta` is emitted, BLAKE3-verified, and downstream crates are waiting: unblock now.
    UnblockDownstreamNow,
    /// `.rmeta` not yet emitted, or verified with no waiting downstream crates: wait/idle.
    WaitForMetadata,
    /// Emitted `.rmeta` failed BLAKE3 integrity verification: fail closed immediately.
    FailClosed,
}

/// Pure specification of `decide_rmeta_pipeline_action`.
pub open spec fn decide_rmeta_pipeline_action_spec(
    rmeta_emitted: bool,
    rmeta_blake3_ok: bool,
    downstream_waiting: bool,
) -> RmetaPipelineAction {
    if rmeta_emitted && !rmeta_blake3_ok {
        RmetaPipelineAction::FailClosed
    } else if rmeta_emitted && rmeta_blake3_ok && downstream_waiting {
        RmetaPipelineAction::UnblockDownstreamNow
    } else {
        RmetaPipelineAction::WaitForMetadata
    }
}

/// Formally verified `.rmeta`-first fleet pipelining readiness controller.
///
/// Proves:
/// - `FailClosed` iff `rmeta_emitted && !rmeta_blake3_ok`.
/// - `UnblockDownstreamNow` iff `rmeta_emitted && rmeta_blake3_ok && downstream_waiting`.
/// - `WaitForMetadata` iff `!rmeta_emitted || (rmeta_emitted && rmeta_blake3_ok && !downstream_waiting)`.
pub const fn decide_rmeta_pipeline_action(
    rmeta_emitted: bool,
    rmeta_blake3_ok: bool,
    downstream_waiting: bool,
) -> (action: RmetaPipelineAction)
    ensures
        action == decide_rmeta_pipeline_action_spec(
            rmeta_emitted,
            rmeta_blake3_ok,
            downstream_waiting,
        ),
        (action == RmetaPipelineAction::FailClosed) <==> (rmeta_emitted && !rmeta_blake3_ok),
        (action == RmetaPipelineAction::UnblockDownstreamNow)
            <==> (rmeta_emitted && rmeta_blake3_ok && downstream_waiting),
        (action == RmetaPipelineAction::WaitForMetadata)
            <==> (!rmeta_emitted || (rmeta_emitted && rmeta_blake3_ok && !downstream_waiting)),
{
    if rmeta_emitted && !rmeta_blake3_ok {
        RmetaPipelineAction::FailClosed
    } else if rmeta_emitted && rmeta_blake3_ok && downstream_waiting {
        RmetaPipelineAction::UnblockDownstreamNow
    } else {
        RmetaPipelineAction::WaitForMetadata
    }
}

/// Formal theorem: corrupted or unemitted `.rmeta` artifacts can NEVER unblock
/// downstream dependents, and any corrupted emitted `.rmeta` deterministically
/// triggers `FailClosed`.
pub proof fn theorem_rmeta_pipeline_exact_partition_and_fail_closed(
    rmeta_emitted: bool,
    rmeta_blake3_ok: bool,
    downstream_waiting: bool,
)
    ensures
        (rmeta_emitted && !rmeta_blake3_ok)
            <==> (decide_rmeta_pipeline_action_spec(
                rmeta_emitted,
                rmeta_blake3_ok,
                downstream_waiting,
            ) == RmetaPipelineAction::FailClosed),
        (decide_rmeta_pipeline_action_spec(
            rmeta_emitted,
            rmeta_blake3_ok,
            downstream_waiting,
        ) == RmetaPipelineAction::UnblockDownstreamNow)
            ==> (rmeta_emitted && rmeta_blake3_ok && downstream_waiting),
        (!rmeta_emitted || !rmeta_blake3_ok)
            ==> (decide_rmeta_pipeline_action_spec(
                rmeta_emitted,
                rmeta_blake3_ok,
                downstream_waiting,
            ) != RmetaPipelineAction::UnblockDownstreamNow),
{
}

} // verus!
