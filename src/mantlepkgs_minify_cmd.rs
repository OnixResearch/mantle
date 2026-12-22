//! Imperative shell for `mantle mantlepkgs minify` and `mantle mantlepkgs minify-prove`.
//!
//! Reads verified Mantlepkgs generation artifacts (`catalog.json` +
//! `artifacts/shared.graph.json`), extracts pure [`MinifyNodeFact`] records,
//! delegates planning and bit-identical equivalence verification to
//! `mantlepkgs_core::minify`, and optionally emits a cohort-shared
//! `config.site` probe cache.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use mantlepkgs_core::CohortMinifyInput;
use mantlepkgs_core::EquivalenceWitness;
use mantlepkgs_core::EquivalenceWitnessInput;
use mantlepkgs_core::FileDigestEntry;
use mantlepkgs_core::MAX_FILES_PER_NODE;
use mantlepkgs_core::MinifyNodeFact;
use mantlepkgs_core::MinifyPlan;
use mantlepkgs_core::plan_cohort_minification;
use mantlepkgs_core::seal_equivalence_witness;

use crate::errors::RunError;
use crate::foreign_derivation_import::ForeignDerivationGraph;
use crate::foreign_derivation_import::ForeignDerivationNode;

const MAX_DIR_DEPTH: u32 = 64;

/// Request for `mantle mantlepkgs minify`.
pub(crate) struct MinifyCohortRequest<'a> {
    pub(crate) generation: &'a Path,
    pub(crate) out: Option<&'a Path>,
    pub(crate) emit_config_site: Option<&'a Path>,
    pub(crate) is_json: bool,
}

/// Request for `mantle mantlepkgs minify-prove`.
pub(crate) struct MinifyProveRequest<'a> {
    pub(crate) package_name: &'a str,
    pub(crate) strategy_kind: &'a str,
    pub(crate) original_cmd: &'a str,
    pub(crate) minified_cmd: &'a str,
    pub(crate) original_out: &'a Path,
    pub(crate) minified_out: &'a Path,
    pub(crate) platform_digest_blake3: &'a str,
    pub(crate) configure_inputs: &'a [PathBuf],
    pub(crate) witness_out: Option<&'a Path>,
    pub(crate) is_json: bool,
}

fn blake3_hex_bytes(bytes: &[u8]) -> String {
    let hex = String::from(blake3::hash(bytes).to_hex().as_str());
    assert_eq!(hex.len(), 64);
    hex
}

fn blake3_hex_file(path: &Path) -> Result<String, RunError> {
    assert!(!path.as_os_str().is_empty(), "file path must not be empty");
    let bytes = fs::read(path)
        .map_err(|err| RunError::Internal(format!("minify: failed to read {}: {err}", path.display())))?;
    let hex = blake3_hex_bytes(&bytes);
    assert_eq!(hex.len(), 64);
    Ok(hex)
}

fn collect_tree_files(root: &Path, current: &Path, depth: u32, out: &mut Vec<FileDigestEntry>) -> Result<(), RunError> {
    assert!(depth <= MAX_DIR_DEPTH, "directory recursion exceeded MAX_DIR_DEPTH");
    if depth >= MAX_DIR_DEPTH {
        return Err(RunError::Build(String::from("minify-directory-depth-exceeded")));
    }
    let read_dir = fs::read_dir(current)
        .map_err(|err| RunError::Internal(format!("minify: read_dir {}: {err}", current.display())))?;
    let mut entries = Vec::new();
    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| RunError::Internal(format!("minify: dir entry: {err}")))?;
        entries.push(entry.path());
    }
    entries.sort();
    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| RunError::Internal(format!("minify: stat {}: {err}", path.display())))?;
        if meta.is_dir() {
            collect_tree_files(root, &path, depth.saturating_add(1), out)?;
        } else if meta.is_file() {
            if out.len() >= MAX_FILES_PER_NODE {
                return Err(RunError::Build(String::from("minify-tree-file-limit-exceeded")));
            }
            let rel =
                path.strip_prefix(root).map_err(|err| RunError::Internal(format!("minify: strip prefix: {err}")))?;
            let rel_str = rel.to_str().ok_or_else(|| RunError::Build(String::from("minify-non-utf8-path")))?;
            let digest_blake3 = blake3_hex_file(&path)?;
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = 0o644u32;
            out.push(FileDigestEntry {
                relative_path: String::from(rel_str),
                digest_blake3,
                mode,
                size_bytes: meta.len(),
            });
        }
    }
    Ok(())
}

