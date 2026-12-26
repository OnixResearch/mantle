//! mrustc 0.12 package policy. Original Cargo.lock is deliberately not an oracle:
//! main.cpp selects ResolveDependencies_Cargo and leaves its lock reader disabled.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io::Read;

use sha2::Digest;
use sha2::Sha256;
pub(crate) use source::Edge;
pub(crate) use source::Key;
pub(crate) use source::Package;
pub(crate) use source::Sources;
pub(crate) use source::Topology;
pub(crate) use source::directory;
pub(crate) use source::normalize;
pub(crate) use source::strings;
pub(crate) use source::table;

use crate::errors::RunError;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_rust_programs::resolve as source;
fn error(s: impl Into<String>) -> RunError {
    RunError::Build(format!("original minicargo resolution: {}", s.into()))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    numbers: [u64; 3],
    patch_set: bool,
}
impl Version {
    fn parse(text: &str) -> Result<Self, RunError> {
        let number = text.split(['+', '-']).next().unwrap_or(text);
        let mut numbers = [0; 3];
        let parts = number.split('.').collect::<Vec<_>>();
        if parts.len() > 3 {
            return Err(error("invalid original version"));
        }
        for (i, n) in parts.iter().enumerate() {
            numbers[i] = n.parse().map_err(|_| error(format!("invalid original version {text}")))?;
        }
        Ok(Self {
            numbers,
            patch_set: parts.len() == 3,
        })
    }
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.numbers[..2].cmp(&other.numbers[..2]).then_with(|| {
            if self.patch_set && other.patch_set {
                self.numbers[2].cmp(&other.numbers[2])
            } else {
                std::cmp::Ordering::Equal
            }
        })
    }
    fn previous(&self) -> Self {
        if self.numbers[0] == 0 {
            self.clone()
        } else {
            Self {
                numbers: [self.numbers[0], self.numbers[1], 0],
                patch_set: true,
            }
        }
    }
    fn next_minor(&self) -> Self {
        Self {
            numbers: [self.numbers[0], self.numbers[1] + 1, 0],
            patch_set: false,
        }
    }
    fn next_breaking(&self) -> Self {
        if self.numbers[0] == 0 {
            self.next_minor()
        } else {
            Self {
                numbers: [self.numbers[0] + 1, 0, 0],
                patch_set: false,
            }
        }
    }
    fn family(&self) -> [u64; 2] {
        if self.numbers[0] == 0 {
            [0, self.numbers[1]]
        } else {
            [self.numbers[0], 0]
        }
    }
}
fn accepts(requirement: &str, version: &Version) -> Result<bool, RunError> {
    for clause in requirement.split(',') {
        let clause = clause.trim();
        if clause.is_empty() || clause == "*" {
            continue;
        }
        let (op, number) = [">=", "<=", ">", "<", "=", "~", "^"]
            .into_iter()
            .find_map(|op| clause.strip_prefix(op).map(|v| (op, v.trim())))
            .unwrap_or(("^", clause));
        let components = number.split('.').collect::<Vec<_>>();
        if components.iter().any(|c| matches!(*c, "*" | "x" | "X")) {
            for (i, n) in components.iter().take(3).enumerate() {
                if matches!(*n, "*" | "x" | "X") {
                    break;
                }
                if version.numbers[i] != n.parse::<u64>().map_err(|_| error("invalid wildcard requirement"))? {
                    return Ok(false);
                }
            }
            continue;
        }
        let lower = Version::parse(number)?;
        // manifest.h deliberately ignores prerelease/free text and compares a
        // patch only when BOTH operands have patch_set. Its ^/~ lower bound is
        // prev_compat, not Cargo's conventional lower bound; preserve that.
        let cmp = version.cmp(&lower);
        let is_good = match op {
            ">=" => cmp.is_ge(),
            "<=" => cmp.is_le(),
            ">" => cmp.is_gt(),
            "<" => cmp.is_lt(),
            "=" => cmp.is_eq(),
            "~" => {
                version.cmp(&lower.previous()).is_ge()
                    && version
                        .cmp(&if components.len() == 1 {
                            lower.next_breaking()
                        } else {
                            lower.next_minor()
                        })
                        .is_lt()
            }
            "^" => version.cmp(&lower.previous()).is_ge() && version.cmp(&lower.next_breaking()).is_lt(),
            _ => return Err(error("unknown original requirement operator")),
        };
        if !is_good {
            return Ok(false);
        }
    }
    Ok(true)
}

const MAX_CFG_ARGS: usize = 256;
const MAX_CFG_NODES: usize = 4_096;

enum CfgFrame<'a> {
    Eval(&'a str),
    CombineAll(usize),
    CombineAny(usize),
    CombineNot(usize),
}

fn split_cfg_args(inner: &str) -> Result<Vec<&str>, RunError> {
    let mut args = Vec::with_capacity(8);
    let mut depth = 0i32;
    let mut is_quoted = false;
    let mut start = 0;
    for (i, c) in inner.char_indices() {
        match c {
            '"' => is_quoted = !is_quoted,
            '(' if !is_quoted => depth += 1,
            ')' if !is_quoted => depth -= 1,
            ',' if !is_quoted && depth == 0 => {
                if args.len() >= MAX_CFG_ARGS {
                    return Err(error("original cfg argument bound exceeded"));
                }
                args.push(&inner[start..i]);
                start = i + 1;
            }
            _ => (),
        }
    }
    if !inner[start..].trim().is_empty() {
        if args.len() >= MAX_CFG_ARGS {
            return Err(error("original cfg argument bound exceeded"));
        }
        args.push(&inner[start..]);
    }
    Ok(args)
}

