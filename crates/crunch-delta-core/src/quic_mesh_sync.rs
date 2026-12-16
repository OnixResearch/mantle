//! Pure `#![no_std]` + `alloc` Ed25519 QUIC FastCDC + Bao delta sync planner
//! (`ALPN /onix/mantle-delta/1`, `--basis-from-store`, bounded concurrency
//! `1..=8`, single-flight coalescing) and persistent `eval-daemon`
//! `IncrementalEvalCache` / `CatalogLock` (`--prewarm`) contract.
//!
//! Performs zero filesystem, environment, clock, process, or network I/O.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use crate::early_cutoff::is_canonical_digest_hex;
use crate::fastcdc::ChunkDeltaPlan;
use crate::fastcdc::ChunkDeltaStep;
use crate::fastcdc::ChunkDigestEntry;
use crate::fastcdc::FastCdcConfig;
use crate::fastcdc::FastCdcConfigError;
use crate::fastcdc::plan_chunk_delta;
use crate::model::DeltaDigest;
use crate::negotiation::NegotiatedProtocol;
use crate::negotiation::NegotiationError;
use crate::negotiation::NegotiationOffer;
use crate::negotiation::negotiate_protocol;

/// Canonical ALPN token for Mantle Ed25519 QUIC FastCDC + Bao delta sync.
pub const MANTLE_DELTA_ALPN: &str = "/onix/mantle-delta/1";

/// Minimum permitted QUIC stream concurrency (`--concurrency 1..=8`).
pub const MIN_QUIC_SYNC_CONCURRENCY: u8 = 1;

/// Maximum permitted QUIC stream concurrency (`--concurrency 1..=8`).
pub const MAX_QUIC_SYNC_CONCURRENCY: u8 = 8;

/// Default QUIC stream concurrency for fleet delta synchronization.
pub const DEFAULT_QUIC_SYNC_CONCURRENCY: u8 = 4;

/// Canonical Bao Merkle chunk-group size in bytes (16 KiB, `BlockSize::from_chunk_log(4)`).
pub const BAO_VERIFICATION_GROUP_BYTES: u64 = 16_384;

/// Maximum number of local store basis candidates inspected by `--basis-from-store`.
pub const MAX_STORE_BASIS_CANDIDATES: usize = 256;

/// Maximum number of concurrent waiter requests coalesced in one planning pass.
pub const MAX_CONCURRENT_WAITERS: usize = 4_096;

/// Maximum byte length of peer identifiers, expression keys, and import paths.
pub const MAX_MESH_IDENTIFIER_BYTES: usize = 512;

/// Schema identifier for persistent `eval-daemon` incremental evaluation caches.
pub const EVAL_DAEMON_CACHE_SCHEMA: &str = "mantle.eval-daemon.incremental-cache.v1";

/// Schema identifier for persistent `eval-daemon` `CatalogLock` snapshots.
pub const CATALOG_LOCK_SCHEMA: &str = "mantle.eval-daemon.catalog-lock.v1";

/// Maximum entries permitted in a single `CatalogLock`.
pub const MAX_CATALOG_LOCK_ENTRIES: usize = 8_192;

/// Maximum entries permitted in an `IncrementalEvalCache`.
pub const MAX_EVAL_CACHE_ENTRIES: usize = 16_384;

/// Maximum transitive imports tracked on one `EvalCacheEntry`.
pub const MAX_TRANSITIVE_IMPORTS: usize = 512;

const _: () = assert!(MIN_QUIC_SYNC_CONCURRENCY == 1);
const _: () = assert!(MAX_QUIC_SYNC_CONCURRENCY == 8);
const _: () = assert!(DEFAULT_QUIC_SYNC_CONCURRENCY >= MIN_QUIC_SYNC_CONCURRENCY);
const _: () = assert!(DEFAULT_QUIC_SYNC_CONCURRENCY <= MAX_QUIC_SYNC_CONCURRENCY);

/// Fail-closed error type for QUIC FastCDC/Bao mesh sync planning and
/// `eval-daemon` incremental cache / `CatalogLock` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuicMeshSyncError {
    InvalidAlpn {
        expected: &'static str,
        actual: String,
    },
    ConcurrencyOutOfRange {
        requested: u8,
        min: u8,
        max: u8,
    },
    Ed25519AuthRequired,
    BaoVerificationRequired,
    InvalidIdentifier {
        field: &'static str,
    },
    InvalidDigestHex {
        field: &'static str,
        value: String,
    },
    FastCdcConfig(FastCdcConfigError),
    Negotiation(NegotiationError),
    TooManyBasisCandidates {
        count: usize,
        max: usize,
    },
    TooManyConcurrentWaiters {
        count: usize,
        max: usize,
    },
    InvalidSchema {
        expected: &'static str,
        actual: String,
    },
    TooManyCatalogLockEntries {
        count: usize,
        max: usize,
    },
    TooManyEvalCacheEntries {
        count: usize,
        max: usize,
    },
    TooManyTransitiveImports {
        count: usize,
        max: usize,
    },
    CatalogLockMismatch {
        expected: String,
        actual: String,
    },
    EvalCacheEquivocation {
        expression_key: String,
        existing_drv_id: String,
        conflicting_drv_id: String,
    },
}

