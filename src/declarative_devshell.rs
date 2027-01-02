//! Zero-Nix declarative devShell resolution for `mantle.devshell.ncl` (`mantle.devshell.v1`)
//! and unified repository manifests `mantle.ncl` (`mantle.repo.v1`).
//!
//! Evaluates the Nickel manifest in-process via [`crate::nickel_fast_eval::eval_nickel_fast`]
//! (zero `nix` and zero `nickel` subprocesses), resolves required/optional tools and
//! `pkg-config` directories from `PATH`, user/system profiles, and configured store roots,
//! and produces a [`crunch_shell::ShellSidecar`] ready for `mantle direnv export`.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use crunch_shell::ShellSidecar;
use serde::Deserialize;

use crate::errors::RunError;
use crate::nickel_fast_eval::NickelFastEvalRequest;
use crate::nickel_fast_eval::eval_nickel_fast;

const DEVSHELL_SCHEMA_V1: &str = "mantle.devshell.v1";
const REPO_MANIFEST_SCHEMA_V1: &str = "mantle.repo.v1";
const MAX_STORE_SCAN_ENTRIES: usize = 200_000;

#[derive(Debug, Deserialize)]
struct DeclarativeToolSpec {
    bin: String,
    #[serde(default)]
    store_name_prefixes: Vec<String>,
    #[serde(default)]
    exclude_patterns: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DeclarativePkgConfigSpec {
    pc_file: String,
    #[serde(default)]
    store_name_prefixes: Vec<String>,
    #[serde(default)]
    required_suffix: String,
    #[serde(default)]
    exclude_patterns: Vec<String>,
    #[serde(default = "default_pc_subdir")]
    subdir: String,
}

fn default_pc_subdir() -> String {
    "lib/pkgconfig".to_string()
}

#[derive(Debug, Default, Deserialize)]
struct DeclarativeEnvPolicy {
    #[serde(default, rename = "RUSTC_WRAPPER")]
    rustc_wrapper: String,
    #[serde(default, rename = "CARGO_INCREMENTAL")]
    cargo_incremental: String,
    #[serde(default, rename = "TMPDIR")]
    tmpdir: String,
    #[serde(default = "default_true", rename = "OPENSSL_PKG_CONFIG_AUTO")]
    openssl_pkg_config_auto: bool,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct DeclarativeDevShell {
    schema: String,
    #[serde(default)]
    store_roots: Vec<String>,
    #[serde(default)]
    required_tools: BTreeMap<String, DeclarativeToolSpec>,
    #[serde(default)]
    optional_tools: BTreeMap<String, DeclarativeToolSpec>,
    #[serde(default)]
    pkgconfig_deps: BTreeMap<String, DeclarativePkgConfigSpec>,
    #[serde(default)]
    env_policy: DeclarativeEnvPolicy,
}

#[derive(Debug, Deserialize)]
struct DeclarativeRepoManifest {
    #[serde(rename = "devShell")]
    dev_shell: DeclarativeDevShell,
}

/// Discover and resolve a declarative zero-Nix devShell from `mantle.devshell.ncl`
/// or `mantle.ncl` in `project_dir`, returning `Ok(None)` if neither manifest exists.
pub(crate) fn try_resolve_declarative_devshell(project_dir: &Path) -> Result<Option<ShellSidecar>, RunError> {
    let manifest_path = if project_dir.join("mantle.devshell.ncl").is_file() {
        project_dir.join("mantle.devshell.ncl")
    } else if project_dir.join("mantle.ncl").is_file() {
        project_dir.join("mantle.ncl")
    } else {
        return Ok(None);
    };

    let import_paths = vec![project_dir.to_path_buf()];
    let eval_res = eval_nickel_fast(&NickelFastEvalRequest {
        file: &manifest_path,
        field: None,
        fields: &[],
        import_paths: &import_paths,
        allow_roots: &[],
        cache_dir: None,
        is_no_cache: false,
        peers: None,
        host: None,
        is_receipt: false,
        stdlib_dir_override: None,
        ram_cache: None,
        projection_ram_cache: None,
        existing_cas_session: None,
    })?;

    let Some(spec) = parse_devshell_json(&eval_res.json)? else {
        return Ok(None);
    };
    Ok(Some(build_sidecar_from_spec(&spec)))
}

fn parse_devshell_json(raw_json: &str) -> Result<Option<DeclarativeDevShell>, RunError> {
    let value: serde_json::Value = serde_json::from_str(raw_json)
        .map_err(|err| RunError::Eval(format!("parsing declarative devShell JSON: {err}")))?;
    let schema = value.get("schema").and_then(serde_json::Value::as_str).unwrap_or("");
    if schema == DEVSHELL_SCHEMA_V1 {
        let devshell: DeclarativeDevShell = serde_json::from_value(value)
            .map_err(|err| RunError::Eval(format!("invalid mantle.devshell.v1 manifest: {err}")))?;
        return Ok(Some(devshell));
    }
    if schema == REPO_MANIFEST_SCHEMA_V1 {
        let repo: DeclarativeRepoManifest = serde_json::from_value(value)
            .map_err(|err| RunError::Eval(format!("invalid mantle.repo.v1 manifest: {err}")))?;
        if repo.dev_shell.schema != DEVSHELL_SCHEMA_V1 {
            return Err(RunError::Eval(format!(
                "mantle.repo.v1 devShell has unexpected schema '{}'",
                repo.dev_shell.schema
            )));
        }
        return Ok(Some(repo.dev_shell));
    }
    Ok(None)
}

fn build_sidecar_from_spec(spec: &DeclarativeDevShell) -> ShellSidecar {
    let search_dirs = host_search_dirs();
    let mut path_entries: Vec<PathBuf> = Vec::new();
    let mut unresolved_tools: Vec<(&str, &DeclarativeToolSpec)> = Vec::new();
    let mut resolved_tools: BTreeMap<String, PathBuf> = BTreeMap::new();

    for (name, tool) in spec.required_tools.iter().chain(spec.optional_tools.iter()) {
        if let Some(found) = resolve_tool_fast(name, &tool.bin, &search_dirs) {
            push_unique_parent(&mut path_entries, &found);
            resolved_tools.insert(name.clone(), found);
        } else {
            unresolved_tools.push((name.as_str(), tool));
        }
    }

    let mut pc_dirs: Vec<String> = Vec::new();
    let mut unresolved_pc: Vec<&DeclarativePkgConfigSpec> = Vec::new();
    if spec.env_policy.openssl_pkg_config_auto {
        for pc in spec.pkgconfig_deps.values() {
            if let Some(dir) = resolve_pkgconfig_from_env(&pc.pc_file) {
                push_unique_string(&mut pc_dirs, dir);
            } else {
                unresolved_pc.push(pc);
            }
        }
    }

    if !unresolved_tools.is_empty() || !unresolved_pc.is_empty() {
        let store_entries = scan_store_roots(&spec.store_roots);
        for (name, tool) in unresolved_tools {
            if let Some(found) = pick_tool_in_store(&store_entries, tool) {
                push_unique_parent(&mut path_entries, &found);
                resolved_tools.insert(name.to_string(), found);
            }
        }
        for pc in unresolved_pc {
            if let Some(dir) = pick_pkgconfig_in_store(&store_entries, pc) {
                push_unique_string(&mut pc_dirs, dir);
            }
        }
    }

    let env = assemble_env(spec, &resolved_tools, &pc_dirs);
    ShellSidecar { version: 1, env, path_entries, hook: None }
}

fn assemble_env(
    spec: &DeclarativeDevShell,
    resolved_tools: &BTreeMap<String, PathBuf>,
    pc_dirs: &[String],
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("MANTLE_DEVSHELL_SCHEMA".to_string(), spec.schema.clone());
    env.insert("MANTLE_DEVSHELL_ZERO_NIX".to_string(), "1".to_string());
    if !spec.env_policy.cargo_incremental.is_empty() {
        env.insert("CARGO_INCREMENTAL".to_string(), spec.env_policy.cargo_incremental.clone());
    }
    if !spec.env_policy.tmpdir.is_empty() {
        env.insert("TMPDIR".to_string(), spec.env_policy.tmpdir.clone());
    }
    env.insert("RUSTC_WRAPPER".to_string(), spec.env_policy.rustc_wrapper.clone());
    if !pc_dirs.is_empty() {
        env.insert("PKG_CONFIG_PATH".to_string(), pc_dirs.join(":"));
    }
    if let Some(cc) = resolved_tools.get("clang") {
        env.insert("CC".to_string(), cc.to_string_lossy().into_owned());
    }
    if let Some(ar) = resolved_tools.get("ar") {
        env.insert("AR".to_string(), ar.to_string_lossy().into_owned());
    }
    if let Some(pc) = resolved_tools.get("pkg-config") {
        env.insert("PKG_CONFIG".to_string(), pc.to_string_lossy().into_owned());
    }
    env
}

fn host_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(path_env) = std::env::var("PATH") {
        for entry in std::env::split_paths(&path_env) {
            if !entry.as_os_str().is_empty() {
                dirs.push(entry);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(&home).join(".local/bin"));
        dirs.push(PathBuf::from(&home).join(".cargo/bin"));
    }
    if let Ok(user) = std::env::var("USER") {
        dirs.push(PathBuf::from(format!("/etc/profiles/per-user/{user}/bin")));
    }
    dirs.push(PathBuf::from("/run/current-system/sw/bin"));
    dirs
}

fn resolve_tool_fast(name: &str, bin: &str, search_dirs: &[PathBuf]) -> Option<PathBuf> {
    let env_key = format!("{}_BIN", name.replace('-', "_").to_ascii_uppercase());
    if let Ok(override_path) = std::env::var(&env_key) {
        let p = PathBuf::from(override_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    for dir in search_dirs {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_pkgconfig_from_env(pc_file: &str) -> Option<String> {
    let existing = std::env::var("PKG_CONFIG_PATH").ok()?;
    for dir in existing.split(':') {
        if !dir.is_empty() && Path::new(dir).join(pc_file).is_file() {
            return Some(dir.to_string());
        }
    }
    None
}

fn scan_store_roots(store_roots: &[String]) -> Vec<(String, PathBuf)> {
    let mut entries = Vec::new();
    for root in store_roots {
        let Ok(read_dir) = std::fs::read_dir(root) else {
            continue;
        };
        for item in read_dir.flatten() {
            if entries.len() >= MAX_STORE_SCAN_ENTRIES {
                break;
            }
            let path = item.path();
            if !path.is_dir() {
                continue;
            }
            let name = item.file_name().to_string_lossy().into_owned();
            entries.push((name, path));
        }
    }
    entries
}

fn store_name_key(base_name: &str) -> &str {
    base_name.get(33..).unwrap_or(base_name)
}

fn pick_tool_in_store(entries: &[(String, PathBuf)], tool: &DeclarativeToolSpec) -> Option<PathBuf> {
    for prefix in &tool.store_name_prefixes {
        let mut matches: Vec<(&str, &PathBuf)> = entries
            .iter()
            .filter_map(|(base, path)| {
                let key = store_name_key(base);
                let excluded = tool.exclude_patterns.iter().any(|ex| base.contains(ex.as_str()));
                if key.starts_with(prefix.as_str()) && !excluded { Some((key, path)) } else { None }
            })
            .collect();
        matches.sort_by(|a, b| b.0.cmp(a.0));
        for (_, dir) in matches {
            let bin_path = dir.join("bin").join(&tool.bin);
            if bin_path.is_file() {
                return Some(bin_path);
            }
        }
    }
    None
}

fn pick_pkgconfig_in_store(entries: &[(String, PathBuf)], pc: &DeclarativePkgConfigSpec) -> Option<String> {
    for prefix in &pc.store_name_prefixes {
        let mut matches: Vec<(&str, &PathBuf)> = entries
            .iter()
            .filter_map(|(base, path)| {
                let key = store_name_key(base);
                let suffix_ok = pc.required_suffix.is_empty() || key.ends_with(pc.required_suffix.as_str());
                let excluded = pc.exclude_patterns.iter().any(|ex| base.contains(ex.as_str()));
                if key.starts_with(prefix.as_str()) && suffix_ok && !excluded { Some((key, path)) } else { None }
            })
            .collect();
        matches.sort_by(|a, b| b.0.cmp(a.0));
        for (_, dir) in matches {
            let pc_dir = dir.join(&pc.subdir);
            if pc_dir.join(&pc.pc_file).is_file() {
                return Some(pc_dir.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn push_unique_parent(path_entries: &mut Vec<PathBuf>, bin_path: &Path) {
    if let Some(parent) = bin_path.parent() {
        let parent_buf = parent.to_path_buf();
        if !path_entries.contains(&parent_buf) {
            path_entries.push(parent_buf);
        }
    }
}

fn push_unique_string(items: &mut Vec<String>, value: String) {
    if !items.contains(&value) {
        items.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_mantle_devshell_v1_manifest_without_nix() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let fake_store = tmp.path().join("store");
        let tool_bin = fake_store.join("00000000000000000000000000000000-demo-tool-1.0/bin");
        let pc_dir = fake_store.join("00000000000000000000000000000000-demo-lib-1.0-dev/lib/pkgconfig");
        std::fs::create_dir_all(&tool_bin).expect("create tool bin");
        std::fs::create_dir_all(&pc_dir).expect("create pc dir");
        std::fs::write(tool_bin.join("demo-tool"), "#!/bin/sh\n").expect("write tool");
        std::fs::write(pc_dir.join("demo.pc"), "Name: demo\n").expect("write pc");

        let manifest = format!(
            r#"{{
  schema = "mantle.devshell.v1",
  nix_invocations_allowed = 0,
  store_roots = ["{}"],
  required_tools = {{
    demo = {{
      bin = "demo-tool",
      description = "demo tool",
      store_name_prefixes = ["demo-tool-"],
      exclude_patterns = [".drv"],
    }},
  }},
  optional_tools = {{}},
  pkgconfig_deps = {{
    demo-dev = {{
      package = "demo",
      pc_file = "demo.pc",
      description = "demo pc",
      store_name_prefixes = ["demo-lib-"],
      required_suffix = "-dev",
      exclude_patterns = [".drv"],
      subdir = "lib/pkgconfig",
    }},
  }},
  env_policy = {{
    RUSTC_WRAPPER = "",
    CARGO_INCREMENTAL = "0",
    TMPDIR = "/tmp",
    OPENSSL_PKG_CONFIG_AUTO = true,
  }},
}}"#,
            fake_store.display()
        );
        std::fs::write(tmp.path().join("mantle.devshell.ncl"), manifest).expect("write manifest");

        let sidecar = try_resolve_declarative_devshell(tmp.path())
            .expect("resolve devshell")
            .expect("sidecar present");
        assert_eq!(sidecar.env.get("MANTLE_DEVSHELL_SCHEMA").map(String::as_str), Some("mantle.devshell.v1"));
        assert_eq!(sidecar.env.get("MANTLE_DEVSHELL_ZERO_NIX").map(String::as_str), Some("1"));
        assert_eq!(sidecar.env.get("CARGO_INCREMENTAL").map(String::as_str), Some("0"));
        assert!(sidecar.path_entries.contains(&tool_bin));
        assert_eq!(
            sidecar.env.get("PKG_CONFIG_PATH").map(String::as_str),
            Some(pc_dir.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn resolves_mantle_repo_v1_manifest_without_mantle_devshell_file() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let manifest = r#"{
  schema = "mantle.repo.v1",
  devShell = {
    schema = "mantle.devshell.v1",
    nix_invocations_allowed = 0,
    store_roots = [],
    required_tools = {},
    optional_tools = {},
    pkgconfig_deps = {},
    env_policy = {
      RUSTC_WRAPPER = "",
      CARGO_INCREMENTAL = "0",
      TMPDIR = "/tmp",
      OPENSSL_PKG_CONFIG_AUTO = true,
    },
  },
}"#;
        std::fs::write(tmp.path().join("mantle.ncl"), manifest).expect("write mantle.ncl");

        let sidecar = try_resolve_declarative_devshell(tmp.path())
            .expect("resolve mantle.ncl")
            .expect("sidecar present");
        assert_eq!(sidecar.env.get("MANTLE_DEVSHELL_SCHEMA").map(String::as_str), Some("mantle.devshell.v1"));
        assert_eq!(sidecar.env.get("MANTLE_DEVSHELL_ZERO_NIX").map(String::as_str), Some("1"));
    }

    #[test]
    fn returns_none_when_no_declarative_manifest_exists() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        assert!(try_resolve_declarative_devshell(tmp.path()).expect("ok").is_none());
    }
}