fn parse_cfg_group(text: &str) -> Option<(&'static str, &str)> {
    for name in ["cfg", "all", "any", "not"] {
        if let Some(inner) = text.strip_prefix(&format!("{name}(")).and_then(|s| s.strip_suffix(')')) {
            return Some((name, inner));
        }
    }
    None
}

fn eval_cfg_leaf(text: &str, features: &BTreeSet<String>) -> bool {
    if let Some((name, value)) = text.split_once('=') {
        let value = value.trim().trim_matches('"');
        return match name.trim() {
            "feature" => features.contains(value),
            "rust_compiler" => value == "mrustc",
            "target_arch" => value == "x86_64",
            "target_os" => value == "linux",
            "target_env" => value == "musl",
            "target_family" => value == "unix",
            "target_vendor" => value == "gnu" || value.is_empty(),
            "target_pointer_width" => value == "64",
            "target_endian" => value == "little",
            "target_abi" => value == "llvm",
            "target_has_atomic" => ["8", "16", "32", "64", "ptr", "cas"].contains(&value),
            "target_has_atomic_load_store" | "target_has_atomic_equal_alignment" => {
                ["8", "16", "32", "64", "ptr"].contains(&value)
            }
            _ => false,
        };
    }
    // target.cpp's original Linux cfgs include linux+unix; callback-only values
    // (feature and target_feature) aren't present in Cfg_Dump's queried table.
    matches!(text, "unix" | "linux" | "x86_64-unknown-linux-musl")
}

fn cfg(text: &str, features: &BTreeSet<String>) -> Result<bool, RunError> {
    let mut stack = Vec::with_capacity(16);
    let mut results = Vec::with_capacity(16);
    stack.push(CfgFrame::Eval(text));
    let mut steps = 0usize;
    while let Some(frame) = stack.pop() {
        steps += 1;
        if steps > MAX_CFG_NODES {
            return Err(error("original cfg expression exceeds node bound"));
        }
        match frame {
            CfgFrame::Eval(expr) => {
                let expr = expr.trim();
                let Some((name, inner)) = parse_cfg_group(expr) else {
                    if results.len() >= MAX_CFG_NODES {
                        return Err(error("original cfg result stack bound exceeded"));
                    }
                    results.push(eval_cfg_leaf(expr, features));
                    continue;
                };
                let args = split_cfg_args(inner)?;
                if stack.len().saturating_add(args.len()).saturating_add(1) > MAX_CFG_NODES {
                    return Err(error("original cfg stack bound exceeded"));
                }
                let combine = match name {
                    "any" => CfgFrame::CombineAny(args.len()),
                    "not" => CfgFrame::CombineNot(args.len()),
                    _ => CfgFrame::CombineAll(args.len()),
                };
                stack.push(combine);
                for arg in args.into_iter().rev() {
                    stack.push(CfgFrame::Eval(arg));
                }
            }
            CfgFrame::CombineAll(arg_count) | CfgFrame::CombineAny(arg_count) | CfgFrame::CombineNot(arg_count) => {
                let split_at = results
                    .len()
                    .checked_sub(arg_count)
                    .ok_or_else(|| error("malformed original cfg evaluation stack"))?;
                let mut vals = results.drain(split_at..);
                let is_satisfied = match frame {
                    CfgFrame::CombineNot(_) => {
                        let Some(is_inner) = vals.next() else {
                            return Err(error("invalid original not cfg"));
                        };
                        if vals.next().is_some() {
                            return Err(error("invalid original not cfg"));
                        }
                        !is_inner
                    }
                    CfgFrame::CombineAny(_) => vals.any(|is_true| is_true),
                    CfgFrame::CombineAll(_) => vals.all(|is_true| is_true),
                    CfgFrame::Eval(_) => return Err(error("invalid original cfg frame")),
                };
                drop(vals);
                if results.len() >= MAX_CFG_NODES {
                    return Err(error("original cfg result stack bound exceeded"));
                }
                results.push(is_satisfied);
            }
        }
    }
    results.pop().ok_or_else(|| error("empty original cfg evaluation"))
}

