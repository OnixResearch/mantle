//! Build orchestration: recursively build derivations, check cache,
//! persist outputs.

#[path = "ca_input_resolution.rs"]
mod ca_input_resolution;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use ca_input_resolution::AdmittedResolvedInput;
use ca_input_resolution::ResolvedDerivation;
use ca_input_resolution::resolve_ca_inputs;
use crunch_action_result_core::DiscoveredActionResultCandidate;
use crunch_action_result_core::StrongReuseRequest;
use crunch_action_result_core::plan_strong_reuse;
use crunch_store::ArtifactProvenance;
use crunch_store::GcRootSource;
use crunch_store::OutputSubstitutionReport;
use crunch_store::layer::StoreLayer;
use nix_compat::derivation::Derivation;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::store_path::StorePath;
use snix_build::buildservice::BuildService;
use snix_castore::Node;
#[cfg(test)]
use snix_castore::blobservice::BlobService;
#[cfg(test)]
use snix_castore::directoryservice::DirectoryService;
use snix_store::path_info::PathInfo;
#[cfg(test)]
use snix_store::pathinfoservice::PathInfoService;
use tracing::debug;
use tracing::info;

use crate::ActionResultRuntimeReport;
use crate::ActionResultTransferEvidence;
use crate::BuildNetworkPolicyReport;
use crate::Error;
use crate::HermeticityAuditEvent;
use crate::HermeticityMode;
use crate::action_result::ACTION_RESULT_DISPOSITION_CONFLICT;
use crate::action_result::ACTION_RESULT_DISPOSITION_MISS;
use crate::action_result::ACTION_RESULT_DISPOSITION_REUSED;
use crate::action_result::action_ref_for_bound_roots;
use crate::action_result::action_ref_for_derivation;
use crate::action_result::candidate_admission_facts_with_action_ref;
use crate::action_result::discovery_runtime_report;
use crate::action_result::policy_refs_for_admissible_modes;
use crate::action_result::publication_runtime_report;
#[cfg(test)]
use crate::action_result::signed_record_for_outputs;
use crate::action_result::signed_record_for_outputs_with_action_ref;
use crate::action_result::trust_policy_for_admissible_actions;
use crate::build_request::bind_plan_output_request;
use crate::build_request::collect_input_paths;
use crate::build_request::derivation_to_build_request;
use crate::finish_gates;
use crate::fod::verify_fod_hash;
use crate::references::resolve_references;
use crate::registry::DerivationRegistry;
use crate::signing::KeyPair;
use crate::signing::{self};

/// A subtree already observed without following links; the store still verifies
/// its content when it atomically publishes the signed source batch.
pub(crate) struct BuilderSourceSlice<'a> {
    pub observed: &'a crunch_store::ObservedSourceSlice,
    pub store_name: &'a str,
}

const DERIVATION_SUFFIX: &str = ".drv";
const MAX_FINISH_REFERENCE_FINDINGS: usize = 128;
const CA_LOGICAL_NODE_DOMAIN: &[u8] = b"mantle.ca-logical-node.v2";

/// Per-derivation realized CA outputs observed during the active orchestration session.
#[derive(Debug, Clone)]
struct CaSessionOutputRecord {
    /// Realized `output_ca_blake3` for every output name produced by this derivation.
    output_ca_by_name: BTreeMap<String, String>,
    /// Measured public ABI digest (computed from actual produced output artifacts) per output name.
    abi_digest_by_name: BTreeMap<String, String>,
    /// `true` iff this node's output bytes are exact (either actually built/cached this session
    /// or skipped exclusively via `ExactOutput`). `false` if skipped via `AbiSurface`, which
    /// forbids downstream `ExecutableOrLink` nodes from skipping.
    exact_output_chain_intact: bool,
}

fn canonical_input_drv_slots(derivation: &Derivation) -> Vec<(StorePath<String>, Vec<String>)> {
    let mut slots: Vec<(StorePath<String>, Vec<String>)> = derivation
        .input_derivations
        .iter()
        .map(|(dep_path, outputs)| (dep_path.clone(), outputs.iter().cloned().collect()))
        .collect();
    slots.sort_by(|(left_path, left_outs), (right_path, right_outs)| {
        left_path
            .name()
            .cmp(right_path.name())
            .then_with(|| left_outs.cmp(right_outs))
            .then_with(|| left_path.digest().cmp(right_path.digest()))
    });
    slots
}

fn substitute_canonical_placeholders(input: &[u8], replacements: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    if replacements.is_empty() || input.is_empty() {
        return input.to_vec();
    }
    let mut out = Vec::with_capacity(input.len());
    let mut cursor = 0usize;
    while cursor < input.len() {
        let mut matched: Option<(&[u8], &[u8])> = None;
        for (old, new) in replacements {
            if !old.is_empty() && input[cursor..].starts_with(old.as_slice()) {
                matched = Some((old.as_slice(), new.as_slice()));
                break;
            }
        }
        if let Some((old, new)) = matched {
            out.extend_from_slice(new);
            cursor = cursor.saturating_add(old.len());
        } else {
            out.push(input[cursor]);
            cursor = cursor.saturating_add(1);
        }
    }
    out
}

struct CanonicalNodeHasher {
    hasher: blake3::Hasher,
}

impl CanonicalNodeHasher {
    fn new(domain: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(domain);
        hasher.update(&[0]);
        Self { hasher }
    }

    fn push_count(&mut self, count: usize) {
        self.hasher.update(&(count as u64).to_le_bytes());
    }

    fn push_bytes(&mut self, tag: u8, bytes: &[u8]) {
        self.hasher.update(&[tag]);
        self.hasher.update(&(bytes.len() as u64).to_le_bytes());
        self.hasher.update(bytes);
    }

    fn finalize_hex(self) -> String {
        self.hasher.finalize().to_hex().to_string()
    }
}

fn ca_node_artifact_kind(derivation: &Derivation) -> crate::ca_early_cutoff::NodeArtifactKind {
    derivation
        .environment
        .get(crate::ca_early_cutoff::CA_NODE_ARTIFACT_KIND_ENV_KEY)
        .and_then(|raw| std::str::from_utf8(raw.as_ref()).ok())
        .map(crate::ca_early_cutoff::NodeArtifactKind::parse_fail_closed)
        .unwrap_or(crate::ca_early_cutoff::NodeArtifactKind::ExecutableOrLink)
}

/// Compute a canonical self-input derivation BLAKE3 hash covering ALL non-input-drv
/// attributes of the derivation:
/// - derivation name (`drv_path.name()`)
/// - `system`
/// - `builder` (with input-drv paths normalized to canonical slot placeholders)
/// - `arguments` (normalized)
/// - `input_sources` (sorted full store paths)
/// - `outputs` (sorted output names and addressing mode / FOD hash algo & digest)
/// - canonical `input_derivations` topology (sorted `(drv_name, requested_outputs)`)
/// - `environment` (sorted key/value pairs, normalizing volatile own-output paths and substituting
///   input-drv store/output paths with their canonical placeholder indices)
///
/// Any edit to `src`, `env`, `args`, `builder`, `system`, `outputs`, or `name` produces
/// a brand-new logical node key and can NEVER collide with a prior build's realization.
fn ca_logical_node_blake3(
    drv_path: &StorePath<String>,
    derivation: &Derivation,
    known_paths: &DerivationRegistry,
    store_dir: &str,
) -> String {
    let slots = canonical_input_drv_slots(derivation);
    let mut replacement_map: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    for (slot_idx, (dep_path, requested_outputs)) in slots.iter().enumerate() {
        let dep_abs = dep_path.to_absolute_path_with_prefix(store_dir);
        let drv_placeholder = format!("<input-drv-path:{slot_idx}:{}>", dep_path.name()).into_bytes();
        replacement_map.entry(dep_abs.as_bytes().to_vec()).or_insert(drv_placeholder);

        if let Some(entry) = known_paths.get_by_drv_path(&dep_abs) {
            for out_name in requested_outputs {
                let out_placeholder = format!("<input-drv-out:{slot_idx}:{}:{out_name}>", dep_path.name()).into_bytes();
                if let Some(path) = entry.derivation.outputs.get(out_name).and_then(|o| o.path.as_ref()) {
                    replacement_map
                        .entry(path.to_absolute_path_with_prefix(store_dir).into_bytes())
                        .or_insert_with(|| out_placeholder.clone());
                }
                if let Some(path) = entry
                    .resolved_derivation
                    .as_ref()
                    .and_then(|d| d.outputs.get(out_name))
                    .and_then(|o| o.path.as_ref())
                {
                    replacement_map
                        .entry(path.to_absolute_path_with_prefix(store_dir).into_bytes())
                        .or_insert_with(|| out_placeholder.clone());
                }
                if let Some(path) = entry.resolved_outputs.get(out_name) {
                    replacement_map
                        .entry(path.to_absolute_path_with_prefix(store_dir).into_bytes())
                        .or_insert_with(|| out_placeholder.clone());
                }
                if let Some(raw_env) = entry.derivation.environment.get(out_name)
                    && !raw_env.is_empty()
                    && raw_env.as_slice().starts_with(store_dir.as_bytes())
                {
                    replacement_map.entry(raw_env.as_slice().to_vec()).or_insert_with(|| out_placeholder.clone());
                }
            }
        }
    }

    for (out_name, output) in &derivation.outputs {
        let self_placeholder = format!("<self-output:{out_name}>").into_bytes();
        if let Some(path) = &output.path {
            replacement_map
                .entry(path.to_absolute_path_with_prefix(store_dir).into_bytes())
                .or_insert_with(|| self_placeholder.clone());
        }
        if let Some(raw_env) = derivation.environment.get(out_name)
            && !raw_env.is_empty()
            && raw_env.as_slice().starts_with(store_dir.as_bytes())
        {
            replacement_map.entry(raw_env.as_slice().to_vec()).or_insert(self_placeholder);
        }
    }

    let mut replacements: Vec<(Vec<u8>, Vec<u8>)> = replacement_map.into_iter().collect();
    replacements.sort_by(|(left_old, _), (right_old, _)| {
        right_old.len().cmp(&left_old.len()).then_with(|| left_old.cmp(right_old))
    });

    let mut hasher = CanonicalNodeHasher::new(CA_LOGICAL_NODE_DOMAIN);

    // 1. Canonical derivation name.
    hasher.push_bytes(1, drv_path.name().as_bytes());
    // 2. Target system.
    hasher.push_bytes(2, derivation.system.as_bytes());
    // 3. Normalized builder path.
    let norm_builder = substitute_canonical_placeholders(derivation.builder.as_bytes(), &replacements);
    hasher.push_bytes(3, &norm_builder);

    // 4. Normalized arguments.
    hasher.push_count(derivation.arguments.len());
    for arg in &derivation.arguments {
        let norm_arg = substitute_canonical_placeholders(arg.as_bytes(), &replacements);
        hasher.push_bytes(4, &norm_arg);
    }

    // 5. Sorted input sources (full content-addressed store paths).
    hasher.push_count(derivation.input_sources.len());
    for src in &derivation.input_sources {
        hasher.push_bytes(5, src.to_absolute_path_with_prefix(store_dir).as_bytes());
    }

    // 6. Sorted outputs (names, addressing mode, and fixed-output hash algos/digests).
    hasher.push_count(derivation.outputs.len());
    for (out_name, output) in &derivation.outputs {
        hasher.push_bytes(6, out_name.as_bytes());
        match &output.ca_hash {
            Some(ca_hash) => {
                hasher.push_bytes(6, b"ca");
                hasher.push_bytes(6, format!("{ca_hash:?}").as_bytes());
            }
            None if output.path.is_some() => {
                hasher.push_bytes(6, b"ia");
            }
            None => {
                hasher.push_bytes(6, b"floating-ca");
            }
        }
    }

    // 7. Canonical input-derivation slot topology (names and requested output sets).
    hasher.push_count(slots.len());
    for (dep_path, requested_outputs) in &slots {
        hasher.push_bytes(7, dep_path.name().as_bytes());
        hasher.push_count(requested_outputs.len());
        for out_name in requested_outputs {
            hasher.push_bytes(7, out_name.as_bytes());
        }
    }

    // 8. Sorted environment key/value pairs (with volatile output and input-drv paths normalized).
    hasher.push_count(derivation.environment.len());
    for (key, value) in &derivation.environment {
        hasher.push_bytes(8, key.as_bytes());
        if derivation.outputs.contains_key(key) {
            hasher.push_bytes(8, format!("<self-output:{key}>").as_bytes());
        } else {
            let norm_val = substitute_canonical_placeholders(value.as_slice(), &replacements);
            hasher.push_bytes(8, &norm_val);
        }
    }

    hasher.finalize_hex()
}

fn ca_output_blake3_from_path_info(path_info: &PathInfo) -> String {
    blake3::hash(&path_info.nar_sha256).to_hex().to_string()
}

fn sign_ca_attestation_with_keypair(
    keypair: &KeyPair,
    key: &crate::ca_early_cutoff::CaRealizationKey,
    output_ca_blake3: &str,
    abi_digest: Option<&str>,
) -> crate::ca_early_cutoff::CaAttestation {
    let payload = crate::ca_early_cutoff::canonical_attestation_bytes(key, output_ca_blake3, abi_digest);
    let signature = keypair.signing_key.sign(&payload);
    crate::ca_early_cutoff::CaAttestation {
        signer_id: keypair.signing_key.name().to_string(),
        verifying_key_hex: data_encoding::HEXLOWER.encode(&keypair.verifying_key.public_key_bytes()),
        signature_hex: data_encoding::HEXLOWER.encode(signature.bytes()),
    }
}

fn recorded_action_ref_for_parent(parent: &crate::registry::RegistryEntry, store_dir: &str) -> Result<String, Error> {
    if let Some(action_ref) = &parent.resolved_action_ref {
        return Ok(action_ref.clone());
    }
    if parent.derivation.environment.contains_key(crate::plan_output_binding::PLAN_OUTPUT_BINDINGS_ENV_KEY) {
        return Err(Error::CacheVerification(
            "ca-realisation-untrusted: bound parent has no signed action identity".to_owned(),
        ));
    }
    let resolved = parent.resolved_derivation.as_deref().unwrap_or(parent.derivation.as_ref());
    Ok(action_ref_for_derivation(resolved, store_dir))
}

fn path_info_deriver(drv_path: &StorePath<String>) -> Result<StorePath<String>, Error> {
    let name = drv_path.name().strip_suffix(DERIVATION_SUFFIX).unwrap_or_else(|| drv_path.name());
    if name.is_empty() {
        return Err(Error::Store("PathInfo deriver name is empty after normalization".to_string()));
    }
    let deriver = StorePath::<String>::from_name_and_digest_fixed(name, *drv_path.digest())
        .map_err(|error| Error::Store(format!("normalizing PathInfo deriver {drv_path}: {error}")))?;
    debug_assert!(!deriver.name().is_empty());
    debug_assert_eq!(deriver.digest(), drv_path.digest());
    Ok(deriver)
}

fn push_unique_store_paths(
    ordered_paths: &mut Vec<StorePath<String>>,
    seen_paths: &mut HashSet<StorePath<String>>,
    new_paths: impl IntoIterator<Item = StorePath<String>>,
) {
    for path in new_paths {
        let was_inserted = seen_paths.insert(path.clone());
        if was_inserted {
            ordered_paths.push(path);
        }
    }
}

fn merge_sandbox_input_closures(
    mut direct_input_paths: BTreeSet<StorePath<String>>,
    source_paths: &[StorePath<String>],
    closure_sets: &[Vec<StorePath<String>>],
) -> BTreeSet<StorePath<String>> {
    let direct_count = direct_input_paths.len();
    direct_input_paths.extend(source_paths.iter().cloned());
    for closure in closure_sets {
        direct_input_paths.extend(closure.iter().cloned());
    }
    debug_assert!(direct_input_paths.len() >= direct_count);
    debug_assert!(source_paths.iter().all(|path| direct_input_paths.contains(path)));
    debug_assert!(closure_sets.iter().flatten().all(|path| direct_input_paths.contains(path)));
    direct_input_paths
}

#[derive(Debug, Default)]
struct ResolvedSourceInputs {
    paths: Vec<StorePath<String>>,
    nodes: HashMap<StorePath<String>, Node>,
}

#[cfg(test)]
impl ResolvedSourceInputs {
    fn from_paths(paths: Vec<StorePath<String>>) -> Self {
        Self {
            paths,
            nodes: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceClosureDisposition {
    Resolve,
    ReuseCurrentSessionOutput,
}

fn source_closure_disposition(is_current_session_output: bool) -> SourceClosureDisposition {
    if is_current_session_output {
        SourceClosureDisposition::ReuseCurrentSessionOutput
    } else {
        SourceClosureDisposition::Resolve
    }
}

fn has_traversal_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, std::path::Component::ParentDir | std::path::Component::CurDir))
}

fn normalized_store_root_str(store_root: &Path) -> Result<&str, Error> {
    let raw = store_root.to_str().ok_or_else(|| Error::Store("host store root must be valid UTF-8".to_string()))?;
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || !store_root.is_absolute() || has_traversal_component(store_root) {
        return Err(Error::Store(format!(
            "host store root must be a normalized non-root absolute path: {}",
            store_root.display()
        )));
    }
    debug_assert!(trimmed.starts_with('/'));
    debug_assert!(!trimmed.ends_with('/'));
    Ok(trimmed)
}

/// Validate that `candidate` is a single valid Nix store entry directly contained
/// under `store_root`, rejecting traversal (`..`/`.`), paths outside `store_root`,
/// invalid store-path basenames, and symlinks that escape `store_root`.
pub(crate) fn validate_contained_host_store_path(store_root: &Path, candidate: &Path) -> Result<PathBuf, Error> {
    let trimmed_root = normalized_store_root_str(store_root)?;
    if !candidate.is_absolute() || has_traversal_component(candidate) {
        return Err(Error::Store(format!("host store path traversal rejected: {}", candidate.display())));
    }
    let clean_root = Path::new(trimmed_root);
    if candidate.parent() != Some(clean_root) {
        return Err(Error::Store(format!(
            "host store path {} is outside store prefix {trimmed_root}",
            candidate.display()
        )));
    }
    StorePath::<String>::from_absolute_path_with_prefix(candidate.as_os_str().as_encoded_bytes(), trimmed_root)
        .map_err(|error| {
            Error::Store(format!(
                "host store path {} is not a valid store entry under {trimmed_root}: {error}",
                candidate.display()
            ))
        })?;

    if std::fs::symlink_metadata(candidate).is_ok() {
        let canonical_root = std::fs::canonicalize(clean_root)
            .map_err(|error| Error::Store(format!("canonicalizing host store root {trimmed_root}: {error}")))?;
        let canonical_candidate = std::fs::canonicalize(candidate).map_err(|error| {
            Error::Store(format!(
                "canonicalizing host store entry {} failed (dangling or inaccessible): {error}",
                candidate.display()
            ))
        })?;
        if !canonical_candidate.starts_with(&canonical_root) || canonical_candidate == canonical_root {
            return Err(Error::Store(format!(
                "host store symlink {} escapes store prefix {trimmed_root}",
                candidate.display()
            )));
        }
    }

    debug_assert_eq!(candidate.parent(), Some(clean_root));
    Ok(candidate.to_path_buf())
}

fn probe_store_root_entry(store_root: &Path, path: &StorePath<String>) -> Result<Option<PathBuf>, Error> {
    assert!(!path.name().is_empty(), "store path name must not be empty");
    let trimmed_root = normalized_store_root_str(store_root)?;
    let candidate = PathBuf::from(path.to_absolute_path_with_prefix(trimmed_root));
    let validated = validate_contained_host_store_path(store_root, &candidate)?;
    if validated.exists() {
        return Ok(Some(validated));
    }
    Ok(None)
}

fn derivation_uses_mutable_workspace(derivation: &Derivation) -> Result<bool, Error> {
    let Some(raw) = derivation.environment.get(crate::build_request::WORKSPACE_POLICY_ENV) else {
        return Ok(false);
    };
    let policy: crate::WorkspacePolicy = serde_json::from_slice(raw.as_ref())
        .map_err(|error| Error::Store(format!("invalid stateful workspace policy: {error}")))?;
    crate::validate_workspace_policy(&policy)
        .map_err(|reason| Error::Store(format!("invalid stateful workspace policy: {}", reason.as_str())))?;
    Ok(policy.mode == crate::WorkspaceMode::MutableSession)
}

/// The result of building a single derivation.
#[derive(Debug, Clone)]
pub struct BuildOutcome {
    /// The derivation store path (the .drv path).
    pub drv_path: StorePath<String>,
    /// Output name → PathInfo for each output.
    pub outputs: BTreeMap<String, PathInfo>,
    /// Output name → substitution reporting for successful remote cache hits.
    pub substitutions: BTreeMap<String, OutputSubstitutionReport>,
    /// Whether the build was served from cache (output already existed).
    pub cached: bool,
    /// Captured build stdout+stderr, if available.
    pub log: Option<String>,
    /// Separate local sandbox admission-wait and execution timing, when built locally.
    pub sandbox_timing: Option<snix_build::buildservice::SandboxExecutionTiming>,
}

pub(crate) struct PrepareBuildInput<'a> {
    pub(crate) drv_path: &'a StorePath<String>,
    pub(crate) derivation: Arc<Derivation>,
    pub(crate) is_root: bool,
    pub(crate) bound_plan_outputs: &'a [(String, StorePath<String>)],
    pub(crate) demanded_outputs: Option<&'a BTreeSet<String>>,
}

pub(crate) struct PreflightRootInput<'a> {
    pub(crate) drv_path: &'a StorePath<String>,
    pub(crate) derivation: Arc<Derivation>,
    pub(crate) demanded_outputs: Option<&'a BTreeSet<String>>,
    pub(crate) cancellation: Option<&'a tokio::sync::watch::Receiver<bool>>,
}

struct CacheCheckHit {
    infos: BTreeMap<String, PathInfo>,
    substitutions: BTreeMap<String, OutputSubstitutionReport>,
}

struct CacheCheckRequest<'a> {
    drv_path: &'a StorePath<String>,
    derivation: &'a Derivation,
    is_root: bool,
    is_demand_projection_eligible: bool,
    demanded_outputs: Option<&'a BTreeSet<String>>,
}

struct DemandProjectionInput<'a> {
    derivation: &'a Derivation,
    entry: Option<&'a crate::registry::RegistryEntry>,
    bound_plan_outputs: &'a [(String, StorePath<String>)],
    is_mutable_workspace: bool,
    has_resolved_identity: bool,
}

fn format_available_outputs(derivation: &Derivation) -> String {
    let available: Vec<&str> = derivation.outputs.keys().map(String::as_str).collect();
    available.join(", ")
}

fn validate_demanded_outputs(
    drv_name: &str,
    derivation: &Derivation,
    demanded_outputs: Option<&BTreeSet<String>>,
) -> Result<(), Error> {
    assert!(!drv_name.is_empty(), "derivation name must not be empty");
    let Some(demanded) = demanded_outputs else {
        return Ok(());
    };
    if demanded.is_empty() {
        return Err(Error::InvalidOutputSelection {
            drv_name: drv_name.to_string(),
            output: "<empty>".to_string(),
            available: format_available_outputs(derivation),
        });
    }
    for output_name in demanded {
        if !derivation.outputs.contains_key(output_name) {
            return Err(Error::InvalidOutputSelection {
                drv_name: drv_name.to_string(),
                output: output_name.clone(),
                available: format_available_outputs(derivation),
            });
        }
    }
    debug_assert!(demanded.iter().all(|name| derivation.outputs.contains_key(name)));
    Ok(())
}

fn is_input_addressed_output(output: &nix_compat::derivation::Output) -> bool {
    if output.path.is_none() {
        return false;
    }
    output.ca_hash.is_none()
}

fn is_drv_output_path(output: &nix_compat::derivation::Output) -> bool {
    output.path.as_ref().is_some_and(|path| path.name().ends_with(DERIVATION_SUFFIX))
}

fn is_demand_projection_eligible(input: DemandProjectionInput<'_>) -> bool {
    assert!(!input.derivation.outputs.is_empty(), "derivation must declare at least one output");
    if input.is_mutable_workspace {
        return false;
    }
    if input.has_resolved_identity {
        return false;
    }
    if !input.bound_plan_outputs.is_empty() {
        return false;
    }
    if !input.derivation.outputs.values().all(is_input_addressed_output) {
        return false;
    }
    if input.derivation.environment.contains_key(crate::plan_output_binding::PLAN_OUTPUT_BINDINGS_ENV_KEY) {
        return false;
    }
    if input.derivation.outputs.values().any(is_drv_output_path) {
        return false;
    }
    let Some(entry) = input.entry else {
        return false;
    };
    debug_assert_eq!(entry.derivation.outputs.len(), input.derivation.outputs.len());
    if !entry.dynamic_plan_outputs.is_empty() {
        return false;
    }
    entry.dynamic_admission_identity.is_none()
}

fn is_preflight_eligible_entry_base(entry: &crate::registry::RegistryEntry) -> bool {
    assert!(!entry.drv_path.name().is_empty(), "registry entry drv_path must have a name");
    debug_assert!(
        entry.resolved_drv_path.as_ref().is_none_or(|resolved| !resolved.name().is_empty()),
        "resolved drv_path must have a name"
    );
    if entry.derivation.outputs.is_empty() {
        return false;
    }
    if entry.content_addressed {
        return false;
    }
    if !entry.dynamic_plan_outputs.is_empty() {
        return false;
    }
    if entry.dynamic_admission_identity.is_some() {
        return false;
    }
    if entry.derivation.environment.contains_key(crate::plan_output_binding::PLAN_OUTPUT_BINDINGS_ENV_KEY) {
        return false;
    }
    if entry.derivation.outputs.values().any(|output| output.path.is_none()) {
        return false;
    }
    if entry.derivation.outputs.values().any(is_drv_output_path) {
        return false;
    }
    if entry.resolved_drv_path.as_ref().is_some_and(|resolved| resolved != &entry.drv_path) {
        return false;
    }
    matches!(derivation_uses_mutable_workspace(entry.derivation.as_ref()), Ok(false))
}

fn enqueue_preflight_deps(
    derivation: &Derivation,
    known_paths: &DerivationRegistry,
    visited: &mut BTreeSet<String>,
    queue: &mut VecDeque<StorePath<String>>,
    max_entries: usize,
) -> bool {
    assert!(max_entries > 0, "max_entries must be positive");
    assert!(!known_paths.store_dir().is_empty(), "registry store_dir must not be empty");
    for (dep_sp, dep_outputs) in &derivation.input_derivations {
        let dep_abs = dep_sp.to_absolute_path_with_prefix(known_paths.store_dir());
        let Some(dep_entry) = known_paths.get_by_drv_path(&dep_abs) else {
            return false;
        };
        if validate_demanded_outputs(dep_sp.name(), &dep_entry.derivation, Some(dep_outputs)).is_err() {
            return false;
        }
        if !visited.insert(dep_abs) {
            continue;
        }
        if visited.len() > max_entries {
            return false;
        }
        queue.push_back(dep_sp.clone());
    }
    debug_assert!(visited.len() <= max_entries);
    true
}

pub(crate) fn is_preflight_eligible_root(drv_path: &StorePath<String>, known_paths: &DerivationRegistry) -> bool {
    assert!(!drv_path.name().is_empty(), "root derivation name must not be empty");
    assert!(!known_paths.store_dir().is_empty(), "registry store_dir must not be empty");
    let root_abs = drv_path.to_absolute_path_with_prefix(known_paths.store_dir());
    let Some(root_entry) = known_paths.get_by_drv_path(&root_abs) else {
        return false;
    };
    if root_entry.derivation.input_derivations.is_empty() {
        return false;
    }
    if !is_preflight_eligible_entry_base(root_entry) {
        return false;
    }
    if !root_entry.derivation.outputs.values().all(is_input_addressed_output) {
        return false;
    }

    let Ok(max_entries) = usize::try_from(crate::registry::MAX_ENTRIES) else {
        return false;
    };
    let mut visited: BTreeSet<String> = BTreeSet::from([root_abs]);
    let mut queue: VecDeque<StorePath<String>> = VecDeque::new();
    if !enqueue_preflight_deps(root_entry.derivation.as_ref(), known_paths, &mut visited, &mut queue, max_entries) {
        return false;
    }

    for _ in 0..crate::registry::MAX_ENTRIES {
        let Some(current_sp) = queue.pop_front() else {
            debug_assert!(visited.len() <= max_entries);
            return true;
        };
        let current_abs = current_sp.to_absolute_path_with_prefix(known_paths.store_dir());
        let Some(entry) = known_paths.get_by_drv_path(&current_abs) else {
            return false;
        };
        if !is_preflight_eligible_entry_base(entry) {
            return false;
        }
        if !enqueue_preflight_deps(entry.derivation.as_ref(), known_paths, &mut visited, &mut queue, max_entries) {
            return false;
        }
    }

    queue.is_empty()
}

fn is_preflight_cancelled(cancellation: Option<&tokio::sync::watch::Receiver<bool>>) -> bool {
    cancellation.is_some_and(|receiver| *receiver.borrow() || receiver.has_changed().is_err())
}

fn projected_derivation_for_outputs(derivation: &Derivation, selected: &BTreeSet<String>) -> Derivation {
    assert!(!selected.is_empty(), "projected derivation requires at least one output");
    let mut projected = derivation.clone();
    projected.outputs.retain(|name, _| selected.contains(name));
    assert_eq!(projected.outputs.len(), selected.len(), "projected outputs must match selection");
    projected
}

fn single_output_probe_derivation(derivation: &Derivation, store_path: StorePath<String>) -> Derivation {
    assert!(!store_path.name().is_empty(), "probe store path name must not be empty");
    let mut probe = derivation.clone();
    probe.outputs = BTreeMap::from([("out".to_string(), nix_compat::derivation::Output {
        path: Some(store_path),
        ca_hash: None,
    })]);
    assert_eq!(probe.outputs.len(), 1);
    probe
}

fn sibling_output_name_for_path<'a>(derivation: &'a Derivation, path: &StorePath<String>) -> Option<&'a str> {
    derivation.outputs.iter().find_map(|(name, output)| {
        if output.path.as_ref() == Some(path) {
            Some(name.as_str())
        } else {
            None
        }
    })
}

struct PlainCacheEligibilityInput<'a> {
    derivation: &'a Derivation,
    bound_plan_outputs: &'a [(String, StorePath<String>)],
    is_mutable_workspace: bool,
    has_resolved_identity: bool,
}

fn is_plain_pathinfo_cache_eligible(input: PlainCacheEligibilityInput<'_>) -> bool {
    if input.is_mutable_workspace {
        return false;
    }
    if !input.bound_plan_outputs.is_empty() {
        return false;
    }
    if input.has_resolved_identity {
        return false;
    }
    let is_ca = input.derivation.outputs.values().all(|output| output.path.is_none() && output.ca_hash.is_none());
    !is_ca
}

struct SharedActionLookup<'a> {
    drv_path: &'a StorePath<String>,
    derivation: &'a Derivation,
    original_drv_path: &'a StorePath<String>,
    action_ref: &'a str,
    is_root: bool,
}

struct SharedActionCandidates {
    action_ref: String,
    candidates: Vec<DiscoveredActionResultCandidate>,
    probes_by_result_ref: BTreeMap<String, crunch_store::ActionResultOutputProbe>,
    source_by_result_ref: BTreeMap<String, (String, String)>,
    diagnostics: Vec<String>,
}

fn shared_action_disposition(plan: &crunch_action_result_core::StrongReusePlan) -> &'static str {
    if plan.conflict_class.is_some() {
        return ACTION_RESULT_DISPOSITION_CONFLICT;
    }
    if plan.selected_result_ref.is_some() {
        return ACTION_RESULT_DISPOSITION_REUSED;
    }
    ACTION_RESULT_DISPOSITION_MISS
}

fn action_result_transfer_evidence(
    probe: &crunch_store::ActionResultOutputProbe,
) -> Result<ActionResultTransferEvidence, Error> {
    let output_count = u32::try_from(probe.outputs.len())
        .map_err(|_| Error::Store("shared action-result output count overflow".to_string()))?;
    if output_count == 0 {
        return Err(Error::Store("shared action-result output set empty".to_string()));
    }
    debug_assert!(probe.outputs.values().all(|path_info| !path_info.signatures.is_empty()));
    debug_assert!(probe.transferred_nar_bytes > 0 || probe.reused_nar_bytes > 0);
    Ok(ActionResultTransferEvidence {
        output_count,
        transferred_nar_bytes: probe.transferred_nar_bytes,
        reused_nar_bytes: probe.reused_nar_bytes,
    })
}

/// Metadata saved during `prepare_build`, consumed by `finish_build`.
/// Intermediate state for a single CA output during multi-output
/// CA derivation finalization (between pass 1 and pass 2).
struct CaOutputIntermediate {
    name: String,
    marked_node: Node,
    ca_path: StorePath<String>,
    marker_nar_size: u64,
    marker_nar_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FinalCaPathInfoFacts {
    final_nar_size: u64,
    final_nar_sha256: [u8; 32],
    path_identity_ca: nix_compat::nixhash::CAHash,
}

struct ResolvedOutput {
    output_path: StorePath<String>,
    final_node: Node,
    final_nar_size: u64,
    final_nar_sha256: [u8; 32],
    ca: Option<nix_compat::nixhash::CAHash>,
}

struct CaFinalizeContext<'a> {
    prepared: &'a PreparedBuild,
    build_result: &'a snix_build::buildservice::BuildResult,
    artifact_provenance: &'a ArtifactProvenance,
    ca_plans: &'a [crate::ca_plan::CaOutputPlan],
    intermediates: &'a [CaOutputIntermediate],
}

struct OutputItemContext<'a> {
    output_name: &'a str,
    output: &'a nix_compat::derivation::Output,
    build_output: &'a snix_build::buildservice::BuildOutput,
    artifact_provenance: &'a ArtifactProvenance,
}

struct PersistSignedOutput<'a> {
    drv_path: &'a StorePath<String>,
    output_name: &'a str,
    output_path: &'a StorePath<String>,
    final_node: Node,
    references: Vec<StorePath<String>>,
    nar_size: u64,
    nar_sha256: [u8; 32],
    ca: Option<nix_compat::nixhash::CAHash>,
    provenance: Option<ArtifactProvenance>,
    is_root: bool,
}

// r[impl store_transports.archive_export_closure]
// r[impl store_transports.archive_import_idempotent]
fn final_ca_path_info_facts(
    marker_nar_size: u64,
    marker_nar_sha256: [u8; 32],
    final_nar_size: u64,
    final_nar_sha256: [u8; 32],
) -> FinalCaPathInfoFacts {
    assert!(marker_nar_size > 0, "marker-normalized CA NAR size must be positive");
    assert!(final_nar_size > 0, "final CA NAR size must be positive");
    assert_eq!(marker_nar_sha256.len(), final_nar_sha256.len());
    FinalCaPathInfoFacts {
        final_nar_size,
        final_nar_sha256,
        path_identity_ca: nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256(marker_nar_sha256)),
    }
}

pub(crate) struct PreparedBuild {
    pub(crate) drv_path: StorePath<String>,
    pub(crate) drv_name: String,
    pub(crate) derivation: Arc<Derivation>,
    pub(crate) action_ref: String,
    /// Realized plan-root outputs are build inputs, but not part of the
    /// evaluated derivation's input_sources or derivation identity.
    pub(crate) bound_input_paths: Vec<StorePath<String>>,
    pub(crate) refscan_needles: Vec<String>,
    pub(crate) sandbox_inputs: BTreeMap<StorePath<String>, Node>,
    pub(crate) resolved_drv_path: StorePath<String>,
    pub(crate) resolved_identity: Option<String>,
    pub(crate) is_ca: bool,
    /// Whether this derivation is a user-requested root.
    /// Root outputs get exported to disk; intermediate deps stay in castore.
    pub(crate) is_root: bool,
    /// Resolved derivation closure for pool dispatch (root plus known inputs).
    pub(crate) pool_closure: Vec<crate::distributed::PoolClosureEntry>,
}

/// Result of `prepare_build`: either already done (cached/fetcher) or
/// needs a sandbox build.
/// Collect the derivation closure the Worker already knows: the root plus every
/// transitive input derivation present in the registry. Missing entries are
/// skipped; a receiver that needs them fails closed rather than guessing.
fn closure_hdm_for(
    path: &str,
    derivations: &std::collections::BTreeMap<String, std::sync::Arc<Derivation>>,
    store_dir: &str,
    memo: &std::cell::RefCell<std::collections::BTreeMap<String, [u8; 32]>>,
) -> [u8; 32] {
    if let Some(value) = memo.borrow().get(path) {
        return *value;
    }
    let Some(derivation) = derivations.get(path) else {
        return [0u8; 32];
    };
    let value = derivation.hash_derivation_modulo_with_store_dir(
        |input| {
            let input_abs = input.to_absolute_path_with_prefix(store_dir);
            closure_hdm_for(&input_abs, derivations, store_dir, memo)
        },
        store_dir,
    );
    memo.borrow_mut().insert(path.to_string(), value);
    value
}

fn collect_pool_closure(
    root_path: &StorePath<String>,
    root: &Derivation,
    registry: &DerivationRegistry,
    store_dir: &str,
) -> Vec<crate::distributed::PoolClosureEntry> {
    use crate::distributed::MAX_POOL_GOAL_CLOSURE_ENTRIES;
    debug_assert!(!store_dir.is_empty());
    let mut collected: Vec<(String, std::sync::Arc<Derivation>)> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![root_path.clone()];
    let mut is_root_taken = false;
    while let Some(path) = pending.pop() {
        if collected.len() >= MAX_POOL_GOAL_CLOSURE_ENTRIES {
            break;
        }
        let absolute = path.to_absolute_path_with_prefix(store_dir);
        if !seen.insert(absolute.clone()) {
            continue;
        }
        // The dispatched goal's own prepared derivation is authoritative for the
        // root entry: a content-addressed root is unresolved there while the
        // registry may already hold a resolved form.
        let derivation = if path == *root_path && !is_root_taken {
            is_root_taken = true;
            std::sync::Arc::new(root.clone())
        } else {
            match registry.get_by_drv_path(&absolute) {
                // A CA-resolved input-addressed derivation was registered under
                // the resolved path; its original bytes no longer hash to it.
                Some(entry) => entry.resolved_derivation.clone().unwrap_or_else(|| entry.derivation.clone()),
                None => continue,
            }
        };
        for input in derivation.input_derivations.keys() {
            pending.push(input.clone());
        }
        collected.push((absolute, derivation));
    }
    debug_assert!(collected.len() <= MAX_POOL_GOAL_CLOSURE_ENTRIES);
    build_pool_closure_entries(&collected, registry, store_dir)
}

fn build_pool_closure_entries(
    collected: &[(String, std::sync::Arc<Derivation>)],
    registry: &DerivationRegistry,
    store_dir: &str,
) -> Vec<crate::distributed::PoolClosureEntry> {
    use crate::distributed::MAX_POOL_CLOSURE_OUTPUTS;
    use crate::distributed::MAX_POOL_GOAL_CLOSURE_BYTES;
    use crate::distributed::MAX_POOL_GOAL_CLOSURE_ENTRIES;
    // Compute derivation-modulo hashes from the closure itself with the client
    // store prefix, so the receiver recomputes the same identities.
    let mut hdm_by_path = std::collections::BTreeMap::new();
    let mut json_by_path = std::collections::BTreeMap::new();
    for (path, derivation) in collected {
        if json_by_path.len() >= MAX_POOL_GOAL_CLOSURE_ENTRIES {
            break;
        }
        let Ok(json) = serde_json::to_string(derivation.as_ref()) else {
            continue;
        };
        json_by_path.insert(path.clone(), json);
    }
    let derivations: std::collections::BTreeMap<String, std::sync::Arc<Derivation>> =
        collected.iter().cloned().collect();
    let hdm_memo = std::cell::RefCell::new(std::collections::BTreeMap::new());
    for path in derivations.keys() {
        closure_hdm_for(path, &derivations, store_dir, &hdm_memo);
    }
    hdm_by_path.extend(hdm_memo.into_inner());
    let mut entries = Vec::with_capacity(collected.len());
    let mut total_bytes = 0_usize;
    for (path, derivation) in collected {
        let (Some(json), Some(hdm)) = (json_by_path.get(path), hdm_by_path.get(path)) else {
            continue;
        };
        let Some(next_bytes) = total_bytes.checked_add(json.len()) else {
            break;
        };
        if next_bytes > MAX_POOL_GOAL_CLOSURE_BYTES {
            break;
        }
        total_bytes = next_bytes;
        let mut outputs = Vec::new();
        for (output_name, output) in &derivation.outputs {
            if output.path.is_some() {
                continue;
            }
            if outputs.len() >= MAX_POOL_CLOSURE_OUTPUTS {
                break;
            }
            let Some(resolved) = registry.get_output_path(path, output_name) else {
                continue;
            };
            outputs.push(crate::distributed::PoolClosureOutput {
                name: output_name.clone(),
                logical_path: resolved.to_absolute_path_with_prefix(store_dir),
            });
        }
        entries.push(crate::distributed::PoolClosureEntry {
            drv_path: path.clone(),
            hash_derivation_modulo: data_encoding::HEXLOWER.encode(hdm),
            derivation_json: json.clone(),
            outputs,
        });
    }
    debug_assert!(entries.len() <= MAX_POOL_GOAL_CLOSURE_ENTRIES);
    debug_assert!(total_bytes <= MAX_POOL_GOAL_CLOSURE_BYTES);
    entries
}

pub(crate) enum PrepareResult {
    Done(BuildOutcome),
    NeedsBuild {
        prepared: PreparedBuild,
        build_request: Box<snix_build::buildservice::BuildRequest>,
    },
}

/// Optional daemon-wide scheduling and GNU Make / Cargo jobserver context attached to
/// orchestrated builds.
#[derive(Debug, Clone, Default)]
pub struct BuildContext {
    pub global_scheduler: Option<Arc<crate::scheduling::GlobalBuildScheduler>>,
    pub jobserver_makeflags: Option<String>,
}

impl BuildContext {
    /// Acquires a [`crate::scheduling::ScheduledSlotLease`] from `global_scheduler` when
    /// configured, returning `Ok(None)` when no daemon-wide scheduler is attached.
    pub async fn acquire_build_slot(
        &self,
        client_id: impl Into<String>,
        requested_cores: u32,
    ) -> Result<Option<crate::scheduling::ScheduledSlotLease>, Error> {
        let Some(scheduler) = &self.global_scheduler else {
            return Ok(None);
        };
        let lease = scheduler
            .acquire(crate::scheduling::GlobalAdmissionRequest {
                client_id: client_id.into(),
                priority_class: crate::scheduling::OperatorPolicyClass::Ordinary,
                requested_cores,
                requested_memory_bytes: 0,
                work_kind: crate::scheduling::WorkKind::Build,
            })
            .await
            .map_err(|err| Error::Store(format!("global scheduler admission failed: {err}")))?;
        Ok(Some(lease))
    }

    /// Forwards `MAKEFLAGS` and `CARGO_MAKEFLAGS` into a child `BuildRequest` when
    /// `jobserver_makeflags` is configured.
    pub fn apply_jobserver_makeflags(&self, request: &mut snix_build::buildservice::BuildRequest) {
        let Some(makeflags) = self.jobserver_makeflags.as_deref().map(str::trim).filter(|value| !value.is_empty())
        else {
            return;
        };
        forward_makeflags_into_build_request(request, makeflags);
    }
}

fn upsert_build_request_env_var(request: &mut snix_build::buildservice::BuildRequest, key: &str, value: &str) {
    let encoded = bytes::Bytes::from(value.as_bytes().to_vec());
    if let Some(existing) = request.environment_vars.iter_mut().find(|var| var.key == key) {
        existing.value = encoded;
    } else {
        request.environment_vars.push(snix_build::buildservice::EnvVar {
            key: key.to_string(),
            value: encoded,
        });
    }
}

/// Forwards a GNU Make / Cargo jobserver `MAKEFLAGS` token into `request.environment_vars`,
/// preserving any non-jobserver flags already present in `MAKEFLAGS`.
pub(crate) fn forward_makeflags_into_build_request(
    request: &mut snix_build::buildservice::BuildRequest,
    makeflags: &str,
) {
    let trimmed = makeflags.trim();
    if trimmed.is_empty() {
        return;
    }
    let existing = request
        .environment_vars
        .iter()
        .find(|var| var.key == "MAKEFLAGS")
        .and_then(|var| std::str::from_utf8(&var.value).ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let merged = match existing {
        Some(prev) if prev.contains("--jobserver-auth=") => prev.to_string(),
        Some(prev) => format!("{prev} {trimmed}"),
        None => trimmed.to_string(),
    };
    upsert_build_request_env_var(request, "MAKEFLAGS", &merged);
    upsert_build_request_env_var(request, "CARGO_MAKEFLAGS", &merged);
    request.environment_vars.sort_by(|left, right| left.key.cmp(&right.key));
}

/// Orchestrates the build pipeline: evaluating dependencies, checking
/// cache, running builds, persisting results.
///
/// `BServ` is the only remaining generic: the sandbox dispatch point.
/// Build storage and action-result operations use concrete capability values.
pub struct Builder<BServ> {
    pub(crate) store: crunch_store::BuildStore,
    action_results: crunch_store::ActionResultPort,
    slice_admission: crunch_store::SliceAdmission,
    build_service: Arc<BServ>,
    /// Signing keypair — every PathInfo gets signed before persistence.
    keypair: KeyPair,
    /// Trusted public keys for signature verification on cache hits.
    trusted_keys: Vec<VerifyingKey>,
    /// When true, skip signature verification on cache hits.
    trust_unsigned: bool,
    verbose: bool,
    hermeticity_mode: HermeticityMode,
    /// `NIX_BUILD_CORES` written into every sandbox build request.
    build_cores: u32,
    hermeticity_audit_events: Vec<HermeticityAuditEvent>,
    build_environment_reports: Vec<crate::BuildEnvironmentReport>,
    network_policy_reports: Vec<BuildNetworkPolicyReport>,
    action_result_reports: Vec<ActionResultRuntimeReport>,
    finish_gate_reports: Vec<finish_gates::FinishGateReport>,
    source_closure_cache: HashMap<StorePath<String>, Vec<StorePath<String>>>,
    observed_source_paths: BTreeSet<StorePath<String>>,
    root_retention_source: Option<GcRootSource>,
    /// When true, a declared source input is never taken from the logical host
    /// store directory; only the admitted physical output authority is used.
    forbid_host_store_fallback: bool,
    /// Optional read-only `--base-store` physical overlay store directories
    /// searched after the active physical `--store` and before host `store_prefix`.
    base_store_dirs: Vec<PathBuf>,
    /// Derivations whose admitted outputs are already complete. Their goals
    /// are never expanded into build-only inputs.
    satisfied_derivations: BTreeSet<String>,
    /// Explicit pool executor. When present, ready goals are routed through the
    /// pool instead of the ordinary single build service.
    pool_dispatch: Option<Arc<crate::distributed::PoolDispatch>>,
    /// Optional daemon-wide global build scheduler and jobserver `MAKEFLAGS` context.
    build_context: BuildContext,
    /// Optional content-addressed realization store enabling early cutoff and downstream
    /// skip propagation.
    ca_realization_store: Option<Arc<std::sync::Mutex<crate::ca_early_cutoff::CaRealizationStore>>>,
    /// Optional `k`-of-`N` builder Ed25519 quorum policy enforced fail-closed on CA early-cutoff
    /// reuse.
    ca_quorum_policy: Option<crate::ca_early_cutoff::QuorumPolicy>,
    /// Early-cutoff decisions observed during this builder's lifecycle, keyed by `(drv_path_abs,
    /// output_name)`.
    ca_early_cutoff_decisions: BTreeMap<(String, String), crate::ca_early_cutoff::EarlyCutoffDecision>,
    /// Prior realized outputs cached by `(logical_node_blake3, tagged_dep_ca_fingerprint,
    /// output_name)` so stale entries from earlier unrelated builds can never bleed across.
    ca_prior_output_infos: BTreeMap<(String, String, String), PathInfo>,
    /// Per-derivation upstream change status observed during the active orchestration run.
    ca_session_node_status: BTreeMap<String, crate::ca_early_cutoff::UpstreamChangeStatus>,
    /// Per-derivation realized CA outputs and measured ABI digests observed during the active
    /// orchestration run.
    ca_session_outputs: BTreeMap<String, CaSessionOutputRecord>,
    /// Derivations skipped via CA early cutoff.
    ca_cutoff_skipped_drvs: BTreeSet<String>,
    pub(crate) rust_wait_units: Option<
        Arc<std::sync::Mutex<BTreeMap<crunch_rustc_wrapper::waits::Digest, crunch_rustc_wrapper::waits::UnitIdentity>>>,
    >,
}

impl<BServ> Builder<BServ>
where BServ: BuildService + 'static
{
    /// Create a builder from individual services for focused compatibility tests.
    #[cfg(test)]
    pub fn new<BS, DS, PIS>(
        blob_service: BS,
        directory_service: DS,
        build_service: BServ,
        pathinfo_service: PIS,
        output_dir: PathBuf,
        store_dir: &str,
        keypair: KeyPair,
        trusted_keys: Vec<VerifyingKey>,
        trust_unsigned: bool,
        verbose: bool,
    ) -> Self
    where
        BS: BlobService + 'static,
        DS: DirectoryService + 'static,
        PIS: PathInfoService + 'static,
    {
        let output_dir_str = output_dir.to_str().unwrap_or(store_dir).to_string();
        let store = crunch_store::StoreHandle::from_services_with_store_dir(
            crunch_store::StoreBackend::Snix,
            crunch_store::StoreHandleServices {
                blob_service: Arc::new(blob_service) as Arc<dyn BlobService>,
                directory_service: Arc::new(directory_service) as Arc<dyn DirectoryService>,
                pathinfo_service: Arc::new(pathinfo_service) as Arc<dyn PathInfoService>,
                remote_pathinfo: None,
                state_dir: std::env::temp_dir().join("crunch-test"),
                output_dir_str,
                publishers: Vec::new(),
            },
            store_dir.to_string(),
        )
        .unwrap();
        Self::from_store_parts(
            store.into_builder_store_parts(),
            build_service,
            keypair,
            trusted_keys,
            trust_unsigned,
            verbose,
        )
    }

    /// Create a builder from explicit services for focused compatibility tests.
    #[cfg(test)]
    pub fn with_state_dir(
        blob_service: Arc<dyn BlobService>,
        directory_service: Arc<dyn DirectoryService>,
        build_service: BServ,
        pathinfo_service: Arc<dyn PathInfoService>,
        output_dir: PathBuf,
        state_dir: Option<PathBuf>,
        remote_pathinfo: Option<Arc<dyn PathInfoService>>,
        store_dir: &str,
        keypair: KeyPair,
        trusted_keys: Vec<VerifyingKey>,
        trust_unsigned: bool,
        verbose: bool,
    ) -> Self {
        let output_dir_str = output_dir.to_str().unwrap_or(store_dir).to_string();
        let state_dir = state_dir.unwrap_or_else(|| PathBuf::from("/tmp/crunch-no-state"));
        let store = crunch_store::StoreHandle::from_services_with_store_dir(
            crunch_store::StoreBackend::Snix,
            crunch_store::StoreHandleServices {
                blob_service,
                directory_service,
                pathinfo_service,
                remote_pathinfo,
                state_dir,
                output_dir_str,
                publishers: Vec::new(),
            },
            store_dir.to_string(),
        )
        .unwrap();
        Self::from_store_parts(
            store.into_builder_store_parts(),
            build_service,
            keypair,
            trusted_keys,
            trust_unsigned,
            verbose,
        )
    }

    pub fn from_store_parts(
        store_parts: crunch_store::BuilderStoreParts,
        build_service: BServ,
        keypair: KeyPair,
        trusted_keys: Vec<VerifyingKey>,
        trust_unsigned: bool,
        verbose: bool,
    ) -> Self {
        Self {
            store: store_parts.build_store,
            action_results: store_parts.action_results,
            slice_admission: store_parts.slice_admission,
            build_service: Arc::new(build_service),
            keypair,
            trusted_keys,
            trust_unsigned,
            verbose,
            hermeticity_mode: HermeticityMode::Practical,
            build_cores: 1,
            hermeticity_audit_events: Vec::new(),
            build_environment_reports: Vec::new(),
            network_policy_reports: Vec::new(),
            action_result_reports: Vec::new(),
            finish_gate_reports: Vec::new(),
            source_closure_cache: HashMap::new(),
            observed_source_paths: BTreeSet::new(),
            root_retention_source: None,
            forbid_host_store_fallback: false,
            base_store_dirs: Vec::new(),
            satisfied_derivations: BTreeSet::new(),
            pool_dispatch: None,
            build_context: BuildContext::default(),
            ca_realization_store: None,
            ca_quorum_policy: None,
            ca_early_cutoff_decisions: BTreeMap::new(),
            ca_prior_output_infos: BTreeMap::new(),
            ca_session_node_status: BTreeMap::new(),
            ca_session_outputs: BTreeMap::new(),
            ca_cutoff_skipped_drvs: BTreeSet::new(),
            rust_wait_units: None,
        }
    }

    /// Build a derivation and all its dependencies. Returns the outcome.
    ///
    /// Delegates to `build_all` with a single root and max_jobs=1.
    /// Get a cloned Arc to the build service (for spawning tasks).
    pub(crate) fn build_service(&self) -> Arc<BServ> {
        self.build_service.clone()
    }

    /// Attach an explicit pool executor. Construction and admission of the pool
    /// happen in the shell; this only routes ready goals through it.
    pub fn with_pool_dispatch(mut self, pool_dispatch: Arc<crate::distributed::PoolDispatch>) -> Self {
        self.pool_dispatch = Some(pool_dispatch);
        self
    }

    pub fn pool_dispatch(&self) -> Option<&Arc<crate::distributed::PoolDispatch>> {
        self.pool_dispatch.as_ref()
    }

    /// Attach an additive [`BuildContext`] carrying a daemon-wide
    /// [`crate::scheduling::GlobalBuildScheduler`] and/or GNU Make / Cargo jobserver
    /// `MAKEFLAGS`.
    pub fn with_build_context(mut self, build_context: BuildContext) -> Self {
        self.build_context = build_context;
        self
    }

    pub fn set_build_context(&mut self, build_context: BuildContext) {
        self.build_context = build_context;
    }

    pub fn build_context(&self) -> &BuildContext {
        &self.build_context
    }

    /// Attach a daemon-wide [`crate::scheduling::GlobalBuildScheduler`] so every orchestrated
    /// sandbox build acquires a [`crate::scheduling::ScheduledSlotLease`].
    pub fn with_global_scheduler(mut self, scheduler: Arc<crate::scheduling::GlobalBuildScheduler>) -> Self {
        self.build_context.global_scheduler = Some(scheduler);
        self
    }

    pub fn set_global_scheduler(&mut self, scheduler: Option<Arc<crate::scheduling::GlobalBuildScheduler>>) {
        self.build_context.global_scheduler = scheduler;
    }

    pub fn global_scheduler(&self) -> Option<&Arc<crate::scheduling::GlobalBuildScheduler>> {
        self.build_context.global_scheduler.as_ref()
    }

    /// Attach a GNU Make / Cargo jobserver `MAKEFLAGS` value (e.g. from
    /// [`crate::jobserver::JobserverPool::makeflags_value`]) to forward into child build requests.
    pub fn with_jobserver_makeflags(mut self, makeflags: impl Into<String>) -> Self {
        self.build_context.jobserver_makeflags = Some(makeflags.into());
        self
    }

    pub fn set_jobserver_makeflags(&mut self, makeflags: Option<String>) {
        self.build_context.jobserver_makeflags = makeflags;
    }

    pub fn jobserver_makeflags(&self) -> Option<&str> {
        self.build_context.jobserver_makeflags.as_deref()
    }

    /// Attach a [`crate::ca_early_cutoff::CaRealizationStore`] to automatically record
    /// content-addressed realizations and skip downstream derivations on early-cutoff hits.
    pub fn with_ca_realization_store(
        mut self,
        store: Arc<std::sync::Mutex<crate::ca_early_cutoff::CaRealizationStore>>,
    ) -> Self {
        self.ca_realization_store = Some(store);
        self
    }

    pub fn set_ca_realization_store(
        &mut self,
        store: Option<Arc<std::sync::Mutex<crate::ca_early_cutoff::CaRealizationStore>>>,
    ) {
        self.ca_realization_store = store;
    }

    pub fn ca_realization_store(&self) -> Option<&Arc<std::sync::Mutex<crate::ca_early_cutoff::CaRealizationStore>>> {
        self.ca_realization_store.as_ref()
    }

    /// Attach a fail-closed `k`-of-`N` builder attestation [`crate::ca_early_cutoff::QuorumPolicy`]
    /// enforced before any CA early-cutoff reuse is admitted.
    pub fn with_ca_quorum_policy(mut self, policy: crate::ca_early_cutoff::QuorumPolicy) -> Self {
        self.ca_quorum_policy = Some(policy);
        self
    }

    pub fn set_ca_quorum_policy(&mut self, policy: Option<crate::ca_early_cutoff::QuorumPolicy>) {
        self.ca_quorum_policy = policy;
    }

    pub fn ca_quorum_policy(&self) -> Option<&crate::ca_early_cutoff::QuorumPolicy> {
        self.ca_quorum_policy.as_ref()
    }

    /// Drain all CA early-cutoff decisions recorded during orchestration.
    pub fn take_ca_early_cutoff_decisions(
        &mut self,
    ) -> BTreeMap<(String, String), crate::ca_early_cutoff::EarlyCutoffDecision> {
        std::mem::take(&mut self.ca_early_cutoff_decisions)
    }

    /// Return the set of derivation paths skipped via CA early cutoff.
    #[must_use]
    pub fn ca_cutoff_skipped_drvs(&self) -> &BTreeSet<String> {
        &self.ca_cutoff_skipped_drvs
    }

    /// Evaluate content-addressed early cutoff for a single node output against the
    /// attached [`crate::ca_early_cutoff::CaRealizationStore`] and optional
    /// [`crate::ca_early_cutoff::QuorumPolicy`].
    pub fn evaluate_node_early_cutoff(
        &mut self,
        key: &crate::ca_early_cutoff::CaRealizationKey,
        current_output_ca_blake3: &str,
        current_abi_digest: Option<&str>,
    ) -> crate::ca_early_cutoff::EarlyCutoffDecision {
        let Some(store_arc) = &self.ca_realization_store else {
            return crate::ca_early_cutoff::EarlyCutoffDecision::RebuildRequired {
                reason: "no CA realization store attached".to_string(),
            };
        };
        let decision = {
            let store = store_arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            crate::ca_early_cutoff::evaluate_early_cutoff(
                store.get(key),
                current_output_ca_blake3,
                current_abi_digest,
                self.ca_quorum_policy.as_ref(),
            )
        };
        self.ca_early_cutoff_decisions
            .insert((key.input_drv_blake3.clone(), key.output_name.clone()), decision.clone());
        decision
    }

    /// Run pure DAG early-cutoff propagation against the attached realization store and
    /// optional quorum policy, recording all skipped node IDs in `ca_cutoff_skipped_drvs`.
    pub fn plan_ca_dag_early_cutoff(
        &mut self,
        nodes: &[crate::ca_early_cutoff::DagBuildNode],
        changed_outputs: &BTreeMap<String, crate::ca_early_cutoff::UpstreamChangeStatus>,
    ) -> crate::ca_early_cutoff::DagEarlyCutoffPlan {
        let plan = match &self.ca_realization_store {
            Some(store_arc) => {
                let store = store_arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                crate::ca_early_cutoff::plan_dag_early_cutoff_with_policy(
                    nodes,
                    changed_outputs,
                    &store,
                    self.ca_quorum_policy.as_ref(),
                )
            }
            None => {
                let empty = crate::ca_early_cutoff::CaRealizationStore::new();
                crate::ca_early_cutoff::plan_dag_early_cutoff_with_policy(
                    nodes,
                    changed_outputs,
                    &empty,
                    self.ca_quorum_policy.as_ref(),
                )
            }
        };
        for skipped in &plan.skipped_nodes {
            self.ca_cutoff_skipped_drvs.insert(skipped.clone());
        }
        plan
    }

    async fn measure_ca_output_abi_digest(
        &self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        path_info: &PathInfo,
    ) -> Option<String> {
        if ca_node_artifact_kind(derivation) != crate::ca_early_cutoff::NodeArtifactKind::LibraryInterface {
            return None;
        }

        // 1. If the output is physically materialized on disk, measure interface artifacts directly.
        let disk_path = PathBuf::from(path_info.store_path.to_absolute_path_with_prefix(self.store.output_dir_str()));
        if disk_path.exists()
            && let Ok(Some(digest)) = crate::ca_early_cutoff::compute_output_abi_digest(&disk_path)
        {
            return Some(digest);
        }

        // 2. Otherwise inspect the produced castore Node directly (works for intermediate outputs that stay
        //    in castore without physical export).
        match &path_info.node {
            Node::File { .. } => {
                let name = path_info.store_path.name();
                if !crate::ca_early_cutoff::is_abi_interface_artifact_path(name) {
                    return None;
                }
                let bytes = self
                    .store
                    .read_file_node(&path_info.node, crate::ca_early_cutoff::MAX_ABI_ARTIFACT_TOTAL_BYTES)
                    .await
                    .ok()?;
                crate::ca_early_cutoff::compute_abi_digest_from_artifacts([(name.as_str(), bytes.as_slice())])
            }
            Node::Directory { .. } => {
                let mut collected: BTreeMap<String, Vec<u8>> = BTreeMap::new();
                let mut total_bytes: u64 = 0;

                if let Some(raw_subpaths) = derivation.environment.get(crate::ca_early_cutoff::CA_ABI_SUBPATHS_ENV_KEY)
                    && let Ok(subpaths_str) = std::str::from_utf8(raw_subpaths.as_ref())
                {
                    let subpaths: Vec<&str> = subpaths_str
                        .split(|ch| ch == ':' || ch == ',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect();
                    if subpaths.is_empty() {
                        return None;
                    }
                    for subpath in subpaths {
                        if !crate::ca_early_cutoff::is_abi_interface_artifact_path(subpath) {
                            return None;
                        }
                        let slice = self.store.observe_source_slice(&path_info.node, subpath).await.ok()?;
                        if !matches!(slice.node(), Node::File { .. }) {
                            return None;
                        }
                        let bytes = self
                            .store
                            .read_file_node(slice.node(), crate::ca_early_cutoff::MAX_ABI_ARTIFACT_TOTAL_BYTES)
                            .await
                            .ok()?;
                        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                        if total_bytes > crate::ca_early_cutoff::MAX_ABI_ARTIFACT_TOTAL_BYTES {
                            return None;
                        }
                        collected.insert(subpath.to_string(), bytes);
                    }
                    return crate::ca_early_cutoff::compute_abi_digest_from_artifacts(
                        collected.iter().map(|(rel, bytes)| (rel.as_str(), bytes.as_slice())),
                    );
                }

                let drv_base = drv_path.name().strip_suffix(DERIVATION_SUFFIX).unwrap_or_else(|| drv_path.name());
                let candidates = [
                    "lib.rmeta".to_string(),
                    "lib/lib.rmeta".to_string(),
                    "abi.rmeta".to_string(),
                    "interface.rmeta".to_string(),
                    "interface.h".to_string(),
                    "abi.h".to_string(),
                    format!("{drv_base}.rmeta"),
                    format!("lib/{drv_base}.rmeta"),
                    format!("lib/lib{drv_base}.rmeta"),
                    format!("include/{drv_base}.h"),
                ];
                for candidate in candidates {
                    if !crate::ca_early_cutoff::is_abi_interface_artifact_path(&candidate) {
                        continue;
                    }
                    if let Ok(slice) = self.store.observe_source_slice(&path_info.node, &candidate).await
                        && matches!(slice.node(), Node::File { .. })
                        && let Ok(bytes) = self
                            .store
                            .read_file_node(slice.node(), crate::ca_early_cutoff::MAX_ABI_ARTIFACT_TOTAL_BYTES)
                            .await
                    {
                        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                        if total_bytes > crate::ca_early_cutoff::MAX_ABI_ARTIFACT_TOTAL_BYTES {
                            return None;
                        }
                        collected.insert(candidate, bytes);
                    }
                }
                crate::ca_early_cutoff::compute_abi_digest_from_artifacts(
                    collected.iter().map(|(rel, bytes)| (rel.as_str(), bytes.as_slice())),
                )
            }
            Node::Symlink { .. } => None,
        }
    }

    fn collect_ca_dep_fingerprints(
        &self,
        original_derivation: &Derivation,
    ) -> Option<(BTreeMap<String, String>, BTreeMap<String, String>, bool)> {
        let slots = canonical_input_drv_slots(original_derivation);
        let mut exact_dep_outputs = BTreeMap::new();
        let mut abi_dep_outputs = BTreeMap::new();
        let mut all_deps_exact_chain_intact = true;

        for (slot_idx, (dep_drv_path, requested_outputs)) in slots.iter().enumerate() {
            let dep_abs = dep_drv_path.to_absolute_path_with_prefix(self.store.store_dir());
            if matches!(
                self.ca_session_node_status.get(&dep_abs),
                Some(crate::ca_early_cutoff::UpstreamChangeStatus::QuorumRejected { .. })
            ) {
                return None;
            }
            let dep_record = self.ca_session_outputs.get(&dep_abs)?;
            all_deps_exact_chain_intact &= dep_record.exact_output_chain_intact;
            for dep_out_name in requested_outputs {
                let dep_out_ca = dep_record.output_ca_by_name.get(dep_out_name)?;
                let slot_key = format!("{slot_idx}:{}:{dep_out_name}", dep_drv_path.name());
                exact_dep_outputs.insert(slot_key.clone(), dep_out_ca.clone());
                let dep_abi = dep_record.abi_digest_by_name.get(dep_out_name).map(String::as_str);
                abi_dep_outputs.insert(slot_key, crate::ca_early_cutoff::dep_abi_interface_token(dep_out_ca, dep_abi));
            }
        }
        Some((exact_dep_outputs, abi_dep_outputs, all_deps_exact_chain_intact))
    }

    async fn record_ca_cache_hit_status(
        &mut self,
        drv_abs: &str,
        drv_path: &StorePath<String>,
        original_derivation: &Derivation,
        infos: &BTreeMap<String, PathInfo>,
        known_paths: &DerivationRegistry,
    ) {
        let Some(store_arc) = self.ca_realization_store.clone() else {
            return;
        };
        let logical_node_blake3 =
            ca_logical_node_blake3(drv_path, original_derivation, known_paths, self.store.store_dir());
        let artifact_kind = ca_node_artifact_kind(original_derivation);

        let mut output_ca_by_name = BTreeMap::new();
        let mut abi_digest_by_name = BTreeMap::new();
        let mut primary_ca: Option<String> = None;
        for (output_name, path_info) in infos {
            let output_ca = ca_output_blake3_from_path_info(path_info);
            if primary_ca.is_none() {
                primary_ca = Some(output_ca.clone());
            }
            output_ca_by_name.insert(output_name.clone(), output_ca);
            if let Some(abi) = self.measure_ca_output_abi_digest(drv_path, original_derivation, path_info).await {
                abi_digest_by_name.insert(output_name.clone(), abi);
            }
        }

        let dep_fps = self.collect_ca_dep_fingerprints(original_derivation).map(|(exact, abi, _)| {
            (
                crate::ca_early_cutoff::compute_downstream_dep_ca_fingerprint(&exact),
                crate::ca_early_cutoff::compute_downstream_dep_ca_fingerprint(&abi),
            )
        });

        let mut all_outputs_cutoff = !infos.is_empty();
        let mut first_cutoff_decision: Option<crate::ca_early_cutoff::EarlyCutoffDecision> = None;
        let mut quorum_rejection: Option<(usize, usize)> = None;

        {
            let store = store_arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (output_name, path_info) in infos {
                let output_ca = output_ca_by_name.get(output_name).expect("output_ca recorded above");
                let measured_abi = abi_digest_by_name.get(output_name).map(String::as_str);
                let key = crate::ca_early_cutoff::CaRealizationKey {
                    input_drv_blake3: logical_node_blake3.clone(),
                    output_name: output_name.clone(),
                };
                // Fail-closed: a store cache hit on a different branch/output MUST NOT blindly
                // be labeled CutoffHit; only label CutoffHit when a prior realization exists
                // for the SAME logical key and its realized output (or measured LibraryInterface
                // ABI) matches the prior realization (and passes quorum if configured).
                let decision = crate::ca_early_cutoff::evaluate_early_cutoff_for_node(
                    store.get(&key),
                    output_ca,
                    measured_abi,
                    artifact_kind,
                    self.ca_quorum_policy.as_ref(),
                );
                match &decision {
                    crate::ca_early_cutoff::EarlyCutoffDecision::CutoffHit { .. } => {
                        if first_cutoff_decision.is_none() {
                            first_cutoff_decision = Some(decision.clone());
                        }
                    }
                    crate::ca_early_cutoff::EarlyCutoffDecision::RebuildRequired { .. } => {
                        all_outputs_cutoff = false;
                    }
                    crate::ca_early_cutoff::EarlyCutoffDecision::QuorumRejected {
                        verified_signers,
                        required_signers,
                    } => {
                        all_outputs_cutoff = false;
                        quorum_rejection = Some((*verified_signers, *required_signers));
                    }
                }
                self.ca_early_cutoff_decisions.insert((drv_abs.to_string(), output_name.clone()), decision);

                if let Some((exact_fp, abi_fp)) = &dep_fps {
                    self.ca_prior_output_infos.insert(
                        (logical_node_blake3.clone(), format!("exact:{exact_fp}"), output_name.clone()),
                        path_info.clone(),
                    );
                    if artifact_kind == crate::ca_early_cutoff::NodeArtifactKind::LibraryInterface {
                        self.ca_prior_output_infos.insert(
                            (logical_node_blake3.clone(), format!("abi:{abi_fp}"), output_name.clone()),
                            path_info.clone(),
                        );
                    }
                }
            }
        }

        self.ca_session_outputs.insert(drv_abs.to_string(), CaSessionOutputRecord {
            output_ca_by_name,
            abi_digest_by_name,
            exact_output_chain_intact: true,
        });

        let status = if let Some((verified_signers, required_signers)) = quorum_rejection {
            crate::ca_early_cutoff::UpstreamChangeStatus::QuorumRejected {
                verified_signers,
                required_signers,
            }
        } else if all_outputs_cutoff && let Some(decision) = first_cutoff_decision {
            crate::ca_early_cutoff::UpstreamChangeStatus::CutoffHit(decision)
        } else {
            crate::ca_early_cutoff::UpstreamChangeStatus::Changed {
                new_output_ca_blake3: primary_ca.unwrap_or_default(),
            }
        };
        self.ca_session_node_status.insert(drv_abs.to_string(), status);
    }

    async fn try_ca_early_cutoff_skip(
        &mut self,
        drv_path: &StorePath<String>,
        original_derivation: &Derivation,
        resolved_derivation: &Derivation,
        drv_abs: &str,
        is_root: bool,
        known_paths: &mut DerivationRegistry,
    ) -> Result<Option<BuildOutcome>, Error> {
        let Some(store_arc) = self.ca_realization_store.clone() else {
            return Ok(None);
        };

        let explicitly_marked = self.ca_cutoff_skipped_drvs.contains(drv_abs);
        if original_derivation.input_derivations.is_empty() && !explicitly_marked {
            return Ok(None);
        }

        // Fail-closed: collect actual realized dependency CA outputs from ALL input_derivations
        // in this session. Missing or QuorumRejected upstream dependencies forbid skipping.
        let Some((exact_dep_outputs, abi_dep_outputs, all_deps_exact_chain_intact)) =
            self.collect_ca_dep_fingerprints(original_derivation)
        else {
            return Ok(None);
        };
        let current_exact_dep_fp = crate::ca_early_cutoff::compute_downstream_dep_ca_fingerprint(&exact_dep_outputs);
        let current_abi_dep_fp = crate::ca_early_cutoff::compute_downstream_dep_ca_fingerprint(&abi_dep_outputs);

        let logical_node_blake3 =
            ca_logical_node_blake3(drv_path, original_derivation, known_paths, self.store.store_dir());
        let artifact_kind = ca_node_artifact_kind(original_derivation);
        let mut verified_outputs: Vec<(String, String, Option<String>, PathInfo)> =
            Vec::with_capacity(original_derivation.outputs.len());
        let matched_via: crate::ca_early_cutoff::CutoffMatchKind;

        {
            let store = store_arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let stored_exact_fp = store.downstream_dep_ca_fingerprint(&logical_node_blake3);
            let stored_abi_fp = store.downstream_dep_abi_fingerprint(&logical_node_blake3);

            let (chosen_match, prior_info_fp_key) =
                if all_deps_exact_chain_intact && stored_exact_fp == Some(current_exact_dep_fp.as_str()) {
                    (crate::ca_early_cutoff::CutoffMatchKind::ExactOutput, format!("exact:{current_exact_dep_fp}"))
                } else if artifact_kind == crate::ca_early_cutoff::NodeArtifactKind::LibraryInterface
                    && stored_abi_fp == Some(current_abi_dep_fp.as_str())
                {
                    (crate::ca_early_cutoff::CutoffMatchKind::AbiSurface, format!("abi:{current_abi_dep_fp}"))
                } else {
                    return Ok(None);
                };

            if !artifact_kind.permits_cutoff_match(chosen_match) {
                return Ok(None);
            }
            matched_via = chosen_match;

            for output_name in original_derivation.outputs.keys() {
                let key = crate::ca_early_cutoff::CaRealizationKey {
                    input_drv_blake3: logical_node_blake3.clone(),
                    output_name: output_name.clone(),
                };
                let Some(prior) = store.get(&key) else {
                    return Ok(None);
                };
                if let Some(policy) = &self.ca_quorum_policy {
                    match crate::ca_early_cutoff::verify_quorum_attestations(prior, policy) {
                        Ok(_) => {}
                        Err(crate::ca_early_cutoff::QuorumError::InsufficientQuorum {
                            verified_signers,
                            required_signers,
                        }) => {
                            self.ca_early_cutoff_decisions.insert(
                                (drv_abs.to_string(), output_name.clone()),
                                crate::ca_early_cutoff::EarlyCutoffDecision::QuorumRejected {
                                    verified_signers,
                                    required_signers,
                                },
                            );
                            self.ca_session_node_status.insert(
                                drv_abs.to_string(),
                                crate::ca_early_cutoff::UpstreamChangeStatus::QuorumRejected {
                                    verified_signers,
                                    required_signers,
                                },
                            );
                            return Ok(None);
                        }
                        Err(_) => {
                            self.ca_early_cutoff_decisions.insert(
                                (drv_abs.to_string(), output_name.clone()),
                                crate::ca_early_cutoff::EarlyCutoffDecision::QuorumRejected {
                                    verified_signers: 0,
                                    required_signers: policy.min_distinct_signers,
                                },
                            );
                            self.ca_session_node_status.insert(
                                drv_abs.to_string(),
                                crate::ca_early_cutoff::UpstreamChangeStatus::QuorumRejected {
                                    verified_signers: 0,
                                    required_signers: policy.min_distinct_signers,
                                },
                            );
                            return Ok(None);
                        }
                    }
                }
                let Some(prior_pi) = self.ca_prior_output_infos.get(&(
                    logical_node_blake3.clone(),
                    prior_info_fp_key.clone(),
                    output_name.clone(),
                )) else {
                    return Ok(None);
                };
                if ca_output_blake3_from_path_info(prior_pi) != prior.output_ca_blake3 {
                    return Ok(None);
                }
                verified_outputs.push((
                    output_name.clone(),
                    prior.output_ca_blake3.clone(),
                    prior.abi_digest.clone(),
                    prior_pi.clone(),
                ));
            }
        }

        if verified_outputs.is_empty() {
            return Ok(None);
        }

        let mut reused_infos = BTreeMap::new();
        let mut output_ca_by_name = BTreeMap::new();
        let mut abi_digest_by_name = BTreeMap::new();
        let mut primary_ca: Option<String> = None;
        for (output_name, output_ca_blake3, prior_abi, prior_pi) in verified_outputs {
            if primary_ca.is_none() {
                primary_ca = Some(output_ca_blake3.clone());
            }
            let declared_path = resolved_derivation.outputs.get(&output_name).and_then(|out| out.path.as_ref());
            let final_pi = if let Some(target_path) = declared_path
                && target_path != &prior_pi.store_path
            {
                self.persist_and_export_output(PersistSignedOutput {
                    drv_path,
                    output_name: &output_name,
                    output_path: target_path,
                    final_node: prior_pi.node.clone(),
                    references: prior_pi.references.clone(),
                    nar_size: prior_pi.nar_size,
                    nar_sha256: prior_pi.nar_sha256,
                    ca: prior_pi.ca.clone(),
                    provenance: None,
                    is_root,
                })
                .await?
            } else {
                prior_pi
            };
            self.ca_early_cutoff_decisions.insert(
                (drv_abs.to_string(), output_name.clone()),
                crate::ca_early_cutoff::EarlyCutoffDecision::CutoffHit {
                    reused_output_ca_blake3: output_ca_blake3.clone(),
                    matched_via,
                },
            );
            output_ca_by_name.insert(output_name.clone(), output_ca_blake3);
            if let Some(abi) = prior_abi {
                abi_digest_by_name.insert(output_name.clone(), abi);
            }
            reused_infos.insert(output_name, final_pi);
        }

        self.record_cached_output_paths(drv_path, resolved_derivation, &reused_infos, known_paths)?;
        self.ca_cutoff_skipped_drvs.insert(drv_abs.to_string());
        self.ca_session_outputs.insert(drv_abs.to_string(), CaSessionOutputRecord {
            output_ca_by_name,
            abi_digest_by_name,
            exact_output_chain_intact: matched_via == crate::ca_early_cutoff::CutoffMatchKind::ExactOutput,
        });
        if let Some(ca_digest) = primary_ca {
            self.ca_session_node_status.insert(
                drv_abs.to_string(),
                crate::ca_early_cutoff::UpstreamChangeStatus::CutoffHit(
                    crate::ca_early_cutoff::EarlyCutoffDecision::CutoffHit {
                        reused_output_ca_blake3: ca_digest,
                        matched_via,
                    },
                ),
            );
        }

        Ok(Some(BuildOutcome {
            drv_path: drv_path.clone(),
            outputs: reused_infos,
            substitutions: BTreeMap::new(),
            cached: true,
            log: None,
            sandbox_timing: None,
        }))
    }

    async fn record_ca_build_realizations(
        &mut self,
        prepared: &PreparedBuild,
        output_infos: &BTreeMap<String, PathInfo>,
        known_paths: &DerivationRegistry,
    ) {
        let Some(store_arc) = self.ca_realization_store.clone() else {
            return;
        };
        let drv_abs = prepared.drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        let original_derivation = known_paths
            .get_by_drv_path(&drv_abs)
            .map(|entry| entry.derivation.as_ref())
            .unwrap_or(prepared.derivation.as_ref());
        let logical_node_blake3 =
            ca_logical_node_blake3(&prepared.drv_path, original_derivation, known_paths, self.store.store_dir());
        let artifact_kind = ca_node_artifact_kind(original_derivation);

        let mut output_ca_by_name = BTreeMap::new();
        let mut abi_digest_by_name = BTreeMap::new();
        let mut primary_output_ca: Option<String> = None;
        for (output_name, path_info) in output_infos {
            let output_ca_blake3 = ca_output_blake3_from_path_info(path_info);
            if primary_output_ca.is_none() {
                primary_output_ca = Some(output_ca_blake3.clone());
            }
            output_ca_by_name.insert(output_name.clone(), output_ca_blake3);
            if let Some(abi) =
                self.measure_ca_output_abi_digest(&prepared.drv_path, original_derivation, path_info).await
            {
                abi_digest_by_name.insert(output_name.clone(), abi);
            }
        }

        let dep_maps = self.collect_ca_dep_fingerprints(original_derivation);

        let mut all_outputs_cutoff = !output_infos.is_empty();
        let mut first_cutoff_decision: Option<crate::ca_early_cutoff::EarlyCutoffDecision> = None;
        let mut quorum_rejection: Option<(usize, usize)> = None;

        {
            let mut store = store_arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let recorded_fps = dep_maps.as_ref().map(|(exact_dep_outputs, abi_dep_outputs, _)| {
                let exact_fp =
                    store.record_downstream_dep_ca_fingerprint(logical_node_blake3.clone(), exact_dep_outputs);
                let abi_fp = if artifact_kind == crate::ca_early_cutoff::NodeArtifactKind::LibraryInterface {
                    Some(store.record_downstream_dep_abi_fingerprint(logical_node_blake3.clone(), abi_dep_outputs))
                } else {
                    None
                };
                (exact_fp, abi_fp)
            });

            for (output_name, path_info) in output_infos {
                let output_ca_blake3 = output_ca_by_name.get(output_name).expect("output_ca recorded above").clone();
                let measured_abi = abi_digest_by_name.get(output_name).cloned();
                let key = crate::ca_early_cutoff::CaRealizationKey {
                    input_drv_blake3: logical_node_blake3.clone(),
                    output_name: output_name.clone(),
                };
                let decision = crate::ca_early_cutoff::evaluate_early_cutoff_for_node(
                    store.get(&key),
                    &output_ca_blake3,
                    measured_abi.as_deref(),
                    artifact_kind,
                    self.ca_quorum_policy.as_ref(),
                );
                match &decision {
                    crate::ca_early_cutoff::EarlyCutoffDecision::CutoffHit { .. } => {
                        if first_cutoff_decision.is_none() {
                            first_cutoff_decision = Some(decision.clone());
                        }
                    }
                    crate::ca_early_cutoff::EarlyCutoffDecision::RebuildRequired { .. } => {
                        all_outputs_cutoff = false;
                    }
                    crate::ca_early_cutoff::EarlyCutoffDecision::QuorumRejected {
                        verified_signers,
                        required_signers,
                    } => {
                        all_outputs_cutoff = false;
                        quorum_rejection = Some((*verified_signers, *required_signers));
                    }
                }
                self.ca_early_cutoff_decisions.insert((drv_abs.clone(), output_name.clone()), decision);

                let attestation =
                    sign_ca_attestation_with_keypair(&self.keypair, &key, &output_ca_blake3, measured_abi.as_deref());
                store.upsert_with_attestation(key, output_ca_blake3, measured_abi, attestation);

                if let Some((exact_fp, abi_fp)) = &recorded_fps {
                    self.ca_prior_output_infos.insert(
                        (logical_node_blake3.clone(), format!("exact:{exact_fp}"), output_name.clone()),
                        path_info.clone(),
                    );
                    if let Some(abi_fp) = abi_fp {
                        self.ca_prior_output_infos.insert(
                            (logical_node_blake3.clone(), format!("abi:{abi_fp}"), output_name.clone()),
                            path_info.clone(),
                        );
                    }
                }
            }
        }

        self.ca_session_outputs.insert(drv_abs.clone(), CaSessionOutputRecord {
            output_ca_by_name,
            abi_digest_by_name,
            exact_output_chain_intact: true,
        });
        let status = if let Some((verified_signers, required_signers)) = quorum_rejection {
            crate::ca_early_cutoff::UpstreamChangeStatus::QuorumRejected {
                verified_signers,
                required_signers,
            }
        } else if all_outputs_cutoff && let Some(decision) = first_cutoff_decision {
            crate::ca_early_cutoff::UpstreamChangeStatus::CutoffHit(decision)
        } else {
            crate::ca_early_cutoff::UpstreamChangeStatus::Changed {
                new_output_ca_blake3: primary_output_ca.unwrap_or_default(),
            }
        };
        self.ca_session_node_status.insert(drv_abs, status);
    }

    pub(crate) fn build_cores(&self) -> u32 {
        self.build_cores
    }

    pub(crate) fn hermeticity_mode(&self) -> HermeticityMode {
        self.hermeticity_mode
    }

    pub(crate) async fn observe_source_slice(
        &self,
        root: &Node,
        subpath: &str,
    ) -> Result<crunch_store::ObservedSourceSlice, Error> {
        self.store
            .observe_source_slice(root, subpath)
            .await
            .map_err(|error| Error::Store(format!("observing source slice {subpath}: {error}")))
    }

    pub(crate) async fn admit_source_slice_batch(
        &mut self,
        slices: &[BuilderSourceSlice<'_>],
    ) -> Result<Vec<crunch_store::VerifiedSourceBatchResult>, Error> {
        let entries = slices
            .iter()
            .map(|slice| crunch_store::VerifiedSourceBatchEntry {
                observed: slice.observed,
                source_name: slice.store_name,
                signing_key: &self.keypair.signing_key,
            })
            .collect::<Vec<_>>();
        self.slice_admission
            .admit_verified_source_batch(&entries)
            .await
            .map_err(|error| Error::Store(format!("publishing verified source slices: {error}")))
    }

    /// The logical store directory prefix.
    pub fn store_dir(&self) -> &str {
        self.store.store_dir()
    }

    pub fn set_hermeticity_mode(&mut self, hermeticity_mode: HermeticityMode) {
        self.hermeticity_mode = hermeticity_mode;
    }

    pub fn set_build_cores(&mut self, build_cores: u32) {
        assert!(build_cores > 0, "build cores must be at least one");
        self.build_cores = build_cores;
    }

    pub fn set_forbid_host_store_fallback(&mut self, forbid_host_store_fallback: bool) {
        self.forbid_host_store_fallback = forbid_host_store_fallback;
    }

    pub fn set_base_store_dirs(&mut self, base_store_dirs: Vec<PathBuf>) {
        self.base_store_dirs = base_store_dirs;
    }

    #[must_use]
    pub fn base_store_dirs(&self) -> &[PathBuf] {
        &self.base_store_dirs
    }

    pub fn set_satisfied_derivations(&mut self, satisfied_derivations: BTreeSet<String>) {
        self.satisfied_derivations = satisfied_derivations;
    }
    pub fn set_rust_wait_units(
        &mut self,
        units: Option<
            Arc<
                std::sync::Mutex<
                    BTreeMap<crunch_rustc_wrapper::waits::Digest, crunch_rustc_wrapper::waits::UnitIdentity>,
                >,
            >,
        >,
    ) {
        self.rust_wait_units = units;
    }

    pub fn set_root_retention_source(&mut self, root_retention_source: Option<GcRootSource>) {
        self.root_retention_source = root_retention_source;
    }

    pub fn set_root_registration(&mut self, registration: Option<crunch_store::RootRegistration>) {
        self.store.set_root_registration(registration);
    }

    pub fn source_generation_paths(&self) -> Vec<StorePath<String>> {
        self.observed_source_paths.iter().cloned().collect()
    }

    /// Keep observations and cached closures for currently admitted sources.
    /// A cached transitive path remains live while any admitted source names it.
    pub fn retain_watch_source_generation_paths(&mut self, live_sources: &BTreeSet<StorePath<String>>) {
        let mut transitive = BTreeSet::new();
        for source in live_sources {
            if let Some(paths) = self.source_closure_cache.get(source) {
                transitive.extend(paths.iter().filter(|path| !live_sources.contains(*path)).cloned());
            }
        }
        self.source_closure_cache.retain(|source, _| live_sources.contains(source));
        self.observed_source_paths
            .retain(|source| live_sources.contains(source) || transitive.contains(source));
    }

    pub fn overlay_report(&self) -> Result<Option<crunch_store::StoreOverlayReport>, Error> {
        self.store.overlay_report().map_err(|error| Error::Store(error.to_string()))
    }

    pub fn take_store_layer_selections(&mut self) -> Vec<crunch_store::layer::StoreLayerSelection> {
        self.store.take_read_layer_selections()
    }

    pub fn take_hermeticity_audit_events(&mut self) -> Vec<HermeticityAuditEvent> {
        std::mem::take(&mut self.hermeticity_audit_events)
    }

    pub fn take_build_environment_reports(&mut self) -> Vec<crate::BuildEnvironmentReport> {
        std::mem::take(&mut self.build_environment_reports)
    }

    pub fn take_network_policy_reports(&mut self) -> Vec<BuildNetworkPolicyReport> {
        std::mem::take(&mut self.network_policy_reports)
    }
    pub fn take_finish_gate_reports(&mut self) -> Vec<finish_gates::FinishGateReport> {
        std::mem::take(&mut self.finish_gate_reports)
    }
    pub(crate) fn record_failed_finish_gates(&mut self, prepared: &PreparedBuild, failure: &str) -> Result<(), Error> {
        let Some(declared) = prepared.derivation.environment.get(finish_gates::POLICY_ENV) else {
            return Ok(());
        };
        let raw = std::str::from_utf8(declared.as_ref())
            .map_err(|_| Error::Store("finish-gate declaration must be UTF-8".into()))?;
        let gates = finish_gates::parse_gate(raw).map_err(|denial| Error::Store(denial.to_string()))?;
        self.finish_gate_reports
            .push(finish_gates::failed_build_report(&prepared.drv_name, &gates, failure));
        Ok(())
    }

    pub fn take_action_result_reports(&mut self) -> Vec<ActionResultRuntimeReport> {
        let mut action_result_evidence = std::mem::take(&mut self.action_result_reports);
        action_result_evidence.sort_by(|left, right| {
            left.action_ref
                .cmp(&right.action_ref)
                .then(left.phase.cmp(&right.phase))
                .then(left.disposition.cmp(&right.disposition))
                .then(left.selected_result_ref.cmp(&right.selected_result_ref))
        });
        action_result_evidence
    }

    /// Read the full content of a blob from castore.
    ///
    /// Used by the Worker to read `.drv` files from build outputs
    /// (dynamic derivation detection).
    pub(crate) async fn read_blob(&self, node: &snix_castore::Node) -> Result<Vec<u8>, Error> {
        const MAX_BLOB_READ_BYTES: u64 = 8_388_608;
        self.store
            .read_file_node(node, MAX_BLOB_READ_BYTES)
            .await
            .map_err(|error| Error::Store(format!("reading build blob: {error}")))
    }

    /// Prefer `build_all` when building multiple roots.
    pub async fn build(
        &mut self,
        drv_path: &StorePath<String>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<BuildOutcome, Error> {
        let mut outcomes = self.build_all(std::slice::from_ref(drv_path), known_paths, 1).await?;
        outcomes.pop().ok_or_else(|| Error::DerivationNotFound { path: drv_path.clone() })
    }

    /// Build multiple root derivations and all their dependencies,
    /// using the lazy goal-based scheduler.
    ///
    /// Creates goals lazily via `Worker::want()`, then runs the
    /// dispatch loop which handles cache hits inline and spawns
    /// sandbox builds concurrently up to `max_jobs`.
    ///
    /// Returns outcomes for root derivations only.
    pub async fn build_all(
        &mut self,
        roots: &[StorePath<String>],
        known_paths: &mut DerivationRegistry,
        max_jobs: u32,
    ) -> Result<Vec<BuildOutcome>, Error> {
        let result = self.build_all_report(roots, known_paths, max_jobs).await?;
        if !result.failed.is_empty() {
            return Err(Error::Store(format!("{} root build(s) failed", result.failed.len(),)));
        }
        Ok(result.outcomes)
    }

    /// Build roots through the ordinary worker while preserving partial root results.
    pub async fn build_all_report(
        &mut self,
        roots: &[StorePath<String>],
        known_paths: &mut DerivationRegistry,
        max_jobs: u32,
    ) -> Result<crate::WorkerResult, Error> {
        use crate::worker::Worker;

        if roots.is_empty() {
            return Ok(crate::WorkerResult {
                outcomes: Vec::new(),
                all_outcomes: Vec::new(),
                failed: Vec::new(),
                native_dynamic_plans: Vec::new(),
                plan_output_bindings: Vec::new(),
                priority_decisions: Vec::new(),
                waiter_notifications: 0,
            });
        }
        debug_assert!(max_jobs >= 1, "max_jobs must be at least 1");
        if self.ca_realization_store.is_some() {
            self.ca_session_node_status.clear();
            self.ca_session_outputs.clear();
        }
        let mut worker = Worker::with_scheduling_policy(max_jobs, crate::scheduling::SchedulingPolicy::default())?;
        if !self.satisfied_derivations.is_empty() {
            let root_paths = roots
                .iter()
                .map(|root| root.to_absolute_path_with_prefix(known_paths.store_dir()))
                .collect::<BTreeSet<_>>();
            let satisfied = self
                .satisfied_derivations
                .iter()
                .filter(|drv| !root_paths.contains(drv.as_str()))
                .cloned()
                .collect();
            worker.set_satisfied_drvs(satisfied);
        }
        for root in roots {
            worker.want(root, known_paths, true)?;
        }
        worker.run(self, known_paths).await
    }

    /// Check the signed action record and current PathInfo for a completed CA
    /// parent or an input-addressed parent whose own CA inputs were resolved.
    /// Neither its registry path nor ca_mappings.json is authority.
    // r[impl mantle.ca_input_resolution.realisation_records]
    async fn admit_resolved_input_realisation(
        &mut self,
        parent: &crate::registry::RegistryEntry,
    ) -> Result<BTreeMap<String, StorePath<String>>, Error> {
        let action = parent.resolved_derivation.as_deref().unwrap_or(parent.derivation.as_ref());
        let parent_action_ref = recorded_action_ref_for_parent(parent, self.store.store_dir())?;
        let collection = self.collect_shared_action_candidates(action, &parent_action_ref).await?;
        let policy_refs = policy_refs_for_admissible_modes(action, self.store.store_dir(), self.hermeticity_mode)
            .map_err(Error::Store)?;
        let request = StrongReuseRequest {
            action_ref: collection.action_ref.clone(),
            output_names: action.outputs.keys().cloned().collect(),
            policy: trust_policy_for_admissible_actions(&policy_refs, &self.trusted_keys),
        };
        let candidates = collection.candidates;
        let plan = plan_strong_reuse(request, candidates.clone())
            .map_err(|error| Error::CacheVerification(format!("ca-realisation-untrusted: {}", error.code())))?;
        let admitted_paths = candidates
            .iter()
            .filter(|candidate| {
                plan.candidate_decisions.iter().any(|decision| {
                    decision.admitted && decision.result_ref == candidate.signed_record.record.result_ref
                })
            })
            .map(|candidate| {
                candidate
                    .signed_record
                    .record
                    .outputs
                    .iter()
                    .map(|output| (output.name.clone(), output.store_path.clone()))
                    .collect::<BTreeMap<_, _>>()
            })
            .collect::<BTreeSet<_>>();
        if plan.conflict_class.is_some() || admitted_paths.len() > 1 {
            let mut conflict = plan;
            conflict.conflict_class = Some("ca-realisation-conflict".to_string());
            self.action_result_reports.push(discovery_runtime_report(
                collection.action_ref,
                ACTION_RESULT_DISPOSITION_CONFLICT,
                conflict,
                None,
                None,
                collection.diagnostics,
            ));
            return Err(Error::CacheVerification("ca-realisation-conflict: signed CA outputs disagree".to_string()));
        }
        let Some(selected) = plan.selected_result_ref else {
            if candidates.is_empty() {
                return Err(Error::Store("ca-input-unrealized: no admitted signed CA action result".to_string()));
            }
            return Err(Error::CacheVerification(
                "ca-realisation-untrusted: no admitted signed CA action result".to_string(),
            ));
        };
        let probe = collection
            .probes_by_result_ref
            .get(&selected)
            .ok_or_else(|| Error::CacheVerification("ca-realisation-untrusted: PathInfo unavailable".to_string()))?;
        if probe.outputs.len() > ca_input_resolution::MAX_CA_INPUT_OUTPUTS {
            return Err(Error::Store("ca-resolution-limit: admitted output count exceeds bound".to_string()));
        }
        let mut outputs = BTreeMap::new();
        for (output_name, path_info) in &probe.outputs {
            let recorded = if parent.content_addressed {
                parent.resolved_outputs.get(output_name)
            } else {
                parent
                    .resolved_derivation
                    .as_ref()
                    .and_then(|derivation| derivation.outputs.get(output_name))
                    .and_then(|output| output.path.as_ref())
            }
            .ok_or_else(|| Error::Store(format!("ca-input-unrealized: missing {output_name}")))?;
            if recorded != &path_info.store_path {
                return Err(Error::CacheVerification(format!(
                    "ca-realisation-untrusted: {output_name} path disagrees with completed goal"
                )));
            }
            if outputs.len() >= ca_input_resolution::MAX_CA_INPUT_OUTPUTS {
                return Err(Error::Store("ca-resolution-limit: admitted output count exceeds bound".to_string()));
            }
            outputs.insert(output_name.clone(), recorded.clone());
        }
        assert!(!outputs.is_empty(), "admitted CA realisation must have outputs");
        Ok(outputs)
    }

    async fn collect_resolvable_input_facts<'a>(
        &mut self,
        derivation: &'a Derivation,
        known_paths: &DerivationRegistry,
    ) -> Result<(Vec<AdmittedResolvedInput>, BTreeMap<StorePath<&'a str>, [u8; 32]>), Error> {
        let mut admitted = Vec::new();
        let mut remaining = BTreeMap::new();
        for (parent_path, output_names) in &derivation.input_derivations {
            let parent_abs = parent_path.to_absolute_path_with_prefix(self.store.store_dir());
            let parent = known_paths
                .get_by_drv_path(&parent_abs)
                .ok_or_else(|| Error::Store(format!("ca-input-unrealized: missing parent {parent_abs}")))?;
            let is_parent_resolved = parent.resolved_drv_path.as_ref().is_some_and(|resolved| resolved != parent_path);
            if !parent.content_addressed && !is_parent_resolved {
                if remaining.len() >= derivation.input_derivations.len() {
                    return Err(Error::Store(
                        "ca-resolution-limit: remaining input count exceeds derivation".to_string(),
                    ));
                }
                remaining.insert(parent_path.as_ref(), parent.hash_derivation_modulo);
                continue;
            }
            let paths = self.admit_resolved_input_realisation(parent).await?;
            let signed_action_ref = recorded_action_ref_for_parent(parent, self.store.store_dir())?;
            for output_name in output_names {
                let realized = paths
                    .get(output_name)
                    .ok_or_else(|| Error::Store(format!("ca-input-unrealized: {output_name}")))?;
                let provisional = parent
                    .derivation
                    .environment
                    .get(output_name)
                    .ok_or_else(|| Error::Store(format!("ca-input-unrealized: provisional {output_name}")))?;
                let provisional = String::from_utf8(provisional.to_vec()).map_err(|_| {
                    Error::CacheVerification("ca-realisation-untrusted: non-UTF8 provisional path".to_string())
                })?;
                if admitted.len() >= ca_input_resolution::MAX_CA_INPUT_OUTPUTS {
                    return Err(Error::Store(
                        "ca-resolution-limit: admitted input output count exceeds bound".to_string(),
                    ));
                }
                admitted.push(AdmittedResolvedInput {
                    derivation: parent_path.clone(),
                    output: output_name.clone(),
                    provisional,
                    realized: realized.clone(),
                    signed_action_ref: signed_action_ref.clone(),
                });
            }
        }
        Ok((admitted, remaining))
    }
    fn label_resolved_report(
        &mut self,
        start: usize,
        original_path: &StorePath<String>,
        resolved: &ResolvedDerivation,
        disposition: &str,
    ) {
        let Some(identity) = resolved.identity.as_ref() else {
            return;
        };
        assert!(start <= self.action_result_reports.len());
        assert!(!identity.is_empty());
        for report in &mut self.action_result_reports[start..] {
            report.unresolved_derivation = Some(original_path.to_absolute_path_with_prefix(self.store.store_dir()));
            report.resolved_derivation = Some(resolved.path.to_absolute_path_with_prefix(self.store.store_dir()));
            report.resolved_identity = Some(identity.clone());
            if disposition == "reused" && report.disposition == ACTION_RESULT_DISPOSITION_MISS {
                report.disposition = disposition.to_string();
                report.diagnostics.push("ca-resolved-pathinfo-reuse".to_string());
            }
        }
    }

    /// Prepare a single derivation for building. Handles cache hits and
    /// fetchers inline; for sandbox builds, returns the prepared metadata
    /// needed to dispatch `do_build` and later `finish_build`.
    // r[impl mantle.ca_input_resolution.early_cutoff]
    #[cfg(test)]
    pub(crate) async fn prepare_build(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: Arc<Derivation>,
        known_paths: &mut DerivationRegistry,
        is_root: bool,
        bound_plan_outputs: &[(String, StorePath<String>)],
    ) -> Result<PrepareResult, Error> {
        self.prepare_build_with_demand(
            PrepareBuildInput {
                drv_path,
                derivation,
                is_root,
                bound_plan_outputs,
                demanded_outputs: None,
            },
            known_paths,
        )
        .await
    }

    #[tracing::instrument(skip_all, name = "crunch_build.orchestrate.prepare_build")]
    pub(crate) async fn prepare_build_with_demand(
        &mut self,
        input: PrepareBuildInput<'_>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<PrepareResult, Error> {
        let PrepareBuildInput {
            drv_path,
            derivation,
            is_root,
            bound_plan_outputs,
            demanded_outputs,
        } = input;
        let drv_name = drv_path.name().to_string();
        validate_demanded_outputs(&drv_name, &derivation, demanded_outputs)?;
        let (admitted, remaining_hdms) = self.collect_resolvable_input_facts(&derivation, known_paths).await?;
        let resolved =
            resolve_ca_inputs(derivation.clone(), drv_path, &admitted, &remaining_hdms, self.store.store_dir())
                .map_err(|failure| match failure {
                    ca_input_resolution::ResolutionFailure::Untrusted
                    | ca_input_resolution::ResolutionFailure::Conflict => Error::CacheVerification(failure.to_string()),
                    ca_input_resolution::ResolutionFailure::Unrealized
                    | ca_input_resolution::ResolutionFailure::Limit => Error::Store(failure.to_string()),
                })?;
        let derivation_ref = resolved.derivation.as_ref();
        assert_eq!(derivation_ref.outputs.len(), derivation.outputs.len());
        validate_demanded_outputs(&drv_name, derivation_ref, demanded_outputs)?;
        let drv_absolute = drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        known_paths.record_resolved_derivation(&drv_absolute, resolved.derivation.clone(), resolved.path.clone())?;
        let prior_action_results_count = self.action_result_reports.len();

        // Keep the evaluated .drv identity stable. Realized plan roots are
        // execution inputs; only the signed action identity binds their
        // placeholder-to-path mapping for strong reuse.
        let execution_derivation = if bound_plan_outputs.is_empty() {
            None
        } else {
            let mut execution = derivation_ref.clone();
            execution.input_sources.extend(bound_plan_outputs.iter().map(|(_, path)| path.clone()));
            Some(execution)
        };
        let execution_derivation_ref = execution_derivation.as_ref().unwrap_or(derivation_ref);
        let action_ref = action_ref_for_bound_roots(derivation_ref, bound_plan_outputs, self.store.store_dir())
            .map_err(Error::Store)?;
        known_paths.record_resolved_action_ref(&drv_absolute, action_ref.clone())?;

        // 1. Strong shared action-result admission. This precedes ordinary
        // PathInfo cache lookup so input-addressed results cannot bypass the
        // receipt, policy, reference-scan, conflict, and poisoning checks.
        // Mutable-history executions are practical-only and must never satisfy
        // this claim boundary. Every candidate is re-admitted before the
        // executor can be skipped.
        // r[impl build_correctness.shared_action_result_admission]
        let is_mutable_workspace = derivation_uses_mutable_workspace(derivation_ref)?;
        if !is_mutable_workspace
            && let Some(shared_hit) = self
                .check_shared_action_result(
                    SharedActionLookup {
                        drv_path: &resolved.path,
                        derivation: derivation_ref,
                        original_drv_path: drv_path,
                        action_ref: &action_ref,
                        is_root,
                    },
                    known_paths,
                )
                .await?
        {
            self.record_ca_cache_hit_status(
                &drv_absolute,
                drv_path,
                derivation.as_ref(),
                &shared_hit.infos,
                known_paths,
            )
            .await;
            self.label_resolved_report(prior_action_results_count, drv_path, &resolved, "reused");
            info!(drv = %drv_name, "shared action result admitted, skipping executor");
            return Ok(PrepareResult::Done(BuildOutcome {
                drv_path: drv_path.clone(),
                outputs: shared_hit.infos,
                substitutions: BTreeMap::new(),
                cached: true,
                log: None,
                sandbox_timing: None,
            }));
        }

        // 2. PathInfo alone cannot prove the realized plan-root mapping.
        // For bound consumers, only the signed action result above can reuse
        // unchanged roots; a changed mapping must execute or fail closed.
        let has_resolved_identity = resolved.identity.is_some();
        let is_plain_cache_eligible = is_plain_pathinfo_cache_eligible(PlainCacheEligibilityInput {
            derivation: derivation_ref,
            bound_plan_outputs,
            is_mutable_workspace,
            has_resolved_identity,
        });
        let entry = known_paths.get_by_drv_path(&drv_absolute);
        let is_projection_eligible = is_demand_projection_eligible(DemandProjectionInput {
            derivation: derivation_ref,
            entry,
            bound_plan_outputs,
            is_mutable_workspace,
            has_resolved_identity,
        });
        if is_plain_cache_eligible
            && let Some(cached_hit) = self
                .check_cache(CacheCheckRequest {
                    drv_path: &resolved.path,
                    derivation: derivation_ref,
                    is_root,
                    is_demand_projection_eligible: is_projection_eligible,
                    demanded_outputs,
                })
                .await?
        {
            self.record_cached_output_paths(drv_path, derivation_ref, &cached_hit.infos, known_paths)?;
            self.record_ca_cache_hit_status(
                &drv_absolute,
                drv_path,
                derivation.as_ref(),
                &cached_hit.infos,
                known_paths,
            )
            .await;
            self.label_resolved_report(prior_action_results_count, drv_path, &resolved, "reused");
            info!(drv = %drv_name, "all demanded outputs cached, skipping build");
            return Ok(PrepareResult::Done(BuildOutcome {
                drv_path: drv_path.clone(),
                outputs: cached_hit.infos,
                substitutions: cached_hit.substitutions,
                cached: true,
                log: None,
                sandbox_timing: None,
            }));
        }

        // 2.5. Content-addressed early cutoff: when a CA realization store is attached
        // and all upstream dependency CA fingerprints match a prior verified realization,
        // reuse the prior verified outputs directly without spawning a sandbox execution.
        if !is_mutable_workspace
            && let Some(cutoff_outcome) = self
                .try_ca_early_cutoff_skip(
                    drv_path,
                    derivation.as_ref(),
                    derivation_ref,
                    &drv_absolute,
                    is_root,
                    known_paths,
                )
                .await?
        {
            self.label_resolved_report(prior_action_results_count, drv_path, &resolved, "reused");
            info!(drv = %drv_name, "CA early-cutoff hit, skipping downstream build");
            return Ok(PrepareResult::Done(cutoff_outcome));
        }
        self.label_resolved_report(prior_action_results_count, drv_path, &resolved, "built");

        // 3. Ensure input derivation outputs are in castore.
        for input_drv_path in derivation_ref.input_derivations.keys() {
            let input_abs = input_drv_path.to_absolute_path_with_prefix(self.store.store_dir());
            if let Some(entry) = known_paths.get_by_drv_path(&input_abs) {
                self.ensure_input_nodes(entry.derivation.as_ref()).await?;
            }
        }

        // 4. Resolve source inputs + closures.
        let resolved_sources = self.resolve_and_ingest_sources(execution_derivation_ref).await?;

        // 5. Collect sandbox inputs.
        let sandbox_inputs =
            self.collect_sandbox_inputs(execution_derivation_ref, known_paths, &resolved_sources).await?;

        // 6. Create build request from the registry-bound execution profile.
        let drv_absolute = drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        let execution_profile = known_paths
            .get_by_drv_path(&drv_absolute)
            .map(|entry| entry.execution_profile.clone())
            .ok_or_else(|| Error::DerivationNotFound { path: drv_path.clone() })?;
        let mut request_envelope = match derivation_to_build_request(
            execution_derivation_ref,
            &sandbox_inputs,
            self.store.store_dir(),
            &execution_profile,
            self.hermeticity_mode,
            self.build_cores,
        ) {
            Ok(envelope) => envelope,
            Err(error) => {
                match &error {
                    Error::NetworkPolicyDenied { report, .. } => {
                        self.network_policy_reports.push((**report).clone());
                    }
                    Error::DeniedEnvironmentVariable { report, .. } => {
                        self.build_environment_reports.push((**report).clone());
                    }
                    _ => {}
                }
                return Err(error);
            }
        };
        bind_plan_output_request(&mut request_envelope.build_request, bound_plan_outputs, self.store.store_dir())?;
        self.hermeticity_audit_events.extend(request_envelope.audit_events.iter().cloned());
        self.build_environment_reports.push(request_envelope.build_environment_report.clone());
        self.network_policy_reports.push(request_envelope.network_policy_report.clone());
        let mut build_request = request_envelope.build_request;
        self.build_context.apply_jobserver_makeflags(&mut build_request);
        let refscan_needles = build_request.refscan_needles.clone();

        info!(drv = %drv_name, "building");
        if self.verbose {
            debug!(
                drv = %drv_name,
                inputs = sandbox_inputs.len(),
                outputs = build_request.outputs.len(),
                "dispatching sandbox build"
            );
        }

        let is_ca = derivation_ref.outputs.values().all(|o| o.path.is_none() && o.ca_hash.is_none());
        // A CA-resolved action has its own derivation path; the closure root
        // must be keyed by the bytes actually dispatched.
        let pool_closure =
            collect_pool_closure(&resolved.path, resolved.derivation.as_ref(), known_paths, self.store.store_dir());

        Ok(PrepareResult::NeedsBuild {
            prepared: PreparedBuild {
                drv_path: drv_path.clone(),
                drv_name,
                derivation: resolved.derivation,
                action_ref,
                bound_input_paths: bound_plan_outputs.iter().map(|(_, path)| path.clone()).collect(),
                refscan_needles,
                sandbox_inputs,
                resolved_drv_path: resolved.path,
                resolved_identity: resolved.identity,
                is_ca,
                is_root,
                pool_closure,
            },
            build_request: Box::new(build_request),
        })
    }

    async fn evaluate_completed_finish_gates(
        &mut self,
        prepared: &PreparedBuild,
        build_result: &snix_build::buildservice::BuildResult,
    ) -> Result<(), Error> {
        let Some(declared) = prepared.derivation.environment.get(finish_gates::POLICY_ENV) else {
            return Ok(());
        };
        let declared = std::str::from_utf8(declared.as_ref())
            .map_err(|_| Error::Store("finish-gate declaration must be UTF-8".into()))?;
        let gates = finish_gates::parse_gate(declared).map_err(|denial| Error::Store(denial.to_string()))?;
        let is_cross_build =
            prepared.derivation.system != format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
        let candidates = finish_gates::reference_candidates(
            &gates,
            self.store.store_dir(),
            prepared.sandbox_inputs.keys().map(|path| path.to_absolute_path_with_prefix(self.store.store_dir())),
            is_cross_build,
        )
        .map_err(|denial| Error::Store(denial.to_string()))?;
        let mut findings = Vec::new();
        for (index, output_name) in prepared.derivation.outputs.keys().enumerate() {
            let output = build_result.outputs.get(index).ok_or_else(|| Error::OutputMissing {
                output: output_name.clone(),
            })?;
            let hits = self
                .store
                .scan_output_references(&output.node, &candidates)
                .await
                .map_err(|error| Error::Store(format!("finish-gate reference scan: {error}")))?;
            let output_findings = finish_gates::evaluate_references(
                &gates,
                hits.into_iter().map(|hit| finish_gates::ReferenceObservation {
                    file: hit.file,
                    reference: hit.reference,
                    excerpt: hit.excerpt,
                }),
                finish_gates::ReferenceScanContext {
                    logical_store_prefix: self.store.store_dir(),
                    output: output_name,
                    cross_build: is_cross_build,
                },
            )
            .map_err(|denial| Error::Store(denial.to_string()))?;
            if output_findings.len() > MAX_FINISH_REFERENCE_FINDINGS.saturating_sub(findings.len()) {
                return Err(Error::Store(finish_gates::GateDenial::ReferenceFindingLimit.to_string()));
            }
            findings.reserve(output_findings.len());
            findings.extend(output_findings);
        }
        let gate_result =
            finish_gates::result_report(&prepared.drv_name, &gates, findings, build_result.log.as_deref())
                .map_err(|denial| Error::Store(denial.to_string()))?;
        let denied = gate_result.reference_findings.iter().find(|finding| finding.denied).cloned();
        let missing_dlopen = gate_result
            .missing_sonames
            .iter()
            .find(|name| !gate_result.optional_sonames.contains(name))
            .cloned();
        let audit_error = gate_result.audit_error.clone();
        self.finish_gate_reports.push(gate_result);
        if let Some(finding) = denied {
            return Err(Error::Store(format!(
                "finish-gate reference leak denied in output {} file {}: {} excerpt={}",
                finding.output, finding.file, finding.reference, finding.excerpt
            )));
        }
        if let Some(reason) = audit_error {
            return Err(Error::Store(format!("finish-gate dlopen audit denied: {reason}")));
        }
        if let Some(soname) = missing_dlopen {
            return Err(Error::Store(format!("finish-gate undeclared dlopen soname denied: {soname}")));
        }
        Ok(())
    }

    /// Process a completed sandbox build: hash outputs, persist signed PathInfo,
    /// and export. CA self-references still use the two-pass relocation below;
    /// dependency paths are resolved before dispatch, never repaired afterward.
    #[tracing::instrument(skip_all, name = "crunch_build.orchestrate.finish_build")]
    pub(crate) async fn finish_build(
        &mut self,
        prepared: &PreparedBuild,
        build_result: snix_build::buildservice::BuildResult,
        known_paths: &mut DerivationRegistry,
    ) -> Result<BuildOutcome, Error> {
        let mut output_infos: BTreeMap<String, PathInfo> = BTreeMap::new();
        let output_names: Vec<String> = prepared.derivation.outputs.keys().cloned().collect();
        let is_multi_ca = prepared.is_ca && prepared.derivation.outputs.len() > 1;
        let artifact_provenance = self.build_artifact_provenance(
            &prepared.derivation,
            &prepared.drv_path,
            &prepared.bound_input_paths,
            known_paths,
        )?;
        self.evaluate_completed_finish_gates(prepared, &build_result).await?;

        if is_multi_ca {
            output_infos =
                self.finish_build_multi_ca(prepared, &build_result, known_paths, &artifact_provenance).await?;
        } else {
            for (i, (output_name, output)) in prepared.derivation.outputs.iter().enumerate() {
                let build_output = build_result.outputs.get(i).ok_or_else(|| Error::OutputMissing {
                    output: output_name.clone(),
                })?;

                let path_info = self
                    .process_output(
                        prepared,
                        OutputItemContext {
                            output_name,
                            output,
                            build_output,
                            artifact_provenance: &artifact_provenance,
                        },
                        known_paths,
                    )
                    .await?;

                output_infos.insert(output_name.clone(), path_info);
            }
        }

        if !derivation_uses_mutable_workspace(&prepared.derivation)? {
            let is_signed_realisation_required = prepared.is_ca || prepared.resolved_identity.is_some();
            self.publish_completed_action_result(
                &prepared.derivation,
                &output_infos,
                is_signed_realisation_required,
                prepared.action_ref.clone(),
            )
            .await?;
            if let Some(identity) = &prepared.resolved_identity
                && let Some(report) = self.action_result_reports.last_mut()
                && report.phase == "publication"
            {
                report.unresolved_derivation =
                    Some(prepared.drv_path.to_absolute_path_with_prefix(self.store.store_dir()));
                report.resolved_derivation =
                    Some(prepared.resolved_drv_path.to_absolute_path_with_prefix(self.store.store_dir()));
                report.resolved_identity = Some(identity.clone());
            }
            self.record_ca_build_realizations(prepared, &output_infos, known_paths).await;
        }

        info!(
            drv = %prepared.drv_name,
            admission_wait_ms = build_result.timing.map(|t| t.admission_wait_ms),
            execution_ms = build_result.timing.map(|t| t.execution_ms),
            outputs = ?output_names.iter()
                .filter_map(|n| {
                    output_infos.get(n).map(|pi| {
                        pi.store_path.to_absolute_path_with_prefix(self.store.output_dir_str())
                    })
                })
                .collect::<Vec<_>>(),
            "build succeeded"
        );

        Ok(BuildOutcome {
            drv_path: prepared.drv_path.clone(),
            outputs: output_infos,
            substitutions: BTreeMap::new(),
            cached: false,
            log: build_result.log,
            sandbox_timing: build_result.timing,
        })
    }

    /// Multi-output CA: two-pass processing.
    ///
    /// Pass 1: Replace this derivation's own output provisionals with distinct
    ///         markers. Hash the canonical form to get each CA path.
    /// Pass 2: For each output, replace all markers with the final CA
    ///         paths (handles cross-output references).
    async fn finish_build_multi_ca(
        &mut self,
        prepared: &PreparedBuild,
        build_result: &snix_build::buildservice::BuildResult,
        known_paths: &mut DerivationRegistry,
        artifact_provenance: &ArtifactProvenance,
    ) -> Result<BTreeMap<String, PathInfo>, Error> {
        let ca_plans = crate::ca_plan::plan_ca_outputs(
            &prepared.drv_name,
            &prepared.derivation.outputs,
            &prepared.derivation.environment,
        );
        assert_eq!(ca_plans.len(), prepared.derivation.outputs.len(), "CA plan count must match output count",);

        // Pass 1: marker replacement + CA path computation.
        let intermediates = self.compute_ca_intermediates(prepared, build_result, &ca_plans).await?;
        assert_eq!(
            intermediates.len(),
            prepared.derivation.outputs.len(),
            "intermediate count must match output count",
        );

        // Pass 2: replace markers with final paths, persist.
        self.finalize_ca_outputs(
            CaFinalizeContext {
                prepared,
                build_result,
                artifact_provenance,
                ca_plans: &ca_plans,
                intermediates: &intermediates,
            },
            known_paths,
        )
        .await
    }

    /// Pass 1: replace self-reference provisionals with markers, compute NAR
    /// hashes, and derive CA store paths.
    async fn compute_ca_intermediates(
        &self,
        prepared: &PreparedBuild,
        build_result: &snix_build::buildservice::BuildResult,
        ca_plans: &[crate::ca_plan::CaOutputPlan],
    ) -> Result<Vec<CaOutputIntermediate>, Error> {
        let mut intermediates: Vec<CaOutputIntermediate> = Vec::with_capacity(prepared.derivation.outputs.len());

        for (i, (output_name, _output)) in prepared.derivation.outputs.iter().enumerate() {
            let build_output = build_result.outputs.get(i).ok_or_else(|| Error::OutputMissing {
                output: output_name.clone(),
            })?;

            let mut node = build_output.node.clone();

            for plan in ca_plans {
                if plan.provisional.is_empty() {
                    continue;
                }
                let (rewritten, _) = self
                    .store
                    .rewrite_node(&node, plan.provisional.as_bytes(), &plan.marker)
                    .await
                    .map_err(|error| Error::Store(format!("rewriting CA marker: {error}")))?;
                node = rewritten;
            }

            let (nar_size, nar_sha256) =
                self.store.calculate_nar(&node).await.map_err(|error| Error::NarCalculation(error.to_string()))?;

            let plan = ca_plans
                .iter()
                .find(|p| p.output_name == *output_name)
                .ok_or_else(|| Error::Store(format!("no CA plan for output '{output_name}'")))?;
            let ca_path = crate::ca_plan::compute_ca_store_path(&plan.path_name, nar_sha256, self.store.store_dir())?;

            intermediates.push(CaOutputIntermediate {
                name: output_name.clone(),
                marked_node: node,
                ca_path,
                marker_nar_size: nar_size,
                marker_nar_sha256: nar_sha256,
            });
        }

        Ok(intermediates)
    }

    /// Pass 2: replace markers with final CA paths, register outputs,
    /// persist PathInfo.
    async fn finalize_ca_outputs(
        &mut self,
        ctx: CaFinalizeContext<'_>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<BTreeMap<String, PathInfo>, Error> {
        let prepared = ctx.prepared;
        let build_result = ctx.build_result;
        let artifact_provenance = ctx.artifact_provenance;
        let ca_plans = ctx.ca_plans;
        let intermediates = ctx.intermediates;
        let final_rewrites: Vec<(&[u8], Vec<u8>)> = ca_plans
            .iter()
            .filter_map(|plan| {
                let intermediate = intermediates.iter().find(|i| i.name == plan.output_name)?;
                let final_abs = intermediate.ca_path.to_absolute_path_with_prefix(self.store.store_dir());
                Some((plan.marker.as_slice(), final_abs.into_bytes()))
            })
            .collect();

        let drv_abs = prepared.drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        if intermediates.len() > prepared.derivation.outputs.len() {
            return Err(Error::Store("multi-CA intermediate count exceeds declared outputs".to_string()));
        }
        let mut output_infos: BTreeMap<String, PathInfo> = BTreeMap::new();

        for (idx, intermediate) in intermediates.iter().enumerate() {
            if output_infos.len() >= intermediates.len() {
                return Err(Error::Store("multi-CA output map exceeded intermediate bound".to_string()));
            }
            let final_node = self.rewrite_markers_to_final(&intermediate.marked_node, &final_rewrites).await?;

            self.register_ca_output(
                &drv_abs,
                &prepared.drv_name,
                &intermediate.name,
                &intermediate.ca_path,
                known_paths,
            )?;

            let build_output = build_result.outputs.get(idx).ok_or_else(|| Error::OutputMissing {
                output: intermediate.name.clone(),
            })?;
            let references = resolve_references(
                &build_output.output_needles,
                &prepared.refscan_needles,
                &prepared.derivation,
                &prepared.sandbox_inputs,
            );

            let facts = self
                .measure_final_ca_path_info_facts(
                    &final_node,
                    intermediate.marker_nar_size,
                    intermediate.marker_nar_sha256,
                )
                .await?;

            let path_info = self
                .persist_and_export_output(PersistSignedOutput {
                    drv_path: &prepared.resolved_drv_path,
                    output_name: &intermediate.name,
                    output_path: &intermediate.ca_path,
                    final_node,
                    references,
                    nar_size: facts.final_nar_size,
                    nar_sha256: facts.final_nar_sha256,
                    ca: Some(facts.path_identity_ca),
                    provenance: Some(artifact_provenance.clone()),
                    is_root: prepared.is_root,
                })
                .await?;

            output_infos.insert(intermediate.name.clone(), path_info);
        }

        Ok(output_infos)
    }

    async fn measure_final_ca_path_info_facts(
        &self,
        final_node: &Node,
        marker_nar_size: u64,
        marker_nar_sha256: [u8; 32],
    ) -> Result<FinalCaPathInfoFacts, Error> {
        let (final_nar_size, final_nar_sha256) = self
            .store
            .calculate_nar(final_node)
            .await
            .map_err(|error| Error::NarCalculation(error.to_string()))?;
        Ok(final_ca_path_info_facts(marker_nar_size, marker_nar_sha256, final_nar_size, final_nar_sha256))
    }

    /// Rewrite all same-length CA markers to their final absolute paths.
    async fn rewrite_markers_to_final(&self, node: &Node, final_rewrites: &[(&[u8], Vec<u8>)]) -> Result<Node, Error> {
        let mut final_node = node.clone();
        for (marker, final_bytes) in final_rewrites {
            if marker.len() == final_bytes.len() {
                let (rewritten, _) = self
                    .store
                    .rewrite_node(&final_node, marker, final_bytes)
                    .await
                    .map_err(|error| Error::Store(format!("rewriting final CA marker: {error}")))?;
                final_node = rewritten;
            }
        }
        Ok(final_node)
    }

    fn closure_fallback_mode(&self) -> crunch_store::StoreFallbackMode {
        if self.hermeticity_mode.is_strict() {
            crunch_store::StoreFallbackMode::Strict
        } else {
            crunch_store::StoreFallbackMode::Practical
        }
    }

    async fn ensure_declared_source_exists(&mut self, source_path: &StorePath<String>) -> Result<(), Error> {
        assert!(!source_path.name().is_empty(), "source path name must not be empty");
        assert!(source_path.to_string().contains('-'), "source path text must include a digest/name separator");

        let host_path = self.resolve_host_path(source_path, true)?;
        if !self.forbid_host_store_fallback && host_path.exists() {
            return Ok(());
        }
        let stored = self
            .store
            .cached_node_for_path(source_path)
            .await
            .map_err(|error| Error::Store(format!("checking declared source PathInfo: {error}")))?;
        if stored.is_some() {
            return Ok(());
        }
        Err(Error::SourceNotFound {
            path: source_path.clone(),
            store_dir: self.store.store_dir().to_string(),
        })
    }

    async fn resolve_input_closure_paths(
        &mut self,
        input_path: &StorePath<String>,
    ) -> Result<Vec<StorePath<String>>, Error> {
        assert!(!input_path.name().is_empty(), "input path name must not be empty");
        assert!(input_path.to_string().contains('-'), "input path text must include a digest/name separator");

        if let Some(cached_paths) = self.source_closure_cache.get(input_path) {
            return Ok(cached_paths.clone());
        }

        let closure = self
            .store
            .resolve_closure(input_path, self.closure_fallback_mode())
            .await
            .map_err(|error| Error::Store(format!("closure resolution failed for {input_path}: {error}")))?;
        self.hermeticity_audit_events
            .extend(closure.audit_events.into_iter().map(HermeticityAuditEvent::from));
        assert!(!closure.paths.is_empty(), "closure must contain at least the root input path");

        let resolved_paths = closure.paths;
        self.source_closure_cache.insert(input_path.clone(), resolved_paths.clone());
        Ok(resolved_paths)
    }

    fn preferred_source_host_path(&self, source_path: &StorePath<String>) -> PathBuf {
        let physical_path = PathBuf::from(source_path.to_absolute_path_with_prefix(self.store.output_dir_str()));
        if physical_path.exists() {
            return physical_path;
        }
        for base_dir in &self.base_store_dirs {
            if let Ok(Some(base_path)) = probe_store_root_entry(base_dir, source_path) {
                return base_path;
            }
        }
        if self.forbid_host_store_fallback {
            return physical_path;
        }
        PathBuf::from(source_path.to_absolute_path_with_prefix(self.store.store_dir()))
    }

    async fn cached_or_ingested_node_for_path(
        &mut self,
        path: &StorePath<String>,
        host_path: &Path,
    ) -> Result<Option<Node>, Error> {
        assert!(!path.name().is_empty(), "store path name must not be empty");
        assert!(host_path.is_absolute(), "host path must be absolute");

        if let Some(node) = self
            .store
            .cached_node_for_path(path)
            .await
            .map_err(|e| Error::Store(format!("reusing cached node for {path}: {e}")))?
        {
            return Ok(Some(node));
        }
        if !host_path.exists() {
            return Ok(None);
        }

        let node = self.store.ingest_build_input(path.clone(), host_path).await.map_err(|error| {
            Error::Sandbox(std::io::Error::other(format!("failed to ingest input {path}: {error}")))
        })?;
        Ok(Some(node))
    }

    /// Validate source inputs, resolve closures via PathInfo/narinfo,
    /// and ingest all paths into castore. Returns the full set of
    /// source paths (declared + transitive closure) along with their
    /// already-verified castore nodes so `collect_sandbox_inputs` can
    /// reuse them in O(1) without redundant store lookups.
    #[tracing::instrument(skip_all, name = "crunch_build.orchestrate.resolve_and_ingest_sources")]
    async fn resolve_and_ingest_sources(&mut self, derivation: &Derivation) -> Result<ResolvedSourceInputs, Error> {
        let mut all_source_paths = Vec::new();
        let mut seen_source_paths = HashSet::new();
        push_unique_store_paths(
            &mut all_source_paths,
            &mut seen_source_paths,
            derivation.input_sources.iter().cloned(),
        );

        for source_path in &derivation.input_sources {
            let physical_source_path = source_path.to_absolute_path_with_prefix(self.store.output_dir_str());
            let disposition = source_closure_disposition(self.store.has_built_output(&physical_source_path));
            if disposition == SourceClosureDisposition::ReuseCurrentSessionOutput {
                debug!(path = %source_path, "skipping closure resolution for current-session output");
                continue;
            }
            self.ensure_declared_source_exists(source_path).await?;
            let closure_paths = self.resolve_input_closure_paths(source_path).await?;
            push_unique_store_paths(&mut all_source_paths, &mut seen_source_paths, closure_paths);
        }

        let mut resolved_nodes = HashMap::with_capacity(all_source_paths.len());
        for source_path in &all_source_paths {
            let host_path = self.resolve_host_path(source_path, true)?;
            let Some(node) = self.cached_or_ingested_node_for_path(source_path, &host_path).await? else {
                debug!(path = %source_path, "source path not found on disk, skipping");
                continue;
            };
            self.observed_source_paths.insert(source_path.clone());
            resolved_nodes.insert(source_path.clone(), node);
        }

        Ok(ResolvedSourceInputs {
            paths: all_source_paths,
            nodes: resolved_nodes,
        })
    }

    /// Gather all castore nodes needed as sandbox inputs: built
    /// dependency outputs, their PathInfo closures, and source closures.
    #[tracing::instrument(skip_all, name = "crunch_build.orchestrate.collect_sandbox_inputs")]
    async fn collect_sandbox_inputs(
        &mut self,
        derivation: &Derivation,
        known_paths: &DerivationRegistry,
        resolved_sources: &ResolvedSourceInputs,
    ) -> Result<BTreeMap<StorePath<String>, Node>, Error> {
        let direct_input_paths = collect_input_paths(derivation, known_paths)?;
        let mut closure_sets = Vec::with_capacity(direct_input_paths.len());
        for input_path in &direct_input_paths {
            closure_sets.push(self.resolve_input_closure_paths(input_path).await?);
        }
        let input_paths = merge_sandbox_input_closures(direct_input_paths, &resolved_sources.paths, &closure_sets);
        let source_path_set: HashSet<&StorePath<String>> = resolved_sources.paths.iter().collect();

        let mut pairs: Vec<(StorePath<String>, Node)> = Vec::with_capacity(input_paths.len());
        for input_path in &input_paths {
            if let Some(node) = resolved_sources.nodes.get(input_path) {
                pairs.push((input_path.clone(), node.clone()));
                continue;
            }
            let is_source = source_path_set.contains(input_path);
            let host_path = self.resolve_host_path(input_path, is_source)?;
            let Some(node) = self.cached_or_ingested_node_for_path(input_path, &host_path).await? else {
                return Err(Error::SourceNotFound {
                    path: input_path.clone(),
                    store_dir: self.store.store_dir().to_string(),
                });
            };
            pairs.push((input_path.clone(), node));
        }
        Ok(pairs.into_iter().collect())
    }

    /// Process a single build output: compute paths, verify fixed-output hashes,
    /// create signed PathInfo, persist, and export.
    async fn process_output(
        &mut self,
        prepared: &PreparedBuild,
        item: OutputItemContext<'_>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<PathInfo, Error> {
        let resolved = self
            .resolve_output_node(prepared, item.output_name, item.output, &item.build_output.node, known_paths)
            .await?;
        self.verify_output_hash_if_needed(&prepared.drv_name, item.output_name, item.output, &resolved)
            .await?;
        let references = resolve_references(
            &item.build_output.output_needles,
            &prepared.refscan_needles,
            &prepared.derivation,
            &prepared.sandbox_inputs,
        );
        self.persist_and_export_output(PersistSignedOutput {
            drv_path: &prepared.resolved_drv_path,
            output_name: item.output_name,
            output_path: &resolved.output_path,
            final_node: resolved.final_node,
            references,
            nar_size: resolved.final_nar_size,
            nar_sha256: resolved.final_nar_sha256,
            ca: resolved.ca,
            provenance: Some(item.artifact_provenance.clone()),
            is_root: prepared.is_root,
        })
        .await
    }

    /// Resolve the final output path, node, and NAR hash for either a
    /// CA or input-addressed output.
    async fn resolve_output_node(
        &mut self,
        prepared: &PreparedBuild,
        output_name: &str,
        output: &nix_compat::derivation::Output,
        working_node: &Node,
        known_paths: &mut DerivationRegistry,
    ) -> Result<ResolvedOutput, Error> {
        if prepared.is_ca {
            return self.compute_ca_output(prepared, output_name, working_node, known_paths).await;
        }

        let output_path = output
            .path
            .as_ref()
            .ok_or_else(|| Error::OutputNoPath {
                output: output_name.to_string(),
                drv_name: prepared.drv_name.clone(),
            })?
            .clone();
        let (final_nar_size, final_nar_sha256) = self
            .store
            .calculate_nar(working_node)
            .await
            .map_err(|error| Error::NarCalculation(error.to_string()))?;
        Ok(ResolvedOutput {
            output_path,
            final_node: working_node.clone(),
            final_nar_size,
            final_nar_sha256,
            ca: output.ca_hash.clone(),
        })
    }

    /// Verify a fixed-output hash when the output declares one.
    async fn verify_output_hash_if_needed(
        &self,
        drv_name: &str,
        output_name: &str,
        output: &nix_compat::derivation::Output,
        resolved: &ResolvedOutput,
    ) -> Result<(), Error> {
        let Some(ca_hash) = &output.ca_hash else {
            return Ok(());
        };
        verify_fod_hash(
            &crate::fod::FodHashVerification {
                drv_name,
                output_name,
                expected_ca: ca_hash,
                nar_sha256: &resolved.final_nar_sha256,
                node: &resolved.final_node,
            },
            &self.store,
        )
        .await
    }

    /// Compute the final output path and node for a CA derivation output.
    ///
    /// Performs self-reference rewriting:
    /// 1. Replace provisional path with zero marker
    /// 2. Hash the marker-replaced NAR for the content address
    /// 3. Compute the CA store path
    /// 4. Replace zero markers with the final path
    async fn compute_ca_output(
        &mut self,
        prepared: &PreparedBuild,
        output_name: &str,
        working_node: &Node,
        known_paths: &mut DerivationRegistry,
    ) -> Result<ResolvedOutput, Error> {
        let drv_path = &prepared.drv_path;
        let drv_name = prepared.drv_name.as_str();
        let derivation = &prepared.derivation;
        // 1. Get the provisional (input-addressed) path from the env.
        let provisional = derivation
            .environment
            .get(output_name)
            .map(|v| String::from_utf8_lossy(v).to_string())
            .unwrap_or_default();
        let provisional_bytes = provisional.as_bytes();
        let marker = crate::ca_plan::generate_ca_marker(output_name, provisional_bytes.len());

        // 2. Replace provisional with zero marker.
        let (marked_node, _has_self_refs) = self
            .store
            .rewrite_node(working_node, provisional_bytes, &marker)
            .await
            .map_err(|error| Error::Store(format!("rewriting provisional CA path: {error}")))?;

        // 3. Compute NAR hash of marker-replaced content (canonical form).
        let (marker_nar_size, marker_nar_sha256) = self
            .store
            .calculate_nar(&marked_node)
            .await
            .map_err(|error| Error::NarCalculation(error.to_string()))?;

        // 4. Compute CA store path from marker-replaced hash.
        let path_name = crate::ca_plan::ca_output_path_name(drv_name, output_name);
        let ca_path = crate::ca_plan::compute_ca_store_path(&path_name, marker_nar_sha256, self.store.store_dir())?;

        // 5. Replace zero markers with the final CA path (in sandbox/logical space).
        let final_abs = ca_path.to_absolute_path_with_prefix(self.store.store_dir());
        let final_bytes = final_abs.as_bytes();
        let final_node = if marker.len() == final_bytes.len() {
            let (node, _) = self
                .store
                .rewrite_node(&marked_node, &marker, final_bytes)
                .await
                .map_err(|error| Error::Store(format!("rewriting final CA path: {error}")))?;
            node
        } else {
            marked_node
        };

        let facts = self.measure_final_ca_path_info_facts(&final_node, marker_nar_size, marker_nar_sha256).await?;

        let drv_abs = drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        self.register_ca_output(&drv_abs, drv_name, output_name, &ca_path, known_paths)?;

        Ok(ResolvedOutput {
            output_path: ca_path,
            final_node,
            final_nar_size: facts.final_nar_size,
            final_nar_sha256: facts.final_nar_sha256,
            ca: Some(facts.path_identity_ca),
        })
    }

    /// Register a resolved CA output path, persist the CA mapping, and log it.
    fn register_ca_output(
        &mut self,
        drv_abs: &str,
        drv_name: &str,
        output_name: &str,
        ca_path: &StorePath<String>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<(), Error> {
        let resolved_drv_abs = known_paths
            .get_by_drv_path(drv_abs)
            .and_then(|entry| entry.resolved_drv_path.as_ref())
            .map(|path| path.to_absolute_path_with_prefix(self.store.store_dir()))
            .unwrap_or_else(|| drv_abs.to_string());
        known_paths.resolve_output(drv_abs, output_name, ca_path.clone())?;
        let final_abs = ca_path.to_absolute_path_with_prefix(self.store.store_dir());
        self.store.insert_ca_mapping(&resolved_drv_abs, output_name, &final_abs);
        let display_abs = ca_path.to_absolute_path_with_prefix(self.store.output_dir_str());
        info!(drv = %drv_name, output = %output_name, ca_path = %display_abs, "CA output path resolved");
        Ok(())
    }

    /// Build PathInfo, sign it, then delegate persistence to `BuildStore`.
    async fn persist_and_export_output(&mut self, req: PersistSignedOutput<'_>) -> Result<PathInfo, Error> {
        let PersistSignedOutput {
            drv_path,
            output_name,
            output_path,
            final_node,
            references,
            nar_size,
            nar_sha256,
            ca,
            provenance,
            is_root,
        } = req;
        // Build the PathInfo locally so we can sign it before handing
        // it to the store for persistence.
        let mut path_info = PathInfo {
            store_path: output_path.clone(),
            node: final_node.clone(),
            references,
            nar_size,
            nar_sha256,
            signatures: vec![],
            deriver: Some(path_info_deriver(drv_path)?),
            ca,
        };

        signing::sign_pathinfo_with_store_dir(&mut path_info, &self.keypair.signing_key, self.store.store_dir());

        let admitted = self
            .store
            .persist_and_export_signed_output(crunch_store::PersistOutputRequest {
                output_name,
                output_path,
                path_info,
                final_node,
                provenance,
                is_root,
                root_source: self.root_retention_source,
            })
            .await
            .map_err(|e| Error::Store(format!("{e}")));

        // The application shell owns publisher execution: drain the effect
        // plan recorded by admission and execute it, keeping typed
        // observations separate from the admitted output result.
        let plan = self.store.take_publication_effect_plan();
        if !plan.is_empty() {
            let step_count = plan.len();
            let observations = self.store.execute_publication_plan(plan).await;
            assert_eq!(observations.len(), step_count, "each publication effect must yield one observation");
        }

        admitted
    }

    /// Export the outputs of a completed goal that was requested as a root later.
    ///
    /// The outputs were persisted while the goal was a dependency. The
    /// exported PathInfo must still be the one the completed goal reported.
    pub(crate) async fn export_late_root(&mut self, outcome: &BuildOutcome) -> Result<(), Error> {
        assert!(!outcome.outputs.is_empty(), "a completed goal reports its outputs");
        for path_info in outcome.outputs.values() {
            let root_path_info = self
                .store
                .export_late_root_output(&path_info.store_path, self.root_retention_source)
                .await
                .map_err(|error| Error::Store(format!("exporting late root {}: {error}", path_info.store_path)))?;
            assert_eq!(root_path_info.store_path, path_info.store_path, "export returns the requested store path");
            if (root_path_info.nar_sha256, root_path_info.nar_size) != (path_info.nar_sha256, path_info.nar_size) {
                return Err(Error::Store(format!(
                    "late root output changed after completion: {}",
                    path_info.store_path
                )));
            }
        }
        Ok(())
    }

    async fn check_shared_action_result(
        &mut self,
        lookup: SharedActionLookup<'_>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<Option<CacheCheckHit>, Error> {
        let SharedActionLookup {
            drv_path,
            derivation,
            original_drv_path,
            action_ref,
            is_root,
        } = lookup;
        let collection = self.collect_shared_action_candidates(derivation, action_ref).await?;
        let policy_refs = policy_refs_for_admissible_modes(derivation, self.store.store_dir(), self.hermeticity_mode)
            .map_err(Error::Store)?;
        let request = StrongReuseRequest {
            action_ref: collection.action_ref.clone(),
            output_names: derivation.outputs.keys().cloned().collect(),
            policy: trust_policy_for_admissible_actions(&policy_refs, &self.trusted_keys),
        };
        let plan = plan_strong_reuse(request, collection.candidates)
            .map_err(|error| Error::CacheVerification(error.code().to_string()))?;
        let selected_source = plan
            .selected_result_ref
            .as_ref()
            .and_then(|result_ref| collection.source_by_result_ref.get(result_ref).cloned());
        let disposition = shared_action_disposition(&plan);
        let selected_result_ref = plan.selected_result_ref.clone();
        let conflict_class = plan.conflict_class.clone();
        let selected_probe = selected_result_ref
            .as_ref()
            .and_then(|result_ref| collection.probes_by_result_ref.get(result_ref).cloned());
        let transfer = selected_probe.as_ref().map(action_result_transfer_evidence).transpose()?;
        self.action_result_reports.push(discovery_runtime_report(
            collection.action_ref,
            disposition,
            plan,
            selected_source,
            transfer,
            collection.diagnostics,
        ));
        if let Some(conflict) = conflict_class {
            if drv_path != original_drv_path || derivation.outputs.values().all(|output| output.path.is_none()) {
                if let Some(report) = self.action_result_reports.last_mut() {
                    report.conflict_class = Some("ca-realisation-conflict".to_string());
                    report.diagnostics.push(format!("ca-realisation-conflict: {conflict}"));
                }
                return Ok(None);
            }
            return Err(Error::CacheVerification(format!("{conflict}: strong shared action-result reuse rejected")));
        }
        if selected_result_ref.is_none() {
            return Ok(None);
        }
        let infos = selected_probe
            .map(|probe| probe.outputs)
            .ok_or_else(|| Error::Store("selected action result has no admitted outputs".to_string()))?;
        let remote_result_source = self.root_retention_source.map(GcRootSource::for_remote_result);
        self.store
            .admit_action_result_outputs(&infos, is_root, remote_result_source)
            .await
            .map_err(|error| Error::Store(format!("admitting shared action result: {error}")))?;
        self.persist_shared_ca_mapping(drv_path, derivation, &infos);
        self.record_cached_output_paths(original_drv_path, derivation, &infos, known_paths)?;
        Ok(Some(CacheCheckHit {
            infos,
            substitutions: BTreeMap::new(),
        }))
    }

    async fn collect_shared_action_candidates(
        &self,
        derivation: &Derivation,
        action_ref: &str,
    ) -> Result<SharedActionCandidates, Error> {
        let discovery = self.action_results.discover(action_ref).await;
        let candidate_slots = discovery.lookups.iter().try_fold(0usize, |count, lookup| {
            count
                .checked_add(lookup.records.len())
                .ok_or_else(|| Error::Store("action-result candidate count overflow".to_string()))
        })?;
        let mut candidates = Vec::with_capacity(candidate_slots);
        let mut probes_by_result_ref = BTreeMap::new();
        let mut source_by_result_ref = BTreeMap::new();
        for lookup in discovery.lookups {
            for signed_record in lookup.records {
                let result_ref = signed_record.record.result_ref.clone();
                let probe = self.action_results.probe_outputs(&signed_record.record).await.ok();
                let facts = candidate_admission_facts_with_action_ref(
                    lookup.source_id.clone(),
                    lookup.source_class.clone(),
                    &signed_record,
                    derivation,
                    probe.as_ref().map(|probe| &probe.outputs),
                    self.store.store_dir(),
                    self.hermeticity_mode,
                    &self.trusted_keys,
                    action_ref,
                );
                if let Some(probe) = probe {
                    probes_by_result_ref.entry(result_ref.clone()).or_insert(probe);
                }
                source_by_result_ref
                    .entry(result_ref)
                    .or_insert((lookup.source_id.clone(), lookup.source_class.clone()));
                candidates.push(DiscoveredActionResultCandidate { signed_record, facts });
            }
        }
        Ok(SharedActionCandidates {
            action_ref: action_ref.to_owned(),
            candidates,
            probes_by_result_ref,
            source_by_result_ref,
            diagnostics: discovery.diagnostics,
        })
    }

    fn persist_shared_ca_mapping(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        infos: &BTreeMap<String, PathInfo>,
    ) {
        let is_ca = derivation.outputs.values().all(|output| output.path.is_none() && output.ca_hash.is_none());
        if !is_ca {
            return;
        }
        let drv_abs = drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        for (output_name, path_info) in infos {
            let output_abs = path_info.store_path.to_absolute_path_with_prefix(self.store.store_dir());
            self.store.insert_ca_mapping(&drv_abs, output_name, &output_abs);
        }
    }

    async fn publish_completed_action_result(
        &mut self,
        derivation: &Derivation,
        outputs: &BTreeMap<String, PathInfo>,
        is_realisation_required: bool,
        action_ref: String,
    ) -> Result<(), Error> {
        let signed = match signed_record_for_outputs_with_action_ref(
            derivation,
            outputs,
            crate::action_result::SignedRecordContext {
                store_dir: self.store.store_dir(),
                hermeticity_mode: self.hermeticity_mode,
                keypair: &self.keypair,
                action_ref,
            },
        ) {
            Ok(signed) => signed,
            Err(error) if is_realisation_required => {
                return Err(Error::CacheVerification(format!("ca-realisation-untrusted: {error}")));
            }
            Err(error) => {
                tracing::warn!(error = %error, "shared action-result record construction failed");
                return Ok(());
            }
        };
        let diagnostics = match self.action_results.publish_local(&signed).await {
            Ok(_) => Vec::new(),
            Err(error) if is_realisation_required => {
                return Err(Error::CacheVerification(format!("ca-realisation-untrusted: {error}")));
            }
            Err(error) => {
                tracing::warn!(result_ref = %signed.record.result_ref, error = %error, "shared action-result publication failed");
                vec![error]
            }
        };
        self.action_result_reports.push(publication_runtime_report(
            signed.record.action_ref,
            signed.record.result_ref,
            diagnostics,
        ));
        Ok(())
    }

    fn verify_single_path_info_signature(
        &self,
        drv_path: &StorePath<String>,
        output_name: &str,
        path_info: &PathInfo,
    ) -> bool {
        assert!(!output_name.is_empty(), "output name must not be empty");
        if self.trust_unsigned {
            return true;
        }
        if self.store.is_overlay_composed() {
            return true;
        }
        let result =
            signing::verify_pathinfo_signatures_with_store_dir(path_info, &self.trusted_keys, self.store.store_dir());
        if !result.is_trusted() {
            if result.total_sigs == 0 {
                tracing::warn!(
                    drv = %drv_path.name(),
                    output = %output_name,
                    "cache hit rejected: unsigned PathInfo (run `crunch store sign --all` to fix)"
                );
            } else {
                tracing::warn!(
                    drv = %drv_path.name(),
                    output = %output_name,
                    untrusted = ?result.untrusted_names,
                    "cache hit rejected: no trusted signature"
                );
            }
            return false;
        }
        true
    }

    async fn check_cache_all_outputs(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        is_root: bool,
    ) -> Result<Option<CacheCheckHit>, Error> {
        assert!(!derivation.outputs.is_empty(), "derivation must declare at least one output");
        let cached = self.store.check_cache(drv_path, derivation, is_root, self.root_retention_source).await.map_err(
            |error| match error {
                crunch_store::Error::Cache(message) => Error::CacheVerification(message),
                other => Error::Store(format!("{other}")),
            },
        )?;

        let Some(cached_infos) = cached else {
            return Ok(None);
        };
        let infos: BTreeMap<String, PathInfo> = cached_infos.into_iter().collect();
        let substitutions = infos
            .iter()
            .filter_map(|(output_name, path_info)| {
                self.store
                    .take_output_substitution_report(&path_info.store_path)
                    .map(|report| (output_name.clone(), report))
            })
            .collect::<BTreeMap<_, _>>();

        for (output_name, path_info) in &infos {
            if !self.verify_single_path_info_signature(drv_path, output_name, path_info) {
                return Ok(None);
            }
        }
        Ok(Some(CacheCheckHit { infos, substitutions }))
    }

    async fn check_cache_projected_siblings(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        initial_outputs: &BTreeSet<String>,
    ) -> Result<Option<CacheCheckHit>, Error> {
        assert!(!derivation.outputs.is_empty(), "derivation must declare at least one output");
        assert!(!initial_outputs.is_empty(), "projected cache check requires at least one output");
        let mut pending_outputs = initial_outputs.clone();
        let mut checked_outputs = BTreeSet::new();
        let mut infos = BTreeMap::new();
        let mut substitutions = BTreeMap::new();

        for _ in 0..derivation.outputs.len() {
            if pending_outputs.is_empty() {
                break;
            }
            let projected = projected_derivation_for_outputs(derivation, &pending_outputs);
            let cached =
                self.store.check_cache(drv_path, &projected, false, None).await.map_err(|error| match error {
                    crunch_store::Error::Cache(message) => Error::CacheVerification(message),
                    other => Error::Store(format!("{other}")),
                })?;
            let Some(cached_infos) = cached else {
                return Ok(None);
            };

            let mut batch_substitution_by_output: BTreeMap<String, OutputSubstitutionReport> = cached_infos
                .iter()
                .filter_map(|(output_name, path_info)| {
                    self.store
                        .take_output_substitution_report(&path_info.store_path)
                        .map(|report| (output_name.clone(), report))
                })
                .collect();

            let mut newly_added = Vec::with_capacity(cached_infos.len());
            for (output_name, path_info) in cached_infos {
                if infos.len() >= derivation.outputs.len() {
                    return Err(Error::Store("cached output count exceeds derivation outputs".to_string()));
                }
                if !self.verify_single_path_info_signature(drv_path, &output_name, &path_info) {
                    return Ok(None);
                }
                if let Some(substitution_record) = batch_substitution_by_output.remove(&output_name)
                    && substitutions.len() < derivation.outputs.len()
                {
                    substitutions.insert(output_name.clone(), substitution_record);
                }
                checked_outputs.insert(output_name.clone());
                newly_added.push(path_info.clone());
                infos.insert(output_name, path_info);
            }

            let mut next_pending = BTreeSet::new();
            for path_info in &newly_added {
                for ref_path in &path_info.references {
                    if let Some(sibling_name) = sibling_output_name_for_path(derivation, ref_path)
                        && !checked_outputs.contains(sibling_name)
                    {
                        next_pending.insert(sibling_name.to_string());
                    }
                }
            }
            pending_outputs = next_pending;
        }

        debug_assert!(pending_outputs.is_empty(), "sibling fixed-point must converge");
        Ok(Some(CacheCheckHit { infos, substitutions }))
    }

    async fn can_allow_host_input_source_member(
        &mut self,
        derivation: &Derivation,
        member: &StorePath<String>,
    ) -> Result<bool, Error> {
        assert!(!member.name().is_empty(), "closure member name must not be empty");
        if self.hermeticity_mode.is_strict() {
            return Ok(false);
        }
        if self.forbid_host_store_fallback {
            return Ok(false);
        }
        if !derivation.input_sources.contains(member) {
            return Ok(false);
        }
        if self.preferred_source_host_path(member).exists() {
            return Ok(true);
        }
        let cached_node = self
            .store
            .cached_node_for_path(member)
            .await
            .map_err(|error| Error::Store(format!("checking cached source member {member}: {error}")))?;
        Ok(cached_node.is_some())
    }

    async fn verify_runtime_closure_member(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        member: &StorePath<String>,
        hit: &mut CacheCheckHit,
    ) -> Result<bool, Error> {
        assert!(!member.name().is_empty(), "runtime closure member must have a name");
        let probe_drv = single_output_probe_derivation(derivation, member.clone());
        let cached = self.store.check_cache(drv_path, &probe_drv, false, None).await.map_err(|error| match error {
            crunch_store::Error::Cache(message) => Error::CacheVerification(message),
            other => Error::Store(format!("{other}")),
        })?;
        let substitution_record = self.store.take_output_substitution_report(member);
        let Some(mut map) = cached else {
            return self.can_allow_host_input_source_member(derivation, member).await;
        };
        let Some(member_pi) = map.remove("out") else {
            return Ok(false);
        };
        if !self.verify_single_path_info_signature(drv_path, "closure-ref", &member_pi) {
            return Ok(false);
        }
        if let Some(sibling_name) = sibling_output_name_for_path(derivation, member)
            && !hit.infos.contains_key(sibling_name)
        {
            if let Some(record) = substitution_record {
                hit.substitutions.insert(sibling_name.to_string(), record);
            }
            hit.infos.insert(sibling_name.to_string(), member_pi);
        }
        Ok(true)
    }

    async fn verify_projected_runtime_closure(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        hit: &mut CacheCheckHit,
    ) -> Result<bool, Error> {
        assert!(!hit.infos.is_empty(), "cache hit must contain at least one output");
        let checked_paths: BTreeSet<StorePath<String>> =
            hit.infos.values().map(|path_info| path_info.store_path.clone()).collect();
        let has_external_ref = hit
            .infos
            .values()
            .any(|path_info| path_info.references.iter().any(|reference| !checked_paths.contains(reference)));
        if !has_external_ref {
            return Ok(true);
        }

        let mut verified_members = checked_paths;
        let root_paths: Vec<StorePath<String>> =
            hit.infos.values().map(|path_info| path_info.store_path.clone()).collect();
        for root_path in root_paths {
            let closure = match self.store.resolve_closure(&root_path, self.closure_fallback_mode()).await {
                Ok(closure) => closure,
                Err(crunch_store::Error::MissingClosureFacts { .. }) => return Ok(false),
                Err(other) => return Err(Error::Store(format!("resolving cached runtime closure: {other}"))),
            };
            self.hermeticity_audit_events
                .extend(closure.audit_events.into_iter().map(HermeticityAuditEvent::from));
            for member in closure.paths {
                if !verified_members.insert(member.clone()) {
                    continue;
                }
                let is_member_valid = self.verify_runtime_closure_member(drv_path, derivation, &member, hit).await?;
                if !is_member_valid {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    async fn export_verified_cache_hit_roots(
        &mut self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        hit: &CacheCheckHit,
        is_remote_root_forced: bool,
    ) -> Result<(), Error> {
        assert!(!hit.infos.is_empty(), "cache hit must contain at least one output to export");
        for (output_name, path_info) in &hit.infos {
            let root_source = if is_remote_root_forced || hit.substitutions.contains_key(output_name) {
                self.root_retention_source.map(GcRootSource::for_remote_result)
            } else {
                self.root_retention_source
            };
            let materialized_path_info = if self.store.is_overlay_composed() {
                let materialize_derivation = single_output_probe_derivation(derivation, path_info.store_path.clone());
                let cached =
                    self.store.check_cache(drv_path, &materialize_derivation, true, root_source).await.map_err(
                        |error| {
                            Error::Store(format!("exporting overlay cached root {}: {error}", path_info.store_path))
                        },
                    )?;
                drop(self.store.take_output_substitution_report(&path_info.store_path));
                cached.and_then(|mut map| map.remove("out")).ok_or_else(|| {
                    Error::Store(format!("verified cached root vanished before export: {}", path_info.store_path))
                })?
            } else {
                self.store
                    .export_late_root_output(&path_info.store_path, root_source)
                    .await
                    .map_err(|error| Error::Store(format!("exporting cached root {}: {error}", path_info.store_path)))?
            };
            if (materialized_path_info.nar_sha256, materialized_path_info.nar_size)
                != (path_info.nar_sha256, path_info.nar_size)
            {
                return Err(Error::Store(format!(
                    "cached root output changed during verification: {}",
                    path_info.store_path
                )));
            }
        }
        Ok(())
    }

    /// Check cache: every demanded output (plus transitive sibling and runtime
    /// closure dependencies on demand-projection-eligible lanes) must have
    /// trusted PathInfo and complete content.
    /// CA mappings are hints only; a signed action result must authorize reuse.
    #[tracing::instrument(skip_all, name = "crunch_build.orchestrate.check_cache")]
    async fn check_cache(&mut self, request: CacheCheckRequest<'_>) -> Result<Option<CacheCheckHit>, Error> {
        self.store.set_remote_admission_trust(self.trusted_keys.clone(), self.trust_unsigned);
        if !request.is_demand_projection_eligible {
            return self.check_cache_all_outputs(request.drv_path, request.derivation, request.is_root).await;
        }
        let initial_outputs = match request.demanded_outputs {
            Some(demanded) => demanded.clone(),
            None => request.derivation.outputs.keys().cloned().collect(),
        };
        let Some(mut hit) =
            self.check_cache_projected_siblings(request.drv_path, request.derivation, &initial_outputs).await?
        else {
            return Ok(None);
        };
        let is_closure_complete =
            self.verify_projected_runtime_closure(request.drv_path, request.derivation, &mut hit).await?;
        if !is_closure_complete {
            return Ok(None);
        }
        if request.is_root {
            self.export_verified_cache_hit_roots(request.drv_path, request.derivation, &hit, false).await?;
        }
        Ok(Some(hit))
    }

    fn downgrade_preflight_action_result_report(&mut self, prior_action_results_count: usize) {
        let Some(report) = self.action_result_reports.get_mut(prior_action_results_count) else {
            return;
        };
        report.disposition = ACTION_RESULT_DISPOSITION_MISS.to_string();
        report.selected_result_ref = None;
        report.diagnostics.push("preflight-runtime-closure-incomplete".to_string());
    }

    /// Authenticate and materialize a preflight-eligible root and its runtime
    /// closure before expanding build-only dependencies.
    pub(crate) async fn preflight_cached_root(
        &mut self,
        input: PreflightRootInput<'_>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<Option<BuildOutcome>, Error> {
        let PreflightRootInput {
            drv_path,
            derivation,
            demanded_outputs,
            cancellation,
        } = input;
        let drv_name = drv_path.name().to_string();
        assert!(!drv_name.is_empty(), "preflight derivation name must not be empty");
        assert!(!derivation.outputs.is_empty(), "preflight derivation must declare outputs");
        validate_demanded_outputs(&drv_name, derivation.as_ref(), demanded_outputs)?;
        if is_preflight_cancelled(cancellation) {
            return Ok(None);
        }

        self.store.set_remote_admission_trust(self.trusted_keys.clone(), self.trust_unsigned);
        let action_ref = action_ref_for_derivation(derivation.as_ref(), self.store.store_dir());
        let prior_action_results_count = self.action_result_reports.len();
        if let Some(mut shared_hit) = self
            .check_shared_action_result(
                SharedActionLookup {
                    drv_path,
                    derivation: derivation.as_ref(),
                    original_drv_path: drv_path,
                    action_ref: &action_ref,
                    is_root: false,
                },
                known_paths,
            )
            .await?
        {
            if self.verify_projected_runtime_closure(drv_path, derivation.as_ref(), &mut shared_hit).await? {
                if is_preflight_cancelled(cancellation) {
                    return Ok(None);
                }
                self.export_verified_cache_hit_roots(drv_path, derivation.as_ref(), &shared_hit, true).await?;
                return Ok(Some(BuildOutcome {
                    drv_path: drv_path.clone(),
                    outputs: shared_hit.infos,
                    substitutions: shared_hit.substitutions,
                    cached: true,
                    log: None,
                    sandbox_timing: None,
                }));
            }
            self.downgrade_preflight_action_result_report(prior_action_results_count);
        }

        if is_preflight_cancelled(cancellation) {
            return Ok(None);
        }
        let Some(cached_hit) = self
            .check_cache(CacheCheckRequest {
                drv_path,
                derivation: derivation.as_ref(),
                is_root: false,
                is_demand_projection_eligible: true,
                demanded_outputs,
            })
            .await?
        else {
            return Ok(None);
        };
        if is_preflight_cancelled(cancellation) {
            return Ok(None);
        }
        self.export_verified_cache_hit_roots(drv_path, derivation.as_ref(), &cached_hit, false).await?;
        self.record_cached_output_paths(drv_path, derivation.as_ref(), &cached_hit.infos, known_paths)?;
        Ok(Some(BuildOutcome {
            drv_path: drv_path.clone(),
            outputs: cached_hit.infos,
            substitutions: cached_hit.substitutions,
            cached: true,
            log: None,
            sandbox_timing: None,
        }))
    }

    fn record_cached_output_paths(
        &self,
        drv_path: &StorePath<String>,
        derivation: &Derivation,
        infos: &BTreeMap<String, PathInfo>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<(), Error> {
        let is_ca = derivation.outputs.values().all(|output| output.path.is_none() && output.ca_hash.is_none());
        if !is_ca {
            return Ok(());
        }

        let drv_abs = drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        for (output_name, path_info) in infos {
            known_paths.resolve_output(&drv_abs, output_name, path_info.store_path.clone())?;
        }
        Ok(())
    }

    /// Collect build-input provenance for native attestations.
    pub(crate) fn build_artifact_provenance(
        &self,
        derivation: &Derivation,
        original_drv_path: &StorePath<String>,
        bound_input_paths: &[StorePath<String>],
        known_paths: &DerivationRegistry,
    ) -> Result<ArtifactProvenance, Error> {
        let declared_inputs = collect_input_paths(derivation, known_paths)?;
        let drv_abs = original_drv_path.to_absolute_path_with_prefix(self.store.store_dir());
        let original_entry = known_paths.get_by_drv_path(&drv_abs).ok_or_else(|| Error::DerivationNotFound {
            path: original_drv_path.clone(),
        })?;
        let claims = original_entry.provenance_claims.clone();
        let mut input_sources = Vec::with_capacity(declared_inputs.len());
        let mut input_artifacts = Vec::with_capacity(declared_inputs.len());

        for input_path in declared_inputs {
            if original_entry.derivation.input_sources.contains(&input_path) && !bound_input_paths.contains(&input_path)
            {
                input_sources.push(input_path);
                continue;
            }
            input_artifacts.push(input_path);
        }
        if !bound_input_paths.is_empty() {
            input_artifacts.extend_from_slice(bound_input_paths);
            input_artifacts.sort_unstable();
            input_artifacts.dedup();
        }

        Ok(ArtifactProvenance {
            claims,
            input_sources,
            input_artifacts,
            store_layer: StoreLayer::Overlay,
        })
    }

    /// Resolve a store path to its validated host filesystem location.
    ///
    /// Searches in deterministic order:
    /// 1. Active physical `--store` (`self.store.output_dir_str()`).
    /// 2. Configured `--base-store` overlay store directories (`self.base_store_dirs`).
    /// 3. Host logical `store_prefix` (`self.store.store_dir()`, e.g. `/mantle/store` or
    ///    `/nix/store` in `--nix-compat` mode), unless `self.forbid_host_store_fallback` is set.
    ///
    /// Every probed candidate is validated for strict containment under its store root
    /// (rejecting traversal, paths outside the prefix, and escaping symlinks) before
    /// being ingested into castore and mounted read-only into the sandbox.
    fn resolve_host_path(&self, path: &StorePath<String>, is_source: bool) -> Result<PathBuf, Error> {
        assert!(!path.name().is_empty(), "store path name must not be empty");
        assert!(path.to_string().contains('-'), "store path text must include a digest/name separator");

        let physical_root = Path::new(self.store.output_dir_str());
        if let Some(found) = probe_store_root_entry(physical_root, path)? {
            return Ok(found);
        }

        for base_dir in &self.base_store_dirs {
            if let Some(found) = probe_store_root_entry(base_dir, path)? {
                return Ok(found);
            }
        }

        if !self.forbid_host_store_fallback {
            let logical_root = Path::new(self.store.store_dir());
            if let Some(found) = probe_store_root_entry(logical_root, path)? {
                return Ok(found);
            }
            if is_source {
                return Ok(PathBuf::from(path.to_absolute_path_with_prefix(self.store.store_dir())));
            }
        }

        Ok(PathBuf::from(path.to_absolute_path_with_prefix(self.store.output_dir_str())))
    }

    /// Make sure we have castore nodes for inputs that exist on disk
    /// (needed for passing as sandbox inputs to downstream builds).
    async fn ensure_input_nodes(&mut self, derivation: &Derivation) -> Result<(), Error> {
        for output in derivation.outputs.values() {
            let Some(path) = &output.path else {
                continue;
            };
            let abs = PathBuf::from(path.to_absolute_path_with_prefix(self.store.output_dir_str()));
            let _ = self.cached_or_ingested_node_for_path(path, &abs).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io::Read as _;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering as AtomicOrdering;
    use std::thread::JoinHandle;

    use async_trait::async_trait;
    use futures::stream::StreamExt;
    use nix_compat::derivation::Output;
    use nix_compat::store_path::StorePath;
    use snix_build::buildservice::BuildOutput;
    use snix_build::buildservice::BuildRequest;
    use snix_build::buildservice::BuildResult;
    use snix_castore::SymlinkTarget;
    use snix_castore::blobservice::BlobService;
    use snix_castore::blobservice::MemoryBlobService;
    use snix_castore::directoryservice::RedbDirectoryService;
    use snix_castore::directoryservice::RedbDirectoryServiceConfig;
    use snix_store::pathinfoservice::LruPathInfoService;
    use snix_store::pathinfoservice::PathInfoService;
    use snix_store::pathinfoservice::{self};
    use tokio::io::AsyncWriteExt;

    use super::*;

    const DERIVER_DIGEST_BYTE: u8 = 7;

    #[test]
    fn path_info_deriver_uses_suffix_free_internal_identity() {
        let drv_path = StorePath::from_name_and_digest_fixed(
            "example-package.drv",
            [DERIVER_DIGEST_BYTE; nix_compat::store_path::DIGEST_SIZE],
        )
        .unwrap();
        let deriver = path_info_deriver(&drv_path).unwrap();

        assert_eq!(deriver.name(), "example-package");
        assert_eq!(deriver.digest(), drv_path.digest());
    }

    #[test]
    fn path_info_deriver_removes_only_the_outer_suffix() {
        let drv_path = StorePath::from_name_and_digest_fixed(
            "dynamic-package.drv.drv",
            [DERIVER_DIGEST_BYTE; nix_compat::store_path::DIGEST_SIZE],
        )
        .unwrap();
        let deriver = path_info_deriver(&drv_path).unwrap();

        assert_eq!(deriver.name(), "dynamic-package.drv");
        assert_eq!(deriver.digest(), drv_path.digest());
    }

    #[test]
    fn path_info_deriver_rejects_empty_name_after_suffix_removal() {
        let drv_path = StorePath::from_name_and_digest_fixed(
            DERIVATION_SUFFIX,
            [DERIVER_DIGEST_BYTE; nix_compat::store_path::DIGEST_SIZE],
        )
        .unwrap();
        let error = path_info_deriver(&drv_path).unwrap_err();

        assert!(error.to_string().contains("deriver name is empty"));
        assert_eq!(drv_path.name(), DERIVATION_SUFFIX);
    }

    fn tmp_ds() -> RedbDirectoryService {
        RedbDirectoryService::new_temporary("test".to_string(), RedbDirectoryServiceConfig::default()).unwrap()
    }

    fn test_fetch_build_service(
        blob_service: MemoryBlobService,
        directory_service: RedbDirectoryService,
    ) -> crate::fetch_build_service::FetchBuildService {
        let parts = crate::test_support::pipeline_store_parts(blob_service, directory_service);
        crate::fetch_build_service::FetchBuildService::new(parts.build_service_store)
    }

    /// Write bytes into the blob service and return the resulting
    /// Node::File. Used by cache tests to populate the castore so
    /// that `castore_has_content` finds the blob.
    async fn put_blob(bs: &MemoryBlobService, content: &[u8]) -> Node {
        let mut writer = BlobService::open_write(bs).await;
        writer.write_all(content).await.unwrap();
        let digest = writer.close().await.unwrap();
        Node::File {
            digest,
            size: content.len() as u64,
            executable: false,
        }
    }

    fn test_pis() -> LruPathInfoService {
        LruPathInfoService::with_capacity("test".to_string(), std::num::NonZeroUsize::new(128).unwrap())
    }

    fn test_keypair() -> crate::signing::KeyPair {
        crate::signing::load_keypair(
            "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
        ).unwrap()
    }

    fn test_trusted_keys() -> Vec<nix_compat::narinfo::VerifyingKey> {
        crate::signing::build_trusted_keys(&test_keypair(), None)
    }

    async fn assert_builder_path_info_archive_round_trip(source: &crunch_store::StoreHandle, path_info: &PathInfo) {
        assert!(!path_info.signatures.is_empty());
        assert!(path_info.ca.is_some());
        let mut archive = Vec::new();
        let export_report = crunch_store::export_store_archive(
            source,
            std::slice::from_ref(path_info),
            &mut archive,
            &crunch_store::ArchiveExportOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let destination = crunch_store::StoreHandle::from_services_with_store_dir(
            crunch_store::StoreBackend::Snix,
            crunch_store::StoreHandleServices {
                blob_service: Arc::new(MemoryBlobService::default()),
                directory_service: Arc::new(tmp_ds()),
                pathinfo_service: Arc::new(test_pis()),
                remote_pathinfo: None,
                state_dir: destination_root.path().join("state"),
                output_dir_str: destination_root.path().join("store").to_string_lossy().into_owned(),
                publishers: Vec::new(),
            },
            nix_compat::store_path::STORE_DIR.to_string(),
        )
        .unwrap();
        let mut reader = std::io::Cursor::new(archive);
        let import_report =
            crunch_store::import_store_archive(&destination, &mut reader, &crunch_store::ArchiveImportOptions {
                trust_unsigned: false,
                trusted_public_keys: test_trusted_keys(),
                materialize: false,
            })
            .await
            .unwrap();
        let persisted = destination.pathinfo_service().get(*path_info.store_path.digest()).await.unwrap().unwrap();

        assert_eq!(export_report.exported_count, 1);
        assert_eq!(import_report.imported_count, 1);
        assert_eq!(persisted, *path_info);
    }

    const STATIC_HTTP_READ_CAPACITY_BYTES: usize = 16_384;
    const STATIC_HTTP_MAX_FILES: usize = 64;
    const STATIC_HTTP_POLL_MS: u64 = 5;

    struct StaticHttpServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<String>>>,
        thread: Option<JoinHandle<()>>,
    }

    impl StaticHttpServer {
        fn start(files: BTreeMap<String, Vec<u8>>) -> Self {
            assert!(!files.is_empty());
            assert!(files.len() <= STATIC_HTTP_MAX_FILES);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let thread_stop = stop.clone();
            let thread_requests = requests.clone();
            let thread = std::thread::spawn(move || {
                while !thread_stop.load(AtomicOrdering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => serve_static_http_request(stream, &files, &thread_requests),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(STATIC_HTTP_POLL_MS));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base_url: format!("http://{address}"),
                stop,
                requests,
                thread: Some(thread),
            }
        }
    }

    impl Drop for StaticHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, AtomicOrdering::SeqCst);
            let _ = TcpStream::connect(self.base_url.trim_start_matches("http://"));
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
        }
    }

    fn serve_static_http_request(
        mut stream: TcpStream,
        files: &BTreeMap<String, Vec<u8>>,
        requests: &Arc<Mutex<Vec<String>>>,
    ) {
        let mut request = [0u8; STATIC_HTTP_READ_CAPACITY_BYTES];
        let bytes_read = stream.read(&mut request).unwrap_or(0);
        let request_text = String::from_utf8_lossy(&request[..bytes_read]);
        let path = request_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_string();
        requests.lock().unwrap().push(path.clone());
        let (status, body) =
            files.get(&path).map(|body| ("200 OK", body.as_slice())).unwrap_or(("404 Not Found", b"missing"));
        let response = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        stream.write_all(response.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
    }

    fn collect_static_http_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            for entry in std::fs::read_dir(&path).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                    continue;
                }
                let relative = entry.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                files.insert(format!("/{relative}"), std::fs::read(entry.path()).unwrap());
                assert!(files.len() <= STATIC_HTTP_MAX_FILES);
            }
        }
        files
    }

    fn sign_with_test_key(path_info: &mut PathInfo) {
        let keypair = test_keypair();
        crate::signing::sign_pathinfo(path_info, &keypair.signing_key);
    }

    fn corrupt_signature_bytes(path_info: &mut PathInfo) {
        use nix_compat::narinfo::Signature;

        assert!(!path_info.signatures.is_empty(), "signature must exist before corruption");
        let bad_bytes = [0u8; 64];
        let bad_sig_str = format!("{}:{}", path_info.signatures[0].name(), data_encoding::BASE64.encode(&bad_bytes),);
        path_info.signatures[0] = Signature::<String>::parse(&bad_sig_str).unwrap();
    }

    /// A mock BuildService that records requests and returns a synthetic
    /// output node for each requested output.
    struct MockBuildService {
        calls: Arc<Mutex<Vec<Vec<String>>>>,
        blob_service: MemoryBlobService,
    }

    impl MockBuildService {
        fn new(blob_service: MemoryBlobService) -> (Self, Arc<Mutex<Vec<Vec<String>>>>) {
            let calls = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    calls: calls.clone(),
                    blob_service,
                },
                calls,
            )
        }
    }

    #[async_trait]
    impl BuildService for MockBuildService {
        async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
            self.calls.lock().unwrap().push(request.command_args.clone());

            let mut writer = BlobService::open_write(&self.blob_service).await;
            writer.write_all(b"mock output").await.unwrap();
            let digest = writer.close().await.unwrap();

            let outputs: Vec<BuildOutput> = request
                .outputs
                .iter()
                .map(|_| BuildOutput {
                    node: Node::File {
                        digest,
                        size: 11,
                        executable: false,
                    },
                    output_needles: BTreeSet::new(),
                })
                .collect();

            Ok(BuildResult {
                outputs,
                log: None,
                timing: None,
            })
        }
    }

    struct OutputPathEchoBuildService {
        blob_service: MemoryBlobService,
        output_names: Vec<String>,
    }

    #[async_trait]
    impl BuildService for OutputPathEchoBuildService {
        async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
            assert!(!self.output_names.is_empty());
            assert_eq!(request.outputs.len(), self.output_names.len());
            let mut output_names = self.output_names.clone();
            output_names.sort();
            let mut outputs = Vec::with_capacity(output_names.len());
            for output_name in output_names {
                let output_value = request
                    .environment_vars
                    .iter()
                    .find(|variable| variable.key == output_name)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("missing {output_name} environment"),
                        )
                    })?
                    .value
                    .clone();
                let mut writer = BlobService::open_write(&self.blob_service).await;
                writer.write_all(&output_value).await?;
                let digest = writer.close().await?;
                outputs.push(BuildOutput {
                    node: Node::File {
                        digest,
                        size: u64::try_from(output_value.len()).map_err(std::io::Error::other)?,
                        executable: false,
                    },
                    output_needles: BTreeSet::new(),
                });
            }
            Ok(BuildResult {
                outputs,
                log: None,
                timing: None,
            })
        }
    }

    struct ErrorBuildService;

    #[async_trait]
    impl BuildService for ErrorBuildService {
        async fn do_build(&self, _request: BuildRequest) -> std::io::Result<BuildResult> {
            Err(std::io::Error::other("controlled executor failure"))
        }
    }

    #[derive(Default, Clone)]
    struct CountingPathInfoService {
        entries: Arc<Mutex<HashMap<[u8; 20], PathInfo>>>,
        get_counts: Arc<Mutex<HashMap<[u8; 20], u32>>>,
    }

    impl CountingPathInfoService {
        fn insert(&self, path_info: PathInfo) {
            self.entries.lock().unwrap().insert(*path_info.store_path.digest(), path_info);
        }

        fn get_count(&self, path: &StorePath<String>) -> u32 {
            self.get_counts.lock().unwrap().get(path.digest()).copied().unwrap_or(0)
        }
    }

    #[async_trait]
    impl PathInfoService for CountingPathInfoService {
        async fn get(&self, digest: [u8; 20]) -> Result<Option<PathInfo>, pathinfoservice::Error> {
            let mut counts = self.get_counts.lock().unwrap();
            let next_count = counts.get(&digest).copied().unwrap_or(0).saturating_add(1);
            counts.insert(digest, next_count);
            drop(counts);
            Ok(self.entries.lock().unwrap().get(&digest).cloned())
        }

        async fn put(&self, path_info: PathInfo) -> Result<PathInfo, pathinfoservice::Error> {
            self.entries.lock().unwrap().insert(*path_info.store_path.digest(), path_info.clone());
            Ok(path_info)
        }

        fn list(&self) -> futures::stream::BoxStream<'static, Result<PathInfo, pathinfoservice::Error>> {
            let entries: Vec<_> = self.entries.lock().unwrap().values().cloned().collect();
            futures::stream::iter(entries.into_iter().map(Ok)).boxed()
        }
    }

    fn make_source_path(name: &str, digest_byte: u8) -> StorePath<String> {
        StorePath::from_name_and_digest_fixed(name, [digest_byte; 20]).unwrap()
    }

    fn make_source_path_info(path: &StorePath<String>, references: Vec<StorePath<String>>) -> PathInfo {
        PathInfo {
            store_path: path.clone(),
            node: Node::Symlink {
                target: SymlinkTarget::try_from("source-target").unwrap(),
            },
            references,
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: None,
            ca: None,
        }
    }

    #[test]
    fn build_outcome_outputs_iterate_by_output_name() {
        const Z_OUTPUT_DIGEST_BYTE: u8 = 1;
        const A_OUTPUT_DIGEST_BYTE: u8 = 2;
        const M_OUTPUT_DIGEST_BYTE: u8 = 3;
        const DRV_DIGEST_BYTE: u8 = 4;
        let mut outputs = BTreeMap::new();
        let z_path = make_source_path("z-output", Z_OUTPUT_DIGEST_BYTE);
        let a_path = make_source_path("a-output", A_OUTPUT_DIGEST_BYTE);
        let m_path = make_source_path("m-output", M_OUTPUT_DIGEST_BYTE);
        outputs.insert("zzz".to_string(), make_source_path_info(&z_path, vec![]));
        outputs.insert("aaa".to_string(), make_source_path_info(&a_path, vec![]));
        outputs.insert("mid".to_string(), make_source_path_info(&m_path, vec![]));

        let outcome = BuildOutcome {
            drv_path: make_source_path("drv", DRV_DIGEST_BYTE),
            outputs,
            substitutions: BTreeMap::new(),
            cached: false,
            log: None,
            sandbox_timing: None,
        };
        let output_names: Vec<&str> = outcome.outputs.keys().map(String::as_str).collect();
        let insertion_order = vec!["zzz", "aaa", "mid"];
        let sorted_order = vec!["aaa", "mid", "zzz"];

        assert_eq!(output_names, sorted_order);
        assert_ne!(output_names, insertion_order);
    }

    /// Build a nix_compat::Derivation, compute paths, register in DerivationRegistry.
    fn build_and_register(
        name: &str,
        input_drvs: &[(StorePath<String>, &str)],
        kp: &mut crate::registry::DerivationRegistry,
    ) -> (StorePath<String>, Derivation) {
        build_and_register_with_workspace(name, input_drvs, kp, None)
    }

    fn build_and_register_with_workspace(
        name: &str,
        input_drvs: &[(StorePath<String>, &str)],
        kp: &mut crate::registry::DerivationRegistry,
        workspace_policy_json: Option<String>,
    ) -> (StorePath<String>, Derivation) {
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), nix_compat::derivation::Output {
            path: None,
            ca_hash: None,
        });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), name.into());
        environment.insert("system".to_string(), "x86_64-linux".into());
        environment.insert("builder".to_string(), "/bin/sh".into());
        environment.insert("out".to_string(), "".into());
        if let Some(policy) = workspace_policy_json {
            environment.insert(crate::build_request::WORKSPACE_POLICY_ENV.to_string(), policy.into());
        }

        let mut input_derivations = BTreeMap::new();
        for (dp, on) in input_drvs {
            input_derivations.entry(dp.clone()).or_insert_with(BTreeSet::new).insert(on.to_string());
        }

        let mut drv = Derivation {
            arguments: vec!["-c".into(), format!("echo {name} > $out")],
            builder: "/bin/sh".to_string(),
            environment,
            input_derivations,
            input_sources: BTreeSet::new(),
            outputs,
            system: "x86_64-linux".to_string(),
        };

        let hdm = drv.hash_derivation_modulo(|parent_path| {
            kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
        });
        drv.calculate_output_paths(name, &hdm).unwrap();
        let drv_path = drv.calculate_derivation_path(name).unwrap();

        let mut fake_hash = [0u8; 32];
        for (i, b) in name.bytes().enumerate().take(32) {
            fake_hash[i] = b;
        }
        kp.insert(drv_path.clone(), hdm, drv.clone(), false, None);

        (drv_path, drv)
    }

    #[test]
    fn realized_plan_root_is_artifact_provenance_not_source_provenance() {
        let blobs = MemoryBlobService::default();
        let (service, _calls) = MockBuildService::new(blobs.clone());
        let store = tempfile::tempdir().unwrap();
        let builder = Builder::new(
            blobs,
            tmp_ds(),
            service,
            CountingPathInfoService::default(),
            store.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut known_paths = DerivationRegistry::default();
        let (_, consumer) = build_and_register("bound-root-provenance", &[], &mut known_paths);
        let root_output = make_source_path("realized-plan-root", 62);

        let original_drv_path = consumer
            .calculate_derivation_path_with_store_dir("bound-root-provenance", builder.store.store_dir())
            .unwrap();
        let provenance = builder
            .build_artifact_provenance(&consumer, &original_drv_path, std::slice::from_ref(&root_output), &known_paths)
            .unwrap();
        assert_eq!(provenance.input_artifacts, vec![root_output]);
        assert!(provenance.input_sources.is_empty());
    }

    #[test]
    fn ca_resolved_parent_still_attests_as_artifact() {
        let blobs = MemoryBlobService::default();
        let (service, _calls) = MockBuildService::new(blobs.clone());
        let store = tempfile::tempdir().unwrap();
        let builder = Builder::new(
            blobs,
            tmp_ds(),
            service,
            CountingPathInfoService::default(),
            store.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut known_paths = DerivationRegistry::default();
        let (parent, _) = build_and_register("provenance-parent", &[], &mut known_paths);
        let (consumer_path, mut resolved) =
            build_and_register("provenance-consumer", &[(parent.clone(), "out")], &mut known_paths);
        let parent_output = known_paths.get_output_path(&parent.to_absolute_path(), "out").unwrap();
        resolved.input_derivations.clear();
        resolved.input_sources.insert(parent_output.clone());

        let provenance = builder.build_artifact_provenance(&resolved, &consumer_path, &[], &known_paths).unwrap();
        assert!(provenance.input_sources.is_empty());
        assert_eq!(provenance.input_artifacts, vec![parent_output]);
    }

    #[test]
    fn plan_root_binding_mapping_distinguishes_strong_reuse_identity() {
        let mut known_paths = DerivationRegistry::default();
        let (_, mut execution) = build_and_register("binding-action-identity", &[], &mut known_paths);
        execution
            .environment
            .insert("__MANTLE_RESOLVED_PLAN_OUTPUT_IDENTITY".to_owned(), bstr::BString::from("first user value"));
        let first_root = make_source_path("first-root", 64);
        let second_root = make_source_path("second-root", 65);
        execution.input_sources.extend([first_root.clone(), second_root.clone()]);
        let first = vec![
            ("first".to_owned(), first_root.clone()),
            ("second".to_owned(), second_root.clone()),
        ];
        let reordered = vec![first[1].clone(), first[0].clone()];
        let swapped = vec![("first".to_owned(), second_root), ("second".to_owned(), first_root)];
        let first_ref = action_ref_for_bound_roots(&execution, &first, known_paths.store_dir()).unwrap();
        let same_ref = action_ref_for_bound_roots(&execution, &reordered, known_paths.store_dir()).unwrap();
        let changed_ref = action_ref_for_bound_roots(&execution, &swapped, known_paths.store_dir()).unwrap();
        let mut other_environment = execution.clone();
        other_environment
            .environment
            .insert("__MANTLE_RESOLVED_PLAN_OUTPUT_IDENTITY".to_owned(), bstr::BString::from("second user value"));
        let other_ref = action_ref_for_bound_roots(&other_environment, &first, known_paths.store_dir()).unwrap();
        assert_eq!(first_ref, same_ref, "unchanged realized bindings must admit the same signed action result",);
        assert_ne!(first_ref, changed_ref, "a different placeholder mapping cannot reuse a stale consumer output",);
        assert_ne!(first_ref, other_ref, "user-controlled environment is part of the immutable original action");
    }

    #[test]
    fn bound_ca_parent_requires_its_recorded_signed_action_identity() {
        let mut known_paths = DerivationRegistry::default();
        let (parent_path, mut parent) = build_and_register("bound-ca-parent", &[], &mut known_paths);
        let parent_abs = parent_path.to_absolute_path();
        let default_ref = action_ref_for_derivation(&parent, known_paths.store_dir());
        let original = known_paths.get_by_drv_path(&parent_abs).unwrap();
        assert_eq!(recorded_action_ref_for_parent(original, known_paths.store_dir()).unwrap(), default_ref);

        parent.environment.insert(
            crate::plan_output_binding::PLAN_OUTPUT_BINDINGS_ENV_KEY.to_owned(),
            bstr::BString::from("declared-binding"),
        );
        known_paths.get_by_drv_path_mut(&parent_abs).unwrap().derivation = Arc::new(parent.clone());
        known_paths.record_resolved_derivation(&parent_abs, Arc::new(parent.clone()), parent_path).unwrap();
        let original = known_paths.get_by_drv_path(&parent_abs).unwrap();
        assert!(
            recorded_action_ref_for_parent(original, known_paths.store_dir())
                .unwrap_err()
                .to_string()
                .contains("bound parent has no signed action identity")
        );

        let root = make_source_path("parent-bound-root", 66);
        let expected =
            action_ref_for_bound_roots(&parent, &[("parent-placeholder".to_owned(), root)], known_paths.store_dir())
                .unwrap();
        known_paths.record_resolved_action_ref(&parent_abs, expected.clone()).unwrap();
        let recorded = known_paths.get_by_drv_path(&parent_abs).unwrap();
        assert_eq!(recorded_action_ref_for_parent(recorded, known_paths.store_dir()).unwrap(), expected);
        assert_ne!(expected, default_ref, "downstream CA admission must not look up the unbound parent action");
    }
    #[tokio::test]
    async fn source_closure_resolution_is_memoized_and_watch_prunes_only_unreferenced_sources() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let pis = CountingPathInfoService::default();

        let root = make_source_path("shared-source", 41);
        let dep = make_source_path("shared-source-ref", 42);
        pis.insert(make_source_path_info(&dep, vec![]));
        pis.insert(make_source_path_info(&root, vec![dep.clone()]));

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis.clone(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let first = builder.resolve_input_closure_paths(&root).await.unwrap();
        let second = builder.resolve_input_closure_paths(&root).await.unwrap();

        assert_eq!(first, second, "memoized closure must match the first resolution");
        assert_eq!(pis.get_count(&root), 1, "root closure should be queried once");
        assert_eq!(pis.get_count(&dep), 1, "transitive reference should be queried once");
        assert_eq!(builder.source_closure_cache.len(), 1, "session should cache one source root");

        let stale = make_source_path("removed-source", 43);
        pis.insert(make_source_path_info(&stale, vec![]));
        builder.resolve_input_closure_paths(&stale).await.unwrap();
        builder.observed_source_paths.extend([root.clone(), dep.clone(), stale.clone()]);
        builder.retain_watch_source_generation_paths(&BTreeSet::from([root.clone()]));
        assert_eq!(builder.source_generation_paths(), vec![root.clone(), dep]);
        assert!(builder.source_closure_cache.contains_key(&root), "current parent closure must be reusable");
        assert!(!builder.source_closure_cache.contains_key(&stale), "removed source closure cannot accumulate");
        builder.retain_watch_source_generation_paths(&BTreeSet::new());
        assert!(builder.source_generation_paths().is_empty());
        assert!(builder.source_closure_cache.is_empty());
    }

    #[test]
    fn sandbox_input_merge_includes_transitive_dependency_references() {
        const DIRECT_DIGEST_BYTE: u8 = 51;
        const TRANSITIVE_DIGEST_BYTE: u8 = 52;
        let direct = make_source_path("direct-input", DIRECT_DIGEST_BYTE);
        let transitive = make_source_path("transitive-reference", TRANSITIVE_DIGEST_BYTE);

        let merged = merge_sandbox_input_closures(BTreeSet::from([direct.clone()]), &[], &[vec![
            direct.clone(),
            transitive.clone(),
        ]]);

        assert!(merged.contains(&direct));
        assert!(merged.contains(&transitive));
    }

    #[test]
    fn sandbox_input_merge_keeps_direct_input_when_closures_are_empty() {
        const DIRECT_DIGEST_BYTE: u8 = 53;
        let direct = make_source_path("direct-input", DIRECT_DIGEST_BYTE);

        let merged = merge_sandbox_input_closures(BTreeSet::from([direct.clone()]), &[], &[]);

        assert_eq!(merged, BTreeSet::from([direct]));
    }

    #[test]
    fn source_closure_disposition_only_reuses_current_session_outputs() {
        assert_eq!(source_closure_disposition(true), SourceClosureDisposition::ReuseCurrentSessionOutput);
        assert_eq!(source_closure_disposition(false), SourceClosureDisposition::Resolve);
    }

    #[tokio::test]
    async fn physical_store_source_with_pathinfo_resolves_transitive_closure() {
        const IMPORTED_SOURCE_DIGEST_BYTE: u8 = 47;
        const IMPORTED_REFERENCE_DIGEST_BYTE: u8 = 48;

        let bs = MemoryBlobService::default();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let physical_store = tempfile::tempdir().unwrap();
        let pis = CountingPathInfoService::default();
        let source = make_source_path("cache-imported-source", IMPORTED_SOURCE_DIGEST_BYTE);
        let reference = make_source_path("cache-imported-reference", IMPORTED_REFERENCE_DIGEST_BYTE);
        pis.insert(make_source_path_info(&reference, vec![]));
        pis.insert(make_source_path_info(&source, vec![reference.clone()]));

        let physical_source =
            PathBuf::from(source.to_absolute_path_with_prefix(physical_store.path().to_str().unwrap()));
        std::fs::write(&physical_source, b"cache-imported source").unwrap();

        let mut builder = Builder::new(
            bs,
            tmp_ds(),
            mock,
            pis.clone(),
            physical_store.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut registry = DerivationRegistry::default();
        let (_drv_path, mut derivation) = build_and_register("cache-imported-source-consumer", &[], &mut registry);
        derivation.input_sources.insert(source.clone());

        let first_sources = builder.resolve_and_ingest_sources(&derivation).await.unwrap();
        let source_queries_after_first = pis.get_count(&source);
        let reference_queries_after_first = pis.get_count(&reference);
        let repeated_sources = builder.resolve_and_ingest_sources(&derivation).await.unwrap();

        assert_eq!(first_sources.paths, vec![source.clone(), reference.clone()]);
        assert_eq!(repeated_sources.paths, first_sources.paths, "ingested imports must keep their complete closure");
        assert!(source_queries_after_first > 0, "imported source PathInfo must be queried");
        assert!(reference_queries_after_first > 0, "imported runtime reference PathInfo must be queried");
        assert_eq!(pis.get_count(&source), source_queries_after_first, "repeat use must reuse source facts");
        assert_eq!(
            pis.get_count(&reference),
            reference_queries_after_first,
            "repeat use must reuse runtime reference facts"
        );

        let sandbox_inputs = builder.collect_sandbox_inputs(&derivation, &registry, &first_sources).await.unwrap();
        assert_eq!(sandbox_inputs.get(&source), first_sources.nodes.get(&source));
        assert_eq!(sandbox_inputs.get(&reference), first_sources.nodes.get(&reference));
        assert_eq!(
            pis.get_count(&source),
            source_queries_after_first,
            "collect_sandbox_inputs must reuse resolved source node without touching PathInfo again"
        );
        assert_eq!(
            pis.get_count(&reference),
            reference_queries_after_first,
            "collect_sandbox_inputs must reuse resolved reference node without touching PathInfo again"
        );
    }

    #[tokio::test]
    async fn strict_physical_store_source_without_pathinfo_fails_closed() {
        const MISSING_PATHINFO_DIGEST_BYTE: u8 = 49;

        let bs = MemoryBlobService::default();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let physical_store = tempfile::tempdir().unwrap();
        let pis = CountingPathInfoService::default();
        let source = make_source_path("physical-source-without-pathinfo", MISSING_PATHINFO_DIGEST_BYTE);
        let physical_source =
            PathBuf::from(source.to_absolute_path_with_prefix(physical_store.path().to_str().unwrap()));
        std::fs::write(&physical_source, b"unbound physical source").unwrap();

        let mut builder = Builder::new(
            bs,
            tmp_ds(),
            mock,
            pis.clone(),
            physical_store.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        builder.set_hermeticity_mode(HermeticityMode::Strict);
        let mut registry = DerivationRegistry::default();
        let (_drv_path, mut derivation) = build_and_register("strict-source-consumer", &[], &mut registry);
        derivation.input_sources.insert(source.clone());

        let error = builder.resolve_and_ingest_sources(&derivation).await.unwrap_err().to_string();

        assert!(error.contains("missing closure facts"), "strict source must require PathInfo: {error}");
        assert_eq!(pis.get_count(&source), 1, "strict source PathInfo must be queried once");
    }

    #[tokio::test]
    async fn current_session_source_skips_closure_resolution() {
        const CURRENT_SESSION_SOURCE_DIGEST_BYTE: u8 = 50;

        let bs = MemoryBlobService::default();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let physical_store = tempfile::tempdir().unwrap();
        let pis = CountingPathInfoService::default();
        let source = make_source_path("current-session-source", CURRENT_SESSION_SOURCE_DIGEST_BYTE);

        let mut builder = Builder::new(
            bs,
            tmp_ds(),
            mock,
            pis.clone(),
            physical_store.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        builder.set_hermeticity_mode(HermeticityMode::Strict);
        let source_path_info = make_source_path_info(&source, vec![]);
        builder.store.insert_output_node(source.clone(), source_path_info.node.clone());
        let physical_source_path = source.to_absolute_path_with_prefix(builder.store.output_dir_str());
        builder.store.insert_built_output(physical_source_path, source_path_info);
        let mut registry = DerivationRegistry::default();
        let (_drv_path, mut derivation) = build_and_register("current-session-source-consumer", &[], &mut registry);
        derivation.input_sources.insert(source.clone());

        let sources = builder.resolve_and_ingest_sources(&derivation).await.unwrap();

        assert_eq!(sources.paths, vec![source.clone()]);
        assert_eq!(pis.get_count(&source), 0, "current-session source must not query PathInfo");
    }

    #[tokio::test]
    async fn collect_sandbox_inputs_reuses_pathinfo_node_before_disk_ingest() {
        use snix_store::pathinfoservice::PathInfoService;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let output_dir = tempfile::tempdir().unwrap();
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (dep_drv_path, dep_drv) = build_and_register("reuse-dep", &[], &mut kp);
        let (_root_drv_path, root_drv) = build_and_register("reuse-root", &[(dep_drv_path.clone(), "out")], &mut kp);
        let dep_output_path = dep_drv.outputs["out"].path.as_ref().unwrap().clone();

        let cached_node = put_blob(&bs, b"cached dependency output").await;
        let path_info = PathInfo {
            store_path: dep_output_path.clone(),
            node: cached_node.clone(),
            references: vec![],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(dep_drv_path.clone()),
            ca: None,
        };
        pis.put(path_info).await.unwrap();

        let disk_path =
            PathBuf::from(dep_output_path.to_absolute_path_with_prefix(output_dir.path().to_str().unwrap()));
        std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
        std::fs::write(&disk_path, b"disk fallback should stay unused").unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            output_dir.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let sandbox_inputs =
            builder.collect_sandbox_inputs(&root_drv, &kp, &ResolvedSourceInputs::default()).await.unwrap();

        assert_eq!(sandbox_inputs.get(&dep_output_path), Some(&cached_node));
        assert_eq!(builder.store.output_node(&dep_output_path), Some(&cached_node));
    }

    #[tokio::test]
    async fn failed_build_never_publishes_an_action_result() {
        use crunch_store::ActionResultStore as _;

        let state_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let mut registry = DerivationRegistry::default();
        let (drv_path, derivation) = build_and_register("failed-action-result", &[], &mut registry);
        let action_ref = action_ref_for_derivation(&derivation, nix_compat::store_path::STORE_DIR);
        let mut builder = Builder::with_state_dir(
            Arc::new(MemoryBlobService::default()),
            Arc::new(tmp_ds()),
            ErrorBuildService,
            Arc::new(test_pis()),
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );

        let result = builder.build(&drv_path, &mut registry).await;
        let local_results = crunch_store::LocalActionResultStore::new(state_dir.path());
        let lookup = local_results.lookup(&action_ref).await.unwrap();

        assert!(result.is_err());
        assert!(lookup.records.is_empty());
        assert!(lookup.index.result_refs.is_empty());
        assert!(!builder.take_action_result_reports().iter().any(|report| report.phase == "publication"));
    }

    #[tokio::test]
    async fn builder_single_drv_calls_do_build_once() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, _) = build_and_register("solo", &[], &mut kp);

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);
        assert_eq!(outcome.outputs.len(), 1);

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "should call do_build exactly once");
    }

    #[tokio::test]
    async fn builder_chain_builds_dep_first() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (dep_path, _) = build_and_register("dep", &[], &mut kp);
        let (top_path, _) = build_and_register("top", &[(dep_path.clone(), "out")], &mut kp);

        let outcome = builder.build(&top_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2, "should build dep + top");
        assert!(recorded[0].iter().any(|a| a.contains("dep")), "first build should be dep: {:?}", recorded[0]);
        assert!(recorded[1].iter().any(|a| a.contains("top")), "second build should be top: {:?}", recorded[1]);
    }

    #[tokio::test]
    async fn builder_diamond_builds_shared_dep_once() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (a_path, _) = build_and_register("aaa", &[], &mut kp);
        let (b_path, _) = build_and_register("bbb", &[(a_path.clone(), "out")], &mut kp);
        let (c_path, _) = build_and_register("ccc", &[(a_path.clone(), "out")], &mut kp);
        let (d_path, _) = build_and_register("ddd", &[(b_path.clone(), "out"), (c_path.clone(), "out")], &mut kp);

        let outcome = builder.build(&d_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 4, "should build A+B+C+D: {:?}", *recorded);
        let a_builds = recorded.iter().filter(|args| args.iter().any(|a| a.contains("aaa"))).count();
        assert_eq!(a_builds, 1, "shared dep A should build exactly once");
    }

    // ── Cache tests ────────────────────────────────────────────

    #[tokio::test]
    async fn builder_skips_build_when_castore_cached() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("cached-test", &[], &mut kp);

        // Put content into castore (no file on disk needed).
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"cached content").await;

        let path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        use snix_store::pathinfoservice::PathInfoService;
        pis.put(path_info).await.unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(outcome.cached, "should report as cached");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 0, "should NOT call do_build for cached output");
    }

    #[tokio::test]
    async fn mutable_workspace_bypasses_strong_cache_discovery_and_publication() {
        use snix_store::pathinfoservice::PathInfoService;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();
        let policy = crate::WorkspacePolicy {
            mode: crate::WorkspaceMode::MutableSession,
            workspace_id: Some("cargo-cache".to_string()),
            ..crate::WorkspacePolicy::default()
        };
        let mut registry = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register_with_workspace(
            "mutable-cached-test",
            &[],
            &mut registry,
            Some(serde_json::to_string(&policy).unwrap()),
        );
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"strong cache candidate").await;
        pis.put(PathInfo {
            store_path: out_path.clone(),
            node,
            references: Vec::new(),
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: Vec::new(),
            deriver: Some(drv_path.clone()),
            ca: None,
        })
        .await
        .unwrap();
        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let outcome = builder.build(&drv_path, &mut registry).await.unwrap();
        let action_result_reports = builder.take_action_result_reports();

        assert!(!outcome.cached);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(
            action_result_reports.is_empty(),
            "mutable workspace execution must neither discover nor publish strong shared results"
        );
    }

    #[tokio::test]
    async fn build_persists_signed_pathinfo_that_verifies_on_reread() {
        use snix_store::pathinfoservice::PathInfoService;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis.clone(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("signed-roundtrip", &[], &mut kp);
        let out_path = drv.outputs["out"].path.as_ref().unwrap().clone();
        let digest = *out_path.digest();

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);
        let signed_output = outcome.outputs.get("out").unwrap();
        assert_eq!(signed_output.signatures.len(), 1);

        let reread = pis.get(digest).await.unwrap().unwrap();
        assert_eq!(reread.signatures.len(), 1);

        let verify = crate::signing::verify_pathinfo_signatures(&reread, &test_trusted_keys());
        assert!(verify.is_trusted(), "persisted signature should verify on reread");
        assert_eq!(verify.trusted_count, 1);
    }

    #[tokio::test]
    async fn build_persists_attestation_with_declared_inputs() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let pis = Arc::new(test_pis()) as Arc<dyn snix_store::pathinfoservice::PathInfoService>;
        let output_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();

        let mut builder = Builder::with_state_dir(
            Arc::new(bs) as Arc<dyn BlobService>,
            Arc::new(ds) as Arc<dyn DirectoryService>,
            mock,
            pis,
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (dep_drv_path, dep_drv) = build_and_register("attestation-dep", &[], &mut kp);
        let source_path = StorePath::from_name_and_digest_fixed("attestation-src", [42u8; 20]).unwrap();
        let source_disk_path =
            PathBuf::from(source_path.to_absolute_path_with_prefix(output_dir.path().to_str().unwrap()));
        std::fs::create_dir_all(source_disk_path.parent().unwrap()).unwrap();
        std::fs::write(&source_disk_path, b"source input").unwrap();

        let root_drv = {
            let mut outputs = BTreeMap::new();
            outputs.insert("out".to_string(), nix_compat::derivation::Output {
                path: None,
                ca_hash: None,
            });
            let mut environment = BTreeMap::new();
            environment.insert("name".to_string(), "attestation-root".into());
            environment.insert("system".to_string(), "x86_64-linux".into());
            environment.insert("builder".to_string(), "/bin/sh".into());
            environment.insert("out".to_string(), "".into());
            let mut input_derivations = BTreeMap::new();
            input_derivations.insert(dep_drv_path.clone(), BTreeSet::from(["out".to_string()]));
            let mut input_sources = BTreeSet::new();
            input_sources.insert(source_path.clone());
            let mut drv = Derivation {
                arguments: vec!["-c".into(), "echo root > $out".into()],
                builder: "/bin/sh".to_string(),
                environment,
                input_derivations,
                input_sources,
                outputs,
                system: "x86_64-linux".to_string(),
            };
            let hdm = drv.hash_derivation_modulo(|parent_path| {
                kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
            });
            drv.calculate_output_paths("attestation-root", &hdm).unwrap();
            let drv_path = drv.calculate_derivation_path("attestation-root").unwrap();
            kp.insert(
                drv_path.clone(),
                hdm,
                drv.clone(),
                false,
                Some(crunch_attestation::Claims {
                    supplier: Some("Example Supplier".to_string()),
                    homepage: Some("https://example.invalid/root".to_string()),
                    ..Default::default()
                }),
            );
            (drv_path, drv)
        };

        let outcome = builder.build(&root_drv.0, &mut kp).await.unwrap();
        assert!(!outcome.cached, "root should build locally");

        let root_output_path = root_drv.1.outputs["out"].path.as_ref().unwrap();
        let attestation = builder.store.get_artifact_attestation(root_output_path).await.unwrap().unwrap();
        let dep_output_path = dep_drv.outputs["out"].path.as_ref().unwrap().to_absolute_path();
        let source_logical_path = source_path.to_absolute_path();

        assert!(attestation.attestation.edges.iter().any(|edge| {
            edge.kind == crunch_attestation::EdgeKind::BuildInput
                && edge.to_node_id == format!("artifact:{dep_output_path}")
        }));
        assert!(attestation.attestation.edges.iter().any(|edge| {
            edge.kind == crunch_attestation::EdgeKind::FetchedFrom
                && edge.from_node_id == format!("source:{source_logical_path}")
        }));
        assert_eq!(attestation.attestation.claims.supplier.as_deref(), Some("Example Supplier"));
        assert_eq!(attestation.attestation.claims.homepage.as_deref(), Some("https://example.invalid/root"));
    }

    #[tokio::test]
    async fn corrupted_local_signature_triggers_rebuild() {
        use snix_store::pathinfoservice::PathInfoService;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("corrupt-sig", &[], &mut kp);

        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"cached content").await;
        let mut path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 0,
            nar_sha256: [9u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        sign_with_test_key(&mut path_info);
        corrupt_signature_bytes(&mut path_info);
        pis.put(path_info).await.unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached, "corrupted local signature must be treated as cache miss");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "builder should rebuild after signature verification fails");
    }

    #[tokio::test]
    async fn cache_miss_when_pathinfo_but_no_castore_content() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("orphan", &[], &mut kp);

        // PathInfo references a blob digest that doesn't exist in the
        // blob service — castore content is missing.
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let path_info = PathInfo {
            store_path: out_path.clone(),
            node: Node::File {
                digest: snix_castore::B3Digest::from(&[0u8; 32]),
                size: 0,
                executable: false,
            },
            references: vec![],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        use snix_store::pathinfoservice::PathInfoService;
        pis.put(path_info).await.unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached, "should NOT be cached (castore content missing)");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "should call do_build");
    }

    #[tokio::test]
    async fn cache_miss_when_no_pathinfo() {
        // No PathInfo in the service at all — always a miss,
        // regardless of what's on disk or in the castore.
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = build_and_register("untracked", &[], &mut kp);

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached, "should NOT be cached (no PathInfo)");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "should call do_build");
    }

    // ── CA derivation tests ──────────────────────────────────────

    fn build_and_register_ca(
        name: &str,
        kp: &mut crate::registry::DerivationRegistry,
    ) -> (StorePath<String>, Derivation) {
        build_and_register_multi_ca(name, &["out"], kp)
    }

    fn build_and_register_multi_ca(
        name: &str,
        output_names: &[&str],
        kp: &mut crate::registry::DerivationRegistry,
    ) -> (StorePath<String>, Derivation) {
        const TEST_CA_OUTPUT_COUNT_MAX: usize = 16;
        assert!(!output_names.is_empty());
        assert!(output_names.len() <= TEST_CA_OUTPUT_COUNT_MAX);
        let mut outputs = BTreeMap::new();
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), name.into());
        environment.insert("system".to_string(), "x86_64-linux".into());
        environment.insert("builder".to_string(), "/bin/sh".into());
        environment.insert("outputs".to_string(), output_names.join(" ").into());
        for output_name in output_names {
            outputs.insert((*output_name).to_string(), nix_compat::derivation::Output {
                path: None,
                ca_hash: None,
            });
            environment.insert((*output_name).to_string(), "".into());
        }

        let mut drv = Derivation {
            arguments: vec!["-c".into(), format!("echo {name} > $out")],
            builder: "/bin/sh".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "x86_64-linux".to_string(),
        };
        let hdm = drv.hash_derivation_modulo(|_| panic!("CA drv has no input derivations"));
        drv.calculate_output_paths(name, &hdm).unwrap();
        for output in drv.outputs.values_mut() {
            output.path = None;
        }
        let drv_path = drv.calculate_derivation_path(name).unwrap();
        kp.insert(drv_path.clone(), hdm, drv.clone(), true, None);

        (drv_path, drv)
    }
    fn register_ca_dependent(
        name: &str,
        ca_parent: &StorePath<String>,
        registry: &mut DerivationRegistry,
    ) -> StorePath<String> {
        let parent = registry.get_by_drv_path(&ca_parent.to_absolute_path()).unwrap();
        let provisional = String::from_utf8(parent.derivation.environment["out"].to_vec()).unwrap();
        let mut derivation = Derivation {
            arguments: vec!["-c".into(), format!("cp {provisional} $out")],
            builder: "/bin/sh".into(),
            environment: BTreeMap::from([
                ("name".into(), name.into()),
                ("builder".into(), "/bin/sh".into()),
                ("system".into(), "x86_64-linux".into()),
                ("out".into(), "".into()),
                ("source".into(), provisional.into()),
            ]),
            input_derivations: BTreeMap::from([(ca_parent.clone(), BTreeSet::from(["out".into()]))]),
            input_sources: BTreeSet::new(),
            outputs: BTreeMap::from([("out".into(), Output {
                path: None,
                ca_hash: None,
            })]),
            system: "x86_64-linux".into(),
        };
        let hdm = derivation.hash_derivation_modulo(|parent_path| {
            registry.get_hdm_by_drv_path(&parent_path.to_absolute_path()).unwrap()
        });
        derivation.calculate_output_paths(name, &hdm).unwrap();
        let path = derivation.calculate_derivation_path(name).unwrap();
        registry.insert(path.clone(), hdm, derivation, false, None);
        path
    }

    // r[verify mantle.ca_input_resolution.early_cutoff]
    #[tokio::test]
    async fn changed_ca_producer_with_identical_realized_bytes_reuses_every_dependent_before_dispatch() {
        let state_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let (service, calls) = MockBuildService::new(blobs.clone());
        let mut builder = Builder::with_state_dir(
            Arc::new(blobs),
            Arc::new(tmp_ds()),
            service,
            Arc::new(test_pis()),
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );

        let mut first = DerivationRegistry::default();
        let (first_parent, _) = build_and_register_ca("identical-ca-content", &mut first);
        let first_root = register_ca_dependent("ca-consumer", &first_parent, &mut first);
        let first_grandchild = build_and_register("ca-grandchild", &[(first_root.clone(), "out")], &mut first).0;
        let first_result = builder.build(&first_root, &mut first).await.unwrap();
        assert!(!first_result.cached);
        let first_grandchild_result = builder.build(&first_grandchild, &mut first).await.unwrap();
        assert!(!first_grandchild_result.cached);
        let first_output = first.get_output_path(&first_parent.to_absolute_path(), "out").unwrap();
        let first_resolved =
            first.get_by_drv_path(&first_root.to_absolute_path()).unwrap().resolved_drv_path.clone().unwrap();
        let first_grandchild_resolved = first
            .get_by_drv_path(&first_grandchild.to_absolute_path())
            .unwrap()
            .resolved_drv_path
            .clone()
            .unwrap();
        assert_eq!(calls.lock().unwrap().len(), 3, "first producer, child, and grandchild must execute");
        builder.take_action_result_reports();

        let mut second = DerivationRegistry::default();
        let (_, mut changed) = build_and_register_ca("identical-ca-content", &mut second);
        changed.arguments.push("changed-producer-input".to_string());
        let changed_hdm = changed.hash_derivation_modulo(|_| unreachable!("producer has no derivation inputs"));
        changed.environment.insert("out".to_string(), "".into());
        changed.calculate_output_paths("identical-ca-content", &changed_hdm).unwrap();
        changed.outputs.get_mut("out").unwrap().path = None;
        let second_parent = changed.calculate_derivation_path("identical-ca-content").unwrap();
        second.insert(second_parent.clone(), changed_hdm, changed, true, None);
        assert_ne!(first_parent, second_parent);
        let second_root = register_ca_dependent("ca-consumer", &second_parent, &mut second);
        let second_grandchild = build_and_register("ca-grandchild", &[(second_root.clone(), "out")], &mut second).0;
        assert_ne!(first_grandchild, second_grandchild, "evaluated grandchild also changes");
        assert_ne!(first_root, second_root, "evaluated derivations remain distinct");
        let second_result = builder.build(&second_root, &mut second).await.unwrap();
        let second_grandchild_result = builder.build(&second_grandchild, &mut second).await.unwrap();
        let second_output = second.get_output_path(&second_parent.to_absolute_path(), "out").unwrap();
        let second_resolved =
            second.get_by_drv_path(&second_root.to_absolute_path()).unwrap().resolved_drv_path.clone().unwrap();
        let second_grandchild_resolved = second
            .get_by_drv_path(&second_grandchild.to_absolute_path())
            .unwrap()
            .resolved_drv_path
            .clone()
            .unwrap();
        let reports = builder.take_action_result_reports();
        assert_eq!(first_output, second_output, "changed CA producers must realize identical bytes");
        assert_eq!(first_resolved, second_resolved, "the accepted resolved derivation must be identical");
        assert_eq!(
            first_grandchild_resolved, second_grandchild_resolved,
            "signed realized child output must also stabilize the grandchild identity"
        );
        assert!(second_result.cached, "the dependent must reuse an admitted signed result");
        assert_eq!(first_result.outputs, second_result.outputs);
        assert!(second_grandchild_result.cached, "the grandchild must reuse an admitted signed result");
        assert_eq!(first_grandchild_result.outputs, second_grandchild_result.outputs);
        assert_eq!(calls.lock().unwrap().len(), 4, "only the changed CA producer may dispatch");
        assert!(reports.iter().any(|report| {
            report.disposition == "reused"
                && report.selected_result_ref.is_some()
                && report.unresolved_derivation.as_deref() == Some(second_root.to_absolute_path().as_str())
                && report.resolved_derivation.as_deref() == Some(second_resolved.to_absolute_path().as_str())
                && report
                    .resolved_identity
                    .as_deref()
                    .is_some_and(|identity| identity.starts_with("mantle-resolved-derivation://blake3/"))
        }));
        assert!(
            reports.iter().any(|report| report.disposition == "reused"
                && report.selected_result_ref.is_some()
                && report.unresolved_derivation.as_deref() == Some(second_grandchild.to_absolute_path().as_str())
                && report.resolved_derivation.as_deref()
                    == Some(second_grandchild_resolved.to_absolute_path().as_str())
                && report
                    .resolved_identity
                    .as_deref()
                    .is_some_and(|identity| identity.starts_with("mantle-resolved-derivation://blake3/"))),
            "the grandchild must report the signed resolved identity it reused"
        );
    }

    #[tokio::test]
    async fn cached_ca_dependency_records_resolved_output_for_later_builds() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut seed_registry = DerivationRegistry::default();
        let (seed_drv_path, _) = build_and_register_ca("cached-seed", &mut seed_registry);
        let seed_outcome = builder.build(&seed_drv_path, &mut seed_registry).await.unwrap();
        let seed_output_path = seed_outcome.outputs["out"].store_path.clone();

        let mut dependent_registry = DerivationRegistry::default();
        let (seed_drv_path_again, _) = build_and_register_ca("cached-seed", &mut dependent_registry);
        assert_eq!(seed_drv_path_again, seed_drv_path, "same CA derivation must keep same drv path");
        let (root_drv_path, _) =
            build_and_register("uses-cached-seed", &[(seed_drv_path.clone(), "out")], &mut dependent_registry);

        let root_outcome = builder.build(&root_drv_path, &mut dependent_registry).await.unwrap();
        assert!(!root_outcome.outputs.is_empty(), "dependent root must still build");

        let seed_abs = seed_drv_path.to_absolute_path();
        let recorded_output_path = dependent_registry
            .get_output_path(&seed_abs, "out")
            .expect("cached CA dependency must record resolved output path");
        assert_eq!(recorded_output_path, seed_output_path, "cached CA output path must match first build");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2, "only the seed build and dependent root build should dispatch");
    }
    #[tokio::test]
    async fn ca_mapping_and_signed_pathinfo_without_signed_action_result_cannot_skip_producer() {
        let producer_state = tempfile::tempdir().unwrap();
        let consumer_state = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let directories = tmp_ds();
        let path_infos = Arc::new(test_pis()) as Arc<dyn PathInfoService>;
        let mut producer_registry = DerivationRegistry::default();
        let (parent_path, _) = build_and_register_ca("mapping-not-authority", &mut producer_registry);
        let (producer_service, producer_calls) = MockBuildService::new(blobs.clone());
        let mut producer = Builder::with_state_dir(
            Arc::new(blobs.clone()),
            Arc::new(directories.clone()),
            producer_service,
            path_infos.clone(),
            output_dir.path().to_path_buf(),
            Some(producer_state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let original = producer.build(&parent_path, &mut producer_registry).await.unwrap();
        assert!(!original.cached);
        assert_eq!(producer_calls.lock().unwrap().len(), 1);
        drop(producer);
        std::fs::copy(producer_state.path().join("ca_mappings.json"), consumer_state.path().join("ca_mappings.json"))
            .unwrap();

        let mut consumer_registry = DerivationRegistry::default();
        let (registered_parent, _) = build_and_register_ca("mapping-not-authority", &mut consumer_registry);
        assert_eq!(parent_path, registered_parent);
        let root_path = register_ca_dependent("mapping-consumer", &registered_parent, &mut consumer_registry);
        let (consumer_service, consumer_calls) = MockBuildService::new(blobs.clone());
        let mut consumer = Builder::with_state_dir(
            Arc::new(blobs),
            Arc::new(directories),
            consumer_service,
            path_infos,
            output_dir.path().to_path_buf(),
            Some(consumer_state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let result = consumer.build(&root_path, &mut consumer_registry).await.unwrap();
        assert!(!result.cached);
        assert_eq!(
            consumer_calls.lock().unwrap().len(),
            2,
            "a bare mapping and signed PathInfo cannot admit the parent; producer must rebuild"
        );
        assert_eq!(
            original.outputs["out"].store_path,
            consumer_registry.get_output_path(&registered_parent.to_absolute_path(), "out").unwrap()
        );
    }

    // r[verify mantle.ca_input_resolution.negative_controls]
    #[tokio::test]
    async fn unrealized_ca_parent_fails_before_dependent_dispatch() {
        let state = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let (service, calls) = MockBuildService::new(blobs.clone());
        let mut builder = Builder::with_state_dir(
            Arc::new(blobs),
            Arc::new(tmp_ds()),
            service,
            Arc::new(test_pis()),
            output_dir.path().to_path_buf(),
            Some(state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut registry = DerivationRegistry::default();
        let (parent, _) = build_and_register_ca("unrealized-ca-parent", &mut registry);
        let child = register_ca_dependent("unrealized-ca-child", &parent, &mut registry);
        let derivation = registry.get_by_drv_path(&child.to_absolute_path()).unwrap().derivation.clone();
        let failure = match builder.prepare_build(&child, derivation, &mut registry, true, &[]).await {
            Ok(_) => panic!("an unrealized CA parent must not authorize dependent dispatch"),
            Err(error) => error,
        };
        assert!(failure.to_string().contains("ca-input-unrealized"), "{failure}");
        assert!(calls.lock().unwrap().is_empty());
    }
    // r[verify mantle.ca_input_resolution.negative_controls]
    #[tokio::test]
    async fn replaced_untrusted_resolved_child_record_cannot_authorize_grandchild_reuse() {
        use crunch_store::ActionResultStore as _;

        let state = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let (service, calls) = MockBuildService::new(blobs.clone());
        let mut builder = Builder::with_state_dir(
            Arc::new(blobs),
            Arc::new(tmp_ds()),
            service,
            Arc::new(test_pis()),
            output_dir.path().to_path_buf(),
            Some(state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut first = DerivationRegistry::default();
        let (parent, _) = build_and_register_ca("replaced-intermediate-parent", &mut first);
        let child = register_ca_dependent("replaced-intermediate-child", &parent, &mut first);
        let grandchild =
            build_and_register("replaced-intermediate-grandchild", &[(child.clone(), "out")], &mut first).0;
        builder.build(&grandchild, &mut first).await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 3);
        builder.take_action_result_reports();

        let resolved_child =
            first.get_by_drv_path(&child.to_absolute_path()).unwrap().resolved_derivation.as_ref().unwrap();
        let action_ref = action_ref_for_derivation(resolved_child, nix_compat::store_path::STORE_DIR);
        let local = crunch_store::LocalActionResultStore::new(state.path());
        let lookup = local.lookup(&action_ref).await.unwrap();
        assert_eq!(lookup.records.len(), 1);
        let mut forged = lookup.records[0].clone();
        let wrong_secret = ed25519_dalek::SigningKey::from_bytes(&[24u8; 32]);
        let wrong_key =
            nix_compat::narinfo::SigningKey::new(test_keypair().verifying_key.name().to_string(), wrong_secret);
        forged.record_signatures = vec![crunch_action_result_core::DetachedRecordSignature {
            key_name: test_keypair().verifying_key.name().to_string(),
            signature: wrong_key.sign(forged.record.result_ref.as_bytes()).to_string(),
        }];
        let result_digest =
            forged.record.result_ref.strip_prefix(crunch_action_result_core::ACTION_RESULT_REF_PREFIX).unwrap();
        std::fs::write(
            local.root().join("records").join(format!("{result_digest}.json")),
            crunch_action_result_core::canonical_signed_record_bytes(&forged).unwrap(),
        )
        .unwrap();

        let mut second = DerivationRegistry::default();
        let (same_parent, _) = build_and_register_ca("replaced-intermediate-parent", &mut second);
        let same_child = register_ca_dependent("replaced-intermediate-child", &same_parent, &mut second);
        let same_grandchild =
            build_and_register("replaced-intermediate-grandchild", &[(same_child, "out")], &mut second).0;
        assert_eq!(same_grandchild, grandchild);
        let result = builder.build_all_report(&[same_grandchild], &mut second, 1).await.unwrap();
        assert!(
            result.failed.iter().any(|failure| {
                failure.origin_error.contains("ca-realisation-untrusted")
                    && failure.error_class == crate::BuildFailureClass::CacheVerification
                    && failure.phase == crate::BuildFailurePhase::Build
            }),
            "the forged child record must fail closed: {:?}",
            result.failed
        );
        assert_eq!(calls.lock().unwrap().len(), 4, "child may rerun, but grandchild cannot execute");
        let reports = builder.take_action_result_reports();
        assert!(
            reports.iter().any(|report| report.action_ref == action_ref
                && report.candidate_decisions.iter().any(|decision| !decision.admitted)),
            "the full-key signer rejection must be reported: {reports:?}"
        );
    }

    // r[verify mantle.ca_input_resolution.negative_controls]
    #[tokio::test]
    async fn conflicting_signed_ca_realizations_block_dependent_and_report_both_candidates() {
        let first_state = tempfile::tempdir().unwrap();
        let second_state = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let directories = tmp_ds();
        let path_infos = Arc::new(test_pis()) as Arc<dyn PathInfoService>;
        let keypair = test_keypair();
        let mut first_registry = DerivationRegistry::default();
        let (parent_path, parent_derivation) = build_and_register_ca("conflicting-ca", &mut first_registry);
        let (first_service, first_calls) = MockBuildService::new(blobs.clone());
        let mut first = Builder::with_state_dir(
            Arc::new(blobs.clone()),
            Arc::new(directories.clone()),
            first_service,
            path_infos.clone(),
            output_dir.path().to_path_buf(),
            Some(first_state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            keypair.clone(),
            test_trusted_keys(),
            false,
            false,
        );
        let first_outcome = first.build(&parent_path, &mut first_registry).await.unwrap();

        let mut second_registry = DerivationRegistry::default();
        let (same_parent, _) = build_and_register_ca("conflicting-ca", &mut second_registry);
        assert_eq!(same_parent, parent_path);
        let echo = OutputPathEchoBuildService {
            blob_service: blobs.clone(),
            output_names: vec!["out".to_string()],
        };
        let mut second = Builder::with_state_dir(
            Arc::new(blobs),
            Arc::new(directories),
            echo,
            path_infos,
            output_dir.path().to_path_buf(),
            Some(second_state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            keypair.clone(),
            test_trusted_keys(),
            false,
            false,
        );
        let second_outcome = second.build(&same_parent, &mut second_registry).await.unwrap();
        assert_ne!(first_outcome.outputs["out"].store_path, second_outcome.outputs["out"].store_path);
        let conflicting = signed_record_for_outputs(
            &parent_derivation,
            &second_outcome.outputs,
            nix_compat::store_path::STORE_DIR,
            HermeticityMode::Practical,
            &keypair,
        )
        .unwrap();
        first.action_results.publish_local(&conflicting).await.unwrap();

        let child_path = register_ca_dependent("conflicting-consumer", &parent_path, &mut first_registry);
        let result = first.build_all_report(&[child_path], &mut first_registry, 1).await.unwrap();
        assert!(
            result.failed.iter().any(|failure| {
                failure.origin_error.contains("ca-realisation-conflict")
                    && failure.error_class == crate::BuildFailureClass::CacheVerification
                    && failure.phase == crate::BuildFailurePhase::Build
            }),
            "the CA-dependent goal must fail closed: {:?}",
            result.failed
        );
        assert_eq!(first_calls.lock().unwrap().len(), 2, "conflicting producer rebuilds, but child must not execute");
        let reports = first.take_action_result_reports();
        assert!(
            reports.iter().any(|report| report.conflict_class.as_deref() == Some("ca-realisation-conflict")
                && report.candidate_decisions.iter().filter(|decision| decision.admitted).count() >= 2),
            "both valid but conflicting signed realisations must appear in nondeterminism evidence: {reports:?}"
        );
    }

    #[tokio::test]
    async fn shared_action_result_reuses_ca_output_without_ca_mapping_or_execution() {
        let state_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let pis = Arc::new(test_pis()) as Arc<dyn PathInfoService>;
        let keypair = test_keypair();
        let trusted_keys = test_trusted_keys();
        let mut producer_registry = DerivationRegistry::default();
        let (drv_path, _) = build_and_register_ca("shared-ca", &mut producer_registry);
        let (producer_service, producer_calls) = MockBuildService::new(bs.clone());
        let mut producer = Builder::with_state_dir(
            Arc::new(bs.clone()),
            Arc::new(ds.clone()),
            producer_service,
            pis.clone(),
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            keypair.clone(),
            trusted_keys.clone(),
            false,
            false,
        );
        let producer_outcome = producer.build(&drv_path, &mut producer_registry).await.unwrap();
        let publication_reports = producer.take_action_result_reports();
        drop(producer);
        std::fs::remove_file(state_dir.path().join("ca_mappings.json")).unwrap();

        let mut consumer_registry = DerivationRegistry::default();
        let (consumer_drv_path, _) = build_and_register_ca("shared-ca", &mut consumer_registry);
        let (consumer_service, consumer_calls) = MockBuildService::new(bs.clone());
        let mut consumer = Builder::with_state_dir(
            Arc::new(bs),
            Arc::new(ds),
            consumer_service,
            pis,
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            keypair,
            trusted_keys,
            false,
            false,
        );
        let consumer_outcome = consumer.build(&consumer_drv_path, &mut consumer_registry).await.unwrap();
        let consumer_reports = consumer.take_action_result_reports();

        assert_eq!(producer_calls.lock().unwrap().len(), 1);
        assert_eq!(consumer_calls.lock().unwrap().len(), 0);
        assert!(!producer_outcome.cached);
        assert!(consumer_outcome.cached);
        assert_eq!(producer_outcome.outputs, consumer_outcome.outputs);
        assert!(publication_reports.iter().any(|report| report.phase == "publication"));
        let reused = consumer_reports.iter().find(|report| report.disposition == "reused").unwrap();
        let transfer = reused.transfer.as_ref().unwrap();
        assert_eq!(transfer.transferred_nar_bytes, 0);
        assert!(transfer.reused_nar_bytes > 0);
    }

    // r[verify cache_substitution.shared_action_result_discovery]
    #[tokio::test]
    async fn fresh_input_addressed_client_prefers_http_action_result_and_objects_without_execution() {
        use crunch_store::ActionResultStore as _;

        let producer_state = tempfile::tempdir().unwrap();
        let producer_output = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let producer_blobs = MemoryBlobService::default();
        let producer_directories = tmp_ds();
        let keypair = test_keypair();
        let trusted_keys = test_trusted_keys();
        let (producer_service, producer_calls) = MockBuildService::new(producer_blobs.clone());
        let mut producer = Builder::with_state_dir(
            Arc::new(producer_blobs.clone()),
            Arc::new(producer_directories.clone()),
            producer_service,
            Arc::new(test_pis()),
            producer_output.path().to_path_buf(),
            Some(producer_state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            keypair.clone(),
            trusted_keys.clone(),
            false,
            false,
        );
        let mut producer_registry = DerivationRegistry::default();
        let (drv_path, producer_derivation) =
            build_and_register("http-shared-input-addressed", &[], &mut producer_registry);
        assert!(producer_derivation.outputs["out"].path.is_some());
        let producer_outcome = producer.build(&drv_path, &mut producer_registry).await.unwrap();
        let output_infos = producer_outcome.outputs.values().cloned().collect::<Vec<_>>();
        let cache_export_shell = crate::test_support::store_handle(producer_blobs, producer_directories);
        crunch_store::export_paths_to_cache_dir(
            &cache_export_shell,
            &output_infos,
            cache_dir.path(),
            &crunch_store::PushOptions { trust_unsigned: false },
        )
        .await
        .unwrap();
        let local_results = crunch_store::LocalActionResultStore::new(producer_state.path());
        let producer_drv_abs = drv_path.to_absolute_path();
        let producer_derivation = &producer_registry.get_by_drv_path(&producer_drv_abs).unwrap().derivation;
        let action_ref = action_ref_for_derivation(producer_derivation, nix_compat::store_path::STORE_DIR);
        let lookup = local_results.lookup(&action_ref).await.unwrap();
        let signed = lookup.records.first().unwrap();
        write_http_action_result_sidecars(cache_dir.path(), &lookup.index, signed);
        let server = StaticHttpServer::start(collect_static_http_files(cache_dir.path()));

        let consumer_state = tempfile::tempdir().unwrap();
        let consumer_output = tempfile::tempdir().unwrap();
        let trusted_token =
            url::form_urlencoded::byte_serialize(trusted_keys[0].to_string().as_bytes()).collect::<String>();
        let mut store_config = crunch_store::StoreConfig::new(
            crunch_store::StoreBackend::Snix,
            consumer_state.path().to_path_buf(),
            consumer_output.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR.to_string(),
        );
        store_config.remote_cache_urls = vec![format!("{}?trusted_public_keys[0]={trusted_token}", server.base_url)];
        store_config.source_admission = Some(crate::test_support::test_source_admission());
        let consumer_store = crunch_store::StoreHandle::open(store_config).await.unwrap();
        let mut consumer = Builder::from_store_parts(
            consumer_store.into_builder_store_parts(),
            PanicSandboxService,
            keypair,
            trusted_keys,
            false,
            false,
        );
        let mut consumer_registry = DerivationRegistry::default();
        let (consumer_drv_path, consumer_derivation) =
            build_and_register("http-shared-input-addressed", &[], &mut consumer_registry);
        assert!(consumer_derivation.outputs["out"].path.is_some());
        let consumer_outcome = consumer.build(&consumer_drv_path, &mut consumer_registry).await.unwrap();
        let reports = consumer.take_action_result_reports();
        let requests = server.requests.lock().unwrap().clone();

        assert_eq!(producer_calls.lock().unwrap().len(), 1);
        assert!(consumer_outcome.cached);
        assert_eq!(consumer_outcome.outputs, producer_outcome.outputs);
        let reused = reports
            .iter()
            .find(|report| {
                report.disposition == ACTION_RESULT_DISPOSITION_REUSED
                    && report.selected_source_class.as_deref() == Some("http")
            })
            .unwrap();
        let transfer = reused.transfer.as_ref().unwrap();
        assert!(transfer.transferred_nar_bytes > 0);
        assert_eq!(transfer.reused_nar_bytes, 0);
        let index_request = requests.iter().position(|path| path.contains("/action-results/v1/indexes/")).unwrap();
        let record_request = requests.iter().position(|path| path.contains("/action-results/v1/records/")).unwrap();
        let narinfo_request = requests.iter().position(|path| path.ends_with(".narinfo")).unwrap();
        let nar_request = requests.iter().position(|path| path.starts_with("/nar/")).unwrap();
        assert!(index_request < record_request);
        assert!(record_request < narinfo_request);
        assert!(narinfo_request < nar_request);
    }

    // r[verify mantle.ca_input_resolution.realisation_records]
    #[tokio::test]
    async fn clean_http_client_reuses_signed_ca_chain_without_execution() {
        use crunch_store::ActionResultStore as _;

        let publisher_state = tempfile::tempdir().unwrap();
        let publisher_output = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let directories = tmp_ds();
        let (service, calls) = MockBuildService::new(blobs.clone());
        let publisher_key = test_keypair();
        let trusted_keys = test_trusted_keys();
        let mut publisher = Builder::with_state_dir(
            Arc::new(blobs.clone()),
            Arc::new(directories.clone()),
            service,
            Arc::new(test_pis()),
            publisher_output.path().to_path_buf(),
            Some(publisher_state.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            publisher_key,
            trusted_keys.clone(),
            false,
            false,
        );
        let mut publisher_registry = DerivationRegistry::default();
        let (parent, _) = build_and_register_ca("http-ca-parent", &mut publisher_registry);
        let root = register_ca_dependent("http-ca-dependent", &parent, &mut publisher_registry);
        let grandchild = build_and_register("http-ca-grandchild", &[(root.clone(), "out")], &mut publisher_registry).0;
        let parent_outcome = publisher.build(&parent, &mut publisher_registry).await.unwrap();
        let root_outcome = publisher.build(&root, &mut publisher_registry).await.unwrap();
        let grandchild_outcome = publisher.build(&grandchild, &mut publisher_registry).await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 3);
        let infos = parent_outcome
            .outputs
            .values()
            .chain(root_outcome.outputs.values())
            .chain(grandchild_outcome.outputs.values())
            .cloned()
            .collect::<Vec<_>>();
        let export_shell = crate::test_support::store_handle(blobs, directories);
        crunch_store::export_paths_to_cache_dir(&export_shell, &infos, cache_dir.path(), &crunch_store::PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();
        let local_results = crunch_store::LocalActionResultStore::new(publisher_state.path());
        for drv_path in [&parent, &root, &grandchild] {
            let entry = publisher_registry.get_by_drv_path(&drv_path.to_absolute_path()).unwrap();
            let action = entry.resolved_derivation.as_deref().unwrap_or(entry.derivation.as_ref());
            let lookup = local_results
                .lookup(&action_ref_for_derivation(action, nix_compat::store_path::STORE_DIR))
                .await
                .unwrap();
            assert_eq!(lookup.records.len(), 1);
            write_http_action_result_sidecars(cache_dir.path(), &lookup.index, &lookup.records[0]);
        }
        let server = StaticHttpServer::start(collect_static_http_files(cache_dir.path()));

        let client_state = tempfile::tempdir().unwrap();
        let client_output = tempfile::tempdir().unwrap();
        let trusted_token =
            url::form_urlencoded::byte_serialize(trusted_keys[0].to_string().as_bytes()).collect::<String>();
        let mut config = crunch_store::StoreConfig::new(
            crunch_store::StoreBackend::Snix,
            client_state.path().to_path_buf(),
            client_output.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR.to_string(),
        );
        config.remote_cache_urls = vec![format!("{}?trusted_public_keys[0]={trusted_token}", server.base_url)];
        config.source_admission = Some(crate::test_support::test_source_admission());
        let client_store = crunch_store::StoreHandle::open(config).await.unwrap();
        let own_secret = ed25519_dalek::SigningKey::from_bytes(&[24u8; 32]);
        let client_key = KeyPair {
            signing_key: nix_compat::narinfo::SigningKey::new("clean-client-only".to_string(), own_secret.clone()),
            verifying_key: nix_compat::narinfo::VerifyingKey::new(
                "clean-client-only".to_string(),
                own_secret.verifying_key(),
            ),
        };
        let mut client = Builder::from_store_parts(
            client_store.into_builder_store_parts(),
            PanicSandboxService,
            client_key,
            trusted_keys,
            false,
            false,
        );
        let mut client_registry = DerivationRegistry::default();
        let (client_parent, _) = build_and_register_ca("http-ca-parent", &mut client_registry);
        let client_root = register_ca_dependent("http-ca-dependent", &client_parent, &mut client_registry);
        let client_grandchild =
            build_and_register("http-ca-grandchild", &[(client_root.clone(), "out")], &mut client_registry).0;
        assert_eq!((client_parent, client_root, client_grandchild.clone()), (parent.clone(), root, grandchild));
        let reused_grandchild = client.build(&client_grandchild, &mut client_registry).await.unwrap();
        assert!(reused_grandchild.cached);
        assert_eq!(reused_grandchild.outputs, grandchild_outcome.outputs);
        assert_eq!(
            client_registry.get_output_path(&parent.to_absolute_path(), "out"),
            Some(parent_outcome.outputs["out"].store_path.clone()),
        );
        let reports = client.take_action_result_reports();
        assert!(
            reports
                .iter()
                .filter(|report| report.disposition == ACTION_RESULT_DISPOSITION_REUSED
                    && report.selected_source_class.as_deref() == Some("http"))
                .count()
                >= 3,
            "CA parent, child, and grandchild must reuse signed HTTP results: {reports:?}"
        );
        assert!(reports.iter().any(|report| {
            report.disposition == ACTION_RESULT_DISPOSITION_REUSED
                && report
                    .resolved_identity
                    .as_deref()
                    .is_some_and(|identity| identity.starts_with("mantle-resolved-derivation://blake3/"))
        }));
    }

    fn write_http_action_result_sidecars(
        cache_dir: &Path,
        index: &crunch_action_result_core::ActionResultIndex,
        signed: &crunch_action_result_core::SignedActionResultRecord,
    ) {
        let action_digest = index.action_ref.strip_prefix(crunch_action_result_core::ACTION_REF_PREFIX).unwrap();
        let result_digest =
            signed.record.result_ref.strip_prefix(crunch_action_result_core::ACTION_RESULT_REF_PREFIX).unwrap();
        let index_path = cache_dir.join("action-results/v1/indexes").join(format!("{action_digest}.json"));
        let record_path = cache_dir.join("action-results/v1/records").join(format!("{result_digest}.json"));
        std::fs::create_dir_all(index_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(record_path.parent().unwrap()).unwrap();
        std::fs::write(index_path, crunch_action_result_core::canonical_index_bytes(index).unwrap()).unwrap();
        std::fs::write(record_path, crunch_action_result_core::canonical_signed_record_bytes(signed).unwrap()).unwrap();
    }

    // r[verify store_transports.archive_export_closure]
    // r[verify store_transports.archive_import_idempotent]
    #[test]
    fn final_ca_path_info_facts_separate_path_identity_from_final_nar() {
        const MARKER_HASH_BYTE: u8 = 0xA5;
        const FINAL_HASH_BYTE: u8 = 0x5A;
        const MARKER_NAR_SIZE: u64 = 80;
        const FINAL_NAR_SIZE: u64 = 96;
        let marker_nar_sha256 = [MARKER_HASH_BYTE; 32];
        let final_nar_sha256 = [FINAL_HASH_BYTE; 32];

        let facts = final_ca_path_info_facts(MARKER_NAR_SIZE, marker_nar_sha256, FINAL_NAR_SIZE, final_nar_sha256);

        assert_eq!(facts.final_nar_size, FINAL_NAR_SIZE);
        assert_eq!(facts.final_nar_sha256, final_nar_sha256);
        assert_eq!(
            facts.path_identity_ca,
            nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256(marker_nar_sha256)),
        );
        assert_ne!(marker_nar_sha256, facts.final_nar_sha256);
    }

    // r[verify store_transports.archive_export_closure]
    // r[verify store_transports.archive_import_idempotent]
    #[tokio::test]
    async fn self_referential_ca_persists_final_nar_facts_and_marker_path_identity() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let service = OutputPathEchoBuildService {
            blob_service: bs.clone(),
            output_names: vec!["out".to_string()],
        };
        let mut builder = Builder::new(
            bs.clone(),
            ds.clone(),
            service,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut known_paths = DerivationRegistry::default();
        let (drv_path, _) = build_and_register_ca("ca-self-reference", &mut known_paths);

        let outcome = builder.build(&drv_path, &mut known_paths).await.unwrap();
        let path_info = &outcome.outputs["out"];
        let final_bytes = builder.read_blob(&path_info.node).await.unwrap();
        let final_path = path_info.store_path.to_absolute_path();
        assert_eq!(final_bytes, final_path.as_bytes());
        let (final_nar_size, final_nar_sha256) = builder.store.calculate_nar(&path_info.node).await.unwrap();
        let Some(nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256(path_identity_hash))) =
            &path_info.ca
        else {
            panic!("self-referential CA output must preserve marker path identity");
        };

        assert_ne!(&path_info.nar_sha256, path_identity_hash);
        assert_eq!(path_info.nar_size, final_nar_size);
        assert_eq!(path_info.nar_sha256, final_nar_sha256);
        assert_ne!(path_identity_hash, &final_nar_sha256);
        assert!(path_info.store_path.to_absolute_path().starts_with("/nix/store/"));
        let archive_shell = crate::test_support::store_handle(bs, ds);
        assert_builder_path_info_archive_round_trip(&archive_shell, path_info).await;
    }

    // r[verify store_transports.archive_export_closure]
    #[tokio::test]
    async fn multi_ca_outputs_persist_final_nar_facts_and_marker_path_identities() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let output_names = ["out", "dev"];
        let service = OutputPathEchoBuildService {
            blob_service: bs.clone(),
            output_names: output_names.iter().map(ToString::to_string).collect(),
        };
        let mut builder = Builder::new(
            bs,
            ds,
            service,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut known_paths = DerivationRegistry::default();
        let (drv_path, _) = build_and_register_multi_ca("multi-ca-self-reference", &output_names, &mut known_paths);

        let outcome = builder.build(&drv_path, &mut known_paths).await.unwrap();

        assert_eq!(outcome.outputs.len(), output_names.len());
        for path_info in outcome.outputs.values() {
            let final_bytes = builder.read_blob(&path_info.node).await.unwrap();
            let final_path = path_info.store_path.to_absolute_path();
            let (final_nar_size, final_nar_sha256) = builder.store.calculate_nar(&path_info.node).await.unwrap();
            let Some(nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256(path_identity_hash))) =
                &path_info.ca
            else {
                panic!("multi-CA output must preserve marker path identity");
            };

            assert_eq!(final_bytes, final_path.as_bytes());
            assert_eq!(path_info.nar_size, final_nar_size);
            assert_eq!(path_info.nar_sha256, final_nar_sha256);
            assert_ne!(path_identity_hash, &final_nar_sha256);
        }
    }

    #[tokio::test]
    async fn ca_derivation_gets_content_based_path() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = build_and_register_ca("ca-test", &mut kp);

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);
        assert_eq!(outcome.outputs.len(), 1);

        let pi = outcome.outputs.get("out").unwrap();
        let path_str = pi.store_path.to_absolute_path();
        assert!(path_str.starts_with("/nix/store/"), "CA path in store: {path_str}");
        assert!(pi.ca.is_some(), "CA PathInfo should have ca field");
    }

    #[tokio::test]
    async fn ca_identical_outputs_same_path() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock1, _) = MockBuildService::new(bs.clone());
        let mut builder1 = Builder::new(
            bs.clone(),
            ds.clone(),
            mock1,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut kp1 = DerivationRegistry::default();
        let (drv_path1, _) = build_and_register_ca("ca-a", &mut kp1);
        let outcome1 = builder1.build(&drv_path1, &mut kp1).await.unwrap();

        let (mock2, _) = MockBuildService::new(bs.clone());
        let mut builder2 = Builder::new(
            bs.clone(),
            ds.clone(),
            mock2,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut kp2 = DerivationRegistry::default();
        let (drv_path2, _) = build_and_register_ca("ca-b", &mut kp2);
        let outcome2 = builder2.build(&drv_path2, &mut kp2).await.unwrap();

        assert_ne!(drv_path1, drv_path2, "different drvs");

        // CA paths should differ because the path name includes the drv name.
        // Both should have ca field set.
        assert!(outcome1.outputs["out"].ca.is_some());
        assert!(outcome2.outputs["out"].ca.is_some());
    }

    #[tokio::test]
    async fn ca_same_name_same_content_same_path() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();

        let (mock1, _) = MockBuildService::new(bs.clone());
        let mut builder1 = Builder::new(
            bs.clone(),
            ds.clone(),
            mock1,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut kp1 = DerivationRegistry::default();
        let (drv_path1, _) = build_and_register_ca("ca-same", &mut kp1);
        let outcome1 = builder1.build(&drv_path1, &mut kp1).await.unwrap();

        let (mock2, _) = MockBuildService::new(bs.clone());
        let mut builder2 = Builder::new(
            bs.clone(),
            ds.clone(),
            mock2,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut kp2 = DerivationRegistry::default();
        let (drv_path2, _) = build_and_register_ca("ca-same", &mut kp2);
        let outcome2 = builder2.build(&drv_path2, &mut kp2).await.unwrap();

        let path1 = outcome1.outputs["out"].store_path.to_absolute_path();
        let path2 = outcome2.outputs["out"].store_path.to_absolute_path();
        assert_eq!(path1, path2, "same name + same content = same CA path");
    }

    // ── Custom output_dir tests ───────────────────────────────────

    #[tokio::test]
    async fn forbid_host_store_fallback_refuses_a_source_only_present_in_the_host_store() {
        use std::os::unix::ffi::OsStrExt as _;

        const HOST_STORE_PREFIX: &str = "/nix/store";
        let mut host_source = None;
        for entry in std::fs::read_dir(HOST_STORE_PREFIX).expect("host store").flatten() {
            let host_path = entry.path();
            if let Ok(store_path) =
                StorePath::<String>::from_absolute_path_with_prefix(host_path.as_os_str().as_bytes(), HOST_STORE_PREFIX)
            {
                host_source = Some((host_path, store_path));
                break;
            }
        }
        let (host_path, source_path) = host_source.expect("host store entry");
        let physical_store = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let mut builder = Builder::new(
            bs,
            tmp_ds(),
            mock,
            test_pis(),
            physical_store.path().to_path_buf(),
            HOST_STORE_PREFIX,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        // The default behavior really resolves the declared source from the host store.
        assert_eq!(builder.preferred_source_host_path(&source_path), host_path);
        assert!(builder.ensure_declared_source_exists(&source_path).await.is_ok());

        builder.set_forbid_host_store_fallback(true);
        let physical_candidate =
            PathBuf::from(source_path.to_absolute_path_with_prefix(physical_store.path().to_str().unwrap()));
        assert_eq!(builder.preferred_source_host_path(&source_path), physical_candidate);
        assert_ne!(physical_candidate, host_path);
        let error = builder.ensure_declared_source_exists(&source_path).await.unwrap_err();
        assert!(matches!(error, Error::SourceNotFound { .. }), "unexpected error: {error}");
        assert!(
            builder.store.cached_node_for_path(&source_path).await.unwrap().is_none(),
            "a refused host source must not be ingested"
        );
    }

    #[tokio::test]
    async fn custom_logical_store_prefix_controls_source_lookup_and_diagnostics() {
        const CUSTOM_SOURCE_DIGEST_BYTE: u8 = 43;
        const MISSING_SOURCE_DIGEST_BYTE: u8 = 44;

        let logical_store = tempfile::tempdir().unwrap();
        let physical_store = tempfile::tempdir().unwrap();
        let logical_store_dir = logical_store.path().to_str().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let mut builder = Builder::new(
            bs,
            tmp_ds(),
            mock,
            test_pis(),
            physical_store.path().to_path_buf(),
            logical_store_dir,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let source_path = make_source_path("custom-prefix-source", CUSTOM_SOURCE_DIGEST_BYTE);
        let logical_source = PathBuf::from(source_path.to_absolute_path_with_prefix(logical_store_dir));
        std::fs::write(&logical_source, b"logical source").unwrap();

        assert_eq!(builder.preferred_source_host_path(&source_path), logical_source);
        assert_eq!(builder.resolve_host_path(&source_path, true).unwrap(), logical_source);
        assert!(builder.ensure_declared_source_exists(&source_path).await.is_ok());

        let physical_source =
            PathBuf::from(source_path.to_absolute_path_with_prefix(physical_store.path().to_str().unwrap()));
        std::fs::write(&physical_source, b"physical source").unwrap();
        assert_eq!(builder.preferred_source_host_path(&source_path), physical_source);
        assert_eq!(builder.resolve_host_path(&source_path, true).unwrap(), physical_source);

        let missing_path = make_source_path("missing-custom-prefix-source", MISSING_SOURCE_DIGEST_BYTE);
        let error = builder.ensure_declared_source_exists(&missing_path).await.unwrap_err().to_string();
        assert!(
            error.contains(logical_store_dir),
            "missing-source diagnostic must preserve the configured prefix: {error}"
        );
        assert!(
            !error.contains("/nix/store"),
            "missing-source diagnostic must not inject the default prefix: {error}"
        );
    }

    #[tokio::test]
    async fn custom_logical_store_prefix_controls_transitive_source_inputs() {
        const CLOSURE_SOURCE_DIGEST_BYTE: u8 = 45;
        const MISSING_CLOSURE_SOURCE_DIGEST_BYTE: u8 = 46;

        let logical_store = tempfile::tempdir().unwrap();
        let physical_store = tempfile::tempdir().unwrap();
        let logical_store_dir = logical_store.path().to_str().unwrap();
        let bs = MemoryBlobService::default();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let mut builder = Builder::new(
            bs,
            tmp_ds(),
            mock,
            test_pis(),
            physical_store.path().to_path_buf(),
            logical_store_dir,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        let mut registry = DerivationRegistry::default();
        let (_drv_path, derivation) = build_and_register("transitive-source-consumer", &[], &mut registry);
        let closure_source = make_source_path("transitive-custom-prefix-source", CLOSURE_SOURCE_DIGEST_BYTE);
        let logical_source = PathBuf::from(closure_source.to_absolute_path_with_prefix(logical_store_dir));
        std::fs::write(&logical_source, b"transitive logical source").unwrap();

        let inputs = builder
            .collect_sandbox_inputs(
                &derivation,
                &registry,
                &ResolvedSourceInputs::from_paths(vec![closure_source.clone()]),
            )
            .await
            .unwrap();
        assert!(inputs.contains_key(&closure_source), "transitive source must become a sandbox input");
        assert!(builder.store.output_node(&closure_source).is_some(), "transitive source must be ingested");

        let missing_source =
            make_source_path("missing-transitive-custom-prefix-source", MISSING_CLOSURE_SOURCE_DIGEST_BYTE);
        let error = builder
            .collect_sandbox_inputs(&derivation, &registry, &ResolvedSourceInputs::from_paths(vec![missing_source]))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(logical_store_dir), "transitive-source error must preserve the prefix: {error}");
        assert!(!error.contains("/nix/store"), "transitive-source error must not inject the default prefix: {error}");
    }

    #[tokio::test]
    async fn custom_output_dir_writes_output_there() {
        // Builder with output_dir = temp dir (not /nix/store).
        // DerivationRegistry uses /nix/store (default/logical).
        // Verifies output lands in the custom dir, not /nix/store.
        let output_tmp = tempfile::tempdir().unwrap();

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            output_tmp.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, _) = build_and_register("custom-dir-test", &[], &mut kp);

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);

        // Output should exist under the custom output dir.
        let out_info = &outcome.outputs["out"];
        let custom_abs = out_info.store_path.to_absolute_path_with_prefix(output_tmp.path().to_str().unwrap());
        assert!(PathBuf::from(&custom_abs).exists(), "output should exist at custom dir: {custom_abs}");

        // And should NOT exist at the logical /nix/store path.
        let logical_abs = out_info.store_path.to_absolute_path();
        // (Only check if /nix/store is not the output_dir, which it
        // isn't since we used a temp dir.)
        assert_ne!(output_tmp.path().to_str().unwrap(), "/nix/store", "test requires output_dir != /nix/store");
        assert!(
            !PathBuf::from(&logical_abs).exists() || logical_abs == custom_abs,
            "output should NOT exist at /nix/store: {logical_abs}"
        );
    }

    #[tokio::test]
    async fn custom_output_dir_cache_hit_via_castore() {
        // Cache hit works even with a custom output dir — castore content
        // is the authority, not disk.
        let output_tmp = tempfile::tempdir().unwrap();

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("cached-custom", &[], &mut kp);

        // Put content in castore, nothing on disk.
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"cached").await;

        let path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        use snix_store::pathinfoservice::PathInfoService;
        pis.put(path_info).await.unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            output_tmp.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(outcome.cached, "should be cached via castore");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 0, "no build needed for cached output");
    }

    // ── Root-only export tests ──────────────────────────────────

    #[tokio::test]
    async fn only_root_output_exported_to_disk() {
        // dep (non-root) → root. Only root's output should appear on disk.
        let output_tmp = tempfile::tempdir().unwrap();
        let output_dir = output_tmp.path().to_str().unwrap().to_string();

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            output_tmp.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (dep_path, dep_drv) = build_and_register("dep-lib", &[], &mut kp);
        let (root_path, root_drv) = build_and_register("root-app", &[(dep_path.clone(), "out")], &mut kp);

        let outcomes = builder.build_all(std::slice::from_ref(&root_path), &mut kp, 1).await.unwrap();

        assert_eq!(outcomes.len(), 1);
        assert!(!outcomes[0].cached);

        // Root output should exist on disk.
        let root_out = root_drv.outputs["out"].path.as_ref().unwrap();
        let root_abs = PathBuf::from(root_out.to_absolute_path_with_prefix(&output_dir));
        assert!(root_abs.exists(), "root output should be on disk");

        // Dep output should NOT exist on disk (stays in castore).
        let dep_out = dep_drv.outputs["out"].path.as_ref().unwrap();
        let dep_abs = PathBuf::from(dep_out.to_absolute_path_with_prefix(&output_dir));
        assert!(!dep_abs.exists(), "dep output should stay in castore only");
    }

    #[tokio::test]
    async fn read_only_output_dir_still_succeeds() {
        // With a non-writable output dir, builds should still succeed
        // (output lives in castore). No panic, no error.
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());

        // Use a path that doesn't exist and can't be created.
        let fake_dir = PathBuf::from("/nonexistent/read-only-store");

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            fake_dir,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = build_and_register("ro-test", &[], &mut kp);

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);
        assert!(outcome.outputs.contains_key("out"));
    }

    // ── build_all tests ─────────────────────────────────────────

    #[tokio::test]
    async fn build_all_multiple_roots_shared_dep() {
        // A (leaf) → B (root), A → C (root).
        // build_all([B, C]) should build A once, then B and C.
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (a_path, _) = build_and_register("shared", &[], &mut kp);
        let (b_path, _) = build_and_register("root-b", &[(a_path.clone(), "out")], &mut kp);
        let (c_path, _) = build_and_register("root-c", &[(a_path.clone(), "out")], &mut kp);

        let outcomes = builder.build_all(&[b_path.clone(), c_path.clone()], &mut kp, 2).await.unwrap();

        // Should return outcomes for roots only.
        assert_eq!(outcomes.len(), 2, "should return 2 root outcomes");
        let outcome_drv_names: Vec<String> = outcomes.iter().map(|o| o.drv_path.name().to_string()).collect();
        assert!(
            outcome_drv_names.iter().any(|n| n.contains("root-b")),
            "should include root-b: {outcome_drv_names:?}"
        );
        assert!(
            outcome_drv_names.iter().any(|n| n.contains("root-c")),
            "should include root-c: {outcome_drv_names:?}"
        );

        // Shared dep 'shared' should build exactly once.
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 3, "should build shared + root-b + root-c: {:?}", *recorded);
        let shared_builds = recorded.iter().filter(|args| args.iter().any(|a| a.contains("shared"))).count();
        assert_eq!(shared_builds, 1, "shared dep should build once");
    }

    #[tokio::test]
    async fn build_all_empty_roots() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let outcomes = builder.build_all(&[], &mut kp, 2).await.unwrap();
        assert!(outcomes.is_empty());
    }

    #[tokio::test]
    async fn build_all_ordering_deps_before_dependents() {
        // A (leaf) → B → C (root).
        // Build order must be A, B, C.
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (a_path, _) = build_and_register("leaf-a", &[], &mut kp);
        let (b_path, _) = build_and_register("mid-b", &[(a_path.clone(), "out")], &mut kp);
        let (c_path, _) = build_and_register("top-c", &[(b_path.clone(), "out")], &mut kp);

        let outcomes = builder.build_all(std::slice::from_ref(&c_path), &mut kp, 2).await.unwrap();

        assert_eq!(outcomes.len(), 1, "one root");
        assert!(outcomes[0].drv_path.name().contains("top-c"));

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 3);

        // Verify ordering: leaf-a before mid-b before top-c.
        let pos_a = recorded.iter().position(|args| args.iter().any(|a| a.contains("leaf-a"))).unwrap();
        let pos_b = recorded.iter().position(|args| args.iter().any(|a| a.contains("mid-b"))).unwrap();
        let pos_c = recorded.iter().position(|args| args.iter().any(|a| a.contains("top-c"))).unwrap();
        assert!(pos_a < pos_b, "leaf-a must build before mid-b");
        assert!(pos_b < pos_c, "mid-b must build before top-c");
    }

    #[tokio::test]
    async fn build_all_disjoint_trees() {
        // Two independent trees: A→B and C→D.
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (a_path, _) = build_and_register("tree1-leaf", &[], &mut kp);
        let (b_path, _) = build_and_register("tree1-root", &[(a_path.clone(), "out")], &mut kp);
        let (c_path, _) = build_and_register("tree2-leaf", &[], &mut kp);
        let (d_path, _) = build_and_register("tree2-root", &[(c_path.clone(), "out")], &mut kp);

        let outcomes = builder.build_all(&[b_path.clone(), d_path.clone()], &mut kp, 2).await.unwrap();

        assert_eq!(outcomes.len(), 2);

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 4, "all 4 nodes should build");

        // Each leaf must build before its root.
        let pos_a = recorded.iter().position(|args| args.iter().any(|a| a.contains("tree1-leaf"))).unwrap();
        let pos_b = recorded.iter().position(|args| args.iter().any(|a| a.contains("tree1-root"))).unwrap();
        let pos_c = recorded.iter().position(|args| args.iter().any(|a| a.contains("tree2-leaf"))).unwrap();
        let pos_d = recorded.iter().position(|args| args.iter().any(|a| a.contains("tree2-root"))).unwrap();
        assert!(pos_a < pos_b, "tree1-leaf before tree1-root");
        assert!(pos_c < pos_d, "tree2-leaf before tree2-root");
    }

    // ── Multi-output tests ─────────────────────────────────────────

    #[tokio::test]
    async fn multi_output_build_returns_all_outputs() {
        use crate::test_support::build_and_register_multi;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = build_and_register_multi("multi-out", &["out", "dev", "lib"], &[], &mut kp);

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);

        // Should have PathInfo for all 3 outputs.
        assert_eq!(outcome.outputs.len(), 3, "expected 3 outputs: {:?}", outcome.outputs.keys().collect::<Vec<_>>());
        assert!(outcome.outputs.contains_key("out"));
        assert!(outcome.outputs.contains_key("dev"));
        assert!(outcome.outputs.contains_key("lib"));

        // Each output should have a distinct store path.
        let paths: Vec<String> = outcome.outputs.values().map(|pi| pi.store_path.to_absolute_path()).collect();
        assert_eq!(paths.len(), 3);
        assert_ne!(paths[0], paths[1]);
        assert_ne!(paths[1], paths[2]);
        assert_ne!(paths[0], paths[2]);

        // Build should have been called exactly once.
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
    }

    #[tokio::test]
    async fn multi_output_env_has_outputs_var() {
        use crate::test_support::build_and_register_multi;

        let mut kp = DerivationRegistry::default();
        let (_drv_path, drv) = build_and_register_multi("env-test", &["out", "dev", "man"], &[], &mut kp);

        // The outputs env var should list all output names.
        let outputs_env = drv.environment.get("outputs").unwrap();
        let outputs_str = std::str::from_utf8(outputs_env.as_ref()).unwrap();
        assert_eq!(outputs_str, "out dev man");

        // Each output name should have a store path env var.
        for name in &["out", "dev", "man"] {
            let val = drv.environment.get(*name).unwrap();
            let s = std::str::from_utf8(val.as_ref()).unwrap();
            assert!(s.starts_with("/nix/store/"), "${name} should be a store path: {s}");
        }
    }

    #[tokio::test]
    async fn multi_output_distinct_store_paths() {
        use crate::test_support::build_and_register_multi;

        let mut kp = DerivationRegistry::default();
        let (_drv_path, drv) = build_and_register_multi("paths-test", &["out", "dev", "lib"], &[], &mut kp);

        let out = drv.outputs["out"].path.as_ref().unwrap().to_absolute_path();
        let dev = drv.outputs["dev"].path.as_ref().unwrap().to_absolute_path();
        let lib = drv.outputs["lib"].path.as_ref().unwrap().to_absolute_path();

        // "out" output uses the base name; others get a suffix.
        assert!(out.ends_with("-paths-test"), "out: {out}");
        assert!(dev.ends_with("-paths-test-dev"), "dev: {dev}");
        assert!(lib.ends_with("-paths-test-lib"), "lib: {lib}");

        assert_ne!(out, dev);
        assert_ne!(dev, lib);
    }

    #[tokio::test]
    async fn multi_output_dep_mounts_all_outputs() {
        // Parent depends on a multi-output dep. All outputs should be
        // available as sandbox inputs.
        use crate::test_support::build_and_register_multi;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            test_pis(),
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (dep_path, _dep_drv) = build_and_register_multi("multi-dep", &["out", "dev"], &[], &mut kp);

        // Parent depends on both "out" and "dev" of the dep.
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), Output {
            path: None,
            ca_hash: None,
        });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), "consumer".into());
        environment.insert("system".to_string(), "x86_64-linux".into());
        environment.insert("builder".to_string(), "/bin/sh".into());
        environment.insert("out".to_string(), "".into());
        environment.insert("outputs".to_string(), "out".into());

        let mut input_derivations = BTreeMap::new();
        let mut dep_outputs = BTreeSet::new();
        dep_outputs.insert("out".to_string());
        dep_outputs.insert("dev".to_string());
        input_derivations.insert(dep_path.clone(), dep_outputs);

        let mut parent_drv = Derivation {
            arguments: vec!["-c".into(), "echo consumer > $out".into()],
            builder: "/bin/sh".to_string(),
            environment,
            input_derivations,
            input_sources: BTreeSet::new(),
            outputs,
            system: "x86_64-linux".to_string(),
        };

        let hdm = parent_drv.hash_derivation_modulo(|parent_path| {
            kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
        });
        parent_drv.calculate_output_paths("consumer", &hdm).unwrap();
        let parent_drv_path = parent_drv.calculate_derivation_path("consumer").unwrap();

        let mut fake_hash = [0u8; 32];
        for (i, b) in "consumer".bytes().enumerate().take(32) {
            fake_hash[i] = b;
        }
        kp.insert(parent_drv_path.clone(), hdm, parent_drv.clone(), false, None);

        let outcome = builder.build(&parent_drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached);

        // Should have built the dep and the consumer (2 builds total).
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2, "dep + consumer: {:?}", *recorded);
    }

    #[tokio::test]
    async fn multi_output_cache_requires_all_outputs() {
        // If only some outputs are cached (PathInfo + castore),
        // the derivation is a cache miss.
        use crate::test_support::build_and_register_multi;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register_multi("partial-cache", &["out", "dev"], &[], &mut kp);

        // Put only the "out" output in castore + PathInfo. "dev" has no PathInfo.
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"cached out").await;

        let path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        use snix_store::pathinfoservice::PathInfoService;
        pis.put(path_info).await.unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        // Cache miss because "dev" has no PathInfo.
        assert!(!outcome.cached, "partial cache should not count as hit");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "should rebuild");
    }

    // ── Remote substitution tests ─────────────────────────────────

    #[tokio::test]
    async fn remote_cache_hit_skips_build() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let local_pis = test_pis();
        let remote_pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("remote-hit", &[], &mut kp);

        // Put content in castore + remote PathInfo.
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"remote content").await;

        let path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 14,
            nar_sha256: [1u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        use snix_store::pathinfoservice::PathInfoService as _;
        remote_pis.put(path_info).await.unwrap();

        let remote: Arc<dyn snix_store::pathinfoservice::PathInfoService> = Arc::new(remote_pis);
        let mut builder = Builder::with_state_dir(
            Arc::new(bs) as Arc<dyn BlobService>,
            Arc::new(ds) as Arc<dyn DirectoryService>,
            mock,
            Arc::new(local_pis) as Arc<dyn snix_store::pathinfoservice::PathInfoService>,
            PathBuf::from("/nix/store"),
            None,
            Some(remote),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(outcome.cached, "should be cached via remote substitution");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 0, "should NOT call do_build");
    }

    #[tokio::test]
    async fn remote_signed_cache_hit_verifies_and_skips_build() {
        use snix_store::pathinfoservice::PathInfoService as _;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let local_pis = test_pis();
        let remote_pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("remote-signed-hit", &[], &mut kp);

        let remote_keypair = crate::signing::generate_keypair().0;
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"remote signed content").await;
        let mut path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 21,
            nar_sha256: [4u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        crate::signing::sign_pathinfo(&mut path_info, &remote_keypair.signing_key);
        remote_pis.put(path_info).await.unwrap();

        let trusted_keys = crate::signing::build_trusted_keys(
            &test_keypair(),
            Some(std::slice::from_ref(&remote_keypair.verifying_key)),
        );
        let remote: Arc<dyn snix_store::pathinfoservice::PathInfoService> = Arc::new(remote_pis);
        let mut builder = Builder::with_state_dir(
            Arc::new(bs) as Arc<dyn BlobService>,
            Arc::new(ds) as Arc<dyn DirectoryService>,
            mock,
            Arc::new(local_pis) as Arc<dyn snix_store::pathinfoservice::PathInfoService>,
            PathBuf::from("/nix/store"),
            None,
            Some(remote),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            trusted_keys,
            false,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(outcome.cached, "signed remote substitution should verify and skip build");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 0, "should NOT call do_build when remote signature is trusted");
    }

    #[tokio::test]
    async fn unsigned_remote_path_rejected_without_trust_unsigned() {
        use snix_store::pathinfoservice::PathInfoService as _;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let local_pis = test_pis();
        let remote_pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("remote-unsigned", &[], &mut kp);

        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"remote unsigned content").await;
        let path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 23,
            nar_sha256: [5u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        remote_pis.put(path_info).await.unwrap();

        let remote: Arc<dyn snix_store::pathinfoservice::PathInfoService> = Arc::new(remote_pis);
        let mut builder = Builder::with_state_dir(
            Arc::new(bs) as Arc<dyn BlobService>,
            Arc::new(ds) as Arc<dyn DirectoryService>,
            mock,
            Arc::new(local_pis) as Arc<dyn snix_store::pathinfoservice::PathInfoService>,
            PathBuf::from("/nix/store"),
            None,
            Some(remote),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached, "unsigned remote path must be rejected when trust_unsigned is false");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "builder should fall through to local build");
    }

    #[tokio::test]
    async fn remote_miss_falls_through_to_build() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let local_pis = test_pis();
        // Remote is empty — no PathInfo.
        let remote_pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = build_and_register("remote-miss", &[], &mut kp);

        let remote: Arc<dyn snix_store::pathinfoservice::PathInfoService> = Arc::new(remote_pis);
        let mut builder = Builder::with_state_dir(
            Arc::new(bs) as Arc<dyn BlobService>,
            Arc::new(ds) as Arc<dyn DirectoryService>,
            mock,
            Arc::new(local_pis) as Arc<dyn snix_store::pathinfoservice::PathInfoService>,
            PathBuf::from("/nix/store"),
            None,
            Some(remote),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached, "should build locally on remote miss");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "should call do_build");
    }

    #[tokio::test]
    async fn remote_hit_persisted_to_local() {
        // After a remote cache hit, the PathInfo is written to the
        // local pathinfo service. A second build should hit local.
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let remote_pis = test_pis();

        // Wrap local PIS in Arc so both builders share it.
        let local_pis = Arc::new(test_pis());

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("persist-local", &[], &mut kp);

        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"persist me").await;

        let path_info = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 10,
            nar_sha256: [2u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        use snix_store::pathinfoservice::PathInfoService as _;
        remote_pis.put(path_info).await.unwrap();

        let remote: Arc<dyn snix_store::pathinfoservice::PathInfoService> = Arc::new(remote_pis);
        let (mock1, _) = MockBuildService::new(bs.clone());
        let mut builder = Builder::with_state_dir(
            Arc::new(bs.clone()) as Arc<dyn BlobService>,
            Arc::new(ds.clone()) as Arc<dyn DirectoryService>,
            mock1,
            Arc::new(local_pis.clone()) as Arc<dyn snix_store::pathinfoservice::PathInfoService>,
            PathBuf::from("/nix/store"),
            None,
            Some(remote),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        // First build: remote hit.
        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(outcome.cached);

        // Second build: fresh builder with NO remote. Local should have it.
        let (mock2, calls2) = MockBuildService::new(bs.clone());
        let mut builder2 = Builder::new(
            bs,
            ds,
            mock2,
            local_pis,
            PathBuf::from("/nix/store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let outcome2 = builder2.build(&drv_path, &mut kp).await.unwrap();
        assert!(outcome2.cached, "should hit local cache after write-through");

        let recorded2 = calls2.lock().unwrap();
        assert_eq!(recorded2.len(), 0, "no build on second pass");
    }

    #[tokio::test]
    async fn fod_skips_remote_cache() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let local_pis = test_pis();
        let remote_pis = test_pis();

        // Build a FOD derivation (has ca_hash on the output).
        let mut kp = DerivationRegistry::default();
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), nix_compat::derivation::Output {
            path: None,
            ca_hash: Some(nix_compat::nixhash::CAHash::Flat(nix_compat::nixhash::NixHash::Sha256([42u8; 32]))),
        });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), "fod-test".into());
        environment.insert("system".to_string(), "x86_64-linux".into());
        environment.insert("builder".to_string(), "/bin/sh".into());
        environment.insert("out".to_string(), "".into());
        environment.insert("outputs".to_string(), "out".into());

        let mut drv = nix_compat::derivation::Derivation {
            arguments: vec!["-c".into(), "echo fod > $out".into()],
            builder: "/bin/sh".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "x86_64-linux".to_string(),
        };

        let hdm = drv.hash_derivation_modulo(|_| panic!("no input drvs"));
        drv.calculate_output_paths("fod-test", &hdm).unwrap();
        let drv_path = drv.calculate_derivation_path("fod-test").unwrap();

        let mut fake_hash = [0u8; 32];
        for (i, b) in "fod-test".bytes().enumerate().take(32) {
            fake_hash[i] = b;
        }
        kp.insert(drv_path.clone(), hdm, drv.clone(), false, None);

        // Put PathInfo in remote for the FOD output path.
        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let node = put_blob(&bs, b"fod content").await;
        let pi = PathInfo {
            store_path: out_path.clone(),
            node,
            references: vec![],
            nar_size: 11,
            nar_sha256: [3u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        use snix_store::pathinfoservice::PathInfoService as _;
        remote_pis.put(pi).await.unwrap();

        let remote: Arc<dyn snix_store::pathinfoservice::PathInfoService> = Arc::new(remote_pis);
        let mut builder = Builder::with_state_dir(
            Arc::new(bs) as Arc<dyn BlobService>,
            Arc::new(ds) as Arc<dyn DirectoryService>,
            mock,
            Arc::new(local_pis) as Arc<dyn snix_store::pathinfoservice::PathInfoService>,
            PathBuf::from("/nix/store"),
            None,
            Some(remote),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        // FOD should bypass remote and attempt a local build.
        // The build itself may fail (mock output won't match ca_hash)
        // but the critical assertion is that do_build was called,
        // proving substitution was skipped.
        let _result = builder.build(&drv_path, &mut kp).await;

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "FOD should trigger sandbox build, not substitution");
    }

    /// A PathInfoService that always fails on get().
    struct FailingRemoteService;

    #[async_trait]
    impl snix_store::pathinfoservice::PathInfoService for FailingRemoteService {
        async fn get(&self, _digest: [u8; 20]) -> Result<Option<PathInfo>, snix_store::pathinfoservice::Error> {
            Err(Box::new(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "simulated network error")))
        }
        async fn put(&self, _pi: PathInfo) -> Result<PathInfo, snix_store::pathinfoservice::Error> {
            unimplemented!()
        }
        fn list(&self) -> futures::stream::BoxStream<'static, Result<PathInfo, snix_store::pathinfoservice::Error>> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn remote_error_treated_as_miss() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, calls) = MockBuildService::new(bs.clone());
        let local_pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = build_and_register("remote-err", &[], &mut kp);

        let remote: Arc<dyn snix_store::pathinfoservice::PathInfoService> = Arc::new(FailingRemoteService);
        let mut builder = Builder::with_state_dir(
            Arc::new(bs) as Arc<dyn BlobService>,
            Arc::new(ds) as Arc<dyn DirectoryService>,
            mock,
            Arc::new(local_pis) as Arc<dyn snix_store::pathinfoservice::PathInfoService>,
            PathBuf::from("/nix/store"),
            None,
            Some(remote),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        // Remote error should be swallowed — build proceeds.
        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();
        assert!(!outcome.cached, "should build locally on remote error");

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "should call do_build");
    }

    // ── Blob persistence across Builder instances ─────────────

    /// Helper: write bytes into an ObjectStoreBlobService-backed store.
    async fn put_blob_obj(bs: &snix_castore::blobservice::ObjectStoreBlobService, content: &[u8]) -> Node {
        let mut writer = BlobService::open_write(bs).await;
        writer.write_all(content).await.unwrap();
        let digest = writer.close().await.unwrap();
        Node::File {
            digest,
            size: content.len() as u64,
            executable: false,
        }
    }

    #[tokio::test]
    async fn persistent_blob_cache_hit_across_builder_instances() {
        use snix_castore::blobservice::ObjectStoreBlobService;
        use snix_store::pathinfoservice::PathInfoService;
        use snix_store::pathinfoservice::RedbPathInfoService;
        use snix_store::pathinfoservice::RedbPathInfoServiceConfig;

        let tmp = tempfile::tempdir().unwrap();
        let blob_dir = tmp.path().join("blobs");
        let pis_path = tmp.path().join("pathinfo.redb");
        std::fs::create_dir_all(&blob_dir).unwrap();

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("persist-test", &[], &mut kp);
        let out_path = drv.outputs["out"].path.as_ref().unwrap();

        // --- First Builder instance: populate castore + pathinfo ---
        {
            let bs = std::sync::Arc::new(ObjectStoreBlobService::new_local(&blob_dir).unwrap());
            let pis = RedbPathInfoService::new("test".to_string(), RedbPathInfoServiceConfig {
                path: Some(pis_path.clone()),
                read_only: false,
                cache_size: None,
            })
            .await
            .unwrap();

            let node = put_blob_obj(&bs, b"persistent content").await;

            let path_info = PathInfo {
                store_path: out_path.clone(),
                node,
                references: vec![],
                nar_size: 0,
                nar_sha256: [0u8; 32],
                signatures: vec![],
                deriver: Some(drv_path.clone()),
                ca: None,
            };
            pis.put(path_info).await.unwrap();
            // Builder and services dropped here
        }

        // --- Second Builder instance: same dirs, fresh services ---
        {
            let bs = std::sync::Arc::new(ObjectStoreBlobService::new_local(&blob_dir).unwrap());
            let ds = tmp_ds();
            let (mock, calls) = MockBuildService::new(MemoryBlobService::default());
            let pis = RedbPathInfoService::new("test".to_string(), RedbPathInfoServiceConfig {
                path: Some(pis_path.clone()),
                read_only: false,
                cache_size: None,
            })
            .await
            .unwrap();

            let mut builder = Builder::new(
                bs,
                ds,
                mock,
                pis,
                PathBuf::from("/nix/store"),
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                true,
                false,
            );

            let mut kp2 = DerivationRegistry::default();
            let (drv_path2, _) = build_and_register("persist-test", &[], &mut kp2);

            let outcome = builder.build(&drv_path2, &mut kp2).await.unwrap();
            assert!(outcome.cached, "should be cached from persistent blob store");

            let recorded = calls.lock().unwrap();
            assert_eq!(recorded.len(), 0, "should NOT call do_build — blobs persisted on disk",);
        }
    }

    // ── Fetcher through DispatchBuildService + finish_build ──────────────
    //
    // These verify that fetcher derivations flow through the full
    // prepare → DispatchBuildService → FetchBuildService → finish_build
    // pipeline for both flat and recursive (NAR) hash modes.

    /// Build a fetchurl-style derivation. No `unpack` flag set.
    fn make_fetcher_drv_for_build(
        name: &str,
        url: &str,
        ca_hash: Option<nix_compat::nixhash::CAHash>,
        kp: &mut DerivationRegistry,
    ) -> (StorePath<String>, Derivation) {
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), Output { path: None, ca_hash });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), name.into());
        environment.insert("system".to_string(), "builtin".into());
        environment.insert("builder".to_string(), "builtin:fetchurl".into());
        environment.insert("url".to_string(), url.into());
        environment.insert("out".to_string(), "".into());

        let mut drv = Derivation {
            arguments: vec![],
            builder: "builtin:fetchurl".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "builtin".to_string(),
        };
        let hdm = drv.hash_derivation_modulo(|_| panic!("no parent"));
        drv.calculate_output_paths(name, &hdm).unwrap();
        let drv_path = drv.calculate_derivation_path(name).unwrap();
        kp.insert(drv_path.clone(), hdm, drv.clone(), false, None);
        (drv_path, drv)
    }

    /// Build a fetchurl-style derivation with `unpack=1` (tarball mode).
    /// Uses `CAHash::Nar` for recursive hash verification.
    fn make_fetcher_drv_for_build_unpack(
        name: &str,
        url: &str,
        ca_hash: Option<nix_compat::nixhash::CAHash>,
        kp: &mut DerivationRegistry,
    ) -> (StorePath<String>, Derivation) {
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), Output { path: None, ca_hash });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), name.into());
        environment.insert("system".to_string(), "builtin".into());
        environment.insert("builder".to_string(), "builtin:fetchurl".into());
        environment.insert("url".to_string(), url.into());
        environment.insert("unpack".to_string(), "1".into());
        environment.insert("out".to_string(), "".into());

        let mut drv = Derivation {
            arguments: vec![],
            builder: "builtin:fetchurl".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "builtin".to_string(),
        };
        let hdm = drv.hash_derivation_modulo(|_| panic!("no parent"));
        drv.calculate_output_paths(name, &hdm).unwrap();
        let drv_path = drv.calculate_derivation_path(name).unwrap();
        kp.insert(drv_path.clone(), hdm, drv.clone(), false, None);
        (drv_path, drv)
    }

    /// Create a gzipped tarball with a single file, return the path.
    fn create_test_tarball(file_name: &str, content: &[u8]) -> tempfile::NamedTempFile {
        let tmp_src = tempfile::tempdir().unwrap();
        let inner = tmp_src.path().join("project-v1");
        std::fs::create_dir(&inner).unwrap();
        std::fs::write(inner.join(file_name), content).unwrap();

        let tar_file = tempfile::NamedTempFile::new().unwrap();
        {
            let gz = flate2::write::GzEncoder::new(
                std::fs::File::create(tar_file.path()).unwrap(),
                flate2::Compression::fast(),
            );
            let mut builder = tar::Builder::new(gz);
            builder.append_dir_all("project-v1", &inner).unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        tar_file
    }

    /// Compute the NAR sha256 of a tarball's unpacked content, using
    /// the same extract+ingest path that FetchBuildService uses.
    async fn nar_sha256_of_tarball(tarball_path: &std::path::Path) -> [u8; 32] {
        let extract_dir = tempfile::tempdir().unwrap();
        let url = format!("file://{}", tarball_path.display());
        crate::fetcher::fetch_and_unpack(&url, extract_dir.path().to_str().unwrap()).unwrap();

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let node =
            snix_castore::import::fs::ingest_path::<_, _, _, &[u8]>(bs.clone(), ds.clone(), extract_dir.path(), None)
                .await
                .unwrap();

        use snix_store::nar::NarCalculationService;
        let renderer = snix_store::nar::SimpleRenderer::new(
            std::sync::Arc::new(bs) as std::sync::Arc<dyn snix_castore::blobservice::BlobService>,
            std::sync::Arc::new(ds) as std::sync::Arc<dyn snix_castore::directoryservice::DirectoryService>,
        );
        let (_size, sha256) = renderer.calculate_nar(&node).await.unwrap();
        sha256
    }

    /// A mock sandbox service that panics if called. Proves the
    /// DispatchBuildService never routes fetcher requests here.
    struct PanicSandboxService;

    #[async_trait]
    impl BuildService for PanicSandboxService {
        async fn do_build(&self, _request: BuildRequest) -> std::io::Result<BuildResult> {
            panic!("sandbox service must NOT be called for fetcher derivations");
        }
    }

    fn restricted_fetch_test_builder(
        blob_service: MemoryBlobService,
        directory_service: RedbDirectoryService,
        output_dir: &Path,
    ) -> (
        Builder<
            crate::dispatch_build_service::DispatchBuildService<
                crate::fetch_build_service::FetchBuildService,
                PanicSandboxService,
            >,
        >,
        crunch_store::OutputLookup,
        crunch_store::RootRegistry,
    ) {
        let store = crunch_store::StoreHandle::from_services_with_store_dir(
            crunch_store::StoreBackend::Snix,
            crunch_store::StoreHandleServices {
                blob_service: Arc::new(blob_service),
                directory_service: Arc::new(directory_service),
                pathinfo_service: Arc::new(test_pis()),
                remote_pathinfo: None,
                state_dir: output_dir.join("state"),
                output_dir_str: output_dir.to_string_lossy().into_owned(),
                publishers: Vec::new(),
            },
            nix_compat::store_path::STORE_DIR.to_string(),
        )
        .unwrap();
        let crunch_store::PipelineStoreParts {
            build_store,
            action_results,
            slice_admission,
            build_service_store,
            output_lookup,
            root_registry,
        } = store.into_pipeline_store_parts();
        let fetch_service = crate::fetch_build_service::FetchBuildService::new(build_service_store);
        let dispatch = crate::dispatch_build_service::DispatchBuildService::new(fetch_service, PanicSandboxService);
        let builder = Builder::from_store_parts(
            crunch_store::BuilderStoreParts {
                build_store,
                action_results,
                slice_admission,
            },
            dispatch,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        (builder, output_lookup, root_registry)
    }

    #[tokio::test]
    async fn fetcher_through_dispatch_service_hash_match() {
        use nix_compat::nixhash::CAHash;
        use nix_compat::nixhash::NixHash;
        use sha2::Digest;

        let content = b"fetcher integration test content";
        let digest: [u8; 32] = sha2::Sha256::digest(content).into();
        let ca = CAHash::Flat(NixHash::Sha256(digest));

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), content).unwrap();
        let url = format!("file://{}", tmp.path().display());

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();

        // DispatchBuildService wrapping FetchBuildService + PanicSandboxService.
        // If DispatchBuildService ever routes the fetcher to the sandbox,
        // PanicSandboxService will panic and fail the test.
        let fetch_svc = test_fetch_build_service(bs.clone(), ds.clone());
        let dispatch = crate::dispatch_build_service::DispatchBuildService::new(fetch_svc, PanicSandboxService);

        let output_dir = tempfile::tempdir().unwrap();
        let mut builder = Builder::new(
            bs,
            ds,
            dispatch,
            test_pis(),
            output_dir.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = make_fetcher_drv_for_build("fetch-hash-match", &url, Some(ca), &mut kp);

        // Build through the full prepare → dispatch → finish pipeline.
        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();

        // finish_build verified the FOD hash (would have returned
        // Error::FodHashMismatch otherwise) and persisted PathInfo.
        assert!(!outcome.cached, "first build should not be cached");
        assert!(outcome.outputs.contains_key("out"), "must produce 'out' output");
        let path_info = &outcome.outputs["out"];
        assert!(path_info.nar_size > 0, "PathInfo must have non-zero NAR size");
        // The CA field must match the declared flat hash.
        assert!(path_info.ca.is_some(), "PathInfo must have CA field for FOD output",);
        let reports = builder.take_network_policy_reports();
        assert_eq!(reports.len(), 1, "fetcher build should report one network-policy boundary");
        assert_eq!(reports[0].action_name, "fetch-hash-match");
        assert_eq!(reports[0].mode, crate::NETWORK_MODE_FIXED_OUTPUT_FETCHER);
        assert_eq!(reports[0].result, crate::NETWORK_RESULT_ALLOWED);
        let fixed_output = reports[0].fixed_output.as_ref().expect("fixed-output network declaration");
        assert_eq!(fixed_output.url.as_deref(), Some(url.as_str()));
        assert_eq!(fixed_output.retry_policy, crate::NETWORK_RETRY_POLICY_BOUNDED_TRANSIENT_FETCH);
    }

    #[tokio::test]
    async fn fetcher_through_dispatch_service_hash_mismatch() {
        use nix_compat::nixhash::CAHash;
        use nix_compat::nixhash::NixHash;

        use crate::worker::Worker;

        // Deliberately wrong hash.
        let wrong_hash = CAHash::Flat(NixHash::Sha256([0xAA; 32]));

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), b"mismatch test content").unwrap();
        let url = format!("file://{}", tmp.path().display());

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let output_dir = tempfile::tempdir().unwrap();
        let (mut builder, output_lookup, root_registry) = restricted_fetch_test_builder(bs, ds, output_dir.path());

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) = make_fetcher_drv_for_build("fetch-hash-mismatch", &url, Some(wrong_hash), &mut kp);

        // Use Worker directly to access FailedGoal.error (build_all
        // wraps it into a generic Store error).
        let mut worker = Worker::new(1);
        worker.want(&drv_path, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();

        // No successful outcomes.
        assert!(result.outcomes.is_empty(), "mismatch build must not succeed: {:?}", result.outcomes,);

        // Exactly one failure.
        assert_eq!(result.failed.len(), 1, "exactly one root must fail");
        let err_str = &result.failed[0].error;

        // Verify the error is specifically a FOD hash mismatch from
        // verify_fod_hash in finish_build, not a generic build failure.
        assert!(
            err_str.contains("FOD hash mismatch"),
            "error must be a FOD hash mismatch from verify_fod_hash, got: {err_str}"
        );
        // Verify expected hash is reported (the [0xAA; 32] we declared).
        assert!(
            err_str.contains("expected sha256-"),
            "error must report expected hash in SRI format, got: {err_str}"
        );
        // Verify actual hash is reported.
        assert!(err_str.contains(", got sha256-"), "error must report actual hash in SRI format, got: {err_str}");

        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let persisted_path_info = output_lookup.find(out_path).await.unwrap();
        let persisted_roots = root_registry.list().unwrap();
        let physical_output = PathBuf::from(out_path.to_absolute_path_with_prefix(output_dir.path().to_str().unwrap()));
        let action_ref = action_ref_for_derivation(&drv, nix_compat::store_path::STORE_DIR);
        let state_dir = output_dir.path().join("state");
        let local_results = crunch_store::LocalActionResultStore::new(&state_dir);
        let lookup = crunch_store::ActionResultStore::lookup(&local_results, &action_ref).await.unwrap();

        assert!(builder.store.output_node(out_path).is_none(), "output_nodes must NOT contain the mismatched output");
        assert!(persisted_path_info.is_none(), "mismatched output must not publish PathInfo");
        assert!(!physical_output.exists(), "mismatched output bytes must not be materialized");
        assert!(builder.store.get_artifact_attestation(out_path).await.unwrap().is_none());
        assert!(persisted_roots.is_empty(), "mismatched output must not publish roots");
        assert!(lookup.records.is_empty(), "mismatched output must not publish action results");
        assert!(lookup.index.result_refs.is_empty(), "mismatched output must not publish action-result indexes");
        assert!(!builder.take_action_result_reports().iter().any(|report| report.phase == "publication"));
    }

    // ── Recursive (NAR) fetcher tests ─────────────────────────────

    #[tokio::test]
    async fn fetcher_recursive_through_dispatch_hash_match() {
        use nix_compat::nixhash::CAHash;
        use nix_compat::nixhash::NixHash;

        // Create a tarball and pre-compute its NAR sha256.
        let tarball = create_test_tarball("hello.txt", b"recursive test content");
        let nar_sha256 = nar_sha256_of_tarball(tarball.path()).await;
        let ca = CAHash::Nar(NixHash::Sha256(nar_sha256));
        let url = format!("file://{}", tarball.path().display());

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();

        let fetch_svc = test_fetch_build_service(bs.clone(), ds.clone());
        let dispatch = crate::dispatch_build_service::DispatchBuildService::new(fetch_svc, PanicSandboxService);

        let output_dir = tempfile::tempdir().unwrap();
        let mut builder = Builder::new(
            bs,
            ds,
            dispatch,
            test_pis(),
            output_dir.path().to_path_buf(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let mut kp = DerivationRegistry::default();
        let (drv_path, _drv) = make_fetcher_drv_for_build_unpack("fetch-recursive-match", &url, Some(ca), &mut kp);

        let outcome = builder.build(&drv_path, &mut kp).await.unwrap();

        assert!(!outcome.cached);
        assert!(outcome.outputs.contains_key("out"));
        let path_info = &outcome.outputs["out"];
        assert!(path_info.nar_size > 0);
        // CA must be NAR (recursive), not Flat.
        match &path_info.ca {
            Some(nix_compat::nixhash::CAHash::Nar(NixHash::Sha256(h))) => {
                assert_eq!(h, &nar_sha256, "persisted CA hash must match declared NAR hash");
            }
            other => panic!("expected CAHash::Nar(Sha256), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fetcher_recursive_through_dispatch_hash_mismatch() {
        use nix_compat::nixhash::CAHash;
        use nix_compat::nixhash::NixHash;

        use crate::worker::Worker;

        // Tarball with wrong NAR hash.
        let tarball = create_test_tarball("data.txt", b"recursive mismatch content");
        let wrong_ca = CAHash::Nar(NixHash::Sha256([0xBB; 32]));
        let url = format!("file://{}", tarball.path().display());

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let output_dir = tempfile::tempdir().unwrap();
        let (mut builder, output_lookup, root_registry) = restricted_fetch_test_builder(bs, ds, output_dir.path());

        let mut kp = DerivationRegistry::default();
        let (drv_path, drv) =
            make_fetcher_drv_for_build_unpack("fetch-recursive-mismatch", &url, Some(wrong_ca), &mut kp);

        let mut worker = Worker::new(1);
        worker.want(&drv_path, &kp, true).unwrap();
        let result = worker.run(&mut builder, &mut kp).await.unwrap();

        assert!(result.outcomes.is_empty());
        assert_eq!(result.failed.len(), 1);
        let err_str = &result.failed[0].error;

        assert!(
            err_str.contains("FOD hash mismatch"),
            "recursive mismatch must report FOD hash mismatch, got: {err_str}"
        );
        assert!(err_str.contains("expected sha256-"), "must report expected NAR hash in SRI, got: {err_str}");
        assert!(err_str.contains(", got sha256-"), "must report actual NAR hash in SRI, got: {err_str}");

        let out_path = drv.outputs["out"].path.as_ref().unwrap();
        let persisted_path_info = output_lookup.find(out_path).await.unwrap();
        let persisted_roots = root_registry.list().unwrap();
        let physical_output = PathBuf::from(out_path.to_absolute_path_with_prefix(output_dir.path().to_str().unwrap()));
        let action_ref = action_ref_for_derivation(&drv, nix_compat::store_path::STORE_DIR);
        let state_dir = output_dir.path().join("state");
        let local_results = crunch_store::LocalActionResultStore::new(&state_dir);
        let lookup = crunch_store::ActionResultStore::lookup(&local_results, &action_ref).await.unwrap();

        assert!(
            builder.store.output_node(out_path).is_none(),
            "output_nodes must NOT contain the mismatched recursive output"
        );
        assert!(persisted_path_info.is_none(), "mismatched recursive output must not publish PathInfo");
        assert!(!physical_output.exists(), "mismatched recursive output bytes must not be materialized");
        assert!(builder.store.get_artifact_attestation(out_path).await.unwrap().is_none());
        assert!(persisted_roots.is_empty(), "mismatched recursive output must not publish roots");
        assert!(lookup.records.is_empty(), "mismatched recursive output must not publish action results");
        assert!(lookup.index.result_refs.is_empty(), "mismatched output must not publish action-result indexes");
        assert!(!builder.take_action_result_reports().iter().any(|report| report.phase == "publication"));
    }

    struct ObstructActionResultPublication {
        inner: MockBuildService,
        publication_root: PathBuf,
        remaining_builds: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl BuildService for ObstructActionResultPublication {
        async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
            let result = self.inner.do_build(request).await?;
            if self.remaining_builds.fetch_sub(1, AtomicOrdering::SeqCst) == 1 {
                // Resolve and admit any CA parents first, then obstruct only
                // the selected completed build's real publication attempt.
                std::fs::create_dir_all(self.publication_root.parent().unwrap())?;
                if self.publication_root.exists() {
                    std::fs::rename(&self.publication_root, self.publication_root.with_extension("preserved"))?;
                }
                std::fs::write(&self.publication_root, b"not a publication directory")?;
            }
            Ok(result)
        }
    }

    // r[verify mantle.io_fault.verification] Exercise the real local publisher
    // through build completion. Adapter injection tests cover write/fsync;
    // this filesystem obstruction covers their orchestration policy boundary.
    #[tokio::test]
    async fn io_fault_publication_is_diagnostic_only_for_ordinary_builds() {
        for (ca_required, resolved_intermediate) in [(false, false), (true, false), (true, true)] {
            let temp = tempfile::tempdir().unwrap();
            let state_dir = temp.path().join("state");
            let blobs = MemoryBlobService::default();
            let (service, calls) = MockBuildService::new(blobs.clone());
            let local_results = crunch_store::LocalActionResultStore::new(&state_dir);
            let failure_build = if resolved_intermediate { 2 } else { 1 };
            let service = ObstructActionResultPublication {
                inner: service,
                publication_root: local_results.root().to_path_buf(),
                remaining_builds: std::sync::atomic::AtomicUsize::new(failure_build),
            };
            let mut builder = Builder::with_state_dir(
                Arc::new(blobs),
                Arc::new(tmp_ds()),
                service,
                Arc::new(test_pis()),
                temp.path().join("store"),
                Some(state_dir.clone()),
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );

            let mut registry = DerivationRegistry::default();
            let (producer, _) = if ca_required {
                build_and_register_ca("publication-ca", &mut registry)
            } else {
                build_and_register("publication-ia", &[], &mut registry)
            };
            let root = if ca_required {
                let intermediate = register_ca_dependent("publication-consumer", &producer, &mut registry);
                if resolved_intermediate {
                    build_and_register("publication-grandchild", &[(intermediate, "out")], &mut registry).0
                } else {
                    intermediate
                }
            } else {
                producer.clone()
            };
            let mut worker = crate::worker::Worker::new(1);
            worker.want(&root, &registry, true).unwrap();
            let result = worker.run(&mut builder, &mut registry).await.unwrap();
            let reports = builder.take_action_result_reports();
            let build_count = calls.lock().map(|recorded| recorded.len()).expect("build request log");
            assert_eq!(build_count, failure_build, "no dependent may consume an unpublished CA-required output");
            if ca_required {
                assert!(result.outcomes.is_empty());
                assert!(
                    result.failed.iter().any(|failure| {
                        failure.origin_error.contains("ca-realisation-untrusted: action-result-publication-create-dir:")
                            && failure.error_class == crate::BuildFailureClass::CacheVerification
                            && failure.phase == crate::BuildFailurePhase::Build
                    }),
                    "{:?}",
                    result.failed
                );
                let published: Vec<_> = reports.iter().filter(|report| report.phase == "publication").collect();
                if resolved_intermediate {
                    // The floating parent was already signed and published;
                    // the IA intermediate must not get a successful report.
                    assert_eq!(published.len(), 1);
                    assert_eq!(
                        published[0].action_ref,
                        action_ref_for_derivation(
                            &registry.get_by_drv_path(&producer.to_absolute_path()).unwrap().derivation,
                            nix_compat::store_path::STORE_DIR,
                        )
                    );
                    assert!(published[0].diagnostics.is_empty());
                } else {
                    assert!(published.is_empty());
                }
            } else {
                assert!(result.failed.is_empty(), "{:?}", result.failed);
                let outcome = result.outcomes.iter().find(|outcome| outcome.drv_path == producer).unwrap();
                assert!(!outcome.cached);
                assert!(outcome.outputs.contains_key("out"));
                let publication = reports.iter().find(|report| report.phase == "publication").unwrap();
                assert!(
                    publication
                        .diagnostics
                        .iter()
                        .any(|diagnostic| { diagnostic.starts_with("action-result-publication-create-dir:") })
                );
            }
        }
    }

    fn make_sized_pool_closure_derivation(
        index: usize,
        payload_len: usize,
        fixed_output: bool,
        registry: &mut DerivationRegistry,
    ) -> (String, Arc<Derivation>, usize) {
        let name = format!("pool-closure-{index:02}");
        let (_, mut drv) = build_and_register(&name, &[], registry);
        for output in drv.outputs.values_mut() {
            output.path = None;
            if fixed_output {
                output.ca_hash =
                    Some(nix_compat::nixhash::CAHash::Flat(nix_compat::nixhash::NixHash::Sha256([0u8; 32])));
            }
        }
        drv.environment.insert("out".to_owned(), bstr::BString::from(""));
        drv.arguments[1] = format!("echo {name} {} > $out", "a".repeat(payload_len));
        let hdm = drv.hash_derivation_modulo(|parent| {
            registry.get_hdm_by_drv_path(&parent.to_absolute_path()).expect("parent should be in registry")
        });
        drv.calculate_output_paths(&name, &hdm).unwrap();
        let drv_path = drv.calculate_derivation_path(&name).unwrap();
        let abs = drv_path.to_absolute_path();
        let json_len = serde_json::to_string(&drv).unwrap().len();
        registry.insert(drv_path, hdm, drv.clone(), false, None);
        (abs, Arc::new(drv), json_len)
    }

    #[test]
    fn build_pool_closure_entries_bounds_total_bytes_at_limit() {
        use crate::distributed::MAX_POOL_GOAL_CLOSURE_BYTES;

        let prefix_count = 64_usize;
        let prefix_payload_len = 1_032_000_usize;

        for (target_offset, expect_all_65) in [
            (MAX_POOL_GOAL_CLOSURE_BYTES - 1, true),
            (MAX_POOL_GOAL_CLOSURE_BYTES, true),
            (MAX_POOL_GOAL_CLOSURE_BYTES + 1, false),
        ] {
            let mut registry = DerivationRegistry::default();
            let mut collected = Vec::with_capacity(prefix_count + 1);
            let mut prefix_bytes = 0_usize;
            for idx in 0..prefix_count {
                let (abs, drv, json_len) =
                    make_sized_pool_closure_derivation(idx, prefix_payload_len, false, &mut registry);
                prefix_bytes += json_len;
                collected.push((abs, drv));
            }
            let mut base_64_registry = DerivationRegistry::default();
            let (_, _, base_len_64) = make_sized_pool_closure_derivation(prefix_count, 0, true, &mut base_64_registry);
            let remaining = target_offset.checked_sub(prefix_bytes).unwrap();
            let last_payload = remaining.checked_sub(base_len_64).unwrap();
            let (last_abs, last_drv, last_json_len) =
                make_sized_pool_closure_derivation(prefix_count, last_payload, true, &mut registry);
            assert_eq!(prefix_bytes + last_json_len, target_offset);
            collected.push((last_abs, last_drv));

            let entries = build_pool_closure_entries(&collected, &registry, nix_compat::store_path::STORE_DIR);
            let emitted_bytes: usize = entries.iter().map(|entry| entry.derivation_json.len()).sum();
            assert!(emitted_bytes <= MAX_POOL_GOAL_CLOSURE_BYTES);
            if expect_all_65 {
                assert_eq!(entries.len(), prefix_count + 1);
                assert_eq!(emitted_bytes, target_offset);
            } else {
                assert_eq!(entries.len(), prefix_count);
                assert_eq!(emitted_bytes, prefix_bytes);
            }
        }
    }

    struct SequencePathInfoService {
        queues: Arc<Mutex<HashMap<[u8; 20], std::collections::VecDeque<PathInfo>>>>,
    }

    impl SequencePathInfoService {
        fn new() -> Self {
            Self {
                queues: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        fn push(&self, path_info: PathInfo) {
            self.queues.lock().unwrap().entry(*path_info.store_path.digest()).or_default().push_back(path_info);
        }
    }

    #[async_trait]
    impl PathInfoService for SequencePathInfoService {
        async fn get(&self, digest: [u8; 20]) -> Result<Option<PathInfo>, pathinfoservice::Error> {
            let mut guard = self.queues.lock().unwrap();
            let Some(queue) = guard.get_mut(&digest) else {
                return Ok(None);
            };
            if queue.len() > 1 {
                Ok(queue.pop_front())
            } else {
                Ok(queue.front().cloned())
            }
        }

        async fn put(&self, path_info: PathInfo) -> Result<PathInfo, pathinfoservice::Error> {
            self.push(path_info.clone());
            Ok(path_info)
        }

        fn list(&self) -> futures::stream::BoxStream<'static, Result<PathInfo, pathinfoservice::Error>> {
            let entries: Vec<_> =
                self.queues.lock().unwrap().values().flat_map(|queue| queue.iter().cloned()).collect();
            futures::stream::iter(entries.into_iter().map(Ok)).boxed()
        }
    }

    async fn register_signed_source_in_store(
        blobs: &MemoryBlobService,
        pis: &Arc<dyn PathInfoService>,
        path: &StorePath<String>,
        bytes: &[u8],
    ) {
        let node = put_blob(blobs, bytes).await;
        let mut info = PathInfo {
            store_path: path.clone(),
            node,
            references: vec![],
            nar_size: u64::try_from(bytes.len()).unwrap(),
            nar_sha256: [3u8; 32],
            signatures: vec![],
            deriver: None,
            ca: None,
        };
        sign_with_test_key(&mut info);
        pis.put(info).await.unwrap();
    }

    #[tokio::test]
    async fn bound_plan_consumer_changed_realized_root_recomputes_action_ref_and_misses_cache() {
        let state_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let ds = tmp_ds();
        let pis = Arc::new(test_pis()) as Arc<dyn PathInfoService>;
        let (service, calls) = MockBuildService::new(blobs.clone());
        let mut builder = Builder::with_state_dir(
            Arc::new(blobs.clone()),
            Arc::new(ds.clone()),
            service,
            pis.clone(),
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let root_a = make_source_path("bound-root-a", 71);
        let root_b = make_source_path("bound-root-b", 72);
        register_signed_source_in_store(&blobs, &pis, &root_a, b"root-a").await;
        register_signed_source_in_store(&blobs, &pis, &root_b, b"root-b").await;

        let mut registry = DerivationRegistry::default();
        let (consumer_path, consumer_drv) = build_and_register("bound-consumer-swap", &[], &mut registry);
        let consumer_arc = Arc::new(consumer_drv.clone());
        let consumer_abs = consumer_path.to_absolute_path();
        let binding_a = vec![("p".to_owned(), root_a)];
        let binding_b = vec![("p".to_owned(), root_b)];

        let (prepared_a, req_a) = match builder
            .prepare_build(&consumer_path, consumer_arc.clone(), &mut registry, true, &binding_a)
            .await
            .unwrap()
        {
            PrepareResult::NeedsBuild {
                prepared,
                build_request,
            } => (prepared, build_request),
            PrepareResult::Done(_) => panic!("initial bound consumer must build"),
        };
        let ref_a = registry.get_by_drv_path(&consumer_abs).unwrap().resolved_action_ref.clone().unwrap();
        let expected_ref_a =
            action_ref_for_bound_roots(&consumer_drv, &binding_a, nix_compat::store_path::STORE_DIR).unwrap();
        assert_eq!(ref_a, expected_ref_a);
        let build_res_a = builder.build_service().do_build(*req_a).await.unwrap();
        let outcome_a = builder.finish_build(&prepared_a, build_res_a, &mut registry).await.unwrap();
        assert!(!outcome_a.cached);
        builder.take_action_result_reports();

        // Same binding_a hits shared action result.
        let hit_a = builder
            .prepare_build(&consumer_path, consumer_arc.clone(), &mut registry, true, &binding_a)
            .await
            .unwrap();
        assert!(matches!(hit_a, PrepareResult::Done(ref outcome) if outcome.cached));
        builder.take_action_result_reports();

        // Swapping binding_a -> binding_b keeps evaluated drv_path unchanged, recomputes
        // action_ref, bypasses check_cache despite PathInfo existing, and misses.
        let miss_b =
            builder.prepare_build(&consumer_path, consumer_arc, &mut registry, true, &binding_b).await.unwrap();
        assert!(
            matches!(miss_b, PrepareResult::NeedsBuild { .. }),
            "swapped bound_plan_outputs must miss shared and local cache"
        );
        let ref_b = registry.get_by_drv_path(&consumer_abs).unwrap().resolved_action_ref.clone().unwrap();
        let expected_ref_b =
            action_ref_for_bound_roots(&consumer_drv, &binding_b, nix_compat::store_path::STORE_DIR).unwrap();
        assert_eq!(ref_b, expected_ref_b);
        assert_ne!(ref_a, ref_b);
        let reports = builder.take_action_result_reports();
        assert!(reports.iter().any(|report| report.action_ref == ref_b && report.disposition == "miss"));
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn admit_resolved_input_realisation_rejects_path_disagreement_with_completed_ca_parent() {
        let state_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let (service, calls) = MockBuildService::new(blobs.clone());
        let mut builder = Builder::with_state_dir(
            Arc::new(blobs),
            Arc::new(tmp_ds()),
            service,
            Arc::new(test_pis()),
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut registry = DerivationRegistry::default();
        let (parent_path, _) = build_and_register_ca("ca-parent-disagree", &mut registry);
        let _ = builder.build(&parent_path, &mut registry).await.unwrap();
        let child_path = register_ca_dependent("ca-child-disagree", &parent_path, &mut registry);
        let child_drv = registry.get_by_drv_path(&child_path.to_absolute_path()).unwrap().derivation.clone();

        let wrong_path = make_source_path("disagreed-ca-out", 73);
        registry
            .get_by_drv_path_mut(&parent_path.to_absolute_path())
            .unwrap()
            .resolved_outputs
            .insert("out".to_owned(), wrong_path);

        let err = match builder.prepare_build(&child_path, child_drv, &mut registry, true, &[]).await {
            Ok(_) => panic!("disagreeing resolved parent output path must fail closed"),
            Err(error) => error,
        };
        assert!(matches!(err, Error::CacheVerification(_)), "expected CacheVerification, got: {err:?}");
        assert!(err.to_string().contains("path disagrees with completed goal"), "unexpected error: {err}");
        assert_eq!(calls.lock().unwrap().len(), 1, "dependent must not execute after disagreement");
    }

    #[tokio::test]
    async fn indexed_shared_action_result_with_missing_blob_or_untrusted_pathinfo_is_rejected() {
        let state_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs_full = MemoryBlobService::default();
        let ds = tmp_ds();
        let pis_trusted = Arc::new(test_pis()) as Arc<dyn PathInfoService>;
        let mut registry = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("indexed-incomplete", &[], &mut registry);
        let (service1, _) = MockBuildService::new(blobs_full.clone());
        let mut builder1 = Builder::with_state_dir(
            Arc::new(blobs_full.clone()),
            Arc::new(ds.clone()),
            service1,
            pis_trusted.clone(),
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let built = builder1.build(&drv_path, &mut registry).await.unwrap();
        let out_info = built.outputs["out"].clone();

        // Case A: ActionResultIndex + SignedActionResultRecord exist, PathInfo exists,
        // but castore blob is missing from BlobService.
        let empty_blobs = MemoryBlobService::default();
        let (service2, calls2) = MockBuildService::new(empty_blobs.clone());
        let mut builder_missing_blob = Builder::with_state_dir(
            Arc::new(empty_blobs),
            Arc::new(ds.clone()),
            service2,
            pis_trusted,
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut reg2 = DerivationRegistry::default();
        let (drv_path2, drv2) = build_and_register("indexed-incomplete", &[], &mut reg2);
        assert_eq!(drv_path2, drv_path);
        let prep_missing =
            builder_missing_blob.prepare_build(&drv_path2, Arc::new(drv2), &mut reg2, true, &[]).await.unwrap();
        assert!(matches!(prep_missing, PrepareResult::NeedsBuild { .. }));
        assert_eq!(calls2.lock().unwrap().len(), 0);
        let reports_missing = builder_missing_blob.take_action_result_reports();
        assert!(reports_missing.iter().any(|report| {
            report.phase == "discovery"
                && report.disposition == "miss"
                && !report.candidate_decisions.is_empty()
                && report.candidate_decisions.iter().all(|decision| !decision.admitted)
        }));

        // Case B: Blob exists, ActionResultIndex + SignedActionResultRecord exist,
        // but PathInfo carries an untrusted signer's signature.
        let pis_untrusted = Arc::new(test_pis()) as Arc<dyn PathInfoService>;
        let wrong_secret = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        let wrong_key = nix_compat::narinfo::SigningKey::new("untrusted-signer".to_owned(), wrong_secret);
        let mut untrusted_info = out_info;
        untrusted_info.signatures.clear();
        crate::signing::sign_pathinfo(&mut untrusted_info, &wrong_key);
        pis_untrusted.put(untrusted_info).await.unwrap();

        let (service3, calls3) = MockBuildService::new(blobs_full.clone());
        let mut builder_untrusted_pi = Builder::with_state_dir(
            Arc::new(blobs_full),
            Arc::new(ds),
            service3,
            pis_untrusted,
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            false,
            false,
        );
        let mut reg3 = DerivationRegistry::default();
        let (_, _) = build_and_register("indexed-incomplete", &[], &mut reg3);
        let prep_untrusted =
            builder_untrusted_pi.prepare_build(&drv_path, Arc::new(drv), &mut reg3, true, &[]).await.unwrap();
        assert!(matches!(prep_untrusted, PrepareResult::NeedsBuild { .. }));
        assert_eq!(calls3.lock().unwrap().len(), 0);
        let reports_untrusted = builder_untrusted_pi.take_action_result_reports();
        assert!(reports_untrusted.iter().any(|report| {
            report.phase == "discovery"
                && report.candidate_decisions.iter().any(|decision| {
                    !decision.admitted
                        && decision.diagnostics.iter().any(|diag| diag == "action-result-pathinfo-signature-untrusted")
                })
        }));
    }

    #[tokio::test]
    async fn ia_conflicting_signed_action_results_fail_closed() {
        use crunch_store::ActionResultStore as _;

        let state_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let blobs = MemoryBlobService::default();
        let ds = tmp_ds();
        let keypair = test_keypair();
        let mut registry = DerivationRegistry::default();
        let (drv_path, drv) = build_and_register("ia-conflict-target", &[], &mut registry);
        let out_path = drv.outputs["out"].path.clone().unwrap();

        let node_a = put_blob(&blobs, b"ia-candidate-a").await;
        let mut info_a = PathInfo {
            store_path: out_path.clone(),
            node: node_a,
            references: vec![],
            nar_size: 14,
            nar_sha256: [11u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        sign_with_test_key(&mut info_a);

        let node_b = put_blob(&blobs, b"ia-candidate-b-different").await;
        let mut info_b = PathInfo {
            store_path: out_path,
            node: node_b,
            references: vec![],
            nar_size: 24,
            nar_sha256: [12u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        sign_with_test_key(&mut info_b);

        let record_a = signed_record_for_outputs(
            &drv,
            &BTreeMap::from([("out".to_owned(), info_a.clone())]),
            nix_compat::store_path::STORE_DIR,
            HermeticityMode::Practical,
            &keypair,
        )
        .unwrap();
        let record_b = signed_record_for_outputs(
            &drv,
            &BTreeMap::from([("out".to_owned(), info_b.clone())]),
            nix_compat::store_path::STORE_DIR,
            HermeticityMode::Practical,
            &keypair,
        )
        .unwrap();

        let local = crunch_store::LocalActionResultStore::new(state_dir.path());
        local.publish(&record_a).await.unwrap();
        local.publish(&record_b).await.unwrap();
        let action_ref = action_ref_for_derivation(&drv, nix_compat::store_path::STORE_DIR);
        let lookup = local.lookup(&action_ref).await.unwrap();
        assert_eq!(lookup.records.len(), 2);

        let seq_pis = Arc::new(SequencePathInfoService::new());
        for rec in &lookup.records {
            if rec.record.result_ref == record_a.record.result_ref {
                seq_pis.push(info_a.clone());
            } else {
                seq_pis.push(info_b.clone());
            }
        }

        let (service, calls) = MockBuildService::new(blobs.clone());
        let mut builder = Builder::with_state_dir(
            Arc::new(blobs),
            Arc::new(ds),
            service,
            seq_pis,
            output_dir.path().to_path_buf(),
            Some(state_dir.path().to_path_buf()),
            None,
            nix_compat::store_path::STORE_DIR,
            keypair,
            test_trusted_keys(),
            false,
            false,
        );
        let err = match builder.prepare_build(&drv_path, Arc::new(drv), &mut registry, true, &[]).await {
            Ok(_) => panic!("conflicting IA signed action results must fail closed"),
            Err(error) => error,
        };
        assert!(matches!(err, Error::CacheVerification(_)), "expected CacheVerification, got: {err:?}");
        assert!(err.to_string().contains("conflicting-action-results"), "unexpected error: {err}");
        assert_eq!(calls.lock().unwrap().len(), 0, "conflicting IA reuse must never execute");
    }

    async fn put_signed_path_info(
        bs: &MemoryBlobService,
        pis: &LruPathInfoService,
        store_path: StorePath<String>,
        drv_path: &StorePath<String>,
        references: Vec<StorePath<String>>,
        keypair: &crate::signing::KeyPair,
    ) -> PathInfo {
        let content = format!("payload-for-{}", store_path.name());
        let node = put_blob(bs, content.as_bytes()).await;
        let mut info = PathInfo {
            store_path,
            node,
            references,
            nar_size: content.len() as u64,
            nar_sha256: [9u8; 32],
            signatures: vec![],
            deriver: Some(drv_path.clone()),
            ca: None,
        };
        crate::signing::sign_pathinfo_with_store_dir(
            &mut info,
            &keypair.signing_key,
            nix_compat::store_path::STORE_DIR,
        );
        pis.put(info.clone()).await.unwrap();
        info
    }

    #[tokio::test]
    async fn implicit_sibling_runtime_ref_required_while_unreferenced_dev_optional() {
        use crate::test_support::build_and_register_multi;

        // Case A: sdk:out + sdk:lib trusted & complete (out -> lib), sdk:dev absent -> 0 producer builds.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, calls) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (sdk_drv_path, sdk_drv) = build_and_register_multi("sdk-sibling", &["out", "lib", "dev"], &[], &mut kp);
            let (consumer_drv_path, _) =
                build_and_register_multi("consumer-sibling", &["out"], &[(sdk_drv_path.clone(), "out")], &mut kp);

            let out_path = sdk_drv.outputs["out"].path.clone().unwrap();
            let lib_path = sdk_drv.outputs["lib"].path.clone().unwrap();
            let keypair = test_keypair();
            put_signed_path_info(&bs, &pis, lib_path.clone(), &sdk_drv_path, vec![], &keypair).await;
            put_signed_path_info(&bs, &pis, out_path.clone(), &sdk_drv_path, vec![lib_path.clone()], &keypair).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                keypair,
                test_trusted_keys(),
                false,
                false,
            );
            let mut worker = crate::worker::Worker::new(1);
            worker.want(&consumer_drv_path, &kp, true).unwrap();
            let result = worker.run(&mut builder, &mut kp).await.unwrap();
            assert!(result.failed.is_empty(), "{:?}", result.failed);
            let sdk_outcome = result.all_outcomes.iter().find(|outcome| outcome.drv_path == sdk_drv_path).unwrap();
            assert!(sdk_outcome.cached, "sdk:out+lib should hit cache with dev absent");
            assert!(sdk_outcome.outputs.contains_key("out"));
            assert!(sdk_outcome.outputs.contains_key("lib"));
            assert!(!sdk_outcome.outputs.contains_key("dev"));
            assert_eq!(calls.lock().unwrap().len(), 1, "only consumer should execute");
        }

        // Case B: sdk:out cached, but referenced sibling sdk:lib is missing -> sdk must rebuild.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, calls) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (sdk_drv_path, sdk_drv) =
                build_and_register_multi("sdk-missing-lib", &["out", "lib", "dev"], &[], &mut kp);
            let (consumer_drv_path, _) =
                build_and_register_multi("consumer-missing-lib", &["out"], &[(sdk_drv_path.clone(), "out")], &mut kp);

            let out_path = sdk_drv.outputs["out"].path.clone().unwrap();
            let lib_path = sdk_drv.outputs["lib"].path.clone().unwrap();
            let keypair = test_keypair();
            put_signed_path_info(&bs, &pis, out_path, &sdk_drv_path, vec![lib_path], &keypair).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                keypair,
                test_trusted_keys(),
                false,
                false,
            );
            let mut worker = crate::worker::Worker::new(1);
            worker.want(&consumer_drv_path, &kp, true).unwrap();
            let result = worker.run(&mut builder, &mut kp).await.unwrap();
            assert!(result.failed.is_empty(), "{:?}", result.failed);
            let sdk_outcome = result.all_outcomes.iter().find(|outcome| outcome.drv_path == sdk_drv_path).unwrap();
            assert!(!sdk_outcome.cached, "missing sibling runtime ref must force full rebuild");
            assert_eq!(calls.lock().unwrap().len(), 2, "sdk and consumer must both execute");
        }

        // Case C: sdk:out cached, transitive non-sibling runtime ref ext_dep missing -> cannot reuse
        // sdk:out.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, calls) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (ext_drv_path, ext_drv) = build_and_register("ext-runtime-dep", &[], &mut kp);
            let ext_out = ext_drv.outputs["out"].path.clone().unwrap();
            let (sdk_drv_path, sdk_drv) = build_and_register_multi("sdk-ext-ref", &["out", "dev"], &[], &mut kp);

            let out_path = sdk_drv.outputs["out"].path.clone().unwrap();
            let keypair = test_keypair();
            put_signed_path_info(&bs, &pis, out_path, &sdk_drv_path, vec![ext_out.clone()], &keypair).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                keypair,
                test_trusted_keys(),
                false,
                false,
            );
            let demanded = BTreeSet::from(["out".to_string()]);
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &sdk_drv_path,
                        derivation: Arc::new(sdk_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(
                matches!(prepared, PrepareResult::NeedsBuild { .. }),
                "missing external runtime ref {ext_drv_path} must reject partial reuse"
            );
            assert_eq!(calls.lock().unwrap().len(), 0);
        }
    }

    #[tokio::test]
    async fn fail_closed_corrupt_or_untrusted_demanded_output_and_closure_ref() {
        use crate::test_support::build_and_register_multi;

        let rogue_secret = ed25519_dalek::SigningKey::from_bytes(&[77u8; 32]);
        let rogue_key = nix_compat::narinfo::SigningKey::new("rogue-signer".to_owned(), rogue_secret);
        let rogue_keypair = crate::signing::KeyPair {
            signing_key: rogue_key,
            verifying_key: nix_compat::narinfo::VerifyingKey::new(
                "rogue-signer".to_owned(),
                ed25519_dalek::SigningKey::from_bytes(&[77u8; 32]).verifying_key(),
            ),
        };

        // (a) Demanded output signed by untrusted key -> rejects partial reuse.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, calls) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (sdk_drv_path, sdk_drv) = build_and_register_multi("untrusted-out", &["out", "dev"], &[], &mut kp);
            let out_path = sdk_drv.outputs["out"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, out_path, &sdk_drv_path, vec![], &rogue_keypair).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let demanded = BTreeSet::from(["out".to_string()]);
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &sdk_drv_path,
                        derivation: Arc::new(sdk_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
            assert_eq!(calls.lock().unwrap().len(), 0);
        }

        // (b) Demanded out is missing its castore blob while PathInfo exists -> rejects partial reuse.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (sdk_drv_path, sdk_drv) = build_and_register_multi("corrupt-blob-out", &["out", "dev"], &[], &mut kp);
            let out_path = sdk_drv.outputs["out"].path.clone().unwrap();
            let missing_digest = blake3::hash(b"never-written-blob").into();
            let mut info = PathInfo {
                store_path: out_path,
                node: Node::File {
                    digest: missing_digest,
                    size: 18,
                    executable: false,
                },
                references: vec![],
                nar_size: 18,
                nar_sha256: [5u8; 32],
                signatures: vec![],
                deriver: Some(sdk_drv_path.clone()),
                ca: None,
            };
            crate::signing::sign_pathinfo_with_store_dir(
                &mut info,
                &test_keypair().signing_key,
                nix_compat::store_path::STORE_DIR,
            );
            pis.put(info).await.unwrap();

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let demanded = BTreeSet::from(["out".to_string()]);
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &sdk_drv_path,
                        derivation: Arc::new(sdk_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
        }

        // (c) Demanded out is trusted, sibling lib is signed by untrusted key -> rejects partial reuse.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (sdk_drv_path, sdk_drv) =
                build_and_register_multi("untrusted-sibling", &["out", "lib", "dev"], &[], &mut kp);
            let out_path = sdk_drv.outputs["out"].path.clone().unwrap();
            let lib_path = sdk_drv.outputs["lib"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, lib_path.clone(), &sdk_drv_path, vec![], &rogue_keypair).await;
            put_signed_path_info(&bs, &pis, out_path, &sdk_drv_path, vec![lib_path], &test_keypair()).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let demanded = BTreeSet::from(["out".to_string()]);
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &sdk_drv_path,
                        derivation: Arc::new(sdk_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
        }

        // (d) Demanded out is trusted, external runtime ref ext_dep is signed by untrusted key -> rejects
        // partial reuse.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (ext_drv_path, ext_drv) = build_and_register("untrusted-ext", &[], &mut kp);
            let ext_out = ext_drv.outputs["out"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, ext_out.clone(), &ext_drv_path, vec![], &rogue_keypair).await;

            let (sdk_drv_path, sdk_drv) = build_and_register_multi("sdk-untrusted-ext", &["out", "dev"], &[], &mut kp);
            let out_path = sdk_drv.outputs["out"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, out_path, &sdk_drv_path, vec![ext_out], &test_keypair()).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let demanded = BTreeSet::from(["out".to_string()]);
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &sdk_drv_path,
                        derivation: Arc::new(sdk_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
        }
    }

    #[tokio::test]
    async fn unsupported_lanes_preserve_all_output_fail_closed_semantics() {
        use crate::test_support::build_and_register_multi;

        let demanded_out = BTreeSet::from(["out".to_string()]);

        // (a) CA derivation lane must NOT reuse partial out when dev is absent.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (ca_drv_path, ca_drv) = build_and_register_multi_ca("ca-multi", &["out", "dev"], &mut kp);
            let out_path = StorePath::from_name_and_digest_fixed("ca-multi-out", [31u8; 20]).unwrap();
            put_signed_path_info(&bs, &pis, out_path.clone(), &ca_drv_path, vec![], &test_keypair()).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            builder
                .store
                .insert_ca_mapping(&ca_drv_path.to_absolute_path(), "out", &out_path.to_absolute_path());
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &ca_drv_path,
                        derivation: Arc::new(ca_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded_out),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
        }

        // (b) CA-resolved IA lane must NOT use plain PathInfo partial reuse when dev is absent.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (ca_parent, ca_parent_drv) = build_and_register_ca("ca-parent-lane", &mut kp);
            let parent_realized = StorePath::from_name_and_digest_fixed("ca-parent-realized", [32u8; 20]).unwrap();
            let parent_pi =
                put_signed_path_info(&bs, &pis, parent_realized.clone(), &ca_parent, vec![], &test_keypair()).await;
            let parent_record = signed_record_for_outputs(
                &ca_parent_drv,
                &BTreeMap::from([("out".to_owned(), parent_pi)]),
                nix_compat::store_path::STORE_DIR,
                HermeticityMode::Practical,
                &test_keypair(),
            )
            .unwrap();
            use crunch_store::ActionResultStore as _;
            let local_ar = crunch_store::LocalActionResultStore::new(&temp.path().join("state"));
            local_ar.publish(&parent_record).await.unwrap();
            kp.resolve_output(&ca_parent.to_absolute_path(), "out", parent_realized.clone()).unwrap();

            let mut resolved_consumer = build_and_register_multi("ca-resolved-ia", &["out", "dev"], &[], &mut kp);
            resolved_consumer.1.input_derivations.insert(ca_parent.clone(), BTreeSet::from(["out".to_string()]));
            let consumer_out = resolved_consumer.1.outputs["out"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, consumer_out, &resolved_consumer.0, vec![], &test_keypair()).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                Some(temp.path().join("state")),
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &resolved_consumer.0,
                        derivation: Arc::new(resolved_consumer.1),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded_out),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
        }

        // (c) FOD lane must NOT reuse partial out when dev is absent.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let out_path = StorePath::from_name_and_digest_fixed("fod-multi-out", [33u8; 20]).unwrap();
            let dev_path = StorePath::from_name_and_digest_fixed("fod-multi-dev", [34u8; 20]).unwrap();
            let fod_hash = nix_compat::nixhash::CAHash::Flat(nix_compat::nixhash::NixHash::Sha256([1u8; 32]));
            let fod_drv = Derivation {
                arguments: vec![],
                builder: "builtin:fetchurl".to_string(),
                environment: BTreeMap::from([
                    ("name".to_string(), "fod-multi".into()),
                    ("outputs".to_string(), "out dev".into()),
                    ("out".to_string(), out_path.to_absolute_path().into()),
                    ("dev".to_string(), dev_path.to_absolute_path().into()),
                ]),
                input_derivations: BTreeMap::new(),
                input_sources: BTreeSet::new(),
                outputs: BTreeMap::from([
                    ("out".to_string(), Output {
                        path: Some(out_path.clone()),
                        ca_hash: Some(fod_hash),
                    }),
                    ("dev".to_string(), Output {
                        path: Some(dev_path),
                        ca_hash: None,
                    }),
                ]),
                system: "x86_64-linux".to_string(),
            };
            let hdm = fod_drv.hash_derivation_modulo(|_| [0u8; 32]);
            let fod_drv_path = fod_drv.calculate_derivation_path("fod-multi").unwrap();
            kp.insert(fod_drv_path.clone(), hdm, fod_drv.clone(), false, None);
            put_signed_path_info(&bs, &pis, out_path, &fod_drv_path, vec![], &test_keypair()).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &fod_drv_path,
                        derivation: Arc::new(fod_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded_out),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
        }

        // (d) Bound-plan consumer lane must NOT reuse partial out when dev is absent.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let mut bound_drv = Derivation {
                arguments: vec!["-c".into(), "echo __MANTLE_BOUND_ROOT__ > $out".into()],
                builder: "/bin/sh".into(),
                environment: BTreeMap::from([
                    ("name".into(), "bound-consumer".into()),
                    ("system".into(), "x86_64-linux".into()),
                    ("builder".into(), "/bin/sh".into()),
                    ("outputs".into(), "out dev".into()),
                    ("out".into(), "".into()),
                    ("dev".into(), "".into()),
                ]),
                input_derivations: BTreeMap::new(),
                input_sources: BTreeSet::new(),
                outputs: BTreeMap::from([
                    ("out".into(), Output {
                        path: None,
                        ca_hash: None,
                    }),
                    ("dev".into(), Output {
                        path: None,
                        ca_hash: None,
                    }),
                ]),
                system: "x86_64-linux".into(),
            };
            let hdm = bound_drv.hash_derivation_modulo(|_| [0u8; 32]);
            bound_drv.calculate_output_paths("bound-consumer", &hdm).unwrap();
            let bound_drv_path = bound_drv.calculate_derivation_path("bound-consumer").unwrap();
            kp.insert(bound_drv_path.clone(), hdm, bound_drv.clone(), false, None);
            let out_path = bound_drv.outputs["out"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, out_path, &bound_drv_path, vec![], &test_keypair()).await;
            let bound_root = StorePath::from_name_and_digest_fixed("bound-root", [35u8; 20]).unwrap();
            put_signed_path_info(&bs, &pis, bound_root.clone(), &bound_drv_path, vec![], &test_keypair()).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let bound_pair = vec![("__MANTLE_BOUND_ROOT__".to_string(), bound_root)];
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &bound_drv_path,
                        derivation: Arc::new(bound_drv),
                        is_root: true,
                        bound_plan_outputs: &bound_pair,
                        demanded_outputs: Some(&demanded_out),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared, PrepareResult::NeedsBuild { .. }));
        }

        // (e) Dynamic-plan producer and .drv output lanes must NOT reuse partial out when dev is absent.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (dyn_drv_path, dyn_drv) = build_and_register_multi("dyn-producer", &["out", "dev"], &[], &mut kp);
            kp.get_by_drv_path_mut(&dyn_drv_path.to_absolute_path()).unwrap().dynamic_plan_outputs =
                vec!["dev".to_string()];
            let out_path = dyn_drv.outputs["out"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, out_path, &dyn_drv_path, vec![], &test_keypair()).await;

            let (drv_out_path, drv_out_drv) =
                build_and_register_multi("drv-output-producer.drv", &["out", "dev"], &[], &mut kp);
            let drv_out_file = drv_out_drv.outputs["out"].path.clone().unwrap();
            put_signed_path_info(&bs, &pis, drv_out_file, &drv_out_path, vec![], &test_keypair()).await;

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                None,
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let prepared_dyn = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &dyn_drv_path,
                        derivation: Arc::new(dyn_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded_out),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared_dyn, PrepareResult::NeedsBuild { .. }));

            let prepared_drv_out = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &drv_out_path,
                        derivation: Arc::new(drv_out_drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded_out),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(matches!(prepared_drv_out, PrepareResult::NeedsBuild { .. }));
        }

        // (f) Signed ActionResultRecord lane still requires ALL outputs (does not admit partial
        // ActionResultRecord).
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = test_pis();
            let (mock, _) = MockBuildService::new(bs.clone());
            let mut kp = DerivationRegistry::default();
            let (drv_path, drv) = build_and_register_multi("ar-partial", &["out", "dev"], &[], &mut kp);
            let out_path = drv.outputs["out"].path.clone().unwrap();
            let out_pi = put_signed_path_info(&bs, &pis, out_path, &drv_path, vec![], &test_keypair()).await;

            // Publish an action result record covering ONLY "out" (missing "dev") while dev PathInfo is absent.
            let mut partial_drv = drv.clone();
            partial_drv.outputs.retain(|name, _| name == "out");
            let partial_record = signed_record_for_outputs_with_action_ref(
                &partial_drv,
                &BTreeMap::from([("out".to_owned(), out_pi)]),
                crate::action_result::SignedRecordContext {
                    store_dir: nix_compat::store_path::STORE_DIR,
                    hermeticity_mode: HermeticityMode::Practical,
                    keypair: &test_keypair(),
                    action_ref: action_ref_for_derivation(&drv, nix_compat::store_path::STORE_DIR),
                },
            )
            .unwrap();
            use crunch_store::ActionResultStore as _;
            let local_ar = crunch_store::LocalActionResultStore::new(&temp.path().join("state"));
            local_ar.publish(&partial_record).await.unwrap();

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                mock,
                Arc::new(pis),
                temp.path().join("store"),
                Some(temp.path().join("state")),
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let prepared = builder
                .prepare_build_with_demand(
                    PrepareBuildInput {
                        drv_path: &drv_path,
                        derivation: Arc::new(drv),
                        is_root: true,
                        bound_plan_outputs: &[],
                        demanded_outputs: Some(&demanded_out),
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            // Shared action result must NOT admit the partial record (reports miss); plain PathInfo may still
            // hit IA out.
            let reports = builder.take_action_result_reports();
            assert_eq!(reports[0].disposition, ACTION_RESULT_DISPOSITION_MISS);
            assert!(matches!(prepared, PrepareResult::Done(_)));
        }
    }

    #[test]
    fn preflight_eligibility_allows_ia_and_fod_ancestors_but_rejects_ca_dynamic_bound_and_mutable() {
        let mut kp = DerivationRegistry::default();

        // Leaf IA root -> ineligible (leave leaves on eager path).
        let (leaf_ia, _) = build_and_register("preflight-leaf-ia", &[], &mut kp);
        assert!(!is_preflight_eligible_root(&leaf_ia, &kp));

        // FOD ancestor (path.is_some() + ca_hash.is_some()).
        let fod_out = StorePath::from_name_and_digest_fixed("fod-ancestor-out", [41u8; 20]).unwrap();
        let fod_hash = nix_compat::nixhash::CAHash::Flat(nix_compat::nixhash::NixHash::Sha256([7u8; 32]));
        let fod_drv = Derivation {
            arguments: vec![],
            builder: "builtin:fetchurl".to_string(),
            environment: BTreeMap::from([
                ("name".to_string(), "fod-ancestor".into()),
                ("out".to_string(), fod_out.to_absolute_path().into()),
            ]),
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs: BTreeMap::from([("out".to_string(), nix_compat::derivation::Output {
                path: Some(fod_out),
                ca_hash: Some(fod_hash),
            })]),
            system: "x86_64-linux".to_string(),
        };
        let fod_hdm = fod_drv.hash_derivation_modulo(|_| [0u8; 32]);
        let fod_path = fod_drv.calculate_derivation_path("fod-ancestor").unwrap();
        kp.insert(fod_path.clone(), fod_hdm, fod_drv, false, None);
        assert!(!is_preflight_eligible_root(&fod_path, &kp));

        // FOD root with non-empty input_derivations -> ineligible on root.
        let (fod_dep, _) = build_and_register("fod-dep", &[], &mut kp);
        let fod_root_out = StorePath::from_name_and_digest_fixed("fod-root-out", [42u8; 20]).unwrap();
        let fod_root_drv = Derivation {
            arguments: vec![],
            builder: "builtin:fetchurl".to_string(),
            environment: BTreeMap::from([
                ("name".to_string(), "fod-root".into()),
                ("out".to_string(), fod_root_out.to_absolute_path().into()),
            ]),
            input_derivations: BTreeMap::from([(fod_dep, BTreeSet::from(["out".to_string()]))]),
            input_sources: BTreeSet::new(),
            outputs: BTreeMap::from([("out".to_string(), nix_compat::derivation::Output {
                path: Some(fod_root_out),
                ca_hash: Some(nix_compat::nixhash::CAHash::Flat(nix_compat::nixhash::NixHash::Sha256([8u8; 32]))),
            })]),
            system: "x86_64-linux".to_string(),
        };
        let fod_root_hdm =
            fod_root_drv.hash_derivation_modulo(|p| kp.get_hdm_by_drv_path(&p.to_absolute_path()).unwrap());
        let fod_root_path = fod_root_drv.calculate_derivation_path("fod-root").unwrap();
        kp.insert(fod_root_path.clone(), fod_root_hdm, fod_root_drv, false, None);
        assert!(!is_preflight_eligible_root(&fod_root_path, &kp));

        // Ordinary IA root depending on FOD ancestor + IA dep -> eligible!
        let (ia_mid, _) = build_and_register("ia-mid", &[(fod_path, "out")], &mut kp);
        let (ia_root, _) = build_and_register("ia-root", &[(ia_mid, "out")], &mut kp);
        assert!(is_preflight_eligible_root(&ia_root, &kp));

        // Missing transitive dep -> ineligible.
        let missing_dep = StorePath::from_name_and_digest_fixed("missing-dep.drv", [43u8; 20]).unwrap();
        kp.insert(missing_dep.clone(), [43u8; 32], leaf_ia_dummy_drv(), false, None);
        let (missing_parent_root, _) = build_and_register("has-missing-dep", &[(missing_dep.clone(), "out")], &mut kp);
        let mut live_without_dep = BTreeSet::from([missing_parent_root.to_absolute_path()]);
        live_without_dep.insert(ia_root.to_absolute_path());
        // Check directly with a fresh registry lacking `missing_dep`.
        let mut partial_kp = DerivationRegistry::default();
        let entry = kp.get_by_drv_path(&missing_parent_root.to_absolute_path()).unwrap();
        partial_kp.insert(
            missing_parent_root.clone(),
            entry.hash_derivation_modulo,
            entry.derivation.clone(),
            false,
            None,
        );
        assert!(!is_preflight_eligible_root(&missing_parent_root, &partial_kp));

        // CA root and IA root with CA transitive dep -> ineligible.
        let (ca_leaf, _) = build_and_register_ca("ca-leaf", &mut kp);
        let ca_consumer = register_ca_dependent("ca-consumer", &ca_leaf, &mut kp);
        assert!(!is_preflight_eligible_root(&ca_leaf, &kp));
        assert!(!is_preflight_eligible_root(&ca_consumer, &kp));

        // Dynamic plan producer (direct & transitive) -> ineligible.
        let (dyn_prod, _) = build_and_register("dyn-prod", &[(leaf_ia.clone(), "out")], &mut kp);
        kp.get_by_drv_path_mut(&dyn_prod.to_absolute_path()).unwrap().dynamic_plan_outputs = vec!["out".to_string()];
        let (dyn_consumer, _) = build_and_register("dyn-consumer", &[(dyn_prod.clone(), "out")], &mut kp);
        assert!(!is_preflight_eligible_root(&dyn_prod, &kp));
        assert!(!is_preflight_eligible_root(&dyn_consumer, &kp));

        // .drv output producer -> ineligible.
        let (drv_prod, _) = build_and_register("drv-prod.drv", &[(leaf_ia.clone(), "out")], &mut kp);
        let (drv_prod_consumer, _) = build_and_register("drv-prod-consumer", &[(drv_prod.clone(), "out")], &mut kp);
        assert!(!is_preflight_eligible_root(&drv_prod, &kp));
        assert!(!is_preflight_eligible_root(&drv_prod_consumer, &kp));

        // Bound-plan consumer -> ineligible.
        let mut bound_drv = leaf_ia_dummy_drv();
        bound_drv.outputs.get_mut("out").unwrap().path = None;
        bound_drv.environment.insert("out".to_string(), "".into());
        bound_drv.input_derivations.insert(leaf_ia.clone(), BTreeSet::from(["out".to_string()]));
        bound_drv
            .environment
            .insert(crate::plan_output_binding::PLAN_OUTPUT_BINDINGS_ENV_KEY.to_string(), "[]".into());
        let bound_hdm = bound_drv.hash_derivation_modulo(|_| [1u8; 32]);
        bound_drv.calculate_output_paths("bound-direct", &bound_hdm).unwrap();
        let bound_path = bound_drv.calculate_derivation_path("bound-direct").unwrap();
        kp.insert(bound_path.clone(), bound_hdm, bound_drv, false, None);
        assert!(!is_preflight_eligible_root(&bound_path, &kp));

        // Mutable workspace (direct & transitive) -> ineligible.
        let mutable_policy = serde_json::to_string(&crate::WorkspacePolicy {
            mode: crate::WorkspaceMode::MutableSession,
            workspace_id: Some("sess-1".to_string()),
            ..crate::WorkspacePolicy::default()
        })
        .unwrap();
        let (mut_dep, _) = build_and_register_with_workspace("mutable-dep", &[], &mut kp, Some(mutable_policy));
        let (mut_consumer, _) = build_and_register("mutable-consumer", &[(mut_dep, "out")], &mut kp);
        assert!(!is_preflight_eligible_root(&mut_consumer, &kp));
    }

    fn leaf_ia_dummy_drv() -> Derivation {
        let mut drv = Derivation {
            arguments: vec![],
            builder: "/bin/sh".to_string(),
            environment: BTreeMap::from([("name".to_string(), "dummy".into()), ("out".to_string(), "".into())]),
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs: BTreeMap::from([("out".to_string(), nix_compat::derivation::Output {
                path: None,
                ca_hash: None,
            })]),
            system: "x86_64-linux".to_string(),
        };
        let hdm = drv.hash_derivation_modulo(|_| [0u8; 32]);
        drv.calculate_output_paths("dummy", &hdm).unwrap();
        drv
    }

    #[tokio::test]
    async fn preflight_cached_root_verifies_runtime_closure_before_export_and_handles_batch_sig_rejection() {
        use crunch_store::ActionResultStore as _;

        // (a) Shared ActionResultRecord whose runtime closure member is missing must NOT export root
        // and must downgrade ActionResultRuntimeReport to miss.
        {
            let temp = tempfile::tempdir().unwrap();
            let state_dir = temp.path().join("state");
            let output_dir = temp.path().join("store");
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let pis = Arc::new(test_pis());
            let mut kp = DerivationRegistry::default();
            let (dep, _) = build_and_register("ar-closure-dep", &[], &mut kp);
            let (root, root_drv) = build_and_register("ar-closure-root", &[(dep, "out")], &mut kp);
            let root_out = root_drv.outputs["out"].path.clone().unwrap();
            let missing_runtime_ref = make_source_path("missing-runtime-lib", 77);
            let root_pi = put_signed_path_info(
                &bs,
                pis.as_ref(),
                root_out.clone(),
                &root,
                vec![missing_runtime_ref],
                &test_keypair(),
            )
            .await;

            let record = signed_record_for_outputs(
                &root_drv,
                &BTreeMap::from([("out".to_owned(), root_pi)]),
                nix_compat::store_path::STORE_DIR,
                HermeticityMode::Practical,
                &test_keypair(),
            )
            .unwrap();
            crunch_store::LocalActionResultStore::new(&state_dir).publish(&record).await.unwrap();

            let mut builder = Builder::with_state_dir(
                Arc::new(bs),
                Arc::new(ds),
                PanicSandboxService,
                pis,
                output_dir.clone(),
                Some(state_dir),
                None,
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let preflight = builder
                .preflight_cached_root(
                    PreflightRootInput {
                        drv_path: &root,
                        derivation: Arc::new(root_drv),
                        demanded_outputs: None,
                        cancellation: None,
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(preflight.is_none(), "incomplete runtime closure must miss preflight");
            let exported_root_path = PathBuf::from(root_out.to_absolute_path_with_prefix(output_dir.to_str().unwrap()));
            assert!(!exported_root_path.exists(), "root must not be exported before runtime closure verification");
            let reports = builder.take_action_result_reports();
            assert_eq!(reports[0].disposition, ACTION_RESULT_DISPOSITION_MISS);
            assert!(reports[0].selected_result_ref.is_none());
            assert!(reports[0].diagnostics.iter().any(|d| d == "preflight-runtime-closure-incomplete"));
        }

        // (b) Multi-output batch substitution where one output has a valid signature and a sibling
        // in the same batch has a bad signature must drain all substitution reports without panicking
        // on fallback re-check.
        {
            let temp = tempfile::tempdir().unwrap();
            let bs = MemoryBlobService::default();
            let ds = tmp_ds();
            let local_pis = Arc::new(test_pis());
            let remote_pis = Arc::new(test_pis());
            let mut kp = DerivationRegistry::default();
            let (dep, _) = build_and_register("batch-sig-dep", &[], &mut kp);
            let (root, root_drv) = crate::test_support::build_and_register_multi(
                "batch-sig-root",
                &["aaa", "zzz"],
                &[(dep, "out")],
                &mut kp,
            );

            let aaa_path = root_drv.outputs["aaa"].path.clone().unwrap();
            let zzz_path = root_drv.outputs["zzz"].path.clone().unwrap();
            put_signed_path_info(&bs, remote_pis.as_ref(), aaa_path.clone(), &root, vec![], &test_keypair()).await;
            let mut bad_zzz =
                put_signed_path_info(&bs, remote_pis.as_ref(), zzz_path.clone(), &root, vec![], &test_keypair()).await;
            corrupt_signature_bytes(&mut bad_zzz);
            remote_pis.put(bad_zzz).await.unwrap();

            let mut builder = Builder::with_state_dir(
                Arc::new(bs.clone()),
                Arc::new(ds),
                PanicSandboxService,
                local_pis,
                temp.path().join("store"),
                None,
                Some(remote_pis.clone()),
                nix_compat::store_path::STORE_DIR,
                test_keypair(),
                test_trusted_keys(),
                false,
                false,
            );
            let first = builder
                .preflight_cached_root(
                    PreflightRootInput {
                        drv_path: &root,
                        derivation: Arc::new(root_drv.clone()),
                        demanded_outputs: None,
                        cancellation: None,
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(first.is_none());

            // Now repair zzz signature in remote and re-run check_cache: must not trip
            // StoreHandle's `debug_assert!(previous.is_none())` for aaa or zzz!
            put_signed_path_info(&bs, remote_pis.as_ref(), zzz_path, &root, vec![], &test_keypair()).await;
            let second = builder
                .preflight_cached_root(
                    PreflightRootInput {
                        drv_path: &root,
                        derivation: Arc::new(root_drv),
                        demanded_outputs: None,
                        cancellation: None,
                    },
                    &mut kp,
                )
                .await
                .unwrap();
            assert!(second.is_some());
        }
    }

    // ── Rising-Tide resolve_host_path & transitive runtime reference tests ──

    #[tokio::test]
    async fn cached_dep_transitive_runtime_ref_resolves_from_host_store_prefix() {
        const RUNTIME_LIB_DIGEST_BYTE: u8 = 91;

        let host_store = tempfile::tempdir().unwrap();
        let active_store = tempfile::tempdir().unwrap();
        let host_store_dir = host_store.path().to_str().unwrap();

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (dep_drv_path, dep_drv) = build_and_register("cached-dep-a", &[], &mut kp);
        let (_root_drv_path, root_drv) =
            build_and_register("consumer-drv-b", &[(dep_drv_path.clone(), "out")], &mut kp);
        let dep_output_path = dep_drv.outputs["out"].path.as_ref().unwrap().clone();

        // Transitive runtime library exists ONLY in host store_prefix (NOT active --store,
        // NOT in root_drv.input_sources, NOT in PathInfo/castore).
        let runtime_lib = make_source_path("runtime-glibc", RUNTIME_LIB_DIGEST_BYTE);
        let host_runtime_lib = PathBuf::from(runtime_lib.to_absolute_path_with_prefix(host_store_dir));
        std::fs::write(&host_runtime_lib, b"host runtime shared lib").unwrap();

        let dep_node = put_blob(&bs, b"cached derivation A binary").await;
        let dep_path_info = PathInfo {
            store_path: dep_output_path.clone(),
            node: dep_node.clone(),
            references: vec![runtime_lib.clone()],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(dep_drv_path.clone()),
            ca: None,
        };
        pis.put(dep_path_info).await.unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            active_store.path().to_path_buf(),
            host_store_dir,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        assert!(!root_drv.input_sources.contains(&runtime_lib));
        assert_eq!(builder.resolve_host_path(&runtime_lib, false).unwrap(), host_runtime_lib);

        let sandbox_inputs =
            builder.collect_sandbox_inputs(&root_drv, &kp, &ResolvedSourceInputs::default()).await.unwrap();
        assert_eq!(sandbox_inputs.get(&dep_output_path), Some(&dep_node));
        assert!(
            sandbox_inputs.contains_key(&runtime_lib),
            "transitive runtime reference from host store_prefix must be materialized into sandbox_inputs"
        );
        assert!(
            builder.store.output_node(&runtime_lib).is_some(),
            "ingested host store_prefix runtime ref must be cached as a castore node"
        );
    }

    #[tokio::test]
    async fn cached_dep_transitive_runtime_ref_resolves_from_base_store_in_priority_order() {
        const RUNTIME_LIB_DIGEST_BYTE: u8 = 92;

        let host_store = tempfile::tempdir().unwrap();
        let base_store = tempfile::tempdir().unwrap();
        let active_store = tempfile::tempdir().unwrap();
        let host_store_dir = host_store.path().to_str().unwrap();
        let base_store_dir = base_store.path().to_str().unwrap();
        let active_store_dir = active_store.path().to_str().unwrap();

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (dep_drv_path, dep_drv) = build_and_register("cached-dep-base", &[], &mut kp);
        let (_root_drv_path, root_drv) =
            build_and_register("consumer-drv-base", &[(dep_drv_path.clone(), "out")], &mut kp);
        let dep_output_path = dep_drv.outputs["out"].path.as_ref().unwrap().clone();

        let runtime_lib = make_source_path("runtime-lib-layered", RUNTIME_LIB_DIGEST_BYTE);
        let host_entry = PathBuf::from(runtime_lib.to_absolute_path_with_prefix(host_store_dir));
        let base_entry = PathBuf::from(runtime_lib.to_absolute_path_with_prefix(base_store_dir));
        let active_entry = PathBuf::from(runtime_lib.to_absolute_path_with_prefix(active_store_dir));

        std::fs::write(&host_entry, b"from-host-store").unwrap();

        let dep_node = put_blob(&bs, b"cached dep").await;
        pis.put(PathInfo {
            store_path: dep_output_path.clone(),
            node: dep_node,
            references: vec![runtime_lib.clone()],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(dep_drv_path),
            ca: None,
        })
        .await
        .unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            active_store.path().to_path_buf(),
            host_store_dir,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        builder.set_base_store_dirs(vec![base_store.path().to_path_buf()]);

        // 1. Only present in host store_prefix -> resolves from host store_prefix.
        assert_eq!(builder.resolve_host_path(&runtime_lib, false).unwrap(), host_entry);

        // 2. Also present in --base-store -> --base-store wins over host store_prefix, even when host store
        //    fallback is forbidden.
        std::fs::write(&base_entry, b"from-base-store").unwrap();
        assert_eq!(builder.resolve_host_path(&runtime_lib, false).unwrap(), base_entry);
        builder.set_forbid_host_store_fallback(true);
        assert_eq!(builder.resolve_host_path(&runtime_lib, false).unwrap(), base_entry);
        let inputs = builder.collect_sandbox_inputs(&root_drv, &kp, &ResolvedSourceInputs::default()).await.unwrap();
        assert!(inputs.contains_key(&runtime_lib), "--base-store runtime ref must resolve into sandbox_inputs");

        // 3. Also present in active --store -> active --store wins over --base-store.
        std::fs::write(&active_entry, b"from-active-store").unwrap();
        assert_eq!(builder.resolve_host_path(&runtime_lib, false).unwrap(), active_entry);
    }

    #[tokio::test]
    async fn cached_dep_transitive_runtime_ref_respects_forbid_host_store_fallback() {
        const RUNTIME_LIB_DIGEST_BYTE: u8 = 93;

        let host_store = tempfile::tempdir().unwrap();
        let active_store = tempfile::tempdir().unwrap();
        let host_store_dir = host_store.path().to_str().unwrap();

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let pis = test_pis();

        let mut kp = DerivationRegistry::default();
        let (dep_drv_path, dep_drv) = build_and_register("cached-dep-strict", &[], &mut kp);
        let (_root_drv_path, root_drv) =
            build_and_register("consumer-drv-strict", &[(dep_drv_path.clone(), "out")], &mut kp);
        let dep_output_path = dep_drv.outputs["out"].path.as_ref().unwrap().clone();

        let runtime_lib = make_source_path("host-only-runtime-lib", RUNTIME_LIB_DIGEST_BYTE);
        let host_entry = PathBuf::from(runtime_lib.to_absolute_path_with_prefix(host_store_dir));
        std::fs::write(&host_entry, b"host only").unwrap();

        let dep_node = put_blob(&bs, b"cached dep").await;
        pis.put(PathInfo {
            store_path: dep_output_path,
            node: dep_node,
            references: vec![runtime_lib.clone()],
            nar_size: 0,
            nar_sha256: [0u8; 32],
            signatures: vec![],
            deriver: Some(dep_drv_path),
            ca: None,
        })
        .await
        .unwrap();

        let mut builder = Builder::new(
            bs,
            ds,
            mock,
            pis,
            active_store.path().to_path_buf(),
            host_store_dir,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        builder.set_forbid_host_store_fallback(true);

        let err = builder.collect_sandbox_inputs(&root_drv, &kp, &ResolvedSourceInputs::default()).await.unwrap_err();
        assert!(
            matches!(err, Error::SourceNotFound { ref path, .. } if path == &runtime_lib),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_host_path_rejects_traversal_outside_prefix_and_escaping_symlinks() {
        use std::os::unix::fs::symlink;

        const VALID_DIGEST_BYTE: u8 = 94;
        const SYMLINK_TARGET_DIGEST_BYTE: u8 = 95;
        const ESCAPE_DIGEST_BYTE: u8 = 96;
        const DANGLING_DIGEST_BYTE: u8 = 97;

        let work = tempfile::tempdir().unwrap();
        let host_store = work.path().join("host-store");
        let active_store = work.path().join("active-store");
        std::fs::create_dir_all(&host_store).unwrap();
        std::fs::create_dir_all(&active_store).unwrap();

        let outside_secret = work.path().join("outside-secret.txt");
        std::fs::write(&outside_secret, b"TOP SECRET").unwrap();

        let host_store_dir = host_store.to_str().unwrap();
        let valid_path = make_source_path("valid-entry", VALID_DIGEST_BYTE);
        let valid_candidate = PathBuf::from(valid_path.to_absolute_path_with_prefix(host_store_dir));

        // 1. Direct path-validation rejections: traversal, outside prefix, nested path, bad name, bad root.
        assert!(validate_contained_host_store_path(&host_store, &host_store.join("../outside-secret.txt")).is_err());
        assert!(validate_contained_host_store_path(&host_store, Path::new("/etc/passwd")).is_err());
        assert!(validate_contained_host_store_path(&host_store, &valid_candidate.join("nested")).is_err());
        assert!(validate_contained_host_store_path(&host_store, &host_store.join("not-a-store-path")).is_err());
        assert!(validate_contained_host_store_path(Path::new("relative/store"), &valid_candidate).is_err());
        assert!(validate_contained_host_store_path(Path::new("/"), &valid_candidate).is_err());
        assert!(validate_contained_host_store_path(&host_store, &valid_candidate).is_ok());

        // 2. Symlink escaping store_prefix must fail closed in resolve_host_path.
        let escape_path = make_source_path("escaping-link", ESCAPE_DIGEST_BYTE);
        let escape_host = PathBuf::from(escape_path.to_absolute_path_with_prefix(host_store_dir));
        symlink(&outside_secret, &escape_host).unwrap();

        let dangling_path = make_source_path("dangling-link", DANGLING_DIGEST_BYTE);
        let dangling_host = PathBuf::from(dangling_path.to_absolute_path_with_prefix(host_store_dir));
        symlink(work.path().join("does-not-exist"), &dangling_host).unwrap();

        // 3. Symlink staying strictly inside the same store_prefix is allowed.
        let internal_target = make_source_path("internal-target", SYMLINK_TARGET_DIGEST_BYTE);
        let internal_target_host = PathBuf::from(internal_target.to_absolute_path_with_prefix(host_store_dir));
        std::fs::write(&internal_target_host, b"in-store target").unwrap();
        symlink(&internal_target_host, &valid_candidate).unwrap();

        let bs = MemoryBlobService::default();
        let (mock, _calls) = MockBuildService::new(bs.clone());
        let builder = Builder::new(
            bs,
            tmp_ds(),
            mock,
            test_pis(),
            active_store,
            host_store_dir,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );

        let escape_err = builder.resolve_host_path(&escape_path, false).unwrap_err().to_string();
        assert!(escape_err.contains("escapes store prefix"), "expected escape rejection, got: {escape_err}");

        let dangling_err = builder.resolve_host_path(&dangling_path, false).unwrap_err().to_string();
        assert!(dangling_err.contains("canonicalizing"), "expected dangling rejection, got: {dangling_err}");

        assert_eq!(builder.resolve_host_path(&valid_path, false).unwrap(), valid_candidate);
    }

    #[tokio::test]
    async fn build_context_acquires_global_scheduler_lease_and_forwards_jobserver_makeflags() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        struct RecordingEnvBuildService {
            blob_service: MemoryBlobService,
            observed_envs: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
            in_flight: Arc<AtomicUsize>,
            peak_in_flight: Arc<AtomicUsize>,
            delay: std::time::Duration,
        }

        #[async_trait]
        impl BuildService for RecordingEnvBuildService {
            async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_in_flight.fetch_max(current, Ordering::SeqCst);

                let env_map: BTreeMap<String, String> = request
                    .environment_vars
                    .iter()
                    .filter_map(|var| {
                        std::str::from_utf8(&var.value).ok().map(|value| (var.key.clone(), value.to_string()))
                    })
                    .collect();
                self.observed_envs.lock().unwrap().push(env_map);

                tokio::time::sleep(self.delay).await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);

                let mut writer = BlobService::open_write(&self.blob_service).await;
                writer.write_all(b"sched-out").await.unwrap();
                let digest = writer.close().await.unwrap();

                let outputs = request
                    .outputs
                    .iter()
                    .map(|_| BuildOutput {
                        node: Node::File {
                            digest,
                            size: 9,
                            executable: false,
                        },
                        output_needles: BTreeSet::new(),
                    })
                    .collect();

                Ok(BuildResult {
                    outputs,
                    log: None,
                    timing: None,
                })
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let makeflags = format!("--jobserver-auth=fifo:{}/test.fifo", tmp.path().display());
        let scheduler =
            Arc::new(crate::scheduling::GlobalBuildScheduler::new(crate::scheduling::GlobalSchedulerLimits {
                max_jobs: 1,
                max_cores: 2,
                max_substitution_jobs: 2,
                max_memory_bytes: 1024 * 1024 * 1024,
            }));
        let observed_envs = Arc::new(Mutex::new(Vec::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));

        let bs = MemoryBlobService::default();
        let service = RecordingEnvBuildService {
            blob_service: bs.clone(),
            observed_envs: Arc::clone(&observed_envs),
            in_flight: Arc::clone(&in_flight),
            peak_in_flight: Arc::clone(&peak_in_flight),
            delay: std::time::Duration::from_millis(25),
        };

        let mut builder = Builder::new(
            bs,
            tmp_ds(),
            service,
            test_pis(),
            tmp.path().join("store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        )
        .with_build_context(BuildContext {
            global_scheduler: Some(Arc::clone(&scheduler)),
            jobserver_makeflags: Some(makeflags.clone()),
        });

        let mut kp = crate::registry::DerivationRegistry::new(nix_compat::store_path::STORE_DIR);
        let (drv_a, _) = build_and_register("sched-job-a", &[], &mut kp);
        let (drv_b, _) = build_and_register("sched-job-b", &[], &mut kp);

        // Worker max_jobs = 2, but GlobalBuildScheduler caps max_jobs = 1.
        let outcomes = builder.build_all(&[drv_a, drv_b], &mut kp, 2).await.unwrap();
        assert_eq!(outcomes.len(), 2);

        // Peak concurrent in-flight builds must respect GlobalBuildScheduler max_jobs = 1.
        assert_eq!(peak_in_flight.load(Ordering::SeqCst), 1);
        let snap = scheduler.snapshot();
        assert_eq!(snap.active_jobs, 0);
        assert_eq!(snap.active_cores, 0);
        assert_eq!(snap.total_admitted, 2);

        // Every child BuildRequest must receive MAKEFLAGS and CARGO_MAKEFLAGS.
        let envs = observed_envs.lock().unwrap();
        assert_eq!(envs.len(), 2);
        for env in envs.iter() {
            assert_eq!(env.get("MAKEFLAGS").map(String::as_str), Some(makeflags.as_str()));
            assert_eq!(env.get("CARGO_MAKEFLAGS").map(String::as_str), Some(makeflags.as_str()));
        }
    }

    #[tokio::test]
    async fn ca_early_cutoff_diamond_dag_skips_b_c_d_on_exact_and_abi_match_and_rebuilds_on_change() {
        struct ConfigurableNodeBuildService {
            blob_service: MemoryBlobService,
            directory_service: RedbDirectoryService,
            executed_nodes: Arc<Mutex<Vec<String>>>,
            /// Per logical node: `(rmeta_bytes, impl_rlib_bytes)` for `LibraryInterface`,
            /// or `None` rmeta for `ExecutableOrLink` single-file binary output.
            artifacts_by_node: Arc<Mutex<BTreeMap<String, (Option<Vec<u8>>, Vec<u8>)>>>,
        }

        #[async_trait]
        impl BuildService for ConfigurableNodeBuildService {
            async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
                let logical_id = request
                    .environment_vars
                    .iter()
                    .find(|v| v.key == crate::ca_early_cutoff::CA_LOGICAL_NODE_ID_ENV_KEY)
                    .and_then(|v| std::str::from_utf8(&v.value).ok())
                    .unwrap_or("unknown")
                    .to_string();
                self.executed_nodes.lock().unwrap().push(logical_id.clone());

                let (rmeta_opt, impl_bytes) = self
                    .artifacts_by_node
                    .lock()
                    .unwrap()
                    .get(&logical_id)
                    .cloned()
                    .unwrap_or_else(|| (None, format!("default-output-{logical_id}").into_bytes()));

                let node = if let Some(rmeta_bytes) = rmeta_opt {
                    let mut rmeta_writer = BlobService::open_write(&self.blob_service).await;
                    rmeta_writer.write_all(&rmeta_bytes).await.unwrap();
                    let rmeta_digest = rmeta_writer.close().await.unwrap();

                    let mut impl_writer = BlobService::open_write(&self.blob_service).await;
                    impl_writer.write_all(&impl_bytes).await.unwrap();
                    let impl_digest = impl_writer.close().await.unwrap();

                    let mut dir = snix_castore::Directory::new();
                    dir.add("lib.rmeta".try_into().unwrap(), Node::File {
                        digest: rmeta_digest,
                        size: rmeta_bytes.len() as u64,
                        executable: false,
                    })
                    .unwrap();
                    dir.add("lib.rlib".try_into().unwrap(), Node::File {
                        digest: impl_digest,
                        size: impl_bytes.len() as u64,
                        executable: false,
                    })
                    .unwrap();
                    let dir_digest = dir.digest();
                    let dir_size = dir.size();
                    self.directory_service.put(dir).await.unwrap();
                    Node::Directory {
                        digest: dir_digest,
                        size: dir_size,
                    }
                } else {
                    let mut writer = BlobService::open_write(&self.blob_service).await;
                    writer.write_all(&impl_bytes).await.unwrap();
                    let digest = writer.close().await.unwrap();
                    Node::File {
                        digest,
                        size: impl_bytes.len() as u64,
                        executable: true,
                    }
                };

                let outputs = request
                    .outputs
                    .iter()
                    .map(|_| BuildOutput {
                        node: node.clone(),
                        output_needles: BTreeSet::new(),
                    })
                    .collect();

                Ok(BuildResult {
                    outputs,
                    log: None,
                    timing: None,
                })
            }
        }

        fn register_ca_node(
            name: &str,
            logical_id: &str,
            revision: &str,
            artifact_kind: Option<&str>,
            input_drvs: &[(StorePath<String>, &str)],
            kp: &mut crate::registry::DerivationRegistry,
        ) -> StorePath<String> {
            let mut outputs = BTreeMap::new();
            outputs.insert("out".to_string(), Output {
                path: None,
                ca_hash: None,
            });
            let mut environment = BTreeMap::new();
            environment.insert("name".to_string(), name.into());
            environment.insert("system".to_string(), "x86_64-linux".into());
            environment.insert("builder".to_string(), "/bin/sh".into());
            environment.insert("out".to_string(), "".into());
            environment.insert(crate::ca_early_cutoff::CA_LOGICAL_NODE_ID_ENV_KEY.to_string(), logical_id.into());
            environment.insert("REVISION_TAG".to_string(), revision.into());
            if let Some(kind) = artifact_kind {
                environment.insert(crate::ca_early_cutoff::CA_NODE_ARTIFACT_KIND_ENV_KEY.to_string(), kind.into());
            }

            let mut input_derivations = BTreeMap::new();
            for (dp, on) in input_drvs {
                input_derivations.entry(dp.clone()).or_insert_with(BTreeSet::new).insert(on.to_string());
            }

            let mut drv = Derivation {
                arguments: vec!["-c".into(), format!("echo {name}-{revision} > $out")],
                builder: "/bin/sh".to_string(),
                environment,
                input_derivations,
                input_sources: BTreeSet::new(),
                outputs,
                system: "x86_64-linux".to_string(),
            };
            let hdm = drv.hash_derivation_modulo(|parent_path| {
                kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
            });
            drv.calculate_output_paths(name, &hdm).unwrap();
            let drv_path = drv.calculate_derivation_path(name).unwrap();
            kp.insert(drv_path.clone(), hdm, drv, false, None);
            drv_path
        }

        fn register_diamond(rev: &str, kp: &mut crate::registry::DerivationRegistry) -> StorePath<String> {
            let a = register_ca_node("diamond-a", "A", rev, Some("library-interface"), &[], kp);
            let b = register_ca_node("diamond-b", "B", "b-v1", Some("library-interface"), &[(a.clone(), "out")], kp);
            let c = register_ca_node("diamond-c", "C", "c-v1", Some("library-interface"), &[(a, "out")], kp);
            // D defaults to ExecutableOrLink (final binary).
            register_ca_node("diamond-d", "D", "d-v1", None, &[(b, "out"), (c, "out")], kp)
        }

        let tmp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let executed_nodes = Arc::new(Mutex::new(Vec::new()));
        let artifacts_by_node = Arc::new(Mutex::new(BTreeMap::from([
            ("A".to_string(), (Some(b"rmeta-A-v1".to_vec()), b"libA-bytes-v1".to_vec())),
            ("B".to_string(), (Some(b"rmeta-B-v1".to_vec()), b"libB-bytes-v1".to_vec())),
            ("C".to_string(), (Some(b"rmeta-C-v1".to_vec()), b"libC-bytes-v1".to_vec())),
            ("D".to_string(), (None, b"appD-bytes-v1".to_vec())),
        ])));
        let service = ConfigurableNodeBuildService {
            blob_service: bs.clone(),
            directory_service: ds.clone(),
            executed_nodes: Arc::clone(&executed_nodes),
            artifacts_by_node: Arc::clone(&artifacts_by_node),
        };
        let ca_store = Arc::new(Mutex::new(crate::ca_early_cutoff::CaRealizationStore::new()));

        let mut builder = Builder::new(
            bs,
            ds,
            service,
            test_pis(),
            tmp.path().join("store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        )
        .with_ca_realization_store(Arc::clone(&ca_store));

        let mut kp = crate::registry::DerivationRegistry::new(nix_compat::store_path::STORE_DIR);

        // Phase 1: cold diamond build executes A, B, C, D (4 executions).
        let d_v1 = register_diamond("a-src-v1", &mut kp);
        builder.build(&d_v1, &mut kp).await.unwrap();
        assert_eq!(executed_nodes.lock().unwrap().len(), 4);
        assert_eq!(ca_store.lock().unwrap().len(), 4);

        // Phase 2: edit A source (new .drv path for A, B, C, D), but A produces identical output bytes ->
        // exact-output CutoffHit! Only A rebuilds; B, C, D have 0 executions!
        executed_nodes.lock().unwrap().clear();
        let d_v2 = register_diamond("a-src-v2-comment-only", &mut kp);
        let outcome_v2 = builder.build(&d_v2, &mut kp).await.unwrap();
        assert!(outcome_v2.cached, "D should be served from exact-output early cutoff");
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["A".to_string()]);

        // Phase 3: edit A so its .rlib bytes change, while measured lib.rmeta stays identical ->
        // ABI-surface CutoffHit skips LibraryInterface B and C, while ExecutableOrLink D MUST re-link!
        executed_nodes.lock().unwrap().clear();
        artifacts_by_node
            .lock()
            .unwrap()
            .insert("A".to_string(), (Some(b"rmeta-A-v1".to_vec()), b"libA-bytes-internal-refactor-v3".to_vec()));
        let d_v3 = register_diamond("a-src-v3-internal-refactor", &mut kp);
        let outcome_v3 = builder.build(&d_v3, &mut kp).await.unwrap();
        assert!(!outcome_v3.cached, "ExecutableOrLink D must re-link when A output bytes changed");
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["A".to_string(), "D".to_string()]);

        // Phase 4: transitive exact early cutoff — A breaks both .rmeta and .rlib so B and C rebuild,
        // but B and C absorb the change and produce byte-identical outputs -> D SKIPS!
        executed_nodes.lock().unwrap().clear();
        artifacts_by_node
            .lock()
            .unwrap()
            .insert("A".to_string(), (Some(b"rmeta-A-v2-breaking".to_vec()), b"libA-bytes-breaking-v4".to_vec()));
        let d_v4 = register_diamond("a-src-v4-breaking", &mut kp);
        let outcome_v4 = builder.build(&d_v4, &mut kp).await.unwrap();
        assert!(outcome_v4.cached, "D should skip via transitive exact cutoff when B and C absorb A's change");
        let executed_v4 = executed_nodes.lock().unwrap().clone();
        assert_eq!(executed_v4.len(), 3, "expected A, B, C to rebuild and D to skip, got {executed_v4:?}");
        assert!(!executed_v4.contains(&"D".to_string()));

        // Phase 5: full cascade breaking change — A, B, C all change both output bytes and .rmeta ->
        // A, B, C, and D must ALL rebuild (4 executions)!
        executed_nodes.lock().unwrap().clear();
        {
            let mut arts = artifacts_by_node.lock().unwrap();
            arts.insert("A".to_string(), (Some(b"rmeta-A-v3-breaking".to_vec()), b"libA-bytes-breaking-v5".to_vec()));
            arts.insert("B".to_string(), (Some(b"rmeta-B-v2-breaking".to_vec()), b"libB-bytes-breaking-v5".to_vec()));
            arts.insert("C".to_string(), (Some(b"rmeta-C-v2-breaking".to_vec()), b"libC-bytes-breaking-v5".to_vec()));
        }
        let d_v5 = register_diamond("a-src-v5-full-cascade", &mut kp);
        let outcome_v5 = builder.build(&d_v5, &mut kp).await.unwrap();
        assert!(!outcome_v5.cached, "D must rebuild when A, B, and C outputs and ABIs all change");
        let executed_v5 = executed_nodes.lock().unwrap().clone();
        assert_eq!(executed_v5.len(), 4, "expected A, B, C, D all to rebuild, got {executed_v5:?}");
        assert!(executed_v5.contains(&"A".to_string()));
        assert!(executed_v5.contains(&"B".to_string()));
        assert!(executed_v5.contains(&"C".to_string()));
        assert!(executed_v5.contains(&"D".to_string()));
    }

    #[tokio::test]
    async fn ca_early_cutoff_same_named_drv_with_changed_src_or_env_never_skips() {
        struct RecordingService {
            blob_service: MemoryBlobService,
            executed_tags: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl BuildService for RecordingService {
            async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
                let tag = request
                    .environment_vars
                    .iter()
                    .find(|v| v.key == "BUILD_TAG")
                    .and_then(|v| std::str::from_utf8(&v.value).ok())
                    .unwrap_or("unknown")
                    .to_string();
                self.executed_tags.lock().unwrap().push(tag.clone());
                let payload = format!("built-{tag}").into_bytes();
                let mut writer = BlobService::open_write(&self.blob_service).await;
                writer.write_all(&payload).await.unwrap();
                let digest = writer.close().await.unwrap();
                let outputs = request
                    .outputs
                    .iter()
                    .map(|_| BuildOutput {
                        node: Node::File {
                            digest,
                            size: payload.len() as u64,
                            executable: false,
                        },
                        output_needles: BTreeSet::new(),
                    })
                    .collect();
                Ok(BuildResult {
                    outputs,
                    log: None,
                    timing: None,
                })
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn register_named_drv(
            name: &str,
            build_tag: &str,
            extra_env: &[(&str, &str)],
            args: Vec<String>,
            builder_bin: &str,
            system: &str,
            input_sources: BTreeSet<StorePath<String>>,
            input_drvs: &[(StorePath<String>, &str)],
            kp: &mut crate::registry::DerivationRegistry,
        ) -> StorePath<String> {
            let mut outputs = BTreeMap::new();
            outputs.insert("out".to_string(), Output {
                path: None,
                ca_hash: None,
            });
            let mut environment = BTreeMap::new();
            environment.insert("name".to_string(), name.into());
            environment.insert("system".to_string(), system.into());
            environment.insert("builder".to_string(), builder_bin.into());
            environment.insert("out".to_string(), "".into());
            environment.insert("BUILD_TAG".to_string(), build_tag.into());
            for (k, v) in extra_env {
                environment.insert((*k).to_string(), (*v).into());
            }
            let mut input_derivations = BTreeMap::new();
            for (dp, on) in input_drvs {
                input_derivations.entry(dp.clone()).or_insert_with(BTreeSet::new).insert(on.to_string());
            }
            let mut drv = Derivation {
                arguments: args,
                builder: builder_bin.to_string(),
                environment,
                input_derivations,
                input_sources,
                outputs,
                system: system.to_string(),
            };
            let hdm = drv.hash_derivation_modulo(|parent_path| {
                kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
            });
            drv.calculate_output_paths(name, &hdm).unwrap();
            let drv_path = drv.calculate_derivation_path(name).unwrap();
            kp.insert(drv_path.clone(), hdm, drv, false, None);
            drv_path
        }

        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let bs = MemoryBlobService::default();
        let executed_tags = Arc::new(Mutex::new(Vec::new()));
        let ca_store = Arc::new(Mutex::new(crate::ca_early_cutoff::CaRealizationStore::new()));
        let mut builder = Builder::new(
            bs.clone(),
            tmp_ds(),
            RecordingService {
                blob_service: bs,
                executed_tags: Arc::clone(&executed_tags),
            },
            test_pis(),
            store_dir.clone(),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        )
        .with_ca_realization_store(Arc::clone(&ca_store));
        let mut kp = crate::registry::DerivationRegistry::new(nix_compat::store_path::STORE_DIR);

        // Two distinct content-addressed source inputs on disk with the SAME filename.
        let src_v1 = StorePath::<String>::from_name_and_digest_fixed("hello-src", [0x11; 20]).unwrap();
        let src_v2 = StorePath::<String>::from_name_and_digest_fixed("hello-src", [0x22; 20]).unwrap();
        std::fs::write(store_dir.join(src_v1.to_string()), b"source-v1").unwrap();
        std::fs::write(store_dir.join(src_v2.to_string()), b"source-v2").unwrap();

        // Shared upstream dep that stays cached/unchanged across all hello-1.0 edits.
        let dep = register_named_drv(
            "dep-lib",
            "dep-stable",
            &[],
            vec!["-c".into(), "true".into()],
            "/bin/sh",
            "x86_64-linux",
            BTreeSet::new(),
            &[],
            &mut kp,
        );

        let hello_v1 = register_named_drv(
            "hello-1.0",
            "hello-v1",
            &[("CFLAGS", "-O2")],
            vec!["-c".into(), "echo v1 > $out".into()],
            "/bin/sh",
            "x86_64-linux",
            BTreeSet::from([src_v1.clone()]),
            &[(dep.clone(), "out")],
            &mut kp,
        );
        // Same name "hello-1.0", changed input_sources (`src`).
        let hello_changed_src = register_named_drv(
            "hello-1.0",
            "hello-v1",
            &[("CFLAGS", "-O2")],
            vec!["-c".into(), "echo v1 > $out".into()],
            "/bin/sh",
            "x86_64-linux",
            BTreeSet::from([src_v2]),
            &[(dep.clone(), "out")],
            &mut kp,
        );
        // Same name "hello-1.0", changed env (`CFLAGS`).
        let hello_changed_env = register_named_drv(
            "hello-1.0",
            "hello-v1",
            &[("CFLAGS", "-O3")],
            vec!["-c".into(), "echo v1 > $out".into()],
            "/bin/sh",
            "x86_64-linux",
            BTreeSet::from([src_v1.clone()]),
            &[(dep.clone(), "out")],
            &mut kp,
        );
        // Same name "hello-1.0", changed args.
        let hello_changed_args = register_named_drv(
            "hello-1.0",
            "hello-v1",
            &[("CFLAGS", "-O2")],
            vec!["-c".into(), "echo v2 > $out".into()],
            "/bin/sh",
            "x86_64-linux",
            BTreeSet::from([src_v1.clone()]),
            &[(dep.clone(), "out")],
            &mut kp,
        );
        // Same name "hello-1.0", changed builder.
        let hello_changed_builder = register_named_drv(
            "hello-1.0",
            "hello-v1",
            &[("CFLAGS", "-O2")],
            vec!["-c".into(), "echo v1 > $out".into()],
            "/bin/bash",
            "x86_64-linux",
            BTreeSet::from([src_v1.clone()]),
            &[(dep.clone(), "out")],
            &mut kp,
        );
        // Same name "hello-1.0", changed system.
        let hello_changed_system = register_named_drv(
            "hello-1.0",
            "hello-v1",
            &[("CFLAGS", "-O2")],
            vec!["-c".into(), "echo v1 > $out".into()],
            "/bin/sh",
            "aarch64-linux",
            BTreeSet::from([src_v1]),
            &[(dep, "out")],
            &mut kp,
        );

        let key_of = |sp: &StorePath<String>, reg: &crate::registry::DerivationRegistry| {
            let entry = reg.get_by_drv_path(&sp.to_absolute_path()).unwrap();
            ca_logical_node_blake3(sp, entry.derivation.as_ref(), reg, nix_compat::store_path::STORE_DIR)
        };
        let k_v1 = key_of(&hello_v1, &kp);
        let k_src = key_of(&hello_changed_src, &kp);
        let k_env = key_of(&hello_changed_env, &kp);
        let k_args = key_of(&hello_changed_args, &kp);
        let k_builder = key_of(&hello_changed_builder, &kp);
        let k_system = key_of(&hello_changed_system, &kp);
        let unique_keys = BTreeSet::from([k_v1, k_src, k_env, k_args, k_builder, k_system]);
        assert_eq!(unique_keys.len(), 6, "every self-input edit on same-named drv must yield a brand-new logical key");

        // Build hello_v1 (cold -> executes dep + hello_v1).
        let out1 = builder.build(&hello_v1, &mut kp).await.unwrap();
        assert!(!out1.cached);
        assert_eq!(*executed_tags.lock().unwrap(), vec!["dep-stable".to_string(), "hello-v1".to_string()]);

        // Build hello_changed_src -> dep hits store cache, hello-1.0 MUST NOT skip, MUST rebuild!
        executed_tags.lock().unwrap().clear();
        let out_src = builder.build(&hello_changed_src, &mut kp).await.unwrap();
        assert!(!out_src.cached, "same-named drv with changed src must NEVER skip");
        assert_eq!(*executed_tags.lock().unwrap(), vec!["hello-v1".to_string()]);

        // Build hello_changed_env -> dep hits store cache, hello-1.0 MUST NOT skip, MUST rebuild!
        executed_tags.lock().unwrap().clear();
        let out_env = builder.build(&hello_changed_env, &mut kp).await.unwrap();
        assert!(!out_env.cached, "same-named drv with changed env must NEVER skip");
        assert_eq!(*executed_tags.lock().unwrap(), vec!["hello-v1".to_string()]);
    }

    #[tokio::test]
    async fn ca_early_cutoff_branch_switch_cache_hit_forces_downstream_rebuild() {
        struct BranchAwareService {
            blob_service: MemoryBlobService,
            executed_nodes: Arc<Mutex<Vec<String>>>,
            payload_by_tag: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
        }

        #[async_trait]
        impl BuildService for BranchAwareService {
            async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
                let tag = request
                    .environment_vars
                    .iter()
                    .find(|v| v.key == "NODE_TAG")
                    .and_then(|v| std::str::from_utf8(&v.value).ok())
                    .unwrap_or("unknown")
                    .to_string();
                self.executed_nodes.lock().unwrap().push(tag.clone());
                let payload = self
                    .payload_by_tag
                    .lock()
                    .unwrap()
                    .get(&tag)
                    .cloned()
                    .unwrap_or_else(|| format!("payload-{tag}").into_bytes());
                let mut writer = BlobService::open_write(&self.blob_service).await;
                writer.write_all(&payload).await.unwrap();
                let digest = writer.close().await.unwrap();
                let outputs = request
                    .outputs
                    .iter()
                    .map(|_| BuildOutput {
                        node: Node::File {
                            digest,
                            size: payload.len() as u64,
                            executable: false,
                        },
                        output_needles: BTreeSet::new(),
                    })
                    .collect();
                Ok(BuildResult {
                    outputs,
                    log: None,
                    timing: None,
                })
            }
        }

        fn register_branch_node(
            name: &str,
            tag: &str,
            rev: &str,
            input_drvs: &[(StorePath<String>, &str)],
            kp: &mut crate::registry::DerivationRegistry,
        ) -> StorePath<String> {
            let mut outputs = BTreeMap::new();
            outputs.insert("out".to_string(), Output {
                path: None,
                ca_hash: None,
            });
            let mut environment = BTreeMap::new();
            environment.insert("name".to_string(), name.into());
            environment.insert("system".to_string(), "x86_64-linux".into());
            environment.insert("builder".to_string(), "/bin/sh".into());
            environment.insert("out".to_string(), "".into());
            environment.insert("NODE_TAG".to_string(), tag.into());
            environment.insert("BRANCH_REV".to_string(), rev.into());

            let mut input_derivations = BTreeMap::new();
            for (dp, on) in input_drvs {
                input_derivations.entry(dp.clone()).or_insert_with(BTreeSet::new).insert(on.to_string());
            }

            let mut drv = Derivation {
                arguments: vec!["-c".into(), format!("echo {name}-{rev} > $out")],
                builder: "/bin/sh".to_string(),
                environment,
                input_derivations,
                input_sources: BTreeSet::new(),
                outputs,
                system: "x86_64-linux".to_string(),
            };
            let hdm = drv.hash_derivation_modulo(|parent_path| {
                kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
            });
            drv.calculate_output_paths(name, &hdm).unwrap();
            let drv_path = drv.calculate_derivation_path(name).unwrap();
            kp.insert(drv_path.clone(), hdm, drv, false, None);
            drv_path
        }

        let tmp = tempfile::tempdir().unwrap();
        let bs = Arc::new(MemoryBlobService::default());
        let ds = Arc::new(tmp_ds());
        let pis: Arc<dyn PathInfoService> = Arc::new(test_pis());
        let executed_nodes = Arc::new(Mutex::new(Vec::new()));
        let payload_by_tag = Arc::new(Mutex::new(BTreeMap::from([
            ("A-main".to_string(), b"libA-branch-main".to_vec()),
            ("A-feat".to_string(), b"libA-branch-feat-DIFFERENT".to_vec()),
            ("B".to_string(), b"downstream-B-output".to_vec()),
        ])));

        let mut kp = crate::registry::DerivationRegistry::new(nix_compat::store_path::STORE_DIR);
        let a_main = register_branch_node("upstream-a", "A-main", "main", &[], &mut kp);
        let b_main = register_branch_node("downstream-b", "B", "b-v1", &[(a_main.clone(), "out")], &mut kp);
        let a_feat = register_branch_node("upstream-a", "A-feat", "feat", &[], &mut kp);
        let b_feat = register_branch_node("downstream-b", "B", "b-v1", &[(a_feat.clone(), "out")], &mut kp);

        // Pre-populate store cache with `A-feat` (e.g. fetched from remote cache or built on
        // another builder without recording it into this builder's CA realization store).
        let mut cache_populator = Builder::with_state_dir(
            Arc::clone(&bs) as Arc<dyn BlobService>,
            Arc::clone(&ds) as Arc<dyn DirectoryService>,
            BranchAwareService {
                blob_service: (*bs).clone(),
                executed_nodes: Arc::new(Mutex::new(Vec::new())),
                payload_by_tag: Arc::clone(&payload_by_tag),
            },
            Arc::clone(&pis),
            tmp.path().join("store"),
            None,
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        );
        cache_populator.build(&a_feat, &mut kp).await.unwrap();

        let ca_store = Arc::new(Mutex::new(crate::ca_early_cutoff::CaRealizationStore::new()));
        let mut builder = Builder::with_state_dir(
            Arc::clone(&bs) as Arc<dyn BlobService>,
            Arc::clone(&ds) as Arc<dyn DirectoryService>,
            BranchAwareService {
                blob_service: (*bs).clone(),
                executed_nodes: Arc::clone(&executed_nodes),
                payload_by_tag: Arc::clone(&payload_by_tag),
            },
            Arc::clone(&pis),
            tmp.path().join("store"),
            None,
            None,
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        )
        .with_ca_realization_store(Arc::clone(&ca_store));

        // 1. Build branch `main`: A-main and B both build; B records dep_ca_fingerprint(A-main).
        let out_main = builder.build(&b_main, &mut kp).await.unwrap();
        assert!(!out_main.cached);
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["A-main".to_string(), "B".to_string()]);
        let _ = builder.take_ca_early_cutoff_decisions();

        // 2. Switch to branch `feat`: A-feat hits the store cache with a DIFFERENT output_ca_blake3!
        //    - A-feat MUST NOT be labeled CutoffHit!
        //    - Downstream B MUST rebuild (dependency CA fingerprint mismatch)!
        executed_nodes.lock().unwrap().clear();
        let out_feat = builder.build(&b_feat, &mut kp).await.unwrap();
        assert!(!out_feat.cached, "downstream B MUST rebuild on branch-switch cache hit with different upstream CA");
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["B".to_string()]);

        let decisions_feat = builder.take_ca_early_cutoff_decisions();
        let a_feat_abs = a_feat.to_absolute_path();
        let a_feat_decision = decisions_feat
            .get(&(a_feat_abs, "out".to_string()))
            .expect("cache-hit upstream A-feat must record an explicit early-cutoff decision");
        assert!(
            !a_feat_decision.is_cutoff_hit(),
            "store cache hit on different branch/output must NEVER be labeled CutoffHit, got {a_feat_decision:?}"
        );
    }

    #[tokio::test]
    async fn ca_early_cutoff_abi_surface_skips_library_interface_never_skips_executable_or_link() {
        struct LibraryAndLinkService {
            blob_service: MemoryBlobService,
            directory_service: RedbDirectoryService,
            executed_nodes: Arc<Mutex<Vec<String>>>,
            /// Node tag -> `(optional lib.rmeta bytes, body/binary bytes)`.
            artifacts: Arc<Mutex<BTreeMap<String, (Option<Vec<u8>>, Vec<u8>)>>>,
        }

        #[async_trait]
        impl BuildService for LibraryAndLinkService {
            async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
                let tag = request
                    .environment_vars
                    .iter()
                    .find(|v| v.key == "UNIT_TAG")
                    .and_then(|v| std::str::from_utf8(&v.value).ok())
                    .unwrap_or("unknown")
                    .to_string();
                self.executed_nodes.lock().unwrap().push(tag.clone());
                let (rmeta_opt, body_bytes) = self.artifacts.lock().unwrap().get(&tag).cloned().unwrap();

                let node = if let Some(rmeta_bytes) = rmeta_opt {
                    let mut w1 = BlobService::open_write(&self.blob_service).await;
                    w1.write_all(&rmeta_bytes).await.unwrap();
                    let d1 = w1.close().await.unwrap();

                    let mut w2 = BlobService::open_write(&self.blob_service).await;
                    w2.write_all(&body_bytes).await.unwrap();
                    let d2 = w2.close().await.unwrap();

                    let mut dir = snix_castore::Directory::new();
                    dir.add("lib.rmeta".try_into().unwrap(), Node::File {
                        digest: d1,
                        size: rmeta_bytes.len() as u64,
                        executable: false,
                    })
                    .unwrap();
                    dir.add("lib.rlib".try_into().unwrap(), Node::File {
                        digest: d2,
                        size: body_bytes.len() as u64,
                        executable: false,
                    })
                    .unwrap();
                    let digest = dir.digest();
                    let size = dir.size();
                    self.directory_service.put(dir).await.unwrap();
                    Node::Directory { digest, size }
                } else {
                    let mut w = BlobService::open_write(&self.blob_service).await;
                    w.write_all(&body_bytes).await.unwrap();
                    let digest = w.close().await.unwrap();
                    Node::File {
                        digest,
                        size: body_bytes.len() as u64,
                        executable: true,
                    }
                };

                let outputs = request
                    .outputs
                    .iter()
                    .map(|_| BuildOutput {
                        node: node.clone(),
                        output_needles: BTreeSet::new(),
                    })
                    .collect();
                Ok(BuildResult {
                    outputs,
                    log: None,
                    timing: None,
                })
            }
        }

        fn register_chain_node(
            name: &str,
            tag: &str,
            rev: &str,
            artifact_kind: Option<&str>,
            input_drvs: &[(StorePath<String>, &str)],
            kp: &mut crate::registry::DerivationRegistry,
        ) -> StorePath<String> {
            let mut outputs = BTreeMap::new();
            outputs.insert("out".to_string(), Output {
                path: None,
                ca_hash: None,
            });
            let mut environment = BTreeMap::new();
            environment.insert("name".to_string(), name.into());
            environment.insert("system".to_string(), "x86_64-linux".into());
            environment.insert("builder".to_string(), "/bin/sh".into());
            environment.insert("out".to_string(), "".into());
            environment.insert("UNIT_TAG".to_string(), tag.into());
            environment.insert("REV".to_string(), rev.into());
            // Hostile static caller env var MUST be ignored and MUST NEVER authorize skipping!
            environment.insert(crate::ca_early_cutoff::CA_ABI_DIGEST_ENV_KEY.to_string(), "spoofed-static-abi".into());
            if let Some(kind) = artifact_kind {
                environment.insert(crate::ca_early_cutoff::CA_NODE_ARTIFACT_KIND_ENV_KEY.to_string(), kind.into());
            }

            let mut input_derivations = BTreeMap::new();
            for (dp, on) in input_drvs {
                input_derivations.entry(dp.clone()).or_insert_with(BTreeSet::new).insert(on.to_string());
            }

            let mut drv = Derivation {
                arguments: vec!["-c".into(), format!("echo {name}-{rev} > $out")],
                builder: "/bin/sh".to_string(),
                environment,
                input_derivations,
                input_sources: BTreeSet::new(),
                outputs,
                system: "x86_64-linux".to_string(),
            };
            let hdm = drv.hash_derivation_modulo(|parent_path| {
                kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
            });
            drv.calculate_output_paths(name, &hdm).unwrap();
            let drv_path = drv.calculate_derivation_path(name).unwrap();
            kp.insert(drv_path.clone(), hdm, drv, false, None);
            drv_path
        }

        fn register_chain(rev_a: &str, kp: &mut crate::registry::DerivationRegistry) -> StorePath<String> {
            // A (LibraryInterface) -> B (LibraryInterface) -> C (ExecutableOrLink, default)
            let a = register_chain_node("lib-a", "A", rev_a, Some("library-interface"), &[], kp);
            let b = register_chain_node("lib-b", "B", "b-v1", Some("library-interface"), &[(a, "out")], kp);
            register_chain_node("bin-c", "C", "c-v1", None, &[(b, "out")], kp)
        }

        let tmp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let executed_nodes = Arc::new(Mutex::new(Vec::new()));
        let artifacts = Arc::new(Mutex::new(BTreeMap::from([
            ("A".to_string(), (Some(b"pub fn api() -> u32".to_vec()), b"rlib-A-body-v1".to_vec())),
            ("B".to_string(), (Some(b"pub fn mid() -> u32".to_vec()), b"rlib-B-body-v1".to_vec())),
            ("C".to_string(), (None, b"\x7fELF-bin-C-v1".to_vec())),
        ])));
        let ca_store = Arc::new(Mutex::new(crate::ca_early_cutoff::CaRealizationStore::new()));
        let mut builder = Builder::new(
            bs.clone(),
            ds.clone(),
            LibraryAndLinkService {
                blob_service: bs,
                directory_service: ds,
                executed_nodes: Arc::clone(&executed_nodes),
                artifacts: Arc::clone(&artifacts),
            },
            test_pis(),
            tmp.path().join("store"),
            nix_compat::store_path::STORE_DIR,
            test_keypair(),
            test_trusted_keys(),
            true,
            false,
        )
        .with_ca_realization_store(Arc::clone(&ca_store));
        let mut kp = crate::registry::DerivationRegistry::new(nix_compat::store_path::STORE_DIR);

        // 1. Cold build: A, B, C all execute.
        let c_v1 = register_chain("a-v1", &mut kp);
        builder.build(&c_v1, &mut kp).await.unwrap();
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["A".to_string(), "B".to_string(), "C".to_string()]);

        // 2. Internal implementation change in A (`lib.rlib` changes, measured `lib.rmeta` unchanged):
        //    - A rebuilds
        //    - Intermediate LibraryInterface B SKIPS (measured .rmeta ABI matches!)
        //    - Final ExecutableOrLink binary C MUST REBUILD (NEVER skips when output_ca_blake3 changed!)
        executed_nodes.lock().unwrap().clear();
        artifacts
            .lock()
            .unwrap()
            .insert("A".to_string(), (Some(b"pub fn api() -> u32".to_vec()), b"rlib-A-body-v2-refactored".to_vec()));
        let c_v2 = register_chain("a-v2-impl-only", &mut kp);
        let out_v2 = builder.build(&c_v2, &mut kp).await.unwrap();
        assert!(!out_v2.cached, "ExecutableOrLink binary C MUST rebuild when upstream output_ca_blake3 changed");
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["A".to_string(), "C".to_string()]);

        // 3. Public ABI change in A (`lib.rmeta` changes) even though hostile static MANTLE_CA_ABI_DIGEST
        //    env var stayed "spoofed-static-abi": A, B, AND C must ALL rebuild!
        executed_nodes.lock().unwrap().clear();
        artifacts
            .lock()
            .unwrap()
            .insert("A".to_string(), (Some(b"pub fn api() -> u64".to_vec()), b"rlib-A-body-v3-abi-break".to_vec()));
        artifacts
            .lock()
            .unwrap()
            .insert("B".to_string(), (Some(b"pub fn mid() -> u64".to_vec()), b"rlib-B-body-v3".to_vec()));
        let c_v3 = register_chain("a-v3-abi-break", &mut kp);
        let out_v3 = builder.build(&c_v3, &mut kp).await.unwrap();
        assert!(!out_v3.cached);
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["A".to_string(), "B".to_string(), "C".to_string()]);

        // 4. Comment-only edit in A (both `lib.rmeta` and `lib.rlib` byte-identical to v3 -> ExactOutput):
        //    A rebuilds, and BOTH B and ExecutableOrLink C skip!
        executed_nodes.lock().unwrap().clear();
        let c_v4 = register_chain("a-v4-comment-only", &mut kp);
        let out_v4 = builder.build(&c_v4, &mut kp).await.unwrap();
        assert!(out_v4.cached, "ExecutableOrLink C may skip when upstream output_ca_blake3 is byte-identical");
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["A".to_string()]);
    }

    #[tokio::test]
    async fn ca_early_cutoff_orchestrator_enforces_2_of_3_quorum_policy_fail_closed() {
        struct CountingService {
            blob_service: MemoryBlobService,
            executed_nodes: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl BuildService for CountingService {
            async fn do_build(&self, request: BuildRequest) -> std::io::Result<BuildResult> {
                let logical_id = request
                    .environment_vars
                    .iter()
                    .find(|v| v.key == crate::ca_early_cutoff::CA_LOGICAL_NODE_ID_ENV_KEY)
                    .and_then(|v| std::str::from_utf8(&v.value).ok())
                    .unwrap_or("unknown")
                    .to_string();
                self.executed_nodes.lock().unwrap().push(logical_id.clone());
                let payload = format!("stable-payload-{logical_id}").into_bytes();

                let mut writer = BlobService::open_write(&self.blob_service).await;
                writer.write_all(&payload).await.unwrap();
                let digest = writer.close().await.unwrap();

                let outputs = request
                    .outputs
                    .iter()
                    .map(|_| BuildOutput {
                        node: Node::File {
                            digest,
                            size: payload.len() as u64,
                            executable: false,
                        },
                        output_needles: BTreeSet::new(),
                    })
                    .collect();

                Ok(BuildResult {
                    outputs,
                    log: None,
                    timing: None,
                })
            }
        }

        fn register_node(
            name: &str,
            logical_id: &str,
            rev: &str,
            input_drvs: &[(StorePath<String>, &str)],
            kp: &mut crate::registry::DerivationRegistry,
        ) -> StorePath<String> {
            let mut outputs = BTreeMap::new();
            outputs.insert("out".to_string(), Output {
                path: None,
                ca_hash: None,
            });
            let mut environment = BTreeMap::new();
            environment.insert("name".to_string(), name.into());
            environment.insert("system".to_string(), "x86_64-linux".into());
            environment.insert("builder".to_string(), "/bin/sh".into());
            environment.insert("out".to_string(), "".into());
            environment.insert(crate::ca_early_cutoff::CA_LOGICAL_NODE_ID_ENV_KEY.to_string(), logical_id.into());
            environment.insert("REVISION_TAG".to_string(), rev.into());

            let mut input_derivations = BTreeMap::new();
            for (dp, on) in input_drvs {
                input_derivations.entry(dp.clone()).or_insert_with(BTreeSet::new).insert(on.to_string());
            }

            let mut drv = Derivation {
                arguments: vec!["-c".into(), format!("echo {name}-{rev} > $out")],
                builder: "/bin/sh".to_string(),
                environment,
                input_derivations,
                input_sources: BTreeSet::new(),
                outputs,
                system: "x86_64-linux".to_string(),
            };
            let hdm = drv.hash_derivation_modulo(|parent_path| {
                kp.get_hdm_by_drv_path(&parent_path.to_absolute_path()).expect("parent should be in known_paths")
            });
            drv.calculate_output_paths(name, &hdm).unwrap();
            let drv_path = drv.calculate_derivation_path(name).unwrap();
            kp.insert(drv_path.clone(), hdm, drv, false, None);
            drv_path
        }

        fn register_diamond(rev: &str, kp: &mut crate::registry::DerivationRegistry) -> StorePath<String> {
            let a = register_node("q-a", "QA", rev, &[], kp);
            let b = register_node("q-b", "QB", "v1", &[(a.clone(), "out")], kp);
            let c = register_node("q-c", "QC", "v1", &[(a, "out")], kp);
            register_node("q-d", "QD", "v1", &[(b, "out"), (c, "out")], kp)
        }

        let keypair = test_keypair();
        let builder_vk_hex = data_encoding::HEXLOWER.encode(&keypair.verifying_key.public_key_bytes());
        let cosigner_2 = ed25519_dalek::SigningKey::from_bytes(&[0x44; 32]);
        let cosigner_3 = ed25519_dalek::SigningKey::from_bytes(&[0x55; 32]);
        let policy = crate::ca_early_cutoff::QuorumPolicy {
            min_distinct_signers: 2,
            trusted_verifying_keys_hex: BTreeSet::from([
                builder_vk_hex,
                crate::ca_early_cutoff::verifying_key_hex(&cosigner_2.verifying_key()),
                crate::ca_early_cutoff::verifying_key_hex(&cosigner_3.verifying_key()),
            ]),
        };

        let tmp = tempfile::tempdir().unwrap();
        let bs = MemoryBlobService::default();
        let executed_nodes = Arc::new(Mutex::new(Vec::new()));
        let ca_store = Arc::new(Mutex::new(crate::ca_early_cutoff::CaRealizationStore::new()));
        let mut builder = Builder::new(
            bs.clone(),
            tmp_ds(),
            CountingService {
                blob_service: bs,
                executed_nodes: Arc::clone(&executed_nodes),
            },
            test_pis(),
            tmp.path().join("store"),
            nix_compat::store_path::STORE_DIR,
            keypair,
            test_trusted_keys(),
            true,
            false,
        )
        .with_ca_realization_store(Arc::clone(&ca_store))
        .with_ca_quorum_policy(policy);

        let mut kp = crate::registry::DerivationRegistry::new(nix_compat::store_path::STORE_DIR);

        // Run 1: cold build records 1-of-3 attestations (builder's own key only).
        let d_v1 = register_diamond("rev-1", &mut kp);
        builder.build(&d_v1, &mut kp).await.unwrap();
        assert_eq!(executed_nodes.lock().unwrap().len(), 4);

        // Run 2: only 1 trusted signer present -> 2-of-3 quorum REJECTS fail-closed -> all 4 rebuild!
        executed_nodes.lock().unwrap().clear();
        let d_v2 = register_diamond("rev-2", &mut kp);
        let outcome_v2 = builder.build(&d_v2, &mut kp).await.unwrap();
        assert!(!outcome_v2.cached);
        assert_eq!(executed_nodes.lock().unwrap().len(), 4);
        let decisions_v2 = builder.take_ca_early_cutoff_decisions();
        assert!(
            decisions_v2.values().any(|decision| matches!(
                decision,
                crate::ca_early_cutoff::EarlyCutoffDecision::QuorumRejected {
                    verified_signers: 1,
                    required_signers: 2,
                }
            )),
            "expected QuorumRejected(1/2), got {decisions_v2:?}"
        );

        // Co-signer 2 attests all 4 realizations -> now 2 distinct trusted signers satisfy 2-of-3 quorum!
        {
            let mut store = ca_store.lock().unwrap();
            let snapshot: Vec<_> = store.realizations().values().cloned().collect();
            for realization in snapshot {
                let att2 = crate::ca_early_cutoff::sign_realization_attestation(
                    "builder-cosigner-2",
                    &cosigner_2,
                    &realization.key,
                    &realization.output_ca_blake3,
                    realization.abi_digest.as_deref(),
                );
                store.upsert_with_attestation(
                    realization.key,
                    realization.output_ca_blake3,
                    realization.abi_digest,
                    att2,
                );
            }
        }

        // Run 3: 2-of-3 quorum passes -> ONLY QA rebuilds; QB, QC, QD are ALL skipped (0 executions)!
        executed_nodes.lock().unwrap().clear();
        let d_v3 = register_diamond("rev-3", &mut kp);
        let outcome_v3 = builder.build(&d_v3, &mut kp).await.unwrap();
        assert!(outcome_v3.cached, "QD should skip once 2-of-3 quorum is satisfied");
        assert_eq!(*executed_nodes.lock().unwrap(), vec!["QA".to_string()]);
    }
}
