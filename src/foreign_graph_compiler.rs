// r[impl foreign_derivation_import.exact_graph_compilation]
// r[impl foreign_derivation_import.foreign_builtin_lowering]
// r[impl foreign_derivation_import.cache_only_preserved_paths]

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use bstr::BString;
use crunch_build::EXECUTION_PROFILE_BINDING_ENV;
use crunch_build::ExecutionProfile;
use crunch_build::FETCH_BUILDER;
use crunch_build::FOREIGN_FETCH_CANDIDATES_ENV;
use crunch_build::bind_execution_profile;
use crunch_build::execution_profile_digest;
use crunch_build::foreign_profile_for_producer;
use crunch_build::validate_execution_profile;
use crunch_glue::ResolvedDerivationRequest;
use data_encoding::HEXLOWER;
use nix_compat::derivation::Derivation;
use nix_compat::derivation::Output;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::build_text_path_with_store_dir;
use serde::Deserialize;
use serde::Serialize;

use crate::foreign_derivation_import::FIXED_OUTPUT_SEED_KIND;
use crate::foreign_derivation_import::FixedOutputMetadata;
use crate::foreign_derivation_import::ForeignDerivationGraph;
use crate::foreign_derivation_import::ForeignDerivationNode;
use crate::foreign_derivation_import::ImportDiagnostic;
use crate::foreign_derivation_import::NIX_BASE32_ALPHABET;
use crate::foreign_derivation_import::NIX_STORE_BASENAME_HASH_CHARS;
use crate::foreign_derivation_import::PRESERVE_CACHE_PATHS_MODE;
use crate::foreign_derivation_import::RECOMPUTE_BLAKE3_MODE;
use crate::foreign_derivation_import::SourcePayload;
use crate::foreign_derivation_import::SourceRef;
use crate::foreign_derivation_import::validate_graph;

const FOREIGN_INPUT_ADDRESSING_MODE: &str = "input-addressed";
const FIXED_OUTPUT_FETCH_BUILTIN: &str = "fixed-output-fetch";
const FOREIGN_DOWNLOAD_BUILTIN: &str = "builtin:download";
const FOREIGN_GIT_DOWNLOAD_BUILTIN: &str = "builtin:git-download";
const MANTLE_BUILTIN_SYSTEM: &str = "builtin";
const NIX_DERIVATION_BUILTIN: &str = "nix.derivation";
const OUTPUT_ENV_SEPARATOR: &str = " ";
const FOREIGN_DIGEST_DOMAIN: &str = "foreign-compatible";
const MANTLE_TARGET_DIGEST_DOMAIN: &str = "mantle-target";
const SHA256_ALGORITHM: &str = "sha256";
const BLAKE3_ALGORITHM: &str = "blake3";
const FIXED_OUTPUT_CONTENT_ROLE: &str = "fixed-output-content";
const TARGET_ATERM_ROLE: &str = "target-derivation-aterm";
const TARGET_HDM_ROLE: &str = "target-hash-derivation-modulo";
const FETCH_MODE_FLAT: &str = "flat";
const FETCH_MODE_RECURSIVE: &str = "recursive";
const GIT_EXPORT_POLICY: &str = "checkout-no-dot-git";
const MAX_FOREIGN_FETCH_CANDIDATES: usize = 16;
const BLAKE3_DIGEST_HEX_CHARS: usize = 64;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ExactForeignPathMaps {
    pub(crate) derivations: BTreeMap<String, String>,
    pub(crate) outputs: BTreeMap<String, String>,
    pub(crate) sources: BTreeMap<String, String>,
}

// r[impl foreign_derivation_import.producer_graph_bounds]
/// Cumulative exact foreign→target store-path index for one compilation pass: the combined map
/// the store-object rewriter resolves against, plus the target paths it admits as already
/// rewritten. Grown incrementally with one node so a maximum-size graph costs `O(n log n)`
/// instead of rebuilding (and re-scanning) the whole map per node.
#[derive(Debug, Default)]
struct ExactPathIndex {
    exact: BTreeMap<String, String>,
    targets: BTreeSet<String>,
}

impl ExactPathIndex {
    fn from_path_maps(path_maps: &ExactForeignPathMaps, node_id: Option<&str>) -> Result<Self, ImportDiagnostic> {
        let exact = combined_path_map(path_maps, node_id)?;
        let index = Self::from_exact_map(exact);
        debug_assert!(index.exact.len() >= path_maps.sources.len());
        Ok(index)
    }

    fn from_exact_map(exact: BTreeMap<String, String>) -> Self {
        let targets = exact.values().cloned().collect::<BTreeSet<_>>();
        debug_assert_eq!(targets.is_empty(), exact.is_empty());
        Self { exact, targets }
    }

    /// Extend the index with one already-validated per-class mapping, rejecting a foreign path
    /// that two object classes map to different targets.
    fn extend(&mut self, foreign_path: &str, target_path: &str, node_id: Option<&str>) -> Result<(), ImportDiagnostic> {
        match self.exact.get(foreign_path) {
            Some(existing_target) if existing_target == target_path => {}
            Some(_) => {
                return Err(compiler_diagnostic(
                    "foreign-compiler-map-collision",
                    node_id,
                    "one foreign path has conflicting mappings across object classes",
                ));
            }
            None => {
                self.exact.insert(foreign_path.to_string(), target_path.to_string());
            }
        }
        self.targets.insert(target_path.to_string());
        debug_assert!(self.exact.contains_key(foreign_path));
        debug_assert!(self.targets.contains(target_path));
        Ok(())
    }
}

