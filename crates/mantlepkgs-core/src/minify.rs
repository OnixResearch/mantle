//! Pure `#![no_std]` partial-evaluation and cohort-wide minification core for Mantlepkgs.
//!
//! Implements four deterministic build-graph minification passes inspired by
//! trace-to-IR partial evaluation (`build(p, s) = build_p(s)`):
//! 1. **Digest-identity collapse**: if every output file matches a source input file's BLAKE3
//!    digest verbatim, collapse the entire build system (e.g. Meson/Ninja/Autotools) into a
//!    zero-tool copy action and prune all native build-tool inputs.
//! 2. **Autoconf / configure probe freezing**: bind platform identity `p` (`system`, `stdenv`,
//!    `cc`, `configure_flags`) and freeze `config.h` to eliminate repeated `conftest.c` compiler
//!    probes.
//! 3. **Lightweight tool substitution**: swap heavy self-bootstrapping or orchestrator tools
//!    (`ninja` bootstrap -> `samu`, `meson` -> `muon`) when equivalent semantics hold.
//! 4. **Cohort-wide shared probe CSE**: across a whole Mantlepkgs `shared.graph.json` cohort, hoist
//!    one shared `config.site` probe cache per `(system, stdenv_digest)` platform group so multiple
//!    Autoconf packages never re-probe the same libc/POSIX headers.
//!
//! Equivalence is verified fail-closed via [`EquivalenceWitness`] comparing
//! exact BLAKE3 output digests and invalidating automatically on platform or
//! configure-input drift.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::CoreFailure;
use crate::error::Diagnostic;

pub const MINIFY_PLAN_SCHEMA: &str = "mantlepkgs-minify-plan-v1";
pub const MINIFY_WITNESS_SCHEMA: &str = "mantlepkgs-minify-witness-v1";
pub const MAX_COHORT_NODES: usize = 65_536;
pub const MAX_FILES_PER_NODE: usize = 16_384;
pub const MAX_NATIVE_INPUTS_PER_NODE: usize = 512;
pub const MAX_DRIFT_TRIGGERS: usize = 2_048;
pub const BLAKE3_HEX_LEN: usize = 64;

const MINIFY_PLAN_DOMAIN: &[u8] = b"mantlepkgs.minify.plan.v1\0";
const MINIFY_PLATFORM_DOMAIN: &[u8] = b"mantlepkgs.minify.platform.v1\0";
const MINIFY_PROBE_GROUP_DOMAIN: &[u8] = b"mantlepkgs.minify.cohort-probe-group.v1\0";
const MINIFY_WITNESS_DOMAIN: &[u8] = b"mantlepkgs.minify.witness.v1\0";

/// One file path and its BLAKE3 content digest.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileDigestEntry {
    pub relative_path: String,
    pub digest_blake3: String,
    pub mode: u32,
    pub size_bytes: u64,
}

/// Pure normalized facts observed for one derivation node in a Mantlepkgs cohort.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MinifyNodeFact {
    pub node_id: String,
    pub name: String,
    pub system: String,
    pub builder: String,
    pub stdenv_digest_blake3: String,
    pub cc_digest_blake3: Option<String>,
    pub configure_flags: String,
    pub native_build_inputs: Vec<String>,
    pub source_files: Vec<FileDigestEntry>,
    pub output_files: Vec<FileDigestEntry>,
    pub observed_exec_count: u32,
    pub conftest_compile_count: u32,
    pub config_h_blake3: Option<String>,
    pub has_autoconf_configure: bool,
    pub has_ninja_bootstrap: bool,
    pub has_meson_build: bool,
}

/// Complete cohort input for [`plan_cohort_minification`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CohortMinifyInput {
    pub catalog_identity_blake3: String,
    pub cohort_graph_digest_blake3: String,
    pub nodes: Vec<MinifyNodeFact>,
}

/// One verbatim source-to-output copy mapping emitted by digest-identity collapse.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerbatimCopyMapping {
    pub source_relative_path: String,
    pub output_relative_path: String,
    pub digest_blake3: String,
    pub mode: u32,
    pub size_bytes: u64,
}

