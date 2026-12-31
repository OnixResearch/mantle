//! DICE engine: versioned epochs, Buck2 early cutoff, cycle detection, singleflight.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;

use crate::file_tracker::SharedFileDigestCache;
use crate::persistent_cache::DepGraphLookup;
use crate::persistent_cache::PersistentDepGraphCache;

/// Schema tag of a fleet DICE node receipt.
pub const DICE_NODE_SCHEMA: &str = "mantle.dice-node.v1";

/// Hard upper bound on concurrent tasks in [`DiceEngine::eval_batch_parallel`].
pub const MAX_PARALLEL_BATCH_CONCURRENCY: usize = 64;

/// BLAKE3 digest of `bytes` rendered as `blake3:<64-hex>`.
pub fn hash_bytes(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

pub(crate) fn is_valid_hash(s: &str) -> bool {
    s.strip_prefix("blake3:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// Typed node key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DiceKey {
    FileContent(PathBuf),
    EvalNode(String),
    ActionNode(String),
    DynamicNode(String),
}

impl DiceKey {
    /// Stable string identity of the key.
    pub fn id(&self) -> String {
        match self {
            Self::FileContent(p) => format!("file:{}", p.display()),
            Self::EvalNode(s) => format!("eval:{s}"),
            Self::ActionNode(s) => format!("action:{s}"),
            Self::DynamicNode(s) => format!("dynamic:{s}"),
        }
    }
}

impl fmt::Display for DiceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.id())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiceError {
    /// Dependency cycle; the vector is the cycle path, first == last.
    Cycle(Vec<String>),
    EvalFailed(String),
    MissingInput(String),
    Io(String),
}

impl fmt::Display for DiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cycle(p) => write!(f, "dice cycle: {}", p.join(" -> ")),
            Self::EvalFailed(m) => write!(f, "dice eval failed: {m}"),
            Self::MissingInput(m) => write!(f, "dice missing input: {m}"),
            Self::Io(m) => write!(f, "dice io error: {m}"),
        }
    }
}

impl std::error::Error for DiceError {}

/// Externally visible state of one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSnapshot {
    pub key: String,
    /// `blake3:<64-hex>` of `payload`.
    pub value_hash: String,
    pub verified_at_epoch: u64,
    pub changed_at_epoch: u64,
    pub deps: Vec<String>,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiceStats {
    pub epoch: u64,
    pub total_nodes: u64,
    pub computations: u64,
    pub cache_hits: u64,
    pub early_cutoff_skips: u64,
    pub singleflight_coalesced: u64,
}

/// Result of [`DiceEngine::commit_changes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitReport {
    /// Epoch after the commit (unchanged when nothing actually changed).
    pub epoch: u64,
    /// Keys whose BLAKE3 digest actually changed.
    pub changed: Vec<DiceKey>,
}

/// Boxed future used by compute functions.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type ComputeFn = dyn Fn(DiceCtx) -> BoxFuture<'static, Result<Vec<u8>, DiceError>> + Send + Sync;

struct NodeRec {
    value_hash: String,
    verified_at: u64,
    changed_at: u64,
    deps: Vec<String>,
    payload: Arc<Vec<u8>>,
    is_input: bool,
}

type Outcome = Result<EvalOut, DiceError>;

#[derive(Clone)]
struct EvalOut {
    payload: Arc<Vec<u8>>,
    changed_at: u64,
}

#[derive(Default)]
struct State {
    epoch: u64,
    nodes: HashMap<String, NodeRec>,
    inflight: HashMap<String, broadcast::Sender<Outcome>>,
    /// parent -> children it is currently awaiting (wait-for graph).
    waits: HashMap<String, Vec<String>>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    computes: RwLock<HashMap<String, Arc<ComputeFn>>>,
    computations: AtomicU64,
    cache_hits: AtomicU64,
    early_cutoff_skips: AtomicU64,
    coalesced: AtomicU64,
}

fn lock(inner: &Inner) -> MutexGuard<'_, State> {
    inner.state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cheaply clonable handle to a DICE engine.
#[derive(Clone, Default)]
pub struct DiceEngine {
    inner: Arc<Inner>,
}

/// Context handed to compute functions; records dependencies.
#[derive(Clone)]
pub struct DiceCtx {
    inner: Arc<Inner>,
    key: String,
    epoch: u64,
    deps: Arc<Mutex<Vec<String>>>,
}