fn default_expected_content_blake3() -> Option<String> {
    None
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CompiledSourceRequirement {
    pub(crate) payload_id: String,
    pub(crate) foreign_path: String,
    pub(crate) target_path: String,
    pub(crate) descriptor_digest: String,
    #[serde(default = "default_expected_content_blake3", skip_serializing_if = "Option::is_none")]
    pub(crate) expected_content_blake3: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct CompiledDigestFact {
    pub(crate) domain: String,
    pub(crate) algorithm: String,
    pub(crate) role: String,
    pub(crate) value: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum CompiledForeignBuiltin {
    NativeDerivation,
    FixedOutput,
    Download {
        candidates: Vec<String>,
        mode: String,
        executable: bool,
        content_digest: CompiledDigestFact,
    },
    GitDownload {
        candidates: Vec<String>,
        revision: String,
        export_policy: String,
        content_digest: CompiledDigestFact,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledForeignUnit {
    pub(crate) node_id: String,
    pub(crate) foreign_derivation: String,
    pub(crate) target_derivation: String,
    pub(crate) hdm: [u8; 32],
    #[cfg(test)]
    pub(crate) aterm_digest: String,
    pub(crate) derivation: Derivation,
    pub(crate) execution_profile_id: String,
    pub(crate) execution_profile_digest_blake3: String,
    pub(crate) builtin: CompiledForeignBuiltin,
    pub(crate) digest_facts: Vec<CompiledDigestFact>,
    pub(crate) declared_references: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledForeignGraph {
    pub(crate) target_store_prefix: String,
    pub(crate) dependency_order: Vec<String>,
    pub(crate) roots: BTreeMap<String, String>,
    pub(crate) path_maps: ExactForeignPathMaps,
    pub(crate) source_requirements: Vec<CompiledSourceRequirement>,
    pub(crate) units: Vec<CompiledForeignUnit>,
}

#[derive(Clone, Debug)]
struct CompiledIdentity {
    target_derivation: String,
    outputs: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
struct BuiltinLowering {
    builder: String,
    system: String,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
    fact: CompiledForeignBuiltin,
}

pub(crate) fn compile_foreign_graph(
    graph: &ForeignDerivationGraph,
    target_store_prefix: &str,
) -> Result<CompiledForeignGraph, ImportDiagnostic> {
    let execution_profile = foreign_profile_for_producer(&graph.producer.kind);
    compile_foreign_graph_with_profile(graph, target_store_prefix, &execution_profile)
}

pub(crate) fn compile_foreign_graph_with_profile(
    graph: &ForeignDerivationGraph,
    target_store_prefix: &str,
    execution_profile: &ExecutionProfile,
) -> Result<CompiledForeignGraph, ImportDiagnostic> {
    compile_foreign_graph_with_profile_and_output_mode(
        graph,
        target_store_prefix,
        execution_profile,
        RECOMPUTE_BLAKE3_MODE,
    )
}

struct ForeignGraphCompileState {
    path_maps: ExactForeignPathMaps,
    exact_index: ExactPathIndex,
    identities: BTreeMap<String, CompiledIdentity>,
    known_hdms: BTreeMap<String, [u8; 32]>,
    units: Vec<CompiledForeignUnit>,
}

fn validate_foreign_compile_inputs(
    graph: &ForeignDerivationGraph,
    target_store_prefix: &str,
    execution_profile: &ExecutionProfile,
    output_path_mode: &str,
) -> Result<bool, ImportDiagnostic> {
    validate_graph(graph)?;
    validate_execution_profile(execution_profile).map_err(|error| {
        compiler_diagnostic(
            "foreign-compiler-execution-profile-invalid",
            None,
            &format!("execution profile validation failed: {error}"),
        )
    })?;
    validate_target_store_prefix(target_store_prefix)?;
    let is_preserve_cache_paths = output_path_mode == PRESERVE_CACHE_PATHS_MODE;
    if output_path_mode != RECOMPUTE_BLAKE3_MODE && !is_preserve_cache_paths {
        return Err(compiler_diagnostic(
            "foreign-compiler-output-mode-unsupported",
            None,
            "foreign compiler output path mode is unsupported",
        ));
    }
    if is_preserve_cache_paths
        && (graph.source_store_prefixes.len() != 1 || graph.source_store_prefixes[0] != target_store_prefix)
    {
        return Err(compiler_diagnostic(
            "foreign-compiler-preserved-prefix-mismatch",
            None,
            "preserved cache paths require one source prefix equal to the target prefix",
        ));
    }
    Ok(is_preserve_cache_paths)
}

fn record_compiled_unit(
    state: &mut ForeignGraphCompileState,
    node: &ForeignDerivationNode,
    mut unit: CompiledForeignUnit,
    target_store_prefix: &str,
    max_units: usize,
) -> Result<(), ImportDiagnostic> {
    let output_paths = exact_output_paths(&unit.derivation, target_store_prefix, &node.node_id)?;
    insert_exact_path(
        &mut state.path_maps.derivations,
        &node.original_derivation,
        &unit.target_derivation,
        "derivation",
        Some(&node.node_id),
    )?;
    state.exact_index.extend(&node.original_derivation, &unit.target_derivation, Some(&node.node_id))?;
    for (output_name, foreign_output) in &node.outputs {
        let target_output = output_paths.get(output_name).ok_or_else(|| {
            compiler_diagnostic(
                "foreign-compiler-output-name-drift",
                Some(&node.node_id),
                "resolved derivation omitted a declared output",
            )
        })?;
        insert_exact_path(
            &mut state.path_maps.outputs,
            &foreign_output.path,
            target_output,
            "output",
            Some(&node.node_id),
        )?;
        state.exact_index.extend(&foreign_output.path, target_output, Some(&node.node_id))?;
    }
    if state.known_hdms.len() >= max_units || state.identities.len() >= max_units {
        return Err(compiler_diagnostic(
            "foreign-compiler-node-limit-exceeded",
            Some(&node.node_id),
            "compiled unit table exceeded dependency order bound",
        ));
    }
    state.known_hdms.insert(unit.target_derivation.clone(), unit.hdm);
    state.identities.insert(node.node_id.clone(), CompiledIdentity {
        target_derivation: unit.target_derivation.clone(),
        outputs: output_paths,
    });
    unit.declared_references = node.declared_references.clone();
    state.units.push(unit);
    Ok(())
}

pub(crate) fn compile_foreign_graph_with_profile_and_output_mode(
    graph: &ForeignDerivationGraph,
    target_store_prefix: &str,
    execution_profile: &ExecutionProfile,
    output_path_mode: &str,
) -> Result<CompiledForeignGraph, ImportDiagnostic> {
    let is_preserve_cache_paths =
        validate_foreign_compile_inputs(graph, target_store_prefix, execution_profile, output_path_mode)?;
    let dependency_order = foreign_dependency_order(graph)?;
    let nodes = graph.nodes.iter().map(|node| (node.node_id.as_str(), node)).collect::<BTreeMap<_, _>>();
    let payloads = graph
        .source_payloads
        .iter()
        .map(|payload| (payload.payload_id.as_str(), payload))
        .collect::<BTreeMap<_, _>>();
    let (path_maps, mut source_requirements) =
        compile_source_requirements(graph, target_store_prefix, is_preserve_cache_paths)?;
    let exact_index = ExactPathIndex::from_path_maps(&path_maps, None)?;
    let mut state = ForeignGraphCompileState {
        path_maps,
        exact_index,
        identities: BTreeMap::new(),
        known_hdms: BTreeMap::new(),
        units: Vec::with_capacity(dependency_order.len()),
    };

    for node_id in &dependency_order {
        let node = nodes.get(node_id.as_str()).copied().ok_or_else(|| {
            compiler_diagnostic(
                "foreign-compiler-missing-node",
                Some(node_id),
                "dependency order references an absent node",
            )
        })?;
        let unit = compile_node(CompileNodeContext {
            node,
            graph,
            target_store_prefix,
            execution_profile,
            payloads: &payloads,
            identities: &state.identities,
            known_hdms: &state.known_hdms,
            path_maps: &state.path_maps,
            exact_index: &state.exact_index,
            preserve_cache_paths: is_preserve_cache_paths,
        })?;
        record_compiled_unit(&mut state, node, unit, target_store_prefix, dependency_order.len())?;
    }
    compile_fixed_output_seed_requirements(graph, &mut state.path_maps, &mut source_requirements)?;
    let exact_index = ExactPathIndex::from_path_maps(&state.path_maps, None)?;
    validate_compiled_coverage(&dependency_order, &state.units)?;

    for unit in &mut state.units {
        unit.declared_references = rewrite_values(
            &unit.declared_references,
            &exact_index,
            &graph.source_store_prefixes,
            target_store_prefix,
            Some(&unit.node_id),
        )?;
        validate_compiled_unit_references(unit, &graph.source_store_prefixes, &exact_index)?;
    }
    let roots = collect_compiled_roots(graph, &state.identities)?;
    debug_assert_eq!(dependency_order.len(), state.units.len());
    debug_assert_eq!(state.identities.len(), state.units.len());
    debug_assert!(state.known_hdms.len() >= state.units.len());
    Ok(CompiledForeignGraph {
        target_store_prefix: target_store_prefix.to_string(),
        dependency_order,
        roots,
        path_maps: state.path_maps,
        source_requirements,
        units: state.units,
    })
}

fn collect_compiled_roots(
    graph: &ForeignDerivationGraph,
    identities: &BTreeMap<String, CompiledIdentity>,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    graph
        .root_derivation_ids
        .iter()
        .map(|root| {
            identities
                .get(root)
                .map(|identity| (root.clone(), identity.target_derivation.clone()))
                .ok_or_else(|| {
                    compiler_diagnostic(
                        "foreign-compiler-partial-plan",
                        Some(root),
                        "compiled graph omitted a selected root",
                    )
                })
        })
        .collect()
}

pub(crate) fn foreign_dependency_order(graph: &ForeignDerivationGraph) -> Result<Vec<String>, ImportDiagnostic> {
    validate_graph_edges(graph)?;
    let nodes = graph.nodes.iter().map(|node| (node.node_id.as_str(), node)).collect::<BTreeMap<_, _>>();
    let reachable = reachable_nodes(graph, &nodes)?;
    let mut dependency_counts = reachable.iter().map(|node_id| (node_id.clone(), 0usize)).collect::<BTreeMap<_, _>>();
    let mut dependents = BTreeMap::<String, BTreeSet<String>>::new();

    for node_id in &reachable {
        let node = nodes.get(node_id.as_str()).copied().ok_or_else(|| {
            compiler_diagnostic("foreign-compiler-missing-node", Some(node_id), "reachable node is absent")
        })?;
        let dependency_nodes = node.input_derivations.iter().map(|edge| edge.node_id.clone()).collect::<BTreeSet<_>>();
        dependency_counts.insert(node_id.clone(), dependency_nodes.len());
        for dependency in dependency_nodes {
            dependents.entry(dependency).or_default().insert(node_id.clone());
        }
    }

    let mut ready = dependency_counts
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(node_id, _)| node_id.clone())
        .collect::<BTreeSet<_>>();
    let mut order = Vec::with_capacity(reachable.len());
    while let Some(node_id) = ready.iter().next().cloned() {
        let is_removed = ready.remove(&node_id);
        assert!(is_removed, "ready node must be removable");
        order.push(node_id.clone());
        if let Some(node_dependents) = dependents.get(&node_id) {
            for dependent in node_dependents {
                let count = dependency_counts.get_mut(dependent).ok_or_else(|| {
                    compiler_diagnostic(
                        "foreign-compiler-order-state-invalid",
                        Some(dependent),
                        "dependent node has no dependency count",
                    )
                })?;
                if *count == 0 {
                    return Err(compiler_diagnostic(
                        "foreign-compiler-order-state-invalid",
                        Some(dependent),
                        "dependent node count underflowed",
                    ));
                }
                *count -= 1;
                if *count == 0 {
                    ready.insert(dependent.clone());
                }
            }
        }
    }
    if order.len() != reachable.len() {
        return Err(compiler_diagnostic(
            "foreign-compiler-cycle",
            None,
            "reachable foreign derivation graph contains a cycle",
        ));
    }
    validate_order_coverage(&reachable, &order)?;
    debug_assert_eq!(order.len(), reachable.len());
    Ok(order)
}

fn validate_graph_edges(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    let nodes = graph.nodes.iter().map(|node| (node.node_id.as_str(), node)).collect::<BTreeMap<_, _>>();
    for node in &graph.nodes {
        let mut edges = BTreeSet::new();
        for edge in &node.input_derivations {
            if !edges.insert((edge.node_id.as_str(), edge.output_name.as_str())) {
                return Err(compiler_diagnostic(
                    "foreign-compiler-duplicate-edge",
                    Some(&node.node_id),
                    "node repeats the same dependency output edge",
                ));
            }
            let dependency = nodes.get(edge.node_id.as_str()).copied().ok_or_else(|| {
                compiler_diagnostic(
                    "foreign-compiler-missing-node",
                    Some(&node.node_id),
                    "dependency edge references an absent node",
                )
            })?;
            if !dependency.outputs.contains_key(&edge.output_name) {
                return Err(compiler_diagnostic(
                    "foreign-compiler-unknown-output",
                    Some(&node.node_id),
                    "dependency edge selects an undeclared output",
                ));
            }
        }
    }
    Ok(())
}

fn reachable_nodes(
    graph: &ForeignDerivationGraph,
    nodes: &BTreeMap<&str, &ForeignDerivationNode>,
) -> Result<BTreeSet<String>, ImportDiagnostic> {
    let mut roots = BTreeSet::new();
    for root in &graph.root_derivation_ids {
        if !roots.insert(root.clone()) {
            return Err(compiler_diagnostic(
                "foreign-compiler-duplicate-root",
                Some(root),
                "root derivation is repeated",
            ));
        }
    }
    let mut pending = roots.iter().cloned().collect::<Vec<_>>();
    let mut reachable = BTreeSet::new();
    while let Some(node_id) = pending.pop() {
        if !reachable.insert(node_id.clone()) {
            continue;
        }
        let node = nodes.get(node_id.as_str()).copied().ok_or_else(|| {
            compiler_diagnostic("foreign-compiler-missing-node", Some(&node_id), "reachable derivation is absent")
        })?;
        for edge in &node.input_derivations {
            pending.push(edge.node_id.clone());
        }
    }
    debug_assert!(!reachable.is_empty());
    Ok(reachable)
}

fn validate_order_coverage(reachable: &BTreeSet<String>, order: &[String]) -> Result<(), ImportDiagnostic> {
    let ordered = order.iter().cloned().collect::<BTreeSet<_>>();
    if ordered.len() != order.len() || ordered != *reachable {
        return Err(compiler_diagnostic(
            "foreign-compiler-partial-plan",
            None,
            "dependency order does not cover each reachable node exactly once",
        ));
    }
    Ok(())
}

fn compile_source_requirements(
    graph: &ForeignDerivationGraph,
    target_store_prefix: &str,
    preserve_cache_paths: bool,
) -> Result<(ExactForeignPathMaps, Vec<CompiledSourceRequirement>), ImportDiagnostic> {
    let mut path_maps = ExactForeignPathMaps::default();
    let mut requirements = Vec::with_capacity(graph.source_payloads.len());
    let mut payloads = graph.source_payloads.iter().collect::<Vec<_>>();
    payloads.sort_by(|left, right| left.payload_id.cmp(&right.payload_id));
    for payload in payloads {
        if payload.kind == FIXED_OUTPUT_SEED_KIND {
            continue;
        }
        let foreign_path = parse_foreign_store_object(&payload.content_ref, &graph.source_store_prefixes, None)?;
        let descriptor = serde_json::to_vec(payload).map_err(|error| {
            compiler_diagnostic(
                "foreign-compiler-source-serialization-failed",
                None,
                &format!("source payload serialization failed: {error}"),
            )
        })?;
        let target: StorePath<String> = if preserve_cache_paths {
            parse_target_store_object(&payload.content_ref, target_store_prefix, None)?
        } else {
            build_text_path_with_store_dir(
                foreign_path.name().as_str(),
                &descriptor,
                Vec::<String>::new(),
                target_store_prefix,
            )
            .map_err(|error| {
                compiler_diagnostic(
                    "foreign-compiler-source-path-failed",
                    None,
                    &format!("target source path computation failed: {error}"),
                )
            })?
        };
        let target_path = target.to_absolute_path_with_prefix(target_store_prefix);
        insert_exact_path(&mut path_maps.sources, &payload.content_ref, &target_path, "source", None)?;
        requirements.push(CompiledSourceRequirement {
            payload_id: payload.payload_id.clone(),
            foreign_path: payload.content_ref.clone(),
            target_path,
            descriptor_digest: blake3::hash(&descriptor).to_hex().to_string(),
            expected_content_blake3: payload.expected_content_blake3.clone(),
        });
    }
    validate_cross_map_collisions(&path_maps, None)?;
    debug_assert!(requirements.len() <= graph.source_payloads.len());
    Ok((path_maps, requirements))
}

fn compile_fixed_output_seed_requirements(
    graph: &ForeignDerivationGraph,
    path_maps: &mut ExactForeignPathMaps,
    requirements: &mut Vec<CompiledSourceRequirement>,
) -> Result<(), ImportDiagnostic> {
    let declared_output_paths = graph
        .nodes
        .iter()
        .flat_map(|node| node.outputs.values().map(|output| output.path.as_str()))
        .collect::<BTreeSet<_>>();
    let mut seeds = graph
        .source_payloads
        .iter()
        .filter(|payload| payload.kind == FIXED_OUTPUT_SEED_KIND)
        .collect::<Vec<_>>();
    seeds.sort_by(|left, right| left.payload_id.cmp(&right.payload_id));
    requirements.reserve(seeds.len());
    for payload in seeds {
        let expected_content_blake3 = payload.expected_content_blake3.as_ref().ok_or_else(|| {
            compiler_diagnostic(
                "foreign-compiler-fixed-output-seed-unbound",
                None,
                "fixed-output seed has no producer content binding",
            )
        })?;
        if expected_content_blake3.len() != BLAKE3_DIGEST_HEX_CHARS
            || !expected_content_blake3.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(compiler_diagnostic(
                "foreign-compiler-fixed-output-seed-binding-invalid",
                None,
                "fixed-output seed producer content binding is not lowercase BLAKE3 hex",
            ));
        }
        if !declared_output_paths.contains(payload.content_ref.as_str()) {
            return Err(compiler_diagnostic(
                "foreign-compiler-fixed-output-seed-unmapped",
                None,
                "fixed-output seed does not name one declared foreign output",
            ));
        }
        let Some(target_path) = path_maps.outputs.get(&payload.content_ref).cloned() else {
            continue;
        };
        let descriptor = serde_json::to_vec(payload).map_err(|error| {
            compiler_diagnostic(
                "foreign-compiler-source-serialization-failed",
                None,
                &format!("fixed-output seed serialization failed: {error}"),
            )
        })?;
        insert_exact_path(&mut path_maps.sources, &payload.content_ref, &target_path, "fixed-output seed", None)?;
        requirements.push(CompiledSourceRequirement {
            payload_id: payload.payload_id.clone(),
            foreign_path: payload.content_ref.clone(),
            target_path,
            descriptor_digest: blake3::hash(&descriptor).to_hex().to_string(),
            expected_content_blake3: Some(expected_content_blake3.clone()),
        });
    }
    debug_assert!(requirements.len() <= graph.source_payloads.len());
    debug_assert!(requirements.iter().all(|requirement| !requirement.target_path.is_empty()));
    Ok(())
}

struct CompileNodeContext<'a> {
    node: &'a ForeignDerivationNode,
    graph: &'a ForeignDerivationGraph,
    target_store_prefix: &'a str,
    execution_profile: &'a ExecutionProfile,
    payloads: &'a BTreeMap<&'a str, &'a SourcePayload>,
    identities: &'a BTreeMap<String, CompiledIdentity>,
    known_hdms: &'a BTreeMap<String, [u8; 32]>,
    path_maps: &'a ExactForeignPathMaps,
    exact_index: &'a ExactPathIndex,
    preserve_cache_paths: bool,
}

fn compile_node(ctx: CompileNodeContext<'_>) -> Result<CompiledForeignUnit, ImportDiagnostic> {
    validate_node_compile_surface(ctx.node)?;
    let builtin = lower_foreign_builtin(ctx.node, ctx.payloads)?;
    let builder = rewrite_store_objects(
        &builtin.builder,
        ctx.exact_index,
        &ctx.graph.source_store_prefixes,
        ctx.target_store_prefix,
        Some(&ctx.node.node_id),
    )?;
    let arguments = rewrite_values(
        &builtin.arguments,
        ctx.exact_index,
        &ctx.graph.source_store_prefixes,
        ctx.target_store_prefix,
        Some(&ctx.node.node_id),
    )?;
    let system = rewrite_store_objects(
        &builtin.system,
        ctx.exact_index,
        &ctx.graph.source_store_prefixes,
        ctx.target_store_prefix,
        Some(&ctx.node.node_id),
    )?;
    let outputs = compile_outputs(ctx.node)?;
    let input_derivations = compile_input_derivations(ctx.node, ctx.identities, ctx.target_store_prefix)?;
    let input_sources = compile_input_sources(ctx.node, ctx.payloads, ctx.path_maps, ctx.target_store_prefix)?;
    let environment = compile_environment(&ctx, &builder, &system, &builtin.environment)?;
    let mut derivation = Derivation {
        arguments,
        builder,
        environment,
        input_derivations,
        input_sources,
        outputs,
        system,
    };
    let execution_profile_digest_blake3 =
        bind_node_execution_profile(&mut derivation, ctx.node, ctx.execution_profile)?;
    register_compiled_node(&ctx, derivation, execution_profile_digest_blake3, builtin.fact)
}

fn bind_node_execution_profile(
    derivation: &mut Derivation,
    node: &ForeignDerivationNode,
    execution_profile: &ExecutionProfile,
) -> Result<String, ImportDiagnostic> {
    let execution_profile_digest_blake3 = bind_execution_profile(derivation, execution_profile).map_err(|error| {
        compiler_diagnostic(
            "foreign-compiler-execution-profile-binding-invalid",
            Some(&node.node_id),
            &format!("execution profile binding failed: {error}"),
        )
    })?;
    let expected_profile_digest = execution_profile_digest(execution_profile).map_err(|error| {
        compiler_diagnostic(
            "foreign-compiler-execution-profile-invalid",
            Some(&node.node_id),
            &format!("execution profile identity failed: {error}"),
        )
    })?;
    assert_eq!(execution_profile_digest_blake3, expected_profile_digest);
    debug_assert_eq!(
        derivation
            .environment
            .get(EXECUTION_PROFILE_BINDING_ENV)
            .map(|value| String::from_utf8_lossy(value).into_owned()),
        Some(execution_profile_digest_blake3.clone())
    );
    Ok(execution_profile_digest_blake3)
}

fn register_compiled_node(
    ctx: &CompileNodeContext<'_>,
    derivation: Derivation,
    execution_profile_digest_blake3: String,
    builtin_fact: CompiledForeignBuiltin,
) -> Result<CompiledForeignUnit, ImportDiagnostic> {
    let registration = crunch_glue::resolve_derivation_registration(ResolvedDerivationRequest {
        name: &ctx.node.name,
        derivation,
        input_hdms: ctx.known_hdms,
        store_dir: ctx.target_store_prefix,
        addressing_mode: FOREIGN_INPUT_ADDRESSING_MODE,
        dynamic_plan_outputs: Vec::new(),
        provenance_claims: None,
    })
    .map_err(|error| {
        compiler_diagnostic(
            "foreign-compiler-registration-failed",
            Some(&ctx.node.node_id),
            &format!("resolved registration failed: {error}"),
        )
    })?;
    let mut resolved_derivation = registration.derivation;
    if ctx.preserve_cache_paths {
        bind_preserved_output_paths(&mut resolved_derivation, ctx.node, ctx.target_store_prefix)?;
    }
    let resolved_hdm = registration.hdm;
    let target_drv_path = resolved_derivation
        .calculate_derivation_path_with_store_dir(&ctx.node.name, ctx.target_store_prefix)
        .map_err(|error| {
            compiler_diagnostic(
                "foreign-compiler-registration-failed",
                Some(&ctx.node.node_id),
                &format!("resolved derivation path failed: {error}"),
            )
        })?;
    let target_derivation = target_drv_path.to_absolute_path_with_prefix(ctx.target_store_prefix);
    let aterm_hash = blake3::hash(&resolved_derivation.to_aterm_bytes_with_store_dir(ctx.target_store_prefix));
    let aterm_digest = HEXLOWER.encode(aterm_hash.as_bytes());
    let digest_facts = compiled_digest_facts(ctx.node.fixed_output.as_ref(), &resolved_hdm, &aterm_digest)?;
    debug_assert!(resolved_derivation.outputs.values().all(|output| output.path.is_some()));
    Ok(CompiledForeignUnit {
        node_id: ctx.node.node_id.clone(),
        foreign_derivation: ctx.node.original_derivation.clone(),
        target_derivation,
        hdm: resolved_hdm,
        #[cfg(test)]
        aterm_digest,
        derivation: resolved_derivation,
        execution_profile_id: ctx.execution_profile.profile_id.clone(),
        execution_profile_digest_blake3,
        builtin: builtin_fact,
        digest_facts,
        declared_references: Vec::new(),
    })
}

fn validate_node_compile_surface(node: &ForeignDerivationNode) -> Result<(), ImportDiagnostic> {
    if node.unsupported_features.iter().any(|feature| feature.mandatory) {
        return Err(compiler_diagnostic(
            "foreign-compiler-unsupported-feature",
            Some(&node.node_id),
            "node declares a mandatory unsupported feature",
        ));
    }
    match (node.builtin.as_str(), node.fixed_output.is_some()) {
        (NIX_DERIVATION_BUILTIN, _)
        | (FIXED_OUTPUT_FETCH_BUILTIN, true)
        | (FOREIGN_DOWNLOAD_BUILTIN, true)
        | (FOREIGN_GIT_DOWNLOAD_BUILTIN, true) => Ok(()),
        (FIXED_OUTPUT_FETCH_BUILTIN | FOREIGN_DOWNLOAD_BUILTIN | FOREIGN_GIT_DOWNLOAD_BUILTIN, _) => {
            Err(compiler_diagnostic(
                "foreign-compiler-builtin-shape-mismatch",
                Some(&node.node_id),
                "foreign builtin does not match fixed-output metadata",
            ))
        }
        _ => Err(compiler_diagnostic(
            "foreign-compiler-unsupported-builtin",
            Some(&node.node_id),
            "foreign builtin has no native compiler mapping",
        )),
    }
}

fn lower_foreign_builtin(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
) -> Result<BuiltinLowering, ImportDiagnostic> {
    match node.builtin.as_str() {
        NIX_DERIVATION_BUILTIN => Ok(native_builtin_lowering(node, CompiledForeignBuiltin::NativeDerivation)),
        FIXED_OUTPUT_FETCH_BUILTIN => lower_fixed_output_fetch_builtin(node, payloads),
        FOREIGN_DOWNLOAD_BUILTIN => lower_download_builtin(node, payloads),
        FOREIGN_GIT_DOWNLOAD_BUILTIN => lower_git_download_builtin(node, payloads),
        _ => Err(compiler_diagnostic(
            "foreign-compiler-unsupported-builtin",
            Some(&node.node_id),
            "foreign builtin has no native compiler mapping",
        )),
    }
}

fn native_builtin_lowering(node: &ForeignDerivationNode, fact: CompiledForeignBuiltin) -> BuiltinLowering {
    BuiltinLowering {
        builder: node.builder.clone(),
        system: node.system.clone(),
        arguments: node.args.clone(),
        environment: BTreeMap::new(),
        fact,
    }
}

fn lower_fixed_output_fetch_builtin(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
) -> Result<BuiltinLowering, ImportDiagnostic> {
    let has_fetch_address =
        !node.fetch_candidates.is_empty() || node.env.get("url").is_some_and(|value| !value.trim().is_empty());
    if !has_fetch_address {
        return Ok(BuiltinLowering {
            builder: FETCH_BUILDER.to_string(),
            system: MANTLE_BUILTIN_SYSTEM.to_string(),
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            fact: CompiledForeignBuiltin::FixedOutput,
        });
    }
    let fixed_output = required_sha256_fixed_output(node)?;
    let mode = if fixed_output.recursive {
        FETCH_MODE_RECURSIVE.to_string()
    } else {
        FETCH_MODE_FLAT.to_string()
    };
    lower_download_facts(node, payloads, fixed_output, mode, false)
}

fn lower_download_builtin(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
) -> Result<BuiltinLowering, ImportDiagnostic> {
    let fixed_output = required_sha256_fixed_output(node)?;
    let mode = required_fetch_mode(node, fixed_output)?;
    let is_executable = required_boolean_environment(node, "executable")?;
    lower_download_facts(node, payloads, fixed_output, mode, is_executable)
}

fn lower_download_facts(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
    fixed_output: &FixedOutputMetadata,
    mode: String,
    executable: bool,
) -> Result<BuiltinLowering, ImportDiagnostic> {
    if executable && !fixed_output.recursive {
        return Err(compiler_diagnostic(
            "foreign-compiler-executable-mode-mismatch",
            Some(&node.node_id),
            "executable downloads require recursive fixed-output mode",
        ));
    }
    let candidates = ordered_fetch_candidates(node, payloads)?;
    let content_digest = fixed_output_digest_fact(fixed_output);
    let mut environment = BTreeMap::from([
        ("url".to_string(), candidates[0].clone()),
        ("mode".to_string(), mode.clone()),
        (FOREIGN_FETCH_CANDIDATES_ENV.to_string(), serialize_candidates(&candidates, &node.node_id)?),
    ]);
    if fixed_output.recursive && !executable {
        environment.insert("unpack".to_string(), "1".to_string());
    }
    if executable {
        environment.insert("executable".to_string(), "1".to_string());
    }
    Ok(BuiltinLowering {
        builder: FETCH_BUILDER.to_string(),
        system: MANTLE_BUILTIN_SYSTEM.to_string(),
        arguments: Vec::new(),
        environment,
        fact: CompiledForeignBuiltin::Download {
            candidates,
            mode,
            executable,
            content_digest,
        },
    })
}

fn lower_git_download_builtin(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
) -> Result<BuiltinLowering, ImportDiagnostic> {
    let fixed_output = required_sha256_fixed_output(node)?;
    let mode = required_fetch_mode(node, fixed_output)?;
    if mode != FETCH_MODE_RECURSIVE {
        return Err(compiler_diagnostic(
            "foreign-compiler-git-mode-mismatch",
            Some(&node.node_id),
            "Git downloads require recursive fixed-output mode",
        ));
    }
    let revision = required_environment(node, "rev")?;
    let export_policy = required_environment(node, "exportPolicy")?;
    if export_policy != GIT_EXPORT_POLICY {
        return Err(compiler_diagnostic(
            "foreign-compiler-git-export-policy-unsupported",
            Some(&node.node_id),
            "Git download export policy is unsupported",
        ));
    }
    let candidates = ordered_fetch_candidates(node, payloads)?;
    let content_digest = fixed_output_digest_fact(fixed_output);
    let environment = BTreeMap::from([
        ("type".to_string(), "git".to_string()),
        ("url".to_string(), candidates[0].clone()),
        ("rev".to_string(), revision.clone()),
        ("exportPolicy".to_string(), export_policy.clone()),
        (FOREIGN_FETCH_CANDIDATES_ENV.to_string(), serialize_candidates(&candidates, &node.node_id)?),
    ]);
    Ok(BuiltinLowering {
        builder: FETCH_BUILDER.to_string(),
        system: MANTLE_BUILTIN_SYSTEM.to_string(),
        arguments: Vec::new(),
        environment,
        fact: CompiledForeignBuiltin::GitDownload {
            candidates,
            revision,
            export_policy,
            content_digest,
        },
    })
}

fn required_sha256_fixed_output(node: &ForeignDerivationNode) -> Result<&FixedOutputMetadata, ImportDiagnostic> {
    let fixed_output = node.fixed_output.as_ref().ok_or_else(|| {
        compiler_diagnostic(
            "foreign-compiler-builtin-shape-mismatch",
            Some(&node.node_id),
            "foreign download builtin requires fixed-output metadata",
        )
    })?;
    if fixed_output.algorithm != SHA256_ALGORITHM {
        return Err(compiler_diagnostic(
            "foreign-compiler-digest-domain-mismatch",
            Some(&node.node_id),
            "foreign download content identity must use declared SHA-256",
        ));
    }
    Ok(fixed_output)
}

fn required_fetch_mode(
    node: &ForeignDerivationNode,
    fixed_output: &FixedOutputMetadata,
) -> Result<String, ImportDiagnostic> {
    let declared = required_environment(node, "mode")?;
    let expected = if fixed_output.recursive {
        FETCH_MODE_RECURSIVE
    } else {
        FETCH_MODE_FLAT
    };
    if declared != expected {
        return Err(compiler_diagnostic(
            "foreign-compiler-fetch-mode-mismatch",
            Some(&node.node_id),
            "foreign fetch mode differs from fixed-output metadata",
        ));
    }
    Ok(declared)
}

fn required_boolean_environment(node: &ForeignDerivationNode, field: &str) -> Result<bool, ImportDiagnostic> {
    match required_environment(node, field)?.as_str() {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(compiler_diagnostic(
            "foreign-compiler-boolean-field-invalid",
            Some(&node.node_id),
            &format!("foreign builtin field {field} must be 0 or 1"),
        )),
    }
}

fn required_environment(node: &ForeignDerivationNode, field: &str) -> Result<String, ImportDiagnostic> {
    node.env.get(field).filter(|value| !value.trim().is_empty()).cloned().ok_or_else(|| {
        compiler_diagnostic(
            "foreign-compiler-builtin-field-missing",
            Some(&node.node_id),
            &format!("foreign builtin field {field} is required"),
        )
    })
}

fn ordered_fetch_candidates(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
) -> Result<Vec<String>, ImportDiagnostic> {
    let mut candidates = node.fetch_candidates.clone();
    if candidates.is_empty() {
        if let Some(primary) = node.env.get("url").filter(|value| !value.trim().is_empty()) {
            candidates.push(primary.clone());
        }
        for source_ref in &node.source_refs {
            let payload = payloads.get(source_ref.payload_id.as_str()).copied().ok_or_else(|| {
                compiler_diagnostic(
                    "foreign-compiler-missing-source",
                    Some(&node.node_id),
                    "fetch candidate source payload is absent",
                )
            })?;
            candidates.extend(payload.mirrors.iter().cloned());
        }
    }
    if candidates.is_empty() || candidates.len() > MAX_FOREIGN_FETCH_CANDIDATES {
        return Err(compiler_diagnostic(
            "foreign-compiler-fetch-candidate-count-invalid",
            Some(&node.node_id),
            "foreign fetch candidate count is outside supported limits",
        ));
    }
    let mut seen = BTreeSet::new();
    for candidate in &candidates {
        if candidate.trim().is_empty() || url::Url::parse(candidate).is_err() {
            return Err(compiler_diagnostic(
                "foreign-compiler-fetch-candidate-invalid",
                Some(&node.node_id),
                "foreign fetch candidate is not a valid URL",
            ));
        }
        if !seen.insert(candidate) {
            return Err(compiler_diagnostic(
                "foreign-compiler-fetch-candidate-duplicate",
                Some(&node.node_id),
                "foreign fetch candidates contain a duplicate URL",
            ));
        }
    }
    debug_assert!(!candidates.is_empty());
    debug_assert!(candidates.len() <= MAX_FOREIGN_FETCH_CANDIDATES);
    Ok(candidates)
}

fn serialize_candidates(candidates: &[String], node_id: &str) -> Result<String, ImportDiagnostic> {
    serde_json::to_string(candidates).map_err(|error| {
        compiler_diagnostic(
            "foreign-compiler-fetch-candidates-serialization-failed",
            Some(node_id),
            &format!("foreign fetch candidates serialization failed: {error}"),
        )
    })
}

fn fixed_output_digest_fact(fixed_output: &FixedOutputMetadata) -> CompiledDigestFact {
    CompiledDigestFact {
        domain: FOREIGN_DIGEST_DOMAIN.to_string(),
        algorithm: fixed_output.algorithm.clone(),
        role: FIXED_OUTPUT_CONTENT_ROLE.to_string(),
        value: fixed_output.digest.clone(),
    }
}

fn compiled_digest_facts(
    fixed_output: Option<&FixedOutputMetadata>,
    hdm: &[u8; 32],
    aterm_digest: &str,
) -> Result<Vec<CompiledDigestFact>, ImportDiagnostic> {
    let mut facts = Vec::new();
    if let Some(fixed_output) = fixed_output {
        facts.push(fixed_output_digest_fact(fixed_output));
    }
    facts.push(CompiledDigestFact {
        domain: MANTLE_TARGET_DIGEST_DOMAIN.to_string(),
        algorithm: BLAKE3_ALGORITHM.to_string(),
        role: TARGET_HDM_ROLE.to_string(),
        value: HEXLOWER.encode(hdm),
    });
    facts.push(CompiledDigestFact {
        domain: MANTLE_TARGET_DIGEST_DOMAIN.to_string(),
        algorithm: BLAKE3_ALGORITHM.to_string(),
        role: TARGET_ATERM_ROLE.to_string(),
        value: aterm_digest.to_string(),
    });
    validate_digest_facts(&facts)?;
    Ok(facts)
}

pub(crate) fn validate_digest_facts(facts: &[CompiledDigestFact]) -> Result<(), ImportDiagnostic> {
    for fact in facts {
        let is_valid = match fact.role.as_str() {
            FIXED_OUTPUT_CONTENT_ROLE => fact.domain == FOREIGN_DIGEST_DOMAIN && fact.algorithm != BLAKE3_ALGORITHM,
            TARGET_HDM_ROLE | TARGET_ATERM_ROLE => {
                fact.domain == MANTLE_TARGET_DIGEST_DOMAIN && fact.algorithm == BLAKE3_ALGORITHM
            }
            _ => false,
        };
        if !is_valid {
            return Err(compiler_diagnostic(
                "foreign-compiler-digest-domain-mismatch",
                None,
                "digest domain, algorithm, and role do not match",
            ));
        }
    }
    Ok(())
}

fn bind_preserved_output_paths(
    derivation: &mut Derivation,
    node: &ForeignDerivationNode,
    target_store_prefix: &str,
) -> Result<(), ImportDiagnostic> {
    if derivation.outputs.len() != node.outputs.len() {
        return Err(compiler_diagnostic(
            "foreign-compiler-output-name-drift",
            Some(&node.node_id),
            "preserved output count differs from the compiled derivation",
        ));
    }
    for (output_name, output) in &node.outputs {
        let store_path = parse_target_store_object(&output.path, target_store_prefix, Some(&node.node_id))?;
        let compiled_output = derivation.outputs.get_mut(output_name).ok_or_else(|| {
            compiler_diagnostic(
                "foreign-compiler-output-name-drift",
                Some(&node.node_id),
                "preserved output name is absent from the compiled derivation",
            )
        })?;
        compiled_output.path = Some(store_path);
        derivation.environment.insert(output_name.clone(), output.path.as_bytes().to_vec().into());
    }
    debug_assert!(derivation.outputs.values().all(|output| output.path.is_some()));
    Ok(())
}

fn compile_outputs(node: &ForeignDerivationNode) -> Result<BTreeMap<String, Output>, ImportDiagnostic> {
    validate_fixed_output_declaration(node)?;
    let ca_hash = node.fixed_output.as_ref().map(parse_fixed_output).transpose()?;
    let outputs = node
        .outputs
        .keys()
        .map(|output_name| {
            let output_ca_hash = if output_name == "out" { ca_hash.clone() } else { None };
            (output_name.clone(), Output {
                path: None,
                ca_hash: output_ca_hash,
            })
        })
        .collect::<BTreeMap<_, _>>();
    debug_assert_eq!(outputs.len(), node.outputs.len());
    Ok(outputs)
}

fn validate_fixed_output_declaration(node: &ForeignDerivationNode) -> Result<(), ImportDiagnostic> {
    let Some(fixed_output) = &node.fixed_output else {
        if node.outputs.values().any(|output| output.hash.is_some()) {
            return Err(compiler_diagnostic(
                "foreign-compiler-output-hash-drift",
                Some(&node.node_id),
                "non-fixed derivation declares an output hash",
            ));
        }
        return Ok(());
    };
    if node.outputs.len() != 1 || !node.outputs.contains_key("out") {
        return Err(compiler_diagnostic(
            "foreign-compiler-output-name-drift",
            Some(&node.node_id),
            "fixed-output derivation must declare exactly the out output",
        ));
    }
    let declared_hash = node.outputs["out"].hash.as_deref().ok_or_else(|| {
        compiler_diagnostic(
            "foreign-compiler-output-hash-drift",
            Some(&node.node_id),
            "fixed-output declaration omits its output hash",
        )
    })?;
    if declared_hash != fixed_output.digest {
        return Err(compiler_diagnostic(
            "foreign-compiler-output-hash-drift",
            Some(&node.node_id),
            "fixed-output metadata differs from the declared output hash",
        ));
    }
    Ok(())
}

fn parse_fixed_output(metadata: &FixedOutputMetadata) -> Result<CAHash, ImportDiagnostic> {
    let algorithm: HashAlgo = metadata.algorithm.parse().map_err(|_| {
        compiler_diagnostic(
            "foreign-compiler-fixed-output-hash-invalid",
            None,
            "fixed-output hash algorithm is unsupported",
        )
    })?;
    let digest = if metadata.digest.contains('-') {
        NixHash::from_sri(&metadata.digest)
    } else {
        let bytes = HEXLOWER.decode(metadata.digest.as_bytes()).map_err(|error| {
            compiler_diagnostic(
                "foreign-compiler-fixed-output-hash-invalid",
                None,
                &format!("fixed-output digest is not lowercase hexadecimal: {error}"),
            )
        })?;
        NixHash::from_algo_and_digest(algorithm, &bytes)
    }
    .map_err(|error| {
        compiler_diagnostic(
            "foreign-compiler-fixed-output-hash-invalid",
            None,
            &format!("fixed-output digest is invalid: {error}"),
        )
    })?;
    if digest.algo() != algorithm {
        return Err(compiler_diagnostic(
            "foreign-compiler-fixed-output-hash-invalid",
            None,
            "fixed-output digest algorithm differs from metadata",
        ));
    }
    if metadata.recursive {
        Ok(CAHash::Nar(digest))
    } else {
        Ok(CAHash::Flat(digest))
    }
}

fn compile_input_derivations(
    node: &ForeignDerivationNode,
    identities: &BTreeMap<String, CompiledIdentity>,
    target_store_prefix: &str,
) -> Result<BTreeMap<StorePath<String>, BTreeSet<String>>, ImportDiagnostic> {
    let mut input_derivations = BTreeMap::<StorePath<String>, BTreeSet<String>>::new();
    for edge in &node.input_derivations {
        let identity = identities.get(&edge.node_id).ok_or_else(|| {
            compiler_diagnostic(
                "foreign-compiler-dependency-not-ready",
                Some(&node.node_id),
                "dependency identity is unavailable before parent compilation",
            )
        })?;
        if !identity.outputs.contains_key(&edge.output_name) {
            return Err(compiler_diagnostic(
                "foreign-compiler-output-name-drift",
                Some(&node.node_id),
                "compiled dependency omitted the selected output",
            ));
        }
        let path = parse_target_store_object(&identity.target_derivation, target_store_prefix, Some(&node.node_id))?;
        input_derivations.entry(path).or_default().insert(edge.output_name.clone());
    }
    Ok(input_derivations)
}

fn compile_input_sources(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
    path_maps: &ExactForeignPathMaps,
    target_store_prefix: &str,
) -> Result<BTreeSet<StorePath<String>>, ImportDiagnostic> {
    let mut seen = BTreeSet::new();
    let mut input_sources = BTreeSet::new();
    for source_ref in &node.source_refs {
        validate_unique_source_ref(node, source_ref, &mut seen)?;
        let payload = payloads.get(source_ref.payload_id.as_str()).copied().ok_or_else(|| {
            compiler_diagnostic(
                "foreign-compiler-missing-source",
                Some(&node.node_id),
                "source reference points at an absent payload",
            )
        })?;
        let target = path_maps.sources.get(&payload.content_ref).ok_or_else(|| {
            compiler_diagnostic(
                "foreign-compiler-missing-source-map",
                Some(&node.node_id),
                "source payload has no exact target path",
            )
        })?;
        input_sources.insert(parse_target_store_object(target, target_store_prefix, Some(&node.node_id))?);
    }
    Ok(input_sources)
}

fn validate_unique_source_ref<'a>(
    node: &ForeignDerivationNode,
    source_ref: &'a SourceRef,
    seen: &mut BTreeSet<(&'a str, &'a str)>,
) -> Result<(), ImportDiagnostic> {
    if !seen.insert((source_ref.payload_id.as_str(), source_ref.field.as_str())) {
        return Err(compiler_diagnostic(
            "foreign-compiler-duplicate-source-ref",
            Some(&node.node_id),
            "node repeats the same source reference",
        ));
    }
    Ok(())
}

fn insert_bounded_environment_entry(
    environment: &mut BTreeMap<String, BString>,
    key: String,
    value: BString,
    max_entries: usize,
    node_id: &str,
) -> Result<(), ImportDiagnostic> {
    if !environment.contains_key(&key) && environment.len() >= max_entries {
        return Err(compiler_diagnostic(
            "foreign-compiler-environment-limit-exceeded",
            Some(node_id),
            "compiled derivation environment exceeded entry bound",
        ));
    }
    environment.insert(key, value);
    Ok(())
}

fn compile_environment(
    ctx: &CompileNodeContext<'_>,
    builder: &str,
    system: &str,
    builtin_environment: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, BString>, ImportDiagnostic> {
    let node = ctx.node;
    let max_entries = node
        .env
        .len()
        .saturating_add(builtin_environment.len())
        .saturating_add(node.outputs.len())
        .saturating_add(4);
    let mut environment = BTreeMap::new();
    for (key, value) in &node.env {
        if node.outputs.contains_key(key) {
            insert_bounded_environment_entry(
                &mut environment,
                key.clone(),
                BString::from(""),
                max_entries,
                &node.node_id,
            )?;
            continue;
        }
        if matches!(key.as_str(), "builder" | "name" | "outputs" | "system") {
            continue;
        }
        let rewritten = rewrite_environment_value(
            value,
            ctx.exact_index,
            &ctx.graph.source_store_prefixes,
            ctx.target_store_prefix,
            Some(&node.node_id),
        )?;
        insert_bounded_environment_entry(
            &mut environment,
            key.clone(),
            rewritten.into_bytes().into(),
            max_entries,
            &node.node_id,
        )?;
    }
    for (key, value) in builtin_environment {
        let rewritten = rewrite_environment_value(
            value,
            ctx.exact_index,
            &ctx.graph.source_store_prefixes,
            ctx.target_store_prefix,
            Some(&node.node_id),
        )?;
        insert_bounded_environment_entry(
            &mut environment,
            key.clone(),
            rewritten.into_bytes().into(),
            max_entries,
            &node.node_id,
        )?;
    }
    environment.insert("system".to_string(), system.as_bytes().into());
    environment.insert("builder".to_string(), builder.as_bytes().into());
    environment.insert("name".to_string(), node.name.as_bytes().into());
    for output_name in node.outputs.keys() {
        insert_bounded_environment_entry(
            &mut environment,
            output_name.clone(),
            BString::from(""),
            max_entries,
            &node.node_id,
        )?;
    }
    environment.insert(
        "outputs".to_string(),
        node.outputs.keys().cloned().collect::<Vec<_>>().join(OUTPUT_ENV_SEPARATOR).into_bytes().into(),
    );
    Ok(environment)
}

fn exact_output_paths(
    derivation: &Derivation,
    target_store_prefix: &str,
    node_id: &str,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    derivation
        .outputs
        .iter()
        .map(|(output_name, output)| {
            output
                .path
                .as_ref()
                .map(|path| (output_name.clone(), path.to_absolute_path_with_prefix(target_store_prefix)))
                .ok_or_else(|| {
                    compiler_diagnostic(
                        "foreign-compiler-output-path-unresolved",
                        Some(node_id),
                        "resolved registration did not produce an exact output path",
                    )
                })
        })
        .collect()
}

fn validate_compiled_coverage(
    dependency_order: &[String],
    units: &[CompiledForeignUnit],
) -> Result<(), ImportDiagnostic> {
    let expected = dependency_order.iter().cloned().collect::<BTreeSet<_>>();
    let actual = units.iter().map(|unit| unit.node_id.clone()).collect::<BTreeSet<_>>();
    if expected.len() != dependency_order.len() || actual.len() != units.len() || expected != actual {
        return Err(compiler_diagnostic(
            "foreign-compiler-partial-plan",
            None,
            "compiled units do not cover dependency order exactly once",
        ));
    }
    Ok(())
}

fn insert_exact_path(
    map: &mut BTreeMap<String, String>,
    foreign_path: &str,
    target_path: &str,
    object_kind: &str,
    node_id: Option<&str>,
) -> Result<(), ImportDiagnostic> {
    if let Some(existing_target) = map.get(foreign_path) {
        if existing_target == target_path {
            return Ok(());
        }
        return Err(compiler_diagnostic(
            "foreign-compiler-duplicate-map-entry",
            node_id,
            &format!("foreign {object_kind} path has conflicting mapping entries"),
        ));
    }
    map.insert(foreign_path.to_string(), target_path.to_string());
    Ok(())
}

fn validate_cross_map_collisions(
    path_maps: &ExactForeignPathMaps,
    node_id: Option<&str>,
) -> Result<(), ImportDiagnostic> {
    let _ = combined_path_map(path_maps, node_id)?;
    Ok(())
}

fn combined_path_map(
    path_maps: &ExactForeignPathMaps,
    node_id: Option<&str>,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    let max_entries = path_maps
        .derivations
        .len()
        .saturating_add(path_maps.outputs.len())
        .saturating_add(path_maps.sources.len());
    let mut combined = BTreeMap::new();
    for map in [&path_maps.derivations, &path_maps.outputs, &path_maps.sources] {
        for (foreign_path, target_path) in map {
            match combined.get(foreign_path) {
                Some(existing_target) if existing_target != target_path => {
                    return Err(compiler_diagnostic(
                        "foreign-compiler-map-collision",
                        node_id,
                        "one foreign path has conflicting mappings across object classes",
                    ));
                }
                Some(_) => {}
                None => {
                    if combined.len() >= max_entries {
                        return Err(compiler_diagnostic(
                            "foreign-compiler-map-limit-exceeded",
                            node_id,
                            "combined foreign path map exceeded entry bound",
                        ));
                    }
                    combined.insert(foreign_path.clone(), target_path.clone());
                }
            }
        }
    }
    Ok(combined)
}

fn rewrite_values(
    values: &[String],
    exact_index: &ExactPathIndex,
    source_prefixes: &[String],
    target_store_prefix: &str,
    node_id: Option<&str>,
) -> Result<Vec<String>, ImportDiagnostic> {
    values
        .iter()
        .map(|value| rewrite_store_objects(value, exact_index, source_prefixes, target_store_prefix, node_id))
        .collect()
}

fn rewrite_environment_value(
    value: &str,
    exact_index: &ExactPathIndex,
    source_prefixes: &[String],
    target_store_prefix: &str,
    node_id: Option<&str>,
) -> Result<String, ImportDiagnostic> {
    let rewritten = rewrite_store_objects(value, exact_index, source_prefixes, target_store_prefix, node_id)?;
    Ok(rewrite_known_store_dir_placeholders(&rewritten, source_prefixes, target_store_prefix))
}

fn rewrite_known_store_dir_placeholders(value: &str, source_prefixes: &[String], target_store_prefix: &str) -> String {
    const STORE_DIR_PLACEHOLDER: &str = "@storeDir@";

    let mut rewritten = value.to_string();
    for source_prefix in source_prefixes {
        rewritten = rewrite_store_dir_placeholder_for_prefix(
            &rewritten,
            STORE_DIR_PLACEHOLDER,
            source_prefix,
            target_store_prefix,
        );
    }
    rewritten
}

fn rewrite_store_dir_placeholder_for_prefix(
    value: &str,
    placeholder: &str,
    source_prefix: &str,
    target_store_prefix: &str,
) -> String {
    let mut rewritten = String::with_capacity(value.len());
    let mut copied_through = 0usize;
    let mut search_from = 0usize;
    while let Some(relative_start) = value[search_from..].find(placeholder) {
        let placeholder_start = search_from + relative_start;
        let placeholder_end = placeholder_start + placeholder.len();
        let Some(prefix_start) = store_dir_placeholder_value_start(value, placeholder_end) else {
            search_from = placeholder_end;
            continue;
        };
        if !value[prefix_start..].starts_with(source_prefix) {
            search_from = placeholder_end;
            continue;
        }
        let prefix_end = prefix_start + source_prefix.len();
        if !store_dir_placeholder_has_token_boundary(value, prefix_start, prefix_end) {
            search_from = placeholder_end;
            continue;
        }
        rewritten.push_str(&value[copied_through..prefix_start]);
        rewritten.push_str(target_store_prefix);
        copied_through = prefix_end;
        search_from = prefix_end;
    }
    rewritten.push_str(&value[copied_through..]);
    rewritten
}

fn store_dir_placeholder_value_start(value: &str, placeholder_end: usize) -> Option<usize> {
    let suffix = value.get(placeholder_end..)?;
    let whitespace_bytes = suffix.bytes().take_while(u8::is_ascii_whitespace).count();
    if whitespace_bytes == 0 {
        return None;
    }
    let token_start = placeholder_end.checked_add(whitespace_bytes)?;
    match value.as_bytes().get(token_start) {
        Some(b'\'') | Some(b'"') => token_start.checked_add(1),
        Some(_) => Some(token_start),
        None => None,
    }
}

fn store_dir_placeholder_has_token_boundary(value: &str, prefix_start: usize, prefix_end: usize) -> bool {
    let quote = prefix_start
        .checked_sub(1)
        .and_then(|index| value.as_bytes().get(index))
        .copied()
        .filter(|byte| matches!(byte, b'\'' | b'"'));
    match (quote, value.as_bytes().get(prefix_end).copied()) {
        (Some(b'\''), Some(b'\'')) | (Some(b'"'), Some(b'"')) => true,
        (Some(_), _) => false,
        (None, None) => true,
        (None, Some(byte)) => {
            byte.is_ascii_whitespace() || matches!(byte, b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>')
        }
    }
}

/// What follows one foreign store prefix in rewritten text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StorePrefixOccurrence {
    /// Bare store-directory mention: the prefix is followed by end of string or by a character
    /// that cannot start a Nix base32 hash (regex classes, quotes, `*`, `$`, …).
    Bare,
    /// A store object reference: 32 base32 hash characters, `-`, and a non-empty name.
    Object { object_start: usize, object_end: usize },
    /// Prefix followed by a base32 run that is not a valid 32-character hash plus `-name`.
    Malformed,
}

fn classify_store_prefix_occurrence(value: &str, prefix: &str, start: usize) -> StorePrefixOccurrence {
    let Some(object_start) = start.checked_add(prefix.len()).and_then(|position| position.checked_add(1)) else {
        return StorePrefixOccurrence::Malformed;
    };
    let Some(suffix) = value.get(object_start..) else {
        return StorePrefixOccurrence::Malformed;
    };
    let hash_run = suffix.bytes().take_while(|byte| NIX_BASE32_ALPHABET.contains(byte)).count();
    if hash_run == 0 {
        return StorePrefixOccurrence::Bare;
    }
    if hash_run != NIX_STORE_BASENAME_HASH_CHARS {
        return StorePrefixOccurrence::Malformed;
    }
    let name_start = object_start.saturating_add(NIX_STORE_BASENAME_HASH_CHARS).saturating_add(1);
    if value.as_bytes().get(object_start.saturating_add(NIX_STORE_BASENAME_HASH_CHARS)) != Some(&b'-') {
        return StorePrefixOccurrence::Malformed;
    }
    let name_len = value[name_start..]
        .char_indices()
        .take_while(|(_, character)| is_store_name_character(*character))
        .last()
        .map(|(position, character)| position + character.len_utf8())
        .unwrap_or(0);
    if name_len == 0 {
        return StorePrefixOccurrence::Malformed;
    }
    let object_end = name_start.saturating_add(name_len);
    if !is_valid_foreign_store_object(&value[start..object_end], prefix) {
        return StorePrefixOccurrence::Malformed;
    }
    StorePrefixOccurrence::Object {
        object_start,
        object_end,
    }
}

fn rewrite_store_objects(
    value: &str,
    exact_index: &ExactPathIndex,
    source_prefixes: &[String],
    target_store_prefix: &str,
    node_id: Option<&str>,
) -> Result<String, ImportDiagnostic> {
    let mut rewritten = String::with_capacity(value.len());
    let mut cursor = 0usize;
    while let Some((start, prefix)) = next_store_object(value, cursor, source_prefixes) {
        rewritten.push_str(&value[cursor..start]);
        let (object_start, object_end) = match classify_store_prefix_occurrence(value, prefix, start) {
            StorePrefixOccurrence::Bare => {
                rewritten.push_str(target_store_prefix);
                rewritten.push('/');
                cursor = start.saturating_add(prefix.len()).saturating_add(1);
                continue;
            }
            StorePrefixOccurrence::Malformed => {
                return Err(compiler_diagnostic(
                    "foreign-compiler-malformed-reference",
                    node_id,
                    "foreign store prefix is followed by text that is not a store object",
                ));
            }
            StorePrefixOccurrence::Object {
                object_start,
                object_end,
            } => (object_start, object_end),
        };
        debug_assert!(object_end > object_start);
        let foreign_path = &value[start..object_end];
        let (matched_foreign_path, target_path, matched_end) =
            exact_store_object_match(value, start, object_end, &exact_index.exact).ok_or_else(|| {
                compiler_diagnostic(
                    "foreign-compiler-unknown-reference",
                    node_id,
                    &format!("foreign store object has no exact mapping: {foreign_path}"),
                )
            })?;
        debug_assert_eq!(&value[start..matched_end], matched_foreign_path);
        rewritten.push_str(target_path);
        cursor = matched_end;
    }
    rewritten.push_str(&value[cursor..]);
    if contains_unmapped_source_store_object(&rewritten, source_prefixes, exact_index) {
        return Err(compiler_diagnostic(
            "foreign-compiler-leftover-reference",
            node_id,
            "rewritten field retains an unmapped foreign store object",
        ));
    }
    Ok(rewritten)
}

fn exact_store_object_match<'a>(
    value: &str,
    start: usize,
    parsed_end: usize,
    exact_map: &'a BTreeMap<String, String>,
) -> Option<(&'a str, &'a str, usize)> {
    let suffix = value.get(start..)?;
    let direct = value.get(start..parsed_end)?;
    if let Some((foreign_path, target_path)) = exact_map.get_key_value(direct) {
        return Some((foreign_path.as_str(), target_path.as_str(), parsed_end));
    }
    // Sentence punctuation can follow a complete store object (`…-ghc-binary-9.8.4."`). A dotted
    // name is a legal store name, so only treat trailing dots as punctuation when the dotted form
    // is unmapped and the trimmed form is an exact mapped object.
    let mut trimmed = direct;
    while let Some(stripped) = trimmed.strip_suffix('.') {
        if let Some((foreign_path, target_path)) = exact_map.get_key_value(stripped) {
            let matched_end = start.checked_add(stripped.len())?;
            return Some((foreign_path.as_str(), target_path.as_str(), matched_end));
        }
        trimmed = stripped;
    }
    exact_map
        .iter()
        .filter_map(|(foreign_path, target_path)| {
            if !suffix.starts_with(foreign_path) {
                return None;
            }
            let matched_end = start.checked_add(foreign_path.len())?;
            if value.as_bytes().get(matched_end).copied() != Some(b'=') {
                return None;
            }
            Some((foreign_path.as_str(), target_path.as_str(), matched_end))
        })
        .max_by_key(|(foreign_path, _, _)| foreign_path.len())
}

/// True when the candidate's trailing dots are sentence punctuation and the trimmed form is a
/// mapped store object.
fn trimmed_mapped_store_object(value: &str, start: usize, object_end: usize, is_mapped: impl Fn(&str) -> bool) -> bool {
    assert!(object_end > start, "store object candidate must be non-empty");
    let mut candidate = &value[start..object_end];
    while let Some(stripped) = candidate.strip_suffix('.') {
        if is_mapped(stripped) {
            return true;
        }
        candidate = stripped;
    }
    false
}

fn next_store_object<'a>(value: &str, cursor: usize, source_prefixes: &'a [String]) -> Option<(usize, &'a str)> {
    source_prefixes
        .iter()
        .filter_map(|prefix| {
            let marker = format!("{prefix}/");
            value[cursor..].find(&marker).map(|relative| (cursor + relative, prefix.as_str()))
        })
        .min_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.len().cmp(&left.1.len())))
}

