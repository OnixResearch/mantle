//! Real-World `Cargo.lock` (v3 & v4) + Registry/Vendor + `build.rs` + `proc-macro` Lowering.
//!
//! Parses `Cargo.lock` (v3 and v4) and workspace `Cargo.toml` manifests without invoking
//! `cargo metadata` (zero Cargo lockfile contention), resolves external crate sources
//! against local Cargo registry caches (`~/.cargo/registry/src/*`), `vendor/`, or
//! caller-supplied `registry_dirs`, detects `proc-macro` crates and `build.rs` scripts,
//! and lowers ready-to-compile crates into [`crate::rust_pipelining::PipelinedCrateSpec`]
//! records.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::RunError;
use crate::rust_pipelining::PipelinedCrateSpec;

const MAX_GLOB_DEPTH: usize = 16;

/// One `[[package]]` entry parsed from `Cargo.lock` (v3 or v4).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CargoLockPackage {
    pub name: String,
    pub version: String,
    pub source: Option<String>,
    pub checksum: Option<String>,
    pub dependencies: Vec<String>,
}

/// Lowered crate node combining `Cargo.lock` resolution with manifest & source discovery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LoweredCrateNode {
    pub name: String,
    pub version: String,
    pub is_workspace_member: bool,
    pub is_proc_macro: bool,
    pub build_script: Option<PathBuf>,
    pub src_root: Option<PathBuf>,
    pub edition: String,
    pub resolved_deps: Vec<String>,
}

/// Complete lowered workspace + external dependency graph from `Cargo.lock`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CargoLockWorkspaceGraph {
    pub workspace_root: PathBuf,
    pub lockfile_version: u32,
    pub workspace_crates: usize,
    pub external_crates: usize,
    pub proc_macros: usize,
    pub build_scripts: usize,
    pub total_edges: usize,
    pub unresolved_external_sources: usize,
    pub nodes: Vec<LoweredCrateNode>,
}

/// Resolved dependency edge preserving the Rust extern crate identifier
/// (including renamed dependencies like `foo = { package = "bar", ... }`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CargoLoweredDep {
    pub extern_name: String,
    pub package_name: String,
    pub target_id: String,
}

/// Full lowered crate metadata including feature unification, lib/bin roots,
/// `build.rs`, `proc-macro`, `links`, and separated normal vs. build dependencies.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CargoLoweredCrate {
    pub id: String,
    pub name: String,
    pub crate_name: String,
    pub version: String,
    pub edition: String,
    pub is_proc_macro: bool,
    pub is_external: bool,
    pub lib_root: Option<PathBuf>,
    pub bin_roots: Vec<(String, PathBuf)>,
    pub build_script: Option<PathBuf>,
    pub manifest_dir: PathBuf,
    pub links: Option<String>,
    pub features: BTreeSet<String>,
    pub normal_deps: Vec<CargoLoweredDep>,
    pub build_deps: Vec<CargoLoweredDep>,
}

/// Feature-unified Cargo workspace lowering ready for direct `rustc` execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CargoLoweredWorkspace {
    pub workspace_root: PathBuf,
    pub lockfile_version: u32,
    pub crates: BTreeMap<String, CargoLoweredCrate>,
}

#[derive(Deserialize)]
struct RawCargoLock {
    version: Option<u32>,
    #[serde(default)]
    package: Vec<RawCargoLockPackage>,
}

#[derive(Deserialize)]
struct RawCargoLockPackage {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Clone, Debug)]
struct ParsedLockDepSpec {
    name: String,
    version: Option<String>,
    source: Option<String>,
}

#[derive(Clone, Debug)]
struct ScannedCrateManifest {
    name: String,
    version: Option<String>,
    edition: String,
    is_proc_macro: bool,
    build_script: Option<PathBuf>,
    src_root: Option<PathBuf>,
}

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

/// Parses a `Cargo.lock` dependency entry such as:
/// - `"syn"`
/// - `"syn 2.0.100"`
/// - `"foo 0.1.0 (registry+https://github.com/rust-lang/crates.io-index)"`
fn parse_lock_dep_spec(spec: &str) -> ParsedLockDepSpec {
    let trimmed = spec.trim();
    let (head, source) = match trimmed.find(" (") {
        Some(idx) => {
            let src = trimmed[idx + 2..]
                .strip_suffix(')')
                .unwrap_or(&trimmed[idx + 2..])
                .trim();
            (
                trimmed[..idx].trim(),
                (!src.is_empty()).then(|| src.to_owned()),
            )
        }
        None => (trimmed, None),
    };

    let mut parts = head.split_whitespace();
    let name = parts.next().unwrap_or_default().to_owned();
    let version = parts.next().map(str::to_owned);
    ParsedLockDepSpec {
        name,
        version,
        source,
    }
}

/// Parses real `Cargo.lock` (v3 & v4) contents into `(lockfile_version, packages)`.
pub fn parse_cargo_lock(contents: &str) -> Result<(u32, Vec<CargoLockPackage>), RunError> {
    let raw: RawCargoLock = toml::from_str(contents)
        .map_err(|err| internal(format!("failed to parse Cargo.lock: {err}")))?;
    let version = raw.version.unwrap_or(3);
    if version != 3 && version != 4 {
        return Err(internal(format!(
            "unsupported Cargo.lock version {version} (expected 3 or 4)"
        )));
    }

    let packages = raw
        .package
        .into_iter()
        .map(|pkg| CargoLockPackage {
            name: pkg.name,
            version: pkg.version,
            source: pkg.source,
            checksum: pkg.checksum,
            dependencies: pkg.dependencies,
        })
        .collect();

    Ok((version, packages))
}

/// Discovers local Cargo registry source directories under `$CARGO_HOME/registry/src/*`
/// (falling back to `$HOME/.cargo/registry/src/*`).
#[must_use]
pub fn discover_default_registry_dirs() -> Vec<PathBuf> {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));

    let Some(home) = cargo_home else {
        return Vec::new();
    };
    let src_root = home.join("registry").join("src");
    expand_registry_dir(&src_root)
}

fn expand_registry_dir(dir: &Path) -> Vec<PathBuf> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut index_subdirs = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && (name.starts_with("index.") || name.starts_with("github.com-"))
            {
                index_subdirs.push(path);
            }
        }
    }
    index_subdirs.sort();
    result.extend(index_subdirs);
    result.push(dir.to_path_buf());
    result
}

fn collect_search_dirs(workspace_root: &Path, registry_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();

    let mut push_unique = |p: PathBuf| {
        if p.is_dir() && seen.insert(p.clone()) {
            dirs.push(p);
        }
    };

    if registry_dirs.is_empty() {
        for dir in discover_default_registry_dirs() {
            push_unique(dir);
        }
    } else {
        for dir in registry_dirs {
            for expanded in expand_registry_dir(dir) {
                push_unique(expanded);
            }
        }
    }

    let vendor_dir = workspace_root.join("vendor");
    if vendor_dir.is_dir() {
        push_unique(vendor_dir);
    }

    dirs
}

fn glob_segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => c == t[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

fn expand_member_pattern(workspace_root: &Path, pattern: &str) -> Vec<PathBuf> {
    let segments: Vec<&str> = pattern
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segments.is_empty() {
        return vec![workspace_root.to_path_buf()];
    }

    let mut current = vec![workspace_root.to_path_buf()];
    for (depth, seg) in segments.iter().enumerate() {
        if depth >= MAX_GLOB_DEPTH {
            break;
        }
        let has_wildcard = seg.contains('*') || seg.contains('?');
        let mut next = Vec::new();
        for base in &current {
            if !has_wildcard {
                let candidate = base.join(seg);
                if candidate.is_dir() {
                    next.push(candidate);
                }
            } else if let Ok(entries) = fs::read_dir(base) {
                let mut matched = Vec::new();
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir()
                        && let Some(name) = path.file_name().and_then(|n| n.to_str())
                        && glob_segment_matches(seg, name)
                    {
                        matched.push(path);
                    }
                }
                matched.sort();
                next.extend(matched);
            }
        }
        current = next;
    }

    current
}