impl DiceCtx {
    /// Evaluate a dependency, recording it as an edge of the current node.
    pub async fn eval(&self, dep: &DiceKey) -> Result<Arc<Vec<u8>>, DiceError> {
        let id = dep.id();
        {
            let mut d = self.deps.lock().unwrap_or_else(PoisonError::into_inner);
            if !d.contains(&id) {
                d.push(id.clone());
            }
        }
        eval_inner(self.inner.clone(), id, self.epoch, Some(self.key.clone())).await.map(|o| o.payload)
    }

    /// Epoch this evaluation runs in.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

/// Removes a wait-for edge when dropped.
struct EdgeGuard {
    inner: Arc<Inner>,
    parent: String,
    child: String,
}

impl Drop for EdgeGuard {
    fn drop(&mut self) {
        let mut st = lock(&self.inner);
        if let Some(v) = st.waits.get_mut(&self.parent) {
            if let Some(i) = v.iter().position(|c| *c == self.child) {
                v.swap_remove(i);
            }
            if v.is_empty() {
                st.waits.remove(&self.parent);
            }
        }
    }
}

/// Removes the inflight entry if the leader is cancelled/dropped.
struct InflightGuard {
    inner: Arc<Inner>,
    key: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        lock(&self.inner).inflight.remove(&self.key);
    }
}

fn find_path(waits: &HashMap<String, Vec<String>>, from: &str, to: &str) -> Option<Vec<String>> {
    fn dfs(
        waits: &HashMap<String, Vec<String>>,
        at: &str,
        to: &str,
        seen: &mut Vec<String>,
        path: &mut Vec<String>,
    ) -> bool {
        path.push(at.to_string());
        if at == to {
            return true;
        }
        if !seen.iter().any(|s| s == at) {
            seen.push(at.to_string());
            if let Some(children) = waits.get(at) {
                for c in children {
                    if dfs(waits, c, to, seen, path) {
                        return true;
                    }
                }
            }
        }
        path.pop();
        false
    }
    let mut path = Vec::new();
    dfs(waits, from, to, &mut Vec::new(), &mut path).then_some(path)
}

enum Role {
    Hit(EvalOut),
    Follower(broadcast::Receiver<Outcome>),
    Leader(broadcast::Sender<Outcome>),
}

fn eval_inner(inner: Arc<Inner>, key: String, epoch: u64, parent: Option<String>) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        // Register the wait-for edge and detect cycles atomically.
        let _edge = match parent {
            Some(p) => {
                let mut st = lock(&inner);
                if let Some(path) = find_path(&st.waits, &key, &p) {
                    let mut cycle = vec![p];
                    cycle.extend(path);
                    return Err(DiceError::Cycle(cycle));
                }
                st.waits.entry(p.clone()).or_default().push(key.clone());
                drop(st);
                Some(EdgeGuard {
                    inner: inner.clone(),
                    parent: p,
                    child: key.clone(),
                })
            }
            None => None,
        };

        let role = {
            let mut st = lock(&inner);
            let hit = st.nodes.get(&key).filter(|n| n.is_input || n.verified_at >= epoch);
            if let Some(n) = hit {
                if !n.is_input {
                    inner.cache_hits.fetch_add(1, Ordering::Relaxed);
                }
                Role::Hit(EvalOut {
                    payload: n.payload.clone(),
                    changed_at: n.changed_at,
                })
            } else if let Some(tx) = st.inflight.get(&key) {
                Role::Follower(tx.subscribe())
            } else {
                let (tx, _rx) = broadcast::channel(1);
                st.inflight.insert(key.clone(), tx.clone());
                Role::Leader(tx)
            }
        };

        match role {
            Role::Hit(out) => Ok(out),
            Role::Follower(mut rx) => {
                inner.coalesced.fetch_add(1, Ordering::Relaxed);
                rx.recv().await.unwrap_or_else(|_| Err(DiceError::EvalFailed(format!("leader of {key} dropped"))))
            }
            Role::Leader(tx) => {
                let guard = InflightGuard {
                    inner: inner.clone(),
                    key: key.clone(),
                };
                let result = resolve(&inner, &key, epoch).await;
                drop(guard);
                let _ = tx.send(result.clone());
                result
            }
        }
    })
}

