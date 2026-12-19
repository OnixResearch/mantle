//! End-to-end Cargo Workspace + External Registry + `build.rs` + `proc-macro` +
//! Feature-Flag Parallel DAG Executor with `.cas/` Action Caching.
//!
//! Executes a lowered [`crate::cargo_lock_lowering::CargoLoweredWorkspace`] directly
//! via `rustc` (without invoking `cargo`):
//!
//! 1. **Stage 1 (`build.rs`)**: compiles and runs custom build scripts against their
//!    `[build-dependencies]` with full Cargo environment variables, parses `cargo:` /
//!    `cargo::` directives, and caches directives + `OUT_DIR` under
//!    `out_dir/.cas/build_script/<key>/`.
//! 2. **Stage 2 (`proc-macro`)**: compiles proc-macro crates with
//!    `--crate-type proc-macro --extern proc_macro` and `-C metadata=<pkg>-<ver>`
//!    into shared libraries cached under `out_dir/.cas/crate/<key>/`.
//! 3. **Stage 3 (`lib` crates)**: compiles external registry (`~/.cargo/registry/src/*`)
//!    and workspace library crates in parallel topological waves with feature `--cfg`
//!    flags, `--cap-lints allow` for external crates, `OUT_DIR` + `build.rs`
//!    `rustc-cfg`/`rustc-env`, and `.cas/crate/<key>/` hardlink/copy caching.
//! 4. **Stage 4 (`bin` crates)**: links workspace binaries to `out_dir/bin/<bin_name>`
//!    with transitive library search paths, `build.rs` `link-lib`/`link-search` flags,
//!    and `.cas/bin/<key>/` caching.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::cargo_lock_lowering::{
    CargoLoweredCrate, CargoLoweredWorkspace, lower_cargo_lock_crates, normalize_crate_ident,
};
use crate::errors::RunError;

const BUILD_SCRIPT_CAS_DOMAIN: &str = "mantle.cargo-exec.build-script.v1";
const CRATE_CAS_DOMAIN: &str = "mantle.cargo-exec.crate.v1";
const BIN_CAS_DOMAIN: &str = "mantle.cargo-exec.bin.v1";
const MAX_DIR_WALK_FILES: usize = 50_000;

/// Summary report of an end-to-end Cargo workspace build execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CargoFullBuildReport {
    pub executed_build_scripts: usize,
    pub compiled_proc_macros: usize,
    pub compiled_external_crates: usize,
    pub compiled_workspace_libs: usize,
    pub linked_bins: usize,
    pub cas_hits: usize,
    pub binary_outputs: BTreeMap<String, PathBuf>,
    pub elapsed_ms: u64,
}

/// Parsed directives and `OUT_DIR` digest produced by a `build.rs` execution.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildScriptDirectives {
    pub rustc_cfg: Vec<String>,
    pub rustc_env: Vec<(String, String)>,
    pub link_libs: Vec<String>,
    pub link_search: Vec<String>,
    pub rerun_if_changed: Vec<String>,
    pub out_dir_hash: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct CachedCrateMeta {
    filename: String,
    artifact_hash: String,
}

#[derive(Clone, Debug)]
struct CompiledArtifact {
    path: PathBuf,
    hash: String,
}

#[derive(Clone, Debug)]
struct ResolvedBuildScript {
    out_dir: PathBuf,
    directives: BuildScriptDirectives,
}

#[derive(Clone, Debug)]
struct RustcToolchain {
    rustc: String,
    host_triple: String,
    version_fingerprint: String,
    num_jobs: usize,
    fast_linker_tag: String,
    fast_linker_args: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum ActionId {
    BuildScript(String),
    CompileCrate(String),
    LinkBin {
        crate_id: String,
        bin_name: String,
        bin_root: PathBuf,
    },
}

enum ActionOutcome {
    BuildScript {
        crate_id: String,
        result: ResolvedBuildScript,
        cas_hit: bool,
    },
    CompileCrate {
        crate_id: String,
        artifact: CompiledArtifact,
        is_proc_macro: bool,
        is_external: bool,
        cas_hit: bool,
    },
    LinkBin {
        bin_name: String,
        bin_path: PathBuf,
        cas_hit: bool,
    },
}

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn feed_str(hasher: &mut blake3::Hasher, s: &str) {
    feed(hasher, s.as_bytes());
}

fn find_executable_in_path(bin_name: &str) -> bool {
    let Some(path_os) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_os) {
        let candidate = dir.join(bin_name);
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        return true;
    }
    false
}

/// Detects an available fast linker (`wild` -> `mold` -> `ld.lld`/`lld`),
/// honoring `MANTLE_LINKER` when set, and returns `(linker_tag, rustc_args)`.
fn detect_fast_linker_args() -> (String, Vec<String>) {
    if let Ok(raw) = std::env::var("MANTLE_LINKER") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let lower = trimmed.to_ascii_lowercase();
            if matches!(lower.as_str(), "default" | "ld" | "none" | "off") {
                return ("default".to_owned(), Vec::new());
            }
            let fuse_arg = match lower.as_str() {
                "wild" | "mold" | "lld" => lower,
                "ld.lld" => "lld".to_owned(),
                _ => trimmed.to_owned(),
            };
            return (
                format!("fuse-ld={fuse_arg}"),
                vec!["-C".to_owned(), format!("link-arg=-fuse-ld={fuse_arg}")],
            );
        }
    }

    for (bin_name, fuse_name) in [
        ("wild", "wild"),
        ("mold", "mold"),
        ("ld.lld", "lld"),
        ("lld", "lld"),
    ] {
        if find_executable_in_path(bin_name) {
            return (
                format!("fuse-ld={fuse_name}"),
                vec!["-C".to_owned(), format!("link-arg=-fuse-ld={fuse_name}")],
            );
        }
    }

    ("default".to_owned(), Vec::new())
}