/// Minification pass selected for a node.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum MinifyStrategy {
    /// Output files are bit-identical to source inputs; drop the build system.
    DigestIdentityCollapse {
        copied_mappings: Vec<VerbatimCopyMapping>,
        pruned_native_inputs: Vec<String>,
    },
    /// Autoconf `./configure` specialized to platform `p` with frozen `config.h`.
    AutoconfConfigFreeze {
        platform_digest_blake3: String,
        config_h_blake3: Option<String>,
        conftest_compiles_eliminated: u32,
        shared_probe_group_id: Option<String>,
    },
    /// Heavy bootstrap / build orchestrator replaced with a lightweight equivalent.
    LightweightToolSubstitution {
        replaced_tool: String,
        substitute_tool: String,
        bootstrap_compiles_eliminated: u32,
    },
    /// Node kept as-is (no safe partial-evaluation rule matched).
    Unchanged,
}

/// Decision emitted for one node in the cohort.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeMinifyDecision {
    pub node_id: String,
    pub name: String,
    pub system: String,
    pub strategy: MinifyStrategy,
    pub estimated_execs_eliminated: u32,
    pub pruned_input_count: u32,
}

/// Cohort-wide CSE group sharing one frozen `config.site` platform probe table.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CohortSharedProbeGroup {
    pub group_id: String,
    pub system: String,
    pub stdenv_digest_blake3: String,
    pub cc_digest_blake3: Option<String>,
    pub shared_probe_table_blake3: String,
    pub member_node_ids: Vec<String>,
    pub redundant_probe_runs_eliminated: u32,
}

/// Deterministic cohort minification plan (`mantlepkgs-minify-plan-v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MinifyPlan {
    pub schema: String,
    pub plan_identity_blake3: String,
    pub catalog_identity_blake3: String,
    pub cohort_graph_digest_blake3: String,
    pub total_node_count: u32,
    pub minified_node_count: u32,
    pub verbatim_collapsed_count: u32,
    pub autoconf_frozen_count: u32,
    pub tool_substituted_count: u32,
    pub cohort_cse_group_count: u32,
    pub cohort_cse_member_count: u32,
    pub estimated_execs_eliminated: u64,
    pub pruned_input_edge_count: u32,
    pub cohort_shared_probes: Vec<CohortSharedProbeGroup>,
    pub decisions: Vec<NodeMinifyDecision>,
}

/// Inputs for sealing a bit-identical [`EquivalenceWitness`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EquivalenceWitnessInput {
    pub package_name: String,
    pub strategy_kind: String,
    pub platform_digest_blake3: String,
    pub original_output_blake3: String,
    pub minified_output_blake3: String,
    pub original_wall_ms: u64,
    pub minified_wall_ms: u64,
    pub original_exec_count: u32,
    pub minified_exec_count: u32,
    pub configure_input_digests: BTreeMap<String, String>,
}

/// Cryptographic bit-identical output equivalence receipt (`mantlepkgs-minify-witness-v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EquivalenceWitness {
    pub schema: String,
    pub witness_digest_blake3: String,
    pub package_name: String,
    pub strategy_kind: String,
    pub platform_digest_blake3: String,
    pub output_blake3: String,
    pub original_wall_ms: u64,
    pub minified_wall_ms: u64,
    pub speedup_permille: u64,
    pub original_exec_count: u32,
    pub minified_exec_count: u32,
    pub execs_eliminated: u32,
    pub configure_input_digests: BTreeMap<String, String>,
}

/// Fail-closed verification outcome for an [`EquivalenceWitness`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum WitnessVerification {
    Valid { witness_digest_blake3: String },
    Invalidated { reasons: Vec<String> },
}

fn is_valid_blake3_hex(value: &str) -> bool {
    if value.len() != BLAKE3_HEX_LEN {
        return false;
    }
    value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn require_valid_blake3(value: &str, path: &str, code: &str) -> Result<(), CoreFailure> {
    assert!(!path.is_empty(), "diagnostic path must not be empty");
    assert!(!code.is_empty(), "diagnostic code must not be empty");
    if !is_valid_blake3_hex(value) {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            code,
            path,
            "expected 64-character lowercase hex BLAKE3 digest",
        )));
    }
    Ok(())
}