async fn resolve(inner: &Arc<Inner>, key: &str, epoch: u64) -> Outcome {
    struct Old {
        deps: Vec<String>,
        verified_at: u64,
        changed_at: u64,
        value_hash: String,
        payload: Arc<Vec<u8>>,
    }
    let old = lock(inner).nodes.get(key).map(|n| Old {
        deps: n.deps.clone(),
        verified_at: n.verified_at,
        changed_at: n.changed_at,
        value_hash: n.value_hash.clone(),
        payload: n.payload.clone(),
    });
    let compute = inner.computes.read().unwrap_or_else(PoisonError::into_inner).get(key).cloned();

    if let Some(old) = &old {
        // Re-verify deps: if none changed after we were last verified, skip recompute.
        let mut unchanged = compute.is_some() || old.deps.is_empty();
        if compute.is_some() {
            for dep in &old.deps {
                match eval_inner(inner.clone(), dep.clone(), epoch, Some(key.to_string())).await {
                    Ok(o) if o.changed_at <= old.verified_at => {}
                    Err(e @ DiceError::Cycle(_)) => return Err(e),
                    _ => {
                        unchanged = false;
                        break;
                    }
                }
            }
        }
        if unchanged {
            inner.cache_hits.fetch_add(1, Ordering::Relaxed);
            if let Some(n) = lock(inner).nodes.get_mut(key) {
                n.verified_at = n.verified_at.max(epoch);
            }
            return Ok(EvalOut {
                payload: old.payload.clone(),
                changed_at: old.changed_at,
            });
        }
    }

    let Some(compute) = compute else {
        return Err(DiceError::MissingInput(key.to_string()));
    };
    let ctx = DiceCtx {
        inner: inner.clone(),
        key: key.to_string(),
        epoch,
        deps: Arc::new(Mutex::new(Vec::new())),
    };
    let deps_cell = ctx.deps.clone();
    inner.computations.fetch_add(1, Ordering::Relaxed);
    let payload = Arc::new(compute(ctx).await?);
    let deps = deps_cell.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let value_hash = hash_bytes(&payload);

    let unchanged = old.as_ref().is_some_and(|o| o.value_hash == value_hash);
    let changed_at = match &old {
        Some(o) if unchanged => o.changed_at,
        _ => epoch,
    };
    if unchanged {
        inner.early_cutoff_skips.fetch_add(1, Ordering::Relaxed);
    }
    let mut st = lock(inner);
    let verified_at = st.nodes.get(key).map_or(epoch, |n| n.verified_at.max(epoch));
    st.nodes.insert(key.to_string(), NodeRec {
        value_hash,
        verified_at,
        changed_at,
        deps,
        payload: payload.clone(),
        is_input: false,
    });
    Ok(EvalOut { payload, changed_at })
}