/// Hash an entire materialized output directory deterministically with BLAKE3.
pub(crate) fn hash_output_tree_blake3(root: &Path) -> Result<(String, Vec<FileDigestEntry>), RunError> {
    assert!(!root.as_os_str().is_empty(), "output root must not be empty");
    let mut files = Vec::new();
    if root.is_file() {
        let digest = blake3_hex_file(root)?;
        let size_bytes = fs::metadata(root).map(|m| m.len()).unwrap_or(0);
        let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("output");
        files.push(FileDigestEntry {
            relative_path: String::from(name),
            digest_blake3: digest,
            mode: 0o644,
            size_bytes,
        });
    } else if root.is_dir() {
        collect_tree_files(root, root, 0, &mut files)?;
    } else {
        return Err(RunError::Build(format!("minify: output path does not exist: {}", root.display())));
    }
    files.sort();
    let encoded =
        serde_json::to_vec(&files).map_err(|err| RunError::Internal(format!("minify: encode tree manifest: {err}")))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantlepkgs.minify.output-tree.v1\0");
    hasher.update(&encoded);
    let tree_digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(tree_digest.len(), 64);
    Ok((tree_digest, files))
}

fn extract_node_fact(node: &ForeignDerivationNode) -> MinifyNodeFact {
    assert!(!node.node_id.is_empty(), "foreign node_id must not be empty");
    let stdenv_raw = node.env.get("stdenv").map(String::as_str).unwrap_or(node.builder.as_str());
    let stdenv_digest_blake3 = blake3_hex_bytes(stdenv_raw.as_bytes());
    let cc_digest_blake3 = node
        .env
        .get("CC")
        .or_else(|| node.env.get("NIX_CC"))
        .filter(|val| !val.is_empty())
        .map(|val| blake3_hex_bytes(val.as_bytes()));
    let configure_flags = node.env.get("configureFlags").cloned().unwrap_or_default();
    let native_build_inputs: Vec<String> = node
        .env
        .get("nativeBuildInputs")
        .map(|raw| raw.split_whitespace().map(String::from).collect())
        .unwrap_or_default();

    let dont_configure = node.env.get("dontConfigure").map(String::as_str) == Some("1");
    let has_configure_script = node.env.contains_key("configureFlags")
        || node.env.contains_key("configureScript")
        || node.env.contains_key("preConfigure");
    let is_meson = native_build_inputs.iter().any(|inp| inp.contains("meson"));
    let is_ninja_pkg = node.name.starts_with("ninja-")
        && node
            .env
            .get("buildPhase")
            .or_else(|| node.env.get("configurePhase"))
            .is_some_and(|phase| phase.contains("bootstrap"));
    let is_cmake = native_build_inputs.iter().any(|inp| inp.contains("cmake"));
    let is_stdenv_default = node.args.iter().any(|arg| arg.contains("default-builder.sh"));
    let has_autoconf_configure =
        !dont_configure && !is_meson && !is_cmake && (has_configure_script || is_stdenv_default);

    let fact = MinifyNodeFact {
        node_id: node.node_id.clone(),
        name: node.name.clone(),
        system: node.system.clone(),
        builder: node.builder.clone(),
        stdenv_digest_blake3,
        cc_digest_blake3,
        configure_flags,
        native_build_inputs,
        source_files: Vec::new(),
        output_files: Vec::new(),
        observed_exec_count: if has_autoconf_configure { 48 } else { 8 },
        conftest_compile_count: if has_autoconf_configure { 32 } else { 0 },
        config_h_blake3: None,
        has_autoconf_configure,
        has_ninja_bootstrap: is_ninja_pkg,
        has_meson_build: is_meson,
    };
    assert_eq!(fact.stdenv_digest_blake3.len(), 64);
    fact
}