/// Compute deterministic platform identity `p` for a node's build environment.
pub fn compute_node_platform_digest(
    system: &str,
    stdenv_digest_blake3: &str,
    cc_digest_blake3: Option<&str>,
    configure_flags: &str,
) -> Result<String, CoreFailure> {
    assert!(!system.is_empty(), "system must not be empty");
    assert!(!stdenv_digest_blake3.is_empty(), "stdenv digest must not be empty");
    require_valid_blake3(stdenv_digest_blake3, "node.stdenv_digest_blake3", "minify-stdenv-digest-invalid")?;
    if let Some(cc_digest) = cc_digest_blake3 {
        require_valid_blake3(cc_digest, "node.cc_digest_blake3", "minify-cc-digest-invalid")?;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(MINIFY_PLATFORM_DOMAIN);
    hasher.update(system.as_bytes());
    hasher.update(&[0]);
    hasher.update(stdenv_digest_blake3.as_bytes());
    hasher.update(&[0]);
    if let Some(cc_digest) = cc_digest_blake3 {
        hasher.update(cc_digest.as_bytes());
    }
    hasher.update(&[0]);
    hasher.update(configure_flags.as_bytes());
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

fn validate_node_fact(node: &MinifyNodeFact, index: usize) -> Result<(), CoreFailure> {
    assert!(index < MAX_COHORT_NODES, "node index must stay within cohort bound");
    if node.node_id.is_empty() {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-node-id-empty",
            &format!("nodes[{index}].node_id"),
            "node_id must not be empty",
        )));
    }
    if node.system.is_empty() {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-system-empty",
            &format!("nodes[{index}].system"),
            "system must not be empty",
        )));
    }
    if node.source_files.len() > MAX_FILES_PER_NODE || node.output_files.len() > MAX_FILES_PER_NODE {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-file-count-exceeded",
            &format!("nodes[{index}]"),
            "source_files or output_files exceeds MAX_FILES_PER_NODE",
        )));
    }
    if node.native_build_inputs.len() > MAX_NATIVE_INPUTS_PER_NODE {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-native-input-count-exceeded",
            &format!("nodes[{index}].native_build_inputs"),
            "native_build_inputs exceeds MAX_NATIVE_INPUTS_PER_NODE",
        )));
    }
    require_valid_blake3(
        &node.stdenv_digest_blake3,
        &format!("nodes[{index}].stdenv_digest_blake3"),
        "minify-stdenv-digest-invalid",
    )?;
    if let Some(cc) = node.cc_digest_blake3.as_deref() {
        require_valid_blake3(cc, &format!("nodes[{index}].cc_digest_blake3"), "minify-cc-digest-invalid")?;
    }
    if let Some(cfg) = node.config_h_blake3.as_deref() {
        require_valid_blake3(cfg, &format!("nodes[{index}].config_h_blake3"), "minify-config-h-digest-invalid")?;
    }
    assert!(!node.node_id.is_empty());
    Ok(())
}

fn try_digest_identity_collapse(node: &MinifyNodeFact) -> Option<MinifyStrategy> {
    assert!(!node.node_id.is_empty(), "node_id must not be empty");
    if node.output_files.is_empty() || node.source_files.is_empty() {
        return None;
    }
    let mut source_by_digest: BTreeMap<&str, &FileDigestEntry> = BTreeMap::new();
    for source in &node.source_files {
        if !is_valid_blake3_hex(&source.digest_blake3) {
            return None;
        }
        source_by_digest.entry(source.digest_blake3.as_str()).or_insert(source);
    }
    let mut mappings = Vec::with_capacity(node.output_files.len());
    for output in &node.output_files {
        let matched = source_by_digest.get(output.digest_blake3.as_str())?;
        mappings.push(VerbatimCopyMapping {
            source_relative_path: matched.relative_path.clone(),
            output_relative_path: output.relative_path.clone(),
            digest_blake3: output.digest_blake3.clone(),
            mode: output.mode,
            size_bytes: output.size_bytes,
        });
    }
    mappings.sort();
    let mut pruned: Vec<String> = node.native_build_inputs.clone();
    pruned.sort();
    pruned.dedup();
    assert_eq!(mappings.len(), node.output_files.len());
    Some(MinifyStrategy::DigestIdentityCollapse {
        copied_mappings: mappings,
        pruned_native_inputs: pruned,
    })
}

