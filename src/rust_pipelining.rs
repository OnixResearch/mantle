//! `.rmeta`-pipelined Rust build planning with interface-hash early cutoff, plus
//! header-cutoff primitives for C/C++ actions.
//!
//! - **Pipelined graph**: every `lib` crate `A` is split into `A:rmeta`
//!   (`rustc --emit=metadata`) and `A:link` (`rustc --emit=link`). Downstream
//!   `B:rmeta` depends only on `A:rmeta`; `B:link` depends on `B:rmeta` plus
//!   `A:link`. Type-checking therefore never waits for upstream code generation.
//! - **Early cutoff**: `execute_pipelined_rust_with_early_cutoff` runs real
//!   `rustc --emit=metadata` in topological order and hashes each `.rmeta`
//!   with BLAKE3. A crate whose own sources and dependency interface hashes are
//!   unchanged is not recompiled, even when an upstream crate was re-emitted
//!   (private body edit => identical interface hash => downstream skipped).
//! - **Interface hash**: raw `.rmeta` bytes embed the crate SVH (a hash of the
//!   whole crate including private bodies) and the SHA-256 of every source
//!   file. Those provenance bytes are masked before hashing so the digest
//!   covers only the exported interface (items, signatures, inlinable MIR,
//!   line tables). If masking is impossible the raw BLAKE3 is used, which is
//!   conservative (more rebuilds, never fewer).
//!   Generic and `const fn` bodies are encoded in `.rmeta` (MIR), so editing
//!   them correctly counts as an interface change; non-inlinable private
//!   bodies are cut off.
//! - **C/C++**: `parse_makefile_depfile` and `compute_c_header_digest` give a
//!   header-content cutoff key for `-MD`/`-MMD` depfiles.
//!
//! Soundness note: this module only skips the *metadata* stage. A consumer that
//! also skips downstream `:link` actions must make sure the dependent
//! compile sees the SVH of the `.rlib` it links against; the planner keeps
//! `B:link` ordered after `A:link` for that reason.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::errors::RunError;

/// Domain tag for per-crate early-cutoff input keys.
pub const RMETA_INPUT_KEY_DOMAIN: &str = "mantle.rmeta-input-key.v1";
/// Domain tag for per-crate `.rlib` early-cutoff input keys.
pub const RLIB_INPUT_KEY_DOMAIN: &str = "mantle.rlib-input-key.v1";
/// Domain tag for per-binary link input keys.
pub const BIN_INPUT_KEY_DOMAIN: &str = "mantle.bin-input-key.v1";
/// Domain tag for header-set digests.
pub const C_HEADER_DIGEST_DOMAIN: &str = "mantle.c-header-digest.v1";

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Cost units: a full crate compile is 1000; the metadata stage is 300 of it.
const RMETA_COST_UNITS: u64 = 300;
const FULL_COST_UNITS: u64 = 1000;
const MAX_SOURCE_FILES: usize = 100_000;

/// Description of one crate in the pipelined build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PipelinedCrateSpec {
    pub crate_name: String,
    /// `"lib"` or `"bin"`.
    pub crate_type: String,
    pub edition: String,
    /// Crate root file, or a directory containing `lib.rs` / `main.rs`.
    pub src_root: PathBuf,
    /// Names of `lib` crates in this build that this crate depends on.
    pub deps: Vec<String>,
    pub extra_flags: Vec<String>,
}

/// Kind of a planned rustc action.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelinedActionKind {
    EmitMetadata,
    EmitLink,
}

/// One rustc invocation in the pipelined graph.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PipelinedActionNode {
    pub id: String,
    pub crate_name: String,
    pub kind: PipelinedActionKind,
    pub deps: Vec<String>,
    pub output_file: PathBuf,
    pub argv: Vec<String>,
}

/// Planned pipelined graph with critical-path estimates.
///
/// Depths are in cost units (a whole-crate compile is 1000, its metadata stage
/// 300), not node counts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PipelinedBuildGraph {
    pub nodes: Vec<PipelinedActionNode>,
    pub critical_path_serial_depth: u64,
    pub critical_path_pipelined_depth: u64,
    pub speedup_estimate_pct: u64,
}

/// Result of one early-cutoff metadata run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RmetaEarlyCutoffReport {
    /// Number of crates for which `rustc --emit=metadata` actually ran.
    pub compiled_rmeta: usize,
    /// Crates skipped although an upstream crate was recompiled (its interface
    /// hash did not change).
    pub skipped_downstream_via_early_cutoff: usize,
    /// Crates skipped with no upstream recompilation at all.
    pub skipped_unchanged: usize,
    /// Names of crates that were recompiled, in execution order.
    pub compiled_crates: Vec<String>,
    /// Interface hash (`blake3:<hex>`) per crate; feed back as `prev_rmeta_hashes`.
    pub rmeta_hashes: BTreeMap<String, String>,
    pub elapsed_ms: u64,
}

/// Result of a full 2-stage concurrent `.rmeta` + `.rlib`/binary pipelined build
/// with full-binary interface-hash early cutoff.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FullPipelinedBuildReport {
    pub compiled_rmeta: usize,
    pub compiled_rlibs: usize,
    pub linked_bins: usize,
    pub skipped_rmeta_via_early_cutoff: usize,
    pub skipped_rlib_via_early_cutoff: usize,
    pub skipped_unchanged: usize,
    pub binary_outputs: BTreeMap<String, PathBuf>,
    pub rmeta_hashes: BTreeMap<String, String>,
    pub elapsed_ms: u64,
}

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