fn dep_tables(manifest: &toml::Value) -> Vec<(String, String, toml::Value)> {
    let mut total = 0usize;
    for kind in ["dependencies", "build-dependencies"] {
        if let Some(t) = table(manifest, kind) {
            total = total.saturating_add(t.len());
        }
    }
    if let Some(t) = table(manifest, "target") {
        for groups in t.values() {
            for kind in ["dependencies", "build-dependencies"] {
                if let Some(dep_table) = table(groups, kind) {
                    total = total.saturating_add(dep_table.len());
                }
            }
        }
    }
    let mut result = Vec::with_capacity(total);
    for kind in ["dependencies", "build-dependencies"] {
        if let Some(t) = table(manifest, kind) {
            for (name, v) in t {
                result.push((kind.into(), name.clone(), v.clone()));
            }
        }
    }
    if let Some(t) = table(manifest, "target") {
        for (target, groups) in t {
            for kind in ["dependencies", "build-dependencies"] {
                if let Some(t) = table(groups, kind) {
                    for (name, v) in t {
                        result.push((format!("target.{target}.{kind}"), name.clone(), v.clone()));
                    }
                }
            }
        }
    }
    result
}
fn inherited(s: &Sources, manifest: &str, alias: &str, value: &toml::Value) -> Result<(String, toml::Value), RunError> {
    let base = directory(manifest).to_string();
    if value.get("workspace").and_then(toml::Value::as_bool) != Some(true) {
        return Ok((base, value.clone()));
    }
    let (base, ws) = s.workspace(manifest).ok_or_else(|| error("missing original dependency workspace"))?;
    let mut result = ws
        .get("workspace")
        .and_then(|v| v.get("dependencies"))
        .and_then(|v| v.get(alias))
        .ok_or_else(|| error(format!("missing inherited edge {alias}")))?
        .clone();
    if let toml::Value::String(version) = result {
        result = toml::Value::Table(toml::map::Map::from_iter([("version".into(), toml::Value::String(version))]));
    }
    let target = result.as_table_mut().ok_or_else(|| error("invalid inherited dependency"))?;
    let mut features = strings(target.get("features"));
    features.extend(strings(value.get("features")));
    target.insert("features".into(), toml::Value::Array(features.into_iter().map(toml::Value::String).collect()));
    for field in ["optional", "default-features"] {
        if let Some(v) = value.get(field) {
            target.insert(field.into(), v.clone());
        }
    }
    Ok((base.into(), result))
}
fn patch_path(s: &Sources, owner: &str, name: &str, goal_workspace: Option<&str>) -> Result<Option<String>, RunError> {
    // Patches are owned by the workspace of the package being built. A
    // vendored crate's nearest workspace ancestor is the compiler workspace,
    // while its rustc-std-workspace aliases are patched by the goal workspace.
    let goal_patch = goal_workspace.and_then(|base| {
        s.manifests
            .get(&if base.is_empty() {
                "Cargo.toml".to_string()
            } else {
                format!("{base}/Cargo.toml")
            })
            .and_then(|w| w.get("patch")?.get("crates-io")?.get(name).map(|p| (base.to_string(), p)))
    });
    if let Some((base, p)) = goal_patch {
        let path = p.get("path").and_then(toml::Value::as_str).ok_or_else(|| error("non-source dependency patch"))?;
        return Ok(Some(format!("{}/Cargo.toml", normalize(&base, path)?)));
    }
    if let Some((base, p)) = s
        .workspace(owner)
        .and_then(|(base, w)| w.get("patch")?.get("crates-io")?.get(name).map(|p| (base, p)))
    {
        let path = p.get("path").and_then(toml::Value::as_str).ok_or_else(|| error("non-source dependency patch"))?;
        return Ok(Some(format!("{}/Cargo.toml", normalize(base, path)?)));
    }
    Ok(None)
}
#[derive(Clone)]
struct Pending {
    owner: String,
    alias: String,
    value: toml::Value,
}
type Causes = BTreeSet<u32>;

#[derive(Clone)]
struct ResolvedVersion {
    path: String,
    causes: Causes,
}

#[derive(Clone, Default)]
struct Selection {
    queue: VecDeque<Pending>,
    visited: BTreeSet<String>,
    edges: BTreeMap<(String, String), String>,
    resolved: BTreeMap<String, BTreeMap<Version, ResolvedVersion>>,
    /// Choices that introduced each manifest, including through path edges.
    causes: BTreeMap<String, Causes>,
}

struct Decision {
    dep: Pending,
    name: String,
    remaining: Vec<(Version, String)>,
    saved: Option<Selection>,
    failures: Causes,
}

struct Candidates {
    has_matching: bool,
    available: Vec<(Version, String)>,
    blocked: Causes,
}

struct VersionChoice<'a> {
    dep: &'a Pending,
    name: &'a str,
    candidate: (Version, String),
    causes: Causes,
}

const MAX_RESOLUTION_STEPS: u32 = 65_536;
const MAX_RESOLUTION_DECISIONS: usize = 4_096;
fn push(s: &Sources, state: &mut Selection, path: &str) -> Result<(), RunError> {
    if !state.visited.insert(path.into()) {
        return Ok(());
    }
    state.causes.entry(path.into()).or_default();
    let manifest = s.manifests.get(path).ok_or_else(|| {
        error(
            s.policy
                .get(&format!("invalid-manifest:{path}"))
                .map(|e| format!("selected original manifest {path}: {e}"))
                .unwrap_or_else(|| format!("missing original path {path}")),
        )
    })?;
    for (kind, alias, value) in dep_tables(manifest) {
        if let Some(rest) = kind.strip_prefix("target.") {
            let (predicate, _) = rest.rsplit_once('.').ok_or_else(|| error("invalid original target group"))?;
            if !cfg(predicate, &BTreeSet::new())? {
                continue;
            }
        }
        state.queue.push_back(Pending {
            owner: path.into(),
            alias,
            value,
        });
    }
    Ok(())
}
fn select_version(s: &Sources, state: &mut Selection, choice: VersionChoice<'_>) -> Result<(), RunError> {
    let VersionChoice {
        dep,
        name,
        candidate: (version, path),
        causes,
    } = choice;
    state.edges.insert((dep.owner.clone(), dep.alias.clone()), path.clone());
    state.causes.entry(path.clone()).or_insert_with(|| causes.clone());
    state.resolved.entry(name.into()).or_default().insert(version, ResolvedVersion {
        path: path.clone(),
        causes,
    });
    push(s, state, &path)
}

fn candidates(
    s: &Sources,
    state: &Selection,
    paths: &[&str],
    name: &str,
    requirement: &str,
) -> Result<Candidates, RunError> {
    let mut has_matching = false;
    let mut available = Vec::with_capacity(paths.len());
    let mut blocked = Causes::new();
    for path in paths {
        let version = Version::parse(
            s.manifests[*path]
                .get("package")
                .and_then(|p| p.get("version"))
                .and_then(toml::Value::as_str)
                .ok_or_else(|| error("original vendor lacks version"))?,
        )?;
        if !accepts(requirement, &version)? {
            continue;
        }
        has_matching = true;
        let conflict = state
            .resolved
            .get(name)
            .and_then(|versions| versions.iter().find(|(selected, _)| selected.family() == version.family()));
        if let Some((_, selected)) = conflict {
            blocked.extend(&selected.causes);
        } else {
            available.push((version, (*path).into()));
        }
    }
    available.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Candidates {
        has_matching,
        available,
        blocked,
    })
}