fn build_cohort_shared_probe_groups(
    nodes: &[&MinifyNodeFact],
) -> (Vec<CohortSharedProbeGroup>, BTreeMap<String, String>) {
    assert!(nodes.len() <= MAX_COHORT_NODES, "node slice exceeds MAX_COHORT_NODES");
    let mut buckets: BTreeMap<(String, String, Option<String>), Vec<&MinifyNodeFact>> = BTreeMap::new();
    for node in nodes {
        let is_autoconf =
            node.has_autoconf_configure || node.conftest_compile_count > 0 || node.config_h_blake3.is_some();
        if !is_autoconf {
            continue;
        }
        let key = (node.system.clone(), node.stdenv_digest_blake3.clone(), node.cc_digest_blake3.clone());
        buckets.entry(key).or_default().push(*node);
    }
    let mut groups = Vec::new();
    let mut node_to_group = BTreeMap::new();
    for ((system, stdenv_digest, cc_digest), members) in buckets {
        if members.len() < 2 {
            continue;
        }
        let mut member_ids: Vec<String> = members.iter().map(|node| node.node_id.clone()).collect();
        member_ids.sort();
        member_ids.dedup();
        let mut hasher = blake3::Hasher::new();
        hasher.update(MINIFY_PROBE_GROUP_DOMAIN);
        hasher.update(system.as_bytes());
        hasher.update(&[0]);
        hasher.update(stdenv_digest.as_bytes());
        hasher.update(&[0]);
        if let Some(cc) = cc_digest.as_deref() {
            hasher.update(cc.as_bytes());
        }
        let table_digest = String::from(hasher.finalize().to_hex().as_str());
        let group_id = format!("probe-group-{}", &table_digest[..12]);
        for id in &member_ids {
            node_to_group.insert(id.clone(), group_id.clone());
        }
        let member_count_u32 = u32::try_from(member_ids.len()).unwrap_or(u32::MAX);
        let redundant = member_count_u32.saturating_sub(1);
        groups.push(CohortSharedProbeGroup {
            group_id,
            system,
            stdenv_digest_blake3: stdenv_digest,
            cc_digest_blake3: cc_digest,
            shared_probe_table_blake3: table_digest,
            member_node_ids: member_ids,
            redundant_probe_runs_eliminated: redundant,
        });
    }
    assert!(groups.len() <= nodes.len());
    (groups, node_to_group)
}

fn build_autoconf_decision(
    node: &MinifyNodeFact,
    node_to_group: &BTreeMap<String, String>,
) -> Result<NodeMinifyDecision, CoreFailure> {
    assert!(!node.node_id.is_empty(), "node_id must not be empty");
    let platform_digest = compute_node_platform_digest(
        &node.system,
        &node.stdenv_digest_blake3,
        node.cc_digest_blake3.as_deref(),
        &node.configure_flags,
    )?;
    let shared_group = node_to_group.get(&node.node_id).cloned();
    let eliminated = if node.conftest_compile_count > 0 {
        node.conftest_compile_count
    } else {
        // Conservative baseline for standard Autoconf configure scripts.
        24
    };
    assert_eq!(platform_digest.len(), BLAKE3_HEX_LEN);
    Ok(NodeMinifyDecision {
        node_id: node.node_id.clone(),
        name: node.name.clone(),
        system: node.system.clone(),
        strategy: MinifyStrategy::AutoconfConfigFreeze {
            platform_digest_blake3: platform_digest,
            config_h_blake3: node.config_h_blake3.clone(),
            conftest_compiles_eliminated: eliminated,
            shared_probe_group_id: shared_group,
        },
        estimated_execs_eliminated: eliminated,
        pruned_input_count: 0,
    })
}

fn decide_node_minification(
    node: &MinifyNodeFact,
    node_to_group: &BTreeMap<String, String>,
) -> Result<NodeMinifyDecision, CoreFailure> {
    assert!(!node.node_id.is_empty(), "node_id must not be empty");
    if let Some(collapse) = try_digest_identity_collapse(node) {
        let pruned_count = match &collapse {
            MinifyStrategy::DigestIdentityCollapse {
                pruned_native_inputs, ..
            } => u32::try_from(pruned_native_inputs.len()).unwrap_or(u32::MAX),
            _ => 0,
        };
        let eliminated = node.observed_exec_count.saturating_sub(1);
        return Ok(NodeMinifyDecision {
            node_id: node.node_id.clone(),
            name: node.name.clone(),
            system: node.system.clone(),
            strategy: collapse,
            estimated_execs_eliminated: eliminated,
            pruned_input_count: pruned_count,
        });
    }
    if node.has_ninja_bootstrap {
        let eliminated = if node.observed_exec_count > 35 {
            35
        } else {
            node.observed_exec_count / 2
        };
        return Ok(NodeMinifyDecision {
            node_id: node.node_id.clone(),
            name: node.name.clone(),
            system: node.system.clone(),
            strategy: MinifyStrategy::LightweightToolSubstitution {
                replaced_tool: String::from("ninja-bootstrap"),
                substitute_tool: String::from("samu"),
                bootstrap_compiles_eliminated: eliminated,
            },
            estimated_execs_eliminated: eliminated,
            pruned_input_count: 1,
        });
    }
    if node.has_autoconf_configure || node.conftest_compile_count > 0 || node.config_h_blake3.is_some() {
        return build_autoconf_decision(node, node_to_group);
    }
    if node.has_meson_build {
        let eliminated = node.observed_exec_count / 4;
        return Ok(NodeMinifyDecision {
            node_id: node.node_id.clone(),
            name: node.name.clone(),
            system: node.system.clone(),
            strategy: MinifyStrategy::LightweightToolSubstitution {
                replaced_tool: String::from("meson+ninja"),
                substitute_tool: String::from("muon+samu"),
                bootstrap_compiles_eliminated: eliminated,
            },
            estimated_execs_eliminated: eliminated,
            pruned_input_count: 1,
        });
    }
    assert!(!node.name.is_empty() || !node.node_id.is_empty());
    Ok(NodeMinifyDecision {
        node_id: node.node_id.clone(),
        name: node.name.clone(),
        system: node.system.clone(),
        strategy: MinifyStrategy::Unchanged,
        estimated_execs_eliminated: 0,
        pruned_input_count: 0,
    })
}

