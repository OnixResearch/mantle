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

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::errors::RunError;

/// Domain tag for per-crate early-cutoff input keys.
pub const RMETA_INPUT_KEY_DOMAIN: &str = "mantle.rmeta-input-key.v1";
/// Domain tag for header-set digests.
pub const C_HEADER_DIGEST_DOMAIN: &str = "mantle.c-header-digest.v1";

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

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| internal(format!("write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, path).map_err(|e| internal(format!("rename {}: {e}", path.display())))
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
}
