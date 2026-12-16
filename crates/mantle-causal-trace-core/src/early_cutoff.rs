//! Causal-trace `drv_id -> tree_id` indexing and content-addressed early-cutoff lookup.
//!
//! Connects validated [`crate::Trace`] dependency edges with verified canonical
//! BLAKE3 output trees so rebased commit derivations that converge to an
//! already-verified `tree_id` short-circuit downstream dependent derivations
//! instead of triggering full replay.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::ActionKind;
use crate::InvalidTrace;
use crate::Trace;
use crate::validate;

/// Schema identifier for serialized [`CausalEarlyCutoffIndex`] snapshots.
pub const EARLY_CUTOFF_INDEX_SCHEMA: &str = "mantle-causal-trace-early-cutoff-v1";
/// Required byte length of a canonical lowercase hexadecimal BLAKE3 digest.
pub const EARLY_CUTOFF_DIGEST_HEX_BYTES: u32 = 64;
/// Maximum verified `drv_id -> tree_id` mappings admitted in one causal index.
pub const MAX_EARLY_CUTOFF_MAPPINGS: u32 = 65_536;
/// Maximum directed `(dependent, dependency)` edges admitted in one causal index.
pub const MAX_CAUSAL_DEPENDENCY_EDGES: u32 = 65_536;

const _: () = assert!(EARLY_CUTOFF_DIGEST_HEX_BYTES == 64);
const _: () = assert!(MAX_EARLY_CUTOFF_MAPPINGS > 0);
const _: () = assert!(MAX_CAUSAL_DEPENDENCY_EDGES > 0);

/// Fail-closed error type for causal early-cutoff indexing and lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyCutoffError {
    InvalidSchema {
        expected: String,
        observed: String,
    },
    InvalidDigest {
        field: &'static str,
        value: String,
    },
    Equivocation {
        drv_id: String,
        existing_tree_id: String,
        conflicting_tree_id: String,
    },
    SelfDependency {
        drv_id: String,
    },
    CapacityExceeded {
        kind: &'static str,
        count: u64,
        max_count: u32,
    },
    InconsistentIndex {
        reason: &'static str,
    },
    InvalidTrace(InvalidTrace),
    Serialization,
}

impl fmt::Display for EarlyCutoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchema { expected, observed } => {
                write!(f, "invalid causal early-cutoff schema: expected '{expected}', observed '{observed}'")
            }
            Self::InvalidDigest { field, value } => {
                write!(f, "invalid canonical lowercase 64-hex BLAKE3 digest for {field}: '{value}'")
            }
            Self::Equivocation {
                drv_id,
                existing_tree_id,
                conflicting_tree_id,
            } => write!(
                f,
                "equivocation rejected for drv_id '{drv_id}': already mapped to '{existing_tree_id}', \
                 cannot remap to '{conflicting_tree_id}'"
            ),
            Self::SelfDependency { drv_id } => {
                write!(f, "derivation '{drv_id}' cannot depend on itself")
            }
            Self::CapacityExceeded { kind, count, max_count } => {
                write!(f, "causal early-cutoff {kind} count {count} exceeds limit {max_count}")
            }
            Self::InconsistentIndex { reason } => {
                write!(f, "causal early-cutoff index failed consistency verification: {reason}")
            }
            Self::InvalidTrace(error) => write!(f, "invalid causal trace: {error:?}"),
            Self::Serialization => write!(f, "causal early-cutoff JSON serialization failed"),
        }
    }
}

/// Content-addressed early-cutoff decision for a candidate derivation.
// r[impl mantle.derive_vcs.early_cutoff]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "kebab-case")]
pub enum EarlyCutoffDecision {
    ShortCircuit {
        reused_tree_id: String,
        prior_drv_id: String,
    },
    ReplayRequired,
}

impl EarlyCutoffDecision {
    /// Whether this decision short-circuits replay by reusing a verified tree.
    pub fn is_short_circuit(&self) -> bool {
        matches!(self, Self::ShortCircuit { .. })
    }
}