fn probe_rustc_toolchain() -> Result<RustcToolchain, RunError> {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let output = Command::new(&rustc)
        .arg("-vV")
        .output()
        .map_err(|err| internal(format!("failed to invoke `{rustc} -vV`: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(internal(format!("`{rustc} -vV` failed: {stderr}")));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let host_triple = stdout
        .lines()
        .find_map(|line| line.strip_prefix("host:").map(str::trim))
        .unwrap_or("x86_64-unknown-linux-gnu")
        .to_owned();
    let num_jobs = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4);
    let (fast_linker_tag, fast_linker_args) = detect_fast_linker_args();

    Ok(RustcToolchain {
        rustc,
        host_triple,
        version_fingerprint: stdout,
        num_jobs,
        fast_linker_tag,
        fast_linker_args,
    })
}

fn dylib_extension() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(target_os = "windows") {
        "dll"
    } else {
        "so"
    }
}

fn sanitize_path_component(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn short_id_hash(id: &str) -> String {
    let hex = blake3::hash(id.as_bytes()).to_hex();
    hex[..12].to_owned()
}

fn hash_file(path: &Path) -> Result<String, RunError> {
    let bytes = fs::read(path)
        .map_err(|err| internal(format!("failed to read {}: {err}", path.display())))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn collect_sorted_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), RunError> {
    if !root.exists() {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|err| internal(format!("failed to read dir {}: {err}", dir.display())))?;
        let mut children = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| {
                internal(format!("failed to read dir entry in {}: {err}", dir.display()))
            })?;
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && (name == "target" || name == ".git" || name == ".cas")
            {
                continue;
            }
            children.push(path);
        }
        children.sort();
        for path in children {
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                if out.len() >= MAX_DIR_WALK_FILES {
                    return Err(internal(format!(
                        "directory {} exceeded max file walk limit ({MAX_DIR_WALK_FILES})",
                        root.display()
                    )));
                }
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(())
}

fn hash_directory_tree(dir: &Path) -> Result<String, RunError> {
    let mut files = Vec::new();
    collect_sorted_files(dir, &mut files)?;
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, "dir-tree.v1");
    for file in files {
        let rel = file.strip_prefix(dir).unwrap_or(&file);
        feed_str(&mut hasher, &rel.to_string_lossy());
        let bytes = fs::read(&file)
            .map_err(|err| internal(format!("failed to read {}: {err}", file.display())))?;
        feed(&mut hasher, &bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn hash_crate_sources(crate_info: &CargoLoweredCrate, extra_files: &[PathBuf]) -> Result<String, RunError> {
    let mut files = Vec::new();
    let manifest = crate_info.manifest_dir.join("Cargo.toml");
    if manifest.is_file() {
        files.push(manifest);
    }
    if let Some(bs) = &crate_info.build_script
        && bs.is_file()
    {
        files.push(bs.clone());
    }
    let src_dir = crate_info.manifest_dir.join("src");
    if src_dir.is_dir() {
        collect_sorted_files(&src_dir, &mut files)?;
    }
    if let Some(lib) = &crate_info.lib_root
        && lib.is_file()
    {
        files.push(lib.clone());
    }
    for (_, bin_root) in &crate_info.bin_roots {
        if bin_root.is_file() {
            files.push(bin_root.clone());
        }
    }
    for extra in extra_files {
        if extra.is_file() {
            files.push(extra.clone());
        } else if extra.is_dir() {
            collect_sorted_files(extra, &mut files)?;
        }
    }
    files.sort();
    files.dedup();

    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, "crate-sources.v1");
    for file in files {
        let rel = file.strip_prefix(&crate_info.manifest_dir).unwrap_or(&file);
        feed_str(&mut hasher, &rel.to_string_lossy());
        let bytes = fs::read(&file)
            .map_err(|err| internal(format!("failed to read source {}: {err}", file.display())))?;
        feed(&mut hasher, &bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn link_or_copy_file(src: &Path, dst: &Path) -> Result<(), RunError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            internal(format!(
                "failed to create parent directory {}: {err}",
                parent.display()
            ))
        })?;
    }
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    if fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst).map_err(|err| {
        internal(format!(
            "failed to copy {} -> {}: {err}",
            src.display(),
            dst.display()
        ))
    })?;
    Ok(())
}

fn sync_dir_tree(src_dir: &Path, dst_dir: &Path) -> Result<(), RunError> {
    if dst_dir.exists() {
        fs::remove_dir_all(dst_dir).map_err(|err| {
            internal(format!(
                "failed to clear directory {}: {err}",
                dst_dir.display()
            ))
        })?;
    }
    fs::create_dir_all(dst_dir).map_err(|err| {
        internal(format!(
            "failed to create directory {}: {err}",
            dst_dir.display()
        ))
    })?;
    if !src_dir.is_dir() {
        return Ok(());
    }
    let mut files = Vec::new();
    collect_sorted_files(src_dir, &mut files)?;
    for file in files {
        let rel = file.strip_prefix(src_dir).unwrap_or(&file);
        let target = dst_dir.join(rel);
        link_or_copy_file(&file, &target)?;
    }
    Ok(())
}

/// Parses `build.rs` stdout directives (`cargo:...` and `cargo::...`).
#[must_use]
pub fn parse_build_script_stdout(stdout: &str) -> BuildScriptDirectives {
    let mut out = BuildScriptDirectives::default();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        let directive = if let Some(rest) = line.strip_prefix("cargo::") {
            rest
        } else if let Some(rest) = line.strip_prefix("cargo:") {
            rest
        } else {
            continue;
        };

        if let Some(val) = directive.strip_prefix("rustc-cfg=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.rustc_cfg.push(trimmed.to_owned());
            }
        } else if let Some(val) = directive.strip_prefix("rustc-env=") {
            if let Some((k, v)) = val.split_once('=') {
                out.rustc_env.push((k.trim().to_owned(), v.to_owned()));
            }
        } else if let Some(val) = directive.strip_prefix("rustc-link-lib=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.link_libs.push(trimmed.to_owned());
            }
        } else if let Some(val) = directive.strip_prefix("rustc-link-search=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.link_search.push(trimmed.to_owned());
            }
        } else if let Some(val) = directive.strip_prefix("rerun-if-changed=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.rerun_if_changed.push(trimmed.to_owned());
            }
        }
    }
    out
}

fn split_semver(version: &str) -> (String, String, String, String) {
    let (core, pre) = match version.split_once('-') {
        Some((c, p)) => (c, p.to_owned()),
        None => (version, String::new()),
    };
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or("0").to_owned();
    let minor = parts.next().unwrap_or("0").to_owned();
    let patch = parts.next().unwrap_or("0").to_owned();
    (major, minor, patch, pre)
}

fn apply_cargo_pkg_env(cmd: &mut Command, crate_info: &CargoLoweredCrate) {
    let (major, minor, patch, pre) = split_semver(&crate_info.version);
    cmd.env("CARGO_MANIFEST_DIR", &crate_info.manifest_dir)
        .env("CARGO_PKG_NAME", &crate_info.name)
        .env("CARGO_PKG_VERSION", &crate_info.version)
        .env("CARGO_PKG_VERSION_MAJOR", major)
        .env("CARGO_PKG_VERSION_MINOR", minor)
        .env("CARGO_PKG_VERSION_PATCH", patch)
        .env("CARGO_PKG_VERSION_PRE", pre)
        .env("CARGO_CRATE_NAME", &crate_info.crate_name);
}

fn feature_env_key(feature: &str) -> String {
    let normalized: String = feature
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("CARGO_FEATURE_{normalized}")
}

