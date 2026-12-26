// r[impl foreign_derivation_import.executable_plan]

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crunch_build::EXECUTION_PROFILE_BINDING_ENV;
use crunch_build::ExecutionProfile;
#[cfg(test)]
use crunch_build::foreign_profile_for_producer;
use data_encoding::HEXLOWER;
use nix_compat::derivation::Derivation;
use nix_compat::store_path::StorePath;
use serde::Deserialize;
use serde::Serialize;

use crate::foreign_derivation_import::ForeignDerivationGraph;
use crate::foreign_derivation_import::ForeignDerivationNode;
use crate::foreign_derivation_import::ImportDiagnostic;
use crate::foreign_derivation_import::ImportReceipt;
use crate::foreign_derivation_import::MAX_GRAPH_NODES;
use crate::foreign_derivation_import::MAX_SANDBOX_CAPABILITIES;
use crate::foreign_derivation_import::NIX_BASE32_ALPHABET;
use crate::foreign_derivation_import::NIX_STORE_BASENAME_HASH_CHARS;
use crate::foreign_derivation_import::PRESERVE_CACHE_PATHS_MODE;
use crate::foreign_derivation_import::PackageIndex;
use crate::foreign_derivation_import::PackageIndexEntry;
use crate::foreign_derivation_import::SandboxAuditEvent;
use crate::foreign_derivation_import::SubstitutionAuditEvent;
use crate::foreign_derivation_import::TranslationPolicy;
use crate::foreign_derivation_import::foreign_import_non_claims;
use crate::foreign_derivation_import::translate_foreign_graph;
use crate::foreign_graph_compiler::CompiledDigestFact;
use crate::foreign_graph_compiler::CompiledForeignBuiltin;
use crate::foreign_graph_compiler::CompiledForeignGraph;
use crate::foreign_graph_compiler::CompiledForeignUnit;
use crate::foreign_graph_compiler::CompiledSourceRequirement;
use crate::foreign_graph_compiler::ExactForeignPathMaps;
use crate::foreign_graph_compiler::compile_foreign_graph_with_profile_and_output_mode;
use crate::foreign_graph_compiler::validate_digest_facts;

const EXECUTABLE_PLAN_SCHEMA: &str = "mantle-foreign-executable-plan-v1";
const PLAN_DIGEST_DOMAIN: &str = "mantle-plan";
const BLAKE3_ALGORITHM: &str = "blake3";
const PLAN_IDENTITY_ROLE: &str = "foreign-executable-plan";
const TARGET_HDM_ROLE: &str = "target-hash-derivation-modulo";
const TARGET_ATERM_ROLE: &str = "target-derivation-aterm";
const FIXED_OUTPUT_CONTENT_ROLE: &str = "fixed-output-content";
const FOREIGN_DIGEST_DOMAIN: &str = "foreign-compatible";
const SCHEDULER_PROFILE: &str = "mantle-native-scheduler-v1";
const FETCH_PROFILE: &str = "mantle-bounded-fetch-v1";
const STORE_PROFILE: &str = "mantle-store-admission-v1";
const SANDBOX_CLASSIFICATION: &str = "approved-compatibility-capability";
const SUBSTITUTION_CLASSIFICATION: &str = "cache-hint-policy-data-store-admission-required";
#[cfg(test)]
const BLAKE3_HEX_CHARS: usize = 64;
/// One `sandbox-capability-declared` diagnostic can be emitted per declared node capability, so a
/// maximum-size admitted graph (node bound times the per-node capability bound) must fit.
const MAX_PLAN_DIAGNOSTICS: usize = MAX_GRAPH_NODES.saturating_mul(MAX_SANDBOX_CAPABILITIES);
const MAX_PLAN_NON_CLAIMS: usize = 32;
const MAX_PLAN_FETCH_CANDIDATES: usize = 16;
const BLAKE3_BYTES: usize = 32;
const NIX_STORE_PREFIX: &str = "/nix/store";
const SOURCE_STORE_LITERAL_SENTINEL: &str = "__MANTLE_SOURCE_STORE_LITERAL_V1__";
pub(crate) const CACHE_ONLY_PRESERVE_ROUTE: &str = "cache-only-preserve-v1";
pub(crate) const CACHE_INPUTS_BUILD_ROOTS_ROUTE: &str = "cache-inputs-build-roots-v1";
pub(crate) const CACHE_INPUTS_BUILD_OR_REUSE_ROUTE: &str = "cache-inputs-build-roots-v2";
pub(crate) const REUSE_NON_CLAIM: &str = "a reused root is not re-executed; reuse preserves an earlier Mantle build";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ForeignExecutablePlan {
    pub(crate) schema: String,
    pub(crate) plan_identity: CompiledDigestFact,
    pub(crate) accepted_import: AcceptedImportIdentity,
    #[serde(rename = "roots")]
    pub(crate) selected_roots: Vec<ExecutableSelectedRoot>,
    pub(crate) target_store_prefix: String,
    #[serde(default = "absent_realization_route", skip_serializing_if = "Option::is_none")]
    pub(crate) realization_route: Option<String>,
    pub(crate) native_units: Vec<ExecutableNativeUnit>,
    pub(crate) exact_path_maps: ExactForeignPathMaps,
    pub(crate) source_requirements: Vec<CompiledSourceRequirement>,
    pub(crate) execution_profiles: ExecutionProfileReferences,
    pub(crate) diagnostics: Vec<ImportDiagnostic>,
    pub(crate) sandbox_audit: Vec<SandboxAuditEvent>,
    pub(crate) substitution_audit: Vec<SubstitutionAuditEvent>,
    pub(crate) forbidden_process_invocations: Vec<String>,
    pub(crate) non_claims: Vec<String>,
}