impl fmt::Display for QuicMeshSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAlpn { expected, actual } => {
                write!(f, "invalid QUIC ALPN '{actual}'; expected '{expected}'")
            }
            Self::ConcurrencyOutOfRange { requested, min, max } => {
                write!(f, "QUIC sync concurrency {requested} not in bounded range {min}..={max}")
            }
            Self::Ed25519AuthRequired => {
                write!(f, "Ed25519 peer authentication is mandatory for /onix/mantle-delta/1")
            }
            Self::BaoVerificationRequired => {
                write!(f, "incremental Bao Merkle verification is mandatory for /onix/mantle-delta/1")
            }
            Self::InvalidIdentifier { field } => {
                write!(f, "invalid or unbounded identifier for '{field}'")
            }
            Self::InvalidDigestHex { field, value } => {
                write!(f, "invalid canonical lowercase 64-hex digest for '{field}': '{value}'")
            }
            Self::FastCdcConfig(error) => write!(f, "FastCDC config error: {error}"),
            Self::Negotiation(error) => write!(f, "delta protocol negotiation failed: {error}"),
            Self::TooManyBasisCandidates { count, max } => {
                write!(f, "store basis candidate count {count} exceeds bound {max}")
            }
            Self::TooManyConcurrentWaiters { count, max } => {
                write!(f, "concurrent waiter count {count} exceeds bound {max}")
            }
            Self::InvalidSchema { expected, actual } => {
                write!(f, "unsupported schema '{actual}'; expected '{expected}'")
            }
            Self::TooManyCatalogLockEntries { count, max } => {
                write!(f, "CatalogLock entry count {count} exceeds bound {max}")
            }
            Self::TooManyEvalCacheEntries { count, max } => {
                write!(f, "IncrementalEvalCache entry count {count} exceeds bound {max}")
            }
            Self::TooManyTransitiveImports { count, max } => {
                write!(f, "transitive import count {count} exceeds bound {max}")
            }
            Self::CatalogLockMismatch { expected, actual } => {
                write!(f, "CatalogLock digest mismatch: expected '{expected}', got '{actual}'")
            }
            Self::EvalCacheEquivocation {
                expression_key,
                existing_drv_id,
                conflicting_drv_id,
            } => write!(
                f,
                "eval-daemon cache equivocation for '{expression_key}': '{existing_drv_id}' vs '{conflicting_drv_id}'"
            ),
        }
    }
}

impl Error for QuicMeshSyncError {}

impl From<FastCdcConfigError> for QuicMeshSyncError {
    fn from(error: FastCdcConfigError) -> Self {
        Self::FastCdcConfig(error)
    }
}

impl From<NegotiationError> for QuicMeshSyncError {
    fn from(error: NegotiationError) -> Self {
        Self::Negotiation(error)
    }
}

/// Configuration for `mantle store delta sync --basis-from-store` over Ed25519 QUIC.
// r[impl mantle.hyper.fastcdc_quic_sync]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuicMeshSyncConfig {
    pub alpn: String,
    pub basis_from_store: bool,
    pub concurrency: u8,
    pub single_flight_coalescing: bool,
    pub require_ed25519_peer_auth: bool,
    pub require_bao_verification: bool,
    pub fastcdc_config: FastCdcConfig,
    pub protocol_offer: NegotiationOffer,
}

impl Default for QuicMeshSyncConfig {
    fn default() -> Self {
        Self {
            alpn: MANTLE_DELTA_ALPN.to_string(),
            basis_from_store: true,
            concurrency: DEFAULT_QUIC_SYNC_CONCURRENCY,
            single_flight_coalescing: true,
            require_ed25519_peer_auth: true,
            require_bao_verification: true,
            fastcdc_config: FastCdcConfig::PROTOCOL_V1_256K,
            protocol_offer: NegotiationOffer::protocol_v1(),
        }
    }
}

impl QuicMeshSyncConfig {
    /// Validate all QUIC mesh sync invariants fail-closed.
    pub fn validate(&self) -> Result<(), QuicMeshSyncError> {
        if self.alpn != MANTLE_DELTA_ALPN {
            return Err(QuicMeshSyncError::InvalidAlpn {
                expected: MANTLE_DELTA_ALPN,
                actual: self.alpn.clone(),
            });
        }
        if self.concurrency < MIN_QUIC_SYNC_CONCURRENCY || self.concurrency > MAX_QUIC_SYNC_CONCURRENCY {
            return Err(QuicMeshSyncError::ConcurrencyOutOfRange {
                requested: self.concurrency,
                min: MIN_QUIC_SYNC_CONCURRENCY,
                max: MAX_QUIC_SYNC_CONCURRENCY,
            });
        }
        if !self.require_ed25519_peer_auth {
            return Err(QuicMeshSyncError::Ed25519AuthRequired);
        }
        if !self.require_bao_verification {
            return Err(QuicMeshSyncError::BaoVerificationRequired);
        }
        self.fastcdc_config.validate()?;
        Ok(())
    }
}