fn contains_unmapped_source_store_object(
    value: &str,
    source_prefixes: &[String],
    exact_index: &ExactPathIndex,
) -> bool {
    let mut cursor = 0usize;
    while let Some((start, prefix)) = next_store_object(value, cursor, source_prefixes) {
        match classify_store_prefix_occurrence(value, prefix, start) {
            StorePrefixOccurrence::Bare => {
                cursor = start.saturating_add(prefix.len()).saturating_add(1);
            }
            StorePrefixOccurrence::Malformed => return true,
            StorePrefixOccurrence::Object { object_end, .. } => {
                if !exact_index.targets.contains(&value[start..object_end])
                    && !trimmed_mapped_store_object(value, start, object_end, |candidate| {
                        exact_index.targets.contains(candidate)
                    })
                {
                    return true;
                }
                cursor = object_end;
            }
        }
    }
    false
}

fn is_store_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.' | '_' | '?' | '=')
}

fn is_valid_foreign_store_object(path: &str, prefix: &str) -> bool {
    StorePath::<String>::from_absolute_path_with_prefix(path.as_bytes(), prefix).is_ok()
}

fn parse_foreign_store_object(
    path: &str,
    source_prefixes: &[String],
    node_id: Option<&str>,
) -> Result<StorePath<String>, ImportDiagnostic> {
    for prefix in source_prefixes {
        if path.starts_with(&format!("{prefix}/")) {
            return StorePath::from_absolute_path_with_prefix(path.as_bytes(), prefix).map_err(|_| {
                compiler_diagnostic(
                    "foreign-compiler-invalid-foreign-path",
                    node_id,
                    "foreign source path is not a valid store object",
                )
            });
        }
    }
    Err(compiler_diagnostic(
        "foreign-compiler-unknown-source-prefix",
        node_id,
        "foreign source path is outside declared store prefixes",
    ))
}