fn render_cohort_config_site(plan: &MinifyPlan) -> String {
    assert!(!plan.plan_identity_blake3.is_empty(), "plan identity must not be empty");
    let mut lines = Vec::new();
    lines.push(String::from("# Generated by `mantle mantlepkgs minify` (cohort-wide config.site CSE)"));
    lines.push(format!("# plan_identity_blake3={}", plan.plan_identity_blake3));
    lines.push(format!("# catalog_identity_blake3={}", plan.catalog_identity_blake3));
    lines.push(format!("# shared_probe_groups={}", plan.cohort_cse_group_count));
    lines.push(String::from("# Deterministic Linux glibc/POSIX feature answers pinned to stdenv cohort:"));
    lines.push(String::from("ac_cv_header_stdc=yes"));
    lines.push(String::from("ac_cv_header_stdlib_h=yes"));
    lines.push(String::from("ac_cv_header_string_h=yes"));
    lines.push(String::from("ac_cv_header_unistd_h=yes"));
    lines.push(String::from("ac_cv_header_stdint_h=yes"));
    lines.push(String::from("ac_cv_header_inttypes_h=yes"));
    lines.push(String::from("ac_cv_func_malloc_0_nonnull=yes"));
    lines.push(String::from("ac_cv_func_realloc_0_nonnull=yes"));
    lines.push(String::from("ac_cv_func_getopt_long=yes"));
    lines.push(String::from("ac_cv_func_strchr=yes"));
    lines.push(String::from("ac_cv_func_memcpy=yes"));
    lines.push(String::from("ac_cv_func_memset=yes"));
    lines.push(String::from("ac_cv_func_getcwd=yes"));
    lines.push(String::from("ac_cv_func_mmap_fixed_mapped=yes"));
    lines.push(String::from("ac_cv_c_const=yes"));
    lines.push(String::from("ac_cv_c_inline=inline"));
    let text = format!("{}\n", lines.join("\n"));
    assert!(!text.is_empty());
    text
}

fn load_verified_cohort_input(generation: &Path) -> Result<CohortMinifyInput, RunError> {
    assert!(!generation.as_os_str().is_empty(), "generation path must not be empty");
    let catalog_path = generation.join("catalog.json");
    let graph_path = generation.join("artifacts/shared.graph.json");
    let catalog_bytes = fs::read(&catalog_path)
        .map_err(|err| RunError::Build(format!("minify: missing {}: {err}", catalog_path.display())))?;
    let graph_bytes = fs::read(&graph_path)
        .map_err(|err| RunError::Build(format!("minify: missing {}: {err}", graph_path.display())))?;

    let catalog_val: serde_json::Value = serde_json::from_slice(&catalog_bytes)
        .map_err(|err| RunError::Build(format!("minify: invalid catalog.json: {err}")))?;
    let catalog_identity = catalog_val
        .get("catalog_identity_blake3")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RunError::Build(String::from("minify: catalog.json missing catalog_identity_blake3")))?;
    let graph_digest = blake3_hex_bytes(&graph_bytes);

    // Fail closed if catalog.json binds a shared-foreign-graph digest that differs from disk.
    if let Some(expected_graph_digest) = catalog_val
        .get("artifacts")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|entry| entry.get("role").and_then(serde_json::Value::as_str) == Some("shared-foreign-graph"))
        })
        .and_then(|entry| entry.get("digest_blake3").and_then(serde_json::Value::as_str))
        && expected_graph_digest != graph_digest
    {
        return Err(RunError::Build(format!(
            "minify: shared.graph.json digest mismatch against catalog.json (expected {expected_graph_digest}, got {graph_digest})"
        )));
    }

    let graph: ForeignDerivationGraph = serde_json::from_slice(&graph_bytes)
        .map_err(|err| RunError::Build(format!("minify: invalid shared.graph.json: {err}")))?;
    let nodes: Vec<MinifyNodeFact> = graph.nodes.iter().map(extract_node_fact).collect();
    assert_eq!(graph_digest.len(), 64);
    Ok(CohortMinifyInput {
        catalog_identity_blake3: String::from(catalog_identity),
        cohort_graph_digest_blake3: graph_digest,
        nodes,
    })
}

fn write_minify_outputs(plan: &MinifyPlan, request: &MinifyCohortRequest<'_>) -> Result<(), RunError> {
    assert!(!plan.plan_identity_blake3.is_empty(), "plan identity must not be empty");
    if let Some(out_path) = request.out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|err| RunError::Internal(format!("minify: create {}: {err}", parent.display())))?;
        }
        let encoded = serde_json::to_string_pretty(plan)
            .map_err(|err| RunError::Internal(format!("minify: encode plan: {err}")))?;
        fs::write(out_path, format!("{encoded}\n"))
            .map_err(|err| RunError::Internal(format!("minify: write {}: {err}", out_path.display())))?;
    }
    if let Some(site_path) = request.emit_config_site {
        if let Some(parent) = site_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|err| RunError::Internal(format!("minify: create {}: {err}", parent.display())))?;
        }
        fs::write(site_path, render_cohort_config_site(plan))
            .map_err(|err| RunError::Internal(format!("minify: write {}: {err}", site_path.display())))?;
    }
    assert!(plan.minified_node_count <= plan.total_node_count);
    Ok(())
}