/// Verified Ed25519 QUIC peer identity advertising `/onix/mantle-delta/1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuicPeerIdentity {
    pub peer_id: String,
    pub ed25519_public_key_hex: String,
    pub alpn: String,
}

impl QuicPeerIdentity {
    /// Fail-closed validation of peer identity, ALPN token, and Ed25519 public key hex.
    pub fn validate(&self) -> Result<(), QuicMeshSyncError> {
        validate_identifier(&self.peer_id, "peer.peer_id")?;
        require_canonical_hex(&self.ed25519_public_key_hex, "peer.ed25519_public_key_hex")?;
        if self.alpn != MANTLE_DELTA_ALPN {
            return Err(QuicMeshSyncError::InvalidAlpn {
                expected: MANTLE_DELTA_ALPN,
                actual: self.alpn.clone(),
            });
        }
        Ok(())
    }
}

/// Candidate local store tree inspected during `--basis-from-store` automatic
/// parent/ancestor basis discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreBasisCandidate {
    pub tree_id: String,
    pub parent_tree_id: Option<String>,
    pub known_chunk_digests: BTreeSet<DeltaDigest>,
    pub total_bytes: u64,
}

impl StoreBasisCandidate {
    /// Fail-closed validation of basis digests.
    pub fn validate(&self) -> Result<(), QuicMeshSyncError> {
        require_canonical_hex(&self.tree_id, "basis.tree_id")?;
        if let Some(parent) = &self.parent_tree_id {
            require_canonical_hex(parent, "basis.parent_tree_id")?;
        }
        Ok(())
    }
}

/// Target commit tree chunk manifest to synchronize from a remote peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetTreeChunkSpec {
    pub tree_id: String,
    pub parent_tree_id: Option<String>,
    pub bao_root_hex: String,
    pub chunks: Vec<ChunkDigestEntry>,
}

impl TargetTreeChunkSpec {
    /// Fail-closed validation of target tree and Bao Merkle root digests.
    pub fn validate(&self) -> Result<(), QuicMeshSyncError> {
        require_canonical_hex(&self.tree_id, "target.tree_id")?;
        if let Some(parent) = &self.parent_tree_id {
            require_canonical_hex(parent, "target.parent_tree_id")?;
        }
        require_canonical_hex(&self.bao_root_hex, "target.bao_root_hex")?;
        Ok(())
    }
}

/// Deterministic Ed25519 QUIC FastCDC + Bao delta synchronization plan.
// r[impl mantle.hyper.fastcdc_quic_sync]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuicFastCdcSyncPlan {
    pub alpn: String,
    pub peer_id: String,
    pub peer_public_key_hex: String,
    pub target_tree_id: String,
    pub bao_root_hex: String,
    pub negotiated_protocol: NegotiatedProtocol,
    pub basis_from_store_used: bool,
    pub selected_basis_tree_id: Option<String>,
    pub concurrency: u8,
    pub single_flight_coalescing: bool,
    pub bao_verification_required: bool,
    pub bao_chunk_group_bytes: u64,
    pub chunk_delta_plan: ChunkDeltaPlan,
    pub coalesced_unique_transfers: usize,
    pub coalesced_duplicate_waiters: usize,
    pub scheduled_stream_batches: Vec<Vec<DeltaDigest>>,
}