fn extract_edition(pkg_table: &toml::map::Map<String, toml::Value>, ws_edition: &str) -> String {
    match pkg_table.get("edition") {
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Table(t)) if t.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
            ws_edition.to_owned()
        }
        _ => "2021".to_owned(),
    }
}

fn extract_version(
    pkg_table: &toml::map::Map<String, toml::Value>,
    ws_version: Option<&str>,
) -> Option<String> {
    match pkg_table.get("version") {
        Some(toml::Value::String(s)) => Some(s.clone()),
        Some(toml::Value::Table(t)) if t.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
            ws_version.map(str::to_owned)
        }
        _ => None,
    }
}

fn detect_build_script(
    crate_dir: &Path,
    pkg_table: &toml::map::Map<String, toml::Value>,
) -> Option<PathBuf> {
    match pkg_table.get("build") {
        Some(toml::Value::Boolean(false)) => None,
        Some(toml::Value::String(rel)) => {
            let path = crate_dir.join(rel);
            Some(path)
        }
        _ => {
            let default_build = crate_dir.join("build.rs");
            default_build.is_file().then_some(default_build)
        }
    }
}

fn detect_src_root(crate_dir: &Path, manifest: &toml::Value) -> Option<PathBuf> {
    if let Some(lib_path) = manifest
        .get("lib")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("path"))
        .and_then(toml::Value::as_str)
    {
        let p = crate_dir.join(lib_path);
        if p.is_file() {
            return Some(p);
        }
    }

    let default_lib = crate_dir.join("src").join("lib.rs");
    if default_lib.is_file() {
        return Some(default_lib);
    }

    if let Some(bins) = manifest.get("bin").and_then(toml::Value::as_array) {
        for bin in bins {
            if let Some(bin_path) = bin
                .as_table()
                .and_then(|t| t.get("path"))
                .and_then(toml::Value::as_str)
            {
                let p = crate_dir.join(bin_path);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    let default_main = crate_dir.join("src").join("main.rs");
    if default_main.is_file() {
        return Some(default_main);
    }

    None
}

fn scan_crate_manifest(
    crate_dir: &Path,
    ws_edition: &str,
    ws_version: Option<&str>,
) -> Option<ScannedCrateManifest> {
    let manifest_path = crate_dir.join("Cargo.toml");
    let text = fs::read_to_string(&manifest_path).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    let pkg = value.get("package")?.as_table()?;
    let name = pkg.get("name")?.as_str()?.to_owned();
    let version = extract_version(pkg, ws_version);
    let edition = extract_edition(pkg, ws_edition);

    let lib_table = value.get("lib").and_then(toml::Value::as_table);
    let is_proc_macro = lib_table
        .and_then(|t| t.get("proc-macro").or_else(|| t.get("proc_macro")))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);

    let build_script = detect_build_script(crate_dir, pkg);
    let src_root = detect_src_root(crate_dir, &value);

    Some(ScannedCrateManifest {
        name,
        version,
        edition,
        is_proc_macro,
        build_script,
        src_root,
    })
}

fn scan_workspace_members(
    workspace_root: &Path,
) -> Result<BTreeMap<String, ScannedCrateManifest>, RunError> {
    let root_manifest_path = workspace_root.join("Cargo.toml");
    let text = fs::read_to_string(&root_manifest_path).map_err(|err| {
        internal(format!(
            "failed to read workspace manifest {}: {err}",
            root_manifest_path.display()
        ))
    })?;
    let root_val: toml::Value = toml::from_str(&text).map_err(|err| {
        internal(format!(
            "failed to parse workspace manifest {}: {err}",
            root_manifest_path.display()
        ))
    })?;

    let ws_pkg = root_val
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(toml::Value::as_table);
    let ws_edition = ws_pkg
        .and_then(|p| p.get("edition"))
        .and_then(toml::Value::as_str)
        .unwrap_or("2021");
    let ws_version = ws_pkg
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str);

    let mut excluded = BTreeSet::new();
    if let Some(excludes) = root_val
        .get("workspace")
        .and_then(|w| w.get("exclude"))
        .and_then(toml::Value::as_array)
    {
        for item in excludes {
            if let Some(pat) = item.as_str() {
                for dir in expand_member_pattern(workspace_root, pat) {
                    excluded.insert(dir);
                }
            }
        }
    }

    let mut member_dirs = Vec::new();
    if root_val.get("package").is_some() {
        member_dirs.push(workspace_root.to_path_buf());
    }
    if let Some(members) = root_val
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
    {
        for item in members {
            if let Some(pat) = item.as_str() {
                for dir in expand_member_pattern(workspace_root, pat) {
                    if !excluded.contains(&dir) {
                        member_dirs.push(dir);
                    }
                }
            }
        }
    }

    let mut scanned = BTreeMap::new();
    for dir in member_dirs {
        if let Some(info) = scan_crate_manifest(&dir, ws_edition, ws_version) {
            scanned.insert(info.name.clone(), info);
        }
    }

    Ok(scanned)
}

fn find_external_crate_dir(
    name: &str,
    version: &str,
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let versioned = format!("{name}-{version}");
    for dir in search_dirs {
        let cand_versioned = dir.join(&versioned);
        if cand_versioned.is_dir() {
            return Some(cand_versioned);
        }
        let cand_plain = dir.join(name);
        if cand_plain.is_dir() {
            // Verify version matches when Cargo.toml is present; accept if manifest matches.
            if let Some(meta) = scan_crate_manifest(&cand_plain, "2021", None) {
                if meta.name == name && meta.version.as_deref().is_none_or(|v| v == version) {
                    return Some(cand_plain);
                }
            } else {
                return Some(cand_plain);
            }
        }
    }
    None
}

fn resolve_dep_target(
    spec: &ParsedLockDepSpec,
    by_name: &BTreeMap<&str, Vec<&CargoLockPackage>>,
) -> Option<String> {
    let candidates = by_name.get(spec.name.as_str())?;
    let matched = if let Some(ver) = spec.version.as_deref() {
        if let Some(src) = spec.source.as_deref() {
            candidates
                .iter()
                .find(|p| p.version == ver && p.source.as_deref() == Some(src))
                .or_else(|| candidates.iter().find(|p| p.version == ver))
        } else {
            candidates.iter().find(|p| p.version == ver)
        }
    } else {
        candidates.first()
    }?;

    Some(format!("{}@{}", matched.name, matched.version))
}