fn absent_realization_route() -> Option<String> {
    None
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct AcceptedImportIdentity {
    pub(crate) receipt_schema: String,
    pub(crate) receipt_digest_blake3: String,
    pub(crate) producer_identity: String,
    pub(crate) raw_graph_digest_blake3: String,
    pub(crate) translation_policy_digest_blake3: String,
    pub(crate) translated_graph_digest_blake3: String,
    pub(crate) package_index_digest_blake3: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ExecutableSelectedRoot {
    pub(crate) package_name: String,
    pub(crate) system: String,
    pub(crate) node_id: String,
    pub(crate) foreign_derivation: String,
    pub(crate) target_derivation: String,
    pub(crate) target_outputs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ExecutableNativeUnit {
    pub(crate) sequence: usize,
    pub(crate) node_id: String,
    pub(crate) foreign_derivation: String,
    pub(crate) target_derivation: String,
    pub(crate) hdm_blake3: String,
    pub(crate) derivation_aterm: String,
    pub(crate) builder: String,
    pub(crate) system: String,
    pub(crate) arguments: Vec<String>,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) foreign_outputs: BTreeMap<String, String>,
    pub(crate) outputs: BTreeMap<String, String>,
    pub(crate) input_derivations: BTreeMap<String, Vec<String>>,
    pub(crate) input_sources: Vec<String>,
    pub(crate) execution_profile_id: String,
    pub(crate) execution_profile_digest_blake3: String,
    pub(crate) builtin: CompiledForeignBuiltin,
    pub(crate) digest_facts: Vec<CompiledDigestFact>,
    pub(crate) declared_references: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ExecutionProfileReferences {
    pub(crate) scheduler: String,
    pub(crate) fetch: String,
    pub(crate) store_admission: String,
    pub(crate) fetch_cache_policy_digest_blake3: String,
    pub(crate) sandbox_policy_digest_blake3: String,
}

#[derive(Serialize)]
struct PlanIdentityMaterial<'a> {
    schema: &'a str,
    accepted_import: &'a AcceptedImportIdentity,
    selected_roots: &'a [ExecutableSelectedRoot],
    target_store_prefix: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    realization_route: Option<&'a str>,
    native_units: &'a [ExecutableNativeUnit],
    exact_path_maps: &'a ExactForeignPathMaps,
    source_requirements: &'a [CompiledSourceRequirement],
    execution_profiles: &'a ExecutionProfileReferences,
    diagnostics: &'a [ImportDiagnostic],
    sandbox_audit: &'a [SandboxAuditEvent],
    substitution_audit: &'a [SubstitutionAuditEvent],
    forbidden_process_invocations: &'a [String],
    non_claims: &'a [String],
}

pub(crate) struct ForeignExecutablePlanCompileRequest<'a> {
    pub(crate) graph: &'a ForeignDerivationGraph,
    pub(crate) package_index: &'a PackageIndex,
    pub(crate) policy: &'a TranslationPolicy,
    pub(crate) package: &'a str,
    pub(crate) system: &'a str,
    pub(crate) execution_profile: &'a ExecutionProfile,
    pub(crate) requested_route: Option<&'a str>,
}

#[cfg(test)]
pub(crate) fn compile_foreign_executable_plan(
    graph: &ForeignDerivationGraph,
    package_index: &PackageIndex,
    policy: &TranslationPolicy,
    package: &str,
    system: &str,
) -> Result<(ForeignExecutablePlan, ImportReceipt), ImportDiagnostic> {
    let execution_profile = foreign_profile_for_producer(&graph.producer.kind);
    compile_foreign_executable_plan_with_profile(&ForeignExecutablePlanCompileRequest {
        graph,
        package_index,
        policy,
        package,
        system,
        execution_profile: &execution_profile,
        requested_route: None,
    })
}

pub(crate) fn compile_foreign_executable_plan_with_profile(
    request: &ForeignExecutablePlanCompileRequest<'_>,
) -> Result<(ForeignExecutablePlan, ImportReceipt), ImportDiagnostic> {
    compile_foreign_executable_plan_with_profile_and_route(request)
}

pub(crate) fn compile_foreign_executable_plan_with_profile_and_route(
    request: &ForeignExecutablePlanCompileRequest<'_>,
) -> Result<(ForeignExecutablePlan, ImportReceipt), ImportDiagnostic> {
    let ForeignExecutablePlanCompileRequest {
        graph,
        package_index,
        policy,
        package,
        system,
        execution_profile,
        requested_route,
    } = *request;
    let (_translated, receipt) = translate_foreign_graph(graph, Some(package_index), policy)?;
    let selected_entry = select_package_entry(package_index, package, system)?;
    if !graph.root_derivation_ids.contains(&selected_entry.root_derivation_id) {
        return Err(plan_diagnostic(
            "foreign-plan-selection-not-root",
            None,
            "selected package index entry is not a declared graph root",
        ));
    }
    let compiled = compile_foreign_graph_with_profile_and_output_mode(
        graph,
        &policy.target_prefix,
        execution_profile,
        &policy.output_path_recompute_mode,
    )?;
    let accepted_import = accepted_import_identity(&receipt)?;
    let selected_roots = executable_roots(graph, package_index, selected_entry, &compiled)?;
    let native_units = collect_executable_native_units(graph, &compiled)?;
    let execution_profiles = ExecutionProfileReferences {
        scheduler: SCHEDULER_PROFILE.to_string(),
        fetch: FETCH_PROFILE.to_string(),
        store_admission: STORE_PROFILE.to_string(),
        fetch_cache_policy_digest_blake3: receipt.fetch_cache_policy_digest.clone(),
        sandbox_policy_digest_blake3: receipt.sandbox_policy_digest.clone(),
    };
    let diagnostics = receipt.diagnostics.clone();
    let sandbox_audit = sandbox_audit(graph, &compiled.dependency_order);
    let substitution_audit = substitution_audit(graph, &compiled.dependency_order);
    let realization_route = resolve_realization_route(policy, requested_route)?;
    let non_claims = executable_plan_non_claims(realization_route.as_deref());
    let mut plan = ForeignExecutablePlan {
        schema: EXECUTABLE_PLAN_SCHEMA.to_string(),
        plan_identity: CompiledDigestFact {
            domain: PLAN_DIGEST_DOMAIN.to_string(),
            algorithm: BLAKE3_ALGORITHM.to_string(),
            role: PLAN_IDENTITY_ROLE.to_string(),
            value: String::new(),
        },
        accepted_import,
        selected_roots,
        target_store_prefix: compiled.target_store_prefix,
        realization_route,
        native_units,
        exact_path_maps: compiled.path_maps,
        source_requirements: compiled.source_requirements,
        execution_profiles,
        diagnostics,
        sandbox_audit,
        substitution_audit,
        forbidden_process_invocations: Vec::new(),
        non_claims,
    };
    plan.plan_identity.value = plan_identity_digest(&plan)?;
    validate_foreign_executable_plan(&plan)?;
    debug_assert!(!plan.selected_roots.is_empty());
    debug_assert!(!plan.native_units.is_empty());
    Ok((plan, receipt))
}

fn collect_executable_native_units(
    graph: &ForeignDerivationGraph,
    compiled: &crate::foreign_graph_compiler::CompiledForeignGraph,
) -> Result<Vec<ExecutableNativeUnit>, ImportDiagnostic> {
    let nodes = graph.nodes.iter().map(|node| (node.node_id.as_str(), node)).collect::<BTreeMap<_, _>>();
    compiled
        .units
        .iter()
        .enumerate()
        .map(|(sequence, unit)| {
            let node = nodes.get(unit.node_id.as_str()).copied().ok_or_else(|| {
                plan_diagnostic(
                    "foreign-plan-unit-node-missing",
                    Some(&unit.node_id),
                    "compiled unit has no accepted graph node",
                )
            })?;
            executable_unit(sequence, unit, node, &compiled.target_store_prefix)
        })
        .collect()
}

pub(crate) fn validate_foreign_executable_plan(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    validate_plan_header(plan)?;
    validate_plan_identity(plan)?;
    validate_plan_profiles(plan)?;
    validate_plan_route(plan)?;
    validate_plan_units(plan)?;
    validate_plan_roots(plan)?;
    validate_plan_sources(plan)?;
    validate_plan_claim_boundary(plan)?;
    debug_assert_eq!(plan.schema, EXECUTABLE_PLAN_SCHEMA);
    debug_assert!(!plan.selected_roots.is_empty());
    Ok(())
}

fn accepted_import_identity(receipt: &ImportReceipt) -> Result<AcceptedImportIdentity, ImportDiagnostic> {
    let package_index_digest = receipt.package_index_digest.clone().ok_or_else(|| {
        plan_diagnostic(
            "foreign-plan-package-index-identity-missing",
            None,
            "accepted import receipt has no package index digest",
        )
    })?;
    Ok(AcceptedImportIdentity {
        receipt_schema: receipt.schema.clone(),
        receipt_digest_blake3: canonical_blake3(receipt, "receipt")?,
        producer_identity: receipt.producer_identity.clone(),
        raw_graph_digest_blake3: receipt.raw_graph_digest.clone(),
        translation_policy_digest_blake3: receipt.translation_policy_digest.clone(),
        translated_graph_digest_blake3: receipt.translated_graph_digest.clone(),
        package_index_digest_blake3: package_index_digest,
    })
}

fn select_package_entry<'a>(
    package_index: &'a PackageIndex,
    package: &str,
    system: &str,
) -> Result<&'a PackageIndexEntry, ImportDiagnostic> {
    let matches = package_index
        .entries
        .iter()
        .filter(|entry| entry.system == system)
        .filter(|entry| entry.name == package || entry.aliases.iter().any(|alias| alias == package))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [entry] => Ok(entry),
        [] => Err(plan_diagnostic(
            "foreign-plan-package-selection-missing",
            None,
            "package index has no matching package and system",
        )),
        _ => Err(plan_diagnostic(
            "foreign-plan-package-selection-ambiguous",
            None,
            "package index has more than one matching package and system",
        )),
    }
}