/// Plan a deterministic Ed25519 QUIC FastCDC + Bao delta sync over
/// `ALPN /onix/mantle-delta/1` with `--basis-from-store` automatic parent
/// discovery, bounded concurrency (`1..=8`), and single-flight coalescing.
// r[impl mantle.hyper.fastcdc_quic_sync]
pub fn plan_quic_fastcdc_sync(
    config: &QuicMeshSyncConfig,
    peer: &QuicPeerIdentity,
    peer_offer: NegotiationOffer,
    target: &TargetTreeChunkSpec,
    store_bases: &[StoreBasisCandidate],
    extra_concurrent_waiters: &[DeltaDigest],
) -> Result<QuicFastCdcSyncPlan, QuicMeshSyncError> {
    config.validate()?;
    peer.validate()?;
    target.validate()?;

    if store_bases.len() > MAX_STORE_BASIS_CANDIDATES {
        return Err(QuicMeshSyncError::TooManyBasisCandidates {
            count: store_bases.len(),
            max: MAX_STORE_BASIS_CANDIDATES,
        });
    }
    if extra_concurrent_waiters.len() > MAX_CONCURRENT_WAITERS {
        return Err(QuicMeshSyncError::TooManyConcurrentWaiters {
            count: extra_concurrent_waiters.len(),
            max: MAX_CONCURRENT_WAITERS,
        });
    }
    for basis in store_bases {
        basis.validate()?;
    }

    let negotiated_protocol = negotiate_protocol(config.protocol_offer.clone(), peer_offer)?;

    let (selected_basis_tree_id, basis_digests) = if config.basis_from_store {
        select_best_store_basis(target, store_bases)
    } else {
        (None, Vec::new())
    };

    let chunk_delta_plan = plan_chunk_delta(&basis_digests, &target.chunks);

    let mut unique_transfers = Vec::<DeltaDigest>::new();
    let mut in_flight_set = BTreeSet::<DeltaDigest>::new();
    let mut coalesced_duplicate_waiters = 0_usize;

    for step in &chunk_delta_plan.steps {
        if let ChunkDeltaStep::Transfer { digest, .. } = step {
            let wrapped = DeltaDigest(*digest);
            if config.single_flight_coalescing {
                if in_flight_set.insert(wrapped) {
                    unique_transfers.push(wrapped);
                } else {
                    coalesced_duplicate_waiters = coalesced_duplicate_waiters.saturating_add(1);
                }
            } else {
                in_flight_set.insert(wrapped);
                unique_transfers.push(wrapped);
            }
        }
    }

    for &waiter_digest in extra_concurrent_waiters {
        if config.single_flight_coalescing && in_flight_set.contains(&waiter_digest) {
            coalesced_duplicate_waiters = coalesced_duplicate_waiters.saturating_add(1);
        } else if in_flight_set.insert(waiter_digest) {
            unique_transfers.push(waiter_digest);
        } else {
            // Single-flight disabled: still schedule duplicate request explicitly.
            unique_transfers.push(waiter_digest);
        }
    }

    let width = usize::from(config.concurrency);
    debug_assert!((1..=usize::from(MAX_QUIC_SYNC_CONCURRENCY)).contains(&width));
    let mut scheduled_stream_batches = Vec::new();
    let mut cursor = 0_usize;
    while cursor < unique_transfers.len() {
        let end = cursor.saturating_add(width).min(unique_transfers.len());
        scheduled_stream_batches.push(unique_transfers[cursor..end].to_vec());
        cursor = end;
    }

    let coalesced_unique_transfers = unique_transfers.len();
    debug_assert!(scheduled_stream_batches.iter().all(|batch| !batch.is_empty() && batch.len() <= width));

    Ok(QuicFastCdcSyncPlan {
        alpn: config.alpn.clone(),
        peer_id: peer.peer_id.clone(),
        peer_public_key_hex: peer.ed25519_public_key_hex.clone(),
        target_tree_id: target.tree_id.clone(),
        bao_root_hex: target.bao_root_hex.clone(),
        negotiated_protocol,
        basis_from_store_used: config.basis_from_store && selected_basis_tree_id.is_some(),
        selected_basis_tree_id,
        concurrency: config.concurrency,
        single_flight_coalescing: config.single_flight_coalescing,
        bao_verification_required: config.require_bao_verification,
        bao_chunk_group_bytes: BAO_VERIFICATION_GROUP_BYTES,
        chunk_delta_plan,
        coalesced_unique_transfers,
        coalesced_duplicate_waiters,
        scheduled_stream_batches,
    })
}

fn select_best_store_basis(
    target: &TargetTreeChunkSpec,
    store_bases: &[StoreBasisCandidate],
) -> (Option<String>, Vec<[u8; 32]>) {
    if store_bases.is_empty() {
        return (None, Vec::new());
    }

    // 1. Prefer exact parent_tree_id match if available in local store.
    if let Some(parent_id) = &target.parent_tree_id
        && let Some(parent_basis) = store_bases.iter().find(|candidate| candidate.tree_id == *parent_id)
    {
        let digests = parent_basis
            .known_chunk_digests
            .iter()
            .map(|digest| digest.0)
            .collect();
        return (Some(parent_basis.tree_id.clone()), digests);
    }

    // 2. Otherwise choose the basis maximizing byte overlap with target chunks
    //    (tie-breaking deterministically by lexicographically smallest tree_id).
    let mut best: Option<(u64, &StoreBasisCandidate)> = None;
    for candidate in store_bases {
        let mut overlap_bytes = 0_u64;
        for chunk in &target.chunks {
            if candidate.known_chunk_digests.contains(&DeltaDigest(chunk.digest)) {
                let len_u64 = u64::try_from(chunk.span.len).unwrap_or(u64::MAX);
                overlap_bytes = overlap_bytes.saturating_add(len_u64);
            }
        }
        match best {
            None => best = Some((overlap_bytes, candidate)),
            Some((best_overlap, best_candidate)) => {
                if overlap_bytes > best_overlap
                    || (overlap_bytes == best_overlap && candidate.tree_id < best_candidate.tree_id)
                {
                    best = Some((overlap_bytes, candidate));
                }
            }
        }
    }

    match best {
        Some((_, chosen)) => {
            let digests = chosen.known_chunk_digests.iter().map(|digest| digest.0).collect();
            (Some(chosen.tree_id.clone()), digests)
        }
        None => (None, Vec::new()),
    }
}