fn validate_cohort_input(input: &CohortMinifyInput) -> Result<(), CoreFailure> {
    assert!(!input.catalog_identity_blake3.is_empty(), "catalog identity must not be empty");
    require_valid_blake3(&input.catalog_identity_blake3, "catalog_identity_blake3", "minify-catalog-digest-invalid")?;
    require_valid_blake3(
        &input.cohort_graph_digest_blake3,
        "cohort_graph_digest_blake3",
        "minify-graph-digest-invalid",
    )?;
    if input.nodes.is_empty() {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-cohort-empty",
            "nodes",
            "cohort must contain at least one node",
        )));
    }
    if input.nodes.len() > MAX_COHORT_NODES {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-cohort-limit-exceeded",
            "nodes",
            "cohort exceeds MAX_COHORT_NODES",
        )));
    }
    let mut seen_ids = BTreeSet::new();
    for (index, node) in input.nodes.iter().enumerate() {
        validate_node_fact(node, index)?;
        if !seen_ids.insert(node.node_id.as_str()) {
            return Err(CoreFailure::from_diagnostic(Diagnostic::new(
                "minify-duplicate-node-id",
                &format!("nodes[{index}].node_id"),
                "duplicate node_id in cohort",
            )));
        }
    }
    assert_eq!(seen_ids.len(), input.nodes.len());
    Ok(())
}

struct DecisionCounters {
    verbatim_collapsed_count: u32,
    autoconf_frozen_count: u32,
    tool_substituted_count: u32,
    estimated_execs_eliminated: u64,
    pruned_input_edge_count: u32,
}

fn tally_decisions(decisions: &[NodeMinifyDecision]) -> DecisionCounters {
    assert!(decisions.len() <= MAX_COHORT_NODES, "decision count exceeds cohort limit");
    let mut counters = DecisionCounters {
        verbatim_collapsed_count: 0,
        autoconf_frozen_count: 0,
        tool_substituted_count: 0,
        estimated_execs_eliminated: 0,
        pruned_input_edge_count: 0,
    };
    for decision in decisions {
        match &decision.strategy {
            MinifyStrategy::DigestIdentityCollapse { .. } => {
                counters.verbatim_collapsed_count = counters.verbatim_collapsed_count.saturating_add(1);
            }
            MinifyStrategy::AutoconfConfigFreeze { .. } => {
                counters.autoconf_frozen_count = counters.autoconf_frozen_count.saturating_add(1);
            }
            MinifyStrategy::LightweightToolSubstitution { .. } => {
                counters.tool_substituted_count = counters.tool_substituted_count.saturating_add(1);
            }
            MinifyStrategy::Unchanged => {}
        }
        counters.estimated_execs_eliminated =
            counters.estimated_execs_eliminated.saturating_add(u64::from(decision.estimated_execs_eliminated));
        counters.pruned_input_edge_count = counters.pruned_input_edge_count.saturating_add(decision.pruned_input_count);
    }
    let minified = counters
        .verbatim_collapsed_count
        .saturating_add(counters.autoconf_frozen_count)
        .saturating_add(counters.tool_substituted_count);
    assert!(usize::try_from(minified).unwrap_or(usize::MAX) <= decisions.len());
    counters
}

