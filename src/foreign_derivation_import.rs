// r[impl foreign_derivation_import.prefix_aware_aterm]
// r[verify foreign_derivation_import.prefix_aware_aterm]

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crunch_build::fetch_build_service::FOREIGN_FETCH_CANDIDATES_ENV as MANTLE_FOREIGN_CANDIDATES_ENV;
use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;

use crate::nix_derivation_adapter::AdapterDerivation;
use crate::nix_derivation_adapter::AdapterError;
use crate::nix_derivation_adapter::AdapterFixedOutput;
use crate::nix_derivation_adapter::AdapterLimits;
use crate::nix_derivation_adapter::AdapterOutput;
use crate::nix_derivation_adapter::AdapterOutputKind;
use crate::nix_derivation_adapter::AdapterSyntax;
use crate::nix_derivation_adapter::AdapterValidation;
use crate::nix_derivation_adapter::parse_derivation as parse_reviewed_nix_derivation;

const GRAPH_SCHEMA: &str = "foreign-derivation-graph-v1";
const PACKAGE_INDEX_SCHEMA: &str = "foreign-package-index-v1";
const IMPORT_RECEIPT_SCHEMA: &str = "foreign-derivation-import-receipt-v1";
#[cfg(test)]
const MANTLE_ADAPTER_SCHEMA: &str = "mantle-foreign-derivation-adapter-plan-v1";
const DIGEST_ALGORITHM: &str = "blake3";
const SHA256_ALGORITHM: &str = "sha256";
const NIX_STORE_PATH_SHA256_ALGORITHM: &str = "nix-store-path-sha256";
pub(crate) const RECOMPUTE_BLAKE3_MODE: &str = "recompute-blake3-v1";
pub(crate) const PRESERVE_CACHE_PATHS_MODE: &str = "preserve-cache-paths-v1";
const SOURCE_REF_FIELD: &str = "source-ref";
const OUT_OUTPUT_NAME: &str = "out";
#[cfg(test)]
const HELLO_PACKAGE_NAME: &str = "hello";
#[cfg(test)]
const HELLO_SYSTEM: &str = "x86_64-linux";
#[cfg(test)]
const DEFAULT_TARGET_PREFIX: &str = "/mantle/store";
const GUIX_SOURCE_PREFIX: &str = "/gnu/store";
pub(crate) const NIX_SOURCE_PREFIX: &str = "/nix/store";
pub(crate) const FIXED_OUTPUT_SEED_KIND: &str = "nix-fixed-output-seed";
const NIX_STORE_PREFIX_WITH_SLASH: &str = "/nix/store/";
const NIX_DERIVATION_SUFFIX: &str = ".drv";
const KIBIBYTE_BYTES: usize = 1_024;
const MEBIBYTE_BYTES: usize = KIBIBYTE_BYTES * KIBIBYTE_BYTES;
const MAX_ATERM_DERIVATION_MEBIBYTES: usize = 16;
const MAX_ATERM_BUNDLE_MEBIBYTES: usize = 256;
pub(crate) const MAX_ATERM_DERIVATION_BYTES: usize = MAX_ATERM_DERIVATION_MEBIBYTES * MEBIBYTE_BYTES;
pub(crate) const MAX_ATERM_BUNDLE_BYTES: usize = MAX_ATERM_BUNDLE_MEBIBYTES * MEBIBYTE_BYTES;
pub(crate) const MAX_ATERM_BUNDLE_DERIVATIONS: usize = MAX_GRAPH_NODES;
/// Per-collection item bound for parsed ATerm derivations; input derivation lists are the
/// exception and use `MAX_GRAPH_EDGES`, because real producer nodes exceed 256 inputs.
const MAX_ATERM_COLLECTION_ITEMS: usize = 256;
const MAX_ATERM_DYNAMIC_DEPTH: usize = 256;
const MAX_ATERM_STORE_REFERENCES_PER_FIELD: usize = 256;
const MAX_STRUCTURED_ATTRS_MEBIBYTES: usize = 1;
const MAX_STRUCTURED_ATTRS_BYTES: usize = MAX_STRUCTURED_ATTRS_MEBIBYTES * MEBIBYTE_BYTES;
const NIX_STRUCTURED_ATTRS_ENV: &str = "__json";
const NIX_URL_ENV: &str = "url";
const NIX_URLS_ENV: &str = "urls";
const UNKNOWN_FOREIGN_PREFIX: &str = "/foreign/store";
#[cfg(test)]
const GUIX_HELLO_NODE_ID: &str = "guix:hello";
#[cfg(test)]
const NIX_HELLO_NODE_ID: &str = "nix:hello";
const NIXPKGS_PRODUCER_KIND: &str = "nixpkgs";
#[cfg(test)]
const NIX_DERIVATION_BUILTIN: &str = "nix.derivation";
const FIXED_OUTPUT_FETCH_BUILTIN: &str = "fixed-output-fetch";
const OUTPUT_HASH_MODE_ENV: &str = "outputHashMode";
const OUTPUT_HASH_ALGO_ENV: &str = "outputHashAlgo";
const NAR_OUTPUT_HASH_METHOD: &str = "nar";
const FLAT_OUTPUT_HASH_METHOD: &str = "flat";
const RECURSIVE_OUTPUT_HASH_MODE: &str = "recursive";
const FLAT_OUTPUT_HASH_MODE: &str = "flat";
#[cfg(test)]
const CHMOD_SETUID_CAPABILITY: &str = "chmod-setuid";
#[cfg(test)]
const TRUSTED_CACHE_SCOPE: &str = "trusted-binary-cache";
#[cfg(test)]
const CACHE_NIXOS_ORG_URL: &str = "https://cache.nixos.org";
const NIX_COMPATIBLE_HASH_DOMAIN: &str = "nix-compatible";
const MANTLE_RECEIPT_HASH_DOMAIN: &str = "mantle-receipt";
const DERIVATION_STORE_PATH_HASH_KIND: &str = "derivation-store-path";
const RAW_GRAPH_HASH_KIND: &str = "raw-graph";
const TRANSLATION_POLICY_HASH_KIND: &str = "translation-policy";
const TRANSLATED_GRAPH_HASH_KIND: &str = "translated-graph";
#[cfg(test)]
const SUBSTITUTION_POLICY_CLASSIFICATION: &str = "cache-hint-policy-data-store-admission-required";
const OUTPUT_HASH_HEX_CHARS: usize = 32;
const SOURCE_PAYLOAD_HASH_HEX_CHARS: usize = 32;
#[cfg(test)]
const SHA256_HEX_CHARS: usize = 64;
pub(crate) const NIX_STORE_BASENAME_HASH_CHARS: usize = 32;
pub(crate) const NIX_BASE32_ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
// r[impl foreign_derivation_import.producer_graph_bounds]
/// Graph node bound, equal to the producer tool-graph contract the verification bridge admits
/// (`crunch_verification_bridge_core::producer::MAX_TOOL_DERIVATIONS` = 32,768; that module is
/// private, so the tie is the reviewed value recorded in ADR 0166 and asserted below). A real
/// nixpkgs closure is thousands of derivations, so the bound must admit the whole planned graph.
pub(crate) const MAX_GRAPH_NODES: usize = 32_768;
/// Per-node input derivation edge bound. The frozen Octet producer export reaches 611 edges on
/// two `vendor-registry` derivations, so the bound carries headroom well above that.
pub(crate) const MAX_GRAPH_EDGES: usize = 4_096;
const MAX_PACKAGE_INDEX_ENTRIES: usize = 128;
/// Foreign-import field byte bound. The frozen Octet producer export carries `buildCommand`
/// env values up to 102,597 bytes, so fields admit 256 KiB with headroom.
pub(crate) const MAX_FIELD_BYTES: usize = 262_144;
/// Source payload bound, tied to the producer export contract (Octet's exporter admits 16,384
/// source objects), so every payload of a planned producer graph fits.
pub(crate) const MAX_SOURCE_PAYLOADS: usize = 16_384;
const MAX_MIRROR_CANDIDATES: usize = 16;
pub(crate) const MAX_SANDBOX_CAPABILITIES: usize = 16;
const MAX_CACHE_HINTS: usize = 16;
const MAX_UNSUPPORTED_FEATURES: usize = 32;
/// `nix_hash_domain_records` emits one `nix-compatible` derivation-store-path record per closure
/// node, so a maximum-size graph must have room for exactly one record per node.
const HASH_DOMAIN_RECORDS_PER_NODE: usize = 1;
const MAX_HASH_DOMAIN_RECORDS: usize = MAX_GRAPH_NODES.saturating_mul(HASH_DOMAIN_RECORDS_PER_NODE);
const EMPTY_OUTPUT_COUNT: usize = 0;
#[cfg(test)]
const EMPTY_COMMAND_INVOCATION_COUNT: usize = 0;
const REQUIRED_HELLO_ROOT_COUNT: usize = 1;
const RECEIPT_HASH_DOMAIN_ADDITIONS: usize = 3;

fn empty_hash_domain_records() -> Vec<HashDomainRecord> {
    Vec::new()
}

#[cfg(test)]
fn empty_substitution_audit_events() -> Vec<SubstitutionAuditEvent> {
    Vec::new()
}

fn empty_strings() -> Vec<String> {
    Vec::new()
}

fn empty_string_map() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn empty_nix_input_map() -> BTreeMap<String, NixDerivationJsonInput> {
    BTreeMap::new()
}

fn absent_string() -> Option<String> {
    None
}