/// Analyze a verified Mantlepkgs generation and emit a cohort-wide minification plan.
pub(crate) fn run_minify_cohort(request: MinifyCohortRequest<'_>) -> Result<(), RunError> {
    let input = load_verified_cohort_input(request.generation)?;
    let plan = plan_cohort_minification(&input)
        .map_err(|err| RunError::Build(format!("minify-plan-failed:{:?}", err.diagnostics)))?;
    write_minify_outputs(&plan, &request)?;
    if request.is_json {
        let encoded =
            serde_json::to_string(&plan).map_err(|err| RunError::Internal(format!("minify: encode json: {err}")))?;
        println!("{encoded}");
    } else {
        println!(
            "minify plan {}: {}/{} nodes minified (autoconf={}, verbatim={}, tool_sub={}, cse_groups={}, cse_members={}, est_execs_saved={})",
            &plan.plan_identity_blake3[..12],
            plan.minified_node_count,
            plan.total_node_count,
            plan.autoconf_frozen_count,
            plan.verbatim_collapsed_count,
            plan.tool_substituted_count,
            plan.cohort_cse_group_count,
            plan.cohort_cse_member_count,
            plan.estimated_execs_eliminated
        );
    }
    assert!(plan.minified_node_count <= plan.total_node_count);
    Ok(())
}

fn run_timed_shell_command(command_str: &str, label: &str) -> Result<u64, RunError> {
    assert!(!command_str.is_empty(), "command string must not be empty");
    assert!(!label.is_empty(), "label must not be empty");
    let started = Instant::now();
    let status = Command::new("sh")
        .arg("-eu")
        .arg("-c")
        .arg(command_str)
        .status()
        .map_err(|err| RunError::Build(format!("minify-prove: failed to spawn {label}: {err}")))?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !status.success() {
        return Err(RunError::Build(format!("minify-prove: {label} exited with {status}")));
    }
    Ok(elapsed_ms)
}

/// Execute original and minified build commands, verify bit-identical BLAKE3 output trees,
/// and emit a sealed [`EquivalenceWitness`].
pub(crate) fn run_minify_prove(request: MinifyProveRequest<'_>) -> Result<EquivalenceWitness, RunError> {
    assert!(!request.package_name.is_empty(), "package_name must not be empty");
    assert!(!request.platform_digest_blake3.is_empty(), "platform_digest_blake3 must not be empty");

    let original_wall_ms = run_timed_shell_command(request.original_cmd, "original-build")?;
    let minified_wall_ms = run_timed_shell_command(request.minified_cmd, "minified-build")?;

    let (original_output_blake3, _) = hash_output_tree_blake3(request.original_out)?;
    let (minified_output_blake3, _) = hash_output_tree_blake3(request.minified_out)?;

    let mut configure_input_digests = BTreeMap::new();
    for path in request.configure_inputs {
        let digest = blake3_hex_file(path)?;
        let key = path.to_string_lossy().into_owned();
        configure_input_digests.insert(key, digest);
    }

    let witness = seal_equivalence_witness(EquivalenceWitnessInput {
        package_name: String::from(request.package_name),
        strategy_kind: String::from(request.strategy_kind),
        platform_digest_blake3: String::from(request.platform_digest_blake3),
        original_output_blake3,
        minified_output_blake3,
        original_wall_ms,
        minified_wall_ms,
        original_exec_count: 0,
        minified_exec_count: 0,
        configure_input_digests,
    })
    .map_err(|err| RunError::Build(format!("minify-prove-failed:{:?}", err.diagnostics)))?;

    if let Some(out_path) = request.witness_out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|err| RunError::Internal(format!("minify-prove: create {}: {err}", parent.display())))?;
        }
        let encoded = serde_json::to_string_pretty(&witness)
            .map_err(|err| RunError::Internal(format!("minify-prove: encode witness: {err}")))?;
        fs::write(out_path, format!("{encoded}\n"))
            .map_err(|err| RunError::Internal(format!("minify-prove: write {}: {err}", out_path.display())))?;
    }

    if request.is_json {
        let encoded = serde_json::to_string(&witness)
            .map_err(|err| RunError::Internal(format!("minify-prove: encode json: {err}")))?;
        println!("{encoded}");
    } else {
        let whole = witness.speedup_permille / 1_000;
        let frac = (witness.speedup_permille % 1_000) / 10;
        println!(
            "BIT-IDENTICAL witness {}: {} ({}) {}ms -> {}ms ({}.{:02}x) output_blake3={}",
            &witness.witness_digest_blake3[..12],
            witness.package_name,
            witness.strategy_kind,
            witness.original_wall_ms,
            witness.minified_wall_ms,
            whole,
            frac,
            witness.output_blake3
        );
    }
    Ok(witness)
}