fn collect_reachable_crates(workspace: &CargoLoweredWorkspace) -> BTreeSet<String> {
    let mut reachable = BTreeSet::new();
    let mut queue = VecDeque::new();
    for (id, info) in &workspace.crates {
        if !info.is_external && reachable.insert(id.clone()) {
            queue.push_back(id.clone());
        }
    }
    while let Some(id) = queue.pop_front() {
        let Some(info) = workspace.crates.get(&id) else {
            continue;
        };
        for dep in info.normal_deps.iter().chain(info.build_deps.iter()) {
            if workspace.crates.contains_key(&dep.target_id)
                && reachable.insert(dep.target_id.clone())
            {
                queue.push_back(dep.target_id.clone());
            }
        }
    }
    reachable
}

fn collect_transitive_dep_ids(
    start_id: &str,
    workspace: &CargoLoweredWorkspace,
) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(start_id.to_owned());
    while let Some(id) = queue.pop_front() {
        if !visited.insert(id.clone()) {
            continue;
        }
        if let Some(info) = workspace.crates.get(&id) {
            for dep in &info.normal_deps {
                if !visited.contains(&dep.target_id) {
                    queue.push_back(dep.target_id.clone());
                }
            }
        }
    }
    visited
}

fn compute_build_script_cas_key(
    toolchain: &RustcToolchain,
    crate_info: &CargoLoweredCrate,
    build_dep_hashes: &[(String, String)],
) -> Result<String, RunError> {
    let source_hash = hash_crate_sources(crate_info, &[])?;
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, BUILD_SCRIPT_CAS_DOMAIN);
    feed_str(&mut hasher, &toolchain.version_fingerprint);
    feed_str(&mut hasher, &toolchain.host_triple);
    feed_str(&mut hasher, &crate_info.id);
    feed_str(&mut hasher, &crate_info.edition);
    feed_str(&mut hasher, &crate_info.manifest_dir.to_string_lossy());
    for feat in &crate_info.features {
        feed_str(&mut hasher, feat);
    }
    feed_str(&mut hasher, &source_hash);
    for (dep_name, dep_hash) in build_dep_hashes {
        feed_str(&mut hasher, dep_name);
        feed_str(&mut hasher, dep_hash);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn execute_build_script_action(
    toolchain: &RustcToolchain,
    crate_info: &CargoLoweredCrate,
    out_dir: &Path,
    deps_dir: &Path,
    compiled_artifacts: &BTreeMap<String, CompiledArtifact>,
) -> Result<(ResolvedBuildScript, bool), RunError> {
    let build_script_path = crate_info.build_script.as_ref().ok_or_else(|| {
        internal(format!(
            "crate {} scheduled for build.rs without build_script path",
            crate_info.id
        ))
    })?;

    let mut build_dep_hashes = Vec::new();
    let mut build_dep_externs = Vec::new();
    for dep in &crate_info.build_deps {
        if let Some(art) = compiled_artifacts.get(&dep.target_id) {
            build_dep_hashes.push((dep.extern_name.clone(), art.hash.clone()));
            build_dep_externs.push((dep.extern_name.clone(), art.path.clone()));
        }
    }
    build_dep_hashes.sort();

    let cas_key = compute_build_script_cas_key(toolchain, crate_info, &build_dep_hashes)?;
    let cas_entry = out_dir.join(".cas").join("build_script").join(&cas_key);
    let cas_directives_path = cas_entry.join("directives.json");
    let cas_out_dir = cas_entry.join("out_dir");

    let build_work_dir = out_dir
        .join("build")
        .join(sanitize_path_component(&crate_info.id));
    let script_out_dir = build_work_dir.join("out");

    if cas_directives_path.is_file() && cas_out_dir.is_dir() {
        let json = fs::read_to_string(&cas_directives_path).map_err(|err| {
            internal(format!(
                "failed to read cached build.rs directives {}: {err}",
                cas_directives_path.display()
            ))
        })?;
        let directives: BuildScriptDirectives = serde_json::from_str(&json).map_err(|err| {
            internal(format!(
                "failed to parse cached build.rs directives {}: {err}",
                cas_directives_path.display()
            ))
        })?;
        sync_dir_tree(&cas_out_dir, &script_out_dir)?;
        return Ok((
            ResolvedBuildScript {
                out_dir: script_out_dir,
                directives,
            },
            true,
        ));
    }

    fs::create_dir_all(&build_work_dir).map_err(|err| {
        internal(format!(
            "failed to create build script dir {}: {err}",
            build_work_dir.display()
        ))
    })?;
    if script_out_dir.exists() {
        fs::remove_dir_all(&script_out_dir).map_err(|err| {
            internal(format!(
                "failed to reset OUT_DIR {}: {err}",
                script_out_dir.display()
            ))
        })?;
    }
    fs::create_dir_all(&script_out_dir).map_err(|err| {
        internal(format!(
            "failed to create OUT_DIR {}: {err}",
            script_out_dir.display()
        ))
    })?;

    let script_bin = build_work_dir.join("build_script_build");
    let mut compile_cmd = Command::new(&toolchain.rustc);
    compile_cmd
        .arg("--crate-name")
        .arg("build_script_build")
        .arg("--crate-type")
        .arg("bin")
        .arg("--edition")
        .arg(&crate_info.edition)
        .arg(build_script_path)
        .arg("-o")
        .arg(&script_bin)
        .arg("-L")
        .arg(format!("dependency={}", deps_dir.display()));

    if crate_info.is_external {
        compile_cmd.arg("--cap-lints").arg("allow");
    }
    for feat in &crate_info.features {
        compile_cmd.arg("--cfg").arg(format!("feature=\"{feat}\""));
    }
    for (extern_name, art_path) in &build_dep_externs {
        compile_cmd
            .arg("--extern")
            .arg(format!("{extern_name}={}", art_path.display()));
    }
    apply_cargo_pkg_env(&mut compile_cmd, crate_info);

    let compile_out = compile_cmd.output().map_err(|err| {
        internal(format!(
            "failed to spawn rustc for build.rs of {}: {err}",
            crate_info.id
        ))
    })?;
    if !compile_out.status.success() {
        let stderr = String::from_utf8_lossy(&compile_out.stderr);
        return Err(internal(format!(
            "failed to compile build.rs for {}: {stderr}",
            crate_info.id
        )));
    }

    let mut run_cmd = Command::new(&script_bin);
    run_cmd
        .current_dir(&crate_info.manifest_dir)
        .env("OUT_DIR", &script_out_dir)
        .env("TARGET", &toolchain.host_triple)
        .env("HOST", &toolchain.host_triple)
        .env("OPT_LEVEL", "0")
        .env("PROFILE", "debug")
        .env("DEBUG", "true")
        .env("NUM_JOBS", toolchain.num_jobs.to_string())
        .env("RUSTC", &toolchain.rustc)
        .env("CARGO_CFG_TARGET_OS", std::env::consts::OS)
        .env("CARGO_CFG_TARGET_ARCH", std::env::consts::ARCH)
        .env("CARGO_CFG_TARGET_FAMILY", std::env::consts::FAMILY);
    if cfg!(unix) {
        run_cmd.env("CARGO_CFG_UNIX", "");
    }
    if let Some(links) = &crate_info.links {
        run_cmd.env("CARGO_MANIFEST_LINKS", links);
    }
    apply_cargo_pkg_env(&mut run_cmd, crate_info);
    for feat in &crate_info.features {
        run_cmd.env(feature_env_key(feat), "1");
    }

    let run_out = run_cmd.output().map_err(|err| {
        internal(format!(
            "failed to execute build.rs for {}: {err}",
            crate_info.id
        ))
    })?;
    if !run_out.status.success() {
        let stderr = String::from_utf8_lossy(&run_out.stderr);
        let stdout = String::from_utf8_lossy(&run_out.stdout);
        return Err(internal(format!(
            "build.rs for {} failed (status={}): stdout={stdout} stderr={stderr}",
            crate_info.id, run_out.status
        )));
    }

    let stdout = String::from_utf8_lossy(&run_out.stdout);
    let mut directives = parse_build_script_stdout(&stdout);
    directives.out_dir_hash = hash_directory_tree(&script_out_dir)?;

    // Store in CAS.
    fs::create_dir_all(&cas_entry).map_err(|err| {
        internal(format!(
            "failed to create CAS dir {}: {err}",
            cas_entry.display()
        ))
    })?;
    sync_dir_tree(&script_out_dir, &cas_out_dir)?;
    let directives_json = serde_json::to_string_pretty(&directives)
        .map_err(|err| internal(format!("failed to serialize build.rs directives: {err}")))?;
    fs::write(&cas_directives_path, directives_json).map_err(|err| {
        internal(format!(
            "failed to write cached directives {}: {err}",
            cas_directives_path.display()
        ))
    })?;

    Ok((
        ResolvedBuildScript {
            out_dir: script_out_dir,
            directives,
        },
        false,
    ))
}

fn compute_crate_cas_key(
    toolchain: &RustcToolchain,
    crate_info: &CargoLoweredCrate,
    build_script: Option<&ResolvedBuildScript>,
    dep_hashes: &[(String, String)],
) -> Result<String, RunError> {
    let source_hash = hash_crate_sources(crate_info, &[])?;
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, CRATE_CAS_DOMAIN);
    feed_str(&mut hasher, &toolchain.version_fingerprint);
    feed_str(&mut hasher, &toolchain.host_triple);
    feed_str(&mut hasher, &crate_info.id);
    feed_str(&mut hasher, &crate_info.crate_name);
    feed_str(&mut hasher, &crate_info.edition);
    feed_str(
        &mut hasher,
        if crate_info.is_proc_macro {
            "proc-macro"
        } else {
            "lib"
        },
    );
    feed_str(
        &mut hasher,
        if crate_info.is_external {
            "external"
        } else {
            "workspace"
        },
    );
    for feat in &crate_info.features {
        feed_str(&mut hasher, feat);
    }
    feed_str(&mut hasher, &source_hash);
    if let Some(bs) = build_script {
        feed_str(&mut hasher, &bs.directives.out_dir_hash);
        for cfg in &bs.directives.rustc_cfg {
            feed_str(&mut hasher, cfg);
        }
        for (k, v) in &bs.directives.rustc_env {
            feed_str(&mut hasher, k);
            feed_str(&mut hasher, v);
        }
    }
    for (dep_name, dep_hash) in dep_hashes {
        feed_str(&mut hasher, dep_name);
        feed_str(&mut hasher, dep_hash);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn execute_compile_crate_action(
    toolchain: &RustcToolchain,
    crate_info: &CargoLoweredCrate,
    out_dir: &Path,
    deps_dir: &Path,
    build_script: Option<&ResolvedBuildScript>,
    compiled_artifacts: &BTreeMap<String, CompiledArtifact>,
) -> Result<(CompiledArtifact, bool), RunError> {
    let lib_root = crate_info.lib_root.as_ref().ok_or_else(|| {
        internal(format!(
            "crate {} scheduled for lib compilation without lib_root",
            crate_info.id
        ))
    })?;

    let mut dep_hashes = Vec::new();
    let mut dep_externs = Vec::new();
    for dep in &crate_info.normal_deps {
        if let Some(art) = compiled_artifacts.get(&dep.target_id) {
            dep_hashes.push((dep.extern_name.clone(), art.hash.clone()));
            dep_externs.push((dep.extern_name.clone(), art.path.clone()));
        }
    }
    dep_hashes.sort();

    let cas_key = compute_crate_cas_key(toolchain, crate_info, build_script, &dep_hashes)?;
    let cas_entry = out_dir.join(".cas").join("crate").join(&cas_key);
    let cas_meta_path = cas_entry.join("meta.json");
    let cas_artifact_path = cas_entry.join("artifact");

    let meta_tag = format!("{}-{}", crate_info.name, crate_info.version);
    let short_hash = short_id_hash(&crate_info.id);
    let ext = if crate_info.is_proc_macro {
        dylib_extension()
    } else {
        "rlib"
    };
    let artifact_filename = format!("lib{}-{short_hash}.{ext}", crate_info.crate_name);
    let dst_path = deps_dir.join(&artifact_filename);

    if cas_meta_path.is_file() && cas_artifact_path.is_file() {
        let meta_json = fs::read_to_string(&cas_meta_path).map_err(|err| {
            internal(format!(
                "failed to read cached crate metadata {}: {err}",
                cas_meta_path.display()
            ))
        })?;
        let meta: CachedCrateMeta = serde_json::from_str(&meta_json).map_err(|err| {
            internal(format!(
                "failed to parse cached crate metadata {}: {err}",
                cas_meta_path.display()
            ))
        })?;
        let restored_path = deps_dir.join(&meta.filename);
        link_or_copy_file(&cas_artifact_path, &restored_path)?;
        return Ok((
            CompiledArtifact {
                path: restored_path,
                hash: meta.artifact_hash,
            },
            true,
        ));
    }

    let mut cmd = Command::new(&toolchain.rustc);
    cmd.arg("--crate-name")
        .arg(&crate_info.crate_name)
        .arg("--edition")
        .arg(&crate_info.edition)
        .arg(lib_root)
        .arg("-C")
        .arg(format!("metadata={meta_tag}"))
        .arg("-C")
        .arg(format!("extra-filename=-{short_hash}"))
        .arg("-o")
        .arg(&dst_path)
        .arg("-L")
        .arg(format!("dependency={}", deps_dir.display()));

    if crate_info.is_proc_macro {
        cmd.arg("--crate-type")
            .arg("proc-macro")
            .arg("--extern")
            .arg("proc_macro");
    } else {
        cmd.arg("--crate-type").arg("lib");
    }

    if crate_info.is_external {
        cmd.arg("--cap-lints").arg("allow");
    }

    for feat in &crate_info.features {
        cmd.arg("--cfg").arg(format!("feature=\"{feat}\""));
    }

    for (extern_name, art_path) in &dep_externs {
        cmd.arg("--extern")
            .arg(format!("{extern_name}={}", art_path.display()));
    }

    apply_cargo_pkg_env(&mut cmd, crate_info);
    if let Some(bs) = build_script {
        cmd.env("OUT_DIR", &bs.out_dir);
        for cfg in &bs.directives.rustc_cfg {
            cmd.arg("--cfg").arg(cfg);
        }
        for (k, v) in &bs.directives.rustc_env {
            cmd.env(k, v);
        }
        for search in &bs.directives.link_search {
            cmd.arg("-L").arg(search);
        }
    }

    let output = cmd.output().map_err(|err| {
        internal(format!(
            "failed to spawn rustc for {}: {err}",
            crate_info.id
        ))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(internal(format!(
            "rustc failed compiling {}: {stderr}",
            crate_info.id
        )));
    }

    let artifact_hash = hash_file(&dst_path)?;
    fs::create_dir_all(&cas_entry).map_err(|err| {
        internal(format!(
            "failed to create CAS dir {}: {err}",
            cas_entry.display()
        ))
    })?;
    link_or_copy_file(&dst_path, &cas_artifact_path)?;
    let meta = CachedCrateMeta {
        filename: artifact_filename,
        artifact_hash: artifact_hash.clone(),
    };
    let meta_json = serde_json::to_string_pretty(&meta)
        .map_err(|err| internal(format!("failed to serialize crate CAS metadata: {err}")))?;
    fs::write(&cas_meta_path, meta_json).map_err(|err| {
        internal(format!(
            "failed to write crate CAS metadata {}: {err}",
            cas_meta_path.display()
        ))
    })?;

    Ok((
        CompiledArtifact {
            path: dst_path,
            hash: artifact_hash,
        },
        false,
    ))
}

#[allow(clippy::too_many_arguments)]
fn execute_link_bin_action(
    toolchain: &RustcToolchain,
    workspace: &CargoLoweredWorkspace,
    crate_info: &CargoLoweredCrate,
    bin_name: &str,
    bin_root: &Path,
    out_dir: &Path,
    deps_dir: &Path,
    build_scripts: &BTreeMap<String, ResolvedBuildScript>,
    compiled_artifacts: &BTreeMap<String, CompiledArtifact>,
) -> Result<(PathBuf, bool), RunError> {
    let bin_crate_name = normalize_crate_ident(bin_name);
    let own_bs = build_scripts.get(&crate_info.id);

    let mut direct_externs = Vec::new();
    let mut dep_hashes = Vec::new();
    if let Some(own_lib) = compiled_artifacts.get(&crate_info.id) {
        direct_externs.push((crate_info.crate_name.clone(), own_lib.path.clone()));
        dep_hashes.push((crate_info.crate_name.clone(), own_lib.hash.clone()));
    }
    for dep in &crate_info.normal_deps {
        if let Some(art) = compiled_artifacts.get(&dep.target_id) {
            direct_externs.push((dep.extern_name.clone(), art.path.clone()));
            dep_hashes.push((dep.extern_name.clone(), art.hash.clone()));
        }
    }

    // Collect transitive library hashes + build.rs link flags for deterministic linking & caching.
    let transitive_ids = collect_transitive_dep_ids(&crate_info.id, workspace);
    let mut link_search = Vec::new();
    let mut link_libs = Vec::new();
    for tid in &transitive_ids {
        if let Some(art) = compiled_artifacts.get(tid) {
            dep_hashes.push((format!("transitive:{tid}"), art.hash.clone()));
        }
        if let Some(bs) = build_scripts.get(tid) {
            link_search.extend(bs.directives.link_search.iter().cloned());
            link_libs.extend(bs.directives.link_libs.iter().cloned());
        }
    }
    dep_hashes.sort();
    dep_hashes.dedup();

    let source_hash = hash_crate_sources(crate_info, &[bin_root.to_path_buf()])?;
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, BIN_CAS_DOMAIN);
    feed_str(&mut hasher, &toolchain.version_fingerprint);
    feed_str(&mut hasher, &toolchain.host_triple);
    feed_str(&mut hasher, &toolchain.fast_linker_tag);
    feed_str(&mut hasher, &crate_info.id);
    feed_str(&mut hasher, bin_name);
    feed_str(&mut hasher, &crate_info.edition);
    for feat in &crate_info.features {
        feed_str(&mut hasher, feat);
    }
    feed_str(&mut hasher, &source_hash);
    if let Some(bs) = own_bs {
        feed_str(&mut hasher, &bs.directives.out_dir_hash);
        for cfg in &bs.directives.rustc_cfg {
            feed_str(&mut hasher, cfg);
        }
        for (k, v) in &bs.directives.rustc_env {
            feed_str(&mut hasher, k);
            feed_str(&mut hasher, v);
        }
    }
    for search in &link_search {
        feed_str(&mut hasher, search);
    }
    for lib in &link_libs {
        feed_str(&mut hasher, lib);
    }
    for (k, h) in &dep_hashes {
        feed_str(&mut hasher, k);
        feed_str(&mut hasher, h);
    }
    let cas_key = hasher.finalize().to_hex().to_string();

    let cas_entry = out_dir.join(".cas").join("bin").join(&cas_key);
    let cas_bin_path = cas_entry.join("binary");
    let dst_bin_path = out_dir.join("bin").join(bin_name);

    if cas_bin_path.is_file() {
        link_or_copy_file(&cas_bin_path, &dst_bin_path)?;
        return Ok((dst_bin_path, true));
    }

    if let Some(parent) = dst_bin_path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            internal(format!(
                "failed to create bin output dir {}: {err}",
                parent.display()
            ))
        })?;
    }

    let mut cmd = Command::new(&toolchain.rustc);
    cmd.arg("--crate-name")
        .arg(&bin_crate_name)
        .arg("--crate-type")
        .arg("bin")
        .arg("--edition")
        .arg(&crate_info.edition)
        .arg(bin_root)
        .arg("-o")
        .arg(&dst_bin_path)
        .arg("-L")
        .arg(format!("dependency={}", deps_dir.display()));

    for feat in &crate_info.features {
        cmd.arg("--cfg").arg(format!("feature=\"{feat}\""));
    }
    for (extern_name, art_path) in &direct_externs {
        cmd.arg("--extern")
            .arg(format!("{extern_name}={}", art_path.display()));
    }
    for search in &link_search {
        cmd.arg("-L").arg(search);
    }
    for lib in &link_libs {
        cmd.arg("-l").arg(lib);
    }
    cmd.args(&toolchain.fast_linker_args);

    apply_cargo_pkg_env(&mut cmd, crate_info);
    cmd.env("CARGO_CRATE_NAME", &bin_crate_name);
    if let Some(bs) = own_bs {
        cmd.env("OUT_DIR", &bs.out_dir);
        for cfg in &bs.directives.rustc_cfg {
            cmd.arg("--cfg").arg(cfg);
        }
        for (k, v) in &bs.directives.rustc_env {
            cmd.env(k, v);
        }
    }

    let output = cmd.output().map_err(|err| {
        internal(format!(
            "failed to spawn rustc linking bin `{bin_name}` of {}: {err}",
            crate_info.id
        ))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(internal(format!(
            "rustc failed linking bin `{bin_name}` of {}: {stderr}",
            crate_info.id
        )));
    }

    fs::create_dir_all(&cas_entry).map_err(|err| {
        internal(format!(
            "failed to create bin CAS dir {}: {err}",
            cas_entry.display()
        ))
    })?;
    link_or_copy_file(&dst_bin_path, &cas_bin_path)?;

    Ok((dst_bin_path, false))
}