fn executable_roots(
    graph: &ForeignDerivationGraph,
    package_index: &PackageIndex,
    selected_entry: &PackageIndexEntry,
    compiled: &CompiledForeignGraph,
) -> Result<Vec<ExecutableSelectedRoot>, ImportDiagnostic> {
    let nodes = graph.nodes.iter().map(|node| (node.node_id.as_str(), node)).collect::<BTreeMap<_, _>>();
    let mut roots = Vec::with_capacity(graph.root_derivation_ids.len());
    for node_id in &graph.root_derivation_ids {
        let node = nodes.get(node_id.as_str()).copied().ok_or_else(|| {
            plan_diagnostic("foreign-plan-root-node-missing", Some(node_id), "selected root node is absent")
        })?;
        let target_derivation = compiled.roots.get(node_id).cloned().ok_or_else(|| {
            plan_diagnostic("foreign-plan-partial-root", Some(node_id), "compiled graph omitted a selected root")
        })?;
        let target_outputs = node
            .outputs
            .iter()
            .map(|(output_name, output)| {
                compiled
                    .path_maps
                    .outputs
                    .get(&output.path)
                    .map(|target| (output_name.clone(), target.clone()))
                    .ok_or_else(|| {
                        plan_diagnostic(
                            "foreign-plan-root-output-missing",
                            Some(node_id),
                            "selected root output has no exact target mapping",
                        )
                    })
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let indexed = package_index
            .entries
            .iter()
            .filter(|entry| entry.root_derivation_id == *node_id)
            .min_by(|left, right| left.name.cmp(&right.name));
        let package_name = if selected_entry.root_derivation_id == *node_id {
            selected_entry.name.clone()
        } else {
            indexed.map(|entry| entry.name.clone()).unwrap_or_else(|| node.name.clone())
        };
        roots.push(ExecutableSelectedRoot {
            package_name,
            system: node.system.clone(),
            node_id: node_id.clone(),
            foreign_derivation: node.original_derivation.clone(),
            target_derivation,
            target_outputs,
        });
    }
    roots.sort_by(|left, right| left.node_id.cmp(&right.node_id));
    debug_assert_eq!(roots.len(), graph.root_derivation_ids.len());
    Ok(roots)
}

fn collect_unit_environment(
    node_id: &str,
    environment: &BTreeMap<String, bstr::BString>,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    environment
        .iter()
        .map(|(key, value)| {
            std::str::from_utf8(value).map(|text| (key.clone(), text.to_string())).map_err(|error| {
                plan_diagnostic(
                    "foreign-plan-environment-non-utf8",
                    Some(node_id),
                    &format!("native derivation environment is not UTF-8: {error}"),
                )
            })
        })
        .collect()
}

fn executable_unit(
    sequence: usize,
    unit: &CompiledForeignUnit,
    node: &ForeignDerivationNode,
    target_store_prefix: &str,
) -> Result<ExecutableNativeUnit, ImportDiagnostic> {
    let derivation_aterm = String::from_utf8(unit.derivation.to_aterm_bytes_with_store_dir(target_store_prefix))
        .map_err(|error| {
            plan_diagnostic(
                "foreign-plan-aterm-non-utf8",
                Some(&unit.node_id),
                &format!("native derivation ATerm is not UTF-8: {error}"),
            )
        })?;
    let environment = collect_unit_environment(&unit.node_id, &unit.derivation.environment)?;
    let outputs = unit
        .derivation
        .outputs
        .iter()
        .map(|(name, output)| {
            output
                .path
                .as_ref()
                .map(|path| (name.clone(), path.to_absolute_path_with_prefix(target_store_prefix)))
                .ok_or_else(|| {
                    plan_diagnostic(
                        "foreign-plan-output-unresolved",
                        Some(&unit.node_id),
                        "native derivation output has no exact target path",
                    )
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let input_derivations = unit
        .derivation
        .input_derivations
        .iter()
        .map(|(path, outputs)| {
            (path.to_absolute_path_with_prefix(target_store_prefix), outputs.iter().cloned().collect::<Vec<_>>())
        })
        .collect::<BTreeMap<_, _>>();
    let input_sources = unit
        .derivation
        .input_sources
        .iter()
        .map(|path| path.to_absolute_path_with_prefix(target_store_prefix))
        .collect::<Vec<_>>();
    Ok(ExecutableNativeUnit {
        sequence,
        node_id: unit.node_id.clone(),
        foreign_derivation: unit.foreign_derivation.clone(),
        target_derivation: unit.target_derivation.clone(),
        hdm_blake3: HEXLOWER.encode(&unit.hdm),
        derivation_aterm,
        builder: unit.derivation.builder.clone(),
        system: unit.derivation.system.clone(),
        arguments: unit.derivation.arguments.clone(),
        environment,
        foreign_outputs: node.outputs.iter().map(|(name, output)| (name.clone(), output.path.clone())).collect(),
        outputs,
        input_derivations,
        input_sources,
        execution_profile_id: unit.execution_profile_id.clone(),
        execution_profile_digest_blake3: unit.execution_profile_digest_blake3.clone(),
        builtin: unit.builtin.clone(),
        digest_facts: unit.digest_facts.clone(),
        declared_references: unit.declared_references.clone(),
    })
}

fn sandbox_audit(graph: &ForeignDerivationGraph, dependency_order: &[String]) -> Vec<SandboxAuditEvent> {
    let reachable = dependency_order.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let mut events = graph
        .nodes
        .iter()
        .filter(|node| reachable.contains(node.node_id.as_str()))
        .flat_map(|node| {
            node.sandbox_capabilities.iter().map(|capability| SandboxAuditEvent {
                node_id: node.node_id.clone(),
                capability: capability.clone(),
                classification: SANDBOX_CLASSIFICATION.to_string(),
            })
        })
        .collect::<Vec<_>>();
    events.sort_by(|left, right| left.node_id.cmp(&right.node_id).then_with(|| left.capability.cmp(&right.capability)));
    events
}

fn substitution_audit(graph: &ForeignDerivationGraph, dependency_order: &[String]) -> Vec<SubstitutionAuditEvent> {
    let reachable = dependency_order.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let mut events = graph
        .nodes
        .iter()
        .filter(|node| reachable.contains(node.node_id.as_str()))
        .flat_map(|node| {
            node.cache_hints.iter().map(|hint| SubstitutionAuditEvent {
                node_id: node.node_id.clone(),
                cache_url: hint.cache_url.clone(),
                trust_scope: hint.trust_scope.clone(),
                classification: SUBSTITUTION_CLASSIFICATION.to_string(),
                store_admission_required: true,
            })
        })
        .collect::<Vec<_>>();
    events.sort_by(|left, right| {
        left.node_id
            .cmp(&right.node_id)
            .then_with(|| left.cache_url.cmp(&right.cache_url))
            .then_with(|| left.trust_scope.cmp(&right.trust_scope))
    });
    events
}

fn executable_plan_non_claims(realization_route: Option<&str>) -> Vec<String> {
    let mut non_claims = foreign_import_non_claims();
    non_claims.extend([
        "not-source-availability".to_string(),
        "not-scheduler-execution".to_string(),
        "not-store-admission".to_string(),
        "not-realization".to_string(),
    ]);
    if realization_route == Some(CACHE_ONLY_PRESERVE_ROUTE) {
        non_claims.extend([
            "not-local-rebuild".to_string(),
            "not-builder-execution".to_string(),
            "not-cache-future-availability".to_string(),
        ]);
    }
    if matches!(realization_route, Some(CACHE_INPUTS_BUILD_ROOTS_ROUTE | CACHE_INPUTS_BUILD_OR_REUSE_ROUTE)) {
        non_claims.push("not-input-cache-completeness".to_string());
    }
    if realization_route == Some(CACHE_INPUTS_BUILD_OR_REUSE_ROUTE) {
        non_claims.push(REUSE_NON_CLAIM.to_string());
    }
    non_claims.sort();
    non_claims.dedup();
    non_claims
}

fn resolve_realization_route(
    policy: &TranslationPolicy,
    requested_route: Option<&str>,
) -> Result<Option<String>, ImportDiagnostic> {
    let is_preserve = policy.output_path_recompute_mode == PRESERVE_CACHE_PATHS_MODE;
    let Some(route) = requested_route else {
        return Ok(is_preserve.then(|| CACHE_ONLY_PRESERVE_ROUTE.to_string()));
    };
    if route != CACHE_INPUTS_BUILD_ROOTS_ROUTE && route != CACHE_INPUTS_BUILD_OR_REUSE_ROUTE {
        return Err(plan_diagnostic(
            "foreign-plan-route-unsupported",
            None,
            "requested foreign executable plan realization route is unsupported",
        ));
    }
    if !is_preserve {
        return Err(plan_diagnostic(
            "foreign-plan-cache-inputs-requires-preserve",
            None,
            "cache-inputs build route requires preserve-cache-paths-v1",
        ));
    }
    Ok(Some(route.to_string()))
}

fn validate_plan_header(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    if plan.schema != EXECUTABLE_PLAN_SCHEMA {
        return Err(plan_diagnostic(
            "foreign-plan-schema-unsupported",
            None,
            "foreign executable plan schema is unsupported",
        ));
    }
    if plan.selected_roots.is_empty() || plan.native_units.is_empty() {
        return Err(plan_diagnostic(
            "foreign-plan-empty",
            None,
            "foreign executable plan requires roots and native units",
        ));
    }
    if plan.diagnostics.len() > MAX_PLAN_DIAGNOSTICS || plan.non_claims.len() > MAX_PLAN_NON_CLAIMS {
        return Err(plan_diagnostic(
            "foreign-plan-collection-limit-exceeded",
            None,
            "foreign executable plan collection exceeds its bound",
        ));
    }
    Ok(())
}

fn validate_plan_identity(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    if plan.plan_identity.domain != PLAN_DIGEST_DOMAIN
        || plan.plan_identity.algorithm != BLAKE3_ALGORITHM
        || plan.plan_identity.role != PLAN_IDENTITY_ROLE
        || !crate::is_lower_hex_64(&plan.plan_identity.value)
    {
        return Err(plan_diagnostic(
            "foreign-plan-identity-domain-mismatch",
            None,
            "foreign executable plan identity has the wrong domain, algorithm, role, or shape",
        ));
    }
    let expected = plan_identity_digest(plan)?;
    if expected != plan.plan_identity.value {
        return Err(plan_diagnostic(
            "foreign-plan-identity-stale",
            None,
            "foreign executable plan identity does not match its canonical payload",
        ));
    }
    for value in [
        &plan.accepted_import.receipt_digest_blake3,
        &plan.accepted_import.raw_graph_digest_blake3,
        &plan.accepted_import.translation_policy_digest_blake3,
        &plan.accepted_import.translated_graph_digest_blake3,
        &plan.accepted_import.package_index_digest_blake3,
    ] {
        if !crate::is_lower_hex_64(value) {
            return Err(plan_diagnostic(
                "foreign-plan-import-identity-invalid",
                None,
                "accepted import identity is not a BLAKE3 digest",
            ));
        }
    }
    Ok(())
}

fn validate_plan_profiles(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    if plan.execution_profiles.scheduler != SCHEDULER_PROFILE
        || plan.execution_profiles.fetch != FETCH_PROFILE
        || plan.execution_profiles.store_admission != STORE_PROFILE
        || !crate::is_lower_hex_64(&plan.execution_profiles.fetch_cache_policy_digest_blake3)
        || !crate::is_lower_hex_64(&plan.execution_profiles.sandbox_policy_digest_blake3)
    {
        return Err(plan_diagnostic(
            "foreign-plan-profile-invalid",
            None,
            "foreign executable plan execution profile reference is invalid",
        ));
    }
    Ok(())
}

fn validate_plan_route(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    let Some(route) = plan.realization_route.as_deref() else {
        return Ok(());
    };
    if route != CACHE_ONLY_PRESERVE_ROUTE
        && route != CACHE_INPUTS_BUILD_ROOTS_ROUTE
        && route != CACHE_INPUTS_BUILD_OR_REUSE_ROUTE
    {
        return Err(plan_diagnostic(
            "foreign-plan-route-unsupported",
            None,
            "foreign executable plan realization route is unsupported",
        ));
    }
    if plan.target_store_prefix != NIX_STORE_PREFIX || plan.substitution_audit.is_empty() {
        return Err(plan_diagnostic(
            "foreign-plan-cache-only-route-invalid",
            None,
            "cache-only preserved route requires /nix/store and at least one cache hint",
        ));
    }
    if plan.exact_path_maps.outputs.iter().any(|(foreign, target)| foreign != target)
        || plan.exact_path_maps.sources.iter().any(|(foreign, target)| foreign != target)
    {
        return Err(plan_diagnostic(
            "foreign-plan-cache-only-path-drift",
            None,
            "preserved cache route contains a rewritten output or source path",
        ));
    }
    if route == CACHE_INPUTS_BUILD_ROOTS_ROUTE || route == CACHE_INPUTS_BUILD_OR_REUSE_ROUTE {
        let selected = plan.selected_roots.iter().map(|root| root.node_id.as_str()).collect::<BTreeSet<_>>();
        for unit in &plan.native_units {
            if !selected.contains(unit.node_id.as_str()) {
                continue;
            }
            if !matches!(&unit.builtin, CompiledForeignBuiltin::NativeDerivation) {
                return Err(plan_diagnostic(
                    "foreign-plan-cache-inputs-fod-root",
                    Some(&unit.node_id),
                    "cache-inputs build route refuses a fixed-output selected root",
                ));
            }
        }
    }
    Ok(())
}

fn validate_plan_units(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    let mut seen_nodes = BTreeSet::new();
    let mut seen_derivations = BTreeSet::new();
    let mut known_hdms = BTreeMap::new();
    for (expected_sequence, unit) in plan.native_units.iter().enumerate() {
        if unit.sequence != expected_sequence || !seen_nodes.insert(unit.node_id.as_str()) {
            return Err(plan_diagnostic(
                "foreign-plan-unit-order-invalid",
                Some(&unit.node_id),
                "native unit sequence or node identity is duplicated or out of order",
            ));
        }
        for parent in unit.input_derivations.keys() {
            if !seen_derivations.contains(parent.as_str()) {
                return Err(plan_diagnostic(
                    "foreign-plan-dependency-order-invalid",
                    Some(&unit.node_id),
                    "native unit references a derivation that does not precede it",
                ));
            }
        }
        if seen_derivations.contains(unit.target_derivation.as_str()) {
            return Err(plan_diagnostic(
                "foreign-plan-unit-order-invalid",
                Some(&unit.node_id),
                "native unit target derivation identity is duplicated",
            ));
        }
        let derivation = validate_unit_aterm_projection(plan, unit)?;
        let mut hdm_derivation = derivation.clone();
        for (output_name, output) in &mut hdm_derivation.outputs {
            output.path = None;
            hdm_derivation.environment.insert(output_name.clone(), bstr::BString::from(""));
        }
        let declared_hdm = decode_blake3(&unit.hdm_blake3, &unit.node_id)?;
        let recomputed_hdm = hdm_derivation.hash_derivation_modulo_with_store_dir(
            |parent| {
                let absolute = parent.to_absolute_path_with_prefix(&plan.target_store_prefix);
                let hdm = known_hdms.get(&absolute).copied();
                assert!(hdm.is_some(), "pre-validated executable parent HDM must exist");
                hdm.unwrap_or([0u8; BLAKE3_BYTES])
            },
            &plan.target_store_prefix,
        );
        if recomputed_hdm != declared_hdm {
            return Err(plan_diagnostic(
                "foreign-plan-unit-hdm-mismatch",
                Some(&unit.node_id),
                "native unit HDM does not match its derivation and known parents",
            ));
        }
        seen_derivations.insert(unit.target_derivation.as_str());
        if known_hdms.len() < plan.native_units.len() {
            known_hdms.insert(unit.target_derivation.clone(), declared_hdm);
        }
        validate_unit_identity(plan, unit)?;
        validate_unit_builtin(unit)?;
        validate_no_foreign_references(plan, unit)?;
    }
    Ok(())
}

struct ProjectedAtermFields {
    builder: String,
    system: String,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
    outputs: BTreeMap<String, String>,
    input_derivations: BTreeMap<String, Vec<String>>,
    input_sources: Vec<String>,
}

fn project_derivation_fields(
    derivation: &Derivation,
    node_id: &str,
    target_store_prefix: &str,
    is_nix_target_prefix: bool,
) -> Result<ProjectedAtermFields, ImportDiagnostic> {
    let restore = |value: &str| {
        if is_nix_target_prefix {
            value.to_string()
        } else {
            value
                .replace(NIX_STORE_PREFIX, target_store_prefix)
                .replace(SOURCE_STORE_LITERAL_SENTINEL, NIX_STORE_PREFIX)
        }
    };
    let arguments = derivation.arguments.iter().map(|value| restore(value)).collect::<Vec<_>>();
    let environment = derivation
        .environment
        .iter()
        .map(|(key, value)| {
            std::str::from_utf8(value).map(|text| (key.clone(), restore(text))).map_err(|error| {
                plan_diagnostic(
                    "foreign-plan-environment-non-utf8",
                    Some(node_id),
                    &format!("parsed native environment is not UTF-8: {error}"),
                )
            })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let outputs = derivation
        .outputs
        .iter()
        .map(|(name, output)| {
            output
                .path
                .as_ref()
                .map(|path| (name.clone(), path.to_absolute_path_with_prefix(target_store_prefix)))
                .ok_or_else(|| {
                    plan_diagnostic("foreign-plan-output-unresolved", Some(node_id), "parsed native output has no path")
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let input_derivations = derivation
        .input_derivations
        .iter()
        .map(|(path, outputs)| {
            (path.to_absolute_path_with_prefix(target_store_prefix), outputs.iter().cloned().collect::<Vec<_>>())
        })
        .collect::<BTreeMap<_, _>>();
    let input_sources = derivation
        .input_sources
        .iter()
        .map(|path| path.to_absolute_path_with_prefix(target_store_prefix))
        .collect::<Vec<_>>();
    Ok(ProjectedAtermFields {
        builder: restore(&derivation.builder),
        system: restore(&derivation.system),
        arguments,
        environment,
        outputs,
        input_derivations,
        input_sources,
    })
}

pub(crate) fn validate_unit_aterm_projection(
    plan: &ForeignExecutablePlan,
    unit: &ExecutableNativeUnit,
) -> Result<Derivation, ImportDiagnostic> {
    if unit.derivation_aterm.contains(SOURCE_STORE_LITERAL_SENTINEL) {
        return Err(plan_diagnostic(
            "foreign-plan-unit-aterm-sentinel-collision",
            Some(&unit.node_id),
            "native unit ATerm contains the reserved source-store literal sentinel",
        ));
    }
    let is_nix_target_prefix = plan.target_store_prefix == NIX_STORE_PREFIX;
    let parser_aterm = if is_nix_target_prefix {
        unit.derivation_aterm.clone()
    } else {
        unit.derivation_aterm
            .replace(NIX_STORE_PREFIX, SOURCE_STORE_LITERAL_SENTINEL)
            .replace(&plan.target_store_prefix, NIX_STORE_PREFIX)
    };
    let derivation = Derivation::from_aterm_bytes(parser_aterm.as_bytes()).map_err(|error| {
        plan_diagnostic(
            "foreign-plan-unit-aterm-invalid",
            Some(&unit.node_id),
            &format!("native unit ATerm cannot be parsed: {error:?}"),
        )
    })?;
    let projected =
        project_derivation_fields(&derivation, &unit.node_id, &plan.target_store_prefix, is_nix_target_prefix)?;
    let mismatch = if projected.builder != unit.builder {
        Some("builder")
    } else if projected.system != unit.system {
        Some("system")
    } else if projected.arguments != unit.arguments {
        Some("arguments")
    } else if projected.environment != unit.environment {
        Some("environment")
    } else if projected.outputs != unit.outputs {
        Some("outputs")
    } else if projected.input_derivations != unit.input_derivations {
        Some("input-derivations")
    } else if projected.input_sources != unit.input_sources {
        Some("input-sources")
    } else {
        None
    };
    if let Some(field) = mismatch {
        return Err(plan_diagnostic(
            "foreign-plan-unit-projection-mismatch",
            Some(&unit.node_id),
            &format!("native unit {field} differs from its canonical ATerm"),
        ));
    }
    let mut target_derivation = derivation;
    target_derivation.builder = projected.builder;
    target_derivation.system = projected.system;
    target_derivation.arguments = projected.arguments;
    target_derivation.environment =
        projected.environment.into_iter().map(|(key, value)| (key, value.into_bytes().into())).collect();
    Ok(target_derivation)
}

fn decode_blake3(value: &str, node_id: &str) -> Result<[u8; BLAKE3_BYTES], ImportDiagnostic> {
    let bytes = HEXLOWER.decode(value.as_bytes()).map_err(|error| {
        plan_diagnostic(
            "foreign-plan-unit-hdm-invalid",
            Some(node_id),
            &format!("native unit HDM is not lowercase hexadecimal: {error}"),
        )
    })?;
    bytes.try_into().map_err(|_| {
        plan_diagnostic("foreign-plan-unit-hdm-invalid", Some(node_id), "native unit HDM has the wrong byte length")
    })
}

fn validate_unit_identity(plan: &ForeignExecutablePlan, unit: &ExecutableNativeUnit) -> Result<(), ImportDiagnostic> {
    if unit.execution_profile_id.is_empty()
        || !crate::is_lower_hex_64(&unit.execution_profile_digest_blake3)
        || unit.environment.get(EXECUTION_PROFILE_BINDING_ENV) != Some(&unit.execution_profile_digest_blake3)
    {
        return Err(plan_diagnostic(
            "foreign-plan-execution-profile-binding-invalid",
            Some(&unit.node_id),
            "native unit execution profile binding is absent, malformed, or stale",
        ));
    }
    if plan.exact_path_maps.derivations.get(&unit.foreign_derivation) != Some(&unit.target_derivation) {
        return Err(plan_diagnostic(
            "foreign-plan-derivation-map-mismatch",
            Some(&unit.node_id),
            "native unit derivation identity differs from its exact path map",
        ));
    }
    validate_digest_facts(&unit.digest_facts)?;
    let expected_aterm = blake3::hash(unit.derivation_aterm.as_bytes()).to_hex().to_string();
    let aterm_fact = unit.digest_facts.iter().find(|fact| fact.role == TARGET_ATERM_ROLE);
    let hdm_fact = unit.digest_facts.iter().find(|fact| fact.role == TARGET_HDM_ROLE);
    if aterm_fact.map(|fact| fact.value.as_str()) != Some(expected_aterm.as_str())
        || hdm_fact.map(|fact| fact.value.as_str()) != Some(unit.hdm_blake3.as_str())
    {
        return Err(plan_diagnostic(
            "foreign-plan-unit-digest-stale",
            Some(&unit.node_id),
            "native unit target digest does not match its resolved data",
        ));
    }
    if !unit.target_derivation.starts_with(&format!("{}/", plan.target_store_prefix)) {
        return Err(plan_diagnostic(
            "foreign-plan-target-prefix-mismatch",
            Some(&unit.node_id),
            "native unit derivation is outside the target store prefix",
        ));
    }
    if unit.foreign_outputs.len() != unit.outputs.len() {
        return Err(plan_diagnostic(
            "foreign-plan-output-map-mismatch",
            Some(&unit.node_id),
            "native unit foreign and target output sets differ",
        ));
    }
    for (output_name, output_path) in &unit.outputs {
        if !output_path.starts_with(&format!("{}/", plan.target_store_prefix)) {
            return Err(plan_diagnostic(
                "foreign-plan-output-prefix-mismatch",
                Some(&unit.node_id),
                &format!("native unit output {output_name} is outside the target store prefix"),
            ));
        }
        let foreign_output = unit.foreign_outputs.get(output_name).ok_or_else(|| {
            plan_diagnostic(
                "foreign-plan-output-map-mismatch",
                Some(&unit.node_id),
                "native unit target output has no foreign identity",
            )
        })?;
        if plan.exact_path_maps.outputs.get(foreign_output) != Some(output_path) {
            return Err(plan_diagnostic(
                "foreign-plan-output-map-mismatch",
                Some(&unit.node_id),
                "native unit output differs from the exact output map",
            ));
        }
    }
    Ok(())
}

fn validate_unit_builtin(unit: &ExecutableNativeUnit) -> Result<(), ImportDiagnostic> {
    match &unit.builtin {
        CompiledForeignBuiltin::NativeDerivation | CompiledForeignBuiltin::FixedOutput => Ok(()),
        CompiledForeignBuiltin::Download {
            candidates,
            content_digest,
            ..
        }
        | CompiledForeignBuiltin::GitDownload {
            candidates,
            content_digest,
            ..
        } => {
            if candidates.is_empty() || candidates.len() > MAX_PLAN_FETCH_CANDIDATES {
                return Err(plan_diagnostic(
                    "foreign-plan-fetch-candidates-invalid",
                    Some(&unit.node_id),
                    "native fetch unit candidate count is outside supported limits",
                ));
            }
            if content_digest.role != FIXED_OUTPUT_CONTENT_ROLE
                || content_digest.domain != FOREIGN_DIGEST_DOMAIN
                || content_digest.algorithm == BLAKE3_ALGORITHM
            {
                return Err(plan_diagnostic(
                    "foreign-plan-fixed-output-domain-mismatch",
                    Some(&unit.node_id),
                    "native fetch content digest uses the wrong identity domain",
                ));
            }
            Ok(())
        }
    }
}

fn validate_no_foreign_references(
    plan: &ForeignExecutablePlan,
    unit: &ExecutableNativeUnit,
) -> Result<(), ImportDiagnostic> {
    let mut values = vec![
        unit.derivation_aterm.as_str(),
        unit.builder.as_str(),
        unit.system.as_str(),
        unit.target_derivation.as_str(),
    ];
    values.extend(unit.arguments.iter().map(String::as_str));
    values.extend(unit.environment.values().map(String::as_str));
    values.extend(unit.outputs.values().map(String::as_str));
    values.extend(unit.input_derivations.keys().map(String::as_str));
    values.extend(unit.input_sources.iter().map(String::as_str));
    values.extend(unit.declared_references.iter().map(String::as_str));
    let source_prefixes = plan.accepted_source_prefixes();
    let permitted_targets = plan
        .exact_path_maps
        .derivations
        .values()
        .chain(plan.exact_path_maps.outputs.values())
        .chain(plan.exact_path_maps.sources.values())
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if values
        .iter()
        .any(|value| contains_unmapped_plan_store_object(value, &source_prefixes, &permitted_targets))
    {
        return Err(plan_diagnostic(
            "foreign-plan-leftover-reference",
            Some(&unit.node_id),
            "native unit retains a foreign store reference",
        ));
    }
    Ok(())
}

fn contains_unmapped_plan_store_object(
    value: &str,
    source_prefixes: &[&str],
    permitted_targets: &BTreeSet<&str>,
) -> bool {
    let mut cursor = 0usize;
    while let Some((start, prefix)) = next_plan_store_object(value, cursor, source_prefixes) {
        match classify_plan_store_prefix(value, prefix, start) {
            PlanStoreOccurrence::Bare => {
                // A bare store-directory mention is translated to the target store directory by
                // compilation, so it is not a leftover reference.
                cursor = start.saturating_add(prefix.len()).saturating_add(1);
            }
            PlanStoreOccurrence::Malformed => return true,
            PlanStoreOccurrence::Object { object_end } => {
                let candidate = &value[start..object_end];
                if !permitted_targets.contains(candidate)
                    && !has_trimmed_plan_store_object(value, start, object_end, permitted_targets)
                {
                    return true;
                }
                cursor = object_end;
            }
        }
    }
    false
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlanStoreOccurrence {
    Bare,
    Object { object_end: usize },
    Malformed,
}

fn has_trimmed_plan_store_object(
    value: &str,
    start: usize,
    object_end: usize,
    permitted_targets: &BTreeSet<&str>,
) -> bool {
    assert!(object_end > start, "store object candidate must be non-empty");
    let mut candidate = &value[start..object_end];
    while let Some(stripped) = candidate.strip_suffix('.') {
        if permitted_targets.contains(stripped) {
            return true;
        }
        candidate = stripped;
    }
    false
}

fn classify_plan_store_prefix(value: &str, prefix: &str, start: usize) -> PlanStoreOccurrence {
    let Some(object_start) = start.checked_add(prefix.len()).and_then(|position| position.checked_add(1)) else {
        return PlanStoreOccurrence::Malformed;
    };
    let Some(suffix) = value.get(object_start..) else {
        return PlanStoreOccurrence::Malformed;
    };
    let hash_run = suffix.bytes().take_while(|byte| NIX_BASE32_ALPHABET.contains(byte)).count();
    if hash_run == 0 {
        return PlanStoreOccurrence::Bare;
    }
    if hash_run != NIX_STORE_BASENAME_HASH_CHARS {
        return PlanStoreOccurrence::Malformed;
    }
    let name_start = object_start.saturating_add(NIX_STORE_BASENAME_HASH_CHARS).saturating_add(1);
    if value.as_bytes().get(object_start.saturating_add(NIX_STORE_BASENAME_HASH_CHARS)) != Some(&b'-') {
        return PlanStoreOccurrence::Malformed;
    }
    let name_len = value[name_start..]
        .char_indices()
        .take_while(|(_, character)| is_plan_store_name_character(*character))
        .last()
        .map(|(position, character)| position + character.len_utf8())
        .unwrap_or(0);
    if name_len == 0 {
        return PlanStoreOccurrence::Malformed;
    }
    let object_end = name_start.saturating_add(name_len);
    if StorePath::<String>::from_absolute_path_with_prefix(&value.as_bytes()[start..object_end], prefix).is_err() {
        return PlanStoreOccurrence::Malformed;
    }
    PlanStoreOccurrence::Object { object_end }
}

fn next_plan_store_object<'a>(value: &str, cursor: usize, source_prefixes: &'a [&'a str]) -> Option<(usize, &'a str)> {
    source_prefixes
        .iter()
        .filter_map(|prefix| {
            let marker = format!("{prefix}/");
            value[cursor..].find(&marker).map(|relative| (cursor + relative, *prefix))
        })
        .min_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.len().cmp(&left.1.len())))
}

fn is_plan_store_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.' | '_' | '?' | '=')
}

fn validate_plan_roots(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    let units = plan.native_units.iter().map(|unit| (unit.node_id.as_str(), unit)).collect::<BTreeMap<_, _>>();
    let mut roots = BTreeSet::new();
    for root in &plan.selected_roots {
        if !roots.insert(root.node_id.as_str()) {
            return Err(plan_diagnostic(
                "foreign-plan-root-duplicate",
                Some(&root.node_id),
                "selected root is duplicated",
            ));
        }
        let unit = units.get(root.node_id.as_str()).copied().ok_or_else(|| {
            plan_diagnostic("foreign-plan-partial-root", Some(&root.node_id), "selected root has no native unit")
        })?;
        if unit.target_derivation != root.target_derivation || unit.outputs != root.target_outputs {
            return Err(plan_diagnostic(
                "foreign-plan-root-identity-mismatch",
                Some(&root.node_id),
                "selected root identity differs from its native unit",
            ));
        }
    }
    Ok(())
}

fn validate_plan_sources(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    let mut payload_ids = BTreeSet::new();
    for source in &plan.source_requirements {
        if !payload_ids.insert(source.payload_id.as_str())
            || plan.exact_path_maps.sources.get(&source.foreign_path) != Some(&source.target_path)
            || !crate::is_lower_hex_64(&source.descriptor_digest)
        {
            return Err(plan_diagnostic(
                "foreign-plan-source-requirement-invalid",
                None,
                "source requirement is duplicated, stale, or malformed",
            ));
        }
    }
    Ok(())
}

fn validate_plan_claim_boundary(plan: &ForeignExecutablePlan) -> Result<(), ImportDiagnostic> {
    let required = [
        "not-source-availability",
        "not-scheduler-execution",
        "not-store-admission",
        "not-output-trust",
        "not-package-correctness",
        "not-reproducibility",
        "not-realization",
    ];
    let is_cache_only_claim_missing = plan.realization_route.as_deref() == Some(CACHE_ONLY_PRESERVE_ROUTE)
        && [
            "not-local-rebuild",
            "not-builder-execution",
            "not-cache-future-availability",
        ]
        .iter()
        .any(|claim| !plan.non_claims.iter().any(|actual| actual == claim));
    let is_build_route = matches!(
        plan.realization_route.as_deref(),
        Some(CACHE_INPUTS_BUILD_ROOTS_ROUTE | CACHE_INPUTS_BUILD_OR_REUSE_ROUTE)
    );
    let is_cache_inputs_claim_missing =
        is_build_route && !plan.non_claims.iter().any(|claim| claim == "not-input-cache-completeness");
    let is_build_or_reuse_claim_missing = plan.realization_route.as_deref() == Some(CACHE_INPUTS_BUILD_OR_REUSE_ROUTE)
        && !plan.non_claims.iter().any(|claim| claim == REUSE_NON_CLAIM);
    if !plan.forbidden_process_invocations.is_empty()
        || is_cache_only_claim_missing
        || is_cache_inputs_claim_missing
        || is_build_or_reuse_claim_missing
        || required.iter().any(|claim| !plan.non_claims.iter().any(|actual| actual == claim))
    {
        return Err(plan_diagnostic(
            "foreign-plan-claim-boundary-invalid",
            None,
            "foreign executable plan promotes a realization claim or permits a foreign process",
        ));
    }
    Ok(())
}

impl ForeignExecutablePlan {
    fn accepted_source_prefixes(&self) -> Vec<&str> {
        let mut prefixes = BTreeSet::new();
        for path in self
            .exact_path_maps
            .derivations
            .keys()
            .chain(self.exact_path_maps.outputs.keys())
            .chain(self.exact_path_maps.sources.keys())
        {
            if let Some((prefix, _)) = path.rsplit_once('/') {
                prefixes.insert(prefix);
            }
        }
        prefixes.into_iter().collect()
    }
}

fn plan_identity_digest(plan: &ForeignExecutablePlan) -> Result<String, ImportDiagnostic> {
    canonical_blake3(
        &PlanIdentityMaterial {
            schema: &plan.schema,
            accepted_import: &plan.accepted_import,
            selected_roots: &plan.selected_roots,
            target_store_prefix: &plan.target_store_prefix,
            realization_route: plan.realization_route.as_deref(),
            native_units: &plan.native_units,
            exact_path_maps: &plan.exact_path_maps,
            source_requirements: &plan.source_requirements,
            execution_profiles: &plan.execution_profiles,
            diagnostics: &plan.diagnostics,
            sandbox_audit: &plan.sandbox_audit,
            substitution_audit: &plan.substitution_audit,
            forbidden_process_invocations: &plan.forbidden_process_invocations,
            non_claims: &plan.non_claims,
        },
        "executable plan",
    )
}

pub(crate) fn import_receipt_digest(receipt: &ImportReceipt) -> Result<String, ImportDiagnostic> {
    canonical_blake3(receipt, "receipt")
}

fn canonical_blake3<T: Serialize>(value: &T, artifact: &str) -> Result<String, ImportDiagnostic> {
    serde_json::to_vec(value).map(|bytes| blake3::hash(&bytes).to_hex().to_string()).map_err(|error| {
        plan_diagnostic(
            "foreign-plan-canonical-serialization-failed",
            None,
            &format!("canonical {artifact} serialization failed: {error}"),
        )
    })
}

fn plan_diagnostic(class: &str, node_id: Option<&str>, message: &str) -> ImportDiagnostic {
    ImportDiagnostic {
        class: class.to_string(),
        node_id: node_id.map(str::to_string),
        message: message.to_string(),
    }
}

// r[verify foreign_derivation_import.executable_plan]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_reference_validation_accepts_bare_store_mentions_and_rejects_malformed_runs() {
        let prefixes = ["/nix/store"];
        let permitted = BTreeSet::new();

        assert!(!contains_unmapped_plan_store_object("/nix/store/[a-z0-9]{32}-", &prefixes, &permitted));
        assert!(!contains_unmapped_plan_store_object("PATH=\"/nix/store/\"", &prefixes, &permitted));
        assert!(contains_unmapped_plan_store_object("/nix/store/abcdef/leaf", &prefixes, &permitted));

        let unmapped = format!("/nix/store/{}-leaf", "a".repeat(32));
        assert!(contains_unmapped_plan_store_object(&unmapped, &prefixes, &permitted));
        let mapped = BTreeSet::from([unmapped.as_str()]);
        assert!(!contains_unmapped_plan_store_object(&unmapped, &prefixes, &mapped));

        let punctuated = format!("{unmapped}.");
        assert!(!contains_unmapped_plan_store_object(&punctuated, &prefixes, &mapped));
        assert!(contains_unmapped_plan_store_object(&punctuated, &prefixes, &permitted));
    }

    const NIX_GRAPH: &str = include_str!("../tests/fixtures/foreign-import/nix-hello.graph.json");
    const NIX_INDEX: &str = include_str!("../tests/fixtures/foreign-import/nix-hello.index.json");
    const POLICY: &str = include_str!("../tests/fixtures/foreign-import/policy.json");

    #[test]
    fn executable_plan_is_deterministic_receipt_bound_and_self_validating() {
        let graph: ForeignDerivationGraph = serde_json::from_str(NIX_GRAPH).expect("graph fixture");
        let index: PackageIndex = serde_json::from_str(NIX_INDEX).expect("index fixture");
        let policy: TranslationPolicy = serde_json::from_str(POLICY).expect("policy fixture");
        let (first, first_receipt) = compile_foreign_executable_plan(&graph, &index, &policy, "hello", "x86_64-linux")
            .expect("executable plan must compile");
        let (second, second_receipt) =
            compile_foreign_executable_plan(&graph, &index, &policy, "hello", "x86_64-linux")
                .expect("repeat executable plan must compile");

        assert_eq!(first, second);
        assert_eq!(first_receipt, second_receipt);
        assert_eq!(first.schema, EXECUTABLE_PLAN_SCHEMA);
        assert!(crate::is_lower_hex_64(&first.plan_identity.value));
        assert_eq!(first.selected_roots.len(), graph.root_derivation_ids.len());
        assert_eq!(first.native_units.len(), first.exact_path_maps.derivations.len());
        assert!(first.native_units.iter().all(|unit| !unit.execution_profile_id.is_empty()));
        assert!(first.native_units.iter().all(|unit| crate::is_lower_hex_64(&unit.execution_profile_digest_blake3)));
        assert!(first.forbidden_process_invocations.is_empty());
        validate_foreign_executable_plan(&first).expect("emitted plan must validate");
    }

    #[test]
    fn executable_plan_preserves_bare_source_store_literals_during_aterm_validation() {
        let mut graph: ForeignDerivationGraph = serde_json::from_str(NIX_GRAPH).expect("graph fixture");
        let index: PackageIndex = serde_json::from_str(NIX_INDEX).expect("index fixture");
        let policy: TranslationPolicy = serde_json::from_str(POLICY).expect("policy fixture");
        graph.nodes[0].env.insert("bareStorePrefix".into(), "configured prefix is /nix/store".into());

        let (plan, _) = compile_foreign_executable_plan(&graph, &index, &policy, "hello", "x86_64-linux")
            .expect("bare source store literals must survive ATerm validation");
        assert!(plan.native_units[0].environment["bareStorePrefix"].contains(NIX_STORE_PREFIX));
        validate_foreign_executable_plan(&plan).expect("plan with bare source store literal validates");
    }

    #[test]
    fn executable_plan_validator_rejects_identity_domain_root_and_reference_tampering() {
        let mut plan = fixture_plan();
        plan.plan_identity.algorithm = "sha256".to_string();
        assert_class(validate_foreign_executable_plan(&plan), "foreign-plan-identity-domain-mismatch");

        let mut target_domain = fixture_plan();
        let target_fact = target_domain.native_units[0]
            .digest_facts
            .iter_mut()
            .find(|fact| fact.role == TARGET_ATERM_ROLE)
            .expect("target ATerm fact");
        target_fact.domain = FOREIGN_DIGEST_DOMAIN.to_string();
        target_fact.algorithm = "sha256".to_string();
        refresh_plan_identity(&mut target_domain);
        assert_class(validate_foreign_executable_plan(&target_domain), "foreign-compiler-digest-domain-mismatch");

        let mut stale_profile = fixture_plan();
        stale_profile.native_units[0].execution_profile_digest_blake3 = "0".repeat(BLAKE3_HEX_CHARS);
        refresh_plan_identity(&mut stale_profile);
        assert_class(
            validate_foreign_executable_plan(&stale_profile),
            "foreign-plan-execution-profile-binding-invalid",
        );

        let mut missing_root = fixture_plan();
        missing_root.native_units.clear();
        refresh_plan_identity(&mut missing_root);
        assert_class(validate_foreign_executable_plan(&missing_root), "foreign-plan-empty");

        let mut projection = fixture_plan();
        projection.native_units[0].builder = "/bin/false".to_string();
        refresh_plan_identity(&mut projection);
        assert_class(validate_foreign_executable_plan(&projection), "foreign-plan-unit-projection-mismatch");

        let mut leftover = fixture_plan();
        leftover.native_units[0]
            .declared_references
            .push("/nix/store/99999999999999999999999999999999-leftover/bin/tool".to_string());
        refresh_plan_identity(&mut leftover);
        assert_class(validate_foreign_executable_plan(&leftover), "foreign-plan-leftover-reference");
    }

    #[test]
    fn cache_only_plan_binds_route_and_rejects_path_or_route_tampering() {
        let mut graph: ForeignDerivationGraph =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-two-node.graph.json"))
                .expect("graph fixture");
        let index: PackageIndex =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-two-node.index.json"))
                .expect("index fixture");
        let mut policy: TranslationPolicy =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-policy.json"))
                .expect("policy fixture");
        graph.nodes[0].cache_hints.push(crate::foreign_derivation_import::CacheHint {
            cache_url: "https://cache.nixos.org".to_string(),
            trust_scope: "trusted-binary-cache".to_string(),
        });
        policy.trusted_cache_scopes.insert("trusted-binary-cache".to_string());
        policy.source_prefixes = vec![NIX_STORE_PREFIX.to_string()];
        policy.target_prefix = NIX_STORE_PREFIX.to_string();
        policy.output_path_recompute_mode = PRESERVE_CACHE_PATHS_MODE.to_string();
        let (plan, _) = compile_foreign_executable_plan(&graph, &index, &policy, "two-node", "x86_64-linux")
            .expect("cache-only plan must compile");

        let mut prefix_drift = policy.clone();
        prefix_drift.target_prefix = "/mantle/store".to_string();
        assert_class(
            compile_foreign_executable_plan(&graph, &index, &prefix_drift, "two-node", "x86_64-linux"),
            "preserved-cache-prefix-mismatch",
        );
        assert_eq!(plan.realization_route.as_deref(), Some(CACHE_ONLY_PRESERVE_ROUTE));
        assert!(plan.exact_path_maps.outputs.iter().all(|(foreign, target)| foreign == target));
        validate_foreign_executable_plan(&plan).unwrap();

        let mut bad_route = plan.clone();
        bad_route.realization_route = Some("build-anyway".to_string());
        refresh_plan_identity(&mut bad_route);
        assert_class(validate_foreign_executable_plan(&bad_route), "foreign-plan-route-unsupported");

        let mut drift = plan;
        let first_target = drift.exact_path_maps.outputs.values_mut().next().unwrap();
        first_target.push_str("-drift");
        refresh_plan_identity(&mut drift);
        assert_class(validate_foreign_executable_plan(&drift), "foreign-plan-cache-only-path-drift");
    }

    #[test]
    fn cache_inputs_build_roots_plan_binds_the_route_and_refuses_fod_roots() {
        let mut graph: ForeignDerivationGraph =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-two-node.graph.json"))
                .expect("graph fixture");
        let index: PackageIndex =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-two-node.index.json"))
                .expect("index fixture");
        let mut policy: TranslationPolicy =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-policy.json"))
                .expect("policy fixture");
        graph.nodes[0].cache_hints.push(crate::foreign_derivation_import::CacheHint {
            cache_url: "https://cache.nixos.org".to_string(),
            trust_scope: "trusted-binary-cache".to_string(),
        });
        policy.trusted_cache_scopes.insert("trusted-binary-cache".to_string());
        policy.source_prefixes = vec![NIX_STORE_PREFIX.to_string()];
        policy.target_prefix = NIX_STORE_PREFIX.to_string();
        policy.output_path_recompute_mode = PRESERVE_CACHE_PATHS_MODE.to_string();
        let profile = crunch_build::foreign_profile_for_producer("nix");
        let (plan, _) = compile_foreign_executable_plan_with_profile_and_route(&ForeignExecutablePlanCompileRequest {
            graph: &graph,
            package_index: &index,
            policy: &policy,
            package: "two-node",
            system: "x86_64-linux",
            execution_profile: &profile,
            requested_route: Some(CACHE_INPUTS_BUILD_ROOTS_ROUTE),
        })
        .expect("cache-inputs plan must compile");
        assert_eq!(plan.realization_route.as_deref(), Some(CACHE_INPUTS_BUILD_ROOTS_ROUTE));
        assert!(plan.non_claims.iter().any(|claim| claim == "not-input-cache-completeness"));
        assert!(!plan.non_claims.iter().any(|claim| claim == "not-builder-execution"));
        validate_foreign_executable_plan(&plan).unwrap();

        let mut recompute: TranslationPolicy =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-policy.json"))
                .expect("policy fixture");
        recompute.trusted_cache_scopes.insert("trusted-binary-cache".to_string());
        assert_class(
            compile_foreign_executable_plan_with_profile_and_route(&ForeignExecutablePlanCompileRequest {
                graph: &graph,
                package_index: &index,
                policy: &recompute,
                package: "two-node",
                system: "x86_64-linux",
                execution_profile: &profile,
                requested_route: Some(CACHE_INPUTS_BUILD_ROOTS_ROUTE),
            }),
            "foreign-plan-cache-inputs-requires-preserve",
        );
        assert_class(
            compile_foreign_executable_plan_with_profile_and_route(&ForeignExecutablePlanCompileRequest {
                graph: &graph,
                package_index: &index,
                policy: &policy,
                package: "two-node",
                system: "x86_64-linux",
                execution_profile: &profile,
                requested_route: Some(CACHE_ONLY_PRESERVE_ROUTE),
            }),
            "foreign-plan-route-unsupported",
        );

        let mut fod = plan.clone();
        let root_id = fod.selected_roots[0].node_id.clone();
        for unit in &mut fod.native_units {
            if unit.node_id == root_id {
                unit.builtin = CompiledForeignBuiltin::FixedOutput;
            }
        }
        refresh_plan_identity(&mut fod);
        assert_class(validate_foreign_executable_plan(&fod), "foreign-plan-cache-inputs-fod-root");
    }

    #[test]
    fn build_or_reuse_plan_requires_preserve_and_records_the_reuse_non_claim() {
        let mut graph: ForeignDerivationGraph =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-two-node.graph.json"))
                .expect("graph fixture");
        let index: PackageIndex =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-two-node.index.json"))
                .expect("index fixture");
        let mut policy: TranslationPolicy =
            serde_json::from_str(include_str!("../tests/fixtures/foreign-import/realize-policy.json"))
                .expect("policy fixture");
        graph.nodes[0].cache_hints.push(crate::foreign_derivation_import::CacheHint {
            cache_url: "https://cache.nixos.org".to_string(),
            trust_scope: "trusted-binary-cache".to_string(),
        });
        policy.trusted_cache_scopes.insert("trusted-binary-cache".to_string());
        policy.source_prefixes = vec![NIX_STORE_PREFIX.to_string()];
        policy.target_prefix = NIX_STORE_PREFIX.to_string();
        policy.output_path_recompute_mode = PRESERVE_CACHE_PATHS_MODE.to_string();
        let profile = crunch_build::foreign_profile_for_producer("nix");
        let (plan, _) = compile_foreign_executable_plan_with_profile_and_route(&ForeignExecutablePlanCompileRequest {
            graph: &graph,
            package_index: &index,
            policy: &policy,
            package: "two-node",
            system: "x86_64-linux",
            execution_profile: &profile,
            requested_route: Some(CACHE_INPUTS_BUILD_OR_REUSE_ROUTE),
        })
        .expect("build-or-reuse plan must compile");
        assert_eq!(plan.realization_route.as_deref(), Some(CACHE_INPUTS_BUILD_OR_REUSE_ROUTE));
        assert!(plan.non_claims.iter().any(|claim| claim == REUSE_NON_CLAIM));
        assert!(plan.non_claims.iter().any(|claim| claim == "not-input-cache-completeness"));
        validate_foreign_executable_plan(&plan).unwrap();

        let mut stripped = plan.clone();
        stripped.non_claims.retain(|claim| claim != REUSE_NON_CLAIM);
        refresh_plan_identity(&mut stripped);
        assert_class(validate_foreign_executable_plan(&stripped), "foreign-plan-claim-boundary-invalid");

        let mut recompute = policy.clone();
        recompute.output_path_recompute_mode = "recompute-blake3-v1".to_string();
        assert_class(
            compile_foreign_executable_plan_with_profile_and_route(&ForeignExecutablePlanCompileRequest {
                graph: &graph,
                package_index: &index,
                policy: &recompute,
                package: "two-node",
                system: "x86_64-linux",
                execution_profile: &profile,
                requested_route: Some(CACHE_INPUTS_BUILD_OR_REUSE_ROUTE),
            }),
            "foreign-plan-cache-inputs-requires-preserve",
        );

        let mut fod = plan;
        let root_id = fod.selected_roots[0].node_id.clone();
        for unit in &mut fod.native_units {
            if unit.node_id == root_id {
                unit.builtin = CompiledForeignBuiltin::FixedOutput;
            }
        }
        refresh_plan_identity(&mut fod);
        assert_class(validate_foreign_executable_plan(&fod), "foreign-plan-cache-inputs-fod-root");
    }

    #[test]
    fn executable_plan_compilation_rejects_a_failed_sibling_root_without_partial_success() {
        let graph: ForeignDerivationGraph = serde_json::from_str(NIX_GRAPH).expect("graph fixture");
        let index: PackageIndex = serde_json::from_str(NIX_INDEX).expect("index fixture");
        let policy: TranslationPolicy = serde_json::from_str(POLICY).expect("policy fixture");
        let mut failed = graph.clone();
        let mut sibling = failed.nodes[0].clone();
        sibling.node_id = "nix:failed-sibling".to_string();
        sibling.original_derivation = "/nix/store/77777777777777777777777777777777-failed.drv".to_string();
        sibling.outputs.get_mut("out").expect("out output").path =
            "/nix/store/88888888888888888888888888888888-failed".to_string();
        sibling.builtin = "foreign:unsupported".to_string();
        failed.root_derivation_ids.push(sibling.node_id.clone());
        failed.nodes.push(sibling);

        assert_class(
            compile_foreign_executable_plan(&failed, &index, &policy, "hello", "x86_64-linux"),
            "unsupported-builtin",
        );
    }

    fn fixture_plan() -> ForeignExecutablePlan {
        let graph: ForeignDerivationGraph = serde_json::from_str(NIX_GRAPH).expect("graph fixture");
        let index: PackageIndex = serde_json::from_str(NIX_INDEX).expect("index fixture");
        let policy: TranslationPolicy = serde_json::from_str(POLICY).expect("policy fixture");
        compile_foreign_executable_plan(&graph, &index, &policy, "hello", "x86_64-linux")
            .expect("fixture plan")
            .0
    }

    fn refresh_plan_identity(plan: &mut ForeignExecutablePlan) {
        plan.plan_identity.value = plan_identity_digest(plan).expect("plan identity refresh");
    }

    fn assert_class<T>(result: Result<T, ImportDiagnostic>, expected: &str) {
        let error = result.err().expect("fixture must be rejected");
        assert_eq!(error.class, expected);
    }
}