/// Result of evaluating a rebased derivation's realized output tree against the
/// causal early-cutoff index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RebaseConvergenceReport {
    pub new_drv_id: String,
    pub tree_id: String,
    pub decision: EarlyCutoffDecision,
    pub eligible_downstream_drvs: Vec<String>,
}

/// Returns `true` iff `value` is a canonical lowercase 64-hex BLAKE3 digest.
pub fn is_canonical_blake3_hex(value: &str) -> bool {
    if value.len() != EARLY_CUTOFF_DIGEST_HEX_BYTES as usize {
        return false;
    }
    let is_valid = value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    debug_assert!(!is_valid || value.len() == 64);
    debug_assert!(!is_valid || !value.bytes().any(|byte| byte.is_ascii_uppercase()));
    is_valid
}

fn require_digest(field: &'static str, value: &str) -> Result<(), EarlyCutoffError> {
    if !is_canonical_blake3_hex(value) {
        return Err(EarlyCutoffError::InvalidDigest {
            field,
            value: value.to_string(),
        });
    }
    debug_assert_eq!(value.len(), EARLY_CUTOFF_DIGEST_HEX_BYTES as usize);
    debug_assert!(is_canonical_blake3_hex(value));
    Ok(())
}

/// Causal-trace-backed `drv_id <-> tree_id` and dependency index for early-cutoff reuse.
// r[impl mantle.derive_vcs.early_cutoff]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CausalEarlyCutoffIndex {
    pub schema: String,
    drv_to_tree: BTreeMap<String, String>,
    tree_to_drvs: BTreeMap<String, BTreeSet<String>>,
    dependents: BTreeMap<String, BTreeSet<String>>,
    dependencies: BTreeMap<String, BTreeSet<String>>,
    edge_count: u32,
}

impl Default for CausalEarlyCutoffIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl CausalEarlyCutoffIndex {
    /// Construct an empty causal early-cutoff index.
    pub fn new() -> Self {
        Self {
            schema: EARLY_CUTOFF_INDEX_SCHEMA.to_string(),
            drv_to_tree: BTreeMap::new(),
            tree_to_drvs: BTreeMap::new(),
            dependents: BTreeMap::new(),
            dependencies: BTreeMap::new(),
            edge_count: 0,
        }
    }

    /// Record a verified `drv_id -> tree_id` output mapping.
    ///
    /// Returns `Ok(true)` if newly inserted, `Ok(false)` if idempotently
    /// already present, and `Err(EarlyCutoffError::Equivocation)` if `drv_id`
    /// already maps to a different `tree_id`.
    // r[impl mantle.derive_vcs.early_cutoff]
    pub fn record_verified_output(&mut self, drv_id: &str, tree_id: &str) -> Result<bool, EarlyCutoffError> {
        require_digest("drv_id", drv_id)?;
        require_digest("tree_id", tree_id)?;

        if let Some(existing_tree_id) = self.drv_to_tree.get(drv_id) {
            if existing_tree_id == tree_id {
                return Ok(false);
            }
            return Err(EarlyCutoffError::Equivocation {
                drv_id: drv_id.to_string(),
                existing_tree_id: existing_tree_id.clone(),
                conflicting_tree_id: tree_id.to_string(),
            });
        }

        let next_count = u64::try_from(self.drv_to_tree.len()).unwrap_or(u64::MAX).saturating_add(1);
        if next_count > u64::from(MAX_EARLY_CUTOFF_MAPPINGS) {
            return Err(EarlyCutoffError::CapacityExceeded {
                kind: "mapping",
                count: next_count,
                max_count: MAX_EARLY_CUTOFF_MAPPINGS,
            });
        }

        self.drv_to_tree.insert(drv_id.to_string(), tree_id.to_string());
        self.tree_to_drvs
            .entry(tree_id.to_string())
            .or_default()
            .insert(drv_id.to_string());
        debug_assert_eq!(self.drv_to_tree.get(drv_id).map(String::as_str), Some(tree_id));
        debug_assert!(self.tree_to_drvs.get(tree_id).is_some_and(|set| set.contains(drv_id)));
        Ok(true)
    }