/// Executes an end-to-end Cargo workspace build (including external registry crates,
/// `build.rs` scripts, `proc-macro` crates, feature flags, and workspace binaries)
/// in parallel topological waves with `.cas/` content-addressed caching.
pub fn execute_cargo_lock_workspace_build(
    workspace_root: &Path,
    out_dir: &Path,
    registry_dirs: &[PathBuf],
) -> Result<CargoFullBuildReport, RunError> {
    let started = Instant::now();
    let toolchain = probe_rustc_toolchain()?;
    let workspace = lower_cargo_lock_crates(workspace_root, registry_dirs)?;

    let deps_dir = out_dir.join("deps");
    let bin_dir = out_dir.join("bin");
    fs::create_dir_all(&deps_dir).map_err(|err| {
        internal(format!(
            "failed to create deps dir {}: {err}",
            deps_dir.display()
        ))
    })?;
    fs::create_dir_all(&bin_dir).map_err(|err| {
        internal(format!(
            "failed to create bin dir {}: {err}",
            bin_dir.display()
        ))
    })?;

    let reachable = collect_reachable_crates(&workspace);

    // Build the action DAG.
    let mut actions: BTreeSet<ActionId> = BTreeSet::new();
    let mut deps_of: BTreeMap<ActionId, BTreeSet<ActionId>> = BTreeMap::new();

    for crate_id in &reachable {
        let Some(info) = workspace.crates.get(crate_id) else {
            continue;
        };
        if info.build_script.is_some() {
            let act = ActionId::BuildScript(crate_id.clone());
            actions.insert(act.clone());
            let entry = deps_of.entry(act).or_default();
            for dep in &info.build_deps {
                if let Some(dep_info) = workspace.crates.get(&dep.target_id)
                    && dep_info.lib_root.is_some()
                {
                    entry.insert(ActionId::CompileCrate(dep.target_id.clone()));
                }
            }
        }
        if info.lib_root.is_some() {
            let act = ActionId::CompileCrate(crate_id.clone());
            actions.insert(act.clone());
            let entry = deps_of.entry(act).or_default();
            if info.build_script.is_some() {
                entry.insert(ActionId::BuildScript(crate_id.clone()));
            }
            for dep in &info.normal_deps {
                if let Some(dep_info) = workspace.crates.get(&dep.target_id)
                    && dep_info.lib_root.is_some()
                {
                    entry.insert(ActionId::CompileCrate(dep.target_id.clone()));
                }
            }
        }
        if !info.is_external {
            for (bin_name, bin_root) in &info.bin_roots {
                let act = ActionId::LinkBin {
                    crate_id: crate_id.clone(),
                    bin_name: bin_name.clone(),
                    bin_root: bin_root.clone(),
                };
                actions.insert(act.clone());
                let entry = deps_of.entry(act).or_default();
                if info.build_script.is_some() {
                    entry.insert(ActionId::BuildScript(crate_id.clone()));
                }
                if info.lib_root.is_some() {
                    entry.insert(ActionId::CompileCrate(crate_id.clone()));
                }
                for dep in &info.normal_deps {
                    if let Some(dep_info) = workspace.crates.get(&dep.target_id)
                        && dep_info.lib_root.is_some()
                    {
                        entry.insert(ActionId::CompileCrate(dep.target_id.clone()));
                    }
                }
            }
        }
    }

    let mut in_degree: BTreeMap<ActionId, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<ActionId, Vec<ActionId>> = BTreeMap::new();
    for act in &actions {
        let act_deps: Vec<ActionId> = deps_of
            .get(act)
            .into_iter()
            .flat_map(|s| s.iter())
            .filter(|d| actions.contains(*d))
            .cloned()
            .collect();
        in_degree.insert(act.clone(), act_deps.len());
        for d in act_deps {
            dependents.entry(d).or_default().push(act.clone());
        }
    }

    let mut build_scripts: BTreeMap<String, ResolvedBuildScript> = BTreeMap::new();
    let mut compiled_artifacts: BTreeMap<String, CompiledArtifact> = BTreeMap::new();

    let mut report = CargoFullBuildReport {
        executed_build_scripts: 0,
        compiled_proc_macros: 0,
        compiled_external_crates: 0,
        compiled_workspace_libs: 0,
        linked_bins: 0,
        cas_hits: 0,
        binary_outputs: BTreeMap::new(),
        elapsed_ms: 0,
    };

    let mut completed = 0usize;
    let total_actions = actions.len();

    while completed < total_actions {
        let wave: Vec<ActionId> = in_degree
            .iter()
            .filter(|(_, deg)| **deg == 0)
            .map(|(act, _)| act.clone())
            .collect();
        if wave.is_empty() {
            return Err(internal(
                "cycle detected in Cargo workspace build action graph",
            ));
        }

        for act in &wave {
            in_degree.remove(act);
        }

        // Execute all actions in the current topological wave in parallel.
        let wave_results: Vec<Result<ActionOutcome, RunError>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(wave.len());
            for act in &wave {
                let tc = &toolchain;
                let ws = &workspace;
                let bs_map = &build_scripts;
                let art_map = &compiled_artifacts;
                let deps_ref = deps_dir.as_path();
                handles.push(scope.spawn(move || match act {
                    ActionId::BuildScript(crate_id) => {
                        let info = ws.crates.get(crate_id).ok_or_else(|| {
                            internal(format!("missing crate {crate_id} in workspace"))
                        })?;
                        let (result, cas_hit) =
                            execute_build_script_action(tc, info, out_dir, deps_ref, art_map)?;
                        Ok(ActionOutcome::BuildScript {
                            crate_id: crate_id.clone(),
                            result,
                            cas_hit,
                        })
                    }
                    ActionId::CompileCrate(crate_id) => {
                        let info = ws.crates.get(crate_id).ok_or_else(|| {
                            internal(format!("missing crate {crate_id} in workspace"))
                        })?;
                        let bs = bs_map.get(crate_id);
                        let (artifact, cas_hit) =
                            execute_compile_crate_action(tc, info, out_dir, deps_ref, bs, art_map)?;
                        Ok(ActionOutcome::CompileCrate {
                            crate_id: crate_id.clone(),
                            artifact,
                            is_proc_macro: info.is_proc_macro,
                            is_external: info.is_external,
                            cas_hit,
                        })
                    }
                    ActionId::LinkBin {
                        crate_id,
                        bin_name,
                        bin_root,
                    } => {
                        let info = ws.crates.get(crate_id).ok_or_else(|| {
                            internal(format!("missing crate {crate_id} in workspace"))
                        })?;
                        let (bin_path, cas_hit) = execute_link_bin_action(
                            tc, ws, info, bin_name, bin_root, out_dir, deps_ref, bs_map, art_map,
                        )?;
                        Ok(ActionOutcome::LinkBin {
                            bin_name: bin_name.clone(),
                            bin_path,
                            cas_hit,
                        })
                    }
                }));
            }
            let mut outcomes = Vec::with_capacity(handles.len());
            for handle in handles {
                match handle.join() {
                    Ok(res) => outcomes.push(res),
                    Err(_) => outcomes.push(Err(internal("worker thread panicked during build"))),
                }
            }
            outcomes
        });

        for outcome in wave_results {
            match outcome? {
                ActionOutcome::BuildScript {
                    crate_id,
                    result,
                    cas_hit,
                } => {
                    if cas_hit {
                        report.cas_hits += 1;
                    } else {
                        report.executed_build_scripts += 1;
                    }
                    build_scripts.insert(crate_id, result);
                }
                ActionOutcome::CompileCrate {
                    crate_id,
                    artifact,
                    is_proc_macro,
                    is_external,
                    cas_hit,
                } => {
                    if cas_hit {
                        report.cas_hits += 1;
                    } else if is_proc_macro {
                        report.compiled_proc_macros += 1;
                    } else if is_external {
                        report.compiled_external_crates += 1;
                    } else {
                        report.compiled_workspace_libs += 1;
                    }
                    compiled_artifacts.insert(crate_id, artifact);
                }
                ActionOutcome::LinkBin {
                    bin_name,
                    bin_path,
                    cas_hit,
                } => {
                    if cas_hit {
                        report.cas_hits += 1;
                    } else {
                        report.linked_bins += 1;
                    }
                    report.binary_outputs.insert(bin_name, bin_path);
                }
            }
        }

        for act in &wave {
            if let Some(children) = dependents.get(act) {
                for child in children {
                    if let Some(deg) = in_degree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                    }
                }
            }
        }
        completed += wave.len();
    }

    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo_lock_lowering::discover_default_registry_dirs;

    #[test]
    fn full_cargo_exec_proc_macro_build_rs_and_features_end_to_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");

        fs::create_dir_all(ws.join("crates/answer-macro/src")).expect("mkdir macro");
        fs::create_dir_all(ws.join("crates/gen-lib/src")).expect("mkdir gen-lib");
        fs::create_dir_all(ws.join("crates/demo-app/src")).expect("mkdir demo-app");

        // Workspace Cargo.toml
        fs::write(
            ws.join("Cargo.toml"),
            r#"
[workspace]
members = ["crates/answer-macro", "crates/gen-lib", "crates/demo-app"]
resolver = "2"
"#,
        )
        .expect("write workspace Cargo.toml");

        // 1. Real proc-macro crate using only std proc_macro (no external deps needed).
        fs::write(
            ws.join("crates/answer-macro/Cargo.toml"),
            r#"
[package]
name = "answer-macro"
version = "0.1.0"
edition = "2021"

[lib]
proc-macro = true
"#,
        )
        .expect("write macro Cargo.toml");
        fs::write(
            ws.join("crates/answer-macro/src/lib.rs"),
            r#"
extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro]
pub fn answer_macro(_input: TokenStream) -> TokenStream {
    "42u32".parse().unwrap()
}
"#,
        )
        .expect("write macro lib.rs");

        // 2. Library crate with build.rs + feature flag `turbo`.
        fs::write(
            ws.join("crates/gen-lib/Cargo.toml"),
            r#"
[package]
name = "gen-lib"
version = "0.1.0"
edition = "2021"

[features]
default = []
turbo = []
"#,
        )
        .expect("write gen-lib Cargo.toml");
        fs::write(
            ws.join("crates/gen-lib/build.rs"),
            r#"
use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let turbo = env::var("CARGO_FEATURE_TURBO").is_ok();
    let code = format!(
        "pub const GENERATED_BONUS: u32 = {};\n",
        if turbo { 100 } else { 1 }
    );
    fs::write(out_dir.join("gen.rs"), code).expect("write gen.rs");
    println!("cargo:rustc-cfg=mantle_gen");
    println!("cargo::rustc-env=MANTLE_BUILD_TAG=v99");
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
        )
        .expect("write gen-lib build.rs");
        fs::write(
            ws.join("crates/gen-lib/src/lib.rs"),
            r#"
include!(concat!(env!("OUT_DIR"), "/gen.rs"));

#[cfg(mantle_gen)]
pub fn build_tag() -> &'static str {
    env!("MANTLE_BUILD_TAG")
}