fn blake3_tag(hasher: &blake3::Hasher) -> String {
    format!("blake3:{}", hasher.finalize().to_hex())
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn validate_specs(crates: &[PipelinedCrateSpec]) -> Result<(), RunError> {
    let mut names = BTreeSet::new();
    for spec in crates {
        let valid_name =
            !spec.crate_name.is_empty() && spec.crate_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid_name {
            return Err(internal(format!("invalid crate name `{}`", spec.crate_name)));
        }
        if spec.crate_type != "lib" && spec.crate_type != "bin" {
            return Err(internal(format!(
                "crate `{}` has unsupported crate_type `{}` (expected lib|bin)",
                spec.crate_name, spec.crate_type
            )));
        }
        if !names.insert(spec.crate_name.as_str()) {
            return Err(internal(format!("duplicate crate `{}`", spec.crate_name)));
        }
    }
    for spec in crates {
        for dep in &spec.deps {
            let target = crates.iter().find(|c| &c.crate_name == dep);
            match target {
                None => {
                    return Err(internal(format!("crate `{}` depends on unknown crate `{dep}`", spec.crate_name)));
                }
                Some(t) if t.crate_type != "lib" => {
                    return Err(internal(format!("crate `{}` depends on non-lib crate `{dep}`", spec.crate_name)));
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

/// Deterministic topological order (dependencies first, ties by crate name).
fn topo_order(crates: &[PipelinedCrateSpec]) -> Result<Vec<usize>, RunError> {
    validate_specs(crates)?;
    let index: BTreeMap<&str, usize> = crates.iter().enumerate().map(|(i, c)| (c.crate_name.as_str(), i)).collect();
    let mut remaining: BTreeMap<&str, BTreeSet<&str>> = crates
        .iter()
        .map(|c| (c.crate_name.as_str(), c.deps.iter().map(String::as_str).collect()))
        .collect();
    let mut order = Vec::with_capacity(crates.len());
    while !remaining.is_empty() {
        let ready: Option<&str> = remaining.iter().find(|(_, deps)| deps.is_empty()).map(|(name, _)| *name);
        let Some(name) = ready else {
            return Err(internal("dependency cycle among crates"));
        };
        remaining.remove(name);
        for deps in remaining.values_mut() {
            deps.remove(name);
        }
        if let Some(&i) = index.get(name) {
            order.push(i);
        }
    }
    Ok(order)
}

fn crate_root_file(spec: &PipelinedCrateSpec) -> PathBuf {
    if spec.src_root.is_dir() {
        let file = if spec.crate_type == "lib" { "lib.rs" } else { "main.rs" };
        spec.src_root.join(file)
    } else {
        spec.src_root.clone()
    }
}

fn rmeta_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.rmeta"))
}

fn rlib_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.rlib"))
}

fn rustc_binary() -> String {
    std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string())
}

fn base_argv(spec: &PipelinedCrateSpec, out_dir: &Path, emit: &str, extern_rlib: bool) -> Vec<String> {
    let mut argv = vec![
        rustc_binary(),
        "--crate-name".to_string(),
        spec.crate_name.clone(),
        "--crate-type".to_string(),
        spec.crate_type.clone(),
        "--edition".to_string(),
        spec.edition.clone(),
        emit.to_string(),
        "-C".to_string(),
        format!("metadata={}", spec.crate_name),
        "-L".to_string(),
        format!("dependency={}", out_dir.display()),
    ];
    for dep in &spec.deps {
        let path = if extern_rlib {
            rlib_path(out_dir, dep)
        } else {
            rmeta_path(out_dir, dep)
        };
        argv.push("--extern".to_string());
        argv.push(format!("{dep}={}", path.display()));
    }
    argv.extend(spec.extra_flags.iter().cloned());
    argv.push(crate_root_file(spec).display().to_string());
    argv
}

/// Plans the `.rmeta`-pipelined action graph for `crates`.
pub fn plan_pipelined_rust_graph(
    crates: &[PipelinedCrateSpec],
    out_dir: &Path,
) -> Result<PipelinedBuildGraph, RunError> {
    let order = topo_order(crates)?;
    let mut nodes = Vec::new();
    // Finish times (cost units) per node id, and per crate for the serial model.
    let mut finish: BTreeMap<String, u64> = BTreeMap::new();
    let mut serial_finish: BTreeMap<&str, u64> = BTreeMap::new();

    for &i in &order {
        let spec = &crates[i];
        let name = spec.crate_name.as_str();
        let serial_start = spec.deps.iter().filter_map(|d| serial_finish.get(d.as_str()).copied()).max().unwrap_or(0);
        serial_finish.insert(name, serial_start + FULL_COST_UNITS);

        let link_id = format!("{name}:link");
        let link_deps_on_deps: Vec<String> = spec.deps.iter().map(|d| format!("{d}:link")).collect();

        if spec.crate_type == "lib" {
            let rmeta_id = format!("{name}:rmeta");
            let rmeta_out = rmeta_path(out_dir, name);
            let rmeta_deps: Vec<String> = spec.deps.iter().map(|d| format!("{d}:rmeta")).collect();
            let rmeta_finish =
                rmeta_deps.iter().filter_map(|d| finish.get(d).copied()).max().unwrap_or(0) + RMETA_COST_UNITS;
            finish.insert(rmeta_id.clone(), rmeta_finish);
            nodes.push(PipelinedActionNode {
                id: rmeta_id.clone(),
                crate_name: spec.crate_name.clone(),
                kind: PipelinedActionKind::EmitMetadata,
                deps: rmeta_deps,
                output_file: rmeta_out.clone(),
                argv: base_argv(spec, out_dir, &format!("--emit=metadata={}", rmeta_out.display()), false),
            });

            let mut link_deps = vec![rmeta_id];
            link_deps.extend(link_deps_on_deps);
            let link_start = link_deps.iter().filter_map(|d| finish.get(d).copied()).max().unwrap_or(0);
            finish.insert(link_id.clone(), link_start + (FULL_COST_UNITS - RMETA_COST_UNITS));
            let rlib_out = rlib_path(out_dir, name);
            nodes.push(PipelinedActionNode {
                id: link_id,
                crate_name: spec.crate_name.clone(),
                kind: PipelinedActionKind::EmitLink,
                deps: link_deps,
                output_file: rlib_out.clone(),
                argv: base_argv(spec, out_dir, &format!("--emit=link={}", rlib_out.display()), true),
            });
        } else {
            // Binaries are never depended upon: a single link action that needs
            // the dependencies' rmeta (type-check) and rlibs (link).
            let mut link_deps: Vec<String> = spec.deps.iter().map(|d| format!("{d}:rmeta")).collect();
            link_deps.extend(link_deps_on_deps);
            let start = link_deps.iter().filter_map(|d| finish.get(d).copied()).max().unwrap_or(0);
            finish.insert(link_id.clone(), start + FULL_COST_UNITS);
            let bin_out = out_dir.join(&spec.crate_name);
            nodes.push(PipelinedActionNode {
                id: link_id,
                crate_name: spec.crate_name.clone(),
                kind: PipelinedActionKind::EmitLink,
                deps: link_deps,
                output_file: bin_out.clone(),
                argv: base_argv(spec, out_dir, &format!("--emit=link={}", bin_out.display()), true),
            });
        }
    }

    let serial = serial_finish.values().copied().max().unwrap_or(0);
    let pipelined = finish.values().copied().max().unwrap_or(0);
    let speedup = if serial == 0 || pipelined >= serial {
        0
    } else {
        (serial - pipelined) * 100 / serial
    };
    Ok(PipelinedBuildGraph {
        nodes,
        critical_path_serial_depth: serial,
        critical_path_pipelined_depth: pipelined,
        speedup_estimate_pct: speedup,
    })
}

// ---------------------------------------------------------------------------
// Early cutoff execution
// ---------------------------------------------------------------------------

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), RunError> {
    let entries = fs::read_dir(dir).map_err(|e| internal(format!("read_dir {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| internal(format!("read_dir entry: {e}")))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| internal(format!("file_type {}: {e}", path.display())))?;
        if file_type.is_dir() {
            let skip = path.file_name().is_some_and(|n| n == "target" || n == ".git");
            if !skip {
                collect_rs_files(&path, out)?;
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
        if out.len() > MAX_SOURCE_FILES {
            return Err(internal("too many source files under crate root"));
        }
    }
    Ok(())
}

struct SourceSet {
    /// BLAKE3 over relative paths and contents.
    digest: String,
    /// SHA-256 of rustc-normalized contents (as embedded in `.rmeta`).
    sha256: Vec<[u8; 32]>,
}

fn normalize_source_text(bytes: &[u8]) -> Vec<u8> {
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut out = Vec::with_capacity(stripped.len());
    let mut i = 0;
    while i < stripped.len() {
        if stripped[i] == b'\r' && stripped.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(stripped[i]);
        i += 1;
    }
    out
}

fn hash_sources(spec: &PipelinedCrateSpec) -> Result<SourceSet, RunError> {
    let root_file = crate_root_file(spec);
    let root_dir = root_file
        .parent()
        .ok_or_else(|| internal(format!("crate root {} has no parent", root_file.display())))?;
    let mut files = Vec::new();
    collect_rs_files(root_dir, &mut files)?;
    files.sort();
    let mut hasher = blake3::Hasher::new();
    let mut sha256 = Vec::with_capacity(files.len());
    feed(&mut hasher, RMETA_INPUT_KEY_DOMAIN.as_bytes());
    for file in &files {
        let bytes = fs::read(file).map_err(|e| internal(format!("read {}: {e}", file.display())))?;
        let rel = file.strip_prefix(root_dir).unwrap_or(file);
        feed(&mut hasher, rel.to_string_lossy().as_bytes());
        feed(&mut hasher, &bytes);
        let digest: [u8; 32] = Sha256::digest(normalize_source_text(&bytes)).into();
        sha256.push(digest);
    }
    Ok(SourceSet {
        digest: blake3_tag(&hasher),
        sha256,
    })
}

fn decode_hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Parses every `hash <32-hex>` pair from `rustc -Zls=root` output.
fn parse_ls_hashes(text: &str) -> Vec<[u8; 16]> {
    let mut hashes = Vec::new();
    let mut tokens = text.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "hash"
            && let Some(hex) = tokens.next()
            && let Some(bytes) = decode_hex16(hex)
        {
            hashes.push(bytes);
        }
    }
    hashes
}

fn mask_pattern(data: &mut [u8], pattern: &[u8]) {
    if pattern.is_empty() || data.len() < pattern.len() {
        return;
    }
    let mut i = 0;
    while i + pattern.len() <= data.len() {
        if &data[i..i + pattern.len()] == pattern {
            data[i..i + pattern.len()].fill(0);
            i += pattern.len();
        } else {
            i += 1;
        }
    }
}

/// Interface digest of an emitted `.rmeta`; see the module docs.
fn interface_hash(rmeta: &Path, sources: &SourceSet) -> Result<String, RunError> {
    let mut data = fs::read(rmeta).map_err(|e| internal(format!("read {}: {e}", rmeta.display())))?;
    let ls = Command::new(rustc_binary()).env("RUSTC_BOOTSTRAP", "1").arg("-Zls=root").arg(rmeta).output();
    let mut hasher = blake3::Hasher::new();
    match ls {
        Ok(out) if out.status.success() => {
            for svh in parse_ls_hashes(&String::from_utf8_lossy(&out.stdout)) {
                mask_pattern(&mut data, &svh);
                let mut svh_le = svh;
                svh_le.reverse();
                mask_pattern(&mut data, &svh_le);
            }
            for sha in &sources.sha256 {
                mask_pattern(&mut data, sha);
            }
            feed(&mut hasher, b"mantle.rmeta-interface.v1");
        }
        _ => feed(&mut hasher, b"mantle.rmeta-raw.v1"),
    }
    feed(&mut hasher, &data);
    Ok(blake3_tag(&hasher))
}

fn raw_hash(path: &Path) -> Result<String, RunError> {
    let data = fs::read(path).map_err(|e| internal(format!("read {}: {e}", path.display())))?;
    Ok(format!("blake3:{}", blake3::hash(&data).to_hex()))
}

#[derive(Serialize, Deserialize)]
struct RmetaSidecar {
    input_key: String,
    rmeta_raw_blake3: String,
    rmeta_interface_blake3: String,
}

fn sidecar_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.rmeta.key.json"))
}

fn read_sidecar(path: &Path) -> Option<RmetaSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn atomic_tmp_path(dst: &Path, tag: &str) -> PathBuf {
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dst.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp_name = format!(".{fname}.{tag}-{}-{seq}", std::process::id());
    match dst.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let tmp = atomic_tmp_path(path, "tmp");
    fs::write(&tmp, bytes).map_err(|e| internal(format!("write {}: {e}", tmp.display())))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(internal(format!("rename {}: {e}", path.display())));
    }
    Ok(())
}

fn sanitize_cas_key(key: &str) -> String {
    key.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

fn cas_entry_dir(out_dir: &Path, kind: &str, key: &str) -> PathBuf {
    out_dir.join(".cas").join(kind).join(sanitize_cas_key(key))
}

fn link_or_copy_atomic(src: &Path, dst: &Path) -> Result<(), RunError> {
    let tmp = atomic_tmp_path(dst, "cas-tmp");
    let _ = fs::remove_file(&tmp);
    if fs::hard_link(src, &tmp).is_err() {
        fs::copy(src, &tmp).map_err(|e| internal(format!("copy {} -> {}: {e}", src.display(), tmp.display())))?;
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(internal(format!("rename {} -> {}: {e}", tmp.display(), dst.display())));
    }
    Ok(())
}

fn compute_input_key(spec: &PipelinedCrateSpec, sources: &SourceSet, dep_hashes: &BTreeMap<&str, &str>) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, RMETA_INPUT_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, spec.crate_name.as_bytes());
    feed(&mut hasher, spec.crate_type.as_bytes());
    feed(&mut hasher, spec.edition.as_bytes());
    feed(&mut hasher, sources.digest.as_bytes());
    for flag in &spec.extra_flags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"deps");
    for (dep, hash) in dep_hashes {
        feed(&mut hasher, dep.as_bytes());
        feed(&mut hasher, hash.as_bytes());
    }
    blake3_tag(&hasher)
}

/// Runs `rustc --emit=metadata` for every crate in topological waves (executing
/// independent ready crates concurrently across CPU cores), skipping crates
/// whose inputs (own sources + dependency interface hashes) are unchanged since
/// the previous run recorded in `out_dir` / `prev_rmeta_hashes`.
pub fn execute_pipelined_rust_with_early_cutoff(
    crates: &[PipelinedCrateSpec],
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
) -> Result<RmetaEarlyCutoffReport, RunError> {
    let started = Instant::now();
    let order = topo_order(crates)?;
    fs::create_dir_all(out_dir).map_err(|e| internal(format!("create {}: {e}", out_dir.display())))?;

    // Partition topological order into parallel waves by DAG depth so all
    // independent ready crates compile concurrently.
    let mut level_by_name: BTreeMap<&str, usize> = BTreeMap::new();
    let mut waves: Vec<Vec<usize>> = Vec::new();
    for &i in &order {
        let spec = &crates[i];
        let level = spec
            .deps
            .iter()
            .filter_map(|d| level_by_name.get(d.as_str()).copied())
            .max()
            .map_or(0, |m| m + 1);
        level_by_name.insert(spec.crate_name.as_str(), level);
        if waves.len() <= level {
            waves.resize_with(level + 1, Vec::new);
        }
        waves[level].push(i);
    }

    enum CrateOutcome {
        Reused {
            name: String,
            interface: String,
            upstream_touched: bool,
        },
        Compiled {
            name: String,
            interface: String,
        },
    }

    let mut hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut upstream_recompiled: BTreeSet<String> = BTreeSet::new();
    let mut compiled_crates = Vec::new();
    let mut skipped_cutoff = 0usize;
    let mut skipped_unchanged = 0usize;

    for wave in waves {
        let hashes_ref = &hashes;
        let upstream_ref = &upstream_recompiled;
        let wave_results: Vec<Result<CrateOutcome, RunError>> = if wave.len() <= 1 {
            wave.iter()
                .map(|&i| {
                    execute_one_rmeta_crate(&crates[i], out_dir, prev_rmeta_hashes, hashes_ref, upstream_ref)
                        .map(|(interface, compiled, upstream_touched)| {
                            let name = crates[i].crate_name.clone();
                            if compiled {
                                CrateOutcome::Compiled { name, interface }
                            } else {
                                CrateOutcome::Reused {
                                    name,
                                    interface,
                                    upstream_touched,
                                }
                            }
                        })
                })
                .collect()
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = wave
                    .iter()
                    .map(|&i| {
                        let spec = &crates[i];
                        scope.spawn(move || {
                            execute_one_rmeta_crate(spec, out_dir, prev_rmeta_hashes, hashes_ref, upstream_ref).map(
                                |(interface, compiled, upstream_touched)| {
                                    let name = spec.crate_name.clone();
                                    if compiled {
                                        CrateOutcome::Compiled { name, interface }
                                    } else {
                                        CrateOutcome::Reused {
                                            name,
                                            interface,
                                            upstream_touched,
                                        }
                                    }
                                },
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| internal("parallel rustc worker thread panicked"))?
                    })
                    .collect()
            })
        };

        for res in wave_results {
            match res? {
                CrateOutcome::Reused {
                    name,
                    interface,
                    upstream_touched,
                } => {
                    hashes.insert(name.clone(), interface);
                    if upstream_touched {
                        skipped_cutoff += 1;
                        upstream_recompiled.insert(name);
                    } else {
                        skipped_unchanged += 1;
                    }
                }
                CrateOutcome::Compiled { name, interface } => {
                    hashes.insert(name.clone(), interface);
                    compiled_crates.push(name.clone());
                    upstream_recompiled.insert(name);
                }
            }
        }
    }

    Ok(RmetaEarlyCutoffReport {
        compiled_rmeta: compiled_crates.len(),
        skipped_downstream_via_early_cutoff: skipped_cutoff,
        skipped_unchanged,
        compiled_crates,
        rmeta_hashes: hashes,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn execute_one_rmeta_crate(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    hashes: &BTreeMap<String, String>,
    upstream_recompiled: &BTreeSet<String>,
) -> Result<(String, bool, bool), RunError> {
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let dep_hashes: BTreeMap<&str, &str> =
        spec.deps.iter().filter_map(|d| hashes.get(d).map(|h| (d.as_str(), h.as_str()))).collect();
    let key = compute_input_key(spec, &sources, &dep_hashes);
    let out = rmeta_path(out_dir, name);
    let side = sidecar_path(out_dir, name);

    let reusable = read_sidecar(&side).filter(|s| {
        s.input_key == key
            && out.is_file()
            && raw_hash(&out).is_ok_and(|h| h == s.rmeta_raw_blake3)
            && prev_rmeta_hashes.get(name) == Some(&s.rmeta_interface_blake3)
    });
    let upstream_touched = spec.deps.iter().any(|d| upstream_recompiled.contains(d));

    if let Some(sidecar) = reusable {
        return Ok((sidecar.rmeta_interface_blake3, false, upstream_touched));
    }

    let argv = base_argv(spec, out_dir, &format!("--emit=metadata={}", out.display()), false);
    let output = Command::new(&argv[0])
        .env("RUSTC_BOOTSTRAP", "1")
        .arg("-Zsrc-hash-algorithm=sha256")
        .args(&argv[1..])
        .output()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;
    if !output.status.success() {
        return Err(RunError::Build(format!(
            "rustc --emit=metadata failed for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let interface = interface_hash(&out, &sources)?;
    let sidecar = RmetaSidecar {
        input_key: key,
        rmeta_raw_blake3: raw_hash(&out)?,
        rmeta_interface_blake3: interface.clone(),
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    Ok((interface, true, upstream_touched))
}

// ---------------------------------------------------------------------------
// Full 2-stage concurrent `.rmeta` + `.rlib` / binary pipelining
// ---------------------------------------------------------------------------

const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
const AR_HEADER_LEN: usize = 60;

struct ArMember {
    old_offset: usize,
    raw_name: [u8; 16],
    header: [u8; AR_HEADER_LEN],
    payload: Vec<u8>,
}

fn ar_member_name(raw_name: &[u8; 16]) -> &str {
    let trimmed = std::str::from_utf8(raw_name).unwrap_or("").trim_end();
    if trimmed == "/" || trimmed == "//" || trimmed == "/SYM64/" {
        trimmed
    } else {
        trimmed.strip_suffix('/').unwrap_or(trimmed)
    }
}

fn parse_ar_archive(bytes: &[u8]) -> Result<Vec<ArMember>, RunError> {
    if bytes.len() < AR_MAGIC.len() || &bytes[..AR_MAGIC.len()] != AR_MAGIC {
        return Err(internal("invalid GNU ar archive magic in .rlib"));
    }
    let mut members = Vec::new();
    let mut pos = AR_MAGIC.len();
    while pos < bytes.len() {
        if pos + AR_HEADER_LEN > bytes.len() {
            return Err(internal("truncated GNU ar member header in .rlib"));
        }
        let mut header = [0u8; AR_HEADER_LEN];
        header.copy_from_slice(&bytes[pos..pos + AR_HEADER_LEN]);
        if &header[58..60] != b"`\n" {
            return Err(internal("corrupt GNU ar member header trailer in .rlib"));
        }
        let mut raw_name = [0u8; 16];
        raw_name.copy_from_slice(&header[0..16]);
        let size_str = std::str::from_utf8(&header[48..58])
            .map_err(|_| internal("non-UTF8 member size in .rlib"))?
            .trim();
        let size: usize = size_str
            .parse()
            .map_err(|e| internal(format!("invalid member size `{size_str}` in .rlib: {e}")))?;
        let payload_start = pos + AR_HEADER_LEN;
        let payload_end = payload_start
            .checked_add(size)
            .ok_or_else(|| internal("member size overflow in .rlib"))?;
        if payload_end > bytes.len() {
            return Err(internal("truncated GNU ar member payload in .rlib"));
        }
        members.push(ArMember {
            old_offset: pos,
            raw_name,
            header,
            payload: bytes[payload_start..payload_end].to_vec(),
        });
        pos = payload_end + (size % 2);
    }
    Ok(members)
}

fn extract_ar_member(archive_bytes: &[u8], target_name: &str) -> Result<Vec<u8>, RunError> {
    let members = parse_ar_archive(archive_bytes)?;
    members
        .into_iter()
        .find(|m| ar_member_name(&m.raw_name) == target_name)
        .map(|m| m.payload)
        .ok_or_else(|| internal(format!("member `{target_name}` not found in .rlib archive")))
}

fn replace_ar_member(archive_bytes: &[u8], target_name: &str, new_payload: &[u8]) -> Result<Vec<u8>, RunError> {
    let mut members = parse_ar_archive(archive_bytes)?;
    let mut replaced = false;
    for m in &mut members {
        if ar_member_name(&m.raw_name) == target_name {
            let size_field = format!("{:<10}", new_payload.len());
            if size_field.len() != 10 {
                return Err(internal("replacement archive member exceeds 10-digit ar size limit"));
            }
            m.header[48..58].copy_from_slice(size_field.as_bytes());
            m.payload = new_payload.to_vec();
            replaced = true;
            break;
        }
    }
    if !replaced {
        return Err(internal(format!("member `{target_name}` not found in .rlib archive")));
    }

    // Recompute member header offsets and remap GNU ar symbol-table offsets.
    let mut old_to_new: BTreeMap<usize, usize> = BTreeMap::new();
    let mut cursor = AR_MAGIC.len();
    for m in &members {
        old_to_new.insert(m.old_offset, cursor);
        cursor += AR_HEADER_LEN + m.payload.len() + (m.payload.len() % 2);
    }

    for m in &mut members {
        let name = ar_member_name(&m.raw_name);
        if name == "/" && m.payload.len() >= 4 {
            let count = u32::from_be_bytes([m.payload[0], m.payload[1], m.payload[2], m.payload[3]]) as usize;
            let table_end = 4usize.saturating_add(count.saturating_mul(4));
            if table_end <= m.payload.len() {
                for idx in 0..count {
                    let off = 4 + idx * 4;
                    let old_off = u32::from_be_bytes([
                        m.payload[off],
                        m.payload[off + 1],
                        m.payload[off + 2],
                        m.payload[off + 3],
                    ]) as usize;
                    if let Some(&new_off) = old_to_new.get(&old_off) {
                        let new_u32 = u32::try_from(new_off)
                            .map_err(|_| internal("ar symbol table offset exceeded u32::MAX"))?;
                        m.payload[off..off + 4].copy_from_slice(&new_u32.to_be_bytes());
                    }
                }
            }
        } else if name == "/SYM64/" && m.payload.len() >= 8 {
            let count = u64::from_be_bytes([
                m.payload[0],
                m.payload[1],
                m.payload[2],
                m.payload[3],
                m.payload[4],
                m.payload[5],
                m.payload[6],
                m.payload[7],
            ]) as usize;
            let table_end = 8usize.saturating_add(count.saturating_mul(8));
            if table_end <= m.payload.len() {
                for idx in 0..count {
                    let off = 8 + idx * 8;
                    let old_off = u64::from_be_bytes([
                        m.payload[off],
                        m.payload[off + 1],
                        m.payload[off + 2],
                        m.payload[off + 3],
                        m.payload[off + 4],
                        m.payload[off + 5],
                        m.payload[off + 6],
                        m.payload[off + 7],
                    ]) as usize;
                    if let Some(&new_off) = old_to_new.get(&old_off) {
                        let new_u64 = u64::try_from(new_off)
                            .map_err(|_| internal("ar sym64 offset exceeded u64::MAX"))?;
                        m.payload[off..off + 8].copy_from_slice(&new_u64.to_be_bytes());
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(cursor);
    out.extend_from_slice(AR_MAGIC);
    for m in &members {
        out.extend_from_slice(&m.header);
        out.extend_from_slice(&m.payload);
        if m.payload.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    Ok(out)
}

#[derive(Serialize, Deserialize)]
struct RlibSidecar {
    input_key: String,
    rlib_raw_blake3: String,
}

#[derive(Serialize, Deserialize)]
struct BinSidecar {
    input_key: String,
    bin_raw_blake3: String,
}

fn rlib_sidecar_path(rlib_dir: &Path, name: &str) -> PathBuf {
    rlib_dir.join(format!("lib{name}.rlib.key.json"))
}

fn bin_sidecar_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("{name}.bin.key.json"))
}

fn read_rlib_sidecar(path: &Path) -> Option<RlibSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_bin_sidecar(path: &Path) -> Option<BinSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Refreshes the recorded raw BLAKE3 digest in a binary's sidecar after an
/// in-place post-link transformation (such as `.note.mantle.provenance` stamping)
/// so subsequent warm builds recognize the stamped binary as up to date.
pub(crate) fn refresh_pipelined_binary_sidecar(out_dir: &Path, crate_name: &str) -> Result<(), RunError> {
    let bin_path = out_dir.join(crate_name);
    let side_path = bin_sidecar_path(out_dir, crate_name);
    let Some(mut sidecar) = read_bin_sidecar(&side_path) else {
        return Ok(());
    };
    sidecar.bin_raw_blake3 = raw_hash(&bin_path)?;
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode bin sidecar: {e}")))?;
    write_atomic(&side_path, &json)
}

fn compute_rlib_input_key(
    spec: &PipelinedCrateSpec,
    sources: &SourceSet,
    own_interface_hash: &str,
    stub_raw_hash: &str,
    dep_rmeta_hashes: &BTreeMap<String, String>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, RLIB_INPUT_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, spec.crate_name.as_bytes());
    feed(&mut hasher, spec.edition.as_bytes());
    feed(&mut hasher, sources.digest.as_bytes());
    feed(&mut hasher, own_interface_hash.as_bytes());
    feed(&mut hasher, stub_raw_hash.as_bytes());
    for flag in &spec.extra_flags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"deps");
    for (dep, hash) in dep_rmeta_hashes {
        feed(&mut hasher, dep.as_bytes());
        feed(&mut hasher, hash.as_bytes());
    }
    blake3_tag(&hasher)
}

fn compute_bin_input_key(
    spec: &PipelinedCrateSpec,
    sources: &SourceSet,
    transitive_rlib_hashes: &BTreeMap<String, String>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, BIN_INPUT_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, spec.crate_name.as_bytes());
    feed(&mut hasher, spec.edition.as_bytes());
    feed(&mut hasher, sources.digest.as_bytes());
    for flag in &spec.extra_flags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"transitive_rlibs");
    for (dep, hash) in transitive_rlib_hashes {
        feed(&mut hasher, dep.as_bytes());
        feed(&mut hasher, hash.as_bytes());
    }
    blake3_tag(&hasher)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum FullActionId {
    Rmeta(usize),
    Rlib(usize),
    Bin(usize),
}

/// Priority-queue wrapper for [`FullActionId`] so `.rmeta` wavefronts always
/// preempt slower LLVM `.rlib` codegen and final binary links, ordered by
/// descending critical-path depth within each tier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ScheduledAction {
    priority_tier: u8,
    critical_path_depth: usize,
    action: FullActionId,
}

impl ScheduledAction {
    fn new(action: FullActionId, critical_path_depth: &[usize]) -> Self {
        let (priority_tier, depth) = match action {
            FullActionId::Rmeta(i) => (2, critical_path_depth[i]),
            FullActionId::Rlib(i) => (1, critical_path_depth[i]),
            FullActionId::Bin(i) => (0, critical_path_depth[i]),
        };
        Self {
            priority_tier,
            critical_path_depth: depth,
            action,
        }
    }
}

impl Ord for ScheduledAction {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.priority_tier
            .cmp(&other.priority_tier)
            .then_with(|| self.critical_path_depth.cmp(&other.critical_path_depth))
            .then_with(|| other.action.cmp(&self.action))
    }
}

impl PartialOrd for ScheduledAction {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn try_restore_rmeta_from_cas(
    out_dir: &Path,
    name: &str,
    key: &str,
    rmeta_out: &Path,
    stub_out: &Path,
    side: &Path,
) -> Option<RmetaSidecar> {
    let cas_dir = cas_entry_dir(out_dir, "rmeta", key);
    let cas_sidecar = read_sidecar(&cas_dir.join("sidecar.json"))?;
    if cas_sidecar.input_key != key {
        return None;
    }
    let cas_rmeta = cas_dir.join(format!("lib{name}.rmeta"));
    let cas_stub = cas_dir.join(format!("lib{name}.rlib.stub"));
    if !cas_rmeta.is_file() || !cas_stub.is_file() {
        return None;
    }
    if raw_hash(&cas_rmeta).ok().as_deref() != Some(cas_sidecar.rmeta_raw_blake3.as_str()) {
        return None;
    }
    link_or_copy_atomic(&cas_rmeta, rmeta_out).ok()?;
    link_or_copy_atomic(&cas_stub, stub_out).ok()?;
    let json = serde_json::to_vec(&cas_sidecar).ok()?;
    write_atomic(side, &json).ok()?;
    Some(cas_sidecar)
}

fn populate_rmeta_cas(
    out_dir: &Path,
    name: &str,
    rmeta_out: &Path,
    stub_out: &Path,
    sidecar: &RmetaSidecar,
) {
    let cas_dir = cas_entry_dir(out_dir, "rmeta", &sidecar.input_key);
    let cas_sidecar_path = cas_dir.join("sidecar.json");
    if read_sidecar(&cas_sidecar_path).is_some_and(|existing| {
        existing.input_key == sidecar.input_key
            && existing.rmeta_raw_blake3 == sidecar.rmeta_raw_blake3
    }) {
        return;
    }
    if fs::create_dir_all(&cas_dir).is_err() {
        return;
    }
    let cas_rmeta = cas_dir.join(format!("lib{name}.rmeta"));
    let cas_stub = cas_dir.join(format!("lib{name}.rlib.stub"));
    if link_or_copy_atomic(rmeta_out, &cas_rmeta).is_err() {
        return;
    }
    if link_or_copy_atomic(stub_out, &cas_stub).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_vec(sidecar) {
        let _ = write_atomic(&cas_sidecar_path, &json);
    }
}

fn try_restore_rlib_from_cas(
    out_dir: &Path,
    name: &str,
    key: &str,
    rlib_out: &Path,
    side: &Path,
) -> Option<RlibSidecar> {
    let cas_dir = cas_entry_dir(out_dir, "rlib", key);
    let cas_sidecar = read_rlib_sidecar(&cas_dir.join("sidecar.json"))?;
    if cas_sidecar.input_key != key {
        return None;
    }
    let cas_rlib = cas_dir.join(format!("lib{name}.rlib"));
    if !cas_rlib.is_file() {
        return None;
    }
    if raw_hash(&cas_rlib).ok().as_deref() != Some(cas_sidecar.rlib_raw_blake3.as_str()) {
        return None;
    }
    link_or_copy_atomic(&cas_rlib, rlib_out).ok()?;
    let json = serde_json::to_vec(&cas_sidecar).ok()?;
    write_atomic(side, &json).ok()?;
    Some(cas_sidecar)
}

fn populate_rlib_cas(out_dir: &Path, name: &str, rlib_out: &Path, sidecar: &RlibSidecar) {
    let cas_dir = cas_entry_dir(out_dir, "rlib", &sidecar.input_key);
    let cas_sidecar_path = cas_dir.join("sidecar.json");
    if read_rlib_sidecar(&cas_sidecar_path).is_some_and(|existing| {
        existing.input_key == sidecar.input_key
            && existing.rlib_raw_blake3 == sidecar.rlib_raw_blake3
    }) {
        return;
    }
    if fs::create_dir_all(&cas_dir).is_err() {
        return;
    }
    let cas_rlib = cas_dir.join(format!("lib{name}.rlib"));
    if link_or_copy_atomic(rlib_out, &cas_rlib).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_vec(sidecar) {
        let _ = write_atomic(&cas_sidecar_path, &json);
    }
}

fn try_restore_bin_from_cas(
    out_dir: &Path,
    name: &str,
    key: &str,
    bin_out: &Path,
    side: &Path,
) -> Option<BinSidecar> {
    let cas_dir = cas_entry_dir(out_dir, "bin", key);
    let cas_sidecar = read_bin_sidecar(&cas_dir.join("sidecar.json"))?;
    if cas_sidecar.input_key != key {
        return None;
    }
    let cas_bin = cas_dir.join(name);
    if !cas_bin.is_file() {
        return None;
    }
    if raw_hash(&cas_bin).ok().as_deref() != Some(cas_sidecar.bin_raw_blake3.as_str()) {
        return None;
    }
    link_or_copy_atomic(&cas_bin, bin_out).ok()?;
    let json = serde_json::to_vec(&cas_sidecar).ok()?;
    write_atomic(side, &json).ok()?;
    Some(cas_sidecar)
}

fn populate_bin_cas(out_dir: &Path, name: &str, bin_out: &Path, sidecar: &BinSidecar) {
    let cas_dir = cas_entry_dir(out_dir, "bin", &sidecar.input_key);
    let cas_sidecar_path = cas_dir.join("sidecar.json");
    if read_bin_sidecar(&cas_sidecar_path).is_some_and(|existing| {
        existing.input_key == sidecar.input_key
            && existing.bin_raw_blake3 == sidecar.bin_raw_blake3
    }) {
        return;
    }
    if fs::create_dir_all(&cas_dir).is_err() {
        return;
    }
    let cas_bin = cas_dir.join(name);
    if link_or_copy_atomic(bin_out, &cas_bin).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_vec(sidecar) {
        let _ = write_atomic(&cas_sidecar_path, &json);
    }
}

enum FullActionOutcome {
    Rmeta {
        name: String,
        interface: String,
        rmeta_raw_blake3: String,
        svh_changed: bool,
        compiled: bool,
        upstream_touched: bool,
    },
    Rlib {
        name: String,
        rlib_raw_blake3: String,
        compiled: bool,
        upstream_touched: bool,
    },
    Bin {
        name: String,
        bin_path: PathBuf,
        linked: bool,
    },
}

fn collect_transitive_lib_deps(
    crate_idx: usize,
    crates: &[PipelinedCrateSpec],
    index_by_name: &BTreeMap<&str, usize>,
) -> BTreeSet<usize> {
    let mut visited = BTreeSet::new();
    let mut stack: Vec<usize> = crates[crate_idx]
        .deps
        .iter()
        .filter_map(|d| index_by_name.get(d.as_str()).copied())
        .collect();
    while let Some(idx) = stack.pop() {
        if visited.insert(idx) {
            for dep in &crates[idx].deps {
                if let Some(&dep_idx) = index_by_name.get(dep.as_str()) {
                    stack.push(dep_idx);
                }
            }
        }
    }
    visited
}

fn execute_full_rmeta_action(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    rmeta_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    dep_rmeta_raw_hashes: &BTreeMap<String, String>,
    upstream_touched: bool,
    upstream_svh_changed: bool,
) -> Result<FullActionOutcome, RunError> {
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let dep_ref: BTreeMap<&str, &str> = dep_rmeta_raw_hashes
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let key = compute_input_key(spec, &sources, &dep_ref);

    let rmeta_out = rmeta_path(rmeta_dir, name);
    let stub_out = rmeta_dir.join(format!("lib{name}.rlib.stub"));
    let side = sidecar_path(rmeta_dir, name);

    let existing_sidecar = read_sidecar(&side);
    let reusable = existing_sidecar.as_ref().filter(|s| {
        !upstream_svh_changed
            && s.input_key == key
            && rmeta_out.is_file()
            && stub_out.is_file()
            && raw_hash(&rmeta_out).is_ok_and(|h| h == s.rmeta_raw_blake3)
            && prev_rmeta_hashes.get(name) == Some(&s.rmeta_interface_blake3)
    });

    if let Some(sidecar) = reusable {
        return Ok(FullActionOutcome::Rmeta {
            name: spec.crate_name.clone(),
            interface: sidecar.rmeta_interface_blake3.clone(),
            rmeta_raw_blake3: sidecar.rmeta_raw_blake3.clone(),
            svh_changed: false,
            compiled: false,
            upstream_touched,
        });
    }

    let old_rmeta_raw = if rmeta_out.is_file() {
        raw_hash(&rmeta_out).ok()
    } else {
        None
    };
    if let Some(restored) =
        try_restore_rmeta_from_cas(out_dir, name, &key, &rmeta_out, &stub_out, &side)
    {
        let svh_changed = old_rmeta_raw.as_deref() != Some(restored.rmeta_raw_blake3.as_str());
        return Ok(FullActionOutcome::Rmeta {
            name: spec.crate_name.clone(),
            interface: restored.rmeta_interface_blake3,
            rmeta_raw_blake3: restored.rmeta_raw_blake3,
            svh_changed,
            compiled: false,
            upstream_touched,
        });
    }

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let rmeta_new = rmeta_dir.join(format!("tmp-{}-{seq}-lib{name}.rmeta", std::process::id()));
    let stub_new = rmeta_dir.join(format!("tmp-{}-{seq}-lib{name}.rlib", std::process::id()));

    let emit = format!("--emit=metadata={},link={}", rmeta_new.display(), stub_new.display());
    let argv = base_argv(spec, rmeta_dir, &emit, false);
    let output = Command::new(&argv[0])
        .current_dir(rmeta_dir)
        .env("RUSTC_BOOTSTRAP", "1")
        .arg("-Zno-codegen")
        .arg("-Zsrc-hash-algorithm=sha256")
        .args(&argv[1..])
        .output()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;
    if !output.status.success() {
        let _ = fs::remove_file(&rmeta_new);
        let _ = fs::remove_file(&stub_new);
        return Err(RunError::Build(format!(
            "rustc --emit=metadata failed for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    let interface = interface_hash(&rmeta_new, &sources)?;
    let preserve_canonical_svh = !upstream_svh_changed
        && prev_rmeta_hashes.get(name) == Some(&interface)
        && rmeta_out.is_file()
        && stub_out.is_file()
        && existing_sidecar
            .as_ref()
            .is_some_and(|s| s.rmeta_interface_blake3 == interface);

    let svh_changed = if preserve_canonical_svh {
        let _ = fs::remove_file(&rmeta_new);
        let _ = fs::remove_file(&stub_new);
        false
    } else {
        fs::rename(&rmeta_new, &rmeta_out)
            .map_err(|e| internal(format!("rename {} -> {}: {e}", rmeta_new.display(), rmeta_out.display())))?;
        fs::rename(&stub_new, &stub_out)
            .map_err(|e| internal(format!("rename {} -> {}: {e}", stub_new.display(), stub_out.display())))?;
        true
    };

    let rmeta_raw_blake3 = raw_hash(&rmeta_out)?;
    let sidecar = RmetaSidecar {
        input_key: key,
        rmeta_raw_blake3: rmeta_raw_blake3.clone(),
        rmeta_interface_blake3: interface.clone(),
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    populate_rmeta_cas(out_dir, name, &rmeta_out, &stub_out, &sidecar);

    Ok(FullActionOutcome::Rmeta {
        name: spec.crate_name.clone(),
        interface,
        rmeta_raw_blake3,
        svh_changed,
        compiled: true,
        upstream_touched,
    })
}

fn execute_full_rlib_action(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    rmeta_dir: &Path,
    rlib_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    own_interface_hash: &str,
    dep_rmeta_hashes: &BTreeMap<String, String>,
    upstream_touched: bool,
) -> Result<FullActionOutcome, RunError> {
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let stub_path = rmeta_dir.join(format!("lib{name}.rlib.stub"));
    let stub_raw = raw_hash(&stub_path)?;
    let key = compute_rlib_input_key(spec, &sources, own_interface_hash, &stub_raw, dep_rmeta_hashes);

    let rlib_out = rlib_path(rlib_dir, name);
    let side = rlib_sidecar_path(rlib_dir, name);

    let reusable = read_rlib_sidecar(&side).filter(|s| {
        s.input_key == key
            && rlib_out.is_file()
            && raw_hash(&rlib_out).is_ok_and(|h| h == s.rlib_raw_blake3)
            && prev_rmeta_hashes.get(name).map(String::as_str) == Some(own_interface_hash)
    });

    if let Some(sidecar) = reusable {
        return Ok(FullActionOutcome::Rlib {
            name: spec.crate_name.clone(),
            rlib_raw_blake3: sidecar.rlib_raw_blake3,
            compiled: false,
            upstream_touched,
        });
    }

    if let Some(restored) = try_restore_rlib_from_cas(out_dir, name, &key, &rlib_out, &side) {
        return Ok(FullActionOutcome::Rlib {
            name: spec.crate_name.clone(),
            rlib_raw_blake3: restored.rlib_raw_blake3,
            compiled: false,
            upstream_touched,
        });
    }

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let rlib_new = rlib_dir.join(format!("tmp-{}-{seq}-lib{name}.rlib", std::process::id()));
    // Buck2-style Rust pipelining: `--crate-type lib --emit=link` consumes ONLY
    // dependency `.rmeta` files (`-L dependency=<rmeta_dir>` + `--extern d=libd.rmeta`),
    // allowing `A:rlib` to execute concurrently with downstream `B:rmeta` and `B:rlib`.
    let argv = base_argv(spec, rmeta_dir, &format!("--emit=link={}", rlib_new.display()), false);
    let output = Command::new(&argv[0])
        .current_dir(rlib_dir)
        .env("RUSTC_BOOTSTRAP", "1")
        .args(&argv[1..])
        .output()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;
    if !output.status.success() {
        let _ = fs::remove_file(&rlib_new);
        return Err(RunError::Build(format!(
            "rustc --emit=link (rlib) failed for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    // Align the embedded `lib.rmeta` inside the freshly emitted `.rlib` with the
    // canonical SVH-preserving `lib.rmeta` from `stub_path` so unchanged downstream
    // `.rlib`s never trigger E0460 SVH mismatches at final binary link time.
    let stub_bytes = fs::read(&stub_path).map_err(|e| internal(format!("read {}: {e}", stub_path.display())))?;
    let canonical_lib_rmeta = extract_ar_member(&stub_bytes, "lib.rmeta")?;
    let raw_rlib_bytes = fs::read(&rlib_new).map_err(|e| internal(format!("read {}: {e}", rlib_new.display())))?;
    let patched_rlib_bytes = replace_ar_member(&raw_rlib_bytes, "lib.rmeta", &canonical_lib_rmeta)?;
    fs::write(&rlib_new, &patched_rlib_bytes)
        .map_err(|e| internal(format!("write patched {}: {e}", rlib_new.display())))?;
    fs::rename(&rlib_new, &rlib_out)
        .map_err(|e| internal(format!("rename {} -> {}: {e}", rlib_new.display(), rlib_out.display())))?;

    let rlib_raw = raw_hash(&rlib_out)?;
    let sidecar = RlibSidecar {
        input_key: key,
        rlib_raw_blake3: rlib_raw.clone(),
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode rlib sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    populate_rlib_cas(out_dir, name, &rlib_out, &sidecar);

    Ok(FullActionOutcome::Rlib {
        name: spec.crate_name.clone(),
        rlib_raw_blake3: rlib_raw,
        compiled: true,
        upstream_touched,
    })
}

fn execute_full_bin_action(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    rlib_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    transitive_rlib_hashes: &BTreeMap<String, String>,
) -> Result<FullActionOutcome, RunError> {
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let key = compute_bin_input_key(spec, &sources, transitive_rlib_hashes);

    let bin_out = out_dir.join(name);
    let side = bin_sidecar_path(out_dir, name);

    let prev_ok = !prev_rmeta_hashes.is_empty() || spec.deps.is_empty();
    let reusable = read_bin_sidecar(&side).filter(|s| {
        prev_ok
            && s.input_key == key
            && bin_out.is_file()
            && raw_hash(&bin_out).is_ok_and(|h| h == s.bin_raw_blake3)
    });

    if reusable.is_some() {
        return Ok(FullActionOutcome::Bin {
            name: spec.crate_name.clone(),
            bin_path: bin_out,
            linked: false,
        });
    }

    if try_restore_bin_from_cas(out_dir, name, &key, &bin_out, &side).is_some() {
        return Ok(FullActionOutcome::Bin {
            name: spec.crate_name.clone(),
            bin_path: bin_out,
            linked: false,
        });
    }

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let bin_new = out_dir.join(format!("tmp-{}-{seq}-{name}", std::process::id()));
    let argv = base_argv(spec, rlib_dir, &format!("--emit=link={}", bin_new.display()), true);
    let output = Command::new(&argv[0])
        .current_dir(out_dir)
        .env("RUSTC_BOOTSTRAP", "1")
        .args(&argv[1..])
        .output()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;
    if !output.status.success() {
        let _ = fs::remove_file(&bin_new);
        return Err(RunError::Build(format!(
            "rustc --emit=link (bin) failed for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    fs::rename(&bin_new, &bin_out)
        .map_err(|e| internal(format!("rename {} -> {}: {e}", bin_new.display(), bin_out.display())))?;

    let sidecar = BinSidecar {
        input_key: key,
        bin_raw_blake3: raw_hash(&bin_out)?,
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode bin sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    populate_bin_cas(out_dir, name, &bin_out, &sidecar);

    Ok(FullActionOutcome::Bin {
        name: spec.crate_name.clone(),
        bin_path: bin_out,
        linked: true,
    })
}

/// Executes a full 2-stage concurrent `.rmeta` + `.rlib`/binary pipelined Rust
/// build across CPU cores with true full-binary early cutoff.
///
/// - Every `"lib"` crate `A` has two actions: `A:rmeta` and `A:rlib`. `A:rlib`
///   depends only on `A:rmeta` (and transitively `deps(A):rmeta`), never on
///   `deps(A):rlib`, so `A:rlib` runs concurrently with downstream `B:rmeta`
///   and `B:rlib`.
/// - Every `"bin"` crate `B` links `<out_dir>/<B>` once all of its transitive
///   library `.rlib`s are ready, keying its sidecar on the raw BLAKE3 hashes of
///   every transitive `.rlib` so private-body edits in any root library always
///   re-link `B` while skipping all unchanged downstream library crates.
pub fn execute_full_pipelined_rust_build(
    crates: &[PipelinedCrateSpec],
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
) -> Result<FullPipelinedBuildReport, RunError> {
    let started = Instant::now();
    let order = topo_order(crates)?;
    let rmeta_dir = out_dir.join("rmeta");
    let rlib_dir = out_dir.join("rlib");
    fs::create_dir_all(&rmeta_dir).map_err(|e| internal(format!("create {}: {e}", rmeta_dir.display())))?;
    fs::create_dir_all(&rlib_dir).map_err(|e| internal(format!("create {}: {e}", rlib_dir.display())))?;

    if crates.is_empty() {
        return Ok(FullPipelinedBuildReport {
            compiled_rmeta: 0,
            compiled_rlibs: 0,
            linked_bins: 0,
            skipped_rmeta_via_early_cutoff: 0,
            skipped_rlib_via_early_cutoff: 0,
            skipped_unchanged: 0,
            binary_outputs: BTreeMap::new(),
            rmeta_hashes: BTreeMap::new(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    }

    let index_by_name: BTreeMap<&str, usize> = crates
        .iter()
        .enumerate()
        .map(|(i, c)| (c.crate_name.as_str(), i))
        .collect();

    // Compute critical_path_depth[i] = longest path (in crate edges) from crate i to a sink.
    let mut crate_dependents: Vec<Vec<usize>> = vec![Vec::new(); crates.len()];
    for (i, spec) in crates.iter().enumerate() {
        for dep in &spec.deps {
            if let Some(&dep_idx) = index_by_name.get(dep.as_str()) {
                crate_dependents[dep_idx].push(i);
            }
        }
    }
    let mut critical_path_depth = vec![0usize; crates.len()];
    for &i in order.iter().rev() {
        critical_path_depth[i] = crate_dependents[i]
            .iter()
            .map(|&child| critical_path_depth[child] + 1)
            .max()
            .unwrap_or(0);
    }

    let mut in_degree: BTreeMap<FullActionId, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<FullActionId, Vec<FullActionId>> = BTreeMap::new();
    let mut transitive_lib_deps_by_crate: Vec<BTreeSet<usize>> = Vec::with_capacity(crates.len());

    for (i, spec) in crates.iter().enumerate() {
        let trans = collect_transitive_lib_deps(i, crates, &index_by_name);
        transitive_lib_deps_by_crate.push(trans);
        if spec.crate_type == "lib" {
            let rmeta_id = FullActionId::Rmeta(i);
            let rlib_id = FullActionId::Rlib(i);
            in_degree.insert(rmeta_id, spec.deps.len());
            in_degree.insert(rlib_id, 1);
            dependents.entry(rmeta_id).or_default().push(rlib_id);
            for dep in &spec.deps {
                if let Some(&dep_idx) = index_by_name.get(dep.as_str()) {
                    dependents.entry(FullActionId::Rmeta(dep_idx)).or_default().push(rmeta_id);
                }
            }
        } else {
            let bin_id = FullActionId::Bin(i);
            let trans_deps = &transitive_lib_deps_by_crate[i];
            in_degree.insert(bin_id, trans_deps.len());
            for &dep_idx in trans_deps {
                dependents.entry(FullActionId::Rlib(dep_idx)).or_default().push(bin_id);
            }
        }
    }

    let total_actions = in_degree.len();
    let mut ready = BinaryHeap::new();
    for (&action, &deg) in &in_degree {
        if deg == 0 {
            ready.push(ScheduledAction::new(action, &critical_path_depth));
        }
    }

    struct SchedulerState {
        ready: BinaryHeap<ScheduledAction>,
        in_degree: BTreeMap<FullActionId, usize>,
        remaining: usize,
        error: Option<RunError>,
        rmeta_hashes: BTreeMap<String, String>,
        rmeta_raw_hashes: BTreeMap<String, String>,
        rmeta_svh_changed: BTreeSet<String>,
        rmeta_upstream_recompiled: BTreeSet<String>,
        rlib_raw_hashes: BTreeMap<String, String>,
        rlib_upstream_recompiled: BTreeSet<String>,
        compiled_rmeta: usize,
        compiled_rlibs: usize,
        linked_bins: usize,
        skipped_rmeta_via_early_cutoff: usize,
        skipped_rlib_via_early_cutoff: usize,
        skipped_unchanged: usize,
        binary_outputs: BTreeMap<String, PathBuf>,
    }

    let shared = (
        Mutex::new(SchedulerState {
            ready,
            in_degree,
            remaining: total_actions,
            error: None,
            rmeta_hashes: BTreeMap::new(),
            rmeta_raw_hashes: BTreeMap::new(),
            rmeta_svh_changed: BTreeSet::new(),
            rmeta_upstream_recompiled: BTreeSet::new(),
            rlib_raw_hashes: BTreeMap::new(),
            rlib_upstream_recompiled: BTreeSet::new(),
            compiled_rmeta: 0,
            compiled_rlibs: 0,
            linked_bins: 0,
            skipped_rmeta_via_early_cutoff: 0,
            skipped_rlib_via_early_cutoff: 0,
            skipped_unchanged: 0,
            binary_outputs: BTreeMap::new(),
        }),
        Condvar::new(),
    );

    let worker_count = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .min(total_actions.max(1));

    let dependents_ref = &dependents;
    let trans_ref = &transitive_lib_deps_by_crate;
    let critical_path_depth_ref = &critical_path_depth;
    let rmeta_dir_ref = &rmeta_dir;
    let rlib_dir_ref = &rlib_dir;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let shared_ref = &shared;
            scope.spawn(move || {
                let (lock, cvar) = shared_ref;
                loop {
                    let next_job = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while guard.ready.is_empty() && guard.remaining > 0 && guard.error.is_none() {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                        if guard.error.is_some() || guard.remaining == 0 {
                            break;
                        }
                        let Some(scheduled) = guard.ready.pop() else {
                            continue;
                        };
                        let action = scheduled.action;
                        match action {
                            FullActionId::Rmeta(idx) => {
                                let spec = &crates[idx];
                                let dep_hashes: BTreeMap<String, String> = spec
                                    .deps
                                    .iter()
                                    .filter_map(|d| guard.rmeta_raw_hashes.get(d).map(|h| (d.clone(), h.clone())))
                                    .collect();
                                let upstream_touched =
                                    spec.deps.iter().any(|d| guard.rmeta_upstream_recompiled.contains(d));
                                let upstream_svh_changed =
                                    spec.deps.iter().any(|d| guard.rmeta_svh_changed.contains(d));
                                (action, dep_hashes, String::new(), upstream_touched, upstream_svh_changed)
                            }
                            FullActionId::Rlib(idx) => {
                                let spec = &crates[idx];
                                let own_hash = guard
                                    .rmeta_hashes
                                    .get(&spec.crate_name)
                                    .cloned()
                                    .unwrap_or_default();
                                let dep_hashes: BTreeMap<String, String> = spec
                                    .deps
                                    .iter()
                                    .filter_map(|d| guard.rmeta_raw_hashes.get(d).map(|h| (d.clone(), h.clone())))
                                    .collect();
                                let upstream_touched = spec.deps.iter().any(|d| {
                                    guard.rmeta_upstream_recompiled.contains(d)
                                        || guard.rlib_upstream_recompiled.contains(d)
                                });
                                (action, dep_hashes, own_hash, upstream_touched, false)
                            }
                            FullActionId::Bin(idx) => {
                                let trans_rlibs: BTreeMap<String, String> = trans_ref[idx]
                                    .iter()
                                    .filter_map(|&dep_idx| {
                                        let dep_name = &crates[dep_idx].crate_name;
                                        guard
                                            .rlib_raw_hashes
                                            .get(dep_name)
                                            .map(|h| (dep_name.clone(), h.clone()))
                                    })
                                    .collect();
                                (action, trans_rlibs, String::new(), false, false)
                            }
                        }
                    };

                    let (action, dep_map, own_hash, upstream_touched, upstream_svh_changed) = next_job;
                    let result = match action {
                        FullActionId::Rmeta(idx) => execute_full_rmeta_action(
                            &crates[idx],
                            out_dir,
                            rmeta_dir_ref,
                            prev_rmeta_hashes,
                            &dep_map,
                            upstream_touched,
                            upstream_svh_changed,
                        ),
                        FullActionId::Rlib(idx) => execute_full_rlib_action(
                            &crates[idx],
                            out_dir,
                            rmeta_dir_ref,
                            rlib_dir_ref,
                            prev_rmeta_hashes,
                            &own_hash,
                            &dep_map,
                            upstream_touched,
                        ),
                        FullActionId::Bin(idx) => execute_full_bin_action(
                            &crates[idx],
                            out_dir,
                            rlib_dir_ref,
                            prev_rmeta_hashes,
                            &dep_map,
                        ),
                    };

                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    match result {
                        Err(err) => {
                            if guard.error.is_none() {
                                guard.error = Some(err);
                            }
                            cvar.notify_all();
                            break;
                        }
                        Ok(outcome) => {
                            match outcome {
                                FullActionOutcome::Rmeta {
                                    name,
                                    interface,
                                    rmeta_raw_blake3,
                                    svh_changed,
                                    compiled,
                                    upstream_touched,
                                } => {
                                    guard.rmeta_hashes.insert(name.clone(), interface);
                                    guard.rmeta_raw_hashes.insert(name.clone(), rmeta_raw_blake3);
                                    if svh_changed {
                                        guard.rmeta_svh_changed.insert(name.clone());
                                    }
                                    if compiled {
                                        guard.compiled_rmeta += 1;
                                        guard.rmeta_upstream_recompiled.insert(name);
                                    } else if upstream_touched {
                                        guard.skipped_rmeta_via_early_cutoff += 1;
                                        guard.rmeta_upstream_recompiled.insert(name);
                                    } else {
                                        guard.skipped_unchanged += 1;
                                    }
                                }
                                FullActionOutcome::Rlib {
                                    name,
                                    rlib_raw_blake3,
                                    compiled,
                                    upstream_touched,
                                } => {
                                    guard.rlib_raw_hashes.insert(name.clone(), rlib_raw_blake3);
                                    if compiled {
                                        guard.compiled_rlibs += 1;
                                        guard.rlib_upstream_recompiled.insert(name);
                                    } else if upstream_touched {
                                        guard.skipped_rlib_via_early_cutoff += 1;
                                        guard.rlib_upstream_recompiled.insert(name);
                                    } else {
                                        guard.skipped_unchanged += 1;
                                    }
                                }
                                FullActionOutcome::Bin { name, bin_path, linked } => {
                                    guard.binary_outputs.insert(name, bin_path);
                                    if linked {
                                        guard.linked_bins += 1;
                                    } else {
                                        guard.skipped_unchanged += 1;
                                    }
                                }
                            }
                            guard.remaining = guard.remaining.saturating_sub(1);
                            if let Some(next_list) = dependents_ref.get(&action) {
                                for &dep_action in next_list {
                                    if let Some(deg) = guard.in_degree.get_mut(&dep_action) {
                                        *deg = deg.saturating_sub(1);
                                        if *deg == 0 {
                                            guard.ready.push(ScheduledAction::new(
                                                dep_action,
                                                critical_path_depth_ref,
                                            ));
                                        }
                                    }
                                }
                            }
                            cvar.notify_all();
                        }
                    }
                }
            });
        }
    });

    let mut final_state = match shared.0.into_inner() {
        Ok(s) => s,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(err) = final_state.error.take() {
        return Err(err);
    }

    Ok(FullPipelinedBuildReport {
        compiled_rmeta: final_state.compiled_rmeta,
        compiled_rlibs: final_state.compiled_rlibs,
        linked_bins: final_state.linked_bins,
        skipped_rmeta_via_early_cutoff: final_state.skipped_rmeta_via_early_cutoff,
        skipped_rlib_via_early_cutoff: final_state.skipped_rlib_via_early_cutoff,
        skipped_unchanged: final_state.skipped_unchanged,
        binary_outputs: final_state.binary_outputs,
        rmeta_hashes: final_state.rmeta_hashes,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

// ---------------------------------------------------------------------------
// C/C++ depfile + header cutoff
// ---------------------------------------------------------------------------

/// Splits one logical depfile line into `(targets_seen, prerequisites)`.
fn parse_depfile_line(line: &str) -> Vec<PathBuf> {
    let chars: Vec<char> = line.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut have_token = false;
    let mut colon_seen = false;
    let mut deps: Vec<PathBuf> = Vec::new();
    let mut i = 0;

    let mut flush = |current: &mut String, have: &mut bool, colon_seen: bool, tokens: &mut Vec<String>| {
        if *have {
            if colon_seen {
                deps.push(PathBuf::from(std::mem::take(current)));
            } else {
                tokens.push(std::mem::take(current));
            }
            *have = false;
        }
    };

    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => match chars.get(i + 1) {
                Some(' ') | Some('#') | Some('\\') | Some('\t') | Some(':') => {
                    // gcc escapes spaces, `#`; make escapes `\\` only before these.
                    current.push(chars[i + 1]);
                    have_token = true;
                    i += 2;
                    continue;
                }
                _ => {
                    current.push('\\');
                    have_token = true;
                }
            },
            '$' if chars.get(i + 1) == Some(&'$') => {
                current.push('$');
                have_token = true;
                i += 2;
                continue;
            }
            c if c.is_whitespace() => {
                flush(&mut current, &mut have_token, colon_seen, &mut tokens);
            }
            ':' if !colon_seen => {
                let next = chars.get(i + 1);
                let drive_letter = have_token && current.len() == 1 && matches!(next, Some('/') | Some('\\'));
                if drive_letter {
                    current.push(':');
                } else {
                    flush(&mut current, &mut have_token, colon_seen, &mut tokens);
                    colon_seen = true;
                }
            }
            other => {
                current.push(other);
                have_token = true;
            }
        }
        i += 1;
    }
    flush(&mut current, &mut have_token, colon_seen, &mut tokens);
    if colon_seen { deps } else { Vec::new() }
}

/// Parses a Makefile-style depfile (`gcc -MD`, `clang -MMD`) into the ordered,
/// de-duplicated list of prerequisites.
///
/// Handles `\ ` escaped spaces, backslash-newline continuations, `$$`, multiple
/// targets, multiple rules and `-MP` phony (empty) rules.
pub fn parse_makefile_depfile(contents: &str) -> Vec<PathBuf> {
    let joined = contents.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in joined.lines() {
        for dep in parse_depfile_line(line) {
            if seen.insert(dep.clone()) {
                out.push(dep);
            }
        }
    }
    out
}

/// Canonical digest (`blake3:<64-hex>`) over the *contents* of `headers`.
///
/// Headers are de-duplicated by canonical path and their content digests are
/// sorted, so ordering, path spelling and checkout location do not matter:
/// only a content change in some header changes the digest.
pub fn compute_c_header_digest(headers: &[PathBuf]) -> Result<String, RunError> {
    let mut canonical = BTreeSet::new();
    for header in headers {
        let path = fs::canonicalize(header).map_err(|e| internal(format!("header {}: {e}", header.display())))?;
        canonical.insert(path);
    }
    let mut content_digests = Vec::with_capacity(canonical.len());
    for path in &canonical {
        let bytes = fs::read(path).map_err(|e| internal(format!("read {}: {e}", path.display())))?;
        content_digests.push(*blake3::hash(&bytes).as_bytes());
    }
    content_digests.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, C_HEADER_DIGEST_DOMAIN.as_bytes());
    hasher.update(&(content_digests.len() as u64).to_le_bytes());
    for digest in &content_digests {
        hasher.update(digest);
    }
    Ok(blake3_tag(&hasher))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn spec(root: &Path, name: &str, deps: &[&str]) -> PipelinedCrateSpec {
        PipelinedCrateSpec {
            crate_name: name.to_string(),
            crate_type: "lib".to_string(),
            edition: "2021".to_string(),
            src_root: root.join(name).join("lib.rs"),
            deps: deps.iter().map(|d| d.to_string()).collect(),
            extra_flags: Vec::new(),
        }
    }

    const LIB_A_V1: &str = "pub fn public_api(x: u32) -> u32 { private_helper(x) }\n#[inline(never)]\nfn private_helper(x: u32) -> u32 { x + 1 }\n";
    const LIB_A_PRIVATE_EDIT: &str = "pub fn public_api(x: u32) -> u32 { private_helper(x) }\n#[inline(never)]\nfn private_helper(x: u32) -> u32 { x + 2 }\n";
    const LIB_A_PUBLIC_EDIT: &str = "pub fn public_api(x: u64) -> u64 { private_helper(x) }\n#[inline(never)]\nfn private_helper(x: u64) -> u64 { x + 1 }\n";
    const LIB_B: &str = "pub fn use_a(x: u32) -> u32 { (lib_a::public_api(x.into()) as u32) * 2 }\n";

    #[test]
    fn graph_wires_rmeta_and_link_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let mut bin = spec(tmp.path(), "app", &["lib_b"]);
        bin.crate_type = "bin".to_string();
        let crates = vec![
            spec(tmp.path(), "lib_a", &[]),
            spec(tmp.path(), "lib_b", &["lib_a"]),
            bin,
        ];
        let graph = plan_pipelined_rust_graph(&crates, &tmp.path().join("out")).unwrap();
        let node = |id: &str| graph.nodes.iter().find(|n| n.id == id).unwrap();

        assert_eq!(node("lib_a:rmeta").kind, PipelinedActionKind::EmitMetadata);
        assert_eq!(node("lib_a:link").kind, PipelinedActionKind::EmitLink);
        assert_eq!(node("lib_b:rmeta").deps, vec!["lib_a:rmeta"]);
        assert!(!node("lib_b:rmeta").deps.contains(&"lib_a:link".to_string()));
        assert!(node("lib_b:link").deps.contains(&"lib_b:rmeta".to_string()));
        assert!(node("lib_b:link").deps.contains(&"lib_a:link".to_string()));
        assert!(node("lib_b:rmeta").argv.iter().any(|a| a.starts_with("--emit=metadata=")));
        assert!(node("lib_b:link").argv.iter().any(|a| a.starts_with("--emit=link=")));
        assert!(node("lib_b:rmeta").argv.iter().any(|a| a.starts_with("lib_a=") && a.ends_with("liblib_a.rmeta")));
        assert!(node("lib_b:link").argv.iter().any(|a| a.starts_with("lib_a=") && a.ends_with("liblib_a.rlib")));
        assert!(graph.nodes.iter().all(|n| n.id != "app:rmeta"));
        assert!(node("app:link").deps.contains(&"lib_b:link".to_string()));
        assert!(graph.critical_path_pipelined_depth < graph.critical_path_serial_depth);
        assert!(graph.speedup_estimate_pct > 0);
    }

    #[test]
    fn graph_rejects_bad_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let unknown = vec![spec(tmp.path(), "lib_b", &["missing"])];
        assert!(plan_pipelined_rust_graph(&unknown, &out).is_err());
        let cycle = vec![
            spec(tmp.path(), "lib_a", &["lib_b"]),
            spec(tmp.path(), "lib_b", &["lib_a"]),
        ];
        assert!(plan_pipelined_rust_graph(&cycle, &out).is_err());
        let dup = vec![spec(tmp.path(), "lib_a", &[]), spec(tmp.path(), "lib_a", &[])];
        assert!(plan_pipelined_rust_graph(&dup, &out).is_err());
        let mut bad_type = spec(tmp.path(), "lib_a", &[]);
        bad_type.crate_type = "cdylib".to_string();
        assert!(plan_pipelined_rust_graph(&[bad_type], &out).is_err());
    }

    #[test]
    fn single_crate_has_no_speedup() {
        let tmp = tempfile::tempdir().unwrap();
        let graph = plan_pipelined_rust_graph(&[spec(tmp.path(), "lib_a", &[])], tmp.path()).unwrap();
        assert_eq!(graph.critical_path_pipelined_depth, graph.critical_path_serial_depth);
        assert_eq!(graph.speedup_estimate_pct, 0);
    }

    #[test]
    fn real_rustc_early_cutoff_on_private_edit_and_rebuild_on_public_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("lib_a/lib.rs"), LIB_A_V1);
        write(&root.join("lib_b/lib.rs"), LIB_B);
        let crates = vec![spec(root, "lib_a", &[]), spec(root, "lib_b", &["lib_a"])];
        let out = root.join("out");

        // Pipelining shortens the critical path.
        let graph = plan_pipelined_rust_graph(&crates, &out).unwrap();
        assert!(graph.critical_path_pipelined_depth < graph.critical_path_serial_depth);

        // Cold: everything compiles.
        let cold = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(cold.compiled_rmeta, 2, "{cold:?}");
        assert_eq!(cold.skipped_downstream_via_early_cutoff, 0);
        assert!(out.join("liblib_a.rmeta").is_file());
        assert!(out.join("liblib_b.rmeta").is_file());
        let a_hash = cold.rmeta_hashes["lib_a"].clone();
        assert!(a_hash.starts_with("blake3:") && a_hash.len() == "blake3:".len() + 64);

        // Warm: nothing changed.
        let warm = execute_pipelined_rust_with_early_cutoff(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(warm.compiled_rmeta, 0, "{warm:?}");
        assert_eq!(warm.skipped_unchanged, 2);
        assert_eq!(warm.rmeta_hashes, cold.rmeta_hashes);

        // Private body edit: lib_a recompiles, identical interface, lib_b cut off.
        write(&root.join("lib_a/lib.rs"), LIB_A_PRIVATE_EDIT);
        let private = execute_pipelined_rust_with_early_cutoff(&crates, &out, &warm.rmeta_hashes).unwrap();
        assert_eq!(private.compiled_crates, vec!["lib_a"], "{private:?}");
        assert_eq!(private.rmeta_hashes["lib_a"], a_hash, "private edit must not change interface hash");
        assert!(private.skipped_downstream_via_early_cutoff >= 1, "{private:?}");
        assert_eq!(private.rmeta_hashes["lib_b"], cold.rmeta_hashes["lib_b"]);

        // Public signature edit: interface changes, lib_b rebuilds.
        write(&root.join("lib_a/lib.rs"), LIB_A_PUBLIC_EDIT);
        let public = execute_pipelined_rust_with_early_cutoff(&crates, &out, &private.rmeta_hashes).unwrap();
        assert_ne!(public.rmeta_hashes["lib_a"], a_hash, "public edit must change interface hash");
        assert_eq!(public.compiled_crates, vec!["lib_a", "lib_b"], "{public:?}");
        assert_eq!(public.skipped_downstream_via_early_cutoff, 0);
    }

    #[test]
    fn const_fn_body_edit_changes_interface_hash() {
        // `const fn` bodies are encoded in `.rmeta` (MIR), so editing them is
        // an interface change and must not be cut off.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("lib_a/lib.rs"), "pub const fn f(x: u32) -> u32 { x + 1 }\n");
        let crates = vec![spec(root, "lib_a", &[])];
        let out = root.join("out");
        let first = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        write(&root.join("lib_a/lib.rs"), "pub const fn f(x: u32) -> u32 { x + 2 }\n");
        let second = execute_pipelined_rust_with_early_cutoff(&crates, &out, &first.rmeta_hashes).unwrap();
        assert_ne!(first.rmeta_hashes["lib_a"], second.rmeta_hashes["lib_a"]);
    }

    #[test]
    fn missing_prev_hash_forces_recompile() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("lib_a/lib.rs"), LIB_A_V1);
        let crates = vec![spec(root, "lib_a", &[])];
        let out = root.join("out");
        let cold = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        let again = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(again.compiled_rmeta, 1);
        assert_eq!(again.rmeta_hashes, cold.rmeta_hashes);
    }

    #[test]
    fn compile_error_is_build_error() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("lib_a/lib.rs"), "pub fn broken( {");
        let crates = vec![spec(tmp.path(), "lib_a", &[])];
        let err =
            execute_pipelined_rust_with_early_cutoff(&crates, &tmp.path().join("out"), &BTreeMap::new()).unwrap_err();
        assert!(matches!(err, RunError::Build(_)));
    }

    fn paths(items: &[&str]) -> Vec<PathBuf> {
        items.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn depfile_basic_and_multiline() {
        let text = "build/foo.o: src/foo.c include/a.h \\\n  include/b.h \\\n  /usr/include/stdio.h\n";
        assert_eq!(
            parse_makefile_depfile(text),
            paths(&["src/foo.c", "include/a.h", "include/b.h", "/usr/include/stdio.h"])
        );
    }

    #[test]
    fn depfile_escaped_spaces_and_crlf() {
        let text = "out.o: my\\ dir/x.c \\\r\n  other\\ dir/with\\ space.h plain.h\r\n";
        assert_eq!(parse_makefile_depfile(text), paths(&["my dir/x.c", "other dir/with space.h", "plain.h"]));
    }

    #[test]
    fn depfile_multiple_targets_rules_and_phony() {
        let text = "a.o b.o: x.c y.h\n\nc.o: z.c y.h\ny.h:\nz.c:\n";
        assert_eq!(parse_makefile_depfile(text), paths(&["x.c", "y.h", "z.c"]));
    }

    #[test]
    fn depfile_dollar_and_empty() {
        assert_eq!(parse_makefile_depfile("t: a$$b.h\n"), paths(&["a$b.h"]));
        assert!(parse_makefile_depfile("").is_empty());
        assert!(parse_makefile_depfile("target:\n").is_empty());
        assert!(parse_makefile_depfile("no rule here\n").is_empty());
    }

    #[test]
    fn header_digest_is_content_addressed_and_order_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.h");
        let b = tmp.path().join("b.h");
        fs::write(&a, "#define A 1\n").unwrap();
        fs::write(&b, "#define B 2\n").unwrap();
        let d1 = compute_c_header_digest(&[a.clone(), b.clone()]).unwrap();
        let d2 = compute_c_header_digest(&[b.clone(), a.clone(), a.clone()]).unwrap();
        assert_eq!(d1, d2);
        assert!(d1.starts_with("blake3:") && d1.len() == 7 + 64);
        fs::write(&b, "#define B 3\n").unwrap();
        let d3 = compute_c_header_digest(&[a.clone(), b]).unwrap();
        assert_ne!(d1, d3);
        assert!(compute_c_header_digest(&[tmp.path().join("missing.h")]).is_err());
    }

    #[test]
    fn header_digest_from_depfile_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let h = tmp.path().join("h.h");
        fs::write(&h, "int x;\n").unwrap();
        let dep = format!("o.o: main.c {}\n", h.display());
        let headers: Vec<PathBuf> = parse_makefile_depfile(&dep)
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "h"))
            .collect();
        assert_eq!(headers, vec![h.clone()]);
        assert!(compute_c_header_digest(&headers).is_ok());
    }

    #[test]
    fn real_rustc_full_pipelined_6_crate_diamond_early_cutoff_and_runnable_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        // 6-crate diamond workspace:
        //   crate_00 -> mid_1, mid_2 -> app_bin
        //   indep_a  -> indep_b (unrelated branch that stays untouched)
        write(
            &root.join("crate_00/lib.rs"),
            "pub fn root_val() -> &'static str { private_impl() }\n#[inline(never)]\nfn private_impl() -> &'static str { \"val_1\" }\n",
        );
        write(
            &root.join("mid_1/lib.rs"),
            "pub fn left() -> &'static str { crate_00::root_val() }\n",
        );
        write(
            &root.join("mid_2/lib.rs"),
            "pub fn right() -> usize { crate_00::root_val().len() }\n",
        );
        write(
            &root.join("indep_a/lib.rs"),
            "pub fn a() -> u32 { 10 }\n",
        );
        write(
            &root.join("indep_b/lib.rs"),
            "pub fn b() -> u32 { indep_a::a() + 1 }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"{}:{}\", mid_1::left(), mid_2::right()); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_1", "mid_2"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");

        let crates = vec![
            spec(root, "crate_00", &[]),
            spec(root, "mid_1", &["crate_00"]),
            spec(root, "mid_2", &["crate_00"]),
            spec(root, "indep_a", &[]),
            spec(root, "indep_b", &["indep_a"]),
            app_spec,
        ];

        // 1) Cold build: all 5 libs emit rmeta + rlib and app_bin links.
        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(cold.compiled_rmeta, 5, "{cold:?}");
        assert_eq!(cold.compiled_rlibs, 5, "{cold:?}");
        assert_eq!(cold.linked_bins, 1, "{cold:?}");
        assert_eq!(cold.skipped_rmeta_via_early_cutoff, 0);
        assert_eq!(cold.skipped_rlib_via_early_cutoff, 0);
        let bin_path = cold.binary_outputs.get("app_bin").expect("app_bin output present");
        assert!(bin_path.is_file());
        let run1 = Command::new(bin_path).output().unwrap();
        assert!(run1.status.success(), "app_bin failed: {:?}", run1);
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "val_1:5");

        // 2) No-op re-run: 0 compiles, 0 links.
        let noop = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(noop.compiled_rmeta, 0, "{noop:?}");
        assert_eq!(noop.compiled_rlibs, 0, "{noop:?}");
        assert_eq!(noop.linked_bins, 0, "{noop:?}");
        assert_eq!(noop.skipped_rmeta_via_early_cutoff, 0);
        assert_eq!(noop.skipped_rlib_via_early_cutoff, 0);
        assert_eq!(noop.rmeta_hashes, cold.rmeta_hashes);

        // 3) Private-body edit in crate_00 (public API unchanged):
        //    ONLY crate_00:rmeta, crate_00:rlib, and app_bin run!
        //    mid_1 and mid_2 skip BOTH rmeta AND rlib via early cutoff!
        //    Executing app_bin reflects the new private body (`val_2`)!
        write(
            &root.join("crate_00/lib.rs"),
            "pub fn root_val() -> &'static str { private_impl() }\n#[inline(never)]\nfn private_impl() -> &'static str { \"val_2\" }\n",
        );
        let private = execute_full_pipelined_rust_build(&crates, &out, &noop.rmeta_hashes).unwrap();
        assert_eq!(private.compiled_rmeta, 1, "{private:?}");
        assert_eq!(private.compiled_rlibs, 1, "{private:?}");
        assert_eq!(private.linked_bins, 1, "{private:?}");
        assert_eq!(private.skipped_rmeta_via_early_cutoff, 2, "{private:?}");
        assert_eq!(private.skipped_rlib_via_early_cutoff, 2, "{private:?}");
        assert_eq!(private.rmeta_hashes["crate_00"], cold.rmeta_hashes["crate_00"]);

        let run2 = Command::new(&private.binary_outputs["app_bin"]).output().unwrap();
        assert!(run2.status.success(), "re-linked app_bin failed: {:?}", run2);
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "val_2:5");

        // 4) Public signature edit in crate_00: downstream mid_1, mid_2, and app_bin all rebuild.
        write(
            &root.join("crate_00/lib.rs"),
            "pub fn root_val() -> &'static str { private_impl() }\npub fn extra() -> u32 { 9 }\n#[inline(never)]\nfn private_impl() -> &'static str { \"val_3\" }\n",
        );
        let public = execute_full_pipelined_rust_build(&crates, &out, &private.rmeta_hashes).unwrap();
        assert_ne!(public.rmeta_hashes["crate_00"], cold.rmeta_hashes["crate_00"]);
        assert_eq!(public.compiled_rmeta, 3, "{public:?}");
        assert_eq!(public.compiled_rlibs, 3, "{public:?}");
        assert_eq!(public.linked_bins, 1, "{public:?}");
        assert_eq!(public.skipped_rmeta_via_early_cutoff, 0, "{public:?}");
        assert_eq!(public.skipped_rlib_via_early_cutoff, 0, "{public:?}");

        let run3 = Command::new(&public.binary_outputs["app_bin"]).output().unwrap();
        assert!(run3.status.success());
        assert_eq!(String::from_utf8_lossy(&run3.stdout).trim(), "val_3:5");
    }

    #[test]
    fn full_pipelined_three_layer_svh_propagation_never_hits_e0460() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let out = dir.path().join("out");

        let write = |p: &Path, body: &str| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };
        write(
            &root.join("c0/lib.rs"),
            "#[inline(never)]\nfn priv_f(x: u64) -> u64 { x.wrapping_add(1) }\npub fn c0(x: u64) -> u64 { priv_f(x) }\n",
        );
        write(
            &root.join("c1/lib.rs"),
            "pub fn c1(x: u64) -> u64 { c0::c0(x) + 1 }\n",
        );
        write(
            &root.join("c2/lib.rs"),
            "pub fn c2(x: u64) -> u64 { c1::c1(x) + 2 }\n",
        );
        write(
            &root.join("c3/lib.rs"),
            "pub fn c3(x: u64) -> u64 { c2::c2(x) + 3 }\n",
        );
        write(
            &root.join("app/main.rs"),
            "fn main() { println!(\"res={}\", c3::c3(10)); }\n",
        );

        let crates = vec![
            spec(&root, "c0", &[]),
            spec(&root, "c1", &["c0"]),
            spec(&root, "c2", &["c1"]),
            spec(&root, "c3", &["c2"]),
            PipelinedCrateSpec {
                crate_name: "app".to_string(),
                crate_type: "bin".to_string(),
                edition: "2021".to_string(),
                src_root: root.join("app/main.rs"),
                deps: vec!["c3".to_string()],
                extra_flags: Vec::new(),
            },
        ];

        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        let out1 = Command::new(&cold.binary_outputs["app"]).output().unwrap();
        assert!(out1.status.success());
        assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "res=17");

        // Span/length-shifting edit (`1` -> `101`) changes c0's .rmeta SVH;
        // c1, c2, c3 must all propagate the new SVH so app links without E0460/E0463.
        write(
            &root.join("c0/lib.rs"),
            "#[inline(never)]\nfn priv_f(x: u64) -> u64 { x.wrapping_add(101) }\npub fn c0(x: u64) -> u64 { priv_f(x) }\n",
        );
        let shifted = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(shifted.compiled_rmeta, 4, "{shifted:?}");
        assert_eq!(shifted.compiled_rlibs, 4, "{shifted:?}");
        assert_eq!(shifted.linked_bins, 1, "{shifted:?}");
        let out2 = Command::new(&shifted.binary_outputs["app"]).output().unwrap();
        assert!(out2.status.success());
        assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "res=117");

        // Subsequent same-span private edit (`101` -> `102`) hits full 3-layer early cutoff!
        write(
            &root.join("c0/lib.rs"),
            "#[inline(never)]\nfn priv_f(x: u64) -> u64 { x.wrapping_add(102) }\npub fn c0(x: u64) -> u64 { priv_f(x) }\n",
        );
        let cutoff = execute_full_pipelined_rust_build(&crates, &out, &shifted.rmeta_hashes).unwrap();
        assert_eq!(cutoff.compiled_rmeta, 1, "{cutoff:?}");
        assert_eq!(cutoff.compiled_rlibs, 1, "{cutoff:?}");
        assert_eq!(cutoff.linked_bins, 1, "{cutoff:?}");
        assert_eq!(cutoff.skipped_rmeta_via_early_cutoff, 3, "{cutoff:?}");
        assert_eq!(cutoff.skipped_rlib_via_early_cutoff, 3, "{cutoff:?}");
        let out3 = Command::new(&cutoff.binary_outputs["app"]).output().unwrap();
        assert!(out3.status.success());
        assert_eq!(String::from_utf8_lossy(&out3.stdout).trim(), "res=118");
    }

    #[test]
    fn full_pipelined_branch_switch_ping_pong_zero_recompiles() {
        // Verify BinaryHeap scheduler ordering: Rmeta (tier 2) > Rlib (tier 1) > Bin (tier 0),
        // ordered by descending critical_path_depth within each tier.
        let depths = vec![3usize, 1, 0];
        let mut heap = BinaryHeap::new();
        heap.push(ScheduledAction::new(FullActionId::Bin(2), &depths));
        heap.push(ScheduledAction::new(FullActionId::Rlib(0), &depths));
        heap.push(ScheduledAction::new(FullActionId::Rlib(1), &depths));
        heap.push(ScheduledAction::new(FullActionId::Rmeta(1), &depths));
        heap.push(ScheduledAction::new(FullActionId::Rmeta(0), &depths));
        let popped: Vec<FullActionId> = std::iter::from_fn(|| heap.pop().map(|s| s.action)).collect();
        assert_eq!(
            popped,
            vec![
                FullActionId::Rmeta(0),
                FullActionId::Rmeta(1),
                FullActionId::Rlib(0),
                FullActionId::Rlib(1),
                FullActionId::Bin(2),
            ]
        );

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        let root_a = "pub fn tag() -> &'static str { \"branch_a\" }\n";
        let root_b = "pub fn tag() -> &'static str { \"branch_b_v2\" }\npub fn extra_api() -> u32 { 42 }\n";

        write(&root.join("root_lib/lib.rs"), root_a);
        write(
            &root.join("mid_a/lib.rs"),
            "pub fn label() -> &'static str { root_lib::tag() }\n",
        );
        write(
            &root.join("mid_b/lib.rs"),
            "pub fn size() -> usize { root_lib::tag().len() }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"{}:{}\", mid_a::label(), mid_b::size()); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_a", "mid_b"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");

        let crates = vec![
            spec(root, "root_lib", &[]),
            spec(root, "mid_a", &["root_lib"]),
            spec(root, "mid_b", &["root_lib"]),
            app_spec,
        ];

        // 1) Branch A cold build.
        let branch_a = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(branch_a.compiled_rmeta, 3, "{branch_a:?}");
        assert_eq!(branch_a.compiled_rlibs, 3, "{branch_a:?}");
        assert_eq!(branch_a.linked_bins, 1, "{branch_a:?}");
        let run_a = Command::new(&branch_a.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_a.status.success(), "{run_a:?}");
        assert_eq!(String::from_utf8_lossy(&run_a.stdout).trim(), "branch_a:8");

        // 2) Switch to public-API-breaking Branch B.
        write(&root.join("root_lib/lib.rs"), root_b);
        let branch_b = execute_full_pipelined_rust_build(&crates, &out, &branch_a.rmeta_hashes).unwrap();
        assert_ne!(branch_b.rmeta_hashes["root_lib"], branch_a.rmeta_hashes["root_lib"]);
        assert_eq!(branch_b.compiled_rmeta, 3, "{branch_b:?}");
        assert_eq!(branch_b.compiled_rlibs, 3, "{branch_b:?}");
        assert_eq!(branch_b.linked_bins, 1, "{branch_b:?}");
        let run_b = Command::new(&branch_b.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_b.status.success(), "{run_b:?}");
        assert_eq!(String::from_utf8_lossy(&run_b.stdout).trim(), "branch_b_v2:11");

        // 3) Switch back to Branch A: 0 rustc compiles, 0 links via .cas/!
        write(&root.join("root_lib/lib.rs"), root_a);
        let back_to_a = execute_full_pipelined_rust_build(&crates, &out, &branch_b.rmeta_hashes).unwrap();
        assert_eq!(back_to_a.compiled_rmeta, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.compiled_rlibs, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.linked_bins, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.rmeta_hashes, branch_a.rmeta_hashes);
        let run_a2 = Command::new(&back_to_a.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_a2.status.success(), "{run_a2:?}");
        assert_eq!(String::from_utf8_lossy(&run_a2.stdout).trim(), "branch_a:8");

        // 4) Ping-pong back to Branch B: also 0 compiles, 0 links via .cas/!
        write(&root.join("root_lib/lib.rs"), root_b);
        let back_to_b = execute_full_pipelined_rust_build(&crates, &out, &back_to_a.rmeta_hashes).unwrap();
        assert_eq!(back_to_b.compiled_rmeta, 0, "{back_to_b:?}");
        assert_eq!(back_to_b.compiled_rlibs, 0, "{back_to_b:?}");
        assert_eq!(back_to_b.linked_bins, 0, "{back_to_b:?}");
        assert_eq!(back_to_b.rmeta_hashes, branch_b.rmeta_hashes);
        let run_b2 = Command::new(&back_to_b.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_b2.status.success(), "{run_b2:?}");
        assert_eq!(String::from_utf8_lossy(&run_b2.stdout).trim(), "branch_b_v2:11");
    }
}