/// Content-addressed Nickel catalog lock snapshot consumed by `eval-daemon --prewarm`.
// r[impl mantle.hyper.eval_daemon]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogLock {
    pub schema: String,
    pub lock_digest_hex: String,
    pub entries: BTreeMap<String, String>,
}

impl CatalogLock {
    /// Construct and validate a canonical `CatalogLock`.
    pub fn new(
        lock_digest_hex: impl Into<String>,
        entries: BTreeMap<String, String>,
    ) -> Result<Self, QuicMeshSyncError> {
        let lock = Self {
            schema: CATALOG_LOCK_SCHEMA.to_string(),
            lock_digest_hex: lock_digest_hex.into(),
            entries,
        };
        lock.validate()?;
        Ok(lock)
    }

    /// Validate schema, canonical lock digest, entry bounds, and import BLAKE3 hex digests.
    pub fn validate(&self) -> Result<(), QuicMeshSyncError> {
        if self.schema != CATALOG_LOCK_SCHEMA {
            return Err(QuicMeshSyncError::InvalidSchema {
                expected: CATALOG_LOCK_SCHEMA,
                actual: self.schema.clone(),
            });
        }
        require_canonical_hex(&self.lock_digest_hex, "catalog_lock.lock_digest_hex")?;
        if self.entries.len() > MAX_CATALOG_LOCK_ENTRIES {
            return Err(QuicMeshSyncError::TooManyCatalogLockEntries {
                count: self.entries.len(),
                max: MAX_CATALOG_LOCK_ENTRIES,
            });
        }
        for (import_path, digest_hex) in &self.entries {
            validate_identifier(import_path, "catalog_lock.import_path")?;
            require_canonical_hex(digest_hex, "catalog_lock.entry_digest_hex")?;
        }
        Ok(())
    }

    /// Return the deterministically sorted list of catalog import paths for `--prewarm`.
    #[must_use]
    pub fn prewarm_keys(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }
}

/// Single memoized Nickel evaluation entry keyed on `(expression_key, catalog_lock, transitive_imports)`.
// r[impl mantle.hyper.eval_daemon]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalCacheEntry {
    pub expression_key: String,
    pub catalog_lock_digest_hex: String,
    pub transitive_import_digests: BTreeMap<String, String>,
    pub drv_id: String,
    pub prewarmed: bool,
}

impl EvalCacheEntry {
    /// Fail-closed validation of all fields and BLAKE3 digests.
    pub fn validate(&self) -> Result<(), QuicMeshSyncError> {
        validate_identifier(&self.expression_key, "eval_cache.expression_key")?;
        require_canonical_hex(&self.catalog_lock_digest_hex, "eval_cache.catalog_lock_digest_hex")?;
        require_canonical_hex(&self.drv_id, "eval_cache.drv_id")?;
        if self.transitive_import_digests.len() > MAX_TRANSITIVE_IMPORTS {
            return Err(QuicMeshSyncError::TooManyTransitiveImports {
                count: self.transitive_import_digests.len(),
                max: MAX_TRANSITIVE_IMPORTS,
            });
        }
        for (import_path, digest_hex) in &self.transitive_import_digests {
            validate_identifier(import_path, "eval_cache.transitive_import_path")?;
            require_canonical_hex(digest_hex, "eval_cache.transitive_import_digest")?;
        }
        Ok(())
    }
}

/// Reason why an `IncrementalEvalCache` lookup missed and must re-evaluate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalCacheMissReason {
    UnknownExpression,
    CatalogLockChanged {
        cached_lock_digest_hex: String,
        active_lock_digest_hex: String,
    },
    TransitiveImportChanged {
        changed_imports: Vec<String>,
    },
}

/// Deterministic lookup decision from [`IncrementalEvalCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalLookupDecision {
    CacheHit {
        drv_id: String,
        catalog_lock_digest_hex: String,
        prewarmed: bool,
    },
    CacheMiss {
        reason: EvalCacheMissReason,
    },
}

impl EvalLookupDecision {
    /// Returns `true` iff the lookup succeeded with a verified cache hit.
    #[must_use]
    pub const fn is_hit(&self) -> bool {
        matches!(self, Self::CacheHit { .. })
    }
}

