//! Deterministic derivation replay, early-cutoff short-circuiting, and bounded caching.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::DrvcsError;
use crate::ops::TransformDerivation;
use crate::tree::TreeSnapshot;

/// Hard upper bound on entries retained in a [`DerivationCache`].
pub const MAX_CACHE_ENTRIES: usize = 1024;

/// Auditable receipt emitted for each replayed [`TransformDerivation`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DerivationReceipt {
    pub derivation_blake3: String,
    pub parent_tree_blake3: String,
    pub output_tree_blake3: String,
    pub early_cutoff_hit: bool,
    pub cache_hit: bool,
    pub changed_paths: Vec<String>,
}

/// Content-addressed key for [`DerivationCache`].
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct CacheKey {
    pub parent_tree_blake3: String,
    pub op_digest: String,
    pub toolchain_digest: String,
}

/// Bounded deterministic cache mapping `(parent_tree_blake3, op_digest, toolchain_digest)`
/// to `(TreeSnapshot, DerivationReceipt)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DerivationCache {
    entries: BTreeMap<CacheKey, (TreeSnapshot, DerivationReceipt)>,
    max_entries: usize,
}

impl Default for DerivationCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DerivationCache {
    /// Create a cache bounded by [`MAX_CACHE_ENTRIES`].
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            max_entries: MAX_CACHE_ENTRIES,
        }
    }

    /// Create a cache bounded by `limit.min(MAX_CACHE_ENTRIES)`.
    pub fn with_max_entries(limit: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_entries: limit.min(MAX_CACHE_ENTRIES),
        }
    }

    /// Number of entries currently stored in the cache.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return `true` when the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Configured hard upper bound on retained entries.
    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Look up a cached replay outcome.
    pub fn get(&self, key: &CacheKey) -> Option<&(TreeSnapshot, DerivationReceipt)> {
        self.entries.get(key)
    }

    /// Insert a replay outcome, deterministically evicting the lexicographically
    /// smallest key if at capacity.
    pub fn insert(&mut self, key: CacheKey, value: (TreeSnapshot, DerivationReceipt)) {
        if self.max_entries == 0 {
            return;
        }
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_entries {
            let _evicted = self.entries.pop_first();
        }
        self.entries.insert(key, value);
        debug_assert!(self.entries.len() <= self.max_entries);
    }
}

/// Replay a single [`TransformDerivation`] purely against `base`.
///
/// Fails closed with [`DrvcsError::ParentTreeMismatch`] if `drv.parent_tree_blake3`
/// does not equal `base.tree_blake3()`.
pub fn replay_derivation(
    base: &TreeSnapshot,
    drv: &TransformDerivation,
) -> Result<(TreeSnapshot, DerivationReceipt), DrvcsError> {
    base.validate()?;
    drv.validate()?;

    let base_digest = base.tree_blake3();
    if drv.parent_tree_blake3 != base_digest {
        return Err(DrvcsError::ParentTreeMismatch {
            expected: drv.parent_tree_blake3.clone(),
            actual: base_digest,
        });
    }

    let output_tree = drv.op.apply(base)?;
    let output_tree_blake3 = output_tree.tree_blake3();
    let changed_paths = base.diff_paths(&output_tree);
    let early_cutoff_hit = output_tree_blake3 == base_digest;
    debug_assert_eq!(early_cutoff_hit, changed_paths.is_empty());

    let receipt = DerivationReceipt {
        derivation_blake3: drv.derivation_blake3()?,
        parent_tree_blake3: base_digest,
        output_tree_blake3,
        early_cutoff_hit,
        cache_hit: false,
        changed_paths,
    };
    Ok((output_tree, receipt))
}

/// Replay a sequential chain of [`TransformDerivation`]s with content-addressed caching
/// and early-cutoff short-circuiting.
///
/// Each derivation in `chain` must match the current tree's `tree_blake3` (callers may
/// construct chained derivations or rebase them explicitly with
/// [`TransformDerivation::retarget_parent`]).
pub fn replay_chain(
    base: &TreeSnapshot,
    chain: &[TransformDerivation],
    cache: &mut DerivationCache,
) -> Result<(TreeSnapshot, Vec<DerivationReceipt>), DrvcsError> {
    base.validate()?;
    let mut current_tree = base.clone();
    let mut current_digest = base.tree_blake3();
    let mut receipts = Vec::with_capacity(chain.len());

    for drv in chain {
        drv.validate()?;
        if drv.parent_tree_blake3 != current_digest {
            return Err(DrvcsError::ParentTreeMismatch {
                expected: drv.parent_tree_blake3.clone(),
                actual: current_digest,
            });
        }

        let cache_key = CacheKey {
            parent_tree_blake3: current_digest.clone(),
            op_digest: drv.op.op_digest()?,
            toolchain_digest: drv.toolchain_digest.clone(),
        };

        if let Some((cached_tree, cached_receipt)) = cache.get(&cache_key)
            && cached_entry_is_consistent(&current_digest, cached_tree, cached_receipt)
        {
            let mut receipt = cached_receipt.clone();
            receipt.derivation_blake3 = drv.derivation_blake3()?;
            receipt.cache_hit = true;
            if !receipt.early_cutoff_hit {
                current_tree = cached_tree.clone();
                current_digest = receipt.output_tree_blake3.clone();
            }
            receipts.push(receipt);
            continue;
        }

        let (output_tree, receipt) = replay_derivation(&current_tree, drv)?;
        cache.insert(cache_key, (output_tree.clone(), receipt.clone()));
        if !receipt.early_cutoff_hit {
            current_tree = output_tree;
            current_digest = receipt.output_tree_blake3.clone();
        }
        receipts.push(receipt);
    }

    Ok((current_tree, receipts))
}

fn cached_entry_is_consistent(
    current_digest: &str,
    cached_tree: &TreeSnapshot,
    cached_receipt: &DerivationReceipt,
) -> bool {
    cached_receipt.parent_tree_blake3 == current_digest
        && cached_tree.validate().is_ok()
        && cached_tree.tree_blake3() == cached_receipt.output_tree_blake3
        && cached_receipt.early_cutoff_hit == (cached_receipt.output_tree_blake3 == current_digest)
}
