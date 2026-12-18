//! Pillar #3: monadic dynamic outputs (`dynamic_action`), zero-IFD.
//!
//! A trigger node's *bytes* are expanded into a subgraph of actions by a pure
//! [`DynamicExpander`]. The expansion is cached as a DICE node, so an edit to
//! the trigger that yields the same expansion cuts off all downstream work.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engine::{DiceEngine, DiceError, DiceKey, hash_bytes};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicActionPlan {
    pub name: String,
    pub trigger_key: DiceKey,
    pub expander_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicSubAction {
    pub id: String,
    pub argv: Vec<String>,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicSubgraph {
    pub plan_name: String,
    pub expander_id: String,
    /// `blake3:<hex>` of `expander_id || trigger_bytes`.
    pub trigger_blake3: String,
    pub actions: Vec<DynamicSubAction>,
    /// output path -> producing action id.
    pub outputs: BTreeMap<String, String>,
}

/// Pure function from trigger bytes to sub-actions.
pub trait DynamicExpander: Send + Sync {
    fn expand(&self, trigger_bytes: &[u8]) -> Result<Vec<DynamicSubAction>, DiceError>;
}

/// Expands a JSON manifest: either `[action, ...]` or `{"actions": [action, ...]}`.
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonManifestExpander;

#[derive(Deserialize)]
struct Manifest {
    actions: Vec<DynamicSubAction>,
}

impl DynamicExpander for JsonManifestExpander {
    fn expand(&self, trigger_bytes: &[u8]) -> Result<Vec<DynamicSubAction>, DiceError> {
        if let Ok(list) = serde_json::from_slice::<Vec<DynamicSubAction>>(trigger_bytes) {
            return Ok(list);
        }
        serde_json::from_slice::<Manifest>(trigger_bytes)
            .map(|m| m.actions)
            .map_err(|e| DiceError::EvalFailed(format!("json manifest: {e}")))
    }
}

/// Expands a Makefile-style depfile (`out: dep dep \` ...) into one action per rule.
///
/// In `argv_template`, `{output}` is replaced by the rule target and the
/// single element `{inputs}` by the rule's dependencies.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DepfileExpander {
    pub argv_template: Vec<String>,
}

impl DepfileExpander {
    pub fn new(argv_template: Vec<String>) -> Self {
        Self { argv_template }
    }
}

fn split_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            '$' if chars.peek() == Some(&'$') => {
                cur.push('$');
                chars.next();
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

impl DynamicExpander for DepfileExpander {
    fn expand(&self, trigger_bytes: &[u8]) -> Result<Vec<DynamicSubAction>, DiceError> {
        let text =
            std::str::from_utf8(trigger_bytes).map_err(|e| DiceError::EvalFailed(format!("depfile not utf-8: {e}")))?;
        let text = text.replace("\\\r\n", " ").replace("\\\n", " ");
        let mut actions = Vec::new();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let (target, deps) =
                line.split_once(':').ok_or_else(|| DiceError::EvalFailed(format!("depfile: no ':' in `{line}`")))?;
            let outputs = split_words(target);
            let inputs = split_words(deps);
            if outputs.is_empty() {
                return Err(DiceError::EvalFailed("depfile: empty target".into()));
            }
            let mut argv = Vec::new();
            for a in &self.argv_template {
                if a == "{inputs}" {
                    argv.extend(inputs.iter().cloned());
                } else {
                    argv.push(a.replace("{output}", &outputs[0]));
                }
            }
            actions.push(DynamicSubAction {
                id: format!("depfile:{}", outputs[0]),
                argv,
                inputs,
                outputs,
                env: BTreeMap::new(),
            });
        }
        Ok(actions)
    }
}

/// Subgraph minus the trigger hash: this is what the DICE node stores, so that
/// trigger edits producing an identical expansion early-cut-off.
#[derive(Serialize, Deserialize)]
struct SubgraphCore {
    plan_name: String,
    expander_id: String,
    actions: Vec<DynamicSubAction>,
    outputs: BTreeMap<String, String>,
}