fn decision_level(decision_count: usize) -> Result<u32, RunError> {
    u32::try_from(decision_count)
        .map_err(|_| error("original decision stack overflow"))?
        .checked_add(1)
        .ok_or_else(|| error("original decision level overflow"))
}

fn backtrack(
    s: &Sources,
    state: &mut Selection,
    decisions: &mut Vec<Decision>,
    mut conflict: Causes,
) -> Result<bool, RunError> {
    while let Some(mut decision) = decisions.pop() {
        let level = decision_level(decisions.len())?;
        if !conflict.remove(&level) {
            continue;
        }
        decision.failures.extend(conflict);
        let Some(candidate) = decision.remaining.pop() else {
            conflict = decision.failures;
            continue;
        };
        *state = if decision.remaining.is_empty() {
            decision.saved.take().ok_or_else(|| error("missing saved selection snapshot"))?
        } else {
            decision.saved.as_ref().ok_or_else(|| error("missing saved selection snapshot"))?.clone()
        };
        select_version(s, state, VersionChoice {
            dep: &decision.dep,
            name: &decision.name,
            candidate,
            causes: Causes::from([level]),
        })?;
        if decisions.len() >= MAX_RESOLUTION_DECISIONS {
            return Err(error("original dependency resolver exceeded finite decision bound"));
        }
        decisions.push(decision);
        return Ok(true);
    }
    Ok(false)
}

fn vendor_catalog(s: &Sources) -> BTreeMap<&str, Vec<&str>> {
    let mut catalog = BTreeMap::<&str, Vec<&str>>::new();
    for (path, manifest) in &s.manifests {
        if !path.starts_with("vendor/") {
            continue;
        }
        if let Some(name) = manifest.get("package").and_then(|p| p.get("name")).and_then(toml::Value::as_str) {
            catalog.entry(name).or_default().push(path);
        }
    }
    catalog
}

fn reuse_version(state: &Selection, name: &str, requirement: &str) -> Result<Option<String>, RunError> {
    for (version, selected) in state.resolved.get(name).into_iter().flatten() {
        if accepts(requirement, version)? {
            return Ok(Some(selected.path.clone()));
        }
    }
    Ok(None)
}

fn record_decision(decisions: &mut Vec<Decision>, decision: Decision) -> Result<Causes, RunError> {
    if decisions.len() >= MAX_RESOLUTION_DECISIONS {
        return Err(error("original dependency resolver exceeded finite decision bound"));
    }
    let level = decision_level(decisions.len())?;
    decisions.push(decision);
    Ok(Causes::from([level]))
}

fn direct_dependency_path(
    s: &Sources,
    dep: &Pending,
    base: &str,
    value: &toml::Value,
    goal_workspace: Option<&str>,
) -> Result<Option<String>, RunError> {
    if let Some(path) = value.get("path").and_then(toml::Value::as_str) {
        return Ok(Some(format!("{}/Cargo.toml", normalize(base, path)?)));
    }
    let name = value.get("package").and_then(toml::Value::as_str).unwrap_or(&dep.alias);
    patch_path(s, &dep.owner, name, goal_workspace)
}

fn choose(
    s: &Sources,
    mut state: Selection,
    goal_workspace: Option<&str>,
    steps_max: u32,
) -> Result<Option<Selection>, RunError> {
    let catalog = vendor_catalog(s);
    let mut decisions = Vec::with_capacity(64);
    let mut steps = 0u32;
    while let Some(dep) = state.queue.pop_front() {
        if steps >= steps_max {
            return Err(error("original dependency resolver exceeded finite work bound"));
        }
        steps += 1;
        let (base, value) = inherited(s, &dep.owner, &dep.alias, &dep.value)?;
        let name = value.get("package").and_then(toml::Value::as_str).unwrap_or(&dep.alias);
        let mut causes = state.causes[&dep.owner].clone();
        if let Some(path) = direct_dependency_path(s, &dep, &base, &value, goal_workspace)? {
            state.edges.insert((dep.owner.clone(), dep.alias), path.clone());
            state.causes.entry(path.clone()).or_insert(causes);
            push(s, &mut state, &path)?;
            continue;
        }
        let requirement = value.as_str().or_else(|| value.get("version").and_then(toml::Value::as_str)).unwrap_or("*");
        if let Some(path) = reuse_version(&state, name, requirement)? {
            state.edges.insert((dep.owner.clone(), dep.alias), path);
            continue;
        }
        let Candidates {
            has_matching,
            mut available,
            blocked,
        } = candidates(s, &state, catalog.get(name).map_or(&[], Vec::as_slice), name, requirement)?;
        // Only a genuinely absent vendor version soft-fails (e.g. an optional
        // simd-adler32). A filtered version is a conflict, never a missing edge.
        if !has_matching {
            continue;
        }
        causes.extend(blocked);
        let Some(candidate) = available.pop() else {
            if !backtrack(s, &mut state, &mut decisions, causes)? {
                return Ok(None);
            }
            continue;
        };
        if !available.is_empty() {
            causes = record_decision(&mut decisions, Decision {
                dep: dep.clone(),
                name: name.into(),
                remaining: available,
                saved: Some(state.clone()),
                failures: causes,
            })?;
        }
        select_version(s, &mut state, VersionChoice {
            dep: &dep,
            name,
            candidate,
            causes,
        })?;
    }
    Ok(Some(state))
}
pub(crate) fn archive(request: &AuthoringRequest<'_>, source_id: &str) -> Result<std::path::PathBuf, RunError> {
    const ROUTE: &str = include_str!("../bootstrap/rust-source-musl-host-plan.ncl");
    let marker = format!("id = \"{source_id}\"");
    let pin = ROUTE
        .split(&marker)
        .nth(1)
        .and_then(|s| s.split("},").next())
        .and_then(|s| s.split("sha256_hex = \"").nth(1))
        .and_then(|s| s.split('"').next())
        .ok_or_else(|| error("source is not pinned by original route"))?;
    let root = request
        .source_roots
        .get(&SourceAuthorityRole::RustSourceArchiveSet)
        .ok_or_else(|| error("missing original source archive authority"))?;
    let mut pending = vec![root.clone()];
    let mut found = None;
    let mut count = 0;
    let mut buffer = [0u8; 65536];
    while let Some(path) = pending.pop() {
        count += 1;
        if count > 4096 {
            return Err(error("source authority entry bound exceeded"));
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| error(e.to_string()))?;
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path).map_err(|e| error(e.to_string()))? {
                pending.push(entry.map_err(|e| error(e.to_string()))?.path());
            }
        } else if metadata.is_file() {
            let mut file = std::fs::File::open(&path).map_err(|e| error(e.to_string()))?;
            let mut hash = Sha256::new();
            loop {
                let n = file.read(&mut buffer).map_err(|e| error(e.to_string()))?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            if format!("{:x}", hash.finalize()) == pin && found.replace(path).is_some() {
                return Err(error("duplicate authenticated original archive"));
            }
        }
    }
    found.ok_or_else(|| error(format!("original archive authority lacks {source_id} SHA256 {pin}")))
}