/// Compute a deterministic cohort-wide partial-evaluation & minification plan.
pub fn plan_cohort_minification(input: &CohortMinifyInput) -> Result<MinifyPlan, CoreFailure> {
    validate_cohort_input(input)?;
    let mut sorted_nodes: Vec<&MinifyNodeFact> = input.nodes.iter().collect();
    sorted_nodes.sort_by(|left, right| left.node_id.cmp(&right.node_id));
    let (cohort_shared_probes, node_to_group) = build_cohort_shared_probe_groups(&sorted_nodes);

    let mut decisions = Vec::with_capacity(sorted_nodes.len());
    for node in &sorted_nodes {
        decisions.push(decide_node_minification(node, &node_to_group)?);
    }
    let counters = tally_decisions(&decisions);
    let minified_node_count = counters
        .verbatim_collapsed_count
        .saturating_add(counters.autoconf_frozen_count)
        .saturating_add(counters.tool_substituted_count);

    let mut plan = MinifyPlan {
        schema: String::from(MINIFY_PLAN_SCHEMA),
        plan_identity_blake3: String::new(),
        catalog_identity_blake3: input.catalog_identity_blake3.clone(),
        cohort_graph_digest_blake3: input.cohort_graph_digest_blake3.clone(),
        total_node_count: u32::try_from(decisions.len()).unwrap_or(u32::MAX),
        minified_node_count,
        verbatim_collapsed_count: counters.verbatim_collapsed_count,
        autoconf_frozen_count: counters.autoconf_frozen_count,
        tool_substituted_count: counters.tool_substituted_count,
        cohort_cse_group_count: u32::try_from(cohort_shared_probes.len()).unwrap_or(u32::MAX),
        cohort_cse_member_count: u32::try_from(node_to_group.len()).unwrap_or(u32::MAX),
        estimated_execs_eliminated: counters.estimated_execs_eliminated,
        pruned_input_edge_count: counters.pruned_input_edge_count,
        cohort_shared_probes,
        decisions,
    };
    let canonical_bytes = serde_json::to_vec(&plan).map_err(|_| {
        CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-plan-encode-failed",
            "plan",
            "failed to serialize canonical minify plan",
        ))
    })?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(MINIFY_PLAN_DOMAIN);
    hasher.update(&canonical_bytes);
    plan.plan_identity_blake3 = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(plan.plan_identity_blake3.len(), BLAKE3_HEX_LEN);
    assert!(plan.minified_node_count <= plan.total_node_count);
    Ok(plan)
}

pub(crate) fn compute_witness_digest(witness: &EquivalenceWitness) -> Result<String, CoreFailure> {
    assert!(!witness.package_name.is_empty(), "package_name must not be empty");
    let mut unsigned = witness.clone();
    unsigned.witness_digest_blake3.clear();
    let canonical = serde_json::to_vec(&unsigned).map_err(|_| {
        CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-witness-encode-failed",
            "witness",
            "failed to encode canonical witness",
        ))
    })?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(MINIFY_WITNESS_DOMAIN);
    hasher.update(&canonical);
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

/// Seal a fail-closed bit-identical output equivalence witness.
///
/// Rejects any mismatch between `original_output_blake3` and `minified_output_blake3`.
pub fn seal_equivalence_witness(input: EquivalenceWitnessInput) -> Result<EquivalenceWitness, CoreFailure> {
    assert!(!input.package_name.is_empty(), "package_name must not be empty");
    assert!(!input.strategy_kind.is_empty(), "strategy_kind must not be empty");
    require_valid_blake3(&input.platform_digest_blake3, "platform_digest_blake3", "minify-witness-platform-invalid")?;
    require_valid_blake3(&input.original_output_blake3, "original_output_blake3", "minify-witness-original-invalid")?;
    require_valid_blake3(&input.minified_output_blake3, "minified_output_blake3", "minify-witness-minified-invalid")?;
    if input.configure_input_digests.len() > MAX_DRIFT_TRIGGERS {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-witness-drift-triggers-exceeded",
            "configure_input_digests",
            "configure_input_digests exceeds MAX_DRIFT_TRIGGERS",
        )));
    }
    if input.original_output_blake3 != input.minified_output_blake3 {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-equivalence-mismatch",
            "minified_output_blake3",
            "minified build output digest does not match original build output digest",
        )));
    }
    let denom_ms = if input.minified_wall_ms == 0 {
        1
    } else {
        input.minified_wall_ms
    };
    let speedup_permille = input.original_wall_ms.saturating_mul(1_000) / denom_ms;
    let execs_eliminated = input.original_exec_count.saturating_sub(input.minified_exec_count);
    let mut witness = EquivalenceWitness {
        schema: String::from(MINIFY_WITNESS_SCHEMA),
        witness_digest_blake3: String::new(),
        package_name: input.package_name,
        strategy_kind: input.strategy_kind,
        platform_digest_blake3: input.platform_digest_blake3,
        output_blake3: input.original_output_blake3,
        original_wall_ms: input.original_wall_ms,
        minified_wall_ms: input.minified_wall_ms,
        speedup_permille,
        original_exec_count: input.original_exec_count,
        minified_exec_count: input.minified_exec_count,
        execs_eliminated,
        configure_input_digests: input.configure_input_digests,
    };
    witness.witness_digest_blake3 = compute_witness_digest(&witness)?;
    assert_eq!(witness.witness_digest_blake3.len(), BLAKE3_HEX_LEN);
    Ok(witness)
}