/// Lowers a Cargo workspace's `Cargo.lock` + `Cargo.toml` + local registry/vendor directories
/// into a complete [`CargoLockWorkspaceGraph`] without invoking `cargo`.
pub fn lower_cargo_lock_workspace(
    workspace_root: &Path,
    registry_dirs: &[PathBuf],
) -> Result<CargoLockWorkspaceGraph, RunError> {
    let lock_path = workspace_root.join("Cargo.lock");
    let lock_contents = fs::read_to_string(&lock_path).map_err(|err| {
        internal(format!(
            "failed to read Cargo.lock at {}: {err}",
            lock_path.display()
        ))
    })?;
    let (lockfile_version, packages) = parse_cargo_lock(&lock_contents)?;
    let workspace_members = scan_workspace_members(workspace_root)?;
    let search_dirs = collect_search_dirs(workspace_root, registry_dirs);

    let mut by_name: BTreeMap<&str, Vec<&CargoLockPackage>> = BTreeMap::new();
    for pkg in &packages {
        by_name.entry(pkg.name.as_str()).or_default().push(pkg);
    }

    let mut nodes = Vec::with_capacity(packages.len());
    let mut workspace_crates = 0usize;
    let mut external_crates = 0usize;
    let mut proc_macros = 0usize;
    let mut build_scripts = 0usize;
    let mut total_edges = 0usize;
    let mut unresolved_external_sources = 0usize;

    for pkg in &packages {
        let mut resolved_deps = Vec::with_capacity(pkg.dependencies.len());
        for raw_dep in &pkg.dependencies {
            let parsed = parse_lock_dep_spec(raw_dep);
            if let Some(target) = resolve_dep_target(&parsed, &by_name) {
                resolved_deps.push(target);
            }
        }
        resolved_deps.sort();
        resolved_deps.dedup();
        total_edges += resolved_deps.len();

        let ws_match = pkg
            .source
            .is_none()
            .then(|| workspace_members.get(&pkg.name))
            .flatten();

        let node = if let Some(member) = ws_match {
            workspace_crates += 1;
            LoweredCrateNode {
                name: pkg.name.clone(),
                version: pkg.version.clone(),
                is_workspace_member: true,
                is_proc_macro: member.is_proc_macro,
                build_script: member.build_script.clone(),
                src_root: member.src_root.clone(),
                edition: member.edition.clone(),
                resolved_deps,
            }
        } else {
            external_crates += 1;
            let found_dir = find_external_crate_dir(&pkg.name, &pkg.version, &search_dirs);
            let scanned = found_dir
                .as_deref()
                .and_then(|d| scan_crate_manifest(d, "2021", None));

            let (is_proc_macro, build_script, src_root, edition) = match scanned {
                Some(meta) => (
                    meta.is_proc_macro,
                    meta.build_script,
                    meta.src_root,
                    meta.edition,
                ),
                None => {
                    let fallback_src = found_dir.as_deref().and_then(|d| {
                        let lib = d.join("src").join("lib.rs");
                        if lib.is_file() {
                            return Some(lib);
                        }
                        let main = d.join("src").join("main.rs");
                        main.is_file().then_some(main)
                    });
                    let fallback_build = found_dir.as_deref().and_then(|d| {
                        let b = d.join("build.rs");
                        b.is_file().then_some(b)
                    });
                    (false, fallback_build, fallback_src, "2021".to_owned())
                }
            };

            if src_root.is_none() {
                unresolved_external_sources += 1;
            }

            LoweredCrateNode {
                name: pkg.name.clone(),
                version: pkg.version.clone(),
                is_workspace_member: false,
                is_proc_macro,
                build_script,
                src_root,
                edition,
                resolved_deps,
            }
        };

        if node.is_proc_macro {
            proc_macros += 1;
        }
        if node.build_script.is_some() {
            build_scripts += 1;
        }

        nodes.push(node);
    }

    Ok(CargoLockWorkspaceGraph {
        workspace_root: workspace_root.to_path_buf(),
        lockfile_version,
        workspace_crates,
        external_crates,
        proc_macros,
        build_scripts,
        total_edges,
        unresolved_external_sources,
        nodes,
    })
}

/// Converts a Cargo package or target name into a valid Rust crate identifier.
#[must_use]
pub fn normalize_crate_ident(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Extracts ready-to-compile [`PipelinedCrateSpec`] entries with resolved intra-graph
/// `lib` dependencies from a lowered [`CargoLockWorkspaceGraph`].
///
/// Deduplicates multi-version crates (preferring workspace members), excludes proc-macro
/// crates and nodes without a resolved `src_root`, and filters `deps` to valid `lib`
/// crates present in the returned set so the output can be passed directly to
/// [`crate::rust_pipelining::plan_pipelined_rust_graph`].
#[must_use]
pub fn to_pipelined_workspace_specs(graph: &CargoLockWorkspaceGraph) -> Vec<PipelinedCrateSpec> {
    let mut selected: BTreeMap<String, &LoweredCrateNode> = BTreeMap::new();
    for node in &graph.nodes {
        if node.is_proc_macro || node.src_root.is_none() {
            continue;
        }
        let ident = normalize_crate_ident(&node.name);
        if ident.is_empty() {
            continue;
        }
        match selected.get(&ident) {
            None => {
                selected.insert(ident, node);
            }
            Some(existing) => {
                if node.is_workspace_member && !existing.is_workspace_member {
                    selected.insert(ident, node);
                }
            }
        }
    }

    let mut lib_crates = BTreeSet::new();
    let mut crate_types: BTreeMap<String, String> = BTreeMap::new();
    for (ident, node) in &selected {
        let is_bin = node
            .src_root
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            == Some("main.rs");
        let crate_type = if is_bin { "bin" } else { "lib" };
        if crate_type == "lib" {
            lib_crates.insert(ident.clone());
        }
        crate_types.insert(ident.clone(), crate_type.to_owned());
    }

    let mut specs = Vec::with_capacity(selected.len());
    for (ident, node) in &selected {
        let Some(src_root) = node.src_root.clone() else {
            continue;
        };
        let crate_type = crate_types
            .get(ident)
            .cloned()
            .unwrap_or_else(|| "lib".to_owned());

        let mut deps = Vec::new();
        let mut seen_deps = BTreeSet::new();
        for dep in &node.resolved_deps {
            let dep_pkg_name = dep.split('@').next().unwrap_or(dep.as_str());
            let dep_ident = normalize_crate_ident(dep_pkg_name);
            if dep_ident != *ident
                && lib_crates.contains(&dep_ident)
                && seen_deps.insert(dep_ident.clone())
            {
                deps.push(dep_ident);
            }
        }

        specs.push(PipelinedCrateSpec {
            crate_name: ident.clone(),
            crate_type,
            edition: node.edition.clone(),
            src_root,
            deps,
            extra_flags: Vec::new(),
        });
    }

    specs
}

const MAX_FEATURE_FIXPOINT_ITERS: usize = 4096;

#[derive(Clone, Debug, Default)]
struct WorkspaceDepDefaults {
    package: Option<String>,
    default_features: Option<bool>,
    features: Vec<String>,
}

#[derive(Clone, Debug)]
struct RawManifestDep {
    dep_key: String,
    extern_name: String,
    package_name: String,
    version_req: Option<String>,
    default_features: bool,
    features: Vec<String>,
    optional: bool,
}

#[derive(Clone, Debug)]
struct DetailedCrateManifest {
    name: String,
    crate_name: String,
    edition: String,
    is_proc_macro: bool,
    lib_root: Option<PathBuf>,
    bin_roots: Vec<(String, PathBuf)>,
    build_script: Option<PathBuf>,
    manifest_dir: PathBuf,
    links: Option<String>,
    defined_features: BTreeMap<String, Vec<String>>,
    raw_normal_deps: Vec<RawManifestDep>,
    raw_build_deps: Vec<RawManifestDep>,
}

fn target_cfg_matches_host(cfg_key: &str) -> bool {
    let trimmed = cfg_key.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Host target triple check (e.g. x86_64-unknown-linux-gnu).
    if !trimmed.starts_with("cfg(") {
        let host_os = std::env::consts::OS;
        let host_arch = std::env::consts::ARCH;
        return trimmed.contains(host_os) && trimmed.contains(host_arch);
    }

    let inner = trimmed
        .strip_prefix("cfg(")
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(trimmed)
        .trim();

    eval_cfg_expr(inner)
}

fn eval_cfg_expr(expr: &str) -> bool {
    let s = expr.trim();
    if let Some(inner) = s.strip_prefix("not(").and_then(|r| r.strip_suffix(')')) {
        return !eval_cfg_expr(inner);
    }
    if let Some(inner) = s.strip_prefix("all(").and_then(|r| r.strip_suffix(')')) {
        return split_cfg_args(inner).into_iter().all(eval_cfg_expr);
    }
    if let Some(inner) = s.strip_prefix("any(").and_then(|r| r.strip_suffix(')')) {
        return split_cfg_args(inner).into_iter().any(eval_cfg_expr);
    }
    if s == "unix" {
        return cfg!(unix);
    }
    if s == "windows" {
        return cfg!(windows);
    }
    if let Some((key, raw_val)) = s.split_once('=') {
        let key = key.trim();
        let val = raw_val.trim().trim_matches('"');
        return match key {
            "target_os" => val == std::env::consts::OS,
            "target_arch" => val == std::env::consts::ARCH,
            "target_family" => val == std::env::consts::FAMILY,
            "target_env" => {
                if cfg!(target_env = "gnu") {
                    val == "gnu"
                } else if cfg!(target_env = "musl") {
                    val == "musl"
                } else if cfg!(target_env = "msvc") {
                    val == "msvc"
                } else {
                    val.is_empty()
                }
            }
            "target_pointer_width" => val == (usize::BITS.to_string()),
            _ => false,
        };
    }
    false
}

fn split_cfg_args(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let seg = input[start..idx].trim();
                if !seg.is_empty() {
                    parts.push(seg);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn detect_lib_root(crate_dir: &Path, manifest: &toml::Value) -> Option<PathBuf> {
    let lib_table = manifest.get("lib").and_then(toml::Value::as_table);
    if let Some(lib_path) = lib_table
        .and_then(|t| t.get("path"))
        .and_then(toml::Value::as_str)
    {
        let p = crate_dir.join(lib_path);
        return p.is_file().then_some(p);
    }

    let autolib = manifest
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get("autolib"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    if autolib || lib_table.is_some() {
        let default_lib = crate_dir.join("src").join("lib.rs");
        if default_lib.is_file() {
            return Some(default_lib);
        }
    }
    None
}

fn detect_bin_roots(
    crate_dir: &Path,
    pkg_name: &str,
    manifest: &toml::Value,
) -> Vec<(String, PathBuf)> {
    let mut bins = Vec::new();
    let mut seen_names = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();

    if let Some(bin_arr) = manifest.get("bin").and_then(toml::Value::as_array) {
        for entry in bin_arr {
            let Some(tbl) = entry.as_table() else {
                continue;
            };
            let Some(name) = tbl.get("name").and_then(toml::Value::as_str) else {
                continue;
            };
            let path = if let Some(rel) = tbl.get("path").and_then(toml::Value::as_str) {
                crate_dir.join(rel)
            } else {
                let c1 = crate_dir.join("src").join("bin").join(format!("{name}.rs"));
                let c2 = crate_dir.join("src").join("bin").join(name).join("main.rs");
                let c3 = crate_dir.join("src").join("main.rs");
                if c1.is_file() {
                    c1
                } else if c2.is_file() {
                    c2
                } else {
                    c3
                }
            };
            if path.is_file() && seen_names.insert(name.to_owned()) {
                seen_paths.insert(path.clone());
                bins.push((name.to_owned(), path));
            }
        }
    }

    let autobins = manifest
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get("autobins"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);

    if autobins {
        let default_main = crate_dir.join("src").join("main.rs");
        if default_main.is_file()
            && !seen_paths.contains(&default_main)
            && seen_names.insert(pkg_name.to_owned())
        {
            seen_paths.insert(default_main.clone());
            bins.push((pkg_name.to_owned(), default_main));
        }

        let bin_dir = crate_dir.join("src").join("bin");
        if let Ok(entries) = fs::read_dir(&bin_dir) {
            let mut extra = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("rs") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        extra.push((stem.to_owned(), p));
                    }
                } else if p.is_dir() {
                    let main = p.join("main.rs");
                    if main.is_file()
                        && let Some(dir_name) = p.file_name().and_then(|s| s.to_str())
                    {
                        extra.push((dir_name.to_owned(), main));
                    }
                }
            }
            extra.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, path) in extra {
                if !seen_paths.contains(&path) && seen_names.insert(name.clone()) {
                    seen_paths.insert(path.clone());
                    bins.push((name, path));
                }
            }
        }
    }

    bins
}