/// Persistent `eval-daemon` incremental Nickel evaluation cache with `CatalogLock`
/// `--prewarm` support and BLAKE3 transitive import memoization.
// r[impl mantle.hyper.eval_daemon]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncrementalEvalCache {
    schema: String,
    active_catalog_lock_digest_hex: Option<String>,
    entries: BTreeMap<String, EvalCacheEntry>,
    prewarm_count: usize,
}

impl Default for IncrementalEvalCache {
    fn default() -> Self {
        Self::new()
    }
}

impl IncrementalEvalCache {
    /// Create an empty incremental evaluation cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            schema: EVAL_DAEMON_CACHE_SCHEMA.to_string(),
            active_catalog_lock_digest_hex: None,
            entries: BTreeMap::new(),
            prewarm_count: 0,
        }
    }

    /// Return the schema identifier of this incremental cache.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Number of cached expressions currently stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no cached expressions are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of entries admitted via `--prewarm`.
    #[must_use]
    pub const fn prewarm_count(&self) -> usize {
        self.prewarm_count
    }

    /// Currently active `CatalogLock` digest, if prewarmed.
    #[must_use]
    pub fn active_catalog_lock_digest_hex(&self) -> Option<&str> {
        self.active_catalog_lock_digest_hex.as_deref()
    }

    /// Prewarm the persistent `eval-daemon` cache against `lock` (`--prewarm`).
    ///
    /// Fails closed if `lock` is invalid, if any prewarmed entry references a
    /// different `CatalogLock` digest, or if any entry exceeds capacity bounds.
    pub fn prewarm(
        &mut self,
        lock: &CatalogLock,
        entries: &[EvalCacheEntry],
    ) -> Result<usize, QuicMeshSyncError> {
        lock.validate()?;
        let mut admitted = 0_usize;
        for entry in entries {
            entry.validate()?;
            if entry.catalog_lock_digest_hex != lock.lock_digest_hex {
                return Err(QuicMeshSyncError::CatalogLockMismatch {
                    expected: lock.lock_digest_hex.clone(),
                    actual: entry.catalog_lock_digest_hex.clone(),
                });
            }
            let mut marked = entry.clone();
            marked.prewarmed = true;
            self.insert(marked)?;
            admitted = admitted.saturating_add(1);
        }
        self.active_catalog_lock_digest_hex = Some(lock.lock_digest_hex.clone());
        self.prewarm_count = self.prewarm_count.saturating_add(admitted);
        Ok(admitted)
    }

    /// Insert or update a validated [`EvalCacheEntry`], failing closed on
    /// equivocation (identical expression + lock + transitive imports mapping
    /// to a different `drv_id`).
    pub fn insert(&mut self, entry: EvalCacheEntry) -> Result<(), QuicMeshSyncError> {
        entry.validate()?;
        if let Some(existing) = self.entries.get(&entry.expression_key) {
            if existing.catalog_lock_digest_hex == entry.catalog_lock_digest_hex
                && existing.transitive_import_digests == entry.transitive_import_digests
                && existing.drv_id != entry.drv_id
            {
                return Err(QuicMeshSyncError::EvalCacheEquivocation {
                    expression_key: entry.expression_key,
                    existing_drv_id: existing.drv_id.clone(),
                    conflicting_drv_id: entry.drv_id,
                });
            }
        } else if self.entries.len() >= MAX_EVAL_CACHE_ENTRIES {
            return Err(QuicMeshSyncError::TooManyEvalCacheEntries {
                count: self.entries.len().saturating_add(1),
                max: MAX_EVAL_CACHE_ENTRIES,
            });
        }
        self.entries.insert(entry.expression_key.clone(), entry);
        Ok(())
    }

    /// Look up `expression_key` under `active_lock` and `observed_imports`.
    ///
    /// Returns [`EvalLookupDecision::CacheHit`] only when BOTH the `CatalogLock`
    /// digest and every transitive import BLAKE3 digest match verbatim; any
    /// drift fails closed to [`EvalLookupDecision::CacheMiss`].
    pub fn lookup(
        &self,
        expression_key: &str,
        active_lock: &CatalogLock,
        observed_imports: &BTreeMap<String, String>,
    ) -> Result<EvalLookupDecision, QuicMeshSyncError> {
        validate_identifier(expression_key, "expression_key")?;
        active_lock.validate()?;
        if observed_imports.len() > MAX_TRANSITIVE_IMPORTS {
            return Err(QuicMeshSyncError::TooManyTransitiveImports {
                count: observed_imports.len(),
                max: MAX_TRANSITIVE_IMPORTS,
            });
        }
        for (import_path, digest_hex) in observed_imports {
            validate_identifier(import_path, "observed_imports.path")?;
            require_canonical_hex(digest_hex, "observed_imports.digest_hex")?;
        }

        let Some(cached) = self.entries.get(expression_key) else {
            return Ok(EvalLookupDecision::CacheMiss {
                reason: EvalCacheMissReason::UnknownExpression,
            });
        };

        if cached.catalog_lock_digest_hex != active_lock.lock_digest_hex {
            return Ok(EvalLookupDecision::CacheMiss {
                reason: EvalCacheMissReason::CatalogLockChanged {
                    cached_lock_digest_hex: cached.catalog_lock_digest_hex.clone(),
                    active_lock_digest_hex: active_lock.lock_digest_hex.clone(),
                },
            });
        }

        let mut changed_imports = BTreeSet::<String>::new();
        for (path, cached_digest) in &cached.transitive_import_digests {
            if observed_imports.get(path) != Some(cached_digest) {
                changed_imports.insert(path.clone());
            }
        }
        for path in observed_imports.keys() {
            if !cached.transitive_import_digests.contains_key(path) {
                changed_imports.insert(path.clone());
            }
        }

        if !changed_imports.is_empty() {
            return Ok(EvalLookupDecision::CacheMiss {
                reason: EvalCacheMissReason::TransitiveImportChanged {
                    changed_imports: changed_imports.into_iter().collect(),
                },
            });
        }

        Ok(EvalLookupDecision::CacheHit {
            drv_id: cached.drv_id.clone(),
            catalog_lock_digest_hex: cached.catalog_lock_digest_hex.clone(),
            prewarmed: cached.prewarmed,
        })
    }
}