fn parse_target_store_object(
    path: &str,
    target_store_prefix: &str,
    node_id: Option<&str>,
) -> Result<StorePath<String>, ImportDiagnostic> {
    StorePath::from_absolute_path_with_prefix(path.as_bytes(), target_store_prefix).map_err(|_| {
        compiler_diagnostic(
            "foreign-compiler-invalid-target-path",
            node_id,
            "computed target path is not a valid store object",
        )
    })
}

fn validate_target_store_prefix(target_store_prefix: &str) -> Result<(), ImportDiagnostic> {
    if !target_store_prefix.starts_with('/') || target_store_prefix.ends_with('/') || target_store_prefix.contains("//")
    {
        return Err(compiler_diagnostic(
            "foreign-compiler-invalid-target-prefix",
            None,
            "target store prefix must be an absolute normalized path without a trailing slash",
        ));
    }
    Ok(())
}

fn validate_compiled_unit_references(
    unit: &CompiledForeignUnit,
    source_prefixes: &[String],
    exact_index: &ExactPathIndex,
) -> Result<(), ImportDiagnostic> {
    let capacity = 3_usize
        .saturating_add(unit.derivation.arguments.len())
        .saturating_add(unit.declared_references.len())
        .saturating_add(unit.derivation.environment.len());
    let mut values = Vec::with_capacity(capacity);
    values.push(unit.target_derivation.as_str());
    values.push(unit.derivation.builder.as_str());
    values.push(unit.derivation.system.as_str());
    values.extend(unit.derivation.arguments.iter().map(String::as_str));
    values.extend(unit.declared_references.iter().map(String::as_str));
    for value in unit.derivation.environment.values() {
        let text = std::str::from_utf8(value).map_err(|_| {
            compiler_diagnostic(
                "foreign-compiler-non-utf8-environment",
                Some(&unit.node_id),
                "compiled derivation environment is not UTF-8",
            )
        })?;
        values.push(text);
    }
    if let Some(value) = values
        .iter()
        .find(|value| contains_unmapped_source_store_object(value, source_prefixes, exact_index))
    {
        return Err(compiler_diagnostic(
            "foreign-compiler-leftover-reference",
            Some(&unit.node_id),
            &format!("compiled unit retains a foreign store reference: {value}"),
        ));
    }
    Ok(())
}