fn parse_dep_table(
    table: &toml::map::Map<String, toml::Value>,
    ws_deps: &BTreeMap<String, WorkspaceDepDefaults>,
) -> Vec<RawManifestDep> {
    let mut deps = Vec::with_capacity(table.len());
    for (dep_key, val) in table {
        let extern_name = normalize_crate_ident(dep_key);
        match val {
            toml::Value::String(ver) => {
                deps.push(RawManifestDep {
                    dep_key: dep_key.clone(),
                    extern_name,
                    package_name: dep_key.clone(),
                    version_req: Some(ver.clone()),
                    default_features: true,
                    features: Vec::new(),
                    optional: false,
                });
            }
            toml::Value::Table(t) => {
                let inherit_ws = t
                    .get("workspace")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                let ws_def = inherit_ws.then(|| ws_deps.get(dep_key)).flatten();

                let package_name = t
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| ws_def.and_then(|w| w.package.clone()))
                    .unwrap_or_else(|| dep_key.clone());

                let version_req = t
                    .get("version")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned);

                let local_default_features = t
                    .get("default-features")
                    .or_else(|| t.get("default_features"))
                    .and_then(toml::Value::as_bool);
                let default_features = !matches!(
                    (local_default_features, ws_def.and_then(|w| w.default_features)),
                    (Some(false), _) | (_, Some(false))
                );

                let mut features = ws_def
                    .map(|w| w.features.clone())
                    .unwrap_or_default();
                if let Some(arr) = t.get("features").and_then(toml::Value::as_array) {
                    for item in arr {
                        if let Some(f) = item.as_str() {
                            features.push(f.to_owned());
                        }
                    }
                }
                features.sort();
                features.dedup();

                let optional = t
                    .get("optional")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);

                deps.push(RawManifestDep {
                    dep_key: dep_key.clone(),
                    extern_name,
                    package_name,
                    version_req,
                    default_features,
                    features,
                    optional,
                });
            }
            _ => {}
        }
    }
    deps
}

fn scan_detailed_manifest(
    crate_dir: &Path,
    ws_edition: &str,
    ws_deps: &BTreeMap<String, WorkspaceDepDefaults>,
) -> Option<DetailedCrateManifest> {
    let manifest_path = crate_dir.join("Cargo.toml");
    let text = fs::read_to_string(&manifest_path).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    let pkg = value.get("package")?.as_table()?;
    let name = pkg.get("name")?.as_str()?.to_owned();
    let edition = extract_edition(pkg, ws_edition);
    let links = pkg
        .get("links")
        .and_then(toml::Value::as_str)
        .map(str::to_owned);

    let lib_table = value.get("lib").and_then(toml::Value::as_table);
    let is_proc_macro = lib_table
        .and_then(|t| t.get("proc-macro").or_else(|| t.get("proc_macro")))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);
    let crate_name = lib_table
        .and_then(|t| t.get("name"))
        .and_then(toml::Value::as_str)
        .map(normalize_crate_ident)
        .unwrap_or_else(|| normalize_crate_ident(&name));

    let lib_root = detect_lib_root(crate_dir, &value);
    let bin_roots = detect_bin_roots(crate_dir, &name, &value);
    let build_script = detect_build_script(crate_dir, pkg);

    let mut defined_features: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(feat_table) = value.get("features").and_then(toml::Value::as_table) {
        for (k, v) in feat_table {
            let mut items = Vec::new();
            if let Some(arr) = v.as_array() {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        items.push(s.to_owned());
                    }
                }
            }
            defined_features.insert(k.clone(), items);
        }
    }

    let mut raw_normal_deps = Vec::new();
    let mut raw_build_deps = Vec::new();

    if let Some(dep_tbl) = value.get("dependencies").and_then(toml::Value::as_table) {
        raw_normal_deps.extend(parse_dep_table(dep_tbl, ws_deps));
    }
    if let Some(bdep_tbl) = value
        .get("build-dependencies")
        .and_then(toml::Value::as_table)
    {
        raw_build_deps.extend(parse_dep_table(bdep_tbl, ws_deps));
    }
    if let Some(target_tbl) = value.get("target").and_then(toml::Value::as_table) {
        for (cfg_key, cfg_val) in target_tbl {
            if !target_cfg_matches_host(cfg_key) {
                continue;
            }
            if let Some(dep_tbl) = cfg_val.get("dependencies").and_then(toml::Value::as_table) {
                raw_normal_deps.extend(parse_dep_table(dep_tbl, ws_deps));
            }
            if let Some(bdep_tbl) = cfg_val
                .get("build-dependencies")
                .and_then(toml::Value::as_table)
            {
                raw_build_deps.extend(parse_dep_table(bdep_tbl, ws_deps));
            }
        }
    }

    Some(DetailedCrateManifest {
        name,
        crate_name,
        edition,
        is_proc_macro,
        lib_root,
        bin_roots,
        build_script,
        manifest_dir: crate_dir.to_path_buf(),
        links,
        defined_features,
        raw_normal_deps,
        raw_build_deps,
    })
}