    /// Register a directed causal dependency edge (`dependent_drv_id` depends on
    /// `dependency_drv_id`).
    pub fn record_dependency(
        &mut self,
        dependent_drv_id: &str,
        dependency_drv_id: &str,
    ) -> Result<bool, EarlyCutoffError> {
        require_digest("dependent_drv_id", dependent_drv_id)?;
        require_digest("dependency_drv_id", dependency_drv_id)?;
        if dependent_drv_id == dependency_drv_id {
            return Err(EarlyCutoffError::SelfDependency {
                drv_id: dependent_drv_id.to_string(),
            });
        }

        let is_present = self
            .dependents
            .get(dependency_drv_id)
            .is_some_and(|set| set.contains(dependent_drv_id));
        if is_present {
            return Ok(false);
        }

        let next_edges = u64::from(self.edge_count).saturating_add(1);
        if next_edges > u64::from(MAX_CAUSAL_DEPENDENCY_EDGES) {
            return Err(EarlyCutoffError::CapacityExceeded {
                kind: "dependency_edge",
                count: next_edges,
                max_count: MAX_CAUSAL_DEPENDENCY_EDGES,
            });
        }

        self.dependents
            .entry(dependency_drv_id.to_string())
            .or_default()
            .insert(dependent_drv_id.to_string());
        self.dependencies
            .entry(dependent_drv_id.to_string())
            .or_default()
            .insert(dependency_drv_id.to_string());
        self.edge_count = self.edge_count.saturating_add(1);
        debug_assert!(self.edge_count <= MAX_CAUSAL_DEPENDENCY_EDGES);
        debug_assert!(
            self.dependencies
                .get(dependent_drv_id)
                .is_some_and(|set| set.contains(dependency_drv_id))
        );
        Ok(true)
    }

    /// Validate a causal [`Trace`] fail-closed and index all observed
    /// `DependencyReady` edges (`dependent` -> `dependency`).
    ///
    /// Returns the number of newly added dependency edges.
    // r[impl mantle.derive_vcs.early_cutoff]
    pub fn index_causal_trace(&mut self, trace: &Trace) -> Result<u32, EarlyCutoffError> {
        validate(trace).map_err(EarlyCutoffError::InvalidTrace)?;
        let mut added_edge_count = 0_u32;
        for record in &trace.records {
            if record.kind != ActionKind::DependencyReady {
                continue;
            }
            let Some(parent_id) = record.caused_by else {
                return Err(EarlyCutoffError::InvalidTrace(InvalidTrace::MissingCause));
            };
            let parent_index = usize::try_from(parent_id).map_err(|_| {
                EarlyCutoffError::InvalidTrace(InvalidTrace::DanglingCause)
            })?;
            let parent = trace
                .records
                .get(parent_index)
                .ok_or(EarlyCutoffError::InvalidTrace(InvalidTrace::DanglingCause))?;
            let dependent = parent
                .goal_blake3
                .as_deref()
                .ok_or(EarlyCutoffError::InvalidTrace(InvalidTrace::Identity))?;
            let dependency = record
                .goal_blake3
                .as_deref()
                .ok_or(EarlyCutoffError::InvalidTrace(InvalidTrace::Identity))?;
            if self.record_dependency(dependent, dependency)? {
                added_edge_count = added_edge_count.saturating_add(1);
            }
        }
        debug_assert!(self.edge_count <= MAX_CAUSAL_DEPENDENCY_EDGES);
        debug_assert!(added_edge_count <= self.edge_count);
        Ok(added_edge_count)
    }