fn compiler_diagnostic(class: &str, node_id: Option<&str>, message: &str) -> ImportDiagnostic {
    ImportDiagnostic {
        class: class.to_string(),
        node_id: node_id.map(str::to_string),
        message: message.to_string(),
    }
}

// r[verify foreign_derivation_import.exact_graph_compilation]
// r[verify foreign_derivation_import.foreign_builtin_lowering]
// r[verify foreign_derivation_import.cache_only_preserved_paths]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::foreign_derivation_import::CacheHint;
    use crate::foreign_derivation_import::FrontendMetadata;
    use crate::foreign_derivation_import::HashDomainRecord;
    use crate::foreign_derivation_import::InputDerivationEdge;
    use crate::foreign_derivation_import::OutputDeclaration;
    use crate::foreign_derivation_import::ProducerSummary;
    use crate::foreign_derivation_import::UnsupportedFeature;

    const SOURCE_PREFIX: &str = "/nix/store";
    const TARGET_PREFIX: &str = "/mantle/store";
    const OTHER_TARGET_PREFIX: &str = "/alt/store";
    const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn bare_store_directory_mentions_translate_in_env_and_arguments() {
        let foreign = foreign_output("leaf", "out");
        let index = ExactPathIndex::from_exact_map(BTreeMap::from([(foreign, format!("{TARGET_PREFIX}/mapped-leaf"))]));
        let prefixes = vec![SOURCE_PREFIX.to_string()];

        // Environment value: a sed class that strips store hashes.
        let sed = "/nix/store/[a-z0-9]{32}-";
        let rewritten = rewrite_environment_value(sed, &index, &prefixes, TARGET_PREFIX, Some("leaf")).unwrap();
        assert_eq!(rewritten, format!("{TARGET_PREFIX}/[a-z0-9]{{32}}-"));

        // Arguments: bare mention at end of string and before a quote.
        let arguments = vec![
            "--replace-fail".to_string(),
            "/nix/store/".to_string(),
            "p=\"/nix/store/\"".to_string(),
        ];
        let rewritten = rewrite_values(&arguments, &index, &prefixes, TARGET_PREFIX, Some("leaf")).unwrap();
        assert_eq!(rewritten[1], format!("{TARGET_PREFIX}/"));
        assert_eq!(rewritten[2], format!("p=\"{TARGET_PREFIX}/\""));
    }

    #[test]
    fn mapped_store_object_followed_by_sentence_punctuation_keeps_the_punctuation() {
        let foreign = foreign_output("leaf", "out");
        let target = format!("{TARGET_PREFIX}/mapped-leaf");
        let index = ExactPathIndex::from_exact_map(BTreeMap::from([(foreign.clone(), target.clone())]));
        let prefixes = vec![SOURCE_PREFIX.to_string()];

        let echoed = format!("echo \"Build with {foreign}.\"");
        let rewritten = rewrite_store_objects(&echoed, &index, &prefixes, TARGET_PREFIX, Some("leaf")).unwrap();
        assert_eq!(rewritten, format!("echo \"Build with {target}.\""));

        let unmapped = format!("{SOURCE_PREFIX}/99999999999999999999999999999999-unknown.");
        assert_class(
            rewrite_store_objects(&unmapped, &index, &prefixes, TARGET_PREFIX, Some("leaf")),
            "foreign-compiler-unknown-reference",
        );
    }

    #[test]
    fn base32_run_that_is_not_a_store_object_is_a_malformed_reference() {
        let index = ExactPathIndex::default();
        let prefixes = vec![SOURCE_PREFIX.to_string()];
        let short_run = "/nix/store/abcdef/leaf";
        let long_run = format!("/nix/store/{}-leaf", "a".repeat(33));
        let missing_name = format!("/nix/store/{}-", "a".repeat(32));

        for value in [short_run, long_run.as_str(), missing_name.as_str()] {
            assert_class(
                rewrite_store_objects(value, &index, &prefixes, TARGET_PREFIX, Some("leaf")),
                "foreign-compiler-malformed-reference",
            );
        }
    }

    #[test]
    fn fixed_output_metadata_accepts_sha512_sri_and_rejects_algorithm_mismatch() {
        const SHA512_SRI: &str =
            "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        let accepted = FixedOutputMetadata {
            algorithm: "sha512".to_string(),
            digest: SHA512_SRI.to_string(),
            recursive: false,
        };
        let parsed = parse_fixed_output(&accepted).expect("sha512 SRI digest must parse");
        assert_eq!(parsed.hash().algo(), HashAlgo::Sha512);

        let mismatched = FixedOutputMetadata {
            algorithm: "sha256".to_string(),
            digest: SHA512_SRI.to_string(),
            recursive: false,
        };
        assert_class(parse_fixed_output(&mismatched), "foreign-compiler-fixed-output-hash-invalid");
    }

    #[test]
    fn exact_store_mapping_accepts_prefix_map_boundary_but_rejects_name_extension() {
        let foreign = foreign_output("leaf", "out");
        let target = "/mantle/store/mapped-leaf".to_string();
        let exact_index = ExactPathIndex::from_exact_map(BTreeMap::from([(foreign.clone(), target.clone())]));
        let source_prefixes = vec![SOURCE_PREFIX.to_string()];
        let prefix_map = format!("-ffile-prefix-map={foreign}=.");
        let rewritten =
            rewrite_store_objects(&prefix_map, &exact_index, &source_prefixes, TARGET_PREFIX, Some("leaf")).unwrap();
        assert_eq!(rewritten, format!("-ffile-prefix-map={target}=."));
        assert_class(
            rewrite_store_objects(
                &format!("{foreign}-unmapped"),
                &exact_index,
                &source_prefixes,
                TARGET_PREFIX,
                Some("leaf"),
            ),
            "foreign-compiler-unknown-reference",
        );
    }

    #[test]
    fn known_store_dir_placeholders_use_the_active_store_prefix() {
        let input = concat!(
            "substitute source target --replace-fail @storeDir@ /nix/store\n",
            "substitute source target --replace-fail @storeDir@ '/nix/store'\n",
            "substitute source target --replace-fail @storeDir@ \"/nix/store\"\n",
            "literal=/nix/store\n",
        );

        let rewritten = rewrite_known_store_dir_placeholders(input, &[SOURCE_PREFIX.to_string()], TARGET_PREFIX);

        assert!(rewritten.contains("@storeDir@ /mantle/store\n"));
        assert!(rewritten.contains("@storeDir@ '/mantle/store'\n"));
        assert!(rewritten.contains("@storeDir@ \"/mantle/store\"\n"));
        assert!(rewritten.contains("literal=/nix/store\n"));
    }

    #[test]
    fn unrelated_or_non_token_store_text_is_not_rewritten() {
        let input = concat!(
            "--replace-fail @other@ /nix/store\n",
            "--replace-fail @storeDir@ /nix/store-suffix\n",
            "--replace-fail @storeDir@/nix/store\n",
        );

        let rewritten = rewrite_known_store_dir_placeholders(input, &[SOURCE_PREFIX.to_string()], TARGET_PREFIX);

        assert_eq!(rewritten, input);
    }

    #[test]
    fn dependency_compiler_is_exact_deterministic_and_prefix_sensitive() {
        let graph = diamond_graph();
        let first = compile_foreign_graph(&graph, TARGET_PREFIX).expect("diamond graph must compile");
        let second = compile_foreign_graph(&graph, TARGET_PREFIX).expect("repeat compilation must succeed");
        let other_prefix =
            compile_foreign_graph(&graph, OTHER_TARGET_PREFIX).expect("other target prefix must compile");

        assert_eq!(first.dependency_order, vec!["leaf", "left", "right", "root"]);
        assert_eq!(first.path_maps, second.path_maps);
        assert_eq!(first.roots, second.roots);
        assert_ne!(first.path_maps, other_prefix.path_maps);
        assert_eq!(first.units.len(), first.dependency_order.len());
        assert!(first.units.iter().all(|unit| unit.target_derivation.starts_with(TARGET_PREFIX)));

        let root = first.units.iter().find(|unit| unit.node_id == "root").expect("root unit");
        let left_target = first.path_maps.outputs[&foreign_output("left", "out")].clone();
        let left_dev_target = first.path_maps.outputs[&foreign_output("left", "dev")].clone();
        assert_eq!(root.derivation.environment["leftPath"], BString::from(format!("{left_target}/bin/tool")));
        assert_eq!(root.derivation.environment["leftDevPath"], BString::from(format!("{left_dev_target}/include")));
        assert!(
            root.derivation
                .input_derivations
                .values()
                .any(|outputs| { outputs == &BTreeSet::from(["dev".to_string(), "out".to_string()]) })
        );
        assert!(
            root.derivation
                .input_derivations
                .keys()
                .all(|path| { path.to_absolute_path_with_prefix(TARGET_PREFIX).starts_with(TARGET_PREFIX) })
        );
        assert_eq!(
            root.derivation.to_aterm_bytes_with_store_dir(TARGET_PREFIX),
            second
                .units
                .iter()
                .find(|unit| unit.node_id == "root")
                .expect("second root unit")
                .derivation
                .to_aterm_bytes_with_store_dir(TARGET_PREFIX)
        );
    }

    #[test]
    fn compiler_rewrites_store_paths_inside_structured_attribute_json() {
        let mut graph = diamond_graph();
        let foreign_left = foreign_output("left", "out");
        let root = graph.nodes.iter_mut().find(|node| node.node_id == "root").expect("root node");
        root.env.insert(
            "__json".to_string(),
            serde_json::json!({"buildInputs": [foreign_left], "outputs": ["out"]}).to_string(),
        );

        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).expect("structured graph must compile");
        let root = compiled.units.iter().find(|unit| unit.node_id == "root").expect("compiled root");
        let structured: serde_json::Value = serde_json::from_slice(root.derivation.environment["__json"].as_ref())
            .expect("compiled structured attrs JSON");
        let expected_left = &compiled.path_maps.outputs[&foreign_output("left", "out")];

        assert_eq!(structured["buildInputs"][0], serde_json::Value::String(expected_left.clone()));
        assert!(!structured.to_string().contains(SOURCE_PREFIX));
    }

    #[test]
    fn fixed_output_seed_admits_the_recomputed_output_path() {
        let mut graph = diamond_graph();
        let seeded_foreign_output = foreign_output("leaf", "out");
        graph.source_payloads.push(SourcePayload {
            payload_id: "fixed-output-seed".to_string(),
            kind: FIXED_OUTPUT_SEED_KIND.to_string(),
            content_ref: seeded_foreign_output.clone(),
            embedded_text: None,
            mirrors: Vec::new(),
            expected_content_blake3: Some(EMPTY_HASH.to_string()),
        });

        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).expect("seeded graph must compile");
        let target_output = &compiled.path_maps.outputs[&seeded_foreign_output];
        assert_eq!(compiled.path_maps.sources[&seeded_foreign_output], *target_output);
        assert_eq!(compiled.source_requirements[0].target_path, *target_output);
        assert_ne!(target_output, &seeded_foreign_output);
    }

    #[test]
    fn fixed_output_seed_outside_the_selected_root_is_not_required() {
        let mut graph = diamond_graph();
        graph.root_derivation_ids = vec!["left".to_string()];
        graph.source_payloads.push(SourcePayload {
            payload_id: "unreachable-fixed-output-seed".to_string(),
            kind: FIXED_OUTPUT_SEED_KIND.to_string(),
            content_ref: foreign_output("right", "out"),
            embedded_text: None,
            mirrors: Vec::new(),
            expected_content_blake3: Some(EMPTY_HASH.to_string()),
        });

        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).expect("unreachable seed must be omitted");
        assert!(compiled.source_requirements.is_empty());
        assert!(!compiled.path_maps.outputs.contains_key(&foreign_output("right", "out")));
    }

    #[test]
    fn fixed_output_seed_without_a_producer_binding_is_rejected() {
        let mut graph = diamond_graph();
        graph.source_payloads.push(SourcePayload {
            payload_id: "unbound-fixed-output-seed".to_string(),
            kind: FIXED_OUTPUT_SEED_KIND.to_string(),
            content_ref: foreign_output("leaf", "out"),
            embedded_text: None,
            mirrors: Vec::new(),
            expected_content_blake3: None,
        });

        let error = compile_foreign_graph(&graph, TARGET_PREFIX).expect_err("unbound seed must fail");
        assert_eq!(error.class, "foreign-compiler-fixed-output-seed-unbound");
    }

    #[test]
    fn conflicting_cross_class_path_mapping_is_rejected() {
        let foreign = foreign_source("seed");
        let mut maps = ExactForeignPathMaps::default();
        maps.outputs
            .insert(foreign.clone(), format!("{TARGET_PREFIX}/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-seed"));
        maps.sources.insert(foreign, format!("{TARGET_PREFIX}/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-seed"));

        let error = combined_path_map(&maps, None).expect_err("conflicting map must fail");
        assert_eq!(error.class, "foreign-compiler-map-collision");
        assert!(error.message.contains("conflicting mappings"));
    }

    #[test]
    fn compiler_maps_source_descriptors_and_rewrites_suffixes() {
        let mut graph = diamond_graph();
        graph.source_payloads.push(SourcePayload {
            payload_id: "script-source".to_string(),
            kind: "store-path".to_string(),
            content_ref: foreign_source("script"),
            embedded_text: Some("echo source".to_string()),
            mirrors: Vec::new(),
            expected_content_blake3: None,
        });
        let root = graph.nodes.iter_mut().find(|node| node.node_id == "root").expect("root node");
        root.source_refs.push(SourceRef {
            payload_id: "script-source".to_string(),
            field: "source-ref".to_string(),
        });
        root.args.push(format!("{}/bin/run", foreign_source("script")));

        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).expect("source graph must compile");
        let target_source = &compiled.path_maps.sources[&foreign_source("script")];
        let root_unit = compiled.units.iter().find(|unit| unit.node_id == "root").expect("root unit");
        assert!(root_unit.derivation.arguments.contains(&format!("{target_source}/bin/run")));
        assert_eq!(root_unit.derivation.input_sources.len(), 1);
        assert_eq!(compiled.source_requirements.len(), 1);
        assert_eq!(compiled.source_requirements[0].target_path, *target_source);
    }

    #[test]
    fn cache_only_compiler_preserves_exact_paths_and_rejects_prefix_drift() {
        let mut graph = diamond_graph();
        graph.source_payloads.push(SourcePayload {
            payload_id: "cache-source".to_string(),
            kind: "store-path".to_string(),
            content_ref: foreign_source("cache-source"),
            embedded_text: None,
            mirrors: Vec::new(),
            expected_content_blake3: None,
        });
        let root = graph.nodes.iter_mut().find(|node| node.node_id == "root").unwrap();
        root.source_refs.push(SourceRef {
            payload_id: "cache-source".to_string(),
            field: "source-ref".to_string(),
        });
        root.args.push(foreign_source("cache-source"));
        let profile = ExecutionProfile::foreign_nix();

        let compiled = compile_foreign_graph_with_profile_and_output_mode(
            &graph,
            SOURCE_PREFIX,
            &profile,
            PRESERVE_CACHE_PATHS_MODE,
        )
        .unwrap();

        assert!(compiled.path_maps.outputs.iter().all(|(foreign, target)| foreign == target));
        assert!(compiled.path_maps.sources.iter().all(|(foreign, target)| foreign == target));
        for unit in &compiled.units {
            let node = graph.nodes.iter().find(|node| node.node_id == unit.node_id).unwrap();
            for (name, output) in &unit.derivation.outputs {
                assert_eq!(
                    output.path.as_ref().map(|path| path.to_absolute_path_with_prefix(SOURCE_PREFIX)),
                    node.outputs.get(name).map(|output| output.path.clone())
                );
            }
        }
        assert_class(
            compile_foreign_graph_with_profile_and_output_mode(
                &graph,
                TARGET_PREFIX,
                &profile,
                PRESERVE_CACHE_PATHS_MODE,
            ),
            "foreign-compiler-preserved-prefix-mismatch",
        );
    }

    #[test]
    fn compiler_lowers_ordered_executable_download_to_mantle_fetch_facts() {
        let mut graph = diamond_graph();
        let primary = "https://primary.example/source.bin";
        let mirrors = vec![
            "https://mirror-a.example/source.bin".to_string(),
            "https://mirror-b.example/source.bin".to_string(),
        ];
        add_fetch_payload(&mut graph, "download-source", "download", mirrors.clone());
        let leaf = graph.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        leaf.builtin = FOREIGN_DOWNLOAD_BUILTIN.to_string();
        leaf.fixed_output.as_mut().expect("fixed output").recursive = true;
        leaf.env.insert("url".to_string(), primary.to_string());
        leaf.env.insert("mode".to_string(), FETCH_MODE_RECURSIVE.to_string());
        leaf.env.insert("executable".to_string(), "1".to_string());
        leaf.source_refs.push(SourceRef {
            payload_id: "download-source".to_string(),
            field: "source-ref".to_string(),
        });

        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).expect("download graph must compile");
        let leaf_unit = compiled.units.iter().find(|unit| unit.node_id == "leaf").expect("leaf unit");
        let mut expected_candidates = vec![primary.to_string()];
        expected_candidates.extend(mirrors);
        match &leaf_unit.builtin {
            CompiledForeignBuiltin::Download {
                candidates,
                mode,
                executable,
                content_digest,
            } => {
                assert_eq!(candidates, &expected_candidates);
                assert_eq!(mode, FETCH_MODE_RECURSIVE);
                assert!(*executable);
                assert_eq!(content_digest.domain, FOREIGN_DIGEST_DOMAIN);
                assert_eq!(content_digest.algorithm, SHA256_ALGORITHM);
            }
            other => panic!("unexpected lowered builtin: {other:?}"),
        }
        assert_eq!(leaf_unit.derivation.builder, FETCH_BUILDER);
        assert_eq!(leaf_unit.derivation.system, MANTLE_BUILTIN_SYSTEM);
        assert!(matches!(
            crunch_build::fetcher::parse_fetch(&leaf_unit.derivation).expect("native fetch facts must parse"),
            crunch_build::Fetch::Nar { executable: true, .. }
        ));
        assert!(leaf_unit.digest_facts.iter().any(|fact| {
            fact.role == FIXED_OUTPUT_CONTENT_ROLE
                && fact.domain == FOREIGN_DIGEST_DOMAIN
                && fact.algorithm == SHA256_ALGORITHM
        }));
        assert!(leaf_unit.digest_facts.iter().any(|fact| {
            fact.role == TARGET_ATERM_ROLE
                && fact.domain == MANTLE_TARGET_DIGEST_DOMAIN
                && fact.algorithm == BLAKE3_ALGORITHM
        }));
    }

    #[test]
    fn compiler_binds_canonical_nix_candidates_and_order_into_recipe_identity() {
        let primary = "https://primary.example/source.tar".to_string();
        let mirror = "https://mirror.example/source.tar".to_string();
        let mut first_graph = diamond_graph();
        let first_leaf = first_graph.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        first_leaf.env.insert("url".to_string(), primary.clone());
        first_leaf.fetch_candidates = vec![primary.clone(), mirror.clone()];

        let first = compile_foreign_graph(&first_graph, TARGET_PREFIX).expect("canonical Nix fetch graph");
        let first_unit = first.units.iter().find(|unit| unit.node_id == "leaf").expect("leaf unit");
        match &first_unit.builtin {
            CompiledForeignBuiltin::Download {
                candidates,
                mode,
                executable,
                content_digest,
            } => {
                assert_eq!(candidates, &[primary.clone(), mirror.clone()]);
                assert_eq!(mode, FETCH_MODE_RECURSIVE);
                assert!(!executable);
                assert_eq!(content_digest.value, EMPTY_HASH);
            }
            other => panic!("unexpected lowered builtin: {other:?}"),
        }
        let encoded = first_unit
            .derivation
            .environment
            .get(FOREIGN_FETCH_CANDIDATES_ENV)
            .expect("private candidate binding");
        assert_eq!(encoded, &serde_json::to_string(&vec![primary.clone(), mirror.clone()]).unwrap());

        let mut second_graph = first_graph.clone();
        let second_leaf = second_graph.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        second_leaf.env.insert("url".to_string(), mirror.clone());
        second_leaf.fetch_candidates = vec![mirror, primary];
        let second = compile_foreign_graph(&second_graph, TARGET_PREFIX).expect("reordered Nix fetch graph");
        let second_unit = second.units.iter().find(|unit| unit.node_id == "leaf").expect("leaf unit");

        assert_ne!(first_unit.target_derivation, second_unit.target_derivation);
        assert_ne!(first_unit.aterm_digest, second_unit.aterm_digest);
        let first_content = first_unit
            .digest_facts
            .iter()
            .find(|fact| fact.role == FIXED_OUTPUT_CONTENT_ROLE)
            .expect("first content fact");
        let second_content = second_unit
            .digest_facts
            .iter()
            .find(|fact| fact.role == FIXED_OUTPUT_CONTENT_ROLE)
            .expect("second content fact");
        assert_eq!(first_content, second_content);
    }

    #[test]
    fn compiler_lowers_git_revision_and_export_policy_to_mantle_fetch_facts() {
        let mut graph = diamond_graph();
        let primary = "https://git.example/project.git";
        let revision = "0123456789abcdef0123456789abcdef01234567";
        let mirror = "https://mirror.example/project.git";
        add_fetch_payload(&mut graph, "git-source", "git", vec![mirror.to_string()]);
        let leaf = graph.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        leaf.builtin = FOREIGN_GIT_DOWNLOAD_BUILTIN.to_string();
        leaf.env.insert("url".to_string(), primary.to_string());
        leaf.env.insert("mode".to_string(), FETCH_MODE_RECURSIVE.to_string());
        leaf.env.insert("rev".to_string(), revision.to_string());
        leaf.env.insert("exportPolicy".to_string(), GIT_EXPORT_POLICY.to_string());
        leaf.source_refs.push(SourceRef {
            payload_id: "git-source".to_string(),
            field: "source-ref".to_string(),
        });

        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).expect("Git graph must compile");
        let leaf_unit = compiled.units.iter().find(|unit| unit.node_id == "leaf").expect("leaf unit");
        match &leaf_unit.builtin {
            CompiledForeignBuiltin::GitDownload {
                candidates,
                revision: compiled_revision,
                export_policy,
                content_digest,
            } => {
                assert_eq!(candidates, &[primary.to_string(), mirror.to_string()]);
                assert_eq!(compiled_revision, revision);
                assert_eq!(export_policy, GIT_EXPORT_POLICY);
                assert_eq!(content_digest.algorithm, SHA256_ALGORITHM);
            }
            other => panic!("unexpected lowered builtin: {other:?}"),
        }
        match crunch_build::fetcher::parse_fetch(&leaf_unit.derivation).expect("native Git fetch facts must parse") {
            crunch_build::Fetch::Git { url, rev, exp_hash } => {
                assert_eq!(url, primary);
                assert_eq!(rev, revision);
                assert!(exp_hash.is_some());
            }
            other => panic!("unexpected native fetch: {other:?}"),
        }
    }

    #[test]
    fn native_fixed_output_derivation_keeps_builder_and_content_identity() {
        let mut graph = diamond_graph();
        let leaf = graph.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        leaf.fixed_output = Some(FixedOutputMetadata {
            algorithm: SHA256_ALGORITHM.to_string(),
            digest: EMPTY_HASH.to_string(),
            recursive: true,
        });
        leaf.outputs.get_mut("out").expect("out output").hash = Some(EMPTY_HASH.to_string());
        leaf.builtin = NIX_DERIVATION_BUILTIN.to_string();
        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).expect("ordinary Nix fixed output must compile");
        let unit = compiled.units.iter().find(|unit| unit.node_id == "leaf").expect("compiled leaf");
        assert!(matches!(unit.builtin, CompiledForeignBuiltin::NativeDerivation));
        assert_eq!(unit.derivation.builder, "/bin/sh");
        assert!(unit.derivation.outputs["out"].ca_hash.is_some());
        assert!(unit.digest_facts.iter().any(|fact| {
            fact.role == FIXED_OUTPUT_CONTENT_ROLE
                && fact.domain == FOREIGN_DIGEST_DOMAIN
                && fact.algorithm == SHA256_ALGORITHM
                && fact.value == EMPTY_HASH
        }));
    }

    #[test]
    fn foreign_fetch_builtin_without_fixed_output_still_fails_shape_validation() {
        let mut node = plain_node("fetch", Vec::new());
        node.builtin = FOREIGN_DOWNLOAD_BUILTIN.to_string();
        let error = validate_node_compile_surface(&node).unwrap_err();
        assert_eq!(error.class, "foreign-compiler-builtin-shape-mismatch");
        assert_eq!(error.node_id.as_deref(), Some("fetch"));
    }

    #[test]
    fn foreign_builtin_lowering_rejects_malformed_hash_empty_candidates_and_digest_domain_substitution() {
        let mut malformed_hash = download_graph();
        let malformed_leaf = malformed_hash.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        malformed_leaf.fixed_output.as_mut().expect("fixed output").digest = "not-hex".to_string();
        malformed_leaf.outputs.get_mut("out").expect("out output").hash = Some("not-hex".to_string());
        assert_class(
            compile_foreign_graph(&malformed_hash, TARGET_PREFIX),
            "foreign-compiler-fixed-output-hash-invalid",
        );

        let mut empty_candidates = download_graph();
        let empty_leaf = empty_candidates.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        empty_leaf.env.remove("url");
        assert_class(
            compile_foreign_graph(&empty_candidates, TARGET_PREFIX),
            "foreign-compiler-fetch-candidate-count-invalid",
        );

        let mut wrong_domain = download_graph();
        wrong_domain
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "leaf")
            .expect("leaf")
            .fixed_output
            .as_mut()
            .expect("fixed output")
            .algorithm = BLAKE3_ALGORITHM.to_string();
        assert_class(compile_foreign_graph(&wrong_domain, TARGET_PREFIX), "foreign-compiler-digest-domain-mismatch");
    }

    #[test]
    fn execution_profile_changes_target_identity_and_reserved_collision_fails() {
        let graph = diamond_graph();
        let first_profile = ExecutionProfile::foreign_nix();
        let mut second_profile = first_profile.clone();
        second_profile.work_directory = "work".to_string();
        second_profile.writable_prefixes = vec!["work".to_string()];

        let first = compile_foreign_graph_with_profile(&graph, TARGET_PREFIX, &first_profile).unwrap();
        let second = compile_foreign_graph_with_profile(&graph, TARGET_PREFIX, &second_profile).unwrap();

        assert_ne!(first.roots, second.roots);
        assert_ne!(first.units[0].execution_profile_digest_blake3, second.units[0].execution_profile_digest_blake3);
        assert_eq!(
            first.units[0]
                .derivation
                .environment
                .get(EXECUTION_PROFILE_BINDING_ENV)
                .map(|value| String::from_utf8_lossy(value).into_owned()),
            Some(first.units[0].execution_profile_digest_blake3.clone())
        );

        let mut collision = diamond_graph();
        collision
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "root")
            .unwrap()
            .env
            .insert(EXECUTION_PROFILE_BINDING_ENV.to_string(), "foreign-value".to_string());
        assert_class(
            compile_foreign_graph_with_profile(&collision, TARGET_PREFIX, &first_profile),
            "foreign-compiler-execution-profile-binding-invalid",
        );
    }

    #[test]
    fn dependency_order_rejects_cycles_duplicate_edges_unknown_outputs_and_partial_coverage() {
        let mut cycle = diamond_graph();
        cycle
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "leaf")
            .expect("leaf")
            .input_derivations
            .push(edge("root", "out"));
        assert_class(foreign_dependency_order(&cycle), "foreign-compiler-cycle");

        let mut duplicate = diamond_graph();
        let root = duplicate.nodes.iter_mut().find(|node| node.node_id == "root").expect("root");
        root.input_derivations.push(edge("left", "out"));
        assert_class(foreign_dependency_order(&duplicate), "foreign-compiler-duplicate-edge");

        let mut unknown_output = diamond_graph();
        unknown_output.nodes.iter_mut().find(|node| node.node_id == "root").expect("root").input_derivations[0]
            .output_name = "missing".to_string();
        assert_class(foreign_dependency_order(&unknown_output), "foreign-compiler-unknown-output");

        let mut missing_node = diamond_graph();
        missing_node.nodes.iter_mut().find(|node| node.node_id == "root").expect("root").input_derivations[0].node_id =
            "absent".to_string();
        assert_class(foreign_dependency_order(&missing_node), "foreign-compiler-missing-node");

        let reachable = ["leaf".to_string(), "root".to_string()].into_iter().collect::<BTreeSet<_>>();
        assert_class(validate_order_coverage(&reachable, &["leaf".to_string()]), "foreign-compiler-partial-plan");
    }

    #[test]
    fn compiler_translates_non_path_store_placeholders_and_rejects_valid_unknown_paths() {
        const PLACEHOLDER: &str = "/nix/store/...-glibc-...";
        let mut graph = diamond_graph();
        graph
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "root")
            .unwrap()
            .env
            .insert("placeholder".to_string(), PLACEHOLDER.to_string());
        let compiled = compile_foreign_graph(&graph, TARGET_PREFIX).unwrap();
        let root = compiled.units.iter().find(|unit| unit.node_id == "root").unwrap();
        assert_eq!(
            root.derivation
                .environment
                .get("placeholder")
                .map(|value| String::from_utf8_lossy(value).to_string()),
            Some(format!("{TARGET_PREFIX}/...-glibc-..."))
        );

        let valid_unknown = format!("{SOURCE_PREFIX}/99999999999999999999999999999999-unknown");
        graph
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "root")
            .unwrap()
            .env
            .insert("placeholder".to_string(), valid_unknown);
        assert_class(compile_foreign_graph(&graph, TARGET_PREFIX), "foreign-compiler-unknown-reference");
    }

    #[test]
    fn exact_path_map_reuses_identical_entries_and_rejects_conflicts() {
        let mut map = BTreeMap::new();
        insert_exact_path(&mut map, "/nix/store/source", "/nix/store/target", "output", None).unwrap();
        insert_exact_path(&mut map, "/nix/store/source", "/nix/store/target", "output", None).unwrap();
        assert_eq!(map.len(), 1);
        assert_class(
            insert_exact_path(&mut map, "/nix/store/source", "/nix/store/other", "output", None),
            "foreign-compiler-duplicate-map-entry",
        );
        assert_eq!(map["/nix/store/source"], "/nix/store/target");
    }

    #[test]
    fn compiler_rejects_duplicate_maps_output_drift_and_unknown_embedded_paths() {
        let mut duplicate_map = diamond_graph();
        let repeated_path = foreign_output("left", "out");
        duplicate_map
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "right")
            .expect("right")
            .outputs
            .get_mut("out")
            .expect("right output")
            .path = repeated_path;
        assert_class(compile_foreign_graph(&duplicate_map, TARGET_PREFIX), "foreign-compiler-duplicate-map-entry");

        let mut output_drift = diamond_graph();
        let leaf = output_drift.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        leaf.outputs.insert("dev".to_string(), OutputDeclaration {
            path: foreign_output("leaf", "dev"),
            hash: None,
        });
        assert_class(compile_foreign_graph(&output_drift, TARGET_PREFIX), "foreign-compiler-output-name-drift");

        let mut unknown = diamond_graph();
        unknown
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "root")
            .expect("root")
            .args
            .push(format!("{SOURCE_PREFIX}/99999999999999999999999999999999-unknown/bin/tool"));
        assert_class(compile_foreign_graph(&unknown, TARGET_PREFIX), "foreign-compiler-unknown-reference");

        let mut unsupported_builtin = diamond_graph();
        unsupported_builtin.nodes.iter_mut().find(|node| node.node_id == "root").expect("root").builtin =
            "foreign.unsupported".to_string();
        assert_class(
            compile_foreign_graph(&unsupported_builtin, TARGET_PREFIX),
            "foreign-compiler-unsupported-builtin",
        );
    }

    fn diamond_graph() -> ForeignDerivationGraph {
        let leaf = fixed_node("leaf");
        let mut left = plain_node("left", vec![edge("leaf", "out")]);
        left.env.insert("leafPath".to_string(), foreign_output("leaf", "out"));
        left.outputs.insert("dev".to_string(), OutputDeclaration {
            path: foreign_output("left", "dev"),
            hash: None,
        });
        let mut right = plain_node("right", vec![edge("leaf", "out")]);
        right.env.insert("leafPath".to_string(), foreign_output("leaf", "out"));
        let mut root = plain_node("root", vec![edge("left", "out"), edge("left", "dev"), edge("right", "out")]);
        root.env.insert("leftPath".to_string(), format!("{}/bin/tool", foreign_output("left", "out")));
        root.env.insert("leftDevPath".to_string(), format!("{}/include", foreign_output("left", "dev")));
        ForeignDerivationGraph {
            schema: "foreign-derivation-graph-v1".to_string(),
            producer: ProducerSummary {
                kind: "compiler-test".to_string(),
                identity: "compiler-test-producer".to_string(),
                revision: "test-revision".to_string(),
            },
            source_store_prefixes: vec![SOURCE_PREFIX.to_string()],
            target_store_prefix: None,
            root_derivation_ids: vec!["root".to_string()],
            nodes: vec![root, right, leaf, left],
            source_payloads: Vec::new(),
            unsupported_features: Vec::<UnsupportedFeature>::new(),
            frontend_metadata: Vec::<FrontendMetadata>::new(),
            hash_domains: Vec::<HashDomainRecord>::new(),
        }
    }

    fn download_graph() -> ForeignDerivationGraph {
        let mut graph = diamond_graph();
        let leaf = graph.nodes.iter_mut().find(|node| node.node_id == "leaf").expect("leaf");
        leaf.builtin = FOREIGN_DOWNLOAD_BUILTIN.to_string();
        leaf.env.insert("url".to_string(), "https://primary.example/source.tar".to_string());
        leaf.env.insert("mode".to_string(), FETCH_MODE_RECURSIVE.to_string());
        leaf.env.insert("executable".to_string(), "0".to_string());
        graph
    }

    fn add_fetch_payload(
        graph: &mut ForeignDerivationGraph,
        payload_id: &str,
        source_name: &str,
        mirrors: Vec<String>,
    ) {
        graph.source_payloads.push(SourcePayload {
            payload_id: payload_id.to_string(),
            kind: "store-path".to_string(),
            content_ref: foreign_source(source_name),
            embedded_text: None,
            mirrors,
            expected_content_blake3: None,
        });
    }

    fn fixed_node(node_id: &str) -> ForeignDerivationNode {
        let mut node = plain_node(node_id, Vec::new());
        node.fixed_output = Some(FixedOutputMetadata {
            algorithm: "sha256".to_string(),
            digest: EMPTY_HASH.to_string(),
            recursive: true,
        });
        node.builtin = FIXED_OUTPUT_FETCH_BUILTIN.to_string();
        node.outputs.get_mut("out").expect("out output").hash = Some(EMPTY_HASH.to_string());
        node
    }

    fn plain_node(node_id: &str, input_derivations: Vec<InputDerivationEdge>) -> ForeignDerivationNode {
        let output_path = foreign_output(node_id, "out");
        ForeignDerivationNode {
            node_id: node_id.to_string(),
            original_derivation: foreign_derivation(node_id),
            name: node_id.to_string(),
            system: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "true".to_string()],
            env: BTreeMap::from([
                ("name".to_string(), node_id.to_string()),
                ("out".to_string(), output_path.clone()),
                ("system".to_string(), "x86_64-linux".to_string()),
            ]),
            outputs: BTreeMap::from([("out".to_string(), OutputDeclaration {
                path: output_path,
                hash: None,
            })]),
            input_derivations,
            source_refs: Vec::new(),
            fetch_candidates: Vec::new(),
            fixed_output: None,
            builtin: "nix.derivation".to_string(),
            declared_references: Vec::new(),
            sandbox_capabilities: Vec::new(),
            unsupported_features: Vec::new(),
            cache_hints: Vec::<CacheHint>::new(),
        }
    }

    fn edge(node_id: &str, output_name: &str) -> InputDerivationEdge {
        InputDerivationEdge {
            node_id: node_id.to_string(),
            output_name: output_name.to_string(),
        }
    }

    fn foreign_derivation(name: &str) -> String {
        format!("{SOURCE_PREFIX}/11111111111111111111111111111111-{name}.drv")
    }

    fn foreign_output(name: &str, output: &str) -> String {
        format!("{SOURCE_PREFIX}/22222222222222222222222222222222-{name}-{output}")
    }

    fn foreign_source(name: &str) -> String {
        format!("{SOURCE_PREFIX}/33333333333333333333333333333333-{name}")
    }

    fn assert_class<T>(result: Result<T, ImportDiagnostic>, expected: &str) {
        let error = result.err().expect("fixture must be rejected");
        assert_eq!(error.class, expected);
    }
}
