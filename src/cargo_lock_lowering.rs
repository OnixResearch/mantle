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

fn normalize_crate_ident(name: &str) -> String {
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
}