fn scan_workspace_members_detailed(
    workspace_root: &Path,
) -> Result<BTreeMap<String, DetailedCrateManifest>, RunError> {
    let root_manifest_path = workspace_root.join("Cargo.toml");
    let text = fs::read_to_string(&root_manifest_path).map_err(|err| {
        internal(format!(
            "failed to read workspace manifest {}: {err}",
            root_manifest_path.display()
        ))
    })?;
    let root_val: toml::Value = toml::from_str(&text).map_err(|err| {
        internal(format!(
            "failed to parse workspace manifest {}: {err}",
            root_manifest_path.display()
        ))
    })?;

    let ws_pkg = root_val
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(toml::Value::as_table);
    let ws_edition = ws_pkg
        .and_then(|p| p.get("edition"))
        .and_then(toml::Value::as_str)
        .unwrap_or("2021");

    let mut ws_deps: BTreeMap<String, WorkspaceDepDefaults> = BTreeMap::new();
    if let Some(dep_tbl) = root_val
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        for (k, v) in dep_tbl {
            if let Some(t) = v.as_table() {
                let package = t
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned);
                let default_features = t
                    .get("default-features")
                    .or_else(|| t.get("default_features"))
                    .and_then(toml::Value::as_bool);
                let features = t
                    .get("features")
                    .and_then(toml::Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                ws_deps.insert(
                    k.clone(),
                    WorkspaceDepDefaults {
                        package,
                        default_features,
                        features,
                    },
                );
            }
        }
    }

    let mut excluded = BTreeSet::new();
    if let Some(excludes) = root_val
        .get("workspace")
        .and_then(|w| w.get("exclude"))
        .and_then(toml::Value::as_array)
    {
        for item in excludes {
            if let Some(pat) = item.as_str() {
                for dir in expand_member_pattern(workspace_root, pat) {
                    excluded.insert(dir);
                }
            }
        }
    }

    let mut member_dirs = Vec::new();
    if root_val.get("package").is_some() {
        member_dirs.push(workspace_root.to_path_buf());
    }
    if let Some(members) = root_val
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
    {
        for item in members {
            if let Some(pat) = item.as_str() {
                for dir in expand_member_pattern(workspace_root, pat) {
                    if !excluded.contains(&dir) {
                        member_dirs.push(dir);
                    }
                }
            }
        }
    }

    let mut scanned = BTreeMap::new();
    for dir in member_dirs {
        if let Some(info) = scan_detailed_manifest(&dir, ws_edition, &ws_deps) {
            scanned.insert(info.name.clone(), info);
        }
    }
    Ok(scanned)
}

fn match_raw_dep_to_lock_target(
    raw_dep: &RawManifestDep,
    lock_dep_targets: &[(String, String)],
    by_name: &BTreeMap<&str, Vec<&CargoLockPackage>>,
) -> Option<String> {
    let matches: Vec<&str> = lock_dep_targets
        .iter()
        .filter(|(pkg_name, _)| pkg_name == &raw_dep.package_name)
        .map(|(_, id)| id.as_str())
        .collect();
    if matches.len() == 1 {
        return Some(matches[0].to_owned());
    }
    if matches.len() > 1 {
        if let Some(req) = raw_dep.version_req.as_deref() {
            let clean_req = req.trim_start_matches(['^', '~', '=', '>', '<', ' ']);
            let major_prefix = clean_req.split('.').next().unwrap_or_default();
            if let Some(found) = matches.iter().find(|id| {
                id.split_once('@')
                    .is_some_and(|(_, ver)| ver.starts_with(clean_req) || ver.starts_with(major_prefix))
            }) {
                return Some((*found).to_owned());
            }
        }
        return Some(matches[0].to_owned());
    }

    // Fallback when a dep isn't listed directly in Cargo.lock's package dependencies.
    by_name
        .get(raw_dep.package_name.as_str())
        .and_then(|cands| cands.first())
        .map(|p| format!("{}@{}", p.name, p.version))
}