impl DiceEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current epoch.
    pub fn epoch(&self) -> u64 {
        lock(&self.inner).epoch
    }

    /// Register (or replace) the compute function of a derived key.
    pub fn register_compute<F, Fut>(&self, key: &DiceKey, f: F)
    where
        F: Fn(DiceCtx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<u8>, DiceError>> + Send + 'static,
    {
        let boxed: Arc<ComputeFn> = Arc::new(move |ctx| Box::pin(f(ctx)));
        self.inner.computes.write().unwrap_or_else(PoisonError::into_inner).insert(key.id(), boxed);
    }

    /// Set input values. The epoch is bumped (once) only if some input's BLAKE3
    /// digest actually differs from the stored one.
    pub fn commit_changes(&self, inputs: Vec<(DiceKey, Vec<u8>)>) -> CommitReport {
        let mut st = lock(&self.inner);
        let mut changed = Vec::new();
        let mut pending = Vec::new();
        for (key, bytes) in inputs {
            let hash = hash_bytes(&bytes);
            let same = st.nodes.get(&key.id()).is_some_and(|n| n.is_input && n.value_hash == hash);
            if !same {
                pending.push((key.id(), hash, bytes));
                changed.push(key);
            }
        }
        if !pending.is_empty() {
            st.epoch += 1;
            let epoch = st.epoch;
            for (id, value_hash, bytes) in pending {
                st.nodes.insert(id, NodeRec {
                    value_hash,
                    verified_at: epoch,
                    changed_at: epoch,
                    deps: Vec::new(),
                    payload: Arc::new(bytes),
                    is_input: true,
                });
            }
        }
        CommitReport {
            epoch: st.epoch,
            changed,
        }
    }

    /// Evaluate `key` at the current epoch.
    pub async fn eval(&self, key: &DiceKey) -> Result<Arc<Vec<u8>>, DiceError> {
        let epoch = self.epoch();
        eval_inner(self.inner.clone(), key.id(), epoch, None).await.map(|o| o.payload)
    }

    /// Evaluate a batch of independent `keys` concurrently using a bounded worker pool
    /// (`1..=MAX_PARALLEL_BATCH_CONCURRENCY`), preserving exact caller input order.
    ///
    /// Shared sub-dependencies across keys automatically coalesce via DICE singleflight
    /// and epoch caching without redundant computation.
    pub async fn eval_batch_parallel(
        &self,
        keys: &[DiceKey],
        max_concurrency: usize,
    ) -> Result<Vec<Arc<Vec<u8>>>, DiceError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let concurrency = max_concurrency.clamp(1, MAX_PARALLEL_BATCH_CONCURRENCY).min(keys.len());
        let epoch = self.epoch();
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::with_capacity(keys.len());

        for key in keys {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| DiceError::EvalFailed("parallel batch semaphore closed".into()))?;
            let inner = self.inner.clone();
            let id = key.id();
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                eval_inner(inner, id, epoch, None).await.map(|o| o.payload)
            }));
        }

        let mut results = Vec::with_capacity(keys.len());
        for handle in handles {
            let outcome =
                handle.await.map_err(|e| DiceError::EvalFailed(format!("parallel batch task failed: {e}")))?;
            results.push(outcome?);
        }
        Ok(results)
    }

    /// Walk recorded dependency edges from `key` and return every transitively
    /// reachable `file:<path>` input node mapped to its canonical `blake3:<64-hex>` digest.
    pub fn transitive_file_deps(&self, key: &DiceKey) -> BTreeMap<PathBuf, String> {
        let st = lock(&self.inner);
        let mut file_deps = BTreeMap::new();
        let mut visited = BTreeSet::new();
        let mut stack = vec![key.id()];

        while let Some(id) = stack.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            let Some(rec) = st.nodes.get(&id) else {
                continue;
            };
            if let Some(raw_path) = id.strip_prefix("file:") {
                file_deps.insert(PathBuf::from(raw_path), rec.value_hash.clone());
            }
            for dep in &rec.deps {
                if !visited.contains(dep) {
                    stack.push(dep.clone());
                }
            }
        }
        file_deps
    }

    /// Evaluate `key` backed by a persistent L2 [`PersistentDepGraphCache`].
    ///
    /// Returns `(payload, true)` on a verified L2 disk cache hit (without running
    /// the compute function), or `(payload, false)` after running `self.eval(key)`
    /// and atomically persisting the transitive file dependency graph.
    pub async fn eval_with_persistent_cache(
        &self,
        key: &DiceKey,
        entry_file: &Path,
        attr: Option<&str>,
        target_key: &str,
        cache: &PersistentDepGraphCache,
        shared_digests: Option<&SharedFileDigestCache>,
    ) -> Result<(Arc<Vec<u8>>, bool), DiceError> {
        if let DepGraphLookup::Hit(hit) = cache.lookup_verified(target_key, shared_digests) {
            return Ok((Arc::new(hit.payload), true));
        }

        let payload = self.eval(key).await?;
        let file_deps = self.transitive_file_deps(key);
        if !file_deps.is_empty() {
            // Canonicalize recorded paths and verify no mid-eval race mutated disk state.
            let mut canonical_deps = BTreeMap::new();
            let mut stable = true;
            let max_dep_bytes = cache.config().max_dep_file_bytes;
            let reject_symlinks = cache.config().reject_symlink_sources;
            for (path, expected_hash) in file_deps {
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    stable = false;
                    break;
                };
                let Ok(current) = crate::file_tracker::read_bounded(&canonical, max_dep_bytes, reject_symlinks) else {
                    stable = false;
                    break;
                };
                if hash_bytes(&current) != expected_hash {
                    stable = false;
                    break;
                }
                canonical_deps.insert(canonical, expected_hash);
            }
            if stable && !canonical_deps.is_empty() {
                let canonical_entry = std::fs::canonicalize(entry_file).unwrap_or_else(|_| entry_file.to_path_buf());
                let _ = cache.store(&canonical_entry, attr, target_key, canonical_deps, payload.as_ref().clone());
            }
        }
        Ok((payload, false))
    }

    /// Snapshot of a node, if present.
    pub fn snapshot(&self, key: &DiceKey) -> Option<NodeSnapshot> {
        let id = key.id();
        lock(&self.inner).nodes.get(&id).map(|n| NodeSnapshot {
            key: id,
            value_hash: n.value_hash.clone(),
            verified_at_epoch: n.verified_at,
            changed_at_epoch: n.changed_at,
            deps: n.deps.clone(),
            payload: n.payload.as_ref().clone(),
        })
    }

    pub fn stats(&self) -> DiceStats {
        let st = lock(&self.inner);
        DiceStats {
            epoch: st.epoch,
            total_nodes: st.nodes.len() as u64,
            computations: self.inner.computations.load(Ordering::Relaxed),
            cache_hits: self.inner.cache_hits.load(Ordering::Relaxed),
            early_cutoff_skips: self.inner.early_cutoff_skips.load(Ordering::Relaxed),
            singleflight_coalesced: self.inner.coalesced.load(Ordering::Relaxed),
        }
    }

    /// Build a fleet receipt for an already-evaluated node.
    pub fn receipt(&self, key: &DiceKey, sandbox_profile_hash: &str) -> Option<DiceMeshReceipt> {
        self.snapshot(key).map(|s| DiceMeshReceipt {
            schema: DICE_NODE_SCHEMA.to_string(),
            key: s.key,
            value_hash: s.value_hash,
            sandbox_profile_hash: sandbox_profile_hash.to_string(),
            payload: s.payload,
        })
    }
}