/// Source inventory sizes only: these are resource reservation hints, never
/// claims about an exact command count or a complete macro expansion bound.
#[derive(Default)]
pub(crate) struct ReservationHints {
    pub macro_sites: usize,
    pub native_files: usize,
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let c = bytes[start];
    let hash_start = if c == b'r' {
        start + 1
    } else if matches!(c, b'b' | b'c') && bytes.get(start + 1) == Some(&b'r') {
        start + 2
    } else {
        return None;
    };
    let mut quote = hash_start;
    while bytes.get(quote) == Some(&b'#') {
        quote += 1;
    }
    if bytes.get(quote) != Some(&b'"') {
        return None;
    }
    let hashes = quote - hash_start;
    let mut i = quote + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' && bytes.get(i + 1..i + 1 + hashes).is_some_and(|s| s.iter().all(|b| *b == b'#')) {
            return Some(i + 1 + hashes);
        }
        i += 1;
    }
    Some(i)
}

fn skip_string_literal(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if bytes[i] == b'"' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    i
}

fn skip_char_escape(bytes: &[u8], mut end: usize) -> usize {
    if bytes.get(end) == Some(&b'u') && bytes.get(end + 1) == Some(&b'{') {
        end += 2;
        while end < bytes.len() && bytes[end] != b'}' {
            end += 1;
        }
        return end + 1;
    }
    if bytes.get(end) == Some(&b'x') {
        return end + 3;
    }
    end + 1
}

fn utf8_byte_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first < 0xe0 {
        2
    } else if first < 0xf0 {
        3
    } else {
        4
    }
}

fn skip_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let mut end = start + 1;
    if bytes.get(end) == Some(&b'\\') {
        end = skip_char_escape(bytes, end + 1);
    } else if let Some(&first) = bytes.get(end) {
        end += utf8_byte_width(first);
    }
    if bytes.get(end) == Some(&b'\'') {
        Some(end + 1)
    } else {
        None
    }
}

fn skip_identifier(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] >= 0x80) {
        i += 1;
    }
    i
}

fn skip_opaque_token(bytes: &[u8], i: usize) -> Option<usize> {
    if let Some(next) = skip_raw_string(bytes, i) {
        return Some(next);
    }
    if bytes[i] == b'"' {
        return Some(skip_string_literal(bytes, i));
    }
    // A lifetime is not a character literal. Skip only a closed scalar or
    // escaped scalar; this also handles byte character literals.
    if bytes[i] == b'\'' {
        return skip_char_literal(bytes, i);
    }
    None
}