/// Lowers a Cargo workspace + `Cargo.lock` + external registry directories into full
/// [`CargoLoweredCrate`] records with unified features, separated normal vs. build
/// dependencies (including renamed deps), `lib_root`, `bin_roots`, `build_script`,
/// `links`, and `manifest_dir`.
pub fn lower_cargo_lock_crates(
    workspace_root: &Path,
    registry_dirs: &[PathBuf],
) -> Result<CargoLoweredWorkspace, RunError> {
    let lock_path = workspace_root.join("Cargo.lock");
    let lock_contents = fs::read_to_string(&lock_path).map_err(|err| {
        internal(format!(
            "failed to read Cargo.lock at {}: {err}",
            lock_path.display()
        ))
    })?;
    let (lockfile_version, packages) = parse_cargo_lock(&lock_contents)?;
    let workspace_members = scan_workspace_members_detailed(workspace_root)?;
    let search_dirs = collect_search_dirs(workspace_root, registry_dirs);
    let empty_ws_deps = BTreeMap::new();

    let mut by_name: BTreeMap<&str, Vec<&CargoLockPackage>> = BTreeMap::new();
    for pkg in &packages {
        by_name.entry(pkg.name.as_str()).or_default().push(pkg);
    }

    struct DraftCrate {
        name: String,
        crate_name: String,
        version: String,
        edition: String,
        is_proc_macro: bool,
        is_external: bool,
        lib_root: Option<PathBuf>,
        bin_roots: Vec<(String, PathBuf)>,
        build_script: Option<PathBuf>,
        manifest_dir: PathBuf,
        links: Option<String>,
        defined_features: BTreeMap<String, Vec<String>>,
        raw_normal_deps: Vec<(RawManifestDep, Option<String>)>,
        raw_build_deps: Vec<(RawManifestDep, Option<String>)>,
        lock_dep_targets: Vec<(String, String)>,
        has_manifest: bool,
    }

    let mut drafts: BTreeMap<String, DraftCrate> = BTreeMap::new();

    for pkg in &packages {
        let id = format!("{}@{}", pkg.name, pkg.version);
        let mut lock_dep_targets = Vec::with_capacity(pkg.dependencies.len());
        for raw_dep in &pkg.dependencies {
            let parsed = parse_lock_dep_spec(raw_dep);
            if let Some(target_id) = resolve_dep_target(&parsed, &by_name) {
                lock_dep_targets.push((parsed.name, target_id));
            }
        }

        let ws_match = pkg
            .source
            .is_none()
            .then(|| workspace_members.get(&pkg.name))
            .flatten();

        let (is_external, manifest_opt, fallback_dir) = if let Some(member) = ws_match {
            (false, Some(member.clone()), member.manifest_dir.clone())
        } else {
            let found_dir = find_external_crate_dir(&pkg.name, &pkg.version, &search_dirs);
            let scanned = found_dir
                .as_deref()
                .and_then(|d| scan_detailed_manifest(d, "2021", &empty_ws_deps));
            let dir = found_dir.unwrap_or_else(|| workspace_root.to_path_buf());
            (true, scanned, dir)
        };

        let draft = match manifest_opt {
            Some(meta) => {
                let raw_normal_deps = meta
                    .raw_normal_deps
                    .into_iter()
                    .map(|d| {
                        let target = match_raw_dep_to_lock_target(&d, &lock_dep_targets, &by_name);
                        (d, target)
                    })
                    .collect();
                let raw_build_deps = meta
                    .raw_build_deps
                    .into_iter()
                    .map(|d| {
                        let target = match_raw_dep_to_lock_target(&d, &lock_dep_targets, &by_name);
                        (d, target)
                    })
                    .collect();
                DraftCrate {
                    name: pkg.name.clone(),
                    crate_name: meta.crate_name,
                    version: pkg.version.clone(),
                    edition: meta.edition,
                    is_proc_macro: meta.is_proc_macro,
                    is_external,
                    lib_root: meta.lib_root,
                    bin_roots: meta.bin_roots,
                    build_script: meta.build_script,
                    manifest_dir: meta.manifest_dir,
                    links: meta.links,
                    defined_features: meta.defined_features,
                    raw_normal_deps,
                    raw_build_deps,
                    lock_dep_targets,
                    has_manifest: true,
                }
            }
            None => {
                let lib_root = {
                    let p = fallback_dir.join("src").join("lib.rs");
                    p.is_file().then_some(p)
                };
                let bin_roots = {
                    let p = fallback_dir.join("src").join("main.rs");
                    if p.is_file() {
                        vec![(pkg.name.clone(), p)]
                    } else {
                        Vec::new()
                    }
                };
                let build_script = {
                    let p = fallback_dir.join("build.rs");
                    p.is_file().then_some(p)
                };
                DraftCrate {
                    name: pkg.name.clone(),
                    crate_name: normalize_crate_ident(&pkg.name),
                    version: pkg.version.clone(),
                    edition: "2021".to_owned(),
                    is_proc_macro: false,
                    is_external,
                    lib_root,
                    bin_roots,
                    build_script,
                    manifest_dir: fallback_dir,
                    links: None,
                    defined_features: BTreeMap::new(),
                    raw_normal_deps: Vec::new(),
                    raw_build_deps: Vec::new(),
                    lock_dep_targets,
                    has_manifest: false,
                }
            }
        };

        drafts.insert(id, draft);
    }

    // Feature unification fixpoint starting from workspace members.
    let mut active_crates: BTreeSet<String> = BTreeSet::new();
    let mut active_features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut enabled_optional_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut weak_dep_features: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();

    for (id, draft) in &drafts {
        if !draft.is_external {
            active_crates.insert(id.clone());
            if draft.defined_features.contains_key("default") {
                active_features
                    .entry(id.clone())
                    .or_default()
                    .insert("default".to_owned());
            }
        }
    }

    for _ in 0..MAX_FEATURE_FIXPOINT_ITERS {
        let mut changed = false;
        let current_active: Vec<String> = active_crates.iter().cloned().collect();

        for cid in current_active {
            let Some(draft) = drafts.get(&cid) else {
                continue;
            };

            // 1. Expand active features of `cid`.
            let feats_snapshot: Vec<String> = active_features
                .get(&cid)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();

            for feat in feats_snapshot {
                let Some(rhs_list) = draft.defined_features.get(&feat) else {
                    continue;
                };
                for item in rhs_list {
                    if let Some(dep_key) = item.strip_prefix("dep:") {
                        if enabled_optional_deps
                            .entry(cid.clone())
                            .or_default()
                            .insert(dep_key.to_owned())
                        {
                            changed = true;
                        }
                    } else if let Some((dep_part, sub_feat)) = item.split_once('/') {
                        if let Some(dep_key) = dep_part.strip_suffix('?') {
                            if weak_dep_features
                                .entry(cid.clone())
                                .or_default()
                                .insert((dep_key.to_owned(), sub_feat.to_owned()))
                            {
                                changed = true;
                            }
                        } else {
                            if enabled_optional_deps
                                .entry(cid.clone())
                                .or_default()
                                .insert(dep_part.to_owned())
                            {
                                changed = true;
                            }
                            for (raw_dep, target_opt) in draft
                                .raw_normal_deps
                                .iter()
                                .chain(draft.raw_build_deps.iter())
                            {
                                if raw_dep.dep_key == dep_part
                                    && let Some(target_id) = target_opt
                                    && active_features
                                        .entry(target_id.clone())
                                        .or_default()
                                        .insert(sub_feat.to_owned())
                                {
                                    changed = true;
                                }
                            }
                        }
                    } else {
                        if draft.defined_features.contains_key(item)
                            && active_features
                                .entry(cid.clone())
                                .or_default()
                                .insert(item.clone())
                        {
                            changed = true;
                        }
                        let is_opt_dep = draft
                            .raw_normal_deps
                            .iter()
                            .chain(draft.raw_build_deps.iter())
                            .any(|(d, _)| d.optional && d.dep_key == *item);
                        if is_opt_dep {
                            if enabled_optional_deps
                                .entry(cid.clone())
                                .or_default()
                                .insert(item.clone())
                            {
                                changed = true;
                            }
                            if active_features
                                .entry(cid.clone())
                                .or_default()
                                .insert(item.clone())
                            {
                                changed = true;
                            }
                        }
                    }
                }
            }

            // 2. Apply pending weak dep features (`dep?/feat`) whenever `dep` is enabled.
            if let Some(weak_set) = weak_dep_features.get(&cid).cloned() {
                for (dep_key, sub_feat) in weak_set {
                    for (raw_dep, target_opt) in draft
                        .raw_normal_deps
                        .iter()
                        .chain(draft.raw_build_deps.iter())
                    {
                        let dep_active = !raw_dep.optional
                            || enabled_optional_deps
                                .get(&cid)
                                .is_some_and(|s| s.contains(&raw_dep.dep_key));
                        if raw_dep.dep_key == dep_key
                            && dep_active
                            && let Some(target_id) = target_opt
                            && active_features
                                .entry(target_id.clone())
                                .or_default()
                                .insert(sub_feat.clone())
                        {
                            changed = true;
                        }
                    }
                }
            }

            // 3. Propagate features & reachability across active normal and build deps.
            for (raw_dep, target_opt) in draft
                .raw_normal_deps
                .iter()
                .chain(draft.raw_build_deps.iter())
            {
                let dep_active = !raw_dep.optional
                    || enabled_optional_deps
                        .get(&cid)
                        .is_some_and(|s| s.contains(&raw_dep.dep_key));
                if !dep_active {
                    continue;
                }
                let Some(target_id) = target_opt else {
                    continue;
                };
                if !drafts.contains_key(target_id) {
                    continue;
                }
                if active_crates.insert(target_id.clone()) {
                    changed = true;
                }
                if raw_dep.default_features
                    && drafts
                        .get(target_id)
                        .is_some_and(|t| t.defined_features.contains_key("default"))
                    && active_features
                        .entry(target_id.clone())
                        .or_default()
                        .insert("default".to_owned())
                {
                    changed = true;
                }
                for f in &raw_dep.features {
                    if active_features
                        .entry(target_id.clone())
                        .or_default()
                        .insert(f.clone())
                    {
                        changed = true;
                    }
                }
            }
        }

        if !changed {
            break;
        }
    }

    // Materialize final CargoLoweredCrate map.
    let mut crates = BTreeMap::new();
    for (id, draft) in drafts {
        let enabled_opt = enabled_optional_deps.get(&id);
        let mut normal_deps = Vec::new();
        let mut seen_normal = BTreeSet::new();

        if draft.has_manifest {
            for (raw_dep, target_opt) in &draft.raw_normal_deps {
                let dep_active = !raw_dep.optional
                    || enabled_opt.is_some_and(|s| s.contains(&raw_dep.dep_key));
                if !dep_active {
                    continue;
                }
                if let Some(target_id) = target_opt
                    && seen_normal.insert((raw_dep.extern_name.clone(), target_id.clone()))
                {
                    normal_deps.push(CargoLoweredDep {
                        extern_name: raw_dep.extern_name.clone(),
                        package_name: raw_dep.package_name.clone(),
                        target_id: target_id.clone(),
                    });
                }
            }
        } else {
            for (pkg_name, target_id) in &draft.lock_dep_targets {
                let extern_name = normalize_crate_ident(pkg_name);
                if seen_normal.insert((extern_name.clone(), target_id.clone())) {
                    normal_deps.push(CargoLoweredDep {
                        extern_name,
                        package_name: pkg_name.clone(),
                        target_id: target_id.clone(),
                    });
                }
            }
        }

        let mut build_deps = Vec::new();
        let mut seen_build = BTreeSet::new();
        for (raw_dep, target_opt) in &draft.raw_build_deps {
            let dep_active = !raw_dep.optional
                || enabled_opt.is_some_and(|s| s.contains(&raw_dep.dep_key));
            if !dep_active {
                continue;
            }
            if let Some(target_id) = target_opt
                && seen_build.insert((raw_dep.extern_name.clone(), target_id.clone()))
            {
                build_deps.push(CargoLoweredDep {
                    extern_name: raw_dep.extern_name.clone(),
                    package_name: raw_dep.package_name.clone(),
                    target_id: target_id.clone(),
                });
            }
        }

        let features = active_features.remove(&id).unwrap_or_default();

        crates.insert(
            id.clone(),
            CargoLoweredCrate {
                id,
                name: draft.name,
                crate_name: draft.crate_name,
                version: draft.version,
                edition: draft.edition,
                is_proc_macro: draft.is_proc_macro,
                is_external: draft.is_external,
                lib_root: draft.lib_root,
                bin_roots: draft.bin_roots,
                build_script: draft.build_script,
                manifest_dir: draft.manifest_dir,
                links: draft.links,
                features,
                normal_deps,
                build_deps,
            },
        );
    }

    Ok(CargoLoweredWorkspace {
        workspace_root: workspace_root.to_path_buf(),
        lockfile_version,
        crates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_pipelining::plan_pipelined_rust_graph;

    #[test]
    fn parse_cargo_lock_handles_v3_and_v4_versioned_dependency_specs() {
        let lock_v4 = r#"
version = 4

[[package]]
name = "demo-app"
version = "0.1.0"
dependencies = [
 "foo 0.1.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "syn 2.0.100",
]

[[package]]
name = "foo"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aaaa"

[[package]]
name = "syn"
version = "2.0.100"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "bbbb"
"#;
        let (ver, pkgs) = parse_cargo_lock(lock_v4).expect("parse v4 lock");
        assert_eq!(ver, 4);
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0].dependencies.len(), 2);

        let parsed_syn = parse_lock_dep_spec(&pkgs[0].dependencies[1]);
        assert_eq!(parsed_syn.name, "syn");
        assert_eq!(parsed_syn.version.as_deref(), Some("2.0.100"));
        assert!(parsed_syn.source.is_none());

        let parsed_foo = parse_lock_dep_spec(&pkgs[0].dependencies[0]);
        assert_eq!(parsed_foo.name, "foo");
        assert_eq!(parsed_foo.version.as_deref(), Some("0.1.0"));
        assert_eq!(
            parsed_foo.source.as_deref(),
            Some("registry+https://github.com/rust-lang/crates.io-index")
        );

        let lock_v3 = lock_v4.replace("version = 4", "version = 3");
        let (ver3, pkgs3) = parse_cargo_lock(&lock_v3).expect("parse v3 lock");
        assert_eq!(ver3, 3);
        assert_eq!(pkgs3.len(), 3);
    }

    #[test]
    fn real_mantle_workspace_lowers_cargo_lock_members_proc_macros_and_build_scripts() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let graph =
            lower_cargo_lock_workspace(workspace_root, &[]).expect("lower real mantle workspace");

        assert!(
            graph.lockfile_version == 3 || graph.lockfile_version == 4,
            "unexpected lockfile version {}",
            graph.lockfile_version
        );
        assert!(
            graph.workspace_crates >= 60,
            "expected >= 60 workspace crates in mantle, got {}",
            graph.workspace_crates
        );
        assert!(
            graph.external_crates >= 200,
            "expected >= 200 external crates in mantle, got {}",
            graph.external_crates
        );
        assert!(
            graph.proc_macros >= 1,
            "expected >= 1 proc-macro crate in mantle workspace/deps, got {}",
            graph.proc_macros
        );
        assert!(
            graph.build_scripts >= 1,
            "expected >= 1 build.rs script in mantle workspace/deps, got {}",
            graph.build_scripts
        );
        assert!(graph.total_edges > 500, "expected rich dependency graph");

        let root_node = graph
            .nodes
            .iter()
            .find(|n| n.name == "mantle")
            .expect("mantle root package must be present");
        assert!(root_node.is_workspace_member);
        assert_eq!(root_node.edition, "2024");
        assert!(root_node.src_root.is_some());

        let specs = to_pipelined_workspace_specs(&graph);
        assert!(
            specs.len() >= 60,
            "expected >= 60 pipelined specs from mantle workspace, got {}",
            specs.len()
        );
    }

    #[test]
    fn synthetic_workspace_and_local_registry_resolves_external_sources_build_rs_and_proc_macro() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        let reg = tmp.path().join("registry");

        // Workspace root Cargo.toml with glob members + root package.
        fs::create_dir_all(ws.join("src")).expect("mkdir ws/src");
        fs::create_dir_all(ws.join("crates/alpha/src")).expect("mkdir alpha");
        fs::create_dir_all(ws.join("crates/beta-macros/src")).expect("mkdir beta-macros");
        fs::create_dir_all(reg.join("ext-core-1.2.3/src")).expect("mkdir ext-core");
        fs::create_dir_all(reg.join("ext-derive-0.4.0/src")).expect("mkdir ext-derive");

        fs::write(
            ws.join("Cargo.toml"),
            r#"
[workspace]
members = ["crates/*"]

[workspace.package]
edition = "2024"
version = "0.2.0"

[package]
name = "demo-root"
version.workspace = true
edition.workspace = true
"#,
        )
        .expect("write root Cargo.toml");
        fs::write(ws.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

        fs::write(
            ws.join("crates/alpha/Cargo.toml"),
            r#"
[package]
name = "alpha"
version.workspace = true
edition.workspace = true
"#,
        )
        .expect("write alpha Cargo.toml");
        fs::write(ws.join("crates/alpha/src/lib.rs"), "pub fn a() -> u32 { 1 }\n")
            .expect("write alpha lib.rs");
        fs::write(ws.join("crates/alpha/build.rs"), "fn main() {}\n")
            .expect("write alpha build.rs");

        fs::write(
            ws.join("crates/beta-macros/Cargo.toml"),
            r#"
[package]
name = "beta-macros"
version.workspace = true
edition = "2021"

[lib]
proc-macro = true
"#,
        )
        .expect("write beta-macros Cargo.toml");
        fs::write(ws.join("crates/beta-macros/src/lib.rs"), "")
            .expect("write beta-macros lib.rs");

        fs::write(
            reg.join("ext-core-1.2.3/Cargo.toml"),
            r#"
[package]
name = "ext-core"
version = "1.2.3"
edition = "2021"
build = "custom_build.rs"
"#,
        )
        .expect("write ext-core Cargo.toml");
        fs::write(
            reg.join("ext-core-1.2.3/src/lib.rs"),
            "pub fn ext() -> u32 { 42 }\n",
        )
        .expect("write ext-core lib.rs");
        fs::write(reg.join("ext-core-1.2.3/custom_build.rs"), "fn main() {}\n")
            .expect("write ext-core custom_build.rs");

        fs::write(
            reg.join("ext-derive-0.4.0/Cargo.toml"),
            r#"
[package]
name = "ext-derive"
version = "0.4.0"
edition = "2021"

[lib]
proc-macro = true
"#,
        )
        .expect("write ext-derive Cargo.toml");
        fs::write(reg.join("ext-derive-0.4.0/src/lib.rs"), "")
            .expect("write ext-derive lib.rs");

        fs::write(
            ws.join("Cargo.lock"),
            r#"
version = 4

[[package]]
name = "demo-root"
version = "0.2.0"
dependencies = [
 "alpha",
 "beta-macros",
]

[[package]]
name = "alpha"
version = "0.2.0"
dependencies = [
 "ext-core 1.2.3 (registry+https://github.com/rust-lang/crates.io-index)",
 "ext-derive 0.4.0",
]

[[package]]
name = "beta-macros"
version = "0.2.0"

[[package]]
name = "ext-core"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1111"

[[package]]
name = "ext-derive"
version = "0.4.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2222"

[[package]]
name = "missing-ext"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "3333"
"#,
        )
        .expect("write Cargo.lock");

        let graph = lower_cargo_lock_workspace(&ws, &[reg.clone()]).expect("lower synthetic ws");
        assert_eq!(graph.lockfile_version, 4);
        assert_eq!(graph.workspace_crates, 3);
        assert_eq!(graph.external_crates, 3);
        assert_eq!(graph.proc_macros, 2);
        assert_eq!(graph.build_scripts, 2);
        assert_eq!(graph.unresolved_external_sources, 1);
        assert_eq!(graph.total_edges, 4);

        let ext_core = graph
            .nodes
            .iter()
            .find(|n| n.name == "ext-core")
            .expect("ext-core node");
        assert!(!ext_core.is_workspace_member);
        assert!(!ext_core.is_proc_macro);
        assert_eq!(
            ext_core.src_root.as_deref(),
            Some(reg.join("ext-core-1.2.3/src/lib.rs").as_path())
        );
        assert_eq!(
            ext_core.build_script.as_deref(),
            Some(reg.join("ext-core-1.2.3/custom_build.rs").as_path())
        );

        let ext_derive = graph
            .nodes
            .iter()
            .find(|n| n.name == "ext-derive")
            .expect("ext-derive node");
        assert!(ext_derive.is_proc_macro);
        assert!(ext_derive.src_root.is_some());

        let specs = to_pipelined_workspace_specs(&graph);
        assert_eq!(specs.len(), 3); // demo_root, alpha, ext_core (proc-macros + missing excluded)
        let plan =
            plan_pipelined_rust_graph(&specs, &tmp.path().join("out")).expect("plan pipelined");
        assert!(plan.nodes.len() >= 5);
    }

    #[test]
    fn vendor_plain_layout_and_unsupported_lockfile_version_are_handled() {
        let err = parse_cargo_lock("version = 2\n").expect_err("v2 lock must fail");
        assert!(err.to_string().contains("unsupported Cargo.lock version 2"));

        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::create_dir_all(ws.join("vendor/tiny-util/src")).expect("mkdir vendor/tiny-util");

        fs::write(
            ws.join("Cargo.toml"),
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"
"#,
        )
        .expect("write Cargo.toml");
        fs::write(ws.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

        fs::write(
            ws.join("vendor/tiny-util/Cargo.toml"),
            r#"
[package]
name = "tiny-util"
version = "0.3.1"
edition = "2021"
"#,
        )
        .expect("write vendor Cargo.toml");
        fs::write(ws.join("vendor/tiny-util/src/lib.rs"), "pub fn v() {}\n")
            .expect("write vendor lib.rs");

        fs::write(
            ws.join("Cargo.lock"),
            r#"
version = 3

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["tiny-util"]

[[package]]
name = "tiny-util"
version = "0.3.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "abcd"
"#,
        )
        .expect("write Cargo.lock");

        let graph = lower_cargo_lock_workspace(&ws, &[]).expect("lower vendored ws");
        assert_eq!(graph.workspace_crates, 1);
        assert_eq!(graph.external_crates, 1);
        assert_eq!(graph.unresolved_external_sources, 0);
        let util = graph
            .nodes
            .iter()
            .find(|n| n.name == "tiny-util")
            .expect("tiny-util node");
        assert_eq!(
            util.src_root.as_deref(),
            Some(ws.join("vendor/tiny-util/src/lib.rs").as_path())
        );
    }

    #[test]
    fn lower_cargo_lock_crates_unifies_features_renamed_deps_and_build_deps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("crates/app/src")).expect("mkdir app");
        fs::create_dir_all(ws.join("crates/core-lib/src")).expect("mkdir core-lib");
        fs::create_dir_all(ws.join("crates/build-helper/src")).expect("mkdir build-helper");

        fs::write(
            ws.join("Cargo.toml"),
            r#"
[workspace]
members = ["crates/app", "crates/core-lib", "crates/build-helper"]
resolver = "2"
"#,
        )
        .expect("write ws Cargo.toml");

        fs::write(
            ws.join("crates/build-helper/Cargo.toml"),
            r#"
[package]
name = "build-helper"
version = "0.1.0"
edition = "2021"
"#,
        )
        .expect("write build-helper Cargo.toml");
        fs::write(
            ws.join("crates/build-helper/src/lib.rs"),
            "pub fn tag() -> &'static str { \"bh\" }\n",
        )
        .expect("write build-helper lib.rs");

        fs::write(
            ws.join("crates/core-lib/Cargo.toml"),
            r#"
[package]
name = "core-lib"
version = "0.1.0"
edition = "2021"
links = "core_native"

[features]
default = ["base"]
base = []
turbo = ["fast"]
fast = []

[build-dependencies]
build-helper = { path = "../build-helper" }
"#,
        )
        .expect("write core-lib Cargo.toml");
        fs::write(
            ws.join("crates/core-lib/src/lib.rs"),
            "pub fn val() -> u32 { 7 }\n",
        )
        .expect("write core-lib lib.rs");
        fs::write(ws.join("crates/core-lib/build.rs"), "fn main() {}\n")
            .expect("write core-lib build.rs");

        fs::write(
            ws.join("crates/app/Cargo.toml"),
            r#"
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
my_core = { package = "core-lib", path = "../core-lib", features = ["turbo"] }
"#,
        )
        .expect("write app Cargo.toml");
        fs::write(ws.join("crates/app/src/main.rs"), "fn main() {}\n")
            .expect("write app main.rs");

        fs::write(
            ws.join("Cargo.lock"),
            r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["core-lib"]

[[package]]
name = "core-lib"
version = "0.1.0"
dependencies = ["build-helper"]

[[package]]
name = "build-helper"
version = "0.1.0"
"#,
        )
        .expect("write Cargo.lock");

        let lowered = lower_cargo_lock_crates(&ws, &[]).expect("lower crates");
        let app = lowered.crates.get("app@0.1.0").expect("app crate");
        assert!(!app.is_external);
        assert_eq!(app.bin_roots.len(), 1);
        assert_eq!(app.bin_roots[0].0, "app");
        assert_eq!(app.normal_deps.len(), 1);
        assert_eq!(app.normal_deps[0].extern_name, "my_core");
        assert_eq!(app.normal_deps[0].package_name, "core-lib");
        assert_eq!(app.normal_deps[0].target_id, "core-lib@0.1.0");

        let core = lowered.crates.get("core-lib@0.1.0").expect("core-lib crate");
        assert_eq!(core.links.as_deref(), Some("core_native"));
        assert!(core.features.contains("default"));
        assert!(core.features.contains("base"));
        assert!(core.features.contains("turbo"));
        assert!(core.features.contains("fast"));
        assert!(core.normal_deps.is_empty());
        assert_eq!(core.build_deps.len(), 1);
        assert_eq!(core.build_deps[0].extern_name, "build_helper");
        assert_eq!(core.build_deps[0].target_id, "build-helper@0.1.0");
    }
}