    /// Forward lookup: return the verified canonical `tree_id` for `drv_id`, if any.
    // r[impl mantle.derive_vcs.early_cutoff]
    pub fn tree_id_for_drv(&self, drv_id: &str) -> Result<Option<&str>, EarlyCutoffError> {
        require_digest("drv_id", drv_id)?;
        let found = self.drv_to_tree.get(drv_id).map(String::as_str);
        debug_assert!(found.is_none_or(is_canonical_blake3_hex));
        debug_assert!(self.drv_to_tree.len() <= MAX_EARLY_CUTOFF_MAPPINGS as usize);
        Ok(found)
    }

    /// Reverse lookup: return all verified `drv_id`s that materialized to `tree_id`.
    pub fn drvs_for_tree(&self, tree_id: &str) -> Result<Vec<String>, EarlyCutoffError> {
        require_digest("tree_id", tree_id)?;
        let Some(drvs) = self.tree_to_drvs.get(tree_id) else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(drvs.len());
        for drv in drvs {
            result.push(drv.clone());
        }
        debug_assert_eq!(result.len(), drvs.len());
        debug_assert!(result.iter().all(|drv| is_canonical_blake3_hex(drv)));
        Ok(result)
    }

    /// Return direct downstream dependents of `drv_id` in sorted canonical order.
    pub fn dependents_of(&self, drv_id: &str) -> Result<Vec<String>, EarlyCutoffError> {
        require_digest("drv_id", drv_id)?;
        let Some(dependents) = self.dependents.get(drv_id) else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(dependents.len());
        for dep in dependents {
            result.push(dep.clone());
        }
        debug_assert_eq!(result.len(), dependents.len());
        debug_assert!(result.iter().all(|dep| is_canonical_blake3_hex(dep)));
        Ok(result)
    }

    /// Return direct upstream dependencies of `drv_id` in sorted canonical order.
    pub fn dependencies_of(&self, drv_id: &str) -> Result<Vec<String>, EarlyCutoffError> {
        require_digest("drv_id", drv_id)?;
        let Some(deps) = self.dependencies.get(drv_id) else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(deps.len());
        for dep in deps {
            result.push(dep.clone());
        }
        debug_assert_eq!(result.len(), deps.len());
        debug_assert!(result.iter().all(|dep| is_canonical_blake3_hex(dep)));
        Ok(result)
    }