pub(crate) fn source_site_hint(source: &[u8]) -> usize {
    let mut i = 0;
    let mut sites = 0;
    let mut has_identifier = false;
    let mut has_attribute = false;
    while i < source.len() {
        let c = source[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if source[i..].starts_with(b"//") {
            while i < source.len() && source[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if source[i..].starts_with(b"/*") {
            i = skip_block_comment(source, i);
            continue;
        }
        // Raw string contents (including byte/C string prefixes) are opaque.
        if let Some(next) = skip_opaque_token(source, i) {
            i = next;
            has_identifier = false;
            has_attribute = false;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            i = skip_identifier(source, i);
            has_identifier = true;
            has_attribute = false;
            continue;
        }
        if c == b'#' {
            has_attribute = true;
            has_identifier = false;
        } else if c == b'!' && has_attribute {
            has_identifier = false;
        } else {
            if c == b'!' && has_identifier && source.get(i + 1) != Some(&b'=') {
                sites += 1;
            }
            if c == b'[' && has_attribute {
                sites += 1;
            }
            has_identifier = false;
            has_attribute = false;
        }
        i += 1;
    }
    sites
}

pub(crate) fn reservation_hints(
    request: &AuthoringRequest<'_>,
    sources: &Sources,
    selected: &BTreeSet<String>,
) -> Result<BTreeMap<String, ReservationHints>, RunError> {
    let path = archive(request, "rust-1.90.0")?;
    let mut archive =
        tar::Archive::new(flate2::read::GzDecoder::new(std::fs::File::open(path).map_err(|e| error(e.to_string()))?));
    let mut hints = BTreeMap::<String, ReservationHints>::new();
    let mut bytes = Vec::new();
    for entry in archive.entries().map_err(|e| error(e.to_string()))? {
        let mut entry = entry.map_err(|e| error(e.to_string()))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(|e| error(e.to_string()))?.to_string_lossy().into_owned();
        let Some(path) = path.strip_prefix("rustc-1.90.0-src/") else {
            continue;
        };
        let mut dir = directory(path);
        let owner = loop {
            let manifest = if dir.is_empty() {
                "Cargo.toml".to_string()
            } else {
                format!("{dir}/Cargo.toml")
            };
            if sources.members.contains(&manifest) {
                break Some(manifest);
            }
            if dir.is_empty() {
                break None;
            }
            dir = directory(dir);
        };
        let Some(owner) = owner.filter(|owner| selected.contains(owner)) else {
            continue;
        };
        let extension = path.rsplit('.').next().unwrap_or("");
        if extension == "rs" {
            bytes.clear();
            entry.read_to_end(&mut bytes).map_err(|e| error(e.to_string()))?;
            let hint = hints.entry(owner).or_default();
            hint.macro_sites = hint
                .macro_sites
                .checked_add(source_site_hint(&bytes))
                .ok_or_else(|| error("macro source-site reservation hint overflow"))?;
        } else if matches!(extension, "c" | "cc" | "cpp" | "cxx" | "c++" | "C" | "S" | "s" | "asm") {
            let hint = hints.entry(owner).or_default();
            hint.native_files = hint
                .native_files
                .checked_add(1)
                .ok_or_else(|| error("native source-file reservation hint overflow"))?;
        }
    }
    Ok(hints)
}

fn apply_manifest_overrides(s: &mut Sources) -> Result<(), RunError> {
    // Original minicargo parses only selected packages. Cargo's release source
    // intentionally contains invalid Cargo.toml test fixtures; retain their
    // diagnostics and reject one if selected, rather than parsing test data as
    // a build package or treating a lockfile as executable selection authority.
    // Match the cold selected driver_rlib source patch, preserving its exact
    // original dylib anchor rather than inventing a second manifest profile.
    let kinds = s
        .manifests
        .get_mut("compiler/rustc_driver/Cargo.toml")
        .and_then(|m| m.get_mut("lib"))
        .and_then(|lib| lib.get_mut("crate-type"))
        .ok_or_else(|| error("original driver manifest lacks selected crate type"))?;
    if kinds.as_array().map(|kinds| kinds.iter().map(toml::Value::as_str).collect::<Vec<_>>())
        != Some(vec![Some("dylib")])
    {
        return Err(error("original driver crate type differs from selected source patch anchor"));
    }
    *kinds = toml::Value::Array(vec![toml::Value::String("rlib".into())]);
    // Original --manifest-overrides rustc-1.90.0-overrides.toml, not a Cargo
    // compatibility invention: these are its complete two transformations.
    let core = s
        .manifests
        .get_mut("library/rustc-std-workspace-core/Cargo.toml")
        .ok_or_else(|| error("missing original workspace core"))?;
    let dependency = core
        .get_mut("dependencies")
        .and_then(|v| v.get_mut("compiler_builtins"))
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| error("missing original compiler_builtins edge"))?;
    let mut features = strings(dependency.get("features"));
    features.push("no-asm".into());
    dependency.insert("features".into(), toml::Value::Array(features.into_iter().map(toml::Value::String).collect()));
    let proc = s
        .manifests
        .get_mut("library/proc_macro/Cargo.toml")
        .and_then(|v| v.get_mut("dependencies"))
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| error("missing original proc_macro dependencies"))?;
    proc.remove("std");
    proc.remove("core");
    Ok(())
}

pub(crate) fn load(request: &AuthoringRequest<'_>) -> Result<Sources, RunError> {
    let path = archive(request, "rust-1.90.0")?;
    let mut archive =
        tar::Archive::new(flate2::read::GzDecoder::new(std::fs::File::open(path).map_err(|e| error(e.to_string()))?));
    let mut s = Sources {
        top: "rustc-1.90.0-src".into(),
        manifests: BTreeMap::new(),
        locks: BTreeMap::new(),
        members: BTreeSet::new(),
        policy: BTreeMap::new(),
    };
    for entry in archive.entries().map_err(|e| error(e.to_string()))? {
        let mut entry = entry.map_err(|e| error(e.to_string()))?;
        let path = entry.path().map_err(|e| error(e.to_string()))?.to_string_lossy().into_owned();
        let Some(path) = path.strip_prefix("rustc-1.90.0-src/") else {
            continue;
        };
        crate::source_built_recipe::relative(path, false)?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_symlink() || kind.is_hard_link()) {
            continue;
        }
        if !s.members.insert(path.into()) {
            return Err(error("duplicate original archive member"));
        }
        if path != "Cargo.toml" && !path.ends_with("/Cargo.toml") {
            continue;
        }
        if !kind.is_file() {
            return Err(error("nonregular original package manifest"));
        }
        if entry.size() > 4 * 1024 * 1024 {
            return Err(error("original manifest exceeds resource bound"));
        }
        let mut text = String::new();
        entry.read_to_string(&mut text).map_err(|e| error(e.to_string()))?;
        match text.parse::<toml::Value>() {
            Ok(value) => {
                s.manifests.insert(path.into(), value);
            }
            Err(e) => {
                s.policy.insert(format!("invalid-manifest:{path}"), e.to_string());
            }
        }
    }
    apply_manifest_overrides(&mut s)?;
    Ok(s)
}