fn empty_versioned_inputs() -> NixDerivationJsonVersionedInputs {
    NixDerivationJsonVersionedInputs {
        drvs: BTreeMap::new(),
        srcs: Vec::new(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ForeignDerivationGraph {
    pub(crate) schema: String,
    pub(crate) producer: ProducerSummary,
    pub(crate) source_store_prefixes: Vec<String>,
    pub(crate) target_store_prefix: Option<String>,
    pub(crate) root_derivation_ids: Vec<String>,
    pub(crate) nodes: Vec<ForeignDerivationNode>,
    pub(crate) source_payloads: Vec<SourcePayload>,
    pub(crate) unsupported_features: Vec<UnsupportedFeature>,
    pub(crate) frontend_metadata: Vec<FrontendMetadata>,
    #[serde(default = "empty_hash_domain_records", skip_serializing_if = "Vec::is_empty")]
    pub(crate) hash_domains: Vec<HashDomainRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ProducerSummary {
    pub(crate) kind: String,
    pub(crate) identity: String,
    pub(crate) revision: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ForeignDerivationNode {
    pub(crate) node_id: String,
    pub(crate) original_derivation: String,
    pub(crate) name: String,
    pub(crate) system: String,
    pub(crate) builder: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) outputs: BTreeMap<String, OutputDeclaration>,
    pub(crate) input_derivations: Vec<InputDerivationEdge>,
    pub(crate) source_refs: Vec<SourceRef>,
    #[serde(default = "empty_strings", skip_serializing_if = "Vec::is_empty")]
    pub(crate) fetch_candidates: Vec<String>,
    pub(crate) fixed_output: Option<FixedOutputMetadata>,
    pub(crate) builtin: String,
    pub(crate) declared_references: Vec<String>,
    pub(crate) sandbox_capabilities: Vec<String>,
    pub(crate) unsupported_features: Vec<UnsupportedFeature>,
    pub(crate) cache_hints: Vec<CacheHint>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OutputDeclaration {
    pub(crate) path: String,
    pub(crate) hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct InputDerivationEdge {
    pub(crate) node_id: String,
    pub(crate) output_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SourceRef {
    pub(crate) payload_id: String,
    pub(crate) field: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct FixedOutputMetadata {
    pub(crate) algorithm: String,
    pub(crate) digest: String,
    pub(crate) recursive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SourcePayload {
    pub(crate) payload_id: String,
    pub(crate) kind: String,
    pub(crate) content_ref: String,
    pub(crate) embedded_text: Option<String>,
    pub(crate) mirrors: Vec<String>,
    #[serde(default = "absent_string", skip_serializing_if = "Option::is_none")]
    pub(crate) expected_content_blake3: Option<String>,
}

fn absent_json_value() -> Option<serde_json::Value> {
    None
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UnsupportedFeature {
    pub(crate) class: String,
    pub(crate) mandatory: bool,
    pub(crate) message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FrontendMetadata {
    pub(crate) class: String,
    pub(crate) lowered: bool,
    pub(crate) message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HashDomainRecord {
    pub(crate) domain: String,
    pub(crate) kind: String,
    pub(crate) algorithm: String,
    pub(crate) value: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CacheHint {
    pub(crate) cache_url: String,
    pub(crate) trust_scope: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PackageIndex {
    pub(crate) schema: String,
    pub(crate) entries: Vec<PackageIndexEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PackageIndexEntry {
    pub(crate) name: String,
    pub(crate) system: String,
    pub(crate) root_derivation_id: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) provenance_ref: String,
    pub(crate) metadata_digest: String,
    pub(crate) unsupported_metadata_classes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TranslationPolicy {
    pub(crate) source_prefixes: Vec<String>,
    pub(crate) target_prefix: String,
    pub(crate) rewrite_builder: bool,
    pub(crate) rewrite_args: bool,
    pub(crate) rewrite_env: bool,
    pub(crate) rewrite_sources: bool,
    pub(crate) rewrite_declared_references: bool,
    pub(crate) allow_embedded_source_payload_rewrite: bool,
    pub(crate) builtin_mappings: BTreeMap<String, String>,
    pub(crate) output_path_recompute_mode: String,
    pub(crate) trusted_cache_scopes: BTreeSet<String>,
    pub(crate) allowed_sandbox_capabilities: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TranslatedGraph {
    pub(crate) schema: String,
    pub(crate) target_store_prefix: String,
    pub(crate) root_derivation_ids: Vec<String>,
    pub(crate) nodes: Vec<ForeignDerivationNode>,
    pub(crate) source_payloads: Vec<SourcePayload>,
    pub(crate) diagnostics: Vec<ImportDiagnostic>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ImportDiagnostic {
    pub(crate) class: String,
    pub(crate) node_id: Option<String>,
    pub(crate) message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ImportReceipt {
    pub(crate) schema: String,
    pub(crate) producer_identity: String,
    pub(crate) raw_graph_digest: String,
    pub(crate) translation_policy_digest: String,
    pub(crate) translated_graph_digest: String,
    pub(crate) package_index_digest: Option<String>,
    pub(crate) fetch_cache_policy_digest: String,
    pub(crate) sandbox_policy_digest: String,
    #[serde(default = "empty_hash_domain_records", skip_serializing_if = "Vec::is_empty")]
    pub(crate) hash_domains: Vec<HashDomainRecord>,
    pub(crate) diagnostics: Vec<ImportDiagnostic>,
    pub(crate) non_claims: Vec<String>,
}

#[cfg(test)]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MantleForeignPlan {
    pub(crate) schema: String,
    pub(crate) roots: Vec<MantleForeignRoot>,
    pub(crate) source_payloads: Vec<SourcePayload>,
    pub(crate) sandbox_audit: Vec<SandboxAuditEvent>,
    #[serde(default = "empty_substitution_audit_events", skip_serializing_if = "Vec::is_empty")]
    pub(crate) substitution_audit: Vec<SubstitutionAuditEvent>,
    pub(crate) forbidden_process_invocations: Vec<String>,
    pub(crate) non_claims: Vec<String>,
}

#[cfg(test)]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MantleForeignRoot {
    pub(crate) package_name: String,
    pub(crate) node_id: String,
    pub(crate) output_paths: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SandboxAuditEvent {
    pub(crate) node_id: String,
    pub(crate) capability: String,
    pub(crate) classification: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SubstitutionAuditEvent {
    pub(crate) node_id: String,
    pub(crate) cache_url: String,
    pub(crate) trust_scope: String,
    pub(crate) classification: String,
    pub(crate) store_admission_required: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NixDerivationJsonNode {
    pub(crate) name: String,
    pub(crate) system: String,
    pub(crate) builder: String,
    #[serde(default = "empty_strings")]
    pub(crate) args: Vec<String>,
    #[serde(default = "empty_string_map")]
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) outputs: BTreeMap<String, NixDerivationJsonOutput>,
    #[serde(rename = "inputDrvs", default = "empty_nix_input_map")]
    pub(crate) input_drvs: BTreeMap<String, NixDerivationJsonInput>,
    #[serde(rename = "inputSrcs", default = "empty_strings")]
    pub(crate) input_srcs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NixDerivationJsonOutput {
    #[serde(default = "absent_string")]
    pub(crate) path: Option<String>,
    #[serde(default = "absent_string")]
    pub(crate) hash: Option<String>,
    #[serde(rename = "hashAlgo", default = "absent_string")]
    pub(crate) hash_algo: Option<String>,
    /// Fixed-output method recorded by Nix v4 derivation JSON (`flat`/`nar`); absent in the
    /// legacy `nix derivation show` shape, which carries `outputHashMode` in the environment.
    #[serde(rename = "method", default = "absent_string")]
    pub(crate) method: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct NixDerivationJsonInput {
    #[serde(default = "empty_strings")]
    pub(crate) outputs: Vec<String>,
}

pub(crate) type NixDerivationJsonClosure = BTreeMap<String, NixDerivationJsonNode>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AtermDerivationInput {
    pub(crate) logical_path: String,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum NixDerivationJsonExport {
    Versioned(NixDerivationJsonVersionedExport),
    Legacy(NixDerivationJsonClosure),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct NixDerivationJsonVersionedExport {
    pub(crate) derivations: BTreeMap<String, NixDerivationJsonVersionedNode>,
    pub(crate) version: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct NixDerivationJsonVersionedNode {
    pub(crate) name: String,
    pub(crate) system: String,
    pub(crate) builder: String,
    #[serde(default = "empty_strings")]
    pub(crate) args: Vec<String>,
    #[serde(default = "empty_string_map")]
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) outputs: BTreeMap<String, NixDerivationJsonOutput>,
    #[serde(rename = "structuredAttrs", default = "absent_json_value")]
    pub(crate) structured_attrs: Option<serde_json::Value>,
    #[serde(default = "empty_versioned_inputs")]
    pub(crate) inputs: NixDerivationJsonVersionedInputs,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct NixDerivationJsonVersionedInputs {
    #[serde(default = "empty_nix_input_map")]
    pub(crate) drvs: BTreeMap<String, NixDerivationJsonInput>,
    #[serde(default = "empty_strings")]
    pub(crate) srcs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NixProducerConfig {
    pub(crate) package_name: String,
    pub(crate) system: String,
    pub(crate) root_derivation: String,
    pub(crate) producer_identity: String,
    pub(crate) producer_revision: String,
    pub(crate) cache_hints: Vec<CacheHint>,
    pub(crate) unsupported_metadata_classes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AtermProducerConfig {
    pub(crate) source_prefix: String,
    pub(crate) producer_kind: String,
    pub(crate) package_name: String,
    pub(crate) system: String,
    pub(crate) root_derivation: String,
    pub(crate) producer_identity: String,
    pub(crate) producer_revision: String,
    pub(crate) cache_hints: Vec<CacheHint>,
    pub(crate) unsupported_metadata_classes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NixProducerArtifacts {
    pub(crate) graph: ForeignDerivationGraph,
    pub(crate) package_index: PackageIndex,
}

pub(crate) fn translate_foreign_graph(
    graph: &ForeignDerivationGraph,
    package_index: Option<&PackageIndex>,
    policy: &TranslationPolicy,
) -> Result<(TranslatedGraph, ImportReceipt), ImportDiagnostic> {
    validate_graph(graph)?;
    validate_policy(policy)?;
    if let Some(index) = package_index {
        validate_package_index(index, graph)?;
    }
    let mut translated_nodes = Vec::with_capacity(graph.nodes.len());
    let mut diagnostics = Vec::new();
    for node in sorted_nodes(&graph.nodes) {
        translated_nodes.push(translate_node(node, policy, &mut diagnostics)?);
    }
    let translated_payloads = translate_source_payloads(graph, policy)?;
    let translated_graph = TranslatedGraph {
        schema: GRAPH_SCHEMA.to_string(),
        target_store_prefix: policy.target_prefix.clone(),
        root_derivation_ids: sorted_strings(graph.root_derivation_ids.clone()),
        nodes: translated_nodes,
        source_payloads: translated_payloads,
        diagnostics,
    };
    let receipt = import_receipt(graph, package_index, policy, &translated_graph)?;
    debug_assert_eq!(translated_graph.nodes.len(), graph.nodes.len());
    debug_assert_eq!(receipt.producer_identity, graph.producer.identity);
    Ok((translated_graph, receipt))
}

#[cfg(test)]
pub(crate) fn plan_mantle_foreign_import(
    translated_graph: &TranslatedGraph,
    package_index: &PackageIndex,
    package_name: &str,
    system: impl AsRef<str>,
) -> Result<MantleForeignPlan, ImportDiagnostic> {
    let entry = lookup_package(package_index, package_name, system)?;
    let root = translated_graph
        .nodes
        .iter()
        .find(|node| node.node_id == entry.root_derivation_id)
        .ok_or_else(|| diagnostic("missing-adapter-root", None, "package root is absent from translated graph"))?;
    let sandbox_audit = translated_graph
        .nodes
        .iter()
        .flat_map(|node| {
            node.sandbox_capabilities.iter().map(|capability| SandboxAuditEvent {
                node_id: node.node_id.clone(),
                capability: capability.clone(),
                classification: "declared-foreign-sandbox-capability".to_string(),
            })
        })
        .collect::<Vec<_>>();
    let substitution_audit = translated_graph
        .nodes
        .iter()
        .flat_map(|node| {
            node.cache_hints.iter().map(|hint| SubstitutionAuditEvent {
                node_id: node.node_id.clone(),
                cache_url: hint.cache_url.clone(),
                trust_scope: hint.trust_scope.clone(),
                classification: SUBSTITUTION_POLICY_CLASSIFICATION.to_string(),
                store_admission_required: true,
            })
        })
        .collect::<Vec<_>>();
    debug_assert_eq!(EMPTY_COMMAND_INVOCATION_COUNT, 0);
    Ok(MantleForeignPlan {
        schema: MANTLE_ADAPTER_SCHEMA.to_string(),
        roots: vec![MantleForeignRoot {
            package_name: entry.name.clone(),
            node_id: root.node_id.clone(),
            output_paths: root.outputs.iter().map(|(name, output)| (name.clone(), output.path.clone())).collect(),
        }],
        source_payloads: translated_graph.source_payloads.clone(),
        sandbox_audit,
        substitution_audit,
        forbidden_process_invocations: Vec::new(),
        non_claims: foreign_import_non_claims(),
    })
}

#[cfg(test)]
pub(crate) fn lookup_package<'a>(
    index: &'a PackageIndex,
    package_name: &str,
    system: impl AsRef<str>,
) -> Result<&'a PackageIndexEntry, ImportDiagnostic> {
    validate_package_index_shape(index)?;
    let system = system.as_ref();
    let matches = index
        .entries
        .iter()
        .filter(|entry| entry.system == system)
        .filter(|entry| entry.name == package_name || entry.aliases.iter().any(|alias| alias == package_name))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [entry] => Ok(entry),
        [] => Err(diagnostic("missing-package-index-entry", None, "package index does not contain requested package")),
        _ => Err(diagnostic(
            "ambiguous-package-index-entry",
            None,
            "package index contains multiple matching packages",
        )),
    }
}

pub(crate) fn admit_translated_graph(
    graph: &ForeignDerivationGraph,
    package_index: Option<&PackageIndex>,
    policy: &TranslationPolicy,
    receipt: &ImportReceipt,
) -> Result<(), ImportDiagnostic> {
    let (_, expected) = translate_foreign_graph(graph, package_index, policy)?;
    if expected.raw_graph_digest != receipt.raw_graph_digest {
        return Err(diagnostic(
            "stale-raw-graph-digest",
            None,
            "receipt raw graph digest does not match current graph",
        ));
    }
    if expected.translation_policy_digest != receipt.translation_policy_digest {
        return Err(diagnostic(
            "stale-translation-policy-digest",
            None,
            "receipt translation policy digest does not match current policy",
        ));
    }
    if expected.translated_graph_digest != receipt.translated_graph_digest {
        return Err(diagnostic(
            "stale-translated-graph-digest",
            None,
            "receipt translated graph digest does not match current translation",
        ));
    }
    if expected.hash_domains != receipt.hash_domains {
        return Err(diagnostic(
            "stale-hash-domain-summary",
            None,
            "receipt hash-domain summary does not match current graph and policy",
        ));
    }
    debug_assert_eq!(expected.raw_graph_digest, receipt.raw_graph_digest);
    debug_assert_eq!(expected.translated_graph_digest, receipt.translated_graph_digest);
    Ok(())
}

pub(crate) fn normalize_nix_derivation_json_export(
    export: NixDerivationJsonExport,
) -> Result<NixDerivationJsonClosure, ImportDiagnostic> {
    match export {
        NixDerivationJsonExport::Legacy(closure) => Ok(closure),
        NixDerivationJsonExport::Versioned(export) => normalize_versioned_nix_derivations(export),
    }
}

pub(crate) fn parse_prefix_aware_aterm_bundle(
    source_prefix: &str,
    inputs: &[AtermDerivationInput],
) -> Result<NixDerivationJsonClosure, ImportDiagnostic> {
    validate_foreign_store_prefix(source_prefix)?;
    if inputs.is_empty() || inputs.len() > MAX_ATERM_BUNDLE_DERIVATIONS {
        return Err(diagnostic(
            "foreign-aterm-derivation-count-out-of-range",
            None,
            "foreign ATerm derivation bundle size is outside supported limits",
        ));
    }

    let total_bytes = inputs.iter().try_fold(0usize, |total, input| {
        total.checked_add(input.bytes.len()).ok_or_else(|| {
            diagnostic("foreign-aterm-bundle-bytes-out-of-range", None, "foreign ATerm bundle byte count overflowed")
        })
    })?;
    if total_bytes > MAX_ATERM_BUNDLE_BYTES {
        return Err(diagnostic(
            "foreign-aterm-bundle-bytes-out-of-range",
            None,
            "foreign ATerm bundle exceeds the total byte limit",
        ));
    }
    let input_count = inputs.len();
    let mut closure = BTreeMap::new();
    for input in inputs {
        validate_foreign_derivation_path(&input.logical_path, source_prefix)?;
        if closure.contains_key(&input.logical_path) {
            return Err(diagnostic(
                "duplicate-foreign-derivation-path",
                None,
                &format!("foreign ATerm bundle repeats logical path: {}", input.logical_path),
            ));
        }
        let node = parse_prefix_aware_aterm_derivation(input, source_prefix)?;
        if closure.len() >= input_count {
            return Err(diagnostic("foreign-aterm-limit", None, "parsed closure exceeded declared input count"));
        }
        let replaced = closure.insert(input.logical_path.clone(), node);
        debug_assert!(replaced.is_none(), "duplicate logical paths are rejected before insertion");
        debug_assert!(closure.len() <= input_count, "parsed closure cannot exceed declared inputs");
    }
    validate_foreign_aterm_closure_inputs(&closure)?;
    debug_assert_eq!(closure.len(), input_count);
    debug_assert!(total_bytes <= MAX_ATERM_BUNDLE_BYTES);
    debug_assert!(!closure.is_empty());
    Ok(closure)
}

fn parse_prefix_aware_aterm_derivation(
    input: &AtermDerivationInput,
    source_prefix: &str,
) -> Result<NixDerivationJsonNode, ImportDiagnostic> {
    if source_prefix == NIX_SOURCE_PREFIX {
        reject_mixed_nix_store_prefix(&input.bytes, &input.logical_path)?;
        let derivation =
            parse_reviewed_nix_derivation(&input.logical_path, &input.bytes, reviewed_nix_adapter_limits())
                .map_err(nix_adapter_diagnostic)?;
        return normalize_reviewed_nix_derivation(derivation);
    }
    parse_prefix_rewritten_aterm_derivation(input, source_prefix)
}

fn parse_prefix_rewritten_aterm_derivation(
    input: &AtermDerivationInput,
    source_prefix: &str,
) -> Result<NixDerivationJsonNode, ImportDiagnostic> {
    if input.bytes.is_empty() || input.bytes.len() > MAX_ATERM_DERIVATION_BYTES {
        return Err(diagnostic(
            "foreign-aterm-bytes-out-of-range",
            None,
            &format!("foreign ATerm bytes are outside supported limits: {}", input.logical_path),
        ));
    }
    let text = std::str::from_utf8(&input.bytes).map_err(|_| {
        diagnostic("non-utf8-foreign-aterm", None, &format!("foreign ATerm input is not UTF-8: {}", input.logical_path))
    })?;
    reject_mixed_foreign_store_prefix(text, source_prefix, &input.logical_path)?;
    let parser_text = restore_store_prefix(text, source_prefix, NIX_SOURCE_PREFIX);
    let derivation = nix_compat::derivation::Derivation::from_aterm_bytes(parser_text.as_bytes()).map_err(|_| {
        diagnostic(
            "malformed-foreign-aterm",
            None,
            &format!("foreign ATerm input is malformed: {}", input.logical_path),
        )
    })?;
    validate_foreign_aterm_limits(&derivation, &input.logical_path)?;
    let node = normalize_prefix_aware_aterm_node(&input.logical_path, derivation, source_prefix)?;
    debug_assert!(input.logical_path.starts_with(source_prefix));
    debug_assert!(node.input_drvs.len() <= MAX_GRAPH_EDGES);
    Ok(node)
}

fn reviewed_nix_adapter_limits() -> AdapterLimits {
    AdapterLimits {
        derivation_bytes_max: MAX_ATERM_DERIVATION_BYTES,
        collection_items_max: MAX_GRAPH_EDGES,
        input_edges_max: MAX_GRAPH_EDGES,
        field_bytes_max: MAX_FIELD_BYTES,
        structured_attrs_bytes_max: MAX_STRUCTURED_ATTRS_BYTES,
        dynamic_depth_max: MAX_ATERM_DYNAMIC_DEPTH,
    }
}

fn reject_mixed_nix_store_prefix(bytes: &[u8], logical_path: &str) -> Result<(), ImportDiagnostic> {
    const GUIX_PREFIX: &[u8] = b"/gnu/store/";
    if bytes.windows(GUIX_PREFIX.len()).any(|window| window == GUIX_PREFIX) {
        return Err(diagnostic(
            "mixed-foreign-store-prefix",
            None,
            &format!("Nix derivation contains /gnu/store outside declared /nix/store: {logical_path}"),
        ));
    }
    Ok(())
}

fn nix_adapter_diagnostic(error: AdapterError) -> ImportDiagnostic {
    diagnostic(error.class, None, &error.message)
}

fn normalize_reviewed_nix_derivation(derivation: AdapterDerivation) -> Result<NixDerivationJsonNode, ImportDiagnostic> {
    if derivation.syntax == AdapterSyntax::Versioned {
        return Err(diagnostic(
            "unsupported-nix-versioned-derivation",
            None,
            "versioned Nix derivations require a separate graph-shape cutover",
        ));
    }
    if let AdapterValidation::Rejected(message) = &derivation.validation {
        return Err(diagnostic("invalid-nix-derivation-semantics", None, message));
    }
    let env = normalize_reviewed_nix_environment(&derivation)?;
    validate_reviewed_nix_name(&derivation, &env)?;
    let outputs = normalize_reviewed_nix_outputs(&derivation.outputs)?;
    let input_drvs = normalize_reviewed_nix_inputs(&derivation)?;
    let node = NixDerivationJsonNode {
        name: derivation.name.clone(),
        system: derivation.system,
        builder: derivation.builder,
        args: derivation.arguments,
        env,
        outputs,
        input_drvs,
        input_srcs: derivation.input_sources,
    };
    debug_assert!(derivation.logical_path.starts_with(NIX_STORE_PREFIX_WITH_SLASH));
    debug_assert!(!derivation.canonical_aterm.is_empty());
    debug_assert!(derivation.computed_drv_path.starts_with(NIX_STORE_PREFIX_WITH_SLASH));
    debug_assert!(derivation.modulo_hash_without_inputs.is_none() || node.input_drvs.is_empty());
    Ok(node)
}

fn normalize_reviewed_nix_environment(
    derivation: &AdapterDerivation,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    let env_bound = derivation.environment.len();
    let mut env = BTreeMap::new();
    for (key, bytes) in &derivation.environment {
        let value = std::str::from_utf8(bytes).map_err(|_| {
            diagnostic(
                "non-utf8-nix-derivation-projection",
                None,
                &format!("Nix derivation environment value is not UTF-8: {key}"),
            )
        })?;
        validate_embedded_foreign_store_paths(value, NIX_SOURCE_PREFIX, "environment")?;
        if env.len() < env_bound {
            env.insert(key.clone(), value.to_string());
        }
    }
    if let Some(json) = derivation.structured_attrs_json.as_ref() {
        let json = std::str::from_utf8(json).map_err(|_| {
            diagnostic("non-utf8-nix-derivation-projection", None, "Nix structured attributes are not UTF-8")
        })?;
        env.insert(NIX_STRUCTURED_ATTRS_ENV.to_string(), json.to_string());
    }
    Ok(env)
}

fn validate_reviewed_nix_name(
    derivation: &AdapterDerivation,
    env: &BTreeMap<String, String>,
) -> Result<(), ImportDiagnostic> {
    if let Some(environment_name) = env.get("name")
        && environment_name != &derivation.name
    {
        return Err(diagnostic(
            "nix-derivation-name-mismatch",
            None,
            "Nix derivation environment name differs from its logical .drv identity",
        ));
    }
    Ok(())
}

fn normalize_reviewed_nix_outputs(
    outputs: &BTreeMap<String, AdapterOutput>,
) -> Result<BTreeMap<String, NixDerivationJsonOutput>, ImportDiagnostic> {
    if outputs.is_empty() {
        return Err(diagnostic("missing-output-declaration", None, "Nix derivation has no outputs"));
    }
    outputs.iter().map(|(name, output)| normalize_reviewed_nix_output(name, output)).collect()
}

fn normalize_reviewed_nix_output(
    name: &str,
    output: &AdapterOutput,
) -> Result<(String, NixDerivationJsonOutput), ImportDiagnostic> {
    let path = output.path.clone().ok_or_else(|| {
        diagnostic(
            "unsupported-nix-derivation-output",
            None,
            &format!("Nix output {name} has no concrete pre-build path"),
        )
    })?;
    let (hash, hash_algo) = match &output.kind {
        AdapterOutputKind::InputAddressed => (None, None),
        AdapterOutputKind::Fixed(fixed) => reviewed_fixed_output_fields(fixed)?,
        AdapterOutputKind::Floating { method, algorithm } => {
            return Err(unsupported_output_variant(name, "floating", method, algorithm));
        }
        AdapterOutputKind::Deferred => {
            return Err(unsupported_output_variant(name, "deferred", "none", "none"));
        }
        AdapterOutputKind::Impure { method, algorithm } => {
            return Err(unsupported_output_variant(name, "impure", method, algorithm));
        }
    };
    Ok((name.to_string(), NixDerivationJsonOutput {
        path: Some(path),
        hash,
        hash_algo,
        method: None,
    }))
}

fn reviewed_fixed_output_fields(
    fixed: &AdapterFixedOutput,
) -> Result<(Option<String>, Option<String>), ImportDiagnostic> {
    let hash_algo = match fixed.method {
        "flat" => fixed.algorithm.to_string(),
        "nar" => format!("r:{}", fixed.algorithm),
        "text" | "git" => {
            return Err(diagnostic(
                "unsupported-nix-derivation-output",
                None,
                &format!("Nix fixed output method is not admitted: {}", fixed.method),
            ));
        }
        other => {
            return Err(diagnostic(
                "unsupported-nix-derivation-output",
                None,
                &format!("Nix fixed output method is unknown: {other}"),
            ));
        }
    };
    Ok((Some(fixed.digest_hex.clone()), Some(hash_algo)))
}

fn unsupported_output_variant(name: &str, variant: &str, method: &str, algorithm: &str) -> ImportDiagnostic {
    diagnostic(
        "unsupported-nix-derivation-output",
        None,
        &format!("Nix output {name} uses unsupported {variant} form {method}:{algorithm}"),
    )
}

fn normalize_reviewed_nix_inputs(
    derivation: &AdapterDerivation,
) -> Result<BTreeMap<String, NixDerivationJsonInput>, ImportDiagnostic> {
    derivation
        .input_derivations
        .iter()
        .map(|(path, input)| {
            if let Some(request) = input.dynamic_requests.first() {
                return Err(diagnostic(
                    "unsupported-nix-dynamic-input",
                    None,
                    &format!(
                        "Nix dynamic input requires a separate graph-shape cutover: {path}; depth={}; output={}; requests={}",
                        request.depth,
                        request.output,
                        request.requested_outputs.len(),
                    ),
                ));
            }
            Ok((path.clone(), NixDerivationJsonInput {
                outputs: input.outputs.clone(),
            }))
        })
        .collect()
}

fn validate_foreign_aterm_limits(
    derivation: &nix_compat::derivation::Derivation,
    logical_path: &str,
) -> Result<(), ImportDiagnostic> {
    if derivation.input_derivations.len() > MAX_GRAPH_EDGES {
        return Err(diagnostic(
            "foreign-aterm-collection-limit-exceeded",
            None,
            &format!("foreign ATerm input derivation count exceeds limit: {logical_path}"),
        ));
    }
    let collections = [
        derivation.outputs.len(),
        derivation.input_sources.len(),
        derivation.arguments.len(),
        derivation.environment.len(),
    ];
    if collections.iter().any(|count| *count > MAX_ATERM_COLLECTION_ITEMS) {
        return Err(diagnostic(
            "foreign-aterm-collection-limit-exceeded",
            None,
            &format!("foreign ATerm collection exceeds limit: {logical_path}"),
        ));
    }
    let input_edge_count = derivation.input_derivations.values().try_fold(0usize, |count, outputs| {
        count.checked_add(outputs.len()).ok_or_else(|| {
            diagnostic(
                "foreign-aterm-collection-limit-exceeded",
                None,
                &format!("foreign ATerm input edge count overflowed: {logical_path}"),
            )
        })
    })?;
    if input_edge_count > MAX_GRAPH_EDGES {
        return Err(diagnostic(
            "foreign-aterm-collection-limit-exceeded",
            None,
            &format!("foreign ATerm input edge count exceeds limit: {logical_path}"),
        ));
    }
    for outputs in derivation.input_derivations.values() {
        for output_name in outputs {
            require_field_limit(output_name, None, "foreign-aterm-input-output-name")?;
        }
    }
    require_field_limit(&derivation.builder, None, "foreign-aterm-builder")?;
    require_field_limit(&derivation.system, None, "foreign-aterm-system")?;
    for argument in &derivation.arguments {
        require_field_limit(argument, None, "foreign-aterm-argument")?;
    }
    for (key, value) in &derivation.environment {
        require_field_limit(key, None, "foreign-aterm-environment-key")?;
        let value_limit = if key == NIX_STRUCTURED_ATTRS_ENV {
            MAX_STRUCTURED_ATTRS_BYTES
        } else {
            MAX_FIELD_BYTES
        };
        if value.len() > value_limit {
            return Err(diagnostic(
                "field-limit-exceeded",
                None,
                &format!("field foreign-aterm-environment-value exceeds byte limit: {logical_path}"),
            ));
        }
    }
    debug_assert!(collections.iter().all(|count| *count <= MAX_ATERM_COLLECTION_ITEMS));
    debug_assert!(derivation.input_derivations.len() <= MAX_GRAPH_EDGES);
    debug_assert!(input_edge_count <= MAX_GRAPH_EDGES);
    debug_assert!(derivation.builder.len() <= MAX_FIELD_BYTES);
    Ok(())
}

fn normalize_prefix_aware_aterm_node(
    drv_path: &str,
    derivation: nix_compat::derivation::Derivation,
    source_prefix: &str,
) -> Result<NixDerivationJsonNode, ImportDiagnostic> {
    let raw_env = foreign_aterm_environment_to_strings(&derivation)?;
    let env = raw_env
        .into_iter()
        .map(|(key, value)| {
            restore_and_validate_foreign_text(&value, source_prefix, "environment").map(|value| (key, value))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let name = env.get("name").cloned().unwrap_or_else(|| nix_derivation_name_from_path(drv_path));
    let outputs = normalize_foreign_aterm_outputs(derivation.outputs, &env, source_prefix)?;
    let input_drvs = derivation
        .input_derivations
        .into_iter()
        .map(|(path, outputs)| {
            (path.to_absolute_path_with_prefix(source_prefix), NixDerivationJsonInput {
                outputs: outputs.into_iter().collect(),
            })
        })
        .collect();
    let input_srcs = derivation
        .input_sources
        .into_iter()
        .map(|path| path.to_absolute_path_with_prefix(source_prefix))
        .collect();
    let system = restore_and_validate_foreign_text(&derivation.system, source_prefix, "system")?;
    let builder = restore_and_validate_foreign_text(&derivation.builder, source_prefix, "builder")?;
    let args = derivation
        .arguments
        .into_iter()
        .map(|argument| restore_and_validate_foreign_text(&argument, source_prefix, "argument"))
        .collect::<Result<Vec<_>, _>>()?;
    let node = NixDerivationJsonNode {
        name,
        system,
        builder,
        args,
        env,
        outputs,
        input_drvs,
        input_srcs,
    };
    debug_assert!(!node.outputs.is_empty());
    debug_assert!(node.input_drvs.len() <= MAX_GRAPH_EDGES);
    Ok(node)
}

fn normalize_foreign_aterm_outputs(
    outputs: BTreeMap<String, nix_compat::derivation::Output>,
    env: &BTreeMap<String, String>,
    source_prefix: &str,
) -> Result<BTreeMap<String, NixDerivationJsonOutput>, ImportDiagnostic> {
    let output_count = outputs.len();
    let mut normalized = BTreeMap::new();
    for (name, output) in outputs {
        require_field_limit(&name, None, "foreign-aterm-output-name")?;
        let (hash, hash_algo) = nix_aterm_output_hash_fields(output.ca_hash.as_ref());
        let path = output
            .path
            .map(|path| path.to_absolute_path_with_prefix(source_prefix))
            .or_else(|| env.get(&name).cloned())
            .ok_or_else(|| diagnostic("missing-foreign-output-path", None, "foreign ATerm output is missing a path"))?;
        validate_foreign_store_path(&path, source_prefix)?;
        if normalized.len() >= output_count {
            return Err(diagnostic("foreign-aterm-output-limit", None, "normalized outputs exceeded declared count"));
        }
        let replaced = normalized.insert(name, NixDerivationJsonOutput {
            path: Some(path),
            hash,
            hash_algo,
            method: None,
        });
        debug_assert!(replaced.is_none(), "ATerm parser rejects duplicate output names");
        debug_assert!(normalized.len() <= output_count);
    }
    if normalized.is_empty() {
        return Err(diagnostic("missing-output-declaration", None, "foreign ATerm derivation has no outputs"));
    }
    debug_assert_eq!(normalized.len(), output_count);
    debug_assert!(normalized.len() <= MAX_GRAPH_EDGES);
    Ok(normalized)
}

fn foreign_aterm_environment_to_strings(
    derivation: &nix_compat::derivation::Derivation,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    let env_bound = derivation.environment.len();
    let mut env = BTreeMap::new();
    for (key, value) in &derivation.environment {
        let value = std::str::from_utf8(value.as_ref()).map_err(|_| {
            diagnostic("non-utf8-foreign-aterm-field", None, "foreign ATerm environment contains non-UTF-8 bytes")
        })?;
        if env.len() >= env_bound {
            return Err(diagnostic("foreign-aterm-env-limit", None, "environment entries exceeded declared count"));
        }
        let replaced = env.insert(key.clone(), value.to_string());
        debug_assert!(replaced.is_none(), "ATerm parser rejects duplicate environment keys");
        debug_assert!(env.len() <= derivation.environment.len());
    }
    Ok(env)
}

fn restore_and_validate_foreign_text(
    value: &str,
    source_prefix: &str,
    field: &str,
) -> Result<String, ImportDiagnostic> {
    let restored = restore_store_prefix(value, NIX_SOURCE_PREFIX, source_prefix);
    validate_embedded_foreign_store_paths(&restored, source_prefix, field)?;
    debug_assert!(source_prefix == NIX_SOURCE_PREFIX || !restored.contains(NIX_STORE_PREFIX_WITH_SLASH));
    debug_assert!(source_prefix == GUIX_SOURCE_PREFIX || !restored.contains("/gnu/store/"));
    Ok(restored)
}

fn validate_embedded_foreign_store_paths(
    value: &str,
    source_prefix: &str,
    field: &str,
) -> Result<(), ImportDiagnostic> {
    let needle = format!("{source_prefix}/");
    let mut search_offset = 0usize;
    let mut reference_count = 0usize;
    while let Some(relative_start) = value[search_offset..].find(&needle) {
        reference_count = reference_count.checked_add(1).ok_or_else(|| {
            diagnostic(
                "foreign-aterm-store-reference-limit-exceeded",
                None,
                &format!("foreign ATerm store reference count overflowed in {field}"),
            )
        })?;
        if reference_count > MAX_ATERM_STORE_REFERENCES_PER_FIELD {
            return Err(diagnostic(
                "foreign-aterm-store-reference-limit-exceeded",
                None,
                &format!("foreign ATerm store reference count exceeds limit in {field}"),
            ));
        }
        let path_start = search_offset.saturating_add(relative_start);
        let component_start = path_start.saturating_add(needle.len());
        let component_tail = &value[component_start..];
        let component_bytes = component_tail.as_bytes();
        let component_end = component_bytes
            .iter()
            .position(|byte| is_foreign_store_path_delimiter(*byte))
            .unwrap_or(component_bytes.len());
        let path_end = component_start.saturating_add(component_end);
        validate_foreign_store_path(&value[path_start..path_end], source_prefix)?;
        debug_assert!(path_end > path_start, "store prefix must make each scan advance");
        search_offset = path_end;
    }
    debug_assert!(reference_count <= MAX_ATERM_STORE_REFERENCES_PER_FIELD);
    debug_assert!(search_offset <= value.len());
    Ok(())
}

fn is_foreign_store_path_delimiter(byte: u8) -> bool {
    byte == b'/'
        || byte == b':'
        || byte == b'"'
        || byte == b'\''
        || byte == b')'
        || byte == b']'
        || byte == b'}'
        || byte == b','
        || byte == b';'
        || byte.is_ascii_whitespace()
}

fn validate_foreign_aterm_closure_inputs(closure: &NixDerivationJsonClosure) -> Result<(), ImportDiagnostic> {
    for (drv_path, node) in closure {
        for input_drv in node.input_drvs.keys() {
            if !closure.contains_key(input_drv) {
                return Err(diagnostic(
                    "missing-foreign-input-derivation",
                    None,
                    &format!("foreign ATerm input is absent from bundle: {input_drv}; referenced by {drv_path}"),
                ));
            }
        }
    }
    debug_assert!(closure.values().all(|node| node.input_drvs.keys().all(|path| closure.contains_key(path))));
    debug_assert!(!closure.is_empty());
    Ok(())
}

fn validate_foreign_store_prefix(source_prefix: &str) -> Result<(), ImportDiagnostic> {
    if source_prefix != NIX_SOURCE_PREFIX && source_prefix != GUIX_SOURCE_PREFIX {
        return Err(diagnostic(
            "unsupported-foreign-store-prefix",
            None,
            "foreign ATerm store prefix must be /nix/store or /gnu/store",
        ));
    }
    Ok(())
}

fn validate_foreign_derivation_path(path: &str, source_prefix: &str) -> Result<(), ImportDiagnostic> {
    validate_foreign_store_path(path, source_prefix)?;
    if !path.ends_with(NIX_DERIVATION_SUFFIX) {
        return Err(diagnostic(
            "invalid-foreign-derivation-path",
            None,
            &format!("foreign derivation path must end in .drv: {path}"),
        ));
    }
    Ok(())
}

fn validate_foreign_store_path(path: &str, source_prefix: &str) -> Result<(), ImportDiagnostic> {
    require_field_limit(path, None, "foreign-store-path")?;
    nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(path.as_bytes(), source_prefix)
        .map_err(|_| {
            diagnostic(
                "invalid-foreign-store-path",
                None,
                &format!("foreign store path is malformed or outside {source_prefix}: {path}"),
            )
        })?;
    Ok(())
}

fn reject_mixed_foreign_store_prefix(
    text: &str,
    source_prefix: &str,
    logical_path: &str,
) -> Result<(), ImportDiagnostic> {
    let other_prefix = if source_prefix == NIX_SOURCE_PREFIX {
        GUIX_SOURCE_PREFIX
    } else {
        NIX_SOURCE_PREFIX
    };
    let other_prefix_with_slash = format!("{other_prefix}/");
    if text.contains(&other_prefix_with_slash) {
        return Err(diagnostic(
            "mixed-foreign-store-prefix",
            None,
            &format!("foreign ATerm input contains {other_prefix} outside declared {source_prefix}: {logical_path}"),
        ));
    }
    Ok(())
}

fn restore_store_prefix(value: &str, from_prefix: &str, to_prefix: &str) -> String {
    if from_prefix == to_prefix {
        return value.to_string();
    }
    let from_prefix_with_slash = format!("{from_prefix}/");
    let to_prefix_with_slash = format!("{to_prefix}/");
    value.replace(&from_prefix_with_slash, &to_prefix_with_slash)
}

#[cfg(test)]
pub(crate) fn normalize_nix_aterm_derivation_closure(
    derivations: BTreeMap<String, nix_compat::derivation::Derivation>,
) -> Result<NixDerivationJsonClosure, ImportDiagnostic> {
    if derivations.is_empty() || derivations.len() > MAX_GRAPH_NODES {
        return Err(diagnostic(
            "nix-derivation-count-out-of-range",
            None,
            "Nix derivation closure size is outside supported limits",
        ));
    }
    let derivation_count = derivations.len();
    let mut closure = BTreeMap::new();
    for (drv_key, derivation) in derivations {
        let drv_path = normalize_nix_store_key(&drv_key)?;
        let normalized_node = normalize_nix_aterm_derivation_node(&drv_path, derivation)?;
        debug_assert!(closure.len() < derivation_count);
        if closure.insert(drv_path, normalized_node).is_some() {
            return Err(diagnostic(
                "duplicate-nix-derivation-path",
                None,
                "Nix ATerm derivation closure contains duplicate derivation paths",
            ));
        }
    }
    debug_assert_eq!(closure.len(), derivation_count);
    debug_assert!(closure.len() <= MAX_GRAPH_NODES);
    Ok(closure)
}

pub(crate) fn select_nix_derivation_json_closure(
    closure: &NixDerivationJsonClosure,
    root_derivation: &str,
) -> Result<NixDerivationJsonClosure, ImportDiagnostic> {
    validate_nix_derivation_path(root_derivation)?;
    if closure.is_empty() || closure.len() > MAX_GRAPH_NODES {
        return Err(diagnostic(
            "nix-derivation-count-out-of-range",
            None,
            "Nix derivation closure size is outside supported limits",
        ));
    }
    if !closure.contains_key(root_derivation) {
        return Err(diagnostic(
            "missing-nix-root-derivation",
            None,
            "selected root derivation is absent from the concrete Nix closure",
        ));
    }
    select_reachable_nix_derivations(closure, root_derivation)
}

pub(crate) fn lower_nix_derivation_json_closure(
    closure: &NixDerivationJsonClosure,
    config: &NixProducerConfig,
) -> Result<NixProducerArtifacts, ImportDiagnostic> {
    lower_prefix_aware_aterm_closure(closure, &AtermProducerConfig {
        source_prefix: NIX_SOURCE_PREFIX.to_string(),
        producer_kind: NIXPKGS_PRODUCER_KIND.to_string(),
        package_name: config.package_name.clone(),
        system: config.system.clone(),
        root_derivation: config.root_derivation.clone(),
        producer_identity: config.producer_identity.clone(),
        producer_revision: config.producer_revision.clone(),
        cache_hints: config.cache_hints.clone(),
        unsupported_metadata_classes: config.unsupported_metadata_classes.clone(),
    })
}

pub(crate) fn lower_prefix_aware_aterm_closure(
    closure: &NixDerivationJsonClosure,
    config: &AtermProducerConfig,
) -> Result<NixProducerArtifacts, ImportDiagnostic> {
    validate_aterm_producer_inputs(closure, config)?;
    let path_to_node_id = foreign_node_id_map(closure, &config.source_prefix)?;
    let root_node_id = path_to_node_id.get(&config.root_derivation).cloned().ok_or_else(|| {
        diagnostic(
            "missing-foreign-root-derivation",
            None,
            "selected root derivation is absent from the concrete foreign closure",
        )
    })?;
    let (nodes, source_payloads) = lower_aterm_nodes(closure, config, &path_to_node_id)?;
    let artifacts = build_aterm_producer_artifacts(closure, config, root_node_id, nodes, source_payloads);
    debug_assert_eq!(artifacts.graph.nodes.len(), closure.len());
    debug_assert_eq!(artifacts.package_index.entries.len(), REQUIRED_HELLO_ROOT_COUNT);
    Ok(artifacts)
}

fn lower_aterm_nodes(
    closure: &NixDerivationJsonClosure,
    config: &AtermProducerConfig,
    path_to_node_id: &BTreeMap<String, String>,
) -> Result<(Vec<ForeignDerivationNode>, BTreeMap<String, SourcePayload>), ImportDiagnostic> {
    let mut source_payloads = BTreeMap::new();
    let mut nodes = Vec::with_capacity(closure.len());
    let lowering_context = AtermLoweringContext {
        path_to_node_id,
        closure,
        config,
    };
    for (drv_path, derivation) in closure {
        nodes.push(lower_aterm_derivation_node(
            AtermNodeLoweringRequest {
                drv_path,
                derivation,
                is_root: drv_path == &config.root_derivation,
            },
            &lowering_context,
            &mut source_payloads,
        )?);
        if source_payloads.len() > MAX_SOURCE_PAYLOADS {
            return Err(diagnostic(
                "source-payload-limit-exceeded",
                None,
                "foreign producer graph exceeds the source payload limit",
            ));
        }
    }
    debug_assert_eq!(nodes.len(), closure.len());
    debug_assert!(source_payloads.len() <= MAX_SOURCE_PAYLOADS);
    Ok((nodes, source_payloads))
}

fn build_aterm_producer_artifacts(
    closure: &NixDerivationJsonClosure,
    config: &AtermProducerConfig,
    root_node_id: String,
    nodes: Vec<ForeignDerivationNode>,
    source_payloads: BTreeMap<String, SourcePayload>,
) -> NixProducerArtifacts {
    let hash_domains = if config.source_prefix == NIX_SOURCE_PREFIX {
        nix_hash_domain_records(closure)
    } else {
        Vec::new()
    };
    let graph = ForeignDerivationGraph {
        schema: GRAPH_SCHEMA.to_string(),
        producer: ProducerSummary {
            kind: config.producer_kind.clone(),
            identity: config.producer_identity.clone(),
            revision: config.producer_revision.clone(),
        },
        source_store_prefixes: vec![config.source_prefix.clone()],
        target_store_prefix: None,
        root_derivation_ids: vec![root_node_id.clone()],
        nodes,
        source_payloads: source_payloads.into_values().collect(),
        unsupported_features: Vec::new(),
        frontend_metadata: Vec::new(),
        hash_domains,
    };
    let package_index = PackageIndex {
        schema: PACKAGE_INDEX_SCHEMA.to_string(),
        entries: vec![PackageIndexEntry {
            name: config.package_name.clone(),
            system: config.system.clone(),
            root_derivation_id: root_node_id,
            aliases: Vec::new(),
            provenance_ref: config.producer_identity.clone(),
            metadata_digest: aterm_package_metadata_digest(config),
            unsupported_metadata_classes: sorted_strings(config.unsupported_metadata_classes.clone()),
        }],
    };
    debug_assert_eq!(graph.nodes.len(), closure.len());
    debug_assert_eq!(package_index.entries.len(), REQUIRED_HELLO_ROOT_COUNT);
    NixProducerArtifacts { graph, package_index }
}

#[cfg(test)]
pub(crate) fn guix_like_hello_fixture() -> (ForeignDerivationGraph, PackageIndex) {
    hello_fixture(HelloFixtureSpec {
        producer_kind: "guix",
        source_prefix: GUIX_SOURCE_PREFIX,
        node_id: GUIX_HELLO_NODE_ID,
        producer_identity: "guix-time-machine:hello",
    })
}

#[cfg(test)]
pub(crate) fn nix_like_hello_fixture() -> (ForeignDerivationGraph, PackageIndex) {
    hello_fixture(HelloFixtureSpec {
        producer_kind: "nix",
        source_prefix: NIX_SOURCE_PREFIX,
        node_id: NIX_HELLO_NODE_ID,
        producer_identity: "nix-derivation-json:hello",
    })
}

#[cfg(test)]
struct HelloFixtureSpec<'a> {
    producer_kind: &'a str,
    source_prefix: &'a str,
    node_id: &'a str,
    producer_identity: &'a str,
}

#[cfg(test)]
fn hello_fixture(spec: HelloFixtureSpec<'_>) -> (ForeignDerivationGraph, PackageIndex) {
    let graph = hello_fixture_graph(&spec);
    let index = hello_fixture_index(&spec);
    debug_assert_eq!(graph.root_derivation_ids.len(), REQUIRED_HELLO_ROOT_COUNT);
    debug_assert_eq!(index.entries.len(), REQUIRED_HELLO_ROOT_COUNT);
    (graph, index)
}

#[cfg(test)]
fn hello_fixture_graph(spec: &HelloFixtureSpec<'_>) -> ForeignDerivationGraph {
    let payload_id = format!("{}-hello-source", spec.producer_kind);
    let store_source = format!("{}/00000000000000000000000000000000-hello-source", spec.source_prefix);
    let output_path = format!("{}/11111111111111111111111111111111-hello", spec.source_prefix);
    let fixed_output_digest = "0".repeat(SHA256_HEX_CHARS);
    let outputs = BTreeMap::from([(OUT_OUTPUT_NAME.to_string(), OutputDeclaration {
        path: output_path.clone(),
        hash: Some(fixed_output_digest.clone()),
    })]);
    let env = BTreeMap::from([
        ("src".to_string(), store_source.clone()),
        ("out".to_string(), output_path.clone()),
    ]);
    let graph = ForeignDerivationGraph {
        schema: GRAPH_SCHEMA.to_string(),
        producer: ProducerSummary {
            kind: spec.producer_kind.to_string(),
            identity: spec.producer_identity.to_string(),
            revision: "fixture-revision".to_string(),
        },
        source_store_prefixes: vec![spec.source_prefix.to_string()],
        target_store_prefix: None,
        root_derivation_ids: vec![spec.node_id.to_string()],
        nodes: vec![ForeignDerivationNode {
            node_id: spec.node_id.to_string(),
            original_derivation: format!("{}/22222222222222222222222222222222-hello.drv", spec.source_prefix),
            name: HELLO_PACKAGE_NAME.to_string(),
            system: HELLO_SYSTEM.to_string(),
            builder: format!("{}/33333333333333333333333333333333-bash/bin/bash", spec.source_prefix),
            args: vec!["-c".to_string(), format!("cp {store_source} $out")],
            env,
            outputs,
            input_derivations: Vec::new(),
            source_refs: vec![SourceRef {
                payload_id: payload_id.clone(),
                field: SOURCE_REF_FIELD.to_string(),
            }],
            fetch_candidates: Vec::new(),
            fixed_output: Some(FixedOutputMetadata {
                algorithm: SHA256_ALGORITHM.to_string(),
                digest: fixed_output_digest,
                recursive: true,
            }),
            builtin: FIXED_OUTPUT_FETCH_BUILTIN.to_string(),
            declared_references: vec![store_source.clone()],
            sandbox_capabilities: Vec::new(),
            unsupported_features: Vec::new(),
            cache_hints: Vec::new(),
        }],
        source_payloads: vec![SourcePayload {
            payload_id,
            kind: "fixed-output-source".to_string(),
            content_ref: store_source,
            embedded_text: None,
            mirrors: vec!["https://mirror.example.invalid/hello.tar.gz".to_string()],
            expected_content_blake3: None,
        }],
        unsupported_features: Vec::new(),
        frontend_metadata: Vec::new(),
        hash_domains: Vec::new(),
    };
    debug_assert_eq!(graph.nodes.len(), REQUIRED_HELLO_ROOT_COUNT);
    debug_assert_eq!(graph.source_payloads.len(), REQUIRED_HELLO_ROOT_COUNT);
    graph
}

#[cfg(test)]
fn hello_fixture_index(spec: &HelloFixtureSpec<'_>) -> PackageIndex {
    PackageIndex {
        schema: PACKAGE_INDEX_SCHEMA.to_string(),
        entries: vec![PackageIndexEntry {
            name: HELLO_PACKAGE_NAME.to_string(),
            system: HELLO_SYSTEM.to_string(),
            root_derivation_id: spec.node_id.to_string(),
            aliases: vec![format!("{}-hello", spec.producer_kind)],
            provenance_ref: spec.producer_identity.to_string(),
            metadata_digest: blake3_hex(spec.producer_identity),
            unsupported_metadata_classes: Vec::new(),
        }],
    }
}

fn normalize_versioned_nix_derivations(
    export: NixDerivationJsonVersionedExport,
) -> Result<NixDerivationJsonClosure, ImportDiagnostic> {
    if export.derivations.is_empty() || export.derivations.len() > MAX_GRAPH_NODES {
        return Err(diagnostic(
            "nix-derivation-count-out-of-range",
            None,
            "Nix derivation export size is outside supported limits",
        ));
    }
    let derivation_count = export.derivations.len();
    let mut closure = BTreeMap::new();
    for (drv_key, node) in export.derivations {
        let drv_path = normalize_nix_store_key(&drv_key)?;
        let mut env = normalize_nix_env(node.env);
        merge_nix_structured_attrs(&mut env, node.structured_attrs)?;
        let outputs = normalize_nix_outputs(node.outputs, &env)?;
        let normalized_node = NixDerivationJsonNode {
            name: node.name,
            system: node.system,
            builder: normalize_nix_path_field(&node.builder)?,
            args: node.args,
            env,
            outputs,
            input_drvs: normalize_versioned_input_drvs(node.inputs.drvs)?,
            input_srcs: normalize_nix_store_paths(node.inputs.srcs)?,
        };
        if closure.len() >= derivation_count {
            return Err(diagnostic("nix-derivation-count-out-of-range", None, "versioned Nix closure exceeded input"));
        }
        if closure.insert(drv_path, normalized_node).is_some() {
            return Err(diagnostic(
                "duplicate-nix-derivation-path",
                None,
                "versioned Nix derivation export contains duplicate derivation paths",
            ));
        }
    }
    debug_assert_eq!(closure.len(), derivation_count);
    debug_assert!(closure.len() <= MAX_GRAPH_NODES);
    Ok(closure)
}

fn normalize_versioned_input_drvs(
    input_drvs: BTreeMap<String, NixDerivationJsonInput>,
) -> Result<BTreeMap<String, NixDerivationJsonInput>, ImportDiagnostic> {
    let input_count = input_drvs.len();
    let mut normalized = BTreeMap::new();
    for (input_drv, input) in input_drvs {
        let drv_path = normalize_nix_store_key(&input_drv)?;
        if normalized.len() >= input_count {
            return Err(diagnostic("nix-derivation-count-out-of-range", None, "normalized Nix inputs exceeded input"));
        }
        normalized.insert(drv_path, input);
    }
    Ok(normalized)
}

fn normalize_nix_outputs(
    outputs: BTreeMap<String, NixDerivationJsonOutput>,
    env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, NixDerivationJsonOutput>, ImportDiagnostic> {
    let output_count = outputs.len();
    let mut normalized = BTreeMap::new();
    for (output_name, mut output) in outputs {
        let path = output
            .path
            .as_deref()
            .or_else(|| env.get(&output_name).map(String::as_str))
            .or_else(|| {
                if output_name == OUT_OUTPUT_NAME {
                    env.get(OUT_OUTPUT_NAME).map(String::as_str)
                } else {
                    None
                }
            })
            .ok_or_else(|| diagnostic("missing-nix-output-path", None, "Nix output is missing a path"))?;
        output.path = Some(normalize_nix_path_field(path)?);
        if normalized.len() >= output_count {
            return Err(diagnostic("nix-output-count-out-of-range", None, "normalized Nix outputs exceeded input"));
        }
        normalized.insert(output_name, output);
    }
    debug_assert_eq!(normalized.len(), output_count);
    debug_assert!(normalized.len() <= MAX_GRAPH_NODES);
    Ok(normalized)
}

fn normalize_nix_store_paths(paths: Vec<String>) -> Result<Vec<String>, ImportDiagnostic> {
    paths.into_iter().map(|path| normalize_nix_path_field(&path)).collect()
}

fn normalize_nix_env(env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.into_iter().map(|(key, value)| (key, normalize_nix_embedded_store_paths(&value))).collect()
}

fn merge_nix_structured_attrs(
    env: &mut BTreeMap<String, String>,
    structured_attrs: Option<serde_json::Value>,
) -> Result<(), ImportDiagnostic> {
    let Some(structured_attrs) = structured_attrs else {
        return Ok(());
    };
    if !structured_attrs.is_object() {
        return Err(diagnostic(
            "nix-structured-attrs-invalid",
            None,
            "Nix structured attributes must be a JSON object",
        ));
    }
    let normalized = normalize_nix_structured_attr_value(structured_attrs);
    let encoded = serde_json::to_string(&normalized).map_err(|error| {
        diagnostic(
            "nix-structured-attrs-invalid",
            None,
            &format!("Nix structured attributes cannot be encoded: {error}"),
        )
    })?;
    if encoded.len() > MAX_STRUCTURED_ATTRS_BYTES {
        return Err(diagnostic("field-limit-exceeded", None, "Nix structured attributes exceed the byte limit"));
    }
    if env.insert(NIX_STRUCTURED_ATTRS_ENV.to_string(), encoded).is_some() {
        return Err(diagnostic(
            "nix-structured-attrs-collision",
            None,
            "Nix derivation export contains both structuredAttrs and __json",
        ));
    }
    debug_assert!(env.contains_key(NIX_STRUCTURED_ATTRS_ENV));
    Ok(())
}

fn normalize_nix_structured_attr_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(value) => serde_json::Value::String(normalize_nix_embedded_store_paths(&value)),
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(normalize_nix_structured_attr_value).collect())
        }
        serde_json::Value::Object(values) => serde_json::Value::Object(
            values.into_iter().map(|(key, value)| (key, normalize_nix_structured_attr_value(value))).collect(),
        ),
        scalar => scalar,
    }
}

fn select_reachable_nix_derivations(
    closure: &NixDerivationJsonClosure,
    root_derivation: &str,
) -> Result<NixDerivationJsonClosure, ImportDiagnostic> {
    let mut selected = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![root_derivation.to_string()];
    while let Some(drv_path) = pending.pop() {
        if !seen.insert(drv_path.clone()) {
            continue;
        }
        let derivation = closure.get(&drv_path).ok_or_else(|| {
            diagnostic(
                "missing-nix-input-derivation",
                None,
                &format!("reachable Nix input derivation is absent from bundle: {drv_path}"),
            )
        })?;
        for input_drv in derivation.input_drvs.keys() {
            if pending.len() >= MAX_GRAPH_NODES {
                return Err(diagnostic(
                    "nix-derivation-count-out-of-range",
                    None,
                    "reachable Nix closure exceeds limit",
                ));
            }
            pending.push(input_drv.clone());
        }
        if selected.len() >= closure.len() {
            return Err(diagnostic("nix-derivation-count-out-of-range", None, "reachable Nix closure exceeds input"));
        }
        selected.insert(drv_path, derivation.clone());
    }
    debug_assert!(selected.contains_key(root_derivation));
    debug_assert!(selected.len() <= closure.len());
    Ok(selected)
}

#[cfg(test)]
fn normalize_nix_aterm_derivation_node(
    drv_path: &str,
    derivation: nix_compat::derivation::Derivation,
) -> Result<NixDerivationJsonNode, ImportDiagnostic> {
    let raw_env = nix_aterm_environment_to_strings(&derivation)?;
    let env = normalize_nix_env(raw_env);
    let name = env.get("name").cloned().unwrap_or_else(|| nix_derivation_name_from_path(drv_path));
    let outputs = normalize_nix_outputs(nix_aterm_outputs_to_json(derivation.outputs), &env)?;
    Ok(NixDerivationJsonNode {
        name,
        system: derivation.system,
        builder: normalize_nix_path_field(&derivation.builder)?,
        args: derivation.arguments,
        env,
        outputs,
        input_drvs: nix_aterm_input_derivations_to_json(derivation.input_derivations),
        input_srcs: nix_aterm_input_sources_to_json(derivation.input_sources),
    })
}

#[cfg(test)]
fn nix_aterm_environment_to_strings(
    derivation: &nix_compat::derivation::Derivation,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    let environment_count = derivation.environment.len();
    let mut env = BTreeMap::new();
    for (key, value) in &derivation.environment {
        let value = std::str::from_utf8(value.as_ref()).map_err(|_| {
            diagnostic("non-utf8-nix-derivation-env", None, "Nix derivation environment contains non-UTF-8 bytes")
        })?;
        if env.len() >= environment_count {
            return Err(diagnostic(
                "nix-environment-count-out-of-range",
                None,
                "normalized Nix environment exceeded input",
            ));
        }
        env.insert(key.clone(), value.to_string());
    }
    Ok(env)
}

#[cfg(test)]
fn nix_aterm_outputs_to_json(
    outputs: BTreeMap<String, nix_compat::derivation::Output>,
) -> BTreeMap<String, NixDerivationJsonOutput> {
    outputs
        .into_iter()
        .map(|(name, output)| {
            let (hash, hash_algo) = nix_aterm_output_hash_fields(output.ca_hash.as_ref());
            let path = output.path.map(|path| path.to_absolute_path());
            (name, NixDerivationJsonOutput {
                path,
                hash,
                hash_algo,
                method: None,
            })
        })
        .collect()
}

fn nix_aterm_output_hash_fields(hash: Option<&nix_compat::nixhash::CAHash>) -> (Option<String>, Option<String>) {
    let Some(hash) = hash else {
        return (None, None);
    };
    match hash {
        nix_compat::nixhash::CAHash::Flat(digest) => {
            (Some(HEXLOWER.encode(digest.digest_as_bytes())), Some(digest.algo().to_string()))
        }
        nix_compat::nixhash::CAHash::Nar(digest) => {
            (Some(HEXLOWER.encode(digest.digest_as_bytes())), Some(format!("r:{}", digest.algo())))
        }
        nix_compat::nixhash::CAHash::Text(digest) => (Some(HEXLOWER.encode(digest.as_ref())), Some("text".to_string())),
    }
}

#[cfg(test)]
fn nix_aterm_input_derivations_to_json(
    input_drvs: BTreeMap<nix_compat::store_path::StorePath<String>, BTreeSet<String>>,
) -> BTreeMap<String, NixDerivationJsonInput> {
    input_drvs
        .into_iter()
        .map(|(drv_path, outputs)| {
            (drv_path.to_absolute_path(), NixDerivationJsonInput {
                outputs: outputs.into_iter().collect(),
            })
        })
        .collect()
}

#[cfg(test)]
fn nix_aterm_input_sources_to_json(input_srcs: BTreeSet<nix_compat::store_path::StorePath<String>>) -> Vec<String> {
    input_srcs.into_iter().map(|source| source.to_absolute_path()).collect()
}

fn nix_derivation_name_from_path(drv_path: &str) -> String {
    let basename = drv_path.rsplit('/').next().unwrap_or(drv_path);
    let component = basename.strip_suffix(NIX_DERIVATION_SUFFIX).unwrap_or(basename);
    if component.len() > NIX_STORE_BASENAME_HASH_CHARS
        && component.as_bytes().get(NIX_STORE_BASENAME_HASH_CHARS) == Some(&b'-')
        && let Some(name) = component.get(NIX_STORE_BASENAME_HASH_CHARS.saturating_add(1)..)
    {
        return name.to_string();
    }
    component.to_string()
}

fn normalize_nix_embedded_store_paths(value: &str) -> String {
    value
        .split(':')
        .map(|segment| {
            if looks_like_store_basename(segment) {
                format!("{NIX_STORE_PREFIX_WITH_SLASH}{segment}")
            } else {
                segment.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(":")
}

fn normalize_nix_path_field(path: &str) -> Result<String, ImportDiagnostic> {
    if path.starts_with(NIX_STORE_PREFIX_WITH_SLASH) {
        validate_nix_store_path(path)?;
        return Ok(path.to_string());
    }
    if looks_like_store_basename(path) {
        let normalized = format!("{NIX_STORE_PREFIX_WITH_SLASH}{path}");
        validate_nix_store_path(&normalized)?;
        return Ok(normalized);
    }
    Ok(path.to_string())
}

fn normalize_nix_store_key(key: &str) -> Result<String, ImportDiagnostic> {
    if key.starts_with(NIX_STORE_PREFIX_WITH_SLASH) {
        validate_nix_derivation_path(key)?;
        return Ok(key.to_string());
    }
    let normalized = format!("{NIX_STORE_PREFIX_WITH_SLASH}{key}");
    validate_nix_derivation_path(&normalized)?;
    Ok(normalized)
}

fn looks_like_store_basename(value: &str) -> bool {
    let Some((digest, name)) = value.split_once('-') else {
        return false;
    };
    digest.len() == NIX_STORE_BASENAME_HASH_CHARS
        && digest.bytes().all(|byte| NIX_BASE32_ALPHABET.contains(&byte))
        && !name.is_empty()
        && !name.contains('/')
}

fn validate_aterm_producer_inputs(
    closure: &NixDerivationJsonClosure,
    config: &AtermProducerConfig,
) -> Result<(), ImportDiagnostic> {
    validate_foreign_store_prefix(&config.source_prefix)?;
    if closure.is_empty() || closure.len() > MAX_GRAPH_NODES {
        return Err(diagnostic(
            "foreign-derivation-count-out-of-range",
            None,
            "foreign derivation closure size is outside supported limits",
        ));
    }
    require_field_limit(&config.package_name, None, "foreign-package-name")?;
    require_field_limit(&config.system, None, "foreign-system")?;
    require_field_limit(&config.root_derivation, None, "foreign-root-derivation")?;
    require_field_limit(&config.producer_kind, None, "foreign-producer-kind")?;
    require_field_limit(&config.producer_identity, None, "foreign-producer-identity")?;
    require_field_limit(&config.producer_revision, None, "foreign-producer-revision")?;
    if config.producer_kind.is_empty() {
        return Err(diagnostic("missing-foreign-producer-kind", None, "foreign producer kind must not be empty"));
    }
    validate_foreign_derivation_path(&config.root_derivation, &config.source_prefix)?;
    validate_aterm_cache_hints(config)?;
    for drv_path in closure.keys() {
        validate_foreign_derivation_path(drv_path, &config.source_prefix)?;
    }
    if !closure.contains_key(&config.root_derivation) {
        return Err(diagnostic(
            "missing-foreign-root-derivation",
            None,
            "selected root derivation is absent from the concrete foreign closure",
        ));
    }
    debug_assert!(!closure.is_empty());
    debug_assert!(closure.len() <= MAX_GRAPH_NODES);
    Ok(())
}

fn validate_aterm_cache_hints(config: &AtermProducerConfig) -> Result<(), ImportDiagnostic> {
    if config.cache_hints.len() > MAX_CACHE_HINTS {
        return Err(diagnostic(
            "cache-hint-limit-exceeded",
            None,
            "foreign producer config declares too many cache hints",
        ));
    }
    for hint in &config.cache_hints {
        require_field_limit(&hint.cache_url, None, "foreign-cache-url")?;
        require_field_limit(&hint.trust_scope, None, "foreign-cache-trust-scope")?;
        if hint.trust_scope.is_empty() {
            return Err(diagnostic("missing-cache-trust-scope", None, "cache hint is missing a trust scope"));
        }
    }
    debug_assert!(config.cache_hints.len() <= MAX_CACHE_HINTS);
    debug_assert!(config.cache_hints.iter().all(|hint| !hint.trust_scope.is_empty()));
    Ok(())
}

fn foreign_node_id_map(
    closure: &NixDerivationJsonClosure,
    source_prefix: &str,
) -> Result<BTreeMap<String, String>, ImportDiagnostic> {
    let mut path_to_node_id = BTreeMap::new();
    let mut node_ids = BTreeSet::new();
    for drv_path in closure.keys() {
        let node_id = foreign_node_id(drv_path, source_prefix)?;
        if !node_ids.insert(node_id.clone()) {
            return Err(diagnostic(
                "duplicate-foreign-node-id",
                None,
                "foreign derivation paths produce duplicate node IDs",
            ));
        }
        if path_to_node_id.len() >= closure.len() {
            return Err(diagnostic("foreign-derivation-count-out-of-range", None, "foreign node IDs exceeded closure"));
        }
        path_to_node_id.insert(drv_path.clone(), node_id);
    }
    debug_assert_eq!(path_to_node_id.len(), closure.len());
    debug_assert_eq!(node_ids.len(), closure.len());
    Ok(path_to_node_id)
}

struct AtermLoweringContext<'a> {
    path_to_node_id: &'a BTreeMap<String, String>,
    closure: &'a NixDerivationJsonClosure,
    config: &'a AtermProducerConfig,
}

struct AtermNodeLoweringRequest<'a> {
    drv_path: &'a str,
    derivation: &'a NixDerivationJsonNode,
    is_root: bool,
}

fn lower_aterm_derivation_node(
    request: AtermNodeLoweringRequest<'_>,
    context: &AtermLoweringContext<'_>,
    source_payloads: &mut BTreeMap<String, SourcePayload>,
) -> Result<ForeignDerivationNode, ImportDiagnostic> {
    let node_id = context.path_to_node_id.get(request.drv_path).cloned().ok_or_else(|| {
        diagnostic("missing-foreign-node-id", None, "foreign derivation path was not assigned a node ID")
    })?;
    let derivation = request.derivation;
    let outputs = lower_aterm_outputs(&derivation.outputs, &context.config.source_prefix)?;
    let fixed_output = nix_fixed_output_metadata(&derivation.outputs, &derivation.env)?;
    let input_derivations = lower_nix_input_derivations(&derivation.input_drvs, context.path_to_node_id)?;
    let source_refs = lower_aterm_source_refs(&derivation.input_srcs, source_payloads, context.config)?;
    let builtin = foreign_aterm_builtin(&context.config.source_prefix, fixed_output.is_some(), &derivation.builder);
    let fetch_candidates = if builtin == FIXED_OUTPUT_FETCH_BUILTIN {
        normalize_nix_fetch_candidates(&derivation.env)?
    } else {
        Vec::new()
    };
    let mut canonical_env = derivation.env.clone();
    if let Some(primary) = fetch_candidates.first() {
        canonical_env.remove(NIX_URLS_ENV);
        canonical_env.remove(NIX_STRUCTURED_ATTRS_ENV);
        canonical_env.insert(NIX_URL_ENV.to_string(), primary.clone());
    }
    let declared_references = nix_declared_references(&derivation.input_drvs, &derivation.input_srcs, context.closure)?;
    let cache_hints = if request.is_root {
        context.config.cache_hints.to_vec()
    } else {
        Vec::new()
    };
    let lowered = ForeignDerivationNode {
        node_id,
        original_derivation: request.drv_path.to_string(),
        name: derivation.name.clone(),
        system: derivation.system.clone(),
        builder: derivation.builder.clone(),
        args: derivation.args.clone(),
        env: canonical_env,
        outputs,
        input_derivations,
        source_refs,
        fetch_candidates,
        fixed_output: fixed_output.clone(),
        builtin,
        declared_references,
        sandbox_capabilities: Vec::new(),
        unsupported_features: Vec::new(),
        cache_hints,
    };
    debug_assert_eq!(lowered.original_derivation, request.drv_path);
    debug_assert_eq!(lowered.outputs.len(), derivation.outputs.len());
    Ok(lowered)
}

fn lower_aterm_outputs(
    outputs: &BTreeMap<String, NixDerivationJsonOutput>,
    source_prefix: &str,
) -> Result<BTreeMap<String, OutputDeclaration>, ImportDiagnostic> {
    if outputs.is_empty() {
        return Err(diagnostic("missing-output-declaration", None, "foreign derivation has no outputs"));
    }
    let output_count = outputs.len();
    let mut lowered = BTreeMap::new();
    for (name, output) in outputs {
        let path = nix_output_path(output)?;
        validate_foreign_store_path(path, source_prefix)?;
        if lowered.len() >= output_count {
            return Err(diagnostic(
                "foreign-output-count-out-of-range",
                None,
                "lowered foreign outputs exceeded input",
            ));
        }
        lowered.insert(name.clone(), OutputDeclaration {
            path: path.to_string(),
            hash: output.hash.clone(),
        });
    }
    debug_assert_eq!(lowered.len(), output_count);
    debug_assert!(!lowered.is_empty());
    Ok(lowered)
}

fn nix_output_path(output: &NixDerivationJsonOutput) -> Result<&str, ImportDiagnostic> {
    output
        .path
        .as_deref()
        .ok_or_else(|| diagnostic("missing-nix-output-path", None, "Nix output is missing a path"))
}

fn lower_nix_input_derivations(
    input_drvs: &BTreeMap<String, NixDerivationJsonInput>,
    path_to_node_id: &BTreeMap<String, String>,
) -> Result<Vec<InputDerivationEdge>, ImportDiagnostic> {
    let mut edges = Vec::with_capacity(MAX_GRAPH_EDGES);
    for (input_drv, input) in input_drvs {
        let input_node_id = path_to_node_id.get(input_drv).ok_or_else(|| {
            diagnostic("dangling-nix-input-derivation", None, "Nix input derivation is absent from closure")
        })?;
        if input.outputs.is_empty() {
            return Err(diagnostic("missing-nix-input-output", None, "Nix input derivation has no output names"));
        }
        for output_name in sorted_strings(input.outputs.clone()) {
            if edges.len() >= MAX_GRAPH_EDGES {
                return Err(diagnostic("edge-limit-exceeded", None, "Nix input derivation edge count exceeds limit"));
            }
            edges.push(InputDerivationEdge {
                node_id: input_node_id.clone(),
                output_name,
            });
        }
    }
    edges.sort();
    debug_assert!(edges.len() <= MAX_GRAPH_EDGES);
    debug_assert!(edges.iter().all(|edge| path_to_node_id.values().any(|node_id| node_id == &edge.node_id)));
    Ok(edges)
}

fn lower_aterm_source_refs(
    input_srcs: &[String],
    source_payloads: &mut BTreeMap<String, SourcePayload>,
    config: &AtermProducerConfig,
) -> Result<Vec<SourceRef>, ImportDiagnostic> {
    let mut refs = Vec::with_capacity(input_srcs.len());
    for input_src in sorted_strings(input_srcs.to_vec()) {
        validate_foreign_store_path(&input_src, &config.source_prefix)?;
        let payload_id = foreign_source_payload_id(&input_src, &config.source_prefix);
        source_payloads.entry(payload_id.clone()).or_insert_with(|| SourcePayload {
            payload_id: payload_id.clone(),
            kind: format!("{}-input-source", foreign_store_namespace(&config.source_prefix)),
            content_ref: input_src.clone(),
            embedded_text: None,
            mirrors: Vec::new(),
            expected_content_blake3: None,
        });
        debug_assert!(refs.len() < input_srcs.len());
        refs.push(SourceRef {
            payload_id,
            field: SOURCE_REF_FIELD.to_string(),
        });
    }
    refs.sort();
    debug_assert_eq!(refs.len(), input_srcs.len());
    debug_assert!(refs.len() <= MAX_SOURCE_PAYLOADS);
    Ok(refs)
}

fn nix_fixed_output_metadata(
    outputs: &BTreeMap<String, NixDerivationJsonOutput>,
    env: &BTreeMap<String, String>,
) -> Result<Option<FixedOutputMetadata>, ImportDiagnostic> {
    let env_algorithm = env.get(OUTPUT_HASH_ALGO_ENV).map(String::as_str).filter(|algorithm| !algorithm.is_empty());
    let env_mode = env.get(OUTPUT_HASH_MODE_ENV).map(String::as_str).filter(|mode| !mode.is_empty());
    let mut metadata: Option<FixedOutputMetadata> = None;
    for output in outputs.values() {
        let Some(digest) = output.hash.as_ref() else {
            continue;
        };
        let candidate = nix_output_fixed_output_metadata(output, digest, env_algorithm, env_mode)?;
        if let Some(existing) = metadata.as_ref() {
            if existing != &candidate {
                return Err(diagnostic(
                    "conflicting-fixed-output-hashes",
                    None,
                    "Nix derivation outputs declare conflicting fixed-output hashes",
                ));
            }
        } else {
            metadata = Some(candidate);
        }
    }
    debug_assert!(metadata.is_none() || !outputs.is_empty());
    debug_assert!(metadata.as_ref().is_none_or(|value| !value.digest.is_empty()));
    Ok(metadata)
}

/// Derive one fixed-output metadata record from a declared digest and its companion fields.
///
/// Nix v4 derivation JSON records the digest as an SRI string (`sha256-…`, `sha512-…`) with a
/// `method` (`flat`/`nar`) and no `hashAlgo`; the legacy shape records lowercase hex plus
/// `hashAlgo` (optionally `r:`-prefixed for recursion) and `outputHashMode` in the environment.
fn resolve_fixed_output_recursion(
    method_declared: Option<&str>,
    env_mode: Option<&str>,
    is_declared_recursive: bool,
) -> Result<bool, ImportDiagnostic> {
    let method_recursive = match method_declared {
        Some(NAR_OUTPUT_HASH_METHOD) => Some(true),
        Some(FLAT_OUTPUT_HASH_METHOD) => Some(false),
        Some(other) => {
            return Err(diagnostic(
                "unsupported-fixed-output-method",
                None,
                &format!("Nix derivation declares an unsupported fixed-output method: {other}"),
            ));
        }
        None => None,
    };
    let mode_recursive = match env_mode {
        None => None,
        Some(RECURSIVE_OUTPUT_HASH_MODE) => Some(true),
        Some(FLAT_OUTPUT_HASH_MODE) => Some(false),
        Some(_) => {
            return Err(diagnostic(
                "unsupported-fixed-output-hash-mode",
                None,
                "Nix derivation declares an unsupported fixed-output hash mode",
            ));
        }
    };
    if let (Some(method), Some(mode)) = (method_recursive, mode_recursive)
        && method != mode
    {
        return Err(diagnostic(
            "conflicting-fixed-output-method-mode",
            None,
            "Nix derivation fixed-output method and outputHashMode declare conflicting recursion",
        ));
    }
    if let (true, Some(false)) = (is_declared_recursive, method_recursive.or(mode_recursive)) {
        return Err(diagnostic(
            "conflicting-fixed-output-hash-mode",
            None,
            "Nix derivation hash algorithm and method declare conflicting fixed-output modes",
        ));
    }
    Ok(method_recursive.or(mode_recursive).unwrap_or(is_declared_recursive))
}

fn nix_output_fixed_output_metadata(
    output: &NixDerivationJsonOutput,
    digest: &str,
    env_algorithm: Option<&str>,
    env_mode: Option<&str>,
) -> Result<FixedOutputMetadata, ImportDiagnostic> {
    assert!(!digest.is_empty(), "fixed-output digest must be non-empty");
    assert!(output.hash.is_some(), "fixed-output metadata is derived only from a hashed output");
    let sri_algorithm =
        digest.split_once('-').map(|(algorithm, _)| algorithm).filter(|algorithm| !algorithm.is_empty());
    let method_declared = output.method.as_deref().filter(|method| !method.is_empty());
    if sri_algorithm.is_none() && method_declared.is_none() {
        let legacy_algorithm = output
            .hash_algo
            .as_deref()
            .filter(|algorithm| !algorithm.is_empty())
            .or(env_algorithm)
            .unwrap_or(SHA256_ALGORITHM);
        let (algorithm, is_recursive) = parse_nix_fixed_output_hash(legacy_algorithm, env_mode)?;
        return Ok(FixedOutputMetadata {
            algorithm,
            digest: digest.to_string(),
            recursive: is_recursive,
        });
    }
    let declared = output
        .hash_algo
        .as_deref()
        .filter(|algorithm| !algorithm.is_empty())
        .or(env_algorithm)
        .map(parse_nix_hash_algorithm);
    let (algorithm, is_declared_recursive) = match declared {
        Some((declared_algorithm, is_declared_recursive)) => {
            if let Some(sri_algorithm) = sri_algorithm
                && declared_algorithm != sri_algorithm
            {
                return Err(diagnostic(
                    "conflicting-fixed-output-hash-algorithm",
                    None,
                    "Nix derivation fixed-output SRI hash algorithm differs from declared metadata",
                ));
            }
            (sri_algorithm.map_or(declared_algorithm, ToString::to_string), is_declared_recursive)
        }
        None => (sri_algorithm.map_or_else(|| SHA256_ALGORITHM.to_string(), ToString::to_string), false),
    };
    let is_recursive = resolve_fixed_output_recursion(method_declared, env_mode, is_declared_recursive)?;
    debug_assert!(!algorithm.is_empty());
    debug_assert!(sri_algorithm.is_none() || algorithm == sri_algorithm.unwrap_or_default());
    Ok(FixedOutputMetadata {
        algorithm,
        digest: digest.to_string(),
        recursive: is_recursive,
    })
}

fn parse_nix_fixed_output_hash(
    hash_algo: &str,
    output_hash_mode: Option<&str>,
) -> Result<(String, bool), ImportDiagnostic> {
    assert!(!hash_algo.is_empty(), "fixed-output hash algorithm must not be empty");
    let (algorithm, algorithm_marks_recursive) = parse_nix_hash_algorithm(hash_algo);
    let mode_marks_recursive = match output_hash_mode {
        None => None,
        Some(RECURSIVE_OUTPUT_HASH_MODE) => Some(true),
        Some(FLAT_OUTPUT_HASH_MODE) => Some(false),
        Some(_) => {
            return Err(diagnostic(
                "unsupported-fixed-output-hash-mode",
                None,
                "Nix derivation declares an unsupported fixed-output hash mode",
            ));
        }
    };
    if algorithm_marks_recursive && mode_marks_recursive == Some(false) {
        return Err(diagnostic(
            "conflicting-fixed-output-hash-mode",
            None,
            "Nix derivation hash algorithm and outputHashMode declare conflicting fixed-output modes",
        ));
    }
    debug_assert!(!algorithm.is_empty());
    Ok((algorithm, mode_marks_recursive.unwrap_or(algorithm_marks_recursive)))
}

fn parse_nix_hash_algorithm(hash_algo: &str) -> (String, bool) {
    if let Some(stripped) = hash_algo.strip_prefix("r:") {
        return (stripped.to_string(), true);
    }
    (hash_algo.to_string(), false)
}

fn nix_declared_references(
    input_drvs: &BTreeMap<String, NixDerivationJsonInput>,
    input_srcs: &[String],
    closure: &NixDerivationJsonClosure,
) -> Result<Vec<String>, ImportDiagnostic> {
    let mut references = input_srcs.to_vec();
    for (input_drv, input) in input_drvs {
        let input_derivation = closure.get(input_drv).ok_or_else(|| {
            diagnostic("dangling-nix-input-derivation", None, "Nix input derivation is absent from closure")
        })?;
        for output_name in &input.outputs {
            let output = input_derivation.outputs.get(output_name).ok_or_else(|| {
                diagnostic("dangling-nix-input-output", None, "Nix input output is absent from closure")
            })?;
            references.push(nix_output_path(output)?.to_string());
        }
    }
    Ok(sorted_strings(references))
}

fn foreign_node_id(drv_path: &str, source_prefix: &str) -> Result<String, ImportDiagnostic> {
    let component = drv_path.rsplit('/').next().filter(|component| !component.is_empty()).ok_or_else(|| {
        diagnostic("invalid-foreign-derivation-path", None, "foreign derivation path has no basename")
    })?;
    let node_id = format!("{}:{component}", foreign_store_namespace(source_prefix));
    debug_assert!(node_id.contains(':'));
    debug_assert!(node_id.ends_with(component));
    Ok(node_id)
}

fn foreign_source_payload_id(input_src: &str, source_prefix: &str) -> String {
    let digest = blake3_hex(input_src);
    let short_digest = &digest[..SOURCE_PAYLOAD_HASH_HEX_CHARS];
    format!("{}-source:{short_digest}", foreign_store_namespace(source_prefix))
}

fn normalize_nix_fetch_candidates(env: &BTreeMap<String, String>) -> Result<Vec<String>, ImportDiagnostic> {
    if env.contains_key(MANTLE_FOREIGN_CANDIDATES_ENV) {
        return Err(diagnostic(
            "reserved-fetch-candidate-field",
            None,
            "foreign input cannot set Mantle's private fetch candidate field",
        ));
    }
    let direct_url = env.get(NIX_URL_ENV);
    let direct_urls = env.get(NIX_URLS_ENV);
    if direct_url.is_some_and(|value| value.trim().is_empty())
        || direct_urls.is_some_and(|value| value.trim().is_empty())
    {
        return Err(diagnostic(
            "empty-nix-fetch-candidate-field",
            None,
            "Nix fetch candidate fields must not be empty or whitespace-only",
        ));
    }
    let candidates = if let Some(structured) = env.get(NIX_STRUCTURED_ATTRS_ENV) {
        if direct_url.is_some() || direct_urls.is_some() {
            return Err(diagnostic(
                "conflicting-nix-fetch-candidate-surfaces",
                None,
                "structured Nix candidate data conflicts with top-level candidate fields",
            ));
        }
        normalize_structured_nix_fetch_candidates(structured)?
    } else if let Some(urls) = direct_urls {
        let candidates = urls.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        if direct_url.is_some_and(|url| candidates.first() != Some(url)) {
            return Err(diagnostic(
                "conflicting-nix-fetch-primary",
                None,
                "Nix url must match the first unstructured urls candidate",
            ));
        }
        candidates
    } else {
        direct_url.cloned().into_iter().collect()
    };
    validate_nix_fetch_candidates(candidates)
}

fn normalize_structured_nix_fetch_candidates(encoded: &str) -> Result<Vec<String>, ImportDiagnostic> {
    require_byte_limit(encoded, MAX_STRUCTURED_ATTRS_BYTES, None, "structured_attrs")?;
    let value = serde_json::from_str::<serde_json::Value>(encoded).map_err(|_| {
        diagnostic("malformed-nix-fetch-candidates", None, "Nix structured attributes are not valid JSON")
    })?;
    let object = value.as_object().ok_or_else(|| {
        diagnostic("malformed-nix-fetch-candidates", None, "Nix structured attributes must be an object")
    })?;
    let structured_url = object.get(NIX_URL_ENV).map(structured_candidate_string).transpose()?;
    let structured_urls = object.get(NIX_URLS_ENV).map(structured_candidate_array).transpose()?;
    let candidates = structured_urls.unwrap_or_else(|| structured_url.clone().into_iter().collect());
    if structured_url.is_some_and(|url| candidates.first() != Some(&url)) {
        return Err(diagnostic(
            "conflicting-nix-fetch-primary",
            None,
            "structured Nix url must match the first urls candidate",
        ));
    }
    Ok(candidates)
}

fn structured_candidate_string(value: &serde_json::Value) -> Result<String, ImportDiagnostic> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| diagnostic("non-string-nix-fetch-candidate", None, "structured Nix url must be a string"))
}

fn structured_candidate_array(value: &serde_json::Value) -> Result<Vec<String>, ImportDiagnostic> {
    let values = value
        .as_array()
        .ok_or_else(|| diagnostic("malformed-nix-fetch-candidates", None, "structured Nix urls must be an array"))?;
    values.iter().map(structured_candidate_string).collect()
}

fn validate_nix_fetch_candidates(candidates: Vec<String>) -> Result<Vec<String>, ImportDiagnostic> {
    if candidates.is_empty() || candidates.len() > MAX_MIRROR_CANDIDATES {
        return Err(diagnostic(
            "nix-fetch-candidate-count-invalid",
            None,
            "Nix fetch candidate count is outside supported limits",
        ));
    }
    let mut seen = BTreeSet::new();
    for candidate in &candidates {
        require_field_limit(candidate, None, "nix_fetch_candidate")?;
        let parsed = url::Url::parse(candidate)
            .map_err(|_| diagnostic("invalid-nix-fetch-candidate", None, "Nix fetch candidate is not a valid URL"))?;
        if !matches!(parsed.scheme(), "http" | "https" | "file") {
            return Err(diagnostic(
                "unsupported-nix-fetch-candidate-scheme",
                None,
                "Nix fetch candidate scheme is unsupported or requires producer expansion",
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(diagnostic(
                "credential-bearing-nix-fetch-candidate",
                None,
                "Nix fetch candidates must not contain URL userinfo",
            ));
        }
        if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_none() {
            return Err(diagnostic(
                "invalid-nix-fetch-candidate",
                None,
                "HTTP Nix fetch candidates must name an authority",
            ));
        }
        if !seen.insert(candidate) {
            return Err(diagnostic("duplicate-nix-fetch-candidate", None, "Nix fetch candidates contain a duplicate"));
        }
    }
    debug_assert!(!candidates.is_empty());
    debug_assert!(candidates.len() <= MAX_MIRROR_CANDIDATES);
    Ok(candidates)
}

fn foreign_aterm_builtin(source_prefix: &str, fixed_output: bool, builder: &str) -> String {
    let is_builtin_fetchurl = builder == "builtin:fetchurl" || builder.ends_with("-builtin-fetchurl");
    if fixed_output && is_builtin_fetchurl {
        return FIXED_OUTPUT_FETCH_BUILTIN.to_string();
    }
    format!("{}.derivation", foreign_store_namespace(source_prefix))
}

fn foreign_store_namespace(source_prefix: &str) -> &'static str {
    if source_prefix == NIX_SOURCE_PREFIX {
        "nix"
    } else {
        "guix"
    }
}

fn validate_nix_derivation_path(path: &str) -> Result<(), ImportDiagnostic> {
    validate_nix_store_path(path)?;
    if !path.ends_with(NIX_DERIVATION_SUFFIX) {
        return Err(diagnostic("invalid-nix-derivation-path", None, "Nix derivation path must end in .drv"));
    }
    Ok(())
}

fn validate_nix_store_path(path: &str) -> Result<(), ImportDiagnostic> {
    require_field_limit(path, None, "nix-store-path")?;
    if !path.starts_with(NIX_STORE_PREFIX_WITH_SLASH) {
        return Err(diagnostic("invalid-nix-store-path", None, "Nix path must be under /nix/store"));
    }
    Ok(())
}

fn nix_hash_domain_records(closure: &NixDerivationJsonClosure) -> Vec<HashDomainRecord> {
    let mut records = closure
        .keys()
        .map(|drv_path| HashDomainRecord {
            domain: NIX_COMPATIBLE_HASH_DOMAIN.to_string(),
            kind: DERIVATION_STORE_PATH_HASH_KIND.to_string(),
            algorithm: NIX_STORE_PATH_SHA256_ALGORITHM.to_string(),
            value: drv_path.clone(),
        })
        .collect::<Vec<_>>();
    records.sort();
    records.dedup();
    records
}

fn aterm_package_metadata_digest(config: &AtermProducerConfig) -> String {
    blake3_hex(&format!(
        "{}:{}:{}:{}:{}:{:?}",
        config.producer_kind,
        config.package_name,
        config.system,
        config.root_derivation,
        config.producer_identity,
        sorted_strings(config.unsupported_metadata_classes.clone())
    ))
}

fn translate_node(
    node: &ForeignDerivationNode,
    policy: &TranslationPolicy,
    diagnostics: &mut Vec<ImportDiagnostic>,
) -> Result<ForeignDerivationNode, ImportDiagnostic> {
    validate_node_policy(node, policy)?;
    let mut translated = node.clone();
    translated.builtin = policy.builtin_mappings.get(&node.builtin).cloned().ok_or_else(|| {
        diagnostic("unsupported-builtin", Some(&node.node_id), "builtin operation is not mapped by policy")
    })?;
    if policy.rewrite_builder {
        translated.builder = rewrite_value(&node.builder, policy, Some(&node.node_id), "builder")?;
    }
    if policy.rewrite_args {
        translated.args = node
            .args
            .iter()
            .map(|arg| rewrite_value(arg, policy, Some(&node.node_id), "arg"))
            .collect::<Result<Vec<_>, _>>()?;
    }
    if policy.rewrite_env {
        translated.env = node
            .env
            .iter()
            .map(|(key, value)| {
                rewrite_value(value, policy, Some(&node.node_id), key).map(|value| (key.clone(), value))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
    }
    if policy.rewrite_declared_references {
        translated.declared_references = node
            .declared_references
            .iter()
            .map(|reference| rewrite_value(reference, policy, Some(&node.node_id), "declared-reference"))
            .collect::<Result<Vec<_>, _>>()?;
    }
    translated.outputs = recompute_outputs(node, policy)?;
    translated.input_derivations.sort();
    translated.source_refs.sort();
    translated.declared_references.sort();
    translated.sandbox_capabilities.sort();
    diagnostics.extend(node.sandbox_capabilities.iter().map(|capability| ImportDiagnostic {
        class: "sandbox-capability-declared".to_string(),
        node_id: Some(node.node_id.clone()),
        message: format!("capability {capability} is explicitly policy-allowed for this derivation"),
    }));
    debug_assert_eq!(translated.node_id, node.node_id);
    debug_assert_eq!(translated.outputs.len(), node.outputs.len());
    Ok(translated)
}

fn validate_node_policy(node: &ForeignDerivationNode, policy: &TranslationPolicy) -> Result<(), ImportDiagnostic> {
    if node.unsupported_features.iter().any(|feature| feature.mandatory) {
        return Err(diagnostic(
            "unsupported-mandatory-feature",
            Some(&node.node_id),
            "node contains an unsupported mandatory feature",
        ));
    }
    if node.cache_hints.len() > MAX_CACHE_HINTS {
        return Err(diagnostic("cache-hint-limit-exceeded", Some(&node.node_id), "node declares too many cache hints"));
    }
    for hint in &node.cache_hints {
        if !policy.trusted_cache_scopes.contains(&hint.trust_scope) {
            return Err(diagnostic(
                "untrusted-cache-hint",
                Some(&node.node_id),
                "cache hint trust scope is not accepted by policy",
            ));
        }
    }
    if node.sandbox_capabilities.len() > MAX_SANDBOX_CAPABILITIES {
        return Err(diagnostic(
            "sandbox-capability-limit-exceeded",
            Some(&node.node_id),
            "node declares too many sandbox capabilities",
        ));
    }
    for capability in &node.sandbox_capabilities {
        if !policy.allowed_sandbox_capabilities.contains(capability) {
            return Err(diagnostic(
                "undeclared-sandbox-capability",
                Some(&node.node_id),
                "sandbox capability is not accepted by policy",
            ));
        }
    }
    debug_assert!(node.cache_hints.len() <= MAX_CACHE_HINTS);
    debug_assert!(node.sandbox_capabilities.len() <= MAX_SANDBOX_CAPABILITIES);
    Ok(())
}

fn translate_source_payloads(
    graph: &ForeignDerivationGraph,
    policy: &TranslationPolicy,
) -> Result<Vec<SourcePayload>, ImportDiagnostic> {
    let mut payloads = sorted_payloads(&graph.source_payloads);
    for payload in &mut payloads {
        if payload.mirrors.len() > MAX_MIRROR_CANDIDATES {
            return Err(diagnostic(
                "mirror-limit-exceeded",
                None,
                "source payload declares too many mirror candidates",
            ));
        }
        if policy.rewrite_sources {
            payload.content_ref = rewrite_value(&payload.content_ref, policy, None, "source-payload")?;
        }
        if let Some(text) = payload.embedded_text.as_ref() {
            if !policy.allow_embedded_source_payload_rewrite && contains_declared_source_prefix(text, policy) {
                return Err(diagnostic(
                    "undeclared-embedded-source-rewrite",
                    None,
                    "source payload contains embedded foreign store path without rewrite permission",
                ));
            }
            payload.embedded_text = Some(rewrite_value(text, policy, None, "embedded-source-payload")?);
        }
    }
    debug_assert_eq!(payloads.len(), graph.source_payloads.len());
    debug_assert!(payloads.len() <= MAX_SOURCE_PAYLOADS);
    Ok(payloads)
}

fn recompute_outputs(
    node: &ForeignDerivationNode,
    policy: &TranslationPolicy,
) -> Result<BTreeMap<String, OutputDeclaration>, ImportDiagnostic> {
    if node.outputs.len() == EMPTY_OUTPUT_COUNT {
        return Err(diagnostic("missing-output-declaration", Some(&node.node_id), "node has no output declarations"));
    }
    if policy.output_path_recompute_mode == PRESERVE_CACHE_PATHS_MODE {
        return Ok(node.outputs.clone());
    }
    if policy.output_path_recompute_mode != RECOMPUTE_BLAKE3_MODE {
        return Err(diagnostic(
            "unsupported-output-recompute-mode",
            Some(&node.node_id),
            "output path recomputation mode is not supported",
        ));
    }
    let output_count = node.outputs.len();
    let mut outputs = BTreeMap::new();
    for (output_name, output) in &node.outputs {
        let digest_input = format!("{}:{}:{}:{}", node.node_id, node.name, output_name, policy.target_prefix);
        let digest = blake3_hex(&digest_input);
        let short_digest = &digest[..OUTPUT_HASH_HEX_CHARS];
        if outputs.len() >= output_count {
            return Err(diagnostic(
                "output-count-out-of-range",
                Some(&node.node_id),
                "recomputed outputs exceeded input",
            ));
        }
        outputs.insert(output_name.clone(), OutputDeclaration {
            path: format!("{}/{short_digest}-{}", policy.target_prefix, node.name),
            hash: output.hash.clone(),
        });
    }
    debug_assert_eq!(outputs.len(), output_count);
    debug_assert!(!outputs.is_empty());
    Ok(outputs)
}

pub(crate) fn validate_graph(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    if graph.schema != GRAPH_SCHEMA {
        return Err(diagnostic("unsupported-graph-schema", None, "foreign graph schema is unsupported"));
    }
    if graph.nodes.is_empty() || graph.nodes.len() > MAX_GRAPH_NODES {
        return Err(diagnostic("graph-node-count-out-of-range", None, "graph node count is outside supported limits"));
    }
    if graph.source_payloads.len() > MAX_SOURCE_PAYLOADS {
        return Err(diagnostic("source-payload-limit-exceeded", None, "graph has too many source payloads"));
    }
    if graph.unsupported_features.len() > MAX_UNSUPPORTED_FEATURES {
        return Err(diagnostic(
            "unsupported-feature-limit-exceeded",
            None,
            "graph has too many unsupported feature records",
        ));
    }
    if graph.unsupported_features.iter().any(|feature| feature.mandatory) {
        return Err(diagnostic(
            "unsupported-mandatory-feature",
            None,
            "graph contains an unsupported mandatory feature",
        ));
    }
    if graph.frontend_metadata.iter().any(|metadata| !metadata.lowered) {
        return Err(diagnostic(
            "unsupported-frontend-composition-metadata",
            None,
            "frontend metadata was not lowered into graph or package-index data",
        ));
    }
    validate_hash_domains(graph)?;
    validate_unique_ids(graph)?;
    validate_roots(graph)?;
    validate_source_refs(graph)?;
    validate_fetch_candidate_model(graph)?;
    validate_field_limits(graph)?;
    debug_assert!(!graph.nodes.is_empty());
    debug_assert!(graph.nodes.len() <= MAX_GRAPH_NODES);
    Ok(())
}

fn validate_hash_domains(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    if graph.hash_domains.len() > MAX_HASH_DOMAIN_RECORDS {
        return Err(diagnostic(
            "hash-domain-limit-exceeded",
            None,
            "foreign graph declares too many hash-domain records",
        ));
    }
    let mut has_nix_identity = false;
    for record in &graph.hash_domains {
        require_field_limit(&record.domain, None, "hash-domain")?;
        require_field_limit(&record.kind, None, "hash-kind")?;
        require_field_limit(&record.algorithm, None, "hash-algorithm")?;
        require_field_limit(&record.value, None, "hash-value")?;
        match record.domain.as_str() {
            NIX_COMPATIBLE_HASH_DOMAIN => {
                has_nix_identity = true;
                if record.algorithm == DIGEST_ALGORITHM {
                    return Err(diagnostic(
                        "hash-domain-mismatch",
                        None,
                        "BLAKE3 receipt digest cannot be used as a Nix-compatible identity",
                    ));
                }
            }
            MANTLE_RECEIPT_HASH_DOMAIN => {
                if record.algorithm != DIGEST_ALGORITHM {
                    return Err(diagnostic("hash-domain-mismatch", None, "Mantle receipt identity must use BLAKE3"));
                }
            }
            _ => {
                return Err(diagnostic("unknown-hash-domain", None, "hash-domain record declares an unknown domain"));
            }
        }
    }
    if graph.producer.kind == NIXPKGS_PRODUCER_KIND && !has_nix_identity {
        return Err(diagnostic(
            "missing-nix-compatible-identity",
            None,
            "nixpkgs producer graph is missing Nix-compatible derivation identity records",
        ));
    }
    debug_assert!(graph.hash_domains.len() <= MAX_HASH_DOMAIN_RECORDS);
    if graph.producer.kind == NIXPKGS_PRODUCER_KIND {
        debug_assert!(has_nix_identity);
    }
    Ok(())
}

fn validate_unique_ids(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    let mut node_ids = BTreeSet::new();
    for node in &graph.nodes {
        if !node_ids.insert(&node.node_id) {
            return Err(diagnostic("duplicate-node-id", Some(&node.node_id), "duplicate node id"));
        }
        let mut output_names = BTreeSet::new();
        for output_name in node.outputs.keys() {
            if !output_names.insert(output_name) {
                return Err(diagnostic("duplicate-output-name", Some(&node.node_id), "duplicate output name"));
            }
        }
    }
    let mut payload_ids = BTreeSet::new();
    for payload in &graph.source_payloads {
        if !payload_ids.insert(&payload.payload_id) {
            return Err(diagnostic("duplicate-source-payload-id", None, "duplicate source payload id"));
        }
    }
    debug_assert_eq!(node_ids.len(), graph.nodes.len());
    debug_assert_eq!(payload_ids.len(), graph.source_payloads.len());
    Ok(())
}

fn validate_roots(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    let node_ids = graph.nodes.iter().map(|node| node.node_id.as_str()).collect::<BTreeSet<_>>();
    if graph.root_derivation_ids.is_empty() {
        return Err(diagnostic("missing-root-derivation", None, "foreign graph has no root derivation identities"));
    }
    for root in &graph.root_derivation_ids {
        if !node_ids.contains(root.as_str()) {
            return Err(diagnostic(
                "dangling-root-derivation",
                None,
                "root derivation identity is not present as a node",
            ));
        }
    }
    for node in &graph.nodes {
        if node.input_derivations.len() > MAX_GRAPH_EDGES {
            return Err(diagnostic(
                "edge-limit-exceeded",
                Some(&node.node_id),
                "node has too many input derivation edges",
            ));
        }
        for edge in &node.input_derivations {
            if !node_ids.contains(edge.node_id.as_str()) {
                return Err(diagnostic(
                    "dangling-input-derivation",
                    Some(&node.node_id),
                    "input derivation edge points at missing node",
                ));
            }
        }
    }
    debug_assert!(!graph.root_derivation_ids.is_empty());
    debug_assert!(graph.root_derivation_ids.iter().all(|root| node_ids.contains(root.as_str())));
    Ok(())
}

fn validate_source_refs(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    let payload_ids = graph.source_payloads.iter().map(|payload| payload.payload_id.as_str()).collect::<BTreeSet<_>>();
    for node in &graph.nodes {
        for source_ref in &node.source_refs {
            if !payload_ids.contains(source_ref.payload_id.as_str()) {
                return Err(diagnostic(
                    "missing-source-payload-ref",
                    Some(&node.node_id),
                    "node references missing source payload",
                ));
            }
        }
    }
    Ok(())
}

fn validate_fetch_candidate_model(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    let payloads = graph
        .source_payloads
        .iter()
        .map(|payload| (payload.payload_id.as_str(), payload))
        .collect::<BTreeMap<_, _>>();
    for node in &graph.nodes {
        if node.env.contains_key(MANTLE_FOREIGN_CANDIDATES_ENV) {
            return Err(diagnostic(
                "reserved-fetch-candidate-field",
                Some(&node.node_id),
                "foreign graph cannot set Mantle's private fetch candidate field",
            ));
        }
        if node.fetch_candidates.is_empty() {
            continue;
        }
        if node.builtin != FIXED_OUTPUT_FETCH_BUILTIN {
            return Err(diagnostic(
                "fetch-candidates-on-unsupported-node",
                Some(&node.node_id),
                "canonical fetch candidates require a supported fixed-output fetch node",
            ));
        }
        validate_nix_fetch_candidates(node.fetch_candidates.clone())?;
        validate_legacy_candidate_agreement(node, &payloads)?;
    }
    Ok(())
}

fn validate_legacy_candidate_agreement(
    node: &ForeignDerivationNode,
    payloads: &BTreeMap<&str, &SourcePayload>,
) -> Result<(), ImportDiagnostic> {
    let primary = node.env.get(NIX_URL_ENV).filter(|value| !value.trim().is_empty());
    if primary.is_some_and(|value| node.fetch_candidates.first() != Some(value)) {
        return Err(diagnostic(
            "canonical-fetch-primary-conflict",
            Some(&node.node_id),
            "canonical fetch candidates conflict with the legacy primary URL",
        ));
    }
    let mirror_cap = node
        .source_refs
        .iter()
        .filter_map(|source_ref| payloads.get(source_ref.payload_id.as_str()).map(|p| p.mirrors.len()))
        .fold(0usize, usize::saturating_add);
    let mut mirrors = Vec::with_capacity(mirror_cap);
    for source_ref in &node.source_refs {
        let payload = payloads.get(source_ref.payload_id.as_str()).ok_or_else(|| {
            diagnostic("missing-source-payload-ref", Some(&node.node_id), "node references missing source payload")
        })?;
        mirrors.extend(payload.mirrors.iter().cloned());
    }
    let legacy_mirrors = if primary.is_some() {
        node.fetch_candidates.get(1..)
    } else {
        Some(node.fetch_candidates.as_slice())
    };
    if !mirrors.is_empty() && legacy_mirrors != Some(mirrors.as_slice()) {
        return Err(diagnostic(
            "canonical-fetch-candidates-conflict",
            Some(&node.node_id),
            "canonical fetch candidates conflict with legacy source mirrors",
        ));
    }
    Ok(())
}

fn validate_field_limits(graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    require_field_limit(&graph.producer.identity, None, "producer.identity")?;
    for prefix in &graph.source_store_prefixes {
        require_field_limit(prefix, None, "source_store_prefix")?;
    }
    for node in &graph.nodes {
        require_field_limit(&node.node_id, Some(&node.node_id), "node_id")?;
        require_field_limit(&node.original_derivation, Some(&node.node_id), "original_derivation")?;
        require_field_limit(&node.name, Some(&node.node_id), "name")?;
        require_field_limit(&node.builder, Some(&node.node_id), "builder")?;
        for arg in &node.args {
            require_field_limit(arg, Some(&node.node_id), "arg")?;
        }
        for (key, value) in &node.env {
            if key == NIX_STRUCTURED_ATTRS_ENV {
                require_byte_limit(value, MAX_STRUCTURED_ATTRS_BYTES, Some(&node.node_id), "structured_attrs")?;
            } else {
                require_field_limit(value, Some(&node.node_id), "env")?;
            }
        }
    }
    Ok(())
}

fn require_field_limit(value: &str, node_id: Option<&str>, field: &str) -> Result<(), ImportDiagnostic> {
    require_byte_limit(value, MAX_FIELD_BYTES, node_id, field)
}

fn require_byte_limit(
    value: &str,
    byte_limit: usize,
    node_id: Option<&str>,
    field: &str,
) -> Result<(), ImportDiagnostic> {
    if value.len() > byte_limit {
        return Err(diagnostic("field-limit-exceeded", node_id, &format!("field {field} exceeds byte limit")));
    }
    Ok(())
}

fn validate_policy(policy: &TranslationPolicy) -> Result<(), ImportDiagnostic> {
    if policy.source_prefixes.is_empty() {
        return Err(diagnostic("missing-source-prefix-policy", None, "translation policy has no source prefixes"));
    }
    if policy.target_prefix.is_empty() {
        return Err(diagnostic("missing-target-prefix-policy", None, "translation policy has no target prefix"));
    }
    if policy.output_path_recompute_mode != RECOMPUTE_BLAKE3_MODE
        && policy.output_path_recompute_mode != PRESERVE_CACHE_PATHS_MODE
    {
        return Err(diagnostic(
            "unsupported-output-recompute-mode",
            None,
            "output path recomputation mode is not supported",
        ));
    }
    if policy.output_path_recompute_mode == PRESERVE_CACHE_PATHS_MODE
        && (policy.source_prefixes.len() != 1 || policy.source_prefixes[0] != policy.target_prefix)
    {
        return Err(diagnostic(
            "preserved-cache-prefix-mismatch",
            None,
            "preserved cache paths require one source prefix equal to the target prefix",
        ));
    }
    Ok(())
}

fn validate_package_index(index: &PackageIndex, graph: &ForeignDerivationGraph) -> Result<(), ImportDiagnostic> {
    validate_package_index_shape(index)?;
    let node_ids = graph.nodes.iter().map(|node| node.node_id.as_str()).collect::<BTreeSet<_>>();
    for entry in &index.entries {
        if !node_ids.contains(entry.root_derivation_id.as_str()) {
            return Err(diagnostic("package-index-dangling-root", None, "package index root is not in graph"));
        }
    }
    Ok(())
}

fn validate_package_index_shape(index: &PackageIndex) -> Result<(), ImportDiagnostic> {
    if index.schema != PACKAGE_INDEX_SCHEMA {
        return Err(diagnostic("unsupported-package-index-schema", None, "package index schema is unsupported"));
    }
    if index.entries.is_empty() || index.entries.len() > MAX_PACKAGE_INDEX_ENTRIES {
        return Err(diagnostic(
            "package-index-count-out-of-range",
            None,
            "package index entry count is outside limits",
        ));
    }
    let mut keys = BTreeSet::new();
    for entry in &index.entries {
        if !entry.unsupported_metadata_classes.is_empty() {
            return Err(diagnostic(
                "unsupported-package-index-metadata",
                None,
                "package index entry contains unsupported frontend composition metadata",
            ));
        }
        let key = (&entry.name, &entry.system);
        if !keys.insert(key) {
            return Err(diagnostic(
                "duplicate-package-index-entry",
                None,
                "package index contains duplicate name/system",
            ));
        }
    }
    debug_assert_eq!(keys.len(), index.entries.len());
    debug_assert!(index.entries.len() <= MAX_PACKAGE_INDEX_ENTRIES);
    Ok(())
}

fn import_receipt(
    graph: &ForeignDerivationGraph,
    package_index: Option<&PackageIndex>,
    policy: &TranslationPolicy,
    translated_graph: &TranslatedGraph,
) -> Result<ImportReceipt, ImportDiagnostic> {
    let raw_graph_digest = canonical_digest(graph)?;
    let translation_policy_digest = canonical_digest(policy)?;
    let translated_graph_digest = canonical_digest(translated_graph)?;
    let package_index_digest = package_index.map(canonical_digest).transpose()?;
    let hash_domains = receipt_hash_domains(graph, ReceiptDigests {
        raw_graph: &raw_graph_digest,
        translation_policy: &translation_policy_digest,
        translated_graph: &translated_graph_digest,
    });
    debug_assert!(!translated_graph_digest.is_empty());
    let receipt = ImportReceipt {
        schema: IMPORT_RECEIPT_SCHEMA.to_string(),
        producer_identity: graph.producer.identity.clone(),
        raw_graph_digest,
        translation_policy_digest,
        translated_graph_digest,
        package_index_digest,
        fetch_cache_policy_digest: blake3_hex(&format!("cache:{:?}", policy.trusted_cache_scopes)),
        sandbox_policy_digest: blake3_hex(&format!("sandbox:{:?}", policy.allowed_sandbox_capabilities)),
        hash_domains,
        diagnostics: translated_graph.diagnostics.clone(),
        non_claims: foreign_import_non_claims(),
    };
    debug_assert_eq!(receipt.producer_identity, graph.producer.identity);
    Ok(receipt)
}

struct ReceiptDigests<'a> {
    raw_graph: &'a str,
    translation_policy: &'a str,
    translated_graph: &'a str,
}

fn receipt_hash_domains(graph: &ForeignDerivationGraph, digests: ReceiptDigests<'_>) -> Vec<HashDomainRecord> {
    if graph.hash_domains.is_empty() {
        return Vec::new();
    }
    let mut records = graph.hash_domains.clone();
    records.push(HashDomainRecord {
        domain: MANTLE_RECEIPT_HASH_DOMAIN.to_string(),
        kind: RAW_GRAPH_HASH_KIND.to_string(),
        algorithm: DIGEST_ALGORITHM.to_string(),
        value: digests.raw_graph.to_string(),
    });
    records.push(HashDomainRecord {
        domain: MANTLE_RECEIPT_HASH_DOMAIN.to_string(),
        kind: TRANSLATION_POLICY_HASH_KIND.to_string(),
        algorithm: DIGEST_ALGORITHM.to_string(),
        value: digests.translation_policy.to_string(),
    });
    records.push(HashDomainRecord {
        domain: MANTLE_RECEIPT_HASH_DOMAIN.to_string(),
        kind: TRANSLATED_GRAPH_HASH_KIND.to_string(),
        algorithm: DIGEST_ALGORITHM.to_string(),
        value: digests.translated_graph.to_string(),
    });
    records.sort();
    records.dedup();
    debug_assert!(records.len() >= graph.hash_domains.len());
    debug_assert!(records.len() <= MAX_HASH_DOMAIN_RECORDS.saturating_add(RECEIPT_HASH_DOMAIN_ADDITIONS));
    records
}

fn rewrite_value(
    value: &str,
    policy: &TranslationPolicy,
    node_id: Option<&str>,
    field: &str,
) -> Result<String, ImportDiagnostic> {
    let mut rewritten = value.to_string();
    for prefix in &policy.source_prefixes {
        rewritten = rewritten.replace(prefix, &policy.target_prefix);
    }
    if contains_known_foreign_store_path(&rewritten, policy) {
        return Err(diagnostic(
            "undeclared-foreign-reference",
            node_id,
            &format!("field {field} contains a foreign store path outside declared rewrite policy"),
        ));
    }
    Ok(rewritten)
}

fn contains_known_foreign_store_path(value: &str, policy: &TranslationPolicy) -> bool {
    [GUIX_SOURCE_PREFIX, NIX_SOURCE_PREFIX, UNKNOWN_FOREIGN_PREFIX]
        .iter()
        .any(|prefix| value.contains(prefix) && !policy.source_prefixes.iter().any(|declared| declared == prefix))
}

fn contains_declared_source_prefix(value: &str, policy: &TranslationPolicy) -> bool {
    policy.source_prefixes.iter().any(|prefix| value.contains(prefix))
}

fn sorted_nodes(nodes: &[ForeignDerivationNode]) -> Vec<&ForeignDerivationNode> {
    let mut sorted = nodes.iter().collect::<Vec<_>>();
    sorted.sort_by(|left, right| left.node_id.cmp(&right.node_id));
    sorted
}

fn sorted_payloads(payloads: &[SourcePayload]) -> Vec<SourcePayload> {
    let mut sorted = payloads.to_vec();
    sorted.sort_by(|left, right| left.payload_id.cmp(&right.payload_id));
    sorted
}

fn sorted_strings(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values.dedup();
    values
}

fn canonical_digest<T: Serialize>(value: &T) -> Result<String, ImportDiagnostic> {
    serde_json::to_vec(value)
        .map(|bytes| blake3::hash(&bytes).to_hex().to_string())
        .map_err(|err| diagnostic("canonical-serialization-failed", None, &format!("serialize canonical value: {err}")))
}

fn blake3_hex(value: &str) -> String {
    blake3::hash(value.as_bytes()).to_hex().to_string()
}

fn diagnostic(class: &str, node_id: Option<&str>, message: &str) -> ImportDiagnostic {
    ImportDiagnostic {
        class: class.to_string(),
        node_id: node_id.map(ToOwned::to_owned),
        message: message.to_string(),
    }
}

pub(crate) fn foreign_import_non_claims() -> Vec<String> {
    vec![
        "not-build-success".to_string(),
        "not-package-correctness".to_string(),
        "not-bootstrap-parity".to_string(),
        "not-output-trust".to_string(),
        "not-reproducibility".to_string(),
        "not-foreign-frontend-availability".to_string(),
    ]
}

// r[verify foreign_derivation_import.producer_graph_bounds]
#[cfg(test)]
mod tests {
    use super::*;

    const INVALID_BUILTIN: &str = "unsupported:magic";
    const OVERLAY_METADATA_CLASS: &str = "nix-overlay-order";
    const OVERSIZED_FIELD_BYTES: usize = MAX_FIELD_BYTES + 1;
    const NIXPKGS_HELLO_DRV: &str = "/nix/store/22222222222222222222222222222222-hello.drv";
    const NIXPKGS_SOURCE_DRV: &str = "/nix/store/44444444444444444444444444444444-hello-source.drv";
    const NIXPKGS_DERIVATION_COUNT: usize = 2;
    const NIXPKGS_HELLO_OUT: &str = "/nix/store/11111111111111111111111111111111-hello";
    const NIXPKGS_SOURCE_OUT: &str = "/nix/store/n3i8ai7ldvbjgjdhdd0rl4sqcs14iqyx-hello-source";

    #[test]
    fn translates_guix_and_nix_hello_fixtures_deterministically() {
        let policy = fixture_policy(&[GUIX_SOURCE_PREFIX, NIX_SOURCE_PREFIX]);
        let (guix_graph, guix_index) = guix_like_hello_fixture();
        let (nix_graph, nix_index) = nix_like_hello_fixture();
        let mut reordered_guix = guix_graph.clone();
        reordered_guix.nodes.reverse();
        reordered_guix.source_payloads.reverse();

        let (translated_guix, guix_receipt) = translate_foreign_graph(&guix_graph, Some(&guix_index), &policy).unwrap();
        let (reordered_translated_guix, reordered_receipt) =
            translate_foreign_graph(&reordered_guix, Some(&guix_index), &policy).unwrap();
        let (translated_nix, nix_receipt) = translate_foreign_graph(&nix_graph, Some(&nix_index), &policy).unwrap();

        assert_eq!(translated_guix.nodes.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert_eq!(translated_nix.nodes.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert_eq!(guix_receipt.raw_graph_digest, reordered_receipt.raw_graph_digest);
        assert_eq!(guix_receipt.translated_graph_digest, reordered_receipt.translated_graph_digest);
        assert!(translated_guix.nodes[0].builder.starts_with(DEFAULT_TARGET_PREFIX));
        assert!(translated_nix.nodes[0].builder.starts_with(DEFAULT_TARGET_PREFIX));
        assert!(reordered_translated_guix.nodes[0].outputs[OUT_OUTPUT_NAME].path.starts_with(DEFAULT_TARGET_PREFIX));
        assert_eq!(guix_receipt.schema, IMPORT_RECEIPT_SCHEMA);
        assert_eq!(nix_receipt.schema, IMPORT_RECEIPT_SCHEMA);
    }

    #[test]
    fn mantle_adapter_consumes_translated_hello_without_foreign_frontend_invocations() {
        let policy = fixture_policy(&[GUIX_SOURCE_PREFIX]);
        let (graph, index) = guix_like_hello_fixture();
        let (translated, _receipt) = translate_foreign_graph(&graph, Some(&index), &policy).unwrap();

        let plan = plan_mantle_foreign_import(&translated, &index, HELLO_PACKAGE_NAME, HELLO_SYSTEM).unwrap();

        assert_eq!(plan.schema, MANTLE_ADAPTER_SCHEMA);
        assert_eq!(plan.roots.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert_eq!(plan.roots[0].node_id, GUIX_HELLO_NODE_ID);
        assert!(plan.roots[0].output_paths[OUT_OUTPUT_NAME].starts_with(DEFAULT_TARGET_PREFIX));
        assert!(plan.forbidden_process_invocations.is_empty());
        assert!(!plan.non_claims.is_empty());
        assert!(!plan.non_claims.iter().any(|claim| claim == "build-success"));
    }

    #[test]
    fn nixpkgs_derivation_json_lowering_preserves_identities_and_substitution_policy() {
        let closure = nixpkgs_hello_closure();
        let config = nixpkgs_producer_config();
        let artifacts = lower_nix_derivation_json_closure(&closure, &config).unwrap();
        let policy = nixpkgs_fixture_policy();

        let (translated, receipt) =
            translate_foreign_graph(&artifacts.graph, Some(&artifacts.package_index), &policy).unwrap();
        let plan = plan_mantle_foreign_import(&translated, &artifacts.package_index, HELLO_PACKAGE_NAME, HELLO_SYSTEM)
            .unwrap();

        assert_eq!(artifacts.graph.producer.kind, NIXPKGS_PRODUCER_KIND);
        assert_eq!(artifacts.graph.root_derivation_ids.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert!(artifacts.graph.hash_domains.iter().any(|record| record.domain == NIX_COMPATIBLE_HASH_DOMAIN));
        assert!(receipt.hash_domains.iter().any(|record| record.domain == MANTLE_RECEIPT_HASH_DOMAIN));
        assert!(receipt.raw_graph_digest.len() > OUTPUT_HASH_HEX_CHARS);
        assert_eq!(plan.roots[0].package_name, HELLO_PACKAGE_NAME);
        assert_eq!(plan.substitution_audit.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert_eq!(plan.substitution_audit[0].cache_url, CACHE_NIXOS_ORG_URL);
        assert!(plan.substitution_audit[0].store_admission_required);
        assert!(plan.forbidden_process_invocations.is_empty());
    }

    #[test]
    fn nix_aterm_derivation_closure_lowering_preserves_graph_facts() {
        let closure = normalize_nix_aterm_derivation_closure(nixpkgs_hello_aterm_closure()).unwrap();
        let source = closure.get(NIXPKGS_SOURCE_DRV).expect("source drv should be present");
        let hello = closure.get(NIXPKGS_HELLO_DRV).expect("hello drv should be present");
        let artifacts = lower_nix_derivation_json_closure(&closure, &nixpkgs_producer_config()).unwrap();
        let policy = nixpkgs_fixture_policy();

        let (translated, receipt) =
            translate_foreign_graph(&artifacts.graph, Some(&artifacts.package_index), &policy).unwrap();

        assert_eq!(closure.len(), NIXPKGS_DERIVATION_COUNT);
        assert_eq!(hello.input_drvs[NIXPKGS_SOURCE_DRV].outputs, vec![OUT_OUTPUT_NAME.to_string()]);
        assert_eq!(
            source.outputs[OUT_OUTPUT_NAME].hash.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(source.outputs[OUT_OUTPUT_NAME].hash_algo.as_deref(), Some("r:sha256"));
        assert!(artifacts.graph.hash_domains.iter().any(|record| record.value == NIXPKGS_HELLO_DRV));
        assert_eq!(translated.nodes.len(), NIXPKGS_DERIVATION_COUNT);
        assert!(receipt.hash_domains.iter().any(|record| record.domain == MANTLE_RECEIPT_HASH_DOMAIN));
    }

    #[test]
    fn fixed_output_hash_mode_preserves_modern_and_legacy_recursive_facts() {
        let modern = parse_nix_fixed_output_hash(SHA256_ALGORITHM, Some(RECURSIVE_OUTPUT_HASH_MODE)).unwrap();
        let legacy = parse_nix_fixed_output_hash("r:sha256", None).unwrap();
        let flat = parse_nix_fixed_output_hash(SHA256_ALGORITHM, Some(FLAT_OUTPUT_HASH_MODE)).unwrap();

        assert_eq!(modern, (SHA256_ALGORITHM.to_string(), true));
        assert_eq!(legacy, modern);
        assert_eq!(flat, (SHA256_ALGORITHM.to_string(), false));
    }

    #[test]
    fn nix_fetch_candidates_normalize_direct_unstructured_and_structured_forms() {
        let direct = BTreeMap::from([(NIX_URL_ENV.to_string(), "https://primary.example/source".to_string())]);
        let unstructured = BTreeMap::from([
            (NIX_URL_ENV.to_string(), "https://primary.example/source".to_string()),
            (NIX_URLS_ENV.to_string(), "https://primary.example/source https://mirror.example/source".to_string()),
        ]);
        let structured = BTreeMap::from([(
            NIX_STRUCTURED_ATTRS_ENV.to_string(),
            serde_json::json!({
                "url": "https://primary.example/source",
                "urls": ["https://primary.example/source", "https://mirror.example/source"]
            })
            .to_string(),
        )]);

        assert_eq!(normalize_nix_fetch_candidates(&direct).unwrap(), vec![
            "https://primary.example/source".to_string()
        ]);
        let expected = vec![
            "https://primary.example/source".to_string(),
            "https://mirror.example/source".to_string(),
        ];
        assert_eq!(normalize_nix_fetch_candidates(&unstructured).unwrap(), expected);
        assert_eq!(normalize_nix_fetch_candidates(&structured).unwrap(), expected);
    }

    #[test]
    fn nix_fetch_candidates_reject_invalid_ambiguous_and_private_forms() {
        let cases = [
            (BTreeMap::new(), "nix-fetch-candidate-count-invalid"),
            (BTreeMap::from([(NIX_URLS_ENV.to_string(), "   ".to_string())]), "empty-nix-fetch-candidate-field"),
            (
                BTreeMap::from([(NIX_STRUCTURED_ATTRS_ENV.to_string(), "not-json".to_string())]),
                "malformed-nix-fetch-candidates",
            ),
            (
                BTreeMap::from([(
                    NIX_STRUCTURED_ATTRS_ENV.to_string(),
                    serde_json::json!({"urls": ["https://example/source", 1]}).to_string(),
                )]),
                "non-string-nix-fetch-candidate",
            ),
            (
                BTreeMap::from([
                    (NIX_URL_ENV.to_string(), "https://example/source".to_string()),
                    (
                        NIX_STRUCTURED_ATTRS_ENV.to_string(),
                        serde_json::json!({"urls": ["https://example/source"]}).to_string(),
                    ),
                ]),
                "conflicting-nix-fetch-candidate-surfaces",
            ),
            (
                BTreeMap::from([
                    (NIX_URL_ENV.to_string(), "https://other/source".to_string()),
                    (NIX_URLS_ENV.to_string(), "https://example/source".to_string()),
                ]),
                "conflicting-nix-fetch-primary",
            ),
            (
                BTreeMap::from([(
                    NIX_URLS_ENV.to_string(),
                    "https://example/source https://example/source".to_string(),
                )]),
                "duplicate-nix-fetch-candidate",
            ),
            (
                BTreeMap::from([(NIX_URL_ENV.to_string(), "mirror://gnu/source".to_string())]),
                "unsupported-nix-fetch-candidate-scheme",
            ),
            (
                BTreeMap::from([(NIX_URL_ENV.to_string(), "https://user:secret@example.test/source".to_string())]),
                "credential-bearing-nix-fetch-candidate",
            ),
            (
                BTreeMap::from([(MANTLE_FOREIGN_CANDIDATES_ENV.to_string(), "[]".to_string())]),
                "reserved-fetch-candidate-field",
            ),
        ];

        for (env, expected) in cases {
            assert_error_class(normalize_nix_fetch_candidates(&env), expected);
        }
        let too_many = (0..=MAX_MIRROR_CANDIDATES)
            .map(|index| format!("https://mirror{index}.example/source"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_error_class(
            normalize_nix_fetch_candidates(&BTreeMap::from([(NIX_URLS_ENV.to_string(), too_many)])),
            "nix-fetch-candidate-count-invalid",
        );
    }

    #[test]
    fn structured_and_unstructured_nix_candidates_lower_to_equal_node_facts() {
        let candidates = vec![
            "https://source.example.invalid/hello.txt".to_string(),
            "https://mirror.example.invalid/hello.txt".to_string(),
        ];
        let mut unstructured = nixpkgs_hello_closure();
        unstructured
            .get_mut(NIXPKGS_SOURCE_DRV)
            .expect("source fixture")
            .env
            .insert(NIX_URLS_ENV.to_string(), candidates.join(" "));
        let mut structured = nixpkgs_hello_closure();
        let structured_source = structured.get_mut(NIXPKGS_SOURCE_DRV).expect("source fixture");
        structured_source.env.remove(NIX_URL_ENV);
        structured_source.env.insert(
            NIX_STRUCTURED_ATTRS_ENV.to_string(),
            serde_json::json!({"url": candidates[0], "urls": candidates}).to_string(),
        );

        let unstructured = lower_nix_derivation_json_closure(&unstructured, &nixpkgs_producer_config()).unwrap();
        let structured = lower_nix_derivation_json_closure(&structured, &nixpkgs_producer_config()).unwrap();
        let unstructured_source = unstructured
            .graph
            .nodes
            .iter()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("unstructured source node");
        let structured_source = structured
            .graph
            .nodes
            .iter()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("structured source node");

        assert_eq!(unstructured_source.fetch_candidates, structured_source.fetch_candidates);
        assert_eq!(unstructured_source.env, structured_source.env);
        assert_eq!(unstructured_source.fixed_output, structured_source.fixed_output);
    }

    #[test]
    fn nix_lowering_emits_canonical_candidates_and_keeps_arbitrary_fixed_outputs_non_downloads() {
        let mut closure = nixpkgs_hello_closure();
        let source = closure.get_mut(NIXPKGS_SOURCE_DRV).expect("source fixture");
        source.env.insert(
            NIX_URLS_ENV.to_string(),
            "https://source.example.invalid/hello.txt https://mirror.example.invalid/hello.txt".to_string(),
        );
        let artifacts = lower_nix_derivation_json_closure(&closure, &nixpkgs_producer_config()).unwrap();
        let node = artifacts
            .graph
            .nodes
            .iter()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("source node");
        assert_eq!(node.fetch_candidates, vec![
            "https://source.example.invalid/hello.txt".to_string(),
            "https://mirror.example.invalid/hello.txt".to_string(),
        ]);
        assert!(!node.env.contains_key(NIX_URLS_ENV));
        assert_eq!(node.env[NIX_URL_ENV], node.fetch_candidates[0]);

        let mut unsupported = nixpkgs_hello_closure();
        unsupported.get_mut(NIXPKGS_SOURCE_DRV).expect("source fixture").builder = "/bin/custom-transform".to_string();
        let artifacts = lower_nix_derivation_json_closure(&unsupported, &nixpkgs_producer_config()).unwrap();
        let node = artifacts
            .graph
            .nodes
            .iter()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("source node");
        assert_eq!(node.builtin, NIX_DERIVATION_BUILTIN);
        assert!(node.fetch_candidates.is_empty());
    }

    #[test]
    fn canonical_fetch_candidate_validation_rejects_conflicts_and_private_injection() {
        let mut artifacts = lower_nix_derivation_json_closure(&nixpkgs_hello_closure(), &nixpkgs_producer_config())
            .expect("fixture graph");
        let source = artifacts
            .graph
            .nodes
            .iter_mut()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("source node");
        source.fetch_candidates[0] = "https://different.example/source".to_string();
        assert_error_class(validate_graph(&artifacts.graph), "canonical-fetch-primary-conflict");

        let mut reserved = lower_nix_derivation_json_closure(&nixpkgs_hello_closure(), &nixpkgs_producer_config())
            .expect("fixture graph");
        reserved.graph.nodes[0].env.insert(MANTLE_FOREIGN_CANDIDATES_ENV.to_string(), "[]".to_string());
        assert_error_class(validate_graph(&reserved.graph), "reserved-fetch-candidate-field");
    }

    #[test]
    fn canonical_fetch_graph_model_preserves_legacy_decode_and_rejects_invalid_lists() {
        let artifacts = lower_nix_derivation_json_closure(&nixpkgs_hello_closure(), &nixpkgs_producer_config())
            .expect("fixture graph");
        let mut legacy_value = serde_json::to_value(&artifacts.graph).expect("graph JSON");
        let legacy_source = legacy_value["nodes"]
            .as_array_mut()
            .expect("graph nodes")
            .iter_mut()
            .find(|node| node["original_derivation"] == NIXPKGS_SOURCE_DRV)
            .expect("source node");
        legacy_source.as_object_mut().expect("source object").remove("fetch_candidates");
        let legacy = serde_json::from_value::<ForeignDerivationGraph>(legacy_value).expect("legacy graph decode");
        validate_graph(&legacy).expect("legacy graph validation");
        assert!(
            legacy
                .nodes
                .iter()
                .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
                .expect("legacy source")
                .fetch_candidates
                .is_empty()
        );

        let mut duplicate = artifacts.graph.clone();
        let duplicate_source = duplicate
            .nodes
            .iter_mut()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("source node");
        duplicate_source.fetch_candidates.push(duplicate_source.fetch_candidates[0].clone());
        assert_error_class(validate_graph(&duplicate), "duplicate-nix-fetch-candidate");

        let mut oversized = artifacts.graph.clone();
        oversized
            .nodes
            .iter_mut()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("source node")
            .fetch_candidates =
            (0..=MAX_MIRROR_CANDIDATES).map(|index| format!("https://mirror{index}.example/source")).collect();
        assert_error_class(validate_graph(&oversized), "nix-fetch-candidate-count-invalid");

        let mut wrong_kind = artifacts.graph;
        wrong_kind
            .nodes
            .iter_mut()
            .find(|node| node.original_derivation == NIXPKGS_SOURCE_DRV)
            .expect("source node")
            .builtin = NIX_DERIVATION_BUILTIN.to_string();
        assert_error_class(validate_graph(&wrong_kind), "fetch-candidates-on-unsupported-node");
    }

    #[test]
    fn canonical_fetch_graph_model_rejects_stale_legacy_mirrors() {
        let (mut graph, _) = guix_like_hello_fixture();
        graph.nodes[0].fetch_candidates = vec!["https://different.example/hello.tar.gz".to_string()];

        assert_error_class(validate_graph(&graph), "canonical-fetch-candidates-conflict");
        assert_eq!(graph.source_payloads[0].mirrors.len(), 1);
    }

    #[test]
    fn fixed_output_hash_mode_rejects_unknown_and_conflicting_facts() {
        assert_error_class(
            parse_nix_fixed_output_hash(SHA256_ALGORITHM, Some("unknown")),
            "unsupported-fixed-output-hash-mode",
        );
        assert_error_class(
            parse_nix_fixed_output_hash("r:sha256", Some(FLAT_OUTPUT_HASH_MODE)),
            "conflicting-fixed-output-hash-mode",
        );
    }

    #[test]
    fn prefix_aware_aterm_bundle_parses_nix_and_guix_paths() {
        let nix_inputs = nixpkgs_hello_aterm_inputs(NIX_SOURCE_PREFIX);
        let guix_inputs = nixpkgs_hello_aterm_inputs(GUIX_SOURCE_PREFIX);

        let nix = parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &nix_inputs).unwrap();
        let guix = parse_prefix_aware_aterm_bundle(GUIX_SOURCE_PREFIX, &guix_inputs).unwrap();

        assert_eq!(nix.len(), NIXPKGS_DERIVATION_COUNT);
        assert_eq!(guix.len(), NIXPKGS_DERIVATION_COUNT);
        assert!(nix.keys().all(|path| path.starts_with(NIX_SOURCE_PREFIX)));
        assert!(guix.keys().all(|path| path.starts_with(GUIX_SOURCE_PREFIX)));
        assert!(guix.values().all(|node| {
            node.outputs
                .values()
                .all(|output| output.path.as_deref().is_some_and(|path| path.starts_with(GUIX_SOURCE_PREFIX)))
        }));
        assert!(guix.values().all(|node| node.input_drvs.keys().all(|path| path.starts_with(GUIX_SOURCE_PREFIX))));
    }

    #[test]
    fn reviewed_nix_adapter_matches_legacy_projection_for_accepted_fixture() {
        let inputs = nixpkgs_hello_aterm_inputs(NIX_SOURCE_PREFIX);
        let reviewed = parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &inputs).unwrap();
        let legacy = normalize_nix_aterm_derivation_closure(nixpkgs_hello_aterm_closure()).unwrap();

        assert_eq!(reviewed, legacy);
        assert_eq!(reviewed.len(), NIXPKGS_DERIVATION_COUNT);
        for input in inputs {
            let adapter =
                parse_reviewed_nix_derivation(&input.logical_path, &input.bytes, reviewed_nix_adapter_limits())
                    .unwrap();
            let legacy = nix_compat::derivation::Derivation::from_aterm_bytes(&input.bytes).unwrap();
            assert_eq!(adapter.canonical_aterm, legacy.to_aterm_bytes());
            assert!(adapter.computed_drv_path.starts_with(NIX_STORE_PREFIX_WITH_SLASH));
        }
    }

    #[test]
    fn prefix_aware_aterm_lowering_emits_guix_graph_facts() {
        let inputs = nixpkgs_hello_aterm_inputs(GUIX_SOURCE_PREFIX);
        let closure = parse_prefix_aware_aterm_bundle(GUIX_SOURCE_PREFIX, &inputs).unwrap();
        let root_derivation = restore_store_prefix(NIXPKGS_HELLO_DRV, NIX_SOURCE_PREFIX, GUIX_SOURCE_PREFIX);
        let artifacts = lower_prefix_aware_aterm_closure(&closure, &AtermProducerConfig {
            source_prefix: GUIX_SOURCE_PREFIX.to_string(),
            producer_kind: "guix".to_string(),
            package_name: HELLO_PACKAGE_NAME.to_string(),
            system: HELLO_SYSTEM.to_string(),
            root_derivation,
            producer_identity: "guix:hello-fixture".to_string(),
            producer_revision: "fixture-revision".to_string(),
            cache_hints: Vec::new(),
            unsupported_metadata_classes: Vec::new(),
        })
        .unwrap();

        assert_eq!(artifacts.graph.producer.kind, "guix");
        assert_eq!(artifacts.graph.source_store_prefixes, vec![GUIX_SOURCE_PREFIX.to_string()]);
        assert_eq!(artifacts.graph.nodes.len(), NIXPKGS_DERIVATION_COUNT);
        assert!(artifacts.graph.nodes.iter().all(|node| node.node_id.starts_with("guix:")));
        assert!(artifacts.graph.nodes.iter().all(|node| node.original_derivation.starts_with(GUIX_SOURCE_PREFIX)));
        assert!(artifacts.graph.nodes.iter().any(|node| node.builtin == "guix.derivation"));
        assert!(artifacts.graph.nodes.iter().any(|node| {
            node.fixed_output
                .as_ref()
                .is_some_and(|fixed| fixed.algorithm == SHA256_ALGORITHM && fixed.recursive)
        }));
    }

    #[test]
    fn prefix_aware_aterm_bundle_rejects_malformed_and_mixed_inputs() {
        let malformed = vec![AtermDerivationInput {
            logical_path: NIXPKGS_SOURCE_DRV.to_string(),
            bytes: b"not-an-aterm-derivation".to_vec(),
        }];
        assert_error_class(parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &malformed), "malformed-foreign-aterm");

        let mut mixed = nixpkgs_hello_aterm_inputs(GUIX_SOURCE_PREFIX);
        mixed[0].bytes = include_bytes!("../tests/fixtures/foreign-import/nixpkgs-hello-source.drv").to_vec();
        assert_error_class(parse_prefix_aware_aterm_bundle(GUIX_SOURCE_PREFIX, &mixed), "mixed-foreign-store-prefix");

        let invalid_path = vec![AtermDerivationInput {
            logical_path: format!("{NIX_SOURCE_PREFIX}/not-a-store-object.drv"),
            bytes: include_bytes!("../tests/fixtures/foreign-import/nixpkgs-hello-source.drv").to_vec(),
        }];
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &invalid_path),
            "invalid-foreign-store-path",
        );
        assert_error_class(
            parse_prefix_aware_aterm_bundle("/unsupported/store", &invalid_path),
            "unsupported-foreign-store-prefix",
        );

        let malformed_embedded_text =
            std::str::from_utf8(include_bytes!("../tests/fixtures/foreign-import/nixpkgs-hello-source.drv"))
                .expect("source fixture must be UTF-8")
                .replace("55555555555555555555555555555555-builtin-fetchurl", "not-a-store-object");
        let malformed_embedded = vec![AtermDerivationInput {
            logical_path: NIXPKGS_SOURCE_DRV.to_string(),
            bytes: malformed_embedded_text.into_bytes(),
        }];
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &malformed_embedded),
            "invalid-foreign-store-path",
        );
    }

    #[test]
    fn prefix_aware_aterm_bundle_rejects_missing_duplicate_non_utf8_and_limits() {
        let mut missing = nixpkgs_hello_aterm_inputs(NIX_SOURCE_PREFIX);
        missing.remove(0);
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &missing),
            "missing-foreign-input-derivation",
        );

        let source = nixpkgs_hello_aterm_inputs(NIX_SOURCE_PREFIX).remove(0);
        let duplicate = vec![source.clone(), source];
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &duplicate),
            "duplicate-foreign-derivation-path",
        );

        let non_utf8 = vec![AtermDerivationInput {
            logical_path: NIXPKGS_SOURCE_DRV.to_string(),
            bytes: vec![u8::MAX],
        }];
        assert_error_class(parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &non_utf8), "non-utf8-foreign-aterm");

        let oversized = vec![AtermDerivationInput {
            logical_path: NIXPKGS_SOURCE_DRV.to_string(),
            bytes: vec![b'x'; MAX_ATERM_DERIVATION_BYTES + 1],
        }];
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &oversized),
            "foreign-aterm-bytes-out-of-range",
        );
    }

    #[test]
    fn reviewed_nix_adapter_rejects_unrepresentable_forms_before_graph_publication() {
        let floating = vec![AtermDerivationInput {
            logical_path: NIXPKGS_SOURCE_DRV.to_string(),
            bytes: b"Derive([(\"out\",\"\",\"r:sha256\",\"\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"name\",\"hello-source\")])"
                .to_vec(),
        }];
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &floating),
            "unsupported-nix-derivation-output",
        );

        let mismatched_name = vec![AtermDerivationInput {
            logical_path: NIXPKGS_SOURCE_DRV.to_string(),
            bytes: b"Derive([(\"out\",\"\",\"r:sha256\",\"\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"name\",\"wrong-name\")])"
                .to_vec(),
        }];
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &mismatched_name),
            "nix-derivation-name-mismatch",
        );

        let mut non_utf8 = b"Derive([(\"out\",\"\",\"r:sha256\",\"\")],[],[],\"x86_64-linux\",\"/bin/sh\",[],[(\"name\",\"hello-source\"),(\"raw\",\""
            .to_vec();
        non_utf8.push(u8::MAX);
        non_utf8.extend_from_slice(b"\")])");
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &[AtermDerivationInput {
                logical_path: NIXPKGS_SOURCE_DRV.to_string(),
                bytes: non_utf8,
            }]),
            "non-utf8-nix-derivation-projection",
        );

        let versioned = format!(
            "DrvWithVersion(\"xp-dyn-drv\",[],[(\"{NIXPKGS_SOURCE_DRV}\",([\"out\"],[(\"generated\",[\"out\"])]))],[],\"x86_64-linux\",\"/bin/sh\",[],[])"
        );
        assert_error_class(
            parse_prefix_aware_aterm_bundle(NIX_SOURCE_PREFIX, &[AtermDerivationInput {
                logical_path: NIXPKGS_SOURCE_DRV.to_string(),
                bytes: versioned.into_bytes(),
            }]),
            "unsupported-nix-versioned-derivation",
        );
    }

    #[test]
    fn nix_closure_selection_filters_unreachable_and_requires_inputs() {
        let mut closure = nixpkgs_hello_closure();
        let unrelated_drv = "/nix/store/66666666666666666666666666666666-unrelated.drv";
        closure.insert(unrelated_drv.to_string(), nixpkgs_source_derivation());

        let selected = select_nix_derivation_json_closure(&closure, NIXPKGS_HELLO_DRV).unwrap();

        assert_eq!(selected.len(), NIXPKGS_DERIVATION_COUNT);
        assert!(selected.contains_key(NIXPKGS_HELLO_DRV));
        assert!(selected.contains_key(NIXPKGS_SOURCE_DRV));
        assert!(!selected.contains_key(unrelated_drv));

        let mut missing = nixpkgs_hello_closure();
        missing.remove(NIXPKGS_SOURCE_DRV);
        assert_error_class(
            select_nix_derivation_json_closure(&missing, NIXPKGS_HELLO_DRV),
            "missing-nix-input-derivation",
        );
    }

    #[test]
    fn nixpkgs_hash_domain_and_frontend_metadata_fail_closed() {
        let closure = nixpkgs_hello_closure();
        let mut artifacts = lower_nix_derivation_json_closure(&closure, &nixpkgs_producer_config()).unwrap();
        let policy = nixpkgs_fixture_policy();

        artifacts.graph.hash_domains[0].algorithm = DIGEST_ALGORITHM.to_string();
        assert_error_class(
            translate_foreign_graph(&artifacts.graph, Some(&artifacts.package_index), &policy),
            "hash-domain-mismatch",
        );

        let mut unsupported = lower_nix_derivation_json_closure(&closure, &nixpkgs_producer_config()).unwrap();
        unsupported.package_index.entries[0]
            .unsupported_metadata_classes
            .push(OVERLAY_METADATA_CLASS.to_string());
        assert_error_class(
            translate_foreign_graph(&unsupported.graph, Some(&unsupported.package_index), &policy),
            "unsupported-package-index-metadata",
        );
    }

    #[test]
    fn versioned_nix_derivation_export_normalizes_relative_paths_and_fod_env_outputs() {
        let export = NixDerivationJsonExport::Versioned(versioned_nix_export_with_fod_env_path(true));

        let closure = normalize_nix_derivation_json_export(export).unwrap();
        let source = closure.get(NIXPKGS_SOURCE_DRV).expect("source drv should normalize to absolute path");

        assert_eq!(closure.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert_eq!(source.outputs[OUT_OUTPUT_NAME].path.as_deref(), Some(NIXPKGS_SOURCE_OUT));
        assert_eq!(source.input_srcs.len(), 0);
        assert!(source.builder.starts_with("builtin:"));
    }

    #[test]
    fn versioned_nix_derivation_export_preserves_structured_attributes_as_protocol_json() {
        let mut versioned = versioned_nix_export_with_fod_env_path(true);
        let node = versioned.derivations.values_mut().next().expect("fixture node");
        node.structured_attrs = Some(serde_json::json!({
            "buildInputs": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"],
            "enabled": true,
            "outputs": ["out"],
            "stdenv": NIXPKGS_SOURCE_OUT,
        }));

        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(versioned)).unwrap();
        let source = closure.get(NIXPKGS_SOURCE_DRV).expect("source drv");
        let structured: serde_json::Value =
            serde_json::from_str(&source.env[NIX_STRUCTURED_ATTRS_ENV]).expect("structured attrs JSON");

        assert_eq!(
            structured["buildInputs"][0],
            format!("{NIX_STORE_PREFIX_WITH_SLASH}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source")
        );
        assert_eq!(structured["stdenv"], NIXPKGS_SOURCE_OUT);
        assert_eq!(structured["outputs"], serde_json::json!(["out"]));
    }

    #[test]
    fn versioned_nix_derivation_export_rejects_non_object_structured_attributes() {
        let mut versioned = versioned_nix_export_with_fod_env_path(true);
        versioned.derivations.values_mut().next().expect("fixture node").structured_attrs =
            Some(serde_json::json!(["not", "an", "object"]));

        assert_error_class(
            normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(versioned)),
            "nix-structured-attrs-invalid",
        );
    }

    #[test]
    fn nix_environment_normalization_distinguishes_store_basenames_from_sri_hashes() {
        const SRI_HASH: &str = "sha256-XyvbrWKXB6p9hcYj+ZSqih0t7FWnPeUgW6wL9gWKL3w=";
        const STORE_BASENAME: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source";
        assert_eq!(normalize_nix_embedded_store_paths(SRI_HASH), SRI_HASH);
        assert_eq!(
            normalize_nix_embedded_store_paths(STORE_BASENAME),
            format!("{NIX_STORE_PREFIX_WITH_SLASH}{STORE_BASENAME}")
        );
    }

    #[test]
    fn versioned_nix_derivation_export_rejects_missing_output_path_without_env_fallback() {
        let export = NixDerivationJsonExport::Versioned(versioned_nix_export_with_fod_env_path(false));

        assert_error_class(normalize_nix_derivation_json_export(export), "missing-nix-output-path");
    }

    #[test]
    fn versioned_nix_export_accepts_sha512_flat_fixed_output() {
        const SHA512_SRI: &str =
            "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        let export = versioned_nix_fixed_output_export(SHA512_SRI, Some("flat"), None, None);
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
            .expect("sha512 flat export must normalize");
        let artifacts = lower_nix_derivation_json_closure(&closure, &versioned_fixed_output_config())
            .expect("sha512 flat fixed output must lower");

        let fixed_output = artifacts.graph.nodes[0].fixed_output.clone().expect("fixed-output metadata");
        assert_eq!(fixed_output.algorithm, "sha512");
        assert_eq!(fixed_output.digest, SHA512_SRI);
        assert!(!fixed_output.recursive);
        validate_graph(&artifacts.graph).expect("sha512 flat graph must validate");
    }

    #[test]
    fn versioned_nix_export_takes_recursion_from_the_nar_method_without_env_mode() {
        let export = versioned_nix_fixed_output_export(NIXPKGS_SOURCE_HASH, Some("nar"), None, None);
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
            .expect("nar-method export must normalize");
        let artifacts = lower_nix_derivation_json_closure(&closure, &versioned_fixed_output_config())
            .expect("nar-method fixed output must lower");

        let fixed_output = artifacts.graph.nodes[0].fixed_output.clone().expect("fixed-output metadata");
        assert_eq!(fixed_output.algorithm, "sha256");
        assert!(fixed_output.recursive);
    }

    #[test]
    fn versioned_nix_export_rejects_method_and_env_mode_conflict() {
        let export = versioned_nix_fixed_output_export(NIXPKGS_SOURCE_HASH, Some("nar"), None, Some("flat"));

        assert_error_class(
            normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
                .and_then(|closure| lower_nix_derivation_json_closure(&closure, &versioned_fixed_output_config())),
            "conflicting-fixed-output-method-mode",
        );
    }

    #[test]
    fn versioned_nix_export_rejects_sri_and_hash_algo_conflict() {
        const SHA512_SRI: &str =
            "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        let export = versioned_nix_fixed_output_export(SHA512_SRI, Some("flat"), Some("sha256"), None);

        assert_error_class(
            normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
                .and_then(|closure| lower_nix_derivation_json_closure(&closure, &versioned_fixed_output_config())),
            "conflicting-fixed-output-hash-algorithm",
        );
    }

    #[test]
    fn versioned_nix_export_rejects_unknown_fixed_output_method() {
        let export = versioned_nix_fixed_output_export(NIXPKGS_SOURCE_HASH, Some("git"), None, None);

        assert_error_class(
            normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
                .and_then(|closure| lower_nix_derivation_json_closure(&closure, &versioned_fixed_output_config())),
            "unsupported-fixed-output-method",
        );
    }

    const NIXPKGS_SOURCE_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    /// One v4 export node whose single output is a fixed output with the given SRI digest,
    /// optional `method`, and optional environment `outputHashAlgo`/`outputHashMode`.
    fn versioned_nix_fixed_output_export(
        hash: &str,
        method: Option<&str>,
        env_algorithm: Option<&str>,
        env_mode: Option<&str>,
    ) -> NixDerivationJsonVersionedExport {
        assert!(hash.contains('-'), "synthetic fixed-output digest must be SRI");
        let mut env = BTreeMap::from([
            ("builder".to_string(), "builtin:fetchurl".to_string()),
            ("name".to_string(), "hello-source".to_string()),
            ("system".to_string(), "builtin".to_string()),
            (NIX_URL_ENV.to_string(), "https://source.example.invalid/hello.txt".to_string()),
            (OUT_OUTPUT_NAME.to_string(), NIXPKGS_SOURCE_OUT.to_string()),
        ]);
        if let Some(algorithm) = env_algorithm {
            env.insert(OUTPUT_HASH_ALGO_ENV.to_string(), algorithm.to_string());
        }
        if let Some(mode) = env_mode {
            env.insert(OUTPUT_HASH_MODE_ENV.to_string(), mode.to_string());
        }
        let source_key = NIXPKGS_SOURCE_DRV
            .strip_prefix(NIX_STORE_PREFIX_WITH_SLASH)
            .expect("fixture drv should have Nix store prefix")
            .to_string();
        let mut derivations = BTreeMap::new();
        derivations.insert(source_key, NixDerivationJsonVersionedNode {
            name: "hello-source".to_string(),
            system: "builtin".to_string(),
            builder: "builtin:fetchurl".to_string(),
            args: Vec::new(),
            env,
            outputs: BTreeMap::from([(OUT_OUTPUT_NAME.to_string(), NixDerivationJsonOutput {
                path: None,
                hash: Some(hash.to_string()),
                hash_algo: None,
                method: method.map(str::to_string),
            })]),
            structured_attrs: None,
            inputs: NixDerivationJsonVersionedInputs::default(),
        });
        NixDerivationJsonVersionedExport {
            derivations,
            version: 4,
        }
    }

    fn versioned_fixed_output_config() -> NixProducerConfig {
        NixProducerConfig {
            package_name: HELLO_PACKAGE_NAME.to_string(),
            system: HELLO_SYSTEM.to_string(),
            root_derivation: NIXPKGS_SOURCE_DRV.to_string(),
            producer_identity: "nixpkgs:synthetic-fixed-output".to_string(),
            producer_revision: "synthetic-revision".to_string(),
            cache_hints: Vec::new(),
            unsupported_metadata_classes: Vec::new(),
        }
    }

    #[test]
    fn graph_node_bound_matches_the_producer_tool_derivation_contract_value() {
        // The bridge's `producer` module is private; ADR 0166 records 32,768 as the contract value.
        const PRODUCER_TOOL_DERIVATIONS: usize = 32_768;

        const _: () = {
            assert!(MAX_GRAPH_NODES == PRODUCER_TOOL_DERIVATIONS);
            assert!(MAX_ATERM_BUNDLE_DERIVATIONS == PRODUCER_TOOL_DERIVATIONS);
            assert!(MAX_HASH_DOMAIN_RECORDS >= PRODUCER_TOOL_DERIVATIONS);
            assert!(MAX_GRAPH_NODES < 65_536);
        };
    }

    #[test]
    fn foreign_nix_export_admits_four_thousand_ninety_six_derivations_through_lowering_and_planning() {
        const DERIVATION_COUNT: usize = 4_096;
        let export = synthetic_nix_chain_export(DERIVATION_COUNT, 0);
        let config = synthetic_nix_producer_config(DERIVATION_COUNT);
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
            .expect("4,096-derivation export must normalize");
        assert_eq!(closure.len(), DERIVATION_COUNT);

        let artifacts = lower_nix_derivation_json_closure(&closure, &config).expect("4,096-derivation lowering");
        assert_eq!(artifacts.graph.nodes.len(), DERIVATION_COUNT);
        assert_eq!(artifacts.graph.hash_domains.len(), DERIVATION_COUNT);
        validate_graph(&artifacts.graph).expect("4,096-node graph must validate");

        let (plan, receipt) = crate::foreign_executable_plan::compile_foreign_executable_plan(
            &artifacts.graph,
            &artifacts.package_index,
            &nixpkgs_fixture_policy(),
            &config.package_name,
            &config.system,
        )
        .expect("4,096-node graph must plan");
        assert_eq!(plan.native_units.len(), DERIVATION_COUNT);
        assert_eq!(plan.selected_roots.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert_eq!(receipt.hash_domains.len(), DERIVATION_COUNT + RECEIPT_HASH_DOMAIN_ADDITIONS);
    }

    /// This graph exceeded 15 minutes in a release build on 2026-11-19 (loaded host), so it stays
    /// ignored; ADR 0166 records the measured limit. Run it with
    /// `cargo test --release -p mantle --bin mantle \
    ///   foreign_derivation_import::tests::foreign_nix_export_admits_the_producer_tool_graph_derivation_bound \
    ///   -- --ignored --exact`.
    #[test]
    #[ignore = "max-size producer graph (exceeded 15 min in release on 2026-11-19); run with --release -- --ignored"]
    fn foreign_nix_export_admits_the_producer_tool_graph_derivation_bound() {
        let count = MAX_GRAPH_NODES;
        let export = synthetic_nix_chain_export(count, 0);
        let config = synthetic_nix_producer_config(count);
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
            .expect("maximum-size export must normalize");
        assert_eq!(closure.len(), count);

        let artifacts = lower_nix_derivation_json_closure(&closure, &config).expect("maximum-size lowering");
        assert_eq!(artifacts.graph.nodes.len(), count);
        assert_eq!(artifacts.graph.hash_domains.len(), count);
        validate_graph(&artifacts.graph).expect("maximum-size graph must validate");

        let (plan, _receipt) = crate::foreign_executable_plan::compile_foreign_executable_plan(
            &artifacts.graph,
            &artifacts.package_index,
            &nixpkgs_fixture_policy(),
            &config.package_name,
            &config.system,
        )
        .expect("maximum-size graph must plan");
        assert_eq!(plan.native_units.len(), count);
    }

    #[test]
    fn foreign_nix_export_rejects_one_derivation_past_the_producer_tool_graph_bound() {
        let count = MAX_GRAPH_NODES.checked_add(1).expect("node bound increment");
        let export = synthetic_nix_chain_export(count, 0);

        assert_error_class(
            normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export)),
            "nix-derivation-count-out-of-range",
        );
    }

    #[test]
    fn foreign_graph_admits_the_producer_source_payload_bound() {
        let count = MAX_SOURCE_PAYLOADS;
        let export = synthetic_nix_chain_export(count, count);
        let config = synthetic_nix_producer_config(count);
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
            .expect("source-payload bound export must normalize");
        let artifacts = lower_nix_derivation_json_closure(&closure, &config).expect("source-payload bound lowering");

        assert_eq!(artifacts.graph.source_payloads.len(), count);
        validate_graph(&artifacts.graph).expect("maximum source payload graph must validate");
        let (translated, _receipt) =
            translate_foreign_graph(&artifacts.graph, Some(&artifacts.package_index), &nixpkgs_fixture_policy())
                .expect("maximum source payload graph must translate");
        let plan =
            plan_mantle_foreign_import(&translated, &artifacts.package_index, &config.package_name, &config.system)
                .expect("maximum source payload graph must plan");
        assert_eq!(plan.source_payloads.len(), count);
    }

    #[test]
    fn foreign_graph_rejects_one_source_payload_past_the_producer_bound() {
        let count = MAX_SOURCE_PAYLOADS.checked_add(1).expect("source payload bound increment");
        let export = synthetic_nix_chain_export(count, count);
        let config = synthetic_nix_producer_config(count);

        assert_error_class(
            normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
                .and_then(|closure| lower_nix_derivation_json_closure(&closure, &config).map(|_| ())),
            "source-payload-limit-exceeded",
        );

        let accepted = synthetic_nix_chain_export(MAX_SOURCE_PAYLOADS, MAX_SOURCE_PAYLOADS);
        let accepted_config = synthetic_nix_producer_config(MAX_SOURCE_PAYLOADS);
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(accepted))
            .expect("accepted export must normalize");
        let mut artifacts = lower_nix_derivation_json_closure(&closure, &accepted_config).expect("accepted lowering");
        let extra_payload = artifacts.graph.source_payloads[0].clone();
        artifacts.graph.source_payloads.push(SourcePayload {
            payload_id: format!("{}-overflow", extra_payload.payload_id),
            ..extra_payload
        });

        assert_error_class(validate_graph(&artifacts.graph).map(|_| ()), "source-payload-limit-exceeded");
    }

    #[test]
    fn foreign_nix_export_admits_the_per_node_input_edge_bound() {
        let edges = MAX_GRAPH_EDGES;
        let export = synthetic_nix_fan_in_export(edges);
        let config = synthetic_nix_producer_config(edges.checked_add(1).expect("fan-in node count"));
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
            .expect("edge-bound export must normalize");

        let artifacts = lower_nix_derivation_json_closure(&closure, &config).expect("edge-bound lowering");
        let root = artifacts
            .graph
            .nodes
            .iter()
            .find(|node| node.original_derivation == config.root_derivation)
            .expect("edge-bound root node");
        assert_eq!(root.input_derivations.len(), edges);
        validate_graph(&artifacts.graph).expect("edge-bound graph must validate");
    }

    #[test]
    fn foreign_nix_export_rejects_one_input_edge_past_the_per_node_bound() {
        let edges = MAX_GRAPH_EDGES.checked_add(1).expect("edge bound increment");
        let export = synthetic_nix_fan_in_export(edges);
        let closure = normalize_nix_derivation_json_export(NixDerivationJsonExport::Versioned(export))
            .expect("over-bound export must normalize");

        assert_error_class(
            lower_nix_derivation_json_closure(&closure, &synthetic_nix_producer_config(edges + 1)).map(|_| ()),
            "edge-limit-exceeded",
        );
    }

    #[test]
    fn foreign_graph_admits_the_field_byte_bound_and_rejects_one_byte_more() {
        let (mut graph, _index) = nix_like_hello_fixture();
        graph.nodes[0].env.insert("syntheticField".to_string(), "a".repeat(MAX_FIELD_BYTES));
        validate_graph(&graph).expect("field at the byte bound must validate");

        graph.nodes[0].env.insert("syntheticField".to_string(), "a".repeat(MAX_FIELD_BYTES + 1));
        assert_error_class(validate_graph(&graph).map(|_| ()), "field-limit-exceeded");
    }

    /// One root plus `edge_count` leaves, where the root declares one input derivation edge per
    /// leaf.
    fn synthetic_nix_fan_in_export(edge_count: usize) -> NixDerivationJsonVersionedExport {
        assert!(edge_count > 0, "synthetic fan-in needs at least one edge");
        let mut derivations = BTreeMap::new();
        for index in 0..=edge_count {
            let drv_path = synthetic_store_path("pkg", index, "drv");
            let output_path = synthetic_store_path("pkg", index, "");
            let mut input_drvs = BTreeMap::new();
            if index == edge_count {
                for leaf in 0..edge_count {
                    input_drvs.insert(synthetic_store_path("pkg", leaf, "drv"), NixDerivationJsonInput {
                        outputs: vec![OUT_OUTPUT_NAME.to_string()],
                    });
                }
            }
            derivations.insert(drv_path, NixDerivationJsonVersionedNode {
                name: format!("pkg{index}"),
                system: SYNTHETIC_NIX_SYSTEM.to_string(),
                builder: SYNTHETIC_NIX_BUILDER.to_string(),
                args: vec!["-c".to_string(), "true".to_string()],
                env: BTreeMap::from([(OUT_OUTPUT_NAME.to_string(), output_path.clone())]),
                outputs: BTreeMap::from([(OUT_OUTPUT_NAME.to_string(), NixDerivationJsonOutput {
                    path: Some(output_path),
                    hash: None,
                    hash_algo: None,
                    method: None,
                })]),
                structured_attrs: None,
                inputs: NixDerivationJsonVersionedInputs {
                    drvs: input_drvs,
                    srcs: Vec::new(),
                },
            });
        }
        debug_assert_eq!(derivations.len(), edge_count + 1);
        NixDerivationJsonVersionedExport {
            derivations,
            version: 4,
        }
    }

    const SYNTHETIC_NIX_SYSTEM: &str = "x86_64-linux";
    /// Interpreter outside any declared foreign store prefix, so compilation needs no builder
    /// mapping (a real closure carries its shell as an input derivation instead).
    const SYNTHETIC_NIX_BUILDER: &str = "/bin/sh";

    /// One synthetic v4 Nix derivation export: `derivation_count` chained `nix.derivation` nodes
    /// whose root is the last one, and `source_payload_count` distinct `inputSrcs` spread over the
    /// lowest derivation indexes.
    fn synthetic_nix_chain_export(
        derivation_count: usize,
        source_payload_count: usize,
    ) -> NixDerivationJsonVersionedExport {
        assert!(derivation_count > 0, "synthetic export needs at least one derivation");
        assert!(source_payload_count <= derivation_count, "a node can contribute at most one source");
        let mut derivations = BTreeMap::new();
        for index in 0..derivation_count {
            let drv_path = synthetic_store_path("pkg", index, "drv");
            let output_path = synthetic_store_path("pkg", index, "");
            let mut env = BTreeMap::from([(OUT_OUTPUT_NAME.to_string(), output_path.clone())]);
            let mut input_drvs = BTreeMap::new();
            if index > 0 {
                input_drvs.insert(synthetic_store_path("pkg", index - 1, "drv"), NixDerivationJsonInput {
                    outputs: vec![OUT_OUTPUT_NAME.to_string()],
                });
            }
            let input_srcs = if index < source_payload_count {
                let source_path = synthetic_store_path("src", index, "");
                env.insert("src".to_string(), source_path.clone());
                vec![source_path]
            } else {
                Vec::new()
            };
            derivations.insert(drv_path, NixDerivationJsonVersionedNode {
                name: format!("pkg{index}"),
                system: SYNTHETIC_NIX_SYSTEM.to_string(),
                builder: SYNTHETIC_NIX_BUILDER.to_string(),
                args: vec!["-c".to_string(), "true".to_string()],
                env,
                outputs: BTreeMap::from([(OUT_OUTPUT_NAME.to_string(), NixDerivationJsonOutput {
                    path: Some(output_path),
                    hash: None,
                    hash_algo: None,
                    method: None,
                })]),
                structured_attrs: None,
                inputs: NixDerivationJsonVersionedInputs {
                    drvs: input_drvs,
                    srcs: input_srcs,
                },
            });
        }
        debug_assert_eq!(derivations.len(), derivation_count);
        NixDerivationJsonVersionedExport {
            derivations,
            version: 4,
        }
    }

    fn synthetic_nix_producer_config(derivation_count: usize) -> NixProducerConfig {
        assert!(derivation_count > 0, "synthetic producer config needs a root derivation");
        NixProducerConfig {
            package_name: HELLO_PACKAGE_NAME.to_string(),
            system: SYNTHETIC_NIX_SYSTEM.to_string(),
            root_derivation: synthetic_store_path("pkg", derivation_count - 1, "drv"),
            producer_identity: "nixpkgs:synthetic-chain".to_string(),
            producer_revision: "synthetic-revision".to_string(),
            cache_hints: Vec::new(),
            unsupported_metadata_classes: Vec::new(),
        }
    }

    /// Deterministic 32-character Nix base32 digest for a synthetic store object.
    fn synthetic_store_path(prefix: &str, index: usize, suffix: &str) -> String {
        assert!(!prefix.is_empty(), "synthetic store object needs a name prefix");
        let mut value = index as u64;
        let radix = NIX_BASE32_ALPHABET.len() as u64;
        assert!(radix == 32, "Nix base32 alphabet must have 32 symbols");
        let mut digest = [NIX_BASE32_ALPHABET[0]; NIX_STORE_BASENAME_HASH_CHARS];
        for slot in digest.iter_mut().rev() {
            let symbol = usize::try_from(value % radix).expect("base32 symbol index must fit usize");
            *slot = NIX_BASE32_ALPHABET[symbol];
            value /= radix;
        }
        let digest = std::str::from_utf8(&digest).expect("Nix base32 digest must be ASCII");
        if suffix.is_empty() {
            format!("{NIX_STORE_PREFIX_WITH_SLASH}{digest}-{prefix}{index}")
        } else {
            format!("{NIX_STORE_PREFIX_WITH_SLASH}{digest}-{prefix}{index}.{suffix}")
        }
    }

    #[test]
    fn translation_rejects_unsupported_builtins_references_stale_receipts_indexes_and_features() {
        let policy = fixture_policy(&[GUIX_SOURCE_PREFIX]);
        let (graph, index) = guix_like_hello_fixture();
        let (_translated, receipt) = translate_foreign_graph(&graph, Some(&index), &policy).unwrap();

        let mut unsupported_builtin = graph.clone();
        unsupported_builtin.nodes[0].builtin = INVALID_BUILTIN.to_string();
        assert_error_class(translate_foreign_graph(&unsupported_builtin, Some(&index), &policy), "unsupported-builtin");

        let mut undeclared_ref = graph.clone();
        undeclared_ref.nodes[0].args.push(format!("cat {UNKNOWN_FOREIGN_PREFIX}/bad-input"));
        assert_error_class(
            translate_foreign_graph(&undeclared_ref, Some(&index), &policy),
            "undeclared-foreign-reference",
        );

        let mut stale_graph = graph.clone();
        stale_graph.nodes[0].name = "hello-renamed".to_string();
        assert_error_class(
            admit_translated_graph(&stale_graph, Some(&index), &policy, &receipt),
            "stale-raw-graph-digest",
        );

        let mut malformed_index = index.clone();
        malformed_index.entries[0].unsupported_metadata_classes.push(OVERLAY_METADATA_CLASS.to_string());
        assert_error_class(
            translate_foreign_graph(&graph, Some(&malformed_index), &policy),
            "unsupported-package-index-metadata",
        );

        let mut oversized = graph.clone();
        oversized.nodes[0].builder = "x".repeat(OVERSIZED_FIELD_BYTES);
        assert_error_class(translate_foreign_graph(&oversized, Some(&index), &policy), "field-limit-exceeded");

        let mut mandatory_feature = graph.clone();
        mandatory_feature.nodes[0].unsupported_features.push(UnsupportedFeature {
            class: "frontend-only-feature".to_string(),
            mandatory: true,
            message: "cannot lower feature".to_string(),
        });
        assert_error_class(
            translate_foreign_graph(&mandatory_feature, Some(&index), &policy),
            "unsupported-mandatory-feature",
        );

        let mut frontend_metadata = graph.clone();
        frontend_metadata.frontend_metadata.push(FrontendMetadata {
            class: OVERLAY_METADATA_CLASS.to_string(),
            lowered: false,
            message: "overlay order is not graph data".to_string(),
        });
        assert_error_class(
            translate_foreign_graph(&frontend_metadata, Some(&index), &policy),
            "unsupported-frontend-composition-metadata",
        );
    }

    #[test]
    fn cache_and_sandbox_policy_fail_closed_without_trust_or_capability_allowance() {
        let policy = fixture_policy(&[GUIX_SOURCE_PREFIX]);
        let (mut graph, index) = guix_like_hello_fixture();
        graph.nodes[0].cache_hints.push(CacheHint {
            cache_url: "https://cache.example.invalid".to_string(),
            trust_scope: TRUSTED_CACHE_SCOPE.to_string(),
        });
        assert_error_class(translate_foreign_graph(&graph, Some(&index), &policy), "untrusted-cache-hint");

        let mut trusted_policy = policy.clone();
        trusted_policy.trusted_cache_scopes.insert(TRUSTED_CACHE_SCOPE.to_string());
        let (translated_with_cache, _receipt) = translate_foreign_graph(&graph, Some(&index), &trusted_policy).unwrap();
        assert_eq!(translated_with_cache.nodes[0].cache_hints.len(), REQUIRED_HELLO_ROOT_COUNT);

        let (mut sandbox_graph, sandbox_index) = guix_like_hello_fixture();
        sandbox_graph.nodes[0].sandbox_capabilities.push(CHMOD_SETUID_CAPABILITY.to_string());
        assert_error_class(
            translate_foreign_graph(&sandbox_graph, Some(&sandbox_index), &policy),
            "undeclared-sandbox-capability",
        );

        let mut sandbox_policy = policy;
        sandbox_policy.allowed_sandbox_capabilities.insert(CHMOD_SETUID_CAPABILITY.to_string());
        let (translated_with_sandbox, _receipt) =
            translate_foreign_graph(&sandbox_graph, Some(&sandbox_index), &sandbox_policy).unwrap();
        let plan =
            plan_mantle_foreign_import(&translated_with_sandbox, &sandbox_index, HELLO_PACKAGE_NAME, HELLO_SYSTEM)
                .unwrap();
        assert_eq!(plan.sandbox_audit.len(), REQUIRED_HELLO_ROOT_COUNT);
        assert_eq!(plan.sandbox_audit[0].capability, CHMOD_SETUID_CAPABILITY);
    }

    #[test]
    fn embedded_source_payload_rewrite_requires_explicit_permission() {
        let policy = fixture_policy(&[GUIX_SOURCE_PREFIX]);
        let (mut graph, index) = guix_like_hello_fixture();
        graph.source_payloads[0].embedded_text = Some(format!("source mentions {GUIX_SOURCE_PREFIX}/embedded"));

        assert_error_class(
            translate_foreign_graph(&graph, Some(&index), &policy),
            "undeclared-embedded-source-rewrite",
        );

        let mut permissive_policy = policy;
        permissive_policy.allow_embedded_source_payload_rewrite = true;
        let (translated, _receipt) = translate_foreign_graph(&graph, Some(&index), &permissive_policy).unwrap();
        let embedded = translated.source_payloads[0].embedded_text.as_deref().unwrap();
        assert!(embedded.contains(DEFAULT_TARGET_PREFIX));
        assert!(!embedded.contains(GUIX_SOURCE_PREFIX));
    }

    fn nixpkgs_hello_closure() -> NixDerivationJsonClosure {
        let mut closure = BTreeMap::new();
        closure.insert(NIXPKGS_SOURCE_DRV.to_string(), nixpkgs_source_derivation());
        closure.insert(NIXPKGS_HELLO_DRV.to_string(), nixpkgs_hello_derivation());
        closure
    }

    fn nixpkgs_hello_aterm_closure() -> BTreeMap<String, nix_compat::derivation::Derivation> {
        let mut closure = BTreeMap::new();
        let source = nix_compat::derivation::Derivation::from_aterm_bytes(include_bytes!(
            "../tests/fixtures/foreign-import/nixpkgs-hello-source.drv"
        ))
        .expect("source .drv should parse");
        let hello = nix_compat::derivation::Derivation::from_aterm_bytes(include_bytes!(
            "../tests/fixtures/foreign-import/nixpkgs-hello-root.drv"
        ))
        .expect("hello .drv should parse");
        closure.insert(NIXPKGS_SOURCE_DRV.to_string(), source);
        closure.insert(NIXPKGS_HELLO_DRV.to_string(), hello);
        closure
    }

    fn nixpkgs_hello_aterm_inputs(source_prefix: &str) -> Vec<AtermDerivationInput> {
        let source_bytes = include_bytes!("../tests/fixtures/foreign-import/nixpkgs-hello-source.drv");
        let hello_bytes = include_bytes!("../tests/fixtures/foreign-import/nixpkgs-hello-root.drv");
        let source_path = restore_store_prefix(NIXPKGS_SOURCE_DRV, NIX_SOURCE_PREFIX, source_prefix);
        let hello_path = restore_store_prefix(NIXPKGS_HELLO_DRV, NIX_SOURCE_PREFIX, source_prefix);
        vec![
            AtermDerivationInput {
                logical_path: source_path,
                bytes: restore_store_prefix(
                    std::str::from_utf8(source_bytes).expect("source fixture must be UTF-8"),
                    NIX_SOURCE_PREFIX,
                    source_prefix,
                )
                .into_bytes(),
            },
            AtermDerivationInput {
                logical_path: hello_path,
                bytes: restore_store_prefix(
                    std::str::from_utf8(hello_bytes).expect("root fixture must be UTF-8"),
                    NIX_SOURCE_PREFIX,
                    source_prefix,
                )
                .into_bytes(),
            },
        ]
    }

    fn versioned_nix_export_with_fod_env_path(include_env_out: bool) -> NixDerivationJsonVersionedExport {
        let mut env = BTreeMap::from([
            ("builder".to_string(), "builtin:fetchurl".to_string()),
            ("name".to_string(), "hello-source".to_string()),
            ("system".to_string(), "builtin".to_string()),
            (NIX_URL_ENV.to_string(), "https://source.example.invalid/hello.txt".to_string()),
        ]);
        if include_env_out {
            env.insert(OUT_OUTPUT_NAME.to_string(), NIXPKGS_SOURCE_OUT.to_string());
        }
        let source_key = NIXPKGS_SOURCE_DRV
            .strip_prefix(NIX_STORE_PREFIX_WITH_SLASH)
            .expect("fixture drv should have Nix store prefix")
            .to_string();
        let mut derivations = BTreeMap::new();
        derivations.insert(source_key, NixDerivationJsonVersionedNode {
            name: "hello-source".to_string(),
            system: "builtin".to_string(),
            builder: "builtin:fetchurl".to_string(),
            args: Vec::new(),
            env,
            outputs: BTreeMap::from([(OUT_OUTPUT_NAME.to_string(), NixDerivationJsonOutput {
                path: None,
                hash: Some("sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa=".to_string()),
                hash_algo: None,
                method: None,
            })]),
            structured_attrs: None,
            inputs: NixDerivationJsonVersionedInputs::default(),
        });
        NixDerivationJsonVersionedExport {
            derivations,
            version: 4,
        }
    }

    fn nixpkgs_source_derivation() -> NixDerivationJsonNode {
        let mut outputs = BTreeMap::new();
        outputs.insert(OUT_OUTPUT_NAME.to_string(), NixDerivationJsonOutput {
            path: Some(NIXPKGS_SOURCE_OUT.to_string()),
            hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            hash_algo: Some("r:sha256".to_string()),
            method: None,
        });
        NixDerivationJsonNode {
            name: "hello-source".to_string(),
            system: HELLO_SYSTEM.to_string(),
            builder: "/nix/store/55555555555555555555555555555555-builtin-fetchurl".to_string(),
            args: Vec::new(),
            env: BTreeMap::from([(NIX_URL_ENV.to_string(), "https://source.example.invalid/hello.txt".to_string())]),
            outputs,
            input_drvs: BTreeMap::new(),
            input_srcs: Vec::new(),
        }
    }

    fn nixpkgs_hello_derivation() -> NixDerivationJsonNode {
        let mut outputs = BTreeMap::new();
        outputs.insert(OUT_OUTPUT_NAME.to_string(), NixDerivationJsonOutput {
            path: Some(NIXPKGS_HELLO_OUT.to_string()),
            hash: None,
            hash_algo: None,
            method: None,
        });
        let mut input_drvs = BTreeMap::new();
        input_drvs.insert(NIXPKGS_SOURCE_DRV.to_string(), NixDerivationJsonInput {
            outputs: vec![OUT_OUTPUT_NAME.to_string()],
        });
        NixDerivationJsonNode {
            name: HELLO_PACKAGE_NAME.to_string(),
            system: HELLO_SYSTEM.to_string(),
            builder: "/nix/store/33333333333333333333333333333333-bash/bin/bash".to_string(),
            args: vec!["-c".to_string(), "cp $src $out".to_string()],
            env: BTreeMap::from([
                ("out".to_string(), NIXPKGS_HELLO_OUT.to_string()),
                ("src".to_string(), NIXPKGS_SOURCE_OUT.to_string()),
            ]),
            outputs,
            input_drvs,
            input_srcs: Vec::new(),
        }
    }

    fn nixpkgs_producer_config() -> NixProducerConfig {
        NixProducerConfig {
            package_name: HELLO_PACKAGE_NAME.to_string(),
            system: HELLO_SYSTEM.to_string(),
            root_derivation: NIXPKGS_HELLO_DRV.to_string(),
            producer_identity: "nixpkgs:hello-fixture".to_string(),
            producer_revision: "fixture-revision".to_string(),
            cache_hints: vec![CacheHint {
                cache_url: CACHE_NIXOS_ORG_URL.to_string(),
                trust_scope: TRUSTED_CACHE_SCOPE.to_string(),
            }],
            unsupported_metadata_classes: Vec::new(),
        }
    }

    fn nixpkgs_fixture_policy() -> TranslationPolicy {
        let mut policy = fixture_policy(&[NIX_SOURCE_PREFIX]);
        policy
            .builtin_mappings
            .insert(NIX_DERIVATION_BUILTIN.to_string(), "mantle.foreign.nix.derivation".to_string());
        policy.trusted_cache_scopes.insert(TRUSTED_CACHE_SCOPE.to_string());
        policy
    }

    fn fixture_policy(source_prefixes: &[&str]) -> TranslationPolicy {
        let mut builtin_mappings = BTreeMap::new();
        builtin_mappings.insert(FIXED_OUTPUT_FETCH_BUILTIN.to_string(), "mantle.fetch".to_string());
        TranslationPolicy {
            source_prefixes: source_prefixes.iter().map(|prefix| (*prefix).to_string()).collect(),
            target_prefix: DEFAULT_TARGET_PREFIX.to_string(),
            rewrite_builder: true,
            rewrite_args: true,
            rewrite_env: true,
            rewrite_sources: true,
            rewrite_declared_references: true,
            allow_embedded_source_payload_rewrite: false,
            builtin_mappings,
            output_path_recompute_mode: RECOMPUTE_BLAKE3_MODE.to_string(),
            trusted_cache_scopes: BTreeSet::new(),
            allowed_sandbox_capabilities: BTreeSet::new(),
        }
    }

    fn assert_error_class<T>(result: Result<T, ImportDiagnostic>, expected_class: &str) {
        let err = match result {
            Ok(_) => panic!("expected {expected_class} diagnostic"),
            Err(err) => err,
        };
        assert_eq!(err.class, expected_class);
        assert!(!err.message.is_empty());
    }
}