fn validate_identifier(value: &str, field: &'static str) -> Result<(), QuicMeshSyncError> {
    if value.is_empty()
        || value.len() > MAX_MESH_IDENTIFIER_BYTES
        || value.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(QuicMeshSyncError::InvalidIdentifier { field });
    }
    Ok(())
}

fn require_canonical_hex(value: &str, field: &'static str) -> Result<(), QuicMeshSyncError> {
    if !is_canonical_digest_hex(value) {
        return Err(QuicMeshSyncError::InvalidDigestHex {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::fastcdc::ChunkSpan;

    fn hex64(ch: char) -> String {
        core::iter::repeat_n(ch, 64).collect()
    }

    fn peer_aspen1() -> QuicPeerIdentity {
        QuicPeerIdentity {
            peer_id: "aspen1".to_string(),
            ed25519_public_key_hex: hex64('a'),
            alpn: MANTLE_DELTA_ALPN.to_string(),
        }
    }

    #[test]
    fn quic_fastcdc_sync_selects_parent_basis_coalesces_single_flight_and_bounds_concurrency() {
        let config = QuicMeshSyncConfig {
            concurrency: 2,
            ..QuicMeshSyncConfig::default()
        };
        let parent_id = hex64('1');
        let target_id = hex64('2');
        let shared_chunk = [0x10_u8; 32];
        let missing_a = [0x20_u8; 32];
        let missing_b = [0x30_u8; 32];
        let missing_c = [0x40_u8; 32];

        let target = TargetTreeChunkSpec {
            tree_id: target_id.clone(),
            parent_tree_id: Some(parent_id.clone()),
            bao_root_hex: hex64('b'),
            chunks: vec![
                ChunkDigestEntry { digest: shared_chunk, span: ChunkSpan { offset: 0, len: 16_384 } },
                ChunkDigestEntry { digest: missing_a, span: ChunkSpan { offset: 16_384, len: 16_384 } },
                ChunkDigestEntry { digest: missing_b, span: ChunkSpan { offset: 32_768, len: 16_384 } },
                ChunkDigestEntry { digest: missing_c, span: ChunkSpan { offset: 49_152, len: 16_384 } },
            ],
        };

        let mut parent_chunks = BTreeSet::new();
        parent_chunks.insert(DeltaDigest(shared_chunk));
        let bases = vec![StoreBasisCandidate {
            tree_id: parent_id.clone(),
            parent_tree_id: None,
            known_chunk_digests: parent_chunks,
            total_bytes: 16_384,
        }];

        // Two concurrent waiters request already-in-flight chunks missing_a and missing_b.
        let extra_waiters = vec![DeltaDigest(missing_a), DeltaDigest(missing_b)];

        let plan = plan_quic_fastcdc_sync(
            &config,
            &peer_aspen1(),
            NegotiationOffer::protocol_v1(),
            &target,
            &bases,
            &extra_waiters,
        )
        .expect("quic fastcdc plan");

        assert_eq!(plan.alpn, MANTLE_DELTA_ALPN);
        assert!(plan.basis_from_store_used);
        assert_eq!(plan.selected_basis_tree_id.as_deref(), Some(parent_id.as_str()));
        assert_eq!(plan.chunk_delta_plan.stats.reused_chunks, 1);
        assert_eq!(plan.chunk_delta_plan.stats.transferred_chunks, 3);
        assert_eq!(plan.coalesced_unique_transfers, 3);
        assert_eq!(plan.coalesced_duplicate_waiters, 2);
        // Concurrency 2 => 3 unique chunks scheduled in 2 batches: [2, 1].
        assert_eq!(plan.scheduled_stream_batches.len(), 2);
        assert_eq!(plan.scheduled_stream_batches[0].len(), 2);
        assert_eq!(plan.scheduled_stream_batches[1].len(), 1);
    }

    #[test]
    fn quic_fastcdc_sync_rejects_bad_alpn_and_out_of_range_concurrency() {
        let bad_alpn = QuicMeshSyncConfig {
            alpn: "/onix/wrong-alpn/1".to_string(),
            ..QuicMeshSyncConfig::default()
        };
        let target = TargetTreeChunkSpec {
            tree_id: hex64('2'),
            parent_tree_id: None,
            bao_root_hex: hex64('b'),
            chunks: vec![],
        };
        assert!(matches!(
            plan_quic_fastcdc_sync(&bad_alpn, &peer_aspen1(), NegotiationOffer::protocol_v1(), &target, &[], &[]),
            Err(QuicMeshSyncError::InvalidAlpn { .. })
        ));

        for invalid_concurrency in [0u8, 9u8] {
            let bad_conc = QuicMeshSyncConfig {
                concurrency: invalid_concurrency,
                ..QuicMeshSyncConfig::default()
            };
            assert!(matches!(
                plan_quic_fastcdc_sync(&bad_conc, &peer_aspen1(), NegotiationOffer::protocol_v1(), &target, &[], &[]),
                Err(QuicMeshSyncError::ConcurrencyOutOfRange { .. })
            ));
        }
    }

    #[test]
    fn eval_daemon_incremental_cache_prewarms_and_invalidates_on_import_or_lock_drift() {
        let mut lock_entries = BTreeMap::new();
        lock_entries.insert("mantle/pkgs/rustc.ncl".to_string(), hex64('3'));
        let lock_v1 = CatalogLock::new(hex64('c'), lock_entries.clone()).expect("lock v1");
        assert_eq!(lock_v1.prewarm_keys(), vec!["mantle/pkgs/rustc.ncl"]);

        let mut imports_v1 = BTreeMap::new();
        imports_v1.insert("mantle/pkgs/rustc.ncl".to_string(), hex64('3'));
        let entry = EvalCacheEntry {
            expression_key: "packages.x86_64-linux.mantle-vcs".to_string(),
            catalog_lock_digest_hex: lock_v1.lock_digest_hex.clone(),
            transitive_import_digests: imports_v1.clone(),
            drv_id: hex64('d'),
            prewarmed: false,
        };

        let mut cache = IncrementalEvalCache::new();
        let prewarmed = cache.prewarm(&lock_v1, &[entry]).expect("prewarm");
        assert_eq!(prewarmed, 1);
        assert_eq!(cache.prewarm_count(), 1);

        // Exact lock + transitive import digest -> CacheHit (prewarmed = true).
        let hit = cache
            .lookup("packages.x86_64-linux.mantle-vcs", &lock_v1, &imports_v1)
            .expect("lookup hit");
        assert_eq!(hit, EvalLookupDecision::CacheHit {
            drv_id: hex64('d'),
            catalog_lock_digest_hex: lock_v1.lock_digest_hex.clone(),
            prewarmed: true,
        });

        // Transitive import BLAKE3 changes -> fail-closed CacheMiss.
        let mut imports_v2 = imports_v1.clone();
        imports_v2.insert("mantle/pkgs/rustc.ncl".to_string(), hex64('4'));
        let miss_import = cache
            .lookup("packages.x86_64-linux.mantle-vcs", &lock_v1, &imports_v2)
            .expect("lookup import miss");
        assert_eq!(miss_import, EvalLookupDecision::CacheMiss {
            reason: EvalCacheMissReason::TransitiveImportChanged {
                changed_imports: vec!["mantle/pkgs/rustc.ncl".to_string()],
            },
        });

        // CatalogLock digest changes -> fail-closed CacheMiss.
        let lock_v2 = CatalogLock::new(hex64('e'), lock_entries).expect("lock v2");
        let miss_lock = cache
            .lookup("packages.x86_64-linux.mantle-vcs", &lock_v2, &imports_v1)
            .expect("lookup lock miss");
        assert!(matches!(
            miss_lock,
            EvalLookupDecision::CacheMiss {
                reason: EvalCacheMissReason::CatalogLockChanged { .. }
            }
        ));

        // Equivocation (same inputs -> different drv_id) fails closed!
        let equivocating = EvalCacheEntry {
            expression_key: "packages.x86_64-linux.mantle-vcs".to_string(),
            catalog_lock_digest_hex: lock_v1.lock_digest_hex,
            transitive_import_digests: imports_v1,
            drv_id: hex64('f'),
            prewarmed: false,
        };
        assert!(matches!(
            cache.insert(equivocating),
            Err(QuicMeshSyncError::EvalCacheEquivocation { .. })
        ));
    }
}