fn rewrite_selected_edges(
    s: &Sources,
    local: &mut Sources,
    edges: BTreeMap<(String, String), String>,
) -> Result<(), RunError> {
    // Encode the resolver's own selected edges as source-path references. The
    // shared feature fixed point never consults an imported/frozen Cargo.lock.
    for ((owner, alias), path) in edges {
        let original = local.manifests[&owner].clone();
        let base = directory(&owner);
        for (kind, name, value) in dep_tables(&original) {
            if name != alias {
                continue;
            }
            let (_, mut value) = inherited(s, &owner, &name, &value)?;
            if let toml::Value::String(v) = value {
                value = toml::Value::Table(toml::map::Map::from_iter([("version".into(), toml::Value::String(v))]));
            }
            let table = value.as_table_mut().ok_or_else(|| error("invalid dependency"))?;
            let from = base.split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>();
            let to = directory(&path).split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>();
            let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
            let relative = std::iter::repeat_n("..", from.len() - shared)
                .chain(to[shared..].iter().copied())
                .collect::<Vec<_>>()
                .join("/");
            table.insert("path".into(), toml::Value::String(if relative.is_empty() { ".".into() } else { relative }));
            let mut dest = local.manifests.get_mut(&owner).ok_or_else(|| error("missing original owner manifest"))?;
            if let Some(rest) = kind.strip_prefix("target.") {
                let (predicate, group) = rest.rsplit_once('.').ok_or_else(|| error("invalid target group"))?;
                dest = dest
                    .get_mut("target")
                    .and_then(|v| v.get_mut(predicate))
                    .and_then(|v| v.get_mut(group))
                    .ok_or_else(|| error("missing source target group"))?;
            } else {
                dest = dest.get_mut(&kind).ok_or_else(|| error("missing source group"))?;
            }
            dest.as_table_mut().ok_or_else(|| error("non-table group"))?.insert(name, value);
        }
    }
    Ok(())
}

pub(crate) fn resolve(s: &Sources, goals: &[(&str, &[&str])], scripts: bool) -> Result<Topology, RunError> {
    let mut state = Selection::default();
    for (path, _) in goals {
        push(s, &mut state, path)?;
    }
    let goal_workspaces = goals
        .iter()
        .filter_map(|(path, _)| s.workspace(path).map(|(base, _)| base.to_string()))
        .collect::<BTreeSet<_>>();
    let goal_workspace = if goal_workspaces.len() == 1 {
        goal_workspaces.into_iter().next()
    } else {
        None
    };
    let selected = choose(s, state, goal_workspace.as_deref(), MAX_RESOLUTION_STEPS)?
        .ok_or_else(|| error("original version unification has no solution"))?;
    let mut local = Sources {
        top: s.top.clone(),
        manifests: s.manifests.clone(),
        locks: s.locks.clone(),
        members: s.members.clone(),
        policy: s.policy.clone(),
    };
    rewrite_selected_edges(s, &mut local, selected.edges)?;
    if !scripts {
        for manifest in local.manifests.values_mut() {
            if let Some(p) = manifest.get_mut("package").and_then(toml::Value::as_table_mut) {
                p.insert("build".into(), toml::Value::Boolean(false));
            }
        }
    }
    activate(&local, goals)
}

const MAX_ACTIVE_PACKAGES: usize = 4_096;
const MAX_TOPO_STACK: usize = 65_536;

struct ExpandedFeatures {
    active: BTreeSet<String>,
    forwarded: BTreeMap<String, BTreeSet<String>>,
}

enum TopoStep {
    Enter(Key),
    Exit(Key),
}

fn expand_features(
    manifest: &toml::Value,
    requested: BTreeSet<String>,
    all_deps: &[(String, String, toml::Value)],
) -> ExpandedFeatures {
    let mut active = requested;
    let mut forwarded: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut definitions = table(manifest, "features").cloned().unwrap_or_default();
    // manifest.cpp adds implicit dep:name entries for EVERY dependency,
    // including nonoptional dependencies and target/dev groups.
    for (_, alias, _) in all_deps {
        let mut values = strings(definitions.get(alias));
        values.push(format!("dep:{alias}"));
        definitions.insert(alias.clone(), toml::Value::Array(values.into_iter().map(toml::Value::String).collect()));
    }
    loop {
        let old = (active.clone(), forwarded.clone());
        for feature in active.clone() {
            for sub in strings(definitions.get(&feature)) {
                if let Some((dep, feat)) = sub.split_once('/') {
                    let (name, should_enable) = dep.strip_suffix('?').map_or((dep, true), |v| (v, false));
                    if should_enable {
                        active.insert(name.into());
                        active.insert(format!("dep:{name}"));
                    }
                    forwarded.entry(name.into()).or_default().insert(feat.into());
                } else {
                    active.insert(sub);
                }
            }
        }
        if old == (active.clone(), forwarded.clone()) {
            break;
        }
    }
    ExpandedFeatures { active, forwarded }
}

fn collect_active_edges(
    s: &Sources,
    p: &mut Package,
    all_deps: Vec<(String, String, toml::Value)>,
    expanded: &ExpandedFeatures,
) -> Result<Vec<(Key, Vec<String>, bool)>, RunError> {
    let mut queued = Vec::with_capacity(all_deps.len());
    for (kind, alias, original) in all_deps {
        let group = kind.rsplit('.').next().unwrap_or(&kind);
        if group == "build-dependencies" && p.script.is_none() {
            continue;
        }
        if let Some(rest) = kind.strip_prefix("target.") {
            let (predicate, _) = rest.rsplit_once('.').ok_or_else(|| error("invalid original target group"))?;
            if !cfg(predicate, &expanded.active)? {
                continue;
            }
        }
        let (base, value) = inherited(s, &p.key.manifest, &alias, &original)?;
        if value.get("optional").and_then(toml::Value::as_bool) == Some(true)
            && !expanded.active.contains(&format!("dep:{alias}"))
        {
            continue;
        }
        let path = value.get("path").and_then(toml::Value::as_str).ok_or_else(|| {
            error(format!("selected dependency {} -> {alias} has no original vendored version", p.name))
        })?;
        let dependency = Key {
            manifest: format!("{}/Cargo.toml", normalize(&base, path)?),
            host: false,
        };
        let mut features = strings(value.get("features"));
        if let Some(f) = expanded.forwarded.get(&alias) {
            features.extend(f.iter().cloned());
        }
        let has_defaults = value.get("default-features").and_then(toml::Value::as_bool).unwrap_or(true);
        let edge = Edge {
            name: alias.replace('-', "_"),
            key: dependency.clone(),
        };
        if group == "build-dependencies" {
            p.build_dependencies.push(edge);
        } else {
            p.dependencies.push(edge);
        }
        if queued.len() >= MAX_ACTIVE_PACKAGES {
            return Err(error("original package edge list exceeds bound"));
        }
        queued.push((dependency, features, has_defaults));
    }
    Ok(queued)
}