mod hex_bytes {
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;
    use serde::de::Error;

    pub fn serialize<S: Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(b.len() * 2);
        for x in b {
            out.push_str(&format!("{x:02x}"));
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        if !s.len().is_multiple_of(2) || !s.is_ascii() {
            return Err(D::Error::custom("invalid hex payload"));
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(D::Error::custom))
            .collect()
    }
}

/// Fleet DICE node receipt exchanged over the eval-cache mesh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiceMeshReceipt {
    pub schema: String,
    pub key: String,
    pub value_hash: String,
    pub sandbox_profile_hash: String,
    #[serde(with = "hex_bytes")]
    pub payload: Vec<u8>,
}

impl DiceMeshReceipt {
    /// Build a receipt for `payload` (computes `value_hash`).
    pub fn new(key: &str, sandbox_profile_hash: &str, payload: Vec<u8>) -> Self {
        Self {
            schema: DICE_NODE_SCHEMA.to_string(),
            key: key.to_string(),
            value_hash: hash_bytes(&payload),
            sandbox_profile_hash: sandbox_profile_hash.to_string(),
            payload,
        }
    }

    pub fn encode_for_eval_cache_mesh(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Decode and verify; fails closed on any schema/format/BLAKE3 mismatch.
    pub fn verify_from_eval_cache_mesh(bytes: &[u8]) -> Result<Self, DiceError> {
        let r: Self =
            serde_json::from_slice(bytes).map_err(|e| DiceError::EvalFailed(format!("receipt decode: {e}")))?;
        if r.schema != DICE_NODE_SCHEMA {
            return Err(DiceError::EvalFailed(format!("receipt schema mismatch: {}", r.schema)));
        }
        if !is_valid_hash(&r.value_hash) || !is_valid_hash(&r.sandbox_profile_hash) {
            return Err(DiceError::EvalFailed("receipt hash malformed".into()));
        }
        if hash_bytes(&r.payload) != r.value_hash {
            return Err(DiceError::EvalFailed(format!("receipt payload hash mismatch for {}", r.key)));
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn file(n: &str) -> DiceKey {
        DiceKey::FileContent(PathBuf::from(n))
    }

    fn counter() -> Arc<AtomicU64> {
        Arc::new(AtomicU64::new(0))
    }

    #[tokio::test]
    async fn early_cutoff_comment_edit_skips_downstream_compile() {
        let engine = DiceEngine::new();
        let src = file("main.src");
        let parse = DiceKey::EvalNode("parse".into());
        let compile = DiceKey::ActionNode("compile".into());
        let (parses, compiles) = (counter(), counter());

        let (p, s) = (parses.clone(), src.clone());
        engine.register_compute(&parse, move |ctx| {
            let (p, s) = (p.clone(), s.clone());
            async move {
                p.fetch_add(1, Ordering::SeqCst);
                let text = ctx.eval(&s).await?;
                // "AST" = source with comment lines stripped.
                let ast: Vec<&str> = std::str::from_utf8(&text)
                    .map_err(|e| DiceError::EvalFailed(e.to_string()))?
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .collect();
                Ok(ast.join("\n").into_bytes())
            }
        });
        let (c, pk) = (compiles.clone(), parse.clone());
        engine.register_compute(&compile, move |ctx| {
            let (c, pk) = (c.clone(), pk.clone());
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                let ast = ctx.eval(&pk).await?;
                let mut out = b"obj:".to_vec();
                out.extend_from_slice(&ast);
                Ok(out)
            }
        });

        engine.commit_changes(vec![(src.clone(), b"// v1\nfn main(){}".to_vec())]);
        engine.eval(&compile).await.unwrap();
        assert_eq!((parses.load(Ordering::SeqCst), compiles.load(Ordering::SeqCst)), (1, 1));
        let compile_changed = engine.snapshot(&compile).unwrap().changed_at_epoch;

        // Comment-only edit.
        let rep = engine.commit_changes(vec![(src.clone(), b"// v2 edited\nfn main(){}".to_vec())]);
        assert_eq!(rep.epoch, 2);
        engine.eval(&compile).await.unwrap();
        assert_eq!(parses.load(Ordering::SeqCst), 2, "parser re-runs");
        assert_eq!(compiles.load(Ordering::SeqCst), 1, "compile must not re-run");
        let st = engine.stats();
        assert_eq!(st.early_cutoff_skips, 1);
        assert!(st.cache_hits >= 1);
        let snap = engine.snapshot(&compile).unwrap();
        assert_eq!(snap.changed_at_epoch, compile_changed);
        assert_eq!(snap.verified_at_epoch, 2);
        assert!(snap.value_hash.starts_with("blake3:") && snap.value_hash.len() == 71);
        assert_eq!(engine.snapshot(&parse).unwrap().changed_at_epoch, 1);

        // Real semantic edit re-runs both.
        engine.commit_changes(vec![(src, b"fn main(){ 1 }".to_vec())]);
        engine.eval(&compile).await.unwrap();
        assert_eq!((parses.load(Ordering::SeqCst), compiles.load(Ordering::SeqCst)), (3, 2));
    }

    #[tokio::test]
    async fn identical_commit_does_not_bump_epoch_and_all_hits() {
        let engine = DiceEngine::new();
        let src = file("a");
        let node = DiceKey::EvalNode("n".into());
        let runs = counter();
        let (r, s) = (runs.clone(), src.clone());
        engine.register_compute(&node, move |ctx| {
            let (r, s) = (r.clone(), s.clone());
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(ctx.eval(&s).await?.as_ref().clone())
            }
        });
        assert_eq!(engine.commit_changes(vec![(src.clone(), b"x".to_vec())]).epoch, 1);
        engine.eval(&node).await.unwrap();
        let rep = engine.commit_changes(vec![(src, b"x".to_vec())]);
        assert_eq!((rep.epoch, rep.changed.len()), (1, 0));
        engine.eval(&node).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(engine.stats().cache_hits, 1);
    }

    #[tokio::test]
    async fn cycle_a_b_a_is_detected() {
        let engine = DiceEngine::new();
        let a = DiceKey::EvalNode("A".into());
        let b = DiceKey::EvalNode("B".into());
        let (bk, ak) = (b.clone(), a.clone());
        engine.register_compute(&a, move |ctx| {
            let bk = bk.clone();
            async move { Ok(ctx.eval(&bk).await?.as_ref().clone()) }
        });
        engine.register_compute(&b, move |ctx| {
            let ak = ak.clone();
            async move { Ok(ctx.eval(&ak).await?.as_ref().clone()) }
        });
        match engine.eval(&a).await {
            Err(DiceError::Cycle(path)) => {
                assert_eq!(path.first(), path.last());
                assert!(path.contains(&"eval:A".to_string()) && path.contains(&"eval:B".to_string()));
            }
            other => panic!("expected cycle, got {other:?}"),
        }
        // Self cycle.
        let s = DiceKey::EvalNode("S".into());
        let sk = s.clone();
        engine.register_compute(&s, move |ctx| {
            let sk = sk.clone();
            async move { Ok(ctx.eval(&sk).await?.as_ref().clone()) }
        });
        assert!(matches!(engine.eval(&s).await, Err(DiceError::Cycle(_))));
    }

    #[tokio::test]
    async fn missing_input_is_an_error() {
        let engine = DiceEngine::new();
        assert!(matches!(engine.eval(&file("nope")).await, Err(DiceError::MissingInput(_))));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn singleflight_coalesces_sixteen_concurrent_evals() {
        let engine = DiceEngine::new();
        let slow = DiceKey::EvalNode("slow".into());
        let runs = counter();
        let r = runs.clone();
        engine.register_compute(&slow, move |_ctx| {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(b"done".to_vec())
            }
        });
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let (e, k) = (engine.clone(), slow.clone());
            tasks.push(tokio::spawn(async move { e.eval(&k).await }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().unwrap().as_slice(), b"done");
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let st = engine.stats();
        assert_eq!(st.computations, 1);
        assert!(st.singleflight_coalesced >= 1 && st.singleflight_coalesced <= 15);
        assert_eq!(st.singleflight_coalesced + st.cache_hits, 15);
    }

    #[tokio::test]
    async fn failed_compute_is_not_cached() {
        let engine = DiceEngine::new();
        let k = DiceKey::EvalNode("flaky".into());
        let runs = counter();
        let r = runs.clone();
        engine.register_compute(&k, move |_| {
            let r = r.clone();
            async move {
                if r.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(DiceError::EvalFailed("boom".into()))
                } else {
                    Ok(b"ok".to_vec())
                }
            }
        });
        assert_eq!(engine.eval(&k).await, Err(DiceError::EvalFailed("boom".into())));
        assert_eq!(engine.eval(&k).await.unwrap().as_slice(), b"ok");
    }

    #[test]
    fn mesh_receipt_roundtrip_and_tamper_rejection() {
        let sandbox = hash_bytes(b"profile");
        let r = DiceMeshReceipt::new("eval:x", &sandbox, b"payload".to_vec());
        let wire = r.encode_for_eval_cache_mesh();
        assert_eq!(DiceMeshReceipt::verify_from_eval_cache_mesh(&wire).unwrap(), r);

        let mut bad = r.clone();
        bad.payload = b"payloaD".to_vec();
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(&bad.encode_for_eval_cache_mesh()).is_err());
        let mut bad = r.clone();
        bad.schema = "mantle.dice-node.v2".into();
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(&bad.encode_for_eval_cache_mesh()).is_err());
        let mut bad = r.clone();
        bad.value_hash = "blake3:zz".into();
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(&bad.encode_for_eval_cache_mesh()).is_err());
        let mut bad = r;
        bad.sandbox_profile_hash = "nothash".into();
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(&bad.encode_for_eval_cache_mesh()).is_err());
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(b"garbage").is_err());
    }

    #[tokio::test]
    async fn engine_receipt_matches_snapshot() {
        let engine = DiceEngine::new();
        let k = DiceKey::EvalNode("r".into());
        engine.register_compute(&k, |_| async { Ok(b"v".to_vec()) });
        engine.eval(&k).await.unwrap();
        let r = engine.receipt(&k, &hash_bytes(b"sb")).unwrap();
        assert!(DiceMeshReceipt::verify_from_eval_cache_mesh(&r.encode_for_eval_cache_mesh()).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn eval_batch_parallel_matches_sequential_and_shares_common_dep() {
        let engine = DiceEngine::new();
        let shared = DiceKey::EvalNode("shared-import".into());
        let shared_runs = counter();
        let sr = shared_runs.clone();
        engine.register_compute(&shared, move |_| {
            let sr = sr.clone();
            async move {
                sr.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(b"common-v1".to_vec())
            }
        });

        let mut keys = Vec::new();
        for idx in 0..12_usize {
            let k = DiceKey::EvalNode(format!("target-{idx:02}"));
            let s = shared.clone();
            engine.register_compute(&k, move |ctx| {
                let s = s.clone();
                async move {
                    let base = ctx.eval(&s).await?;
                    Ok(format!("{}:{idx}", std::str::from_utf8(&base).unwrap()).into_bytes())
                }
            });
            keys.push(k);
        }

        // Parallel batch in non-sorted order preserves exact caller order.
        let reversed: Vec<DiceKey> = keys.iter().rev().cloned().collect();
        let par_out = engine.eval_batch_parallel(&reversed, 4).await.unwrap();
        assert_eq!(par_out.len(), reversed.len());
        assert_eq!(shared_runs.load(Ordering::SeqCst), 1, "shared import must compute once");

        // Compare byte-for-byte with fresh sequential evaluation.
        let seq_engine = DiceEngine::new();
        seq_engine.register_compute(&shared, |_| async { Ok(b"common-v1".to_vec()) });
        for idx in 0..12_usize {
            let k = DiceKey::EvalNode(format!("target-{idx:02}"));
            let s = shared.clone();
            seq_engine.register_compute(&k, move |ctx| {
                let s = s.clone();
                async move {
                    let base = ctx.eval(&s).await?;
                    Ok(format!("{}:{idx}", std::str::from_utf8(&base).unwrap()).into_bytes())
                }
            });
        }
        for (i, k) in reversed.iter().enumerate() {
            let seq = seq_engine.eval(k).await.unwrap();
            assert_eq!(par_out[i], seq, "mismatch at batch index {i}");
        }
    }

    #[tokio::test]
    async fn eval_with_persistent_cache_hits_across_fresh_engines_and_invalidates_on_leaf_edit() {
        use crate::file_tracker::FileTracker;
        use crate::persistent_cache::DepGraphCacheConfig;

        let src_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let entry = src_dir.path().join("entry.ncl");
        std::fs::write(&leaf, "v1").unwrap();
        std::fs::write(&entry, "entry").unwrap();

        let register_graph = |engine: &DiceEngine, runs: Arc<AtomicU64>| -> DiceKey {
            let mut tracker = FileTracker::new(engine.clone());
            let k_leaf = tracker.track(&leaf).unwrap();
            let k_entry = tracker.track(&entry).unwrap();
            let k_mid = DiceKey::EvalNode("mid".into());
            let k_top = DiceKey::EvalNode("top".into());

            let kl = k_leaf.clone();
            engine.register_compute(&k_mid, move |ctx| {
                let kl = kl.clone();
                async move {
                    let b = ctx.eval(&kl).await?;
                    Ok(format!("mid:{}", std::str::from_utf8(&b).unwrap()).into_bytes())
                }
            });
            let (km, ke, r) = (k_mid.clone(), k_entry.clone(), runs);
            engine.register_compute(&k_top, move |ctx| {
                let (km, ke, r) = (km.clone(), ke.clone(), r.clone());
                async move {
                    r.fetch_add(1, Ordering::SeqCst);
                    let m = ctx.eval(&km).await?;
                    let e = ctx.eval(&ke).await?;
                    Ok(format!("{}|{}", std::str::from_utf8(&e).unwrap(), std::str::from_utf8(&m).unwrap())
                        .into_bytes())
                }
            });
            k_top
        };

        let cache = PersistentDepGraphCache::open(cache_dir.path(), DepGraphCacheConfig::default()).unwrap();

        // 1. Cold engine runs compute once and persists dep graph.
        let runs1 = counter();
        let e1 = DiceEngine::new();
        let top1 = register_graph(&e1, runs1.clone());
        let (v1, hit1) = e1.eval_with_persistent_cache(&top1, &entry, None, "top:entry", &cache, None).await.unwrap();
        assert!(!hit1);
        assert_eq!(v1.as_slice(), b"entry|mid:v1");
        assert_eq!(runs1.load(Ordering::SeqCst), 1);

        // 2. Fresh engine instance hits L2 disk cache with 0 compute runs!
        let runs2 = counter();
        let e2 = DiceEngine::new();
        let top2 = register_graph(&e2, runs2.clone());
        let (v2, hit2) = e2.eval_with_persistent_cache(&top2, &entry, None, "top:entry", &cache, None).await.unwrap();
        assert!(hit2, "fresh engine must hit persistent L2 cache");
        assert_eq!(v2.as_slice(), b"entry|mid:v1");
        assert_eq!(runs2.load(Ordering::SeqCst), 0);

        // 3. Edit leaf file -> fresh engine immediately invalidates and recomputes!
        std::fs::write(&leaf, "v2").unwrap();
        let runs3 = counter();
        let e3 = DiceEngine::new();
        let top3 = register_graph(&e3, runs3.clone());
        let (v3, hit3) = e3.eval_with_persistent_cache(&top3, &entry, None, "top:entry", &cache, None).await.unwrap();
        assert!(!hit3, "leaf edit must invalidate persistent L2 cache");
        assert_eq!(v3.as_slice(), b"entry|mid:v2");
        assert_eq!(runs3.load(Ordering::SeqCst), 1);
    }
}