    /// Look up whether `new_drv_id` realizing `candidate_tree_id` converges to
    /// an already-verified canonical `tree_id`.
    ///
    /// Fails closed on equivocation if `new_drv_id` is already bound to a
    /// different `tree_id`.
    // r[impl mantle.derive_vcs.early_cutoff]
    pub fn lookup_early_cutoff(
        &self,
        new_drv_id: &str,
        candidate_tree_id: &str,
    ) -> Result<EarlyCutoffDecision, EarlyCutoffError> {
        require_digest("new_drv_id", new_drv_id)?;
        require_digest("candidate_tree_id", candidate_tree_id)?;

        if let Some(existing_tree_id) = self.drv_to_tree.get(new_drv_id)
            && existing_tree_id != candidate_tree_id
        {
            return Err(EarlyCutoffError::Equivocation {
                drv_id: new_drv_id.to_string(),
                existing_tree_id: existing_tree_id.clone(),
                conflicting_tree_id: candidate_tree_id.to_string(),
            });
        }

        let Some(verified_drvs) = self.tree_to_drvs.get(candidate_tree_id) else {
            return Ok(EarlyCutoffDecision::ReplayRequired);
        };
        let selected_prior = verified_drvs
            .iter()
            .find(|drv| drv.as_str() != new_drv_id)
            .or_else(|| verified_drvs.iter().next());

        let decision = match selected_prior {
            Some(prior_drv_id) => EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: candidate_tree_id.to_string(),
                prior_drv_id: prior_drv_id.clone(),
            },
            None => EarlyCutoffDecision::ReplayRequired,
        };
        debug_assert!(self.tree_to_drvs.len() <= self.drv_to_tree.len());
        debug_assert!(!verified_drvs.is_empty() || !decision.is_short_circuit());
        Ok(decision)
    }

    /// Evaluate early-cutoff convergence for a rebased derivation (`new_drv_id`)
    /// producing `converged_tree_id`, record the verified mapping, and collect
    /// all transitive downstream dependent derivations eligible for early-cutoff
    /// reuse instead of full replay.
    // r[impl mantle.derive_vcs.early_cutoff]
    pub fn evaluate_rebase_convergence(
        &mut self,
        new_drv_id: &str,
        converged_tree_id: &str,
    ) -> Result<RebaseConvergenceReport, EarlyCutoffError> {
        let decision = self.lookup_early_cutoff(new_drv_id, converged_tree_id)?;
        let _was_inserted = self.record_verified_output(new_drv_id, converged_tree_id)?;

        let eligible_downstream_drvs = match &decision {
            EarlyCutoffDecision::ShortCircuit { prior_drv_id, .. } => {
                self.collect_transitive_dependents(prior_drv_id, new_drv_id)
            }
            EarlyCutoffDecision::ReplayRequired => Vec::new(),
        };

        debug_assert!(decision.is_short_circuit() || eligible_downstream_drvs.is_empty());
        debug_assert_eq!(self.drv_to_tree.get(new_drv_id).map(String::as_str), Some(converged_tree_id));
        Ok(RebaseConvergenceReport {
            new_drv_id: new_drv_id.to_string(),
            tree_id: converged_tree_id.to_string(),
            decision,
            eligible_downstream_drvs,
        })
    }

    fn collect_transitive_dependents(&self, prior_drv_id: &str, new_drv_id: &str) -> Vec<String> {
        let mut eligible: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<&str> = VecDeque::new();
        queue.push_back(prior_drv_id);
        if new_drv_id != prior_drv_id {
            queue.push_back(new_drv_id);
        }

        let max_steps = usize::try_from(MAX_CAUSAL_DEPENDENCY_EDGES)
            .unwrap_or(usize::MAX)
            .saturating_add(2);
        let mut steps_taken = 0_usize;
        while let Some(current) = queue.pop_front() {
            if steps_taken >= max_steps {
                break;
            }
            steps_taken = steps_taken.saturating_add(1);
            let Some(children) = self.dependents.get(current) else {
                continue;
            };
            for child in children {
                if child.as_str() == prior_drv_id || child.as_str() == new_drv_id {
                    continue;
                }
                if eligible.insert(child.clone()) {
                    queue.push_back(child.as_str());
                }
            }
        }

        let mut result = Vec::with_capacity(eligible.len());
        for drv in eligible {
            result.push(drv);
        }
        debug_assert!(steps_taken <= max_steps);
        debug_assert!(result.iter().all(|drv| drv != prior_drv_id && drv != new_drv_id));
        result
    }

    /// Validate schema, digest syntax, capacity bounds, and bidirectional
    /// consistency across forward/reverse maps and dependency edges.
    pub fn validate(&self) -> Result<(), EarlyCutoffError> {
        if self.schema != EARLY_CUTOFF_INDEX_SCHEMA {
            return Err(EarlyCutoffError::InvalidSchema {
                expected: EARLY_CUTOFF_INDEX_SCHEMA.to_string(),
                observed: self.schema.clone(),
            });
        }
        let mapping_count = u64::try_from(self.drv_to_tree.len()).unwrap_or(u64::MAX);
        if mapping_count > u64::from(MAX_EARLY_CUTOFF_MAPPINGS) {
            return Err(EarlyCutoffError::CapacityExceeded {
                kind: "mapping",
                count: mapping_count,
                max_count: MAX_EARLY_CUTOFF_MAPPINGS,
            });
        }
        self.validate_tree_maps()?;
        self.validate_dependency_maps()?;
        debug_assert_eq!(self.schema, EARLY_CUTOFF_INDEX_SCHEMA);
        debug_assert!(self.edge_count <= MAX_CAUSAL_DEPENDENCY_EDGES);
        Ok(())
    }

    fn validate_tree_maps(&self) -> Result<(), EarlyCutoffError> {
        for (drv_id, tree_id) in &self.drv_to_tree {
            require_digest("drv_id", drv_id)?;
            require_digest("tree_id", tree_id)?;
            let has_reverse = self.tree_to_drvs.get(tree_id).is_some_and(|set| set.contains(drv_id));
            if !has_reverse {
                return Err(EarlyCutoffError::InconsistentIndex {
                    reason: "drv_to_tree entry missing from tree_to_drvs",
                });
            }
        }
        for (tree_id, drvs) in &self.tree_to_drvs {
            require_digest("tree_id", tree_id)?;
            if drvs.is_empty() {
                return Err(EarlyCutoffError::InconsistentIndex {
                    reason: "tree_to_drvs contains empty derivation set",
                });
            }
            for drv_id in drvs {
                require_digest("drv_id", drv_id)?;
                if self.drv_to_tree.get(drv_id) != Some(tree_id) {
                    return Err(EarlyCutoffError::InconsistentIndex {
                        reason: "tree_to_drvs entry disagrees with drv_to_tree",
                    });
                }
            }
        }
        debug_assert!(self.tree_to_drvs.len() <= self.drv_to_tree.len());
        debug_assert!(self.drv_to_tree.len() <= MAX_EARLY_CUTOFF_MAPPINGS as usize);
        Ok(())
    }

    fn validate_dependency_maps(&self) -> Result<(), EarlyCutoffError> {
        let mut counted_edges = 0_u64;
        for (upstream, downstreams) in &self.dependents {
            require_digest("dependency_drv_id", upstream)?;
            for downstream in downstreams {
                require_digest("dependent_drv_id", downstream)?;
                if upstream == downstream {
                    return Err(EarlyCutoffError::SelfDependency {
                        drv_id: upstream.clone(),
                    });
                }
                let has_mirror = self.dependencies.get(downstream).is_some_and(|set| set.contains(upstream));
                if !has_mirror {
                    return Err(EarlyCutoffError::InconsistentIndex {
                        reason: "dependents edge missing mirror in dependencies",
                    });
                }
                counted_edges = counted_edges.saturating_add(1);
            }
        }
        for (downstream, upstreams) in &self.dependencies {
            require_digest("dependent_drv_id", downstream)?;
            for upstream in upstreams {
                require_digest("dependency_drv_id", upstream)?;
                let has_mirror = self.dependents.get(upstream).is_some_and(|set| set.contains(downstream));
                if !has_mirror {
                    return Err(EarlyCutoffError::InconsistentIndex {
                        reason: "dependencies edge missing mirror in dependents",
                    });
                }
            }
        }
        if counted_edges > u64::from(MAX_CAUSAL_DEPENDENCY_EDGES) {
            return Err(EarlyCutoffError::CapacityExceeded {
                kind: "dependency_edge",
                count: counted_edges,
                max_count: MAX_CAUSAL_DEPENDENCY_EDGES,
            });
        }
        if counted_edges != u64::from(self.edge_count) {
            return Err(EarlyCutoffError::InconsistentIndex {
                reason: "recorded edge_count does not match dependency graph",
            });
        }
        debug_assert_eq!(counted_edges, u64::from(self.edge_count));
        debug_assert!(counted_edges <= u64::from(MAX_CAUSAL_DEPENDENCY_EDGES));
        Ok(())
    }

    /// Serialize this index to canonical JSON after validating invariants.
    pub fn to_json(&self) -> Result<String, EarlyCutoffError> {
        self.validate()?;
        let json = serde_json::to_string(self).map_err(|_| EarlyCutoffError::Serialization)?;
        debug_assert!(!json.is_empty());
        debug_assert!(json.contains(EARLY_CUTOFF_INDEX_SCHEMA));
        Ok(json)
    }

    /// Deserialize a [`CausalEarlyCutoffIndex`] from JSON and validate fail-closed.
    pub fn from_json(json: &str) -> Result<Self, EarlyCutoffError> {
        let index: Self = serde_json::from_str(json).map_err(|_| EarlyCutoffError::Serialization)?;
        index.validate()?;
        debug_assert_eq!(index.schema, EARLY_CUTOFF_INDEX_SCHEMA);
        debug_assert!(index.edge_count <= MAX_CAUSAL_DEPENDENCY_EDGES);
        Ok(index)
    }

    /// Number of verified `drv_id -> tree_id` mappings indexed.
    pub fn mapping_count(&self) -> u32 {
        u32::try_from(self.drv_to_tree.len()).unwrap_or(u32::MAX)
    }

    /// Number of directed causal dependency edges indexed.
    pub fn dependency_edge_count(&self) -> u32 {
        self.edge_count
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::Cause;
    use crate::Record;
    use crate::SCHEMA;

    fn hex(ch: char) -> String {
        ch.to_string().repeat(EARLY_CUTOFF_DIGEST_HEX_BYTES as usize)
    }

    fn make_record(id: u32, goal: Option<String>, kind: ActionKind, cause: Cause, parent: u32) -> Record {
        Record {
            action_id: id,
            goal_blake3: goal,
            kind,
            cause: Some(cause),
            caused_by: Some(parent),
            diagnostic: None,
        }
    }

    fn three_tier_trace(root_drv: &str, mid_drv: &str, leaf_drv: &str) -> Trace {
        Trace {
            schema: SCHEMA.to_string(),
            records: vec![
                make_record(0, None, ActionKind::ExternalTrigger, Cause::ExternalTrigger, 0),
                make_record(1, Some(root_drv.to_string()), ActionKind::RootRequirement, Cause::RootRequirement, 0),
                make_record(2, Some(mid_drv.to_string()), ActionKind::DependencyReady, Cause::DependencyReady, 1),
                make_record(3, Some(leaf_drv.to_string()), ActionKind::DependencyReady, Cause::DependencyReady, 2),
                make_record(4, Some(leaf_drv.to_string()), ActionKind::Dispatch, Cause::Dispatch, 3),
                make_record(5, Some(leaf_drv.to_string()), ActionKind::Succeeded, Cause::Dispatch, 4),
            ],
        }
    }

    #[test]
    fn causal_trace_rebase_convergence_marks_transitive_dependents_eligible_for_reuse() {
        // r[verify mantle.derive_vcs.early_cutoff]
        let root_drv = hex('a');
        let mid_drv = hex('b');
        let leaf_drv = hex('c');
        let rebased_leaf_drv = hex('d');
        let leaf_tree = hex('1');
        let mid_tree = hex('2');
        let root_tree = hex('3');

        let trace = three_tier_trace(&root_drv, &mid_drv, &leaf_drv);
        let mut index = CausalEarlyCutoffIndex::new();
        let added = index.index_causal_trace(&trace).expect("valid trace must index");
        assert_eq!(added, 2);
        assert_eq!(index.dependency_edge_count(), 2);

        index.record_verified_output(&leaf_drv, &leaf_tree).expect("leaf output");
        index.record_verified_output(&mid_drv, &mid_tree).expect("mid output");
        index.record_verified_output(&root_drv, &root_tree).expect("root output");

        let report = index
            .evaluate_rebase_convergence(&rebased_leaf_drv, &leaf_tree)
            .expect("converged rebase must short-circuit");
        assert_eq!(
            report.decision,
            EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: leaf_tree.clone(),
                prior_drv_id: leaf_drv.clone(),
            }
        );
        // Both mid_drv and root_drv transitively depend on leaf_drv and are eligible for early-cutoff reuse.
        assert_eq!(report.eligible_downstream_drvs, vec![root_drv, mid_drv]);
        assert_eq!(index.tree_id_for_drv(&rebased_leaf_drv).expect("lookup rebased"), Some(leaf_tree.as_str()));
        assert_eq!(index.drvs_for_tree(&leaf_tree).expect("reverse lookup"), vec![leaf_drv, rebased_leaf_drv]);
    }

    #[test]
    fn causal_trace_rebase_miss_requires_replay_and_marks_no_downstream_reuse() {
        // r[verify mantle.derive_vcs.early_cutoff]
        let root_drv = hex('a');
        let mid_drv = hex('b');
        let leaf_drv = hex('c');
        let rebased_leaf_drv = hex('d');
        let old_leaf_tree = hex('1');
        let diverged_leaf_tree = hex('9');

        let trace = three_tier_trace(&root_drv, &mid_drv, &leaf_drv);
        let mut index = CausalEarlyCutoffIndex::new();
        index.index_causal_trace(&trace).expect("index trace");
        index.record_verified_output(&leaf_drv, &old_leaf_tree).expect("old leaf");

        let report = index
            .evaluate_rebase_convergence(&rebased_leaf_drv, &diverged_leaf_tree)
            .expect("diverged rebase returns ReplayRequired");
        assert_eq!(report.decision, EarlyCutoffDecision::ReplayRequired);
        assert!(report.eligible_downstream_drvs.is_empty());
        assert_eq!(
            index.tree_id_for_drv(&rebased_leaf_drv).expect("new mapping recorded"),
            Some(diverged_leaf_tree.as_str())
        );
    }

    #[test]
    fn causal_index_rejects_equivocation_invalid_trace_and_tampered_json() {
        let mut index = CausalEarlyCutoffIndex::new();
        let drv = hex('a');
        let tree_1 = hex('1');
        let tree_2 = hex('2');

        index.record_verified_output(&drv, &tree_1).expect("initial mapping");
        assert!(!index.record_verified_output(&drv, &tree_1).expect("idempotent"));
        assert_eq!(
            index.record_verified_output(&drv, &tree_2).unwrap_err(),
            EarlyCutoffError::Equivocation {
                drv_id: drv.clone(),
                existing_tree_id: tree_1.clone(),
                conflicting_tree_id: tree_2.clone(),
            }
        );
        assert_eq!(
            index.lookup_early_cutoff(&drv, &tree_2).unwrap_err(),
            EarlyCutoffError::Equivocation {
                drv_id: drv.clone(),
                existing_tree_id: tree_1,
                conflicting_tree_id: tree_2,
            }
        );

        assert_eq!(
            index.record_dependency(&drv, &drv).unwrap_err(),
            EarlyCutoffError::SelfDependency { drv_id: drv }
        );

        let invalid_trace = Trace {
            schema: "wrong-schema".to_string(),
            records: vec![],
        };
        assert_eq!(
            index.index_causal_trace(&invalid_trace).unwrap_err(),
            EarlyCutoffError::InvalidTrace(InvalidTrace::Schema)
        );

        let json = index.to_json().expect("serialize index");
        let parsed = CausalEarlyCutoffIndex::from_json(&json).expect("round-trip json");
        assert_eq!(parsed, index);

        // Tamper JSON to break bidirectional consistency between drv_to_tree and tree_to_drvs.
        let mut value: serde_json::Value = serde_json::from_str(&json).expect("json value");
        value["tree_to_drvs"] = serde_json::json!({});
        let tampered_json = serde_json::to_string(&value).expect("tampered json");
        assert!(matches!(
            CausalEarlyCutoffIndex::from_json(&tampered_json).unwrap_err(),
            EarlyCutoffError::InconsistentIndex { .. }
        ));
    }
}
