//! Deterministic Kahn topological sort for wrapper flag DAG ordering.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use crate::error::WrapCoreError;
use crate::schema::FlagNode;
use crate::schema::USER_ARGS_SENTINEL;

/// Resolved flag ordering split cleanly around the `"user-args"` sentinel.
pub(crate) struct ResolvedFlagOrder {
    pub(crate) prepend_args: Vec<String>,
    pub(crate) append_args: Vec<String>,
    pub(crate) flag_order: Vec<String>,
}

/// Topologically sort `flags` using deterministic Kahn's algorithm with lexicographical tie-break.
///
/// Nodes not transitively constrained after `"user-args"` default to running before `"user-args"`.
/// Any cycle (including direct/indirect cycles through `"user-args"` or self-loops) fails closed
/// with `WrapCoreError::FlagCycle`.
pub(crate) fn resolve_flag_dag(flags: &[FlagNode]) -> Result<ResolvedFlagOrder, WrapCoreError> {
    if flags.is_empty() {
        return Ok(ResolvedFlagOrder {
            prepend_args: Vec::new(),
            append_args: Vec::new(),
            flag_order: Vec::new(),
        });
    }

    let mut nodes_by_id = BTreeMap::<&str, &FlagNode>::new();
    let mut adj = BTreeMap::<&str, BTreeSet<&str>>::new();
    adj.insert(USER_ARGS_SENTINEL, BTreeSet::new());

    for node in flags {
        nodes_by_id.insert(node.id.as_str(), node);
        adj.insert(node.id.as_str(), BTreeSet::new());
    }

    for node in flags {
        let id = node.id.as_str();
        for target in &node.before {
            add_edge(&mut adj, id, target.as_str(), id)?;
        }
        for target in &node.after {
            add_edge(&mut adj, target.as_str(), id, id)?;
        }
    }

    // 1. Validate that the declared graph itself is acyclic before adding default edges.
    let declared_order = kahn_sort(&adj)?;
    debug_assert_eq!(declared_order.len(), adj.len());

    // 2. Find every node transitively reachable from `"user-args"` (these belong in `append_args`).
    let after_user_args = reachable_from(&adj, USER_ARGS_SENTINEL);

    // 3. Every flag node NOT reachable from `"user-args"` defaults to before `"user-args"`.
    for node in flags {
        let id = node.id.as_str();
        if !after_user_args.contains(id) {
            add_edge(&mut adj, id, USER_ARGS_SENTINEL, id)?;
        }
    }

    // 4. Final deterministic Kahn sort with lexicographical tie-break.
    let ordered = kahn_sort(&adj)?;
    let mut prepend_args = Vec::new();
    let mut append_args = Vec::new();
    let mut flag_order = Vec::with_capacity(flags.len());
    let mut passed_user_args = false;

    for vertex in ordered {
        if vertex == USER_ARGS_SENTINEL {
            passed_user_args = true;
            continue;
        }
        flag_order.push(vertex.to_string());
        if let Some(node) = nodes_by_id.get(vertex) {
            if passed_user_args {
                append_args.extend(node.args.iter().cloned());
            } else {
                prepend_args.extend(node.args.iter().cloned());
            }
        }
    }

    Ok(ResolvedFlagOrder {
        prepend_args,
        append_args,
        flag_order,
    })
}

fn add_edge<'a>(
    adj: &mut BTreeMap<&'a str, BTreeSet<&'a str>>,
    from: &'a str,
    to: &'a str,
    owner: &str,
) -> Result<(), WrapCoreError> {
    if !adj.contains_key(to) {
        return Err(WrapCoreError::UnknownFlagEdge {
            from: owner.to_string(),
            target: to.to_string(),
        });
    }
    if from == to {
        return Err(WrapCoreError::FlagCycle {
            remaining: from.to_string(),
        });
    }
    let Some(neighbors) = adj.get_mut(from) else {
        return Err(WrapCoreError::UnknownFlagEdge {
            from: owner.to_string(),
            target: from.to_string(),
        });
    };
    neighbors.insert(to);
    Ok(())
}

fn reachable_from<'a>(adj: &BTreeMap<&'a str, BTreeSet<&'a str>>, start: &'a str) -> BTreeSet<&'a str> {
    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();
    if let Some(first_neighbors) = adj.get(start) {
        for &next in first_neighbors {
            if visited.insert(next) {
                stack.push(next);
            }
        }
    }
    let max_steps = adj.len().saturating_mul(adj.len().saturating_add(1));
    for _ in 0..max_steps {
        let Some(curr) = stack.pop() else {
            break;
        };
        if let Some(neighbors) = adj.get(curr) {
            for &next in neighbors {
                if visited.insert(next) {
                    stack.push(next);
                }
            }
        }
    }
    visited
}

fn kahn_sort<'a>(adj: &BTreeMap<&'a str, BTreeSet<&'a str>>) -> Result<Vec<&'a str>, WrapCoreError> {
    let mut indegree = BTreeMap::<&'a str, u32>::new();
    for &vertex in adj.keys() {
        indegree.insert(vertex, 0);
    }
    for neighbors in adj.values() {
        for &target in neighbors {
            if let Some(deg) = indegree.get_mut(target) {
                *deg = deg.saturating_add(1);
            }
        }
    }

    let mut ready = BTreeSet::<&'a str>::new();
    for (&vertex, &deg) in &indegree {
        if deg == 0 {
            ready.insert(vertex);
        }
    }

    let total = adj.len();
    let mut result = Vec::with_capacity(total);
    for _ in 0..total {
        let Some(next) = ready.pop_first() else {
            break;
        };
        result.push(next);
        if let Some(neighbors) = adj.get(next) {
            for &target in neighbors {
                if let Some(deg) = indegree.get_mut(target) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(target);
                    }
                }
            }
        }
    }

    if result.len() != total {
        let mut remaining = Vec::new();
        for (&vertex, &deg) in &indegree {
            if deg > 0 {
                remaining.push(vertex);
            }
        }
        return Err(WrapCoreError::FlagCycle {
            remaining: remaining.join(", "),
        });
    }

    Ok(result)
}