#[cfg(feature = "turbo")]
pub fn turbo_mode() -> &'static str {
    "TURBO_ON"
}

#[cfg(not(feature = "turbo"))]
pub fn turbo_mode() -> &'static str {
    "TURBO_OFF"
}
"#,
        )
        .expect("write gen-lib src/lib.rs");

        // 3. Binary crate depending on both answer-macro and gen-lib (with features = ["turbo"]).
        fs::write(
            ws.join("crates/demo-app/Cargo.toml"),
            r#"
[package]
name = "demo-app"
version = "0.1.0"
edition = "2021"

[dependencies]
answer-macro = { path = "../answer-macro" }
gen-lib = { path = "../gen-lib", features = ["turbo"] }
"#,
        )
        .expect("write demo-app Cargo.toml");
        fs::write(
            ws.join("crates/demo-app/src/main.rs"),
            r#"
use answer_macro::answer_macro;

fn main() {
    let ans = answer_macro!();
    let bonus = gen_lib::GENERATED_BONUS;
    let tag = gen_lib::build_tag();
    let mode = gen_lib::turbo_mode();
    println!("ans={ans} bonus={bonus} tag={tag} mode={mode}");
}
"#,
        )
        .expect("write demo-app src/main.rs");

        // Cargo.lock
        fs::write(
            ws.join("Cargo.lock"),
            r#"
version = 4

[[package]]
name = "answer-macro"
version = "0.1.0"

[[package]]
name = "gen-lib"
version = "0.1.0"

[[package]]
name = "demo-app"
version = "0.1.0"
dependencies = [
 "answer-macro",
 "gen-lib",
]
"#,
        )
        .expect("write Cargo.lock");

        // Cold build.
        let cold = execute_cargo_lock_workspace_build(&ws, &out_dir, &[])
            .expect("cold full cargo workspace build");
        assert_eq!(cold.executed_build_scripts, 1);
        assert_eq!(cold.compiled_proc_macros, 1);
        assert_eq!(cold.compiled_workspace_libs, 1);
        assert_eq!(cold.linked_bins, 1);
        assert_eq!(cold.cas_hits, 0);

        let bin_path = cold
            .binary_outputs
            .get("demo-app")
            .expect("demo-app binary output");
        assert!(bin_path.is_file(), "binary must exist at {}", bin_path.display());

        let run = Command::new(bin_path).output().expect("run demo-app");
        assert!(
            run.status.success(),
            "demo-app exited with {}: {}",
            run.status,
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert_eq!(stdout.trim(), "ans=42 bonus=100 tag=v99 mode=TURBO_ON");

        // Warm re-run: 0 compiles, all CAS hits!
        let warm = execute_cargo_lock_workspace_build(&ws, &out_dir, &[])
            .expect("warm full cargo workspace build");
        assert_eq!(warm.executed_build_scripts, 0);
        assert_eq!(warm.compiled_proc_macros, 0);
        assert_eq!(warm.compiled_external_crates, 0);
        assert_eq!(warm.compiled_workspace_libs, 0);
        assert_eq!(warm.linked_bins, 0);
        assert!(
            warm.cas_hits >= 4,
            "expected >= 4 CAS hits on warm re-run, got {}",
            warm.cas_hits
        );

        let run_warm = Command::new(
            warm.binary_outputs
                .get("demo-app")
                .expect("demo-app binary output on warm run"),
        )
        .output()
        .expect("run warm demo-app");
        assert!(run_warm.status.success());
        assert_eq!(
            String::from_utf8_lossy(&run_warm.stdout).trim(),
            "ans=42 bonus=100 tag=v99 mode=TURBO_ON"
        );
    }

    fn find_installed_registry_crate(
        registry_dirs: &[PathBuf],
        crate_name: &str,
    ) -> Option<String> {
        let prefix = format!("{crate_name}-");
        for dir in registry_dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut versions: Vec<String> = entries
                .flatten()
                .filter_map(|entry| {
                    let path = entry.path();
                    if !path.is_dir() {
                        return None;
                    }
                    let name = path.file_name()?.to_str()?;
                    let ver = name.strip_prefix(&prefix)?;
                    if path.join("Cargo.toml").is_file() && path.join("src/lib.rs").is_file() {
                        Some(ver.to_owned())
                    } else {
                        None
                    }
                })
                .collect();
            versions.sort();
            if let Some(ver) = versions.pop() {
                return Some(ver);
            }
        }
        None
    }

    #[test]
    fn full_cargo_exec_real_crates_io_registry_dep_end_to_end() {
        let registry_dirs = discover_default_registry_dirs();
        let (pkg_name, version, main_rs, expected_stdout) =
            if let Some(ver) = find_installed_registry_crate(&registry_dirs, "adler2") {
                (
                    "adler2",
                    ver,
                    r#"
fn main() {
    let checksum = adler2::adler32_slice(b"mantle-real-registry");
    println!("adler2={checksum:#010x}");
}
"#,
                    format!(
                        "adler2={:#010x}",
                        // Reference Adler-32 of b"mantle-real-registry"
                        {
                            let mut a: u32 = 1;
                            let mut b: u32 = 0;
                            for &byte in b"mantle-real-registry" {
                                a = (a + u32::from(byte)) % 65521;
                                b = (b + a) % 65521;
                            }
                            (b << 16) | a
                        }
                    ),
                )
            } else if let Some(ver) = find_installed_registry_crate(&registry_dirs, "itoa") {
                (
                    "itoa",
                    ver,
                    r#"
fn main() {
    let mut buf = itoa::Buffer::new();
    println!("itoa={}", buf.format(123456789u64));
}
"#,
                    "itoa=123456789".to_owned(),
                )
            } else {
                panic!(
                    "expected `adler2` or `itoa` in default Cargo registry dirs: {registry_dirs:?}"
                );
            };

        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        let out_dir = tmp.path().join("out");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");

        fs::write(
            ws.join("Cargo.toml"),
            format!(
                r#"
[package]
name = "registry-demo"
version = "0.1.0"
edition = "2021"

[dependencies]
{pkg_name} = "{version}"
"#
            ),
        )
        .expect("write Cargo.toml");
        fs::write(ws.join("src/main.rs"), main_rs).expect("write src/main.rs");
        fs::write(
            ws.join("Cargo.lock"),
            format!(
                r#"
version = 4

[[package]]
name = "registry-demo"
version = "0.1.0"
dependencies = [
 "{pkg_name} {version}",
]

[[package]]
name = "{pkg_name}"
version = "{version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"
"#
            ),
        )
        .expect("write Cargo.lock");

        // Cold build using real crates.io registry source.
        let cold = execute_cargo_lock_workspace_build(&ws, &out_dir, &registry_dirs)
            .expect("cold build with real crates.io dep");
        assert_eq!(cold.compiled_external_crates, 1);
        assert_eq!(cold.linked_bins, 1);
        assert_eq!(cold.cas_hits, 0);

        let bin_path = cold
            .binary_outputs
            .get("registry-demo")
            .expect("registry-demo binary");
        let run = Command::new(bin_path).output().expect("run registry-demo");
        assert!(
            run.status.success(),
            "registry-demo failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), expected_stdout);

        // Warm re-run: 0 compiles, all CAS hits!
        let warm = execute_cargo_lock_workspace_build(&ws, &out_dir, &registry_dirs)
            .expect("warm build with real crates.io dep");
        assert_eq!(warm.executed_build_scripts, 0);
        assert_eq!(warm.compiled_proc_macros, 0);
        assert_eq!(warm.compiled_external_crates, 0);
        assert_eq!(warm.compiled_workspace_libs, 0);
        assert_eq!(warm.linked_bins, 0);
        assert!(
            warm.cas_hits >= 2,
            "expected >= 2 CAS hits on warm re-run, got {}",
            warm.cas_hits
        );
    }
}