fn build_core(plan_name: &str, expander_id: &str, actions: Vec<DynamicSubAction>) -> Result<SubgraphCore, DiceError> {
    let mut outputs = BTreeMap::new();
    let mut ids = std::collections::BTreeSet::new();
    for a in &actions {
        if !ids.insert(a.id.clone()) {
            return Err(DiceError::EvalFailed(format!("duplicate dynamic action id `{}`", a.id)));
        }
        for o in &a.outputs {
            if let Some(prev) = outputs.insert(o.clone(), a.id.clone()) {
                return Err(DiceError::EvalFailed(format!("output `{o}` produced by both `{prev}` and `{}`", a.id)));
            }
        }
    }
    Ok(SubgraphCore {
        plan_name: plan_name.to_string(),
        expander_id: expander_id.to_string(),
        actions,
        outputs,
    })
}

/// DICE key under which the expanded subgraph of `plan` is cached.
/// Downstream action nodes depend on this key to inherit early cutoff.
pub fn dynamic_node_key(plan: &DynamicActionPlan) -> DiceKey {
    DiceKey::DynamicNode(format!("{}:{}", plan.name, plan.expander_id))
}

/// Evaluate the trigger inside the engine, expand it, and cache the subgraph.
pub async fn evaluate_dynamic_action(
    engine: &DiceEngine,
    plan: &DynamicActionPlan,
    expander: Arc<dyn DynamicExpander>,
) -> Result<DynamicSubgraph, DiceError> {
    let node_key = dynamic_node_key(plan);
    let (trigger, name, eid) = (plan.trigger_key.clone(), plan.name.clone(), plan.expander_id.clone());
    engine.register_compute(&node_key, move |ctx| {
        let (trigger, name, eid, expander) = (trigger.clone(), name.clone(), eid.clone(), expander.clone());
        async move {
            let bytes = ctx.eval(&trigger).await?;
            let core = build_core(&name, &eid, expander.expand(&bytes)?)?;
            serde_json::to_vec(&core).map_err(|e| DiceError::EvalFailed(e.to_string()))
        }
    });
    let payload = engine.eval(&node_key).await?;
    let trigger_bytes = engine.eval(&plan.trigger_key).await?;
    let core: SubgraphCore =
        serde_json::from_slice(&payload).map_err(|e| DiceError::EvalFailed(format!("corrupt dynamic node: {e}")))?;
    let mut keyed = plan.expander_id.clone().into_bytes();
    keyed.extend_from_slice(&trigger_bytes);
    Ok(DynamicSubgraph {
        plan_name: core.plan_name,
        expander_id: core.expander_id,
        trigger_blake3: hash_bytes(&keyed),
        actions: core.actions,
        outputs: core.outputs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::DiceMeshReceipt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn manifest(extra_space: &str, out: &str) -> Vec<u8> {
        format!(
            r#"{extra_space}{{"actions":[{{"id":"cc","argv":["cc","-c","a.c","-o","{out}"],"inputs":["a.c"],"outputs":["{out}"],"env":{{"K":"V"}}}}]}}"#
        )
        .into_bytes()
    }

    fn plan(trigger: &DiceKey) -> DynamicActionPlan {
        DynamicActionPlan {
            name: "gen".into(),
            trigger_key: trigger.clone(),
            expander_id: "json-manifest-v1".into(),
        }
    }

    #[tokio::test]
    async fn expansion_and_early_cutoff_on_unchanged_expansion() {
        let engine = DiceEngine::new();
        let trigger = DiceKey::FileContent(PathBuf::from("manifest.json"));
        let plan = plan(&trigger);
        let expander: Arc<dyn DynamicExpander> = Arc::new(JsonManifestExpander);

        let downstream = DiceKey::ActionNode("run-subgraph".into());
        let runs = Arc::new(AtomicU64::new(0));
        let (r, dk) = (runs.clone(), dynamic_node_key(&plan));
        engine.register_compute(&downstream, move |ctx| {
            let (r, dk) = (r.clone(), dk.clone());
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(ctx.eval(&dk).await?.as_ref().clone())
            }
        });

        engine.commit_changes(vec![(trigger.clone(), manifest("", "a.o"))]);
        let g1 = evaluate_dynamic_action(&engine, &plan, expander.clone()).await.unwrap();
        assert_eq!(g1.actions.len(), 1);
        assert_eq!(g1.actions[0].env["K"], "V");
        assert_eq!(g1.outputs["a.o"], "cc");
        assert!(g1.trigger_blake3.starts_with("blake3:"));
        engine.eval(&downstream).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Whitespace-only edit: trigger changes, expansion identical.
        engine.commit_changes(vec![(trigger.clone(), manifest("  \n", "a.o"))]);
        let g2 = evaluate_dynamic_action(&engine, &plan, expander.clone()).await.unwrap();
        assert_ne!(g1.trigger_blake3, g2.trigger_blake3);
        assert_eq!(g1.actions, g2.actions);
        engine.eval(&downstream).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "downstream must skip");
        assert_eq!(engine.stats().early_cutoff_skips, 1);

        // Real change in expansion re-runs downstream.
        engine.commit_changes(vec![(trigger, manifest("", "b.o"))]);
        let g3 = evaluate_dynamic_action(&engine, &plan, expander).await.unwrap();
        assert!(g3.outputs.contains_key("b.o"));
        engine.eval(&downstream).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn subgraph_roundtrips_and_feeds_mesh_receipt_with_tamper_rejection() {
        let engine = DiceEngine::new();
        let trigger = DiceKey::FileContent(PathBuf::from("m.json"));
        let plan = plan(&trigger);
        engine.commit_changes(vec![(trigger, manifest("", "a.o"))]);
        let g = evaluate_dynamic_action(&engine, &plan, Arc::new(JsonManifestExpander)).await.unwrap();
        let json = serde_json::to_string(&g).unwrap();
        assert_eq!(serde_json::from_str::<DynamicSubgraph>(&json).unwrap(), g);

        let receipt = engine.receipt(&dynamic_node_key(&plan), &hash_bytes(b"sandbox")).unwrap();
        let wire = receipt.encode_for_eval_cache_mesh();
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(&wire).is_ok());
        let mut tampered = receipt;
        tampered.payload.push(b' ');
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(&tampered.encode_for_eval_cache_mesh()).is_err());
    }

    #[tokio::test]
    async fn depfile_expander_and_errors() {
        let dep = b"out/a.o: a.c \\\n  inc/a\\ b.h # c\nout/b.o: b.c\n";
        let ex = DepfileExpander::new(vec!["cc".into(), "-o".into(), "{output}".into(), "{inputs}".into()]);
        let actions = ex.expand(dep).unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].inputs, vec!["a.c", "inc/a b.h"]);
        assert_eq!(actions[0].argv, vec!["cc", "-o", "out/a.o", "a.c", "inc/a b.h"]);
        assert!(ex.expand(b"no colon here").is_err());

        let engine = DiceEngine::new();
        let trigger = DiceKey::FileContent(PathBuf::from("d.d"));
        let plan = DynamicActionPlan {
            name: "dep".into(),
            trigger_key: trigger.clone(),
            expander_id: "depfile-v1".into(),
        };
        engine.commit_changes(vec![(trigger, dep.to_vec())]);
        let g = evaluate_dynamic_action(&engine, &plan, Arc::new(ex)).await.unwrap();
        assert_eq!(g.outputs.len(), 2);

        assert!(JsonManifestExpander.expand(b"{").is_err());
        let dup =
            br#"[{"id":"x","argv":[],"inputs":[],"outputs":["o"]},{"id":"y","argv":[],"inputs":[],"outputs":["o"]}]"#;
        let trigger = DiceKey::FileContent(PathBuf::from("dup.json"));
        let plan = DynamicActionPlan {
            name: "dup".into(),
            trigger_key: trigger.clone(),
            expander_id: "json".into(),
        };
        engine.commit_changes(vec![(trigger, dup.to_vec())]);
        assert!(evaluate_dynamic_action(&engine, &plan, Arc::new(JsonManifestExpander)).await.is_err());
    }
}