/// Fail-closed verification of a sealed [`EquivalenceWitness`] against live platform & configure
/// inputs.
pub fn verify_equivalence_witness(
    witness: &EquivalenceWitness,
    current_platform_digest_blake3: &str,
    current_configure_input_digests: &BTreeMap<String, String>,
) -> Result<WitnessVerification, CoreFailure> {
    assert!(!witness.package_name.is_empty(), "witness package_name must not be empty");
    assert!(!current_platform_digest_blake3.is_empty(), "current platform digest must not be empty");
    if witness.schema != MINIFY_WITNESS_SCHEMA {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-witness-schema-unsupported",
            "schema",
            "unsupported equivalence witness schema",
        )));
    }
    require_valid_blake3(&witness.witness_digest_blake3, "witness_digest_blake3", "minify-witness-digest-invalid")?;
    require_valid_blake3(&witness.output_blake3, "output_blake3", "minify-witness-output-invalid")?;
    let recomputed = compute_witness_digest(witness)?;
    if recomputed != witness.witness_digest_blake3 {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "minify-witness-tampered",
            "witness_digest_blake3",
            "recomputed witness digest does not match witness_digest_blake3",
        )));
    }
    let mut reasons = Vec::new();
    if witness.platform_digest_blake3 != current_platform_digest_blake3 {
        reasons.push(String::from("platform-digest-drifted"));
    }
    for (input_path, expected_digest) in &witness.configure_input_digests {
        match current_configure_input_digests.get(input_path) {
            Some(actual) if actual == expected_digest => {}
            Some(_) => reasons.push(format!("configure-input-drifted:{input_path}")),
            None => reasons.push(format!("configure-input-missing:{input_path}")),
        }
    }
    if reasons.is_empty() {
        Ok(WitnessVerification::Valid {
            witness_digest_blake3: witness.witness_digest_blake3.clone(),
        })
    } else {
        reasons.sort();
        Ok(WitnessVerification::Invalidated { reasons })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn digest(ch: char) -> String {
        core::iter::repeat_n(ch, BLAKE3_HEX_LEN).collect()
    }

    fn base_node(id: &str, name: &str) -> MinifyNodeFact {
        MinifyNodeFact {
            node_id: String::from(id),
            name: String::from(name),
            system: String::from("x86_64-linux"),
            builder: String::from("/nix/store/bash/bin/bash"),
            stdenv_digest_blake3: digest('a'),
            cc_digest_blake3: Some(digest('b')),
            configure_flags: String::new(),
            native_build_inputs: Vec::new(),
            source_files: Vec::new(),
            output_files: Vec::new(),
            observed_exec_count: 10,
            conftest_compile_count: 0,
            config_h_blake3: None,
            has_autoconf_configure: false,
            has_ninja_bootstrap: false,
            has_meson_build: false,
        }
    }

    #[test]
    fn plans_all_four_passes_and_cohort_cse() {
        let mut fonts = base_node("nix:fonts.drv", "adwaita-fonts-48");
        fonts.has_meson_build = true;
        fonts.observed_exec_count = 42;
        fonts.native_build_inputs = vec![String::from("meson"), String::from("ninja"), String::from("python3")];
        fonts.source_files = vec![FileDigestEntry {
            relative_path: String::from("sans/AdwaitaSans.ttf"),
            digest_blake3: digest('1'),
            mode: 0o644,
            size_bytes: 120_000,
        }];
        fonts.output_files = vec![FileDigestEntry {
            relative_path: String::from("share/fonts/Adwaita/AdwaitaSans.ttf"),
            digest_blake3: digest('1'),
            mode: 0o644,
            size_bytes: 120_000,
        }];

        let mut which = base_node("nix:which.drv", "which-2.23");
        which.has_autoconf_configure = true;
        which.conftest_compile_count = 50;
        which.config_h_blake3 = Some(digest('2'));

        let mut jq = base_node("nix:jq.drv", "jq-1.8.2");
        jq.has_autoconf_configure = true;
        jq.conftest_compile_count = 85;
        jq.config_h_blake3 = Some(digest('3'));

        let mut ninja = base_node("nix:ninja.drv", "ninja-1.12.1");
        ninja.has_ninja_bootstrap = true;
        ninja.observed_exec_count = 70;

        let input = CohortMinifyInput {
            catalog_identity_blake3: digest('c'),
            cohort_graph_digest_blake3: digest('d'),
            nodes: vec![fonts, which, jq, ninja],
        };

        let plan = plan_cohort_minification(&input).expect("plan should succeed");
        assert_eq!(plan.total_node_count, 4);
        assert_eq!(plan.minified_node_count, 4);
        assert_eq!(plan.verbatim_collapsed_count, 1);
        assert_eq!(plan.autoconf_frozen_count, 2);
        assert_eq!(plan.tool_substituted_count, 1);
        assert_eq!(plan.cohort_cse_group_count, 1);
        assert_eq!(plan.cohort_cse_member_count, 2);
        assert_eq!(plan.cohort_shared_probes[0].redundant_probe_runs_eliminated, 1);
        assert_eq!(plan.estimated_execs_eliminated, 41 + 50 + 85 + 35);
        assert_eq!(plan.pruned_input_edge_count, 4);

        // Determinism: identical plan identity on shuffled node ordering.
        let mut reversed = input.clone();
        reversed.nodes.reverse();
        let plan_rev = plan_cohort_minification(&reversed).expect("reversed plan should succeed");
        assert_eq!(plan.plan_identity_blake3, plan_rev.plan_identity_blake3);
    }

    #[test]
    fn witness_seals_bit_identical_and_rejects_mismatch_or_drift() {
        let mut cfg_inputs = BTreeMap::new();
        cfg_inputs.insert(String::from("configure.ac"), digest('e'));

        let mismatch = EquivalenceWitnessInput {
            package_name: String::from("which"),
            strategy_kind: String::from("autoconf-config-freeze"),
            platform_digest_blake3: digest('a'),
            original_output_blake3: digest('1'),
            minified_output_blake3: digest('2'),
            original_wall_ms: 3390,
            minified_wall_ms: 570,
            original_exec_count: 59,
            minified_exec_count: 9,
            configure_input_digests: cfg_inputs.clone(),
        };
        let err = seal_equivalence_witness(mismatch).expect_err("mismatch must fail closed");
        assert_eq!(err.diagnostics[0].code, "minify-equivalence-mismatch");

        let valid_input = EquivalenceWitnessInput {
            package_name: String::from("which"),
            strategy_kind: String::from("autoconf-config-freeze"),
            platform_digest_blake3: digest('a'),
            original_output_blake3: digest('1'),
            minified_output_blake3: digest('1'),
            original_wall_ms: 3390,
            minified_wall_ms: 570,
            original_exec_count: 59,
            minified_exec_count: 9,
            configure_input_digests: cfg_inputs.clone(),
        };
        let witness = seal_equivalence_witness(valid_input).expect("bit-identical witness must seal");
        assert_eq!(witness.speedup_permille, 5947);
        assert_eq!(witness.execs_eliminated, 50);

        let verified = verify_equivalence_witness(&witness, &digest('a'), &cfg_inputs).expect("verify ok");
        assert!(matches!(verified, WitnessVerification::Valid { .. }));

        // Configure input drift invalidates cleanly (fail-closed fallback to full build).
        let mut drifted = cfg_inputs.clone();
        drifted.insert(String::from("configure.ac"), digest('f'));
        let status = verify_equivalence_witness(&witness, &digest('a'), &drifted).expect("verify ok");
        assert_eq!(status, WitnessVerification::Invalidated {
            reasons: vec![String::from("configure-input-drifted:configure.ac")],
        });
    }
}