fn topological_order(roots: &[Key], packages: &BTreeMap<Key, Package>) -> Result<Vec<Key>, RunError> {
    let max_packages = packages.len();
    let mut order = Vec::with_capacity(max_packages);
    let mut active = BTreeSet::new();
    let mut done = BTreeSet::new();
    let mut stack = Vec::with_capacity(max_packages.saturating_mul(2).max(16));
    for root in roots {
        if stack.len() >= MAX_TOPO_STACK {
            return Err(error("original build dependency stack bound exceeded"));
        }
        stack.push(TopoStep::Enter(root.clone()));
        while let Some(step) = stack.pop() {
            match step {
                TopoStep::Enter(key) => {
                    if done.contains(&key) {
                        continue;
                    }
                    if active.contains(&key) {
                        return Err(error(format!("original build dependency cycle at {}", key.manifest)));
                    }
                    if active.len() >= max_packages {
                        return Err(error("original build dependency graph exceeds bound"));
                    }
                    active.insert(key.clone());
                    let p = packages
                        .get(&key)
                        .ok_or_else(|| error(format!("missing original package {}", key.manifest)))?;
                    if stack.len() >= MAX_TOPO_STACK {
                        return Err(error("original build dependency stack bound exceeded"));
                    }
                    stack.push(TopoStep::Exit(key));
                    for edge in p.dependencies.iter().chain(&p.build_dependencies).rev() {
                        if stack.len() >= MAX_TOPO_STACK {
                            return Err(error("original build dependency stack bound exceeded"));
                        }
                        stack.push(TopoStep::Enter(edge.key.clone()));
                    }
                }
                TopoStep::Exit(key) => {
                    active.remove(&key);
                    if done.len() >= max_packages || order.len() >= max_packages {
                        return Err(error("original build dependency graph exceeds bound"));
                    }
                    done.insert(key.clone());
                    order.push(key);
                }
            }
        }
    }
    Ok(order)
}

fn activate(s: &Sources, goals: &[(&str, &[&str])]) -> Result<Topology, RunError> {
    // This route's host and target are identical. minicargo shares package
    // feature state across normal/build/proc-macro edges (resolver version 1).
    let roots = goals
        .iter()
        .map(|(path, _)| Key {
            manifest: (*path).into(),
            host: false,
        })
        .collect::<Vec<_>>();
    let mut pending = VecDeque::with_capacity(roots.len().max(16));
    for ((_, features), key) in goals.iter().zip(&roots) {
        pending.push_back((key.clone(), features.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(), true));
    }
    let mut requests: BTreeMap<Key, BTreeSet<String>> = BTreeMap::new();
    let mut packages = BTreeMap::new();
    while let Some((key, features, has_defaults)) = pending.pop_front() {
        let mut p = s.package(&key)?;
        let mut requested = requests.get(&key).cloned().unwrap_or_default();
        let before = requested.clone();
        requested.extend(features);
        let definitions = table(&p.manifest, "features");
        if has_defaults {
            requested.extend(strings(definitions.and_then(|v| v.get("default"))));
        }
        if requests.contains_key(&key) && before == requested {
            continue;
        }
        if let Some(existing) = requests.get_mut(&key) {
            *existing = requested.clone();
        } else {
            if requests.len() >= MAX_ACTIVE_PACKAGES {
                return Err(error("original package graph exceeds bound"));
            }
            requests.insert(key.clone(), requested.clone());
        }
        let all_deps = dep_tables(&p.manifest);
        let expanded = expand_features(&p.manifest, requested, &all_deps);
        // Dependency selectors activate edges, not compiler cfg or Cargo environment features.
        p.features = expanded
            .active
            .iter()
            .filter(|feature| !feature.starts_with("dep:") && !feature.contains('/'))
            .cloned()
            .collect();
        let queued = collect_active_edges(s, &mut p, all_deps, &expanded)?;
        pending.extend(queued);
        if let Some(existing) = packages.get_mut(&key) {
            *existing = p;
        } else {
            if packages.len() >= MAX_ACTIVE_PACKAGES {
                return Err(error("original package graph exceeds bound"));
            }
            packages.insert(key, p);
        }
    }
    let order = topological_order(&roots, &packages)?;
    Ok(Topology { packages, roots, order })
}
pub(crate) fn suffix(package: &Package) -> String {
    let mut suffix = format!("-{}", package.version.split('+').next().unwrap_or(&package.version).replace('.', "_"));
    if !package.features.is_empty() {
        let mut names = table(&package.manifest, "features")
            .into_iter()
            .flat_map(|t| t.keys())
            .filter(|n| n.as_str() != "default")
            .cloned()
            .collect::<BTreeSet<_>>();
        for (_, alias, _) in dep_tables(&package.manifest) {
            names.insert(alias);
        }
        let mut mask = 0u64;
        for (i, name) in names.iter().take(64).enumerate() {
            if package.features.contains(name) {
                mask |= 1u64 << i;
            }
        }
        suffix.push_str(&format!("_H{mask:x}"));
    }
    suffix
}

#[cfg(test)]
#[path = "source_built_rust_programs_minicargo_resolve_tests.rs"]
mod tests;
